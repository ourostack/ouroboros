//! Running another program, such as the installed `ouro`, with a limit on how long it may take.

use std::path::Path;
use std::process::Command;
use std::time::Instant;
use zeroize::Zeroizing;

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
    use std::io::{ErrorKind, Write};
    use std::process::Stdio;
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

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
    let identity = match crate::hooks::child_identity(&child) {
        Ok(identity) => identity,
        Err(error) => {
            crate::hooks::kill_group(child.id());
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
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
                    stop_output(&mut child, &identity);
                    return Err(error);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    stop_output(&mut child, &identity);
                    return Err(std::io::Error::other("output reader disconnected"));
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
        let status = match crate::hooks::peek_child(&mut child) {
            Ok(status) => status,
            Err(error) => {
                stop_output(&mut child, &identity);
                return Err(error);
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
            stop_output(&mut child, &identity);
            let bytes = output.or_else(|| {
                rx.recv_timeout(Duration::from_secs(1))
                    .ok()
                    .and_then(Result::ok)
            });
            if let Some((stdout, stderr)) = bytes {
                *partial = child.wait().ok().map(|status| std::process::Output {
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

fn stop_output(child: &mut std::process::Child, identity: &crate::hooks::ChildIdentity) {
    #[cfg(windows)]
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    crate::hooks::stop_process_group(child, identity);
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

    #[test]
    fn an_agent_is_named_by_its_folder_and_quoted_when_it_must_be() {
        assert_eq!(agent_word(Path::new("/b/ada.ouro")), "ada");
        assert_eq!(agent_word(Path::new("/b/my agent.ouro")), "'my agent'");
    }
}
