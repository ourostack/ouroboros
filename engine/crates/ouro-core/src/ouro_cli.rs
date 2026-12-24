//! Running another program, such as the installed `ouro`, with a limit on how long it may take.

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
    use std::io::{ErrorKind, Write};
    use std::process::Stdio;
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

    if stop() {
        return Err(ErrorKind::TimedOut.into());
    }
    cmd.env("PATH", crate::exec::tool_path());
    crate::exec::find_program(cmd);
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
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        // A child that exits without reading gets a broken pipe here; its status says why.
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let pid = child.id();
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    loop {
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(out) => return out,
            Err(RecvTimeoutError::Timeout) if !stop() => {}
            Err(_) => {
                crate::hooks::kill_group(pid);
                // The thread reaps it, at once unless something it started left the group.
                let _ = rx.recv_timeout(Duration::from_secs(1));
                return Err(ErrorKind::TimedOut.into());
            }
        }
    }
}

/// What to say when `ouro` couldn't start for want of Node, which its launcher says on stderr.
pub fn no_node(stderr: &[u8]) -> Option<&'static str> {
    stderr
        .starts_with(b"ouro needs Node ")
        .then_some("`ouro` can't start: it needs Node 22 or newer, and none was found")
}
