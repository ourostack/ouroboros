//! How a secret gets into a command: typed at a prompt that doesn't show it, or read from a file or
//! a pipe. Never from the command line, which every process on the machine can read.

#[cfg(unix)]
use crate::chat_render::RawTerminal;
use std::io::{Read, Write};
use zeroize::{Zeroize, Zeroizing};

pub(crate) type Secret = Zeroizing<String>;

/// Why nobody answered a question.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotAsked {
    /// No person is at a terminal here.
    NoTerminal,
    /// They pressed Ctrl-C, or the terminal went away.
    Stopped,
    /// They typed something that can't be in an answer, such as an arrow key.
    Unusable,
}

/// The most a typed answer or a file may hold. Ouro Node's own limit for a piped secret
/// (64 KiB: Copilot 2026-12-22, room for multiline keys; conservative guess).
const MOST: usize = 64 * 1024;

/// Asks `question` on the terminal itself, so it works with the input or output in a pipe, and
/// shows nothing of the answer.
#[cfg(unix)]
pub(crate) fn ask_unseen(question: &str) -> Result<Secret, NotAsked> {
    let raw = RawTerminal::enter().ok_or(NotAsked::NoTerminal)?;
    let keys = raw.keys().ok_or(NotAsked::NoTerminal)?;
    let mut screen = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .map_err(|_| NotAsked::NoTerminal)?;
    let _ = screen.write_all(question.as_bytes());
    let answer = typed(keys);
    let _ = screen.write_all(b"\r\n");
    answer
}

/// As on Unix, through PowerShell, which every Windows has and which can hide what is typed.
#[cfg(windows)]
pub(crate) fn ask_unseen(question: &str) -> Result<Secret, NotAsked> {
    use base64::Engine;
    use std::io::IsTerminal;
    use std::process::{Command, Stdio};
    const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; $s = Read-Host -AsSecureString; \
        $p = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($s); \
        $t = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($p); \
        [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($p); \
        [Console]::Out.Write([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($t)))";
    if !std::io::stdin().is_terminal() {
        return Err(NotAsked::NoTerminal);
    }
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let folder = std::path::Path::new(&system).join(r"System32\WindowsPowerShell\v1.0");
    let mut screen = std::fs::OpenOptions::new()
        .write(true)
        .open("CONOUT$")
        .map_err(|_| NotAsked::NoTerminal)?;
    let _ = screen.write_all(question.as_bytes());
    let said = Command::new(folder.join("powershell.exe"))
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            SCRIPT,
        ])
        .stdin(Stdio::inherit())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| NotAsked::NoTerminal)?;
    let sealed = Zeroizing::new(said.stdout);
    if !said.status.success() {
        return Err(NotAsked::Stopped);
    }
    let answer = base64::engine::general_purpose::STANDARD
        .decode(&*sealed)
        .map_err(|_| NotAsked::Unusable)?;
    text(answer).ok_or(NotAsked::Unusable)
}

/// What is typed on `keys` up to Enter, with the terminal showing and deciding nothing.
#[cfg_attr(windows, allow(dead_code, reason = "PowerShell reads the keys there"))]
fn typed(mut keys: impl Read) -> Result<Secret, NotAsked> {
    // With all its room from the start, so no part of it is left behind as it grows.
    let mut answer = Zeroizing::new(Vec::with_capacity(MOST));
    let mut key = Zeroizing::new([0u8]);
    loop {
        match keys.read(&mut *key) {
            Ok(1) => {}
            _ => return Err(NotAsked::Stopped),
        }
        match key[0] {
            b'\r' | b'\n' => break,
            // Ctrl-C and Ctrl-D.
            3 | 4 => return Err(NotAsked::Stopped),
            // Backspace, which takes a whole letter.
            8 | 127 => while answer.pop().is_some_and(|byte| byte & 0xC0 == 0x80) {},
            // Ctrl-U.
            21 => answer.clear(),
            0..=31 => return Err(NotAsked::Unusable),
            _ if answer.len() == MOST => return Err(NotAsked::Unusable),
            byte => answer.push(byte),
        }
    }
    text(std::mem::take(&mut *answer)).ok_or(NotAsked::Unusable)
}

/// Asks `question` and shows the answer as it is typed, for what is no secret.
pub(crate) fn ask(question: &str) -> Result<String, NotAsked> {
    use std::io::BufRead;
    let (keys, screen) = match cfg!(windows) {
        true => ("CONIN$", "CONOUT$"),
        false => ("/dev/tty", "/dev/tty"),
    };
    let none = |_| NotAsked::NoTerminal;
    let keys = std::fs::File::open(keys).map_err(none)?;
    let mut screen = std::fs::OpenOptions::new()
        .write(true)
        .open(screen)
        .map_err(none)?;
    screen.write_all(question.as_bytes()).map_err(none)?;
    let mut answer = String::new();
    match std::io::BufReader::new(keys).read_line(&mut answer) {
        Ok(read) if read > 0 => Ok(answer.trim().to_owned()),
        _ => Err(NotAsked::Stopped),
    }
}

fn text(bytes: Vec<u8>) -> Option<Secret> {
    String::from_utf8(bytes)
        .map(Zeroizing::new)
        .map_err(|e| e.into_bytes().zeroize())
        .ok()
}

/// The secret in `file`, without the space around it. `/dev/stdin` is this process's input on
/// every system. `flag` is the option that named the file.
pub(crate) fn from_file(flag: &str, file: &str, stdin: &mut dyn Read) -> Result<Secret, String> {
    let couldnt = |e: std::io::Error| format!("couldn't read {flag} {file}: {e}");
    let bytes = match file {
        "/dev/stdin" => read_all(stdin),
        file => std::fs::File::open(file).and_then(|mut file| read_all(&mut file)),
    };
    let bytes = bytes.map_err(couldnt)?;
    // Windows PowerShell's `>` writes UTF-16, which starts with these two bytes.
    let whole = match bytes.strip_prefix(&[0xFF, 0xFE]) {
        Some(wide) => {
            let pairs = wide
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]));
            let units: Zeroizing<Vec<u16>> = Zeroizing::new(pairs.collect());
            String::from_utf16(&units).ok().map(Zeroizing::new)
        }
        None => std::str::from_utf8(&bytes)
            .ok()
            .map(|text| Zeroizing::new(text.to_owned())),
    };
    let whole = whole.ok_or_else(|| format!("{flag} {file} is not text"))?;
    let value = whole.trim_start_matches('\u{feff}').trim();
    if value.is_empty() {
        return Err(format!("{flag} {file} is empty"));
    }
    Ok(Zeroizing::new(value.to_owned()))
}

/// The secret piped into `flag`, exactly as it came but for one line break at its end.
pub(crate) fn from_pipe(flag: &str, stdin: &mut dyn Read) -> Result<Secret, String> {
    let bytes = read_all(stdin).map_err(|e| format!("couldn't read {flag}: {e}"))?;
    let whole = std::str::from_utf8(&bytes)
        .ok()
        .filter(|t| !t.contains('\0'));
    let whole = whole.ok_or_else(|| format!("{flag} takes UTF-8 text without NUL bytes"))?;
    let value = whole.strip_suffix('\n').unwrap_or(whole);
    let value = match whole.len() == value.len() {
        true => value,
        false => value.strip_suffix('\r').unwrap_or(value),
    };
    if value.trim().is_empty() {
        return Err(format!("nothing was piped into {flag}"));
    }
    Ok(Zeroizing::new(value.to_owned()))
}

fn read_all(from: &mut dyn Read) -> std::io::Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(MOST + 1));
    from.take(MOST as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MOST {
        return Err(std::io::Error::other("it holds more than 64 KiB"));
    }
    Ok(bytes)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn typing_ends_at_enter_and_can_be_mended_or_stopped() {
        let said = |keys: &str| typed(keys.as_bytes()).map(|answer| answer.to_string());
        assert_eq!(said("a b\rrest").unwrap(), "a b");
        assert_eq!(said("ax\u{7f}b\n").unwrap(), "ab");
        assert_eq!(said("a\u{fc}\u{8}b\r").unwrap(), "ab");
        assert_eq!(said("\u{7f}wrong\u{15}right\r").unwrap(), "right");
        assert_eq!(said("\r").unwrap(), "");
        assert_eq!(said("a\u{3}"), Err(NotAsked::Stopped));
        assert_eq!(said("cut off"), Err(NotAsked::Stopped));
        assert_eq!(said("a\u{1b}[A\r"), Err(NotAsked::Unusable));
        assert_eq!(said(&"a".repeat(MOST + 1)), Err(NotAsked::Unusable));
    }

    #[test]
    fn a_file_gives_its_text_without_the_space_around_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secret");
        let read = |bytes: &[u8]| {
            std::fs::write(&file, bytes).unwrap();
            let file = file.to_str().unwrap();
            from_file("--secret-file", file, &mut std::io::empty()).map(|s| s.to_string())
        };
        assert_eq!(read(b" a b \r\n").unwrap(), "a b");
        assert_eq!(read(b"\xEF\xBB\xBFa\n").unwrap(), "a");
        assert_eq!(read(b"\xFF\xFEa\0\xFC\0\r\0\n\0").unwrap(), "a\u{fc}");
        assert!(read(b" \n").unwrap_err().ends_with("is empty"));
        assert!(read(b"\xFF\x00").unwrap_err().ends_with("is not text"));
        assert!(read(&[b'a'; MOST + 1]).unwrap_err().contains("64 KiB"));
        let piped = from_file("--secret-file", "/dev/stdin", &mut &b"piped\n"[..]);
        assert_eq!(*piped.unwrap(), "piped");
    }

    #[test]
    fn a_pipe_gives_exactly_what_came_but_for_one_line_break() {
        let read = |mut bytes: &[u8]| {
            from_pipe("--secret-stdin", &mut bytes).map(|secret| secret.to_string())
        };
        assert_eq!(read(b" a \n\n").unwrap(), " a \n");
        assert_eq!(read(b"a\r\n").unwrap(), "a");
        assert_eq!(read(b"a\r").unwrap(), "a\r");
        for wrong in [&b""[..], b" \n", b"a\0b", b"\xFF"] {
            assert!(read(wrong).is_err(), "{wrong:?}");
        }
    }
}
