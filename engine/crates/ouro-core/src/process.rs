//! Output belongs to the helper that wrote it, not to an unrelated process holding its pipe.

use std::io::{self, Write};
use std::process::{Command, Output};

pub trait OutputOnceEnded {
    /// Reads all the helper wrote by its exit, without waiting for inherited writers to close.
    /// Standard input is empty. Does not wait for programs deliberately left running.
    fn output_once_ended(&mut self) -> io::Result<Output>;

    /// Like [`Self::output_once_ended`], but streams stdout to `to` rather than keeping it in memory.
    /// The returned output has empty stdout.
    fn output_to_once_ended(&mut self, to: &mut dyn Write) -> io::Result<Output>;
}

impl OutputOnceEnded for Command {
    fn output_once_ended(&mut self) -> io::Result<Output> {
        #[cfg(unix)]
        {
            capture(self, None, &|| false)
        }
        #[cfg(not(unix))]
        {
            self.stdin(std::process::Stdio::null()).output()
        }
    }

    fn output_to_once_ended(&mut self, to: &mut dyn Write) -> io::Result<Output> {
        #[cfg(unix)]
        {
            capture_into(self, None, &|| false, to)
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
) -> io::Result<Output> {
    let mut stdout = Vec::new();
    let mut out = capture_into(cmd, input, stop, &mut stdout)?;
    out.stdout = stdout;
    Ok(out)
}

#[cfg(unix)]
fn capture_into(
    cmd: &mut Command,
    input: Option<zeroize::Zeroizing<Vec<u8>>>,
    stop: &dyn Fn() -> bool,
    stdout: &mut dyn Write,
) -> io::Result<Output> {
    use std::io::{ErrorKind, Read};
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    if stop() {
        return Err(ErrorKind::TimedOut.into());
    }
    let (mut out, its_out) = UnixStream::pair()?;
    let (mut err, its_err) = UnixStream::pair()?;
    out.set_nonblocking(true)?;
    err.set_nonblocking(true)?;
    crate::hooks::own_process_group(cmd);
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
    let result = (|| {
        let mut stderr = Vec::new();
        let mut buf = [0; 8192];
        loop {
            ended = child.try_wait()?;
            if let Some(status) = ended {
                // Snapshot both queues before reading either: a surviving writer cannot extend
                // the drain, even if it writes continuously after the helper exited.
                let out_left = rustix::io::ioctl_fionread(&out)?;
                let err_left = rustix::io::ioctl_fionread(&err)?;
                io::copy(&mut (&mut out).take(out_left), stdout)?;
                io::copy(&mut (&mut err).take(err_left), &mut stderr)?;
                return Ok(Output {
                    status,
                    stdout: Vec::new(),
                    stderr,
                });
            }
            if stop() {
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
            for (stream, to) in [
                (&mut out, &mut *stdout),
                (&mut err, &mut stderr as &mut dyn Write),
            ] {
                match stream.read(&mut buf) {
                    Ok(0) => {}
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
                // Same check interval as ouro_cli's existing cancellation loop.
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    })();
    if result.is_err() && ended.is_none() {
        crate::hooks::kill_group(child.id());
        let _ = child.kill();
        // Keep ouro_cli's one-second reap allowance; a kernel wait cannot hold the caller.
        let until = Instant::now() + Duration::from_secs(1);
        while child.try_wait()?.is_none() {
            if Instant::now() >= until {
                std::thread::spawn(move || child.wait());
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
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

    #[cfg(unix)]
    #[test]
    fn cancellation_and_a_failed_sink_stop_the_helper() {
        use std::time::{Duration, Instant};
        let out = capture(
            &mut Command::new("/bin/cat"),
            Some(zeroize::Zeroizing::new(b"input".to_vec())),
            &|| false,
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
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::TimedOut);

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
            .args(["-c", "printf bytes; sleep 60"])
            .output_to_once_ended(&mut Refuse);
        assert_eq!(got.unwrap_err().to_string(), "disk full");
    }
}
