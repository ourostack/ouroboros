//! Running another program, such as the installed `ouro`, with a limit on how long it may take.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

// 1s: #5578 implementation worker, 2027-01-01; preserve the existing helper retirement
// allowance so a delayed reap cannot block its caller (an estimate).
const RETIRE_GRACE: Duration = Duration::from_secs(1);

/// Runs `cmd`, found on [`crate::exec::tool_path`], stopping it and all it started at
/// `deadline` (`TimedOut`).
pub fn output_by(
    cmd: &mut Command,
    deadline: Option<Instant>,
) -> std::io::Result<std::process::Output> {
    output_until(cmd, &|| deadline.is_some_and(|end| Instant::now() >= end))
}

/// Runs `cmd`, stopping it and all it started once `stop` says so (`TimedOut`).
pub fn output_until(
    cmd: &mut Command,
    stop: &dyn Fn() -> bool,
) -> std::io::Result<std::process::Output> {
    output_fed_until(cmd, None, stop)
}

/// [`output_until`], with `input` on the child's stdin (wiped once written) instead of nothing.
pub fn output_fed_until(
    cmd: &mut Command,
    input: Option<Zeroizing<Vec<u8>>>,
    stop: &dyn Fn() -> bool,
) -> std::io::Result<std::process::Output> {
    output_with_partial(cmd, input, stop, &mut None)
}

/// Like [`output_fed_until`], but returns any output collected while reaping a stopped
/// process through `partial`. The result is still `TimedOut`, even if the process exited.
pub fn output_with_partial(
    cmd: &mut Command,
    input: Option<Zeroizing<Vec<u8>>>,
    stop: &dyn Fn() -> bool,
    partial: &mut Option<std::process::Output>,
) -> std::io::Result<std::process::Output> {
    *partial = None;
    if stop() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    cmd.env("PATH", crate::exec::tool_path());
    crate::exec::find_program(cmd);
    capture(cmd, input, stop, partial)
}

/// The vault's Linux fixture supplies an absolute stand-in and its own isolated PATH.
#[cfg(all(target_os = "linux", feature = "stand-in"))]
pub fn output_for_stand_in(
    cmd: &mut Command,
    input: Option<Zeroizing<Vec<u8>>>,
    stop: &dyn Fn() -> bool,
) -> std::io::Result<std::process::Output> {
    if stop() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    let program = Path::new(cmd.get_program());
    if program == Path::new("/usr/bin/python3") {
        cmd.env_clear();
    } else if !program.is_absolute()
        || !cmd.get_envs().any(|(key, value)| {
            key == "PATH" && value == program.parent().map(std::path::Path::as_os_str)
        })
    {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    capture(cmd, input, stop, &mut None)
}

fn capture(
    cmd: &mut Command,
    input: Option<Zeroizing<Vec<u8>>>,
    stop: &dyn Fn() -> bool,
    partial: &mut Option<std::process::Output>,
) -> std::io::Result<std::process::Output> {
    capture_with_owner(
        cmd,
        input,
        stop,
        partial,
        crate::hooks::child_identity,
        |mut child| child.wait(),
    )
}

fn capture_with_owner(
    cmd: &mut Command,
    input: Option<Zeroizing<Vec<u8>>>,
    stop: &dyn Fn() -> bool,
    partial: &mut Option<std::process::Output>,
    identify: impl FnOnce(&std::process::Child) -> std::io::Result<crate::hooks::ChildIdentity>,
    reap: impl FnOnce(std::process::Child) -> std::io::Result<std::process::ExitStatus> + Send + 'static,
) -> std::io::Result<std::process::Output> {
    use std::io::{ErrorKind, Write};
    use std::process::Stdio;
    use std::sync::mpsc::{RecvTimeoutError, channel};

    crate::hooks::own_process_group(cmd);
    let mut child = cmd
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let identity = match identify(&child) {
        Ok(identity) => identity,
        Err(error) => {
            let killed = child.kill();
            let reaped = reap_owned(child, reap);
            let status = reaped.recv_timeout(RETIRE_GRACE);
            let context = match (killed, status) {
                (Err(cleanup), _) | (_, Ok(Err(cleanup))) => {
                    format!("cleanup was not confirmed: {cleanup}")
                }
                (_, Err(_)) => "reaping remains pending".into(),
                _ => "the launcher was reaped; descendant cleanup could not be confirmed".into(),
            };
            return Err(std::io::Error::new(
                error.kind(),
                format!("could not identify helper ({error}); {context}"),
            ));
        }
    };
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        // A child that exits without reading gets a broken pipe here; its status says why.
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let result = std::thread::scope(|scope| {
            let stdout = scope.spawn(|| read_output(stdout));
            let stderr = read_output(stderr);
            stdout
                .join()
                .map_err(|_| std::io::Error::other("stdout reader panicked"))?
                .and_then(|stdout| stderr.map(|stderr| (stdout, stderr)))
        });
        let _ = tx.send(result);
    });
    let mut output = None;
    loop {
        if output.is_none() {
            match rx.recv_timeout(Duration::from_millis(5)) {
                Ok(Ok(bytes)) => output = Some(bytes),
                Ok(Err(error)) => {
                    return Err(retire_on_error(child, &identity, reap, error));
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(retire_on_error(
                        child,
                        &identity,
                        reap,
                        std::io::Error::other("output reader disconnected"),
                    ));
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
        let status = match crate::hooks::peek_child(&mut child) {
            Ok(status) => status,
            Err(error) => {
                return Err(retire_on_error(child, &identity, reap, error));
            }
        };
        if status.is_some()
            && let Some((stdout, stderr)) = output.take()
        {
            return child.wait().map(|status| std::process::Output {
                status,
                stdout,
                stderr,
            });
        }
        if stop() {
            let until = Instant::now() + RETIRE_GRACE;
            let reaped = retire_output(child, &identity, reap).map_err(|error| {
                std::io::Error::new(
                    ErrorKind::TimedOut,
                    format!("helper timed out; cleanup was not confirmed: {error}"),
                )
            })?;
            let bytes = output.or_else(|| {
                rx.recv_timeout(until.saturating_duration_since(Instant::now()))
                    .ok()
                    .and_then(Result::ok)
            });
            let status = match reaped.recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(Ok(status)) => Some(status),
                Ok(Err(error)) => {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        format!("helper timed out; reap was not confirmed: {error}"),
                    ));
                }
                Err(_) => None,
            };
            if let Some((stdout, stderr)) = bytes {
                *partial = status.map(|status| std::process::Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            return Err(ErrorKind::TimedOut.into());
        }
    }
}

fn read_output(pipe: Option<impl std::io::Read>) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

fn retire_output(
    mut child: std::process::Child,
    identity: &crate::hooks::ChildIdentity,
    reap: impl FnOnce(std::process::Child) -> std::io::Result<std::process::ExitStatus> + Send + 'static,
) -> std::io::Result<std::sync::mpsc::Receiver<std::io::Result<std::process::ExitStatus>>> {
    let stopped = crate::hooks::signal_process_group(&mut child, identity);
    let rx = reap_owned(child, reap);
    stopped.map(|_| rx)
}

fn reap_owned(
    child: std::process::Child,
    reap: impl FnOnce(std::process::Child) -> std::io::Result<std::process::ExitStatus> + Send + 'static,
) -> std::sync::mpsc::Receiver<std::io::Result<std::process::ExitStatus>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(reap(child));
    });
    rx
}

fn retire_on_error(
    child: std::process::Child,
    identity: &crate::hooks::ChildIdentity,
    reap: impl FnOnce(std::process::Child) -> std::io::Result<std::process::ExitStatus> + Send + 'static,
    error: std::io::Error,
) -> std::io::Error {
    match retire_output(child, identity, reap) {
        Ok(_) => error,
        Err(cleanup) => std::io::Error::new(
            error.kind(),
            format!("{error}; cleanup was not confirmed: {cleanup}"),
        ),
    }
}
/// What to say when `ouro` couldn't start for want of Node, which its launcher says on stderr.
pub fn no_node(stderr: &[u8]) -> Option<&'static str> {
    stderr
        .starts_with(b"ouro needs Node ")
        .then_some("`ouro` can't start: it needs Node 22 or newer, and none was found")
}

/// `text` as one shell word: as it is when that is safe, else in single quotes.
pub fn shell_word(text: &str) -> String {
    let safe = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:@%+=,".contains(c));
    if safe {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// The name `ouro --agent` takes for the agent whose bundle is at `root`, quoted for a shell. It is
/// the folder's name, which `name` in agent.json needn't match.
pub fn agent_word(root: &Path) -> String {
    shell_word(&root.file_stem().unwrap_or_default().to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::agent_word;
    use std::path::Path;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn escaped_workers_output_until_returns_before_a_delayed_owned_reap() {
        use std::time::Duration;
        for failed_identity in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let leader = dir.path().join("leader");
            let mut cmd = std::process::Command::new("/usr/bin/perl");
            cmd.args(["-e", "alarm 12; open my $f, '>', $ARGV[0] or die $!; print $f \"$$\\n\"; close $f; sleep 12;"])
            .arg(&leader);
            let until = std::time::Instant::now() + Duration::from_secs(8);
            let (tx, rx) = std::sync::mpsc::channel();
            let selected = std::sync::Mutex::new(None);
            let result = super::capture_with_owner(
                &mut cmd,
                None,
                &|| {
                    let stop = leader.exists() || std::time::Instant::now() >= until;
                    if stop {
                        selected
                            .lock()
                            .unwrap()
                            .get_or_insert_with(std::time::Instant::now);
                    }
                    stop
                },
                &mut None,
                |child| {
                    if failed_identity {
                        selected
                            .lock()
                            .unwrap()
                            .get_or_insert_with(std::time::Instant::now);
                        Err(rustix::io::Errno::MFILE.into())
                    } else {
                        crate::hooks::child_identity(child)
                    }
                },
                move |mut child| {
                    // Delay only the owned reaper, never an actual filesystem or another process.
                    std::thread::sleep(Duration::from_secs(3));
                    let pid = child.id();
                    let status = child.wait();
                    tx.send((pid, status.is_ok())).unwrap();
                    status
                },
            );
            let elapsed = selected.lock().unwrap().as_ref().unwrap().elapsed();
            let (pid, reaped) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(reaped);
            let error = result.unwrap_err();
            if failed_identity {
                assert!(error.to_string().contains("could not identify helper"));
            } else {
                assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            }
            assert!(
                elapsed < Duration::from_secs(3),
                "caller waited {elapsed:?} for reaping"
            );
            eprintln!("test-owned delayed reaper launcher={pid}, reaped={reaped}");
        }
    }

    #[test]
    fn an_agent_is_named_by_its_folder_and_quoted_when_it_must_be() {
        assert_eq!(agent_word(Path::new("/b/ada.ouro")), "ada");
        assert_eq!(agent_word(Path::new("/b/my agent.ouro")), "'my agent'");
    }
}
