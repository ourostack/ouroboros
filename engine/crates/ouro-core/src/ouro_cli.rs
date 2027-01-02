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

#[cfg(unix)]
fn capture(
    cmd: &mut Command,
    input: Option<Zeroizing<Vec<u8>>>,
    stop: &dyn Fn() -> bool,
    partial: &mut Option<std::process::Output>,
) -> std::io::Result<std::process::Output> {
    crate::process::capture(cmd, input, stop, partial)
}

#[cfg(not(unix))]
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
                *partial = rx
                    .recv_timeout(Duration::from_secs(1))
                    .ok()
                    .and_then(Result::ok);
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

/// `text` as one word of a command to paste into a shell here: as it is when that is safe, else quoted.
pub fn shell_word(text: &str) -> String {
    if cfg!(windows) {
        windows_word(text)
    } else {
        posix_word(text)
    }
}

/// `path` as one word of a command to paste into a shell here.
pub fn path_word(path: &Path) -> String {
    shell_word(&path.display().to_string())
}

/// `text` as one word for a Mac's or Linux's shell, such as one reached over SSH.
pub fn posix_word(text: &str) -> String {
    if is_bare(text, "/._-:@%+=,") {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// `text` as one word for PowerShell, Command Prompt and Git Bash. All three take double quotes, and
/// Command Prompt takes no others. A bare backslash is an escape in Git Bash, which also halves a
/// quoted pair, so a network path works only in the other two.
fn windows_word(text: &str) -> String {
    if is_bare(text, "/._-:+") {
        return text.to_string();
    }
    if text.contains(['$', '`', '"', '\u{201c}', '\u{201d}', '\u{201e}']) {
        // PowerShell reads these inside double quotes, and nothing suits it and Command Prompt.
        // It takes curly single quotes for straight ones.
        let mut quoted = String::from("'");
        for c in text.chars() {
            quoted.push(c);
            if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
                quoted.push(c);
            }
        }
        return quoted + "'";
    }
    // A program reads a backslash before the closing quote as part of it, unless there are two.
    let ending = text.len() - text.trim_end_matches('\\').len();
    format!("\"{text}{}\"", "\\".repeat(ending))
}

/// `program` as the first word of a command to paste into a shell here. PowerShell prints a first word
/// that starts with a quote instead of running it, so on Windows only the folders that need quotes get them.
pub fn program_word(program: &Path) -> String {
    if cfg!(windows) {
        // A first word that names a drive or a server never starts with a quote.
        let whole = std::path::absolute(program).unwrap_or_else(|_| program.to_path_buf());
        windows_program(&whole.display().to_string())
    } else {
        path_word(program)
    }
}

fn windows_program(program: &str) -> String {
    let folders = program.split(['\\', '/']).map(|name| match name {
        "" => String::new(),
        name => windows_word(name),
    });
    folders.collect::<Vec<_>>().join("\\")
}

fn is_bare(text: &str, also: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || also.contains(c))
}

/// The name `ouro --agent` takes for the agent whose bundle is at `root`, quoted for a shell. It is
/// the folder's name, which `name` in agent.json needn't match.
pub fn agent_word(root: &Path) -> String {
    shell_word(&root.file_stem().unwrap_or_default().to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::{agent_word, posix_word, program_word, windows_program, windows_word};
    use std::path::Path;

    #[test]
    fn a_word_is_quoted_for_the_shells_of_its_system() {
        for (text, posix, windows) in [
            ("ada", "ada", "ada"),
            ("my agent", "'my agent'", "\"my agent\""),
            ("", "''", "\"\""),
            ("a@b", "a@b", "\"a@b\""),
            (r"C:\b\ada.ouro", r"'C:\b\ada.ouro'", r#""C:\b\ada.ouro""#),
            (r"C:\my b\", r"'C:\my b\'", r#""C:\my b\\""#),
            (r"C:\O'Neil", r"'C:\O'\''Neil'", r#""C:\O'Neil""#),
            (r"C:\$a'b", r"'C:\$a'\''b'", r"'C:\$a''b'"),
        ] {
            assert_eq!(posix_word(text), posix);
            assert_eq!(windows_word(text), windows);
        }
        assert_eq!(
            windows_program(r"C:\my b\ouro-v2.exe"),
            r#"C:\"my b"\ouro-v2.exe"#
        );
        assert_eq!(
            windows_program("C:/my b/ouro-v2.exe"),
            r#"C:\"my b"\ouro-v2.exe"#
        );
        if cfg!(windows) {
            let relative = program_word(Path::new("my b/ouro-v2.exe"));
            assert!(relative.ends_with(r#"\"my b"\ouro-v2.exe"#), "{relative}");
        }
    }

    #[test]
    fn an_agent_is_named_by_its_folder_and_quoted_when_it_must_be() {
        assert_eq!(agent_word(Path::new("/b/ada.ouro")), "ada");
        let quoted = if cfg!(windows) {
            "\"my agent\""
        } else {
            "'my agent'"
        };
        assert_eq!(agent_word(Path::new("/b/my agent.ouro")), quoted);
    }
}
