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
    if stop() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    cmd.env("PATH", crate::exec::tool_path());
    crate::exec::find_program(cmd);
    capture(cmd, input, stop)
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
    capture(cmd, input, stop)
}

fn capture(
    cmd: &mut Command,
    input: Option<Zeroizing<Vec<u8>>>,
    stop: &dyn Fn() -> bool,
) -> std::io::Result<std::process::Output> {
    crate::hooks::own_process_group(cmd);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let ended = crate::exec::Started::new(cmd, input)?.finish(&mut stdout, &mut stderr, stop)?;
    Ok(std::process::Output {
        status: ended.status,
        stdout,
        stderr,
    })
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
