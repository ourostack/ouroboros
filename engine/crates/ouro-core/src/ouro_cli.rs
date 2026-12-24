//! Running the installed `ouro` for what only it can do, such as opening an agent's vault with
//! this machine's saved unlock. The daemon and the senses share it.

use std::path::{Path, PathBuf};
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

/// The `ouro` that reads the vault of the agent in `bundle`, and the name it knows the agent by.
/// `None` for an agent without a vault.
pub fn vault_cli(bundle: &Path) -> Option<(PathBuf, String)> {
    let agent = std::fs::read_to_string(bundle.join("agent.json")).ok()?;
    let agent: serde_json::Value = serde_json::from_str(&agent).ok()?;
    agent["vault"]["email"].as_str()?;
    // `ouro` knows an agent by its folder there, so for any other bundle it would open the wrong
    // agent's vault.
    let home = std::env::home_dir()?;
    let name = bundle.file_name()?.to_str()?.strip_suffix(".ouro")?;
    let theirs = home.join("AgentBundles").join(format!("{name}.ouro"));
    if theirs.canonicalize().ok()? != bundle.canonicalize().ok()? {
        return None;
    }
    let ouro = Some(home.join(".ouro-cli/bin/ouro")).filter(|p| p.exists());
    Some((ouro.unwrap_or_else(|| "ouro".into()), name.into()))
}

/// The `code:` line `ouro` wrote to stderr, and nothing else it said.
pub fn said_code(stderr: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .find_map(|line| line.trim().strip_prefix("code: ").map(str::to_owned))
}

/// What to say when `ouro` couldn't start for want of Node, which its launcher says on stderr.
pub fn no_node(stderr: &[u8]) -> Option<&'static str> {
    stderr
        .starts_with(b"ouro needs Node ")
        .then_some("`ouro` can't start: it needs Node 22 or newer, and none was found")
}

/// The answers `ouro` words itself.
const VAULT_ANSWERS: [&str; 3] = [
    "the vault server's login limit is used up",
    "username or password is incorrect",
    "the saved API key (client_id and client_secret) was rejected",
];

/// What the vault answered, such as `HTTP 429`, or that it is locked. `ouro` writes an answer as
/// `vault login for <account> failed: <answer>`. The server's own words after a status could repeat
/// what was sent to it, so they are not passed on, and neither is any other line.
fn vault_said(stderr: &[u8]) -> Option<String> {
    let said = String::from_utf8_lossy(stderr);
    said.lines().find_map(|line| {
        if line.starts_with("Ouro credential vault is locked") {
            return Some("the vault is locked on this machine".into());
        }
        let (_, answer) = line.strip_prefix("vault ")?.split_once(" failed: ")?;
        if VAULT_ANSWERS.iter().any(|known| answer.starts_with(known)) {
            return Some(answer.trim().into());
        }
        let status = answer.strip_prefix("HTTP ")?.get(..3)?;
        match status.parse::<u16>().ok()? {
            429 => Some("HTTP 429 (too many requests)".into()),
            status => Some(format!("HTTP {status}")),
        }
    })
}

/// Why `asked` could not do `what`.
pub fn refusal(stderr: &[u8], asked: &str, what: &str) -> String {
    if let Some(why) = no_node(stderr) {
        return why.into();
    }
    match said_code(stderr).as_deref() {
        // An `ouro` from before this command. `self-update` leaves a stopped v1 daemon stopped;
        // `ouro up` would start it.
        Some("unknown-door" | "usage") => {
            format!("the installed `ouro` is too old to {what}; update it with `ouro self-update`")
        }
        Some(code) => match vault_said(stderr) {
            Some(answer) => format!("{asked} could not {what} ({code}): {answer}"),
            None => format!("{asked} could not {what} ({code})"),
        },
        None => format!("{asked} could not {what}"),
    }
}
