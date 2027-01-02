//! Output belongs to the helper that wrote it, not to an unrelated process holding its pipe.

use crate::exec::OutputOnceEnded;
use std::io::{self, Write};
use std::process::{Command, Output};

impl OutputOnceEnded for Command {
    fn output_once_ended(&mut self) -> io::Result<Output> {
        #[cfg(unix)]
        {
            let mut stdout = Vec::new();
            let mut out = capture_into(self, None, None, &mut stdout, &mut None)?;
            out.stdout = stdout;
            Ok(out)
        }
        #[cfg(not(unix))]
        {
            self.stdin(std::process::Stdio::null()).output()
        }
    }

    #[cfg(unix)]
    fn output_within(&mut self, limit: std::time::Duration) -> io::Result<Output> {
        let began = std::time::Instant::now();
        capture(self, None, &|| began.elapsed() >= limit, &mut None)
    }

    fn output_to_once_ended(&mut self, to: &mut dyn Write) -> io::Result<Output> {
        #[cfg(unix)]
        {
            capture_into(self, None, None, to, &mut None)
        }
        #[cfg(not(unix))]
        {
            use std::io::Read;
            use std::process::Stdio;
            let mut child = self
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let mut stderr = child.stderr.take();
            let errors = std::thread::spawn(move || {
                let mut bytes = Vec::new();
                if let Some(pipe) = &mut stderr {
                    pipe.read_to_end(&mut bytes)?;
                }
                Ok::<_, io::Error>(bytes)
            });
            let copied = match child.stdout.take() {
                Some(mut pipe) => io::copy(&mut pipe, to).map(drop),
                None => Err(io::Error::other("helper stdout was not captured")),
            };
            if copied.is_err() {
                let _ = child.kill();
            }
            let status = child.wait()?;
            let stderr = errors
                .join()
                .map_err(|_| io::Error::other("helper stderr reader panicked"))??;
            copied?;
            Ok(Output {
                status,
                stdout: Vec::new(),
                stderr,
            })
        }
    }
}

#[cfg(unix)]
pub(crate) fn capture(
    cmd: &mut Command,
    input: Option<zeroize::Zeroizing<Vec<u8>>>,
    stop: &dyn Fn() -> bool,
    partial: &mut Option<Output>,
) -> io::Result<Output> {
    let mut stdout = Vec::new();
    let result = capture_into(cmd, input, Some(stop), &mut stdout, partial);
    match result {
        Ok(mut out) => {
            out.stdout = stdout;
            Ok(out)
        }
        Err(error) => {
            if let Some(out) = partial {
                out.stdout = stdout;
            }
            Err(error)
        }
    }
}

/// With `stop`, the helper gets its own process group, so all it started ends with it. Without,
/// it stays in the caller's, where it can ask for a passphrase on the terminal and Ctrl-C ends it.
#[cfg(unix)]
fn capture_into(
    cmd: &mut Command,
    input: Option<zeroize::Zeroizing<Vec<u8>>>,
    stop: Option<&dyn Fn() -> bool>,
    stdout: &mut dyn Write,
    partial: &mut Option<Output>,
) -> io::Result<Output> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::net::sockopt::{set_socket_recv_buffer_size, set_socket_send_buffer_size};
    use std::io::{ErrorKind, Read};
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    // Same check interval as ouro_cli's existing cancellation loop.
    const LOOK: Duration = Duration::from_millis(5);
    let stopped = || stop.is_some_and(|stop| stop());
    if stopped() {
        return Err(ErrorKind::TimedOut.into());
    }
    let (mut out, its_out) = UnixStream::pair()?;
    let (mut err, its_err) = UnixStream::pair()?;
    // A Mac's socket pair holds 8 KB, so a download would switch processes for every 8 KB. The
    // reviewer of #5167 measured 256 KB on a busy Mac (2026-12-31): 32 MB in under 2 s, not 6 to 12.
    const HOLDS: usize = 256 * 1024;
    // Only for speed: a system that refuses the size still works with its own.
    let _ = set_socket_send_buffer_size(&its_out, HOLDS);
    let _ = set_socket_recv_buffer_size(&out, HOLDS);
    out.set_nonblocking(true)?;
    err.set_nonblocking(true)?;
    if stop.is_some() {
        crate::hooks::own_process_group(cmd);
    }
    let mut feeding = if let Some(input) = input {
        let (pipe, its_input) = UnixStream::pair()?;
        pipe.set_nonblocking(true)?;
        cmd.stdin(OwnedFd::from(its_input));
        Some((pipe, input, 0))
    } else {
        cmd.stdin(Stdio::null());
        None
    };
    cmd.stdout(OwnedFd::from(its_out))
        .stderr(OwnedFd::from(its_err));
    let child = cmd.spawn();
    // Command retains explicitly supplied handles even after spawn.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = child?;
    let mut ended = None;
    let mut stderr = Vec::new();
    let result = (|| {
        let mut buf = vec![0; 64 * 1024];
        let mut open = [true; 2];
        loop {
            ended = child.try_wait()?;
            if let Some(status) = ended {
                // Snapshot both queues before reading either: a surviving writer cannot extend
                // the drain, even if it writes continuously after the helper exited.
                let out_left = rustix::io::ioctl_fionread(&out)?;
                let err_left = rustix::io::ioctl_fionread(&err)?;
                io::copy(&mut (&mut out).take(out_left), stdout)?; // unseen: only later writes from surviving processes, not the helper's output
                io::copy(&mut (&mut err).take(err_left), &mut stderr)?; // unseen: only later writes from surviving processes, not the helper's output
                return Ok(Output {
                    status,
                    stdout: Vec::new(),
                    stderr: std::mem::take(&mut stderr),
                });
            }
            if stopped() {
                return Err(ErrorKind::TimedOut.into());
            }
            let mut read = false;
            let close_input = if let Some((pipe, input, written)) = &mut feeding {
                match pipe.write(&input[*written..]) {
                    Ok(n) => {
                        *written += n;
                        read |= n > 0;
                        *written == input.len()
                    }
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => true,
                    Err(e)
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                    {
                        false
                    }
                    Err(e) => return Err(e),
                }
            } else {
                false
            };
            if close_input {
                feeding = None;
            }
            let streams = [
                (&mut out, &mut *stdout),
                (&mut err, &mut stderr as &mut dyn Write),
            ];
            for ((stream, to), open) in streams.into_iter().zip(&mut open) {
                match stream.read(&mut buf) {
                    Ok(0) => *open = false,
                    Ok(n) => {
                        to.write_all(&buf[..n])?;
                        read = true;
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => read = true,
                    Err(e) => return Err(e),
                }
            }
            if !read {
                // Woken by output, since a sleep between reads would slow a download.
                // A closed stream always counts as ready, so it is left out.
                let mut ready: Vec<_> = [&out, &err]
                    .into_iter()
                    .zip(open)
                    .filter(|(_, open)| *open)
                    .map(|(stream, _)| PollFd::new(stream, PollFlags::IN))
                    .collect();
                if let Some((pipe, ..)) = &feeding {
                    ready.push(PollFd::new(pipe, PollFlags::OUT));
                }
                let wait = Timespec::try_from(LOOK).map_err(io::Error::other)?;
                match poll(&mut ready, Some(&wait)) {
                    Ok(_) | Err(rustix::io::Errno::INTR) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
    })();
    if result.is_err() && ended.is_none() {
        if stop.is_some() {
            crate::hooks::kill_group(child.id());
        }
        let _ = child.kill();
        // Keep ouro_cli's one-second reap allowance; a kernel wait cannot hold the caller.
        let until = Instant::now() + Duration::from_secs(1);
        loop {
            ended = child.try_wait()?;
            if ended.is_some() {
                break;
            }
            if Instant::now() >= until {
                std::thread::spawn(move || child.wait());
                break;
            }
            std::thread::sleep(LOOK);
        }
    }
    if result
        .as_ref()
        .is_err_and(|e| e.kind() == ErrorKind::TimedOut)
        && let Some(status) = ended
    {
        let out_left = rustix::io::ioctl_fionread(&out)?;
        let err_left = rustix::io::ioctl_fionread(&err)?;
        io::copy(&mut (&mut out).take(out_left), stdout)?; // unseen: only later writes from surviving processes, not the helper's output
        io::copy(&mut (&mut err).take(err_left), &mut stderr)?; // unseen: only later writes from surviving processes, not the helper's output
        *partial = Some(Output {
            status,
            stdout: Vec::new(),
            stderr,
        });
    }
    result
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn command() -> Command {
        #[cfg(unix)]
        {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "printf hello; printf why >&2; exit 3"]);
            cmd
        }
        #[cfg(not(unix))]
        {
            let mut cmd = Command::new("cmd");
            cmd.args([
                "/D",
                "/C",
                "<nul set /p =hello&<nul set /p =why>&2&exit /b 3",
            ]);
            cmd
        }
    }

    #[test]
    fn buffered_and_streamed_output_keep_status_and_both_streams() {
        let buffered = command().output_once_ended().unwrap();
        let mut bytes = Vec::new();
        let streamed = command().output_to_once_ended(&mut bytes).unwrap();
        assert_eq!(buffered.status.code(), Some(3));
        assert_eq!(streamed.status.code(), Some(3));
        assert_eq!(buffered.stdout, b"hello");
        assert_eq!(buffered.stderr, b"why");
        assert_eq!(bytes, buffered.stdout);
        assert_eq!(streamed.stderr, buffered.stderr);
        assert!(streamed.stdout.is_empty());
        assert!(
            Command::new("ouro-no-such-helper-for-test")
                .output_once_ended()
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn both_streams_are_drained_while_the_helper_runs() {
        let out = Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%0300000d' 7; printf '%0300000d' 8 >&2; exit 3",
            ])
            .output_once_ended()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout.len(), 300_000);
        assert_eq!(out.stderr.len(), 300_000);
        assert!(out.stdout.ends_with(b"07"));
        assert!(out.stderr.ends_with(b"08"));
    }

    /// Sleeping 5 ms between reads of a Mac's 8 KB socket buffer would take over 20 seconds.
    #[cfg(unix)]
    #[test]
    fn a_large_download_is_not_slowed_down() {
        let began = std::time::Instant::now();
        let mut got = Vec::new();
        let out = Command::new("head")
            .args(["-c", "33554432", "/dev/zero"])
            .output_to_once_ended(&mut got)
            .unwrap();
        assert!(out.status.success());
        assert_eq!(got.len(), 33_554_432);
        let took = began.elapsed();
        assert!(took < std::time::Duration::from_secs(15), "{took:?}");
    }

    #[cfg(unix)]
    #[test]
    fn only_a_helper_that_can_be_stopped_leaves_the_terminals_group() {
        let me = std::process::id();
        let groups = || {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", &format!("ps -o pgid= -p $$; ps -o pgid= -p {me}")]);
            cmd
        };
        let same = |out: Output| {
            let said = String::from_utf8(out.stdout).unwrap();
            let ids: Vec<_> = said.split_whitespace().collect();
            assert_eq!(ids.len(), 2, "{said}");
            ids[0] == ids[1]
        };
        assert!(same(groups().output_once_ended().unwrap()));
        let limit = std::time::Duration::from_secs(50);
        assert!(!same(groups().output_within(limit).unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_keeps_partial_output_without_waiting_for_inherited_writers() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf reply; printf why >&2; sleep 60 & touch \"$1\"; exec sleep 60",
            "partial-output",
        ])
        .arg(&ready);
        let mut partial = None;
        let began = std::time::Instant::now();
        let error = crate::ouro_cli::output_with_partial(
            &mut cmd,
            None,
            &|| ready.exists() || began.elapsed() >= std::time::Duration::from_secs(20),
            &mut partial,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let partial = partial.unwrap();
        assert_eq!(partial.stdout, b"reply");
        assert_eq!(partial.stderr, b"why");
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_and_a_failed_sink_stop_the_helper() {
        use std::time::{Duration, Instant};
        let out = capture(
            &mut Command::new("/bin/cat"),
            Some(zeroize::Zeroizing::new(b"input".to_vec())),
            &|| false,
            &mut None,
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"input");

        let until = Instant::now() + Duration::from_millis(50);
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "cat; sleep 60"]);
        let got = capture(
            &mut cmd,
            Some(zeroize::Zeroizing::new(vec![b'x'; 8 * 1024 * 1024])),
            &|| Instant::now() >= until,
            &mut None,
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::TimedOut);

        // The first `sleep` outlives the shell and holds its output open.
        let within = |limit| {
            Command::new("/bin/sh")
                .args(["-c", "printf hello; sleep 60 & sleep 0.5"])
                .output_within(limit)
        };
        let began = Instant::now();
        assert_eq!(within(Duration::from_secs(50)).unwrap().stdout, b"hello");
        assert!(began.elapsed() < Duration::from_secs(50));
        for limit in [Duration::ZERO, Duration::from_millis(20)] {
            let got = within(limit).unwrap_err();
            assert_eq!(got.kind(), io::ErrorKind::TimedOut);
        }

        struct Refuse;
        impl Write for Refuse {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("disk full"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let got = Command::new("/bin/sh")
            .args(["-c", "printf bytes; exec sleep 60"])
            .output_to_once_ended(&mut Refuse);
        assert_eq!(got.unwrap_err().to_string(), "disk full");
    }
}
