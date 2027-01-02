//! Asking the person at the terminal, when there is one.
//!
//! The answers come from the terminal itself and never from standard input, which the process
//! already holds and which may carry something else. Questions go to standard error, so what a
//! command answers stays alone on standard output.

use crate::chat::RawTerminal;
use std::io::{BufRead, BufReader, IsTerminal, Read};
use std::process::{Command, Stdio};
use zeroize::Zeroizing;

/// Why there is no answer: they pressed Ctrl-C or Ctrl-D, or the terminal can't be read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Left(pub String);

pub(crate) trait Person {
    /// Whether somebody is there to answer.
    fn is_there(&self) -> bool;
    /// What they typed, without the spaces around it.
    fn answer(&self, question: &str) -> Result<String, Left>;
    /// The same, for a secret: it isn't shown as they type.
    fn secret(&self, question: &str) -> Result<Zeroizing<String>, Left>;
}

/// Whoever is at the terminal this runs in.
pub(crate) struct AtTerminal {
    /// Somebody reads what it prints. A program that asked for JSON isn't a person.
    pub watched: bool,
}

const TERMINAL: &str = if cfg!(windows) { "CONIN$" } else { "/dev/tty" };

fn gone() -> Left {
    Left("nothing was typed".into())
}

fn unread(e: impl std::fmt::Display) -> Left {
    Left(format!("the terminal can't be read: {e}"))
}

impl Person for AtTerminal {
    fn is_there(&self) -> bool {
        self.watched && std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
    }

    fn answer(&self, question: &str) -> Result<String, Left> {
        crate::printing::print(std::io::stderr(), question);
        let terminal = std::fs::File::open(TERMINAL).map_err(unread)?;
        let mut line = String::new();
        match BufReader::new(terminal).read_line(&mut line) {
            Ok(0) => Err(gone()),
            Ok(_) => Ok(line.trim().to_string()),
            Err(e) => Err(unread(e)),
        }
    }

    fn secret(&self, question: &str) -> Result<Zeroizing<String>, Left> {
        crate::printing::print(std::io::stderr(), question);
        let typed = if cfg!(windows) {
            on_windows()
        } else {
            let raw = RawTerminal::enter()
                .ok_or_else(|| unread("`stty` can't keep what is typed from showing"))?;
            let keys = raw.keys().ok_or_else(|| unread("it is gone"))?;
            unseen(keys)
        };
        // Their Return isn't shown either.
        crate::printing::print(std::io::stderr(), "\n");
        typed
    }
}

/// PowerShell asks there, because nothing else on Windows reads a line without showing it.
fn on_windows() -> Result<Zeroizing<String>, Left> {
    let ask = "$s = Read-Host -AsSecureString; \
               [Console]::OutputEncoding = [Text.Encoding]::UTF8; \
               [Console]::Write((New-Object Net.NetworkCredential('', $s)).Password)";
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command", ask])
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .map_err(unread)?;
    if !out.status.success() {
        return Err(gone());
    }
    let typed = Zeroizing::new(String::from_utf8(out.stdout).map_err(unread)?);
    Ok(Zeroizing::new(typed.trim().to_string()))
}

/// The line typed on a terminal that shows nothing and leaves each key to whoever reads.
fn unseen(keys: impl Read) -> Result<Zeroizing<String>, Left> {
    let mut typed = Zeroizing::new(Vec::new());
    for key in keys.bytes() {
        match key.map_err(unread)? {
            b'\r' | b'\n' => {
                let typed = std::str::from_utf8(&typed).map_err(unread)?;
                return Ok(Zeroizing::new(typed.trim().to_string()));
            }
            // Ctrl-C, and Ctrl-D before anything else.
            3 => return Err(gone()),
            4 if typed.is_empty() => return Err(gone()),
            // Backspace takes a whole character.
            8 | 127 => while typed.pop().is_some_and(|byte| byte & 0xc0 == 0x80) {},
            // Ctrl-U
            21 => typed.clear(),
            byte => typed.push(byte),
        }
    }
    // The terminal closed on half a secret.
    Err(gone())
}

/// Answers each question with the next line, and keeps what was asked.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Scripted {
    pub answers: std::cell::RefCell<std::collections::VecDeque<&'static str>>,
    pub asked: std::cell::RefCell<Vec<String>>,
}

#[cfg(test)]
impl Scripted {
    pub(crate) fn who_says(answers: &[&'static str]) -> Self {
        Self {
            answers: std::cell::RefCell::new(answers.iter().copied().collect()),
            asked: Default::default(),
        }
    }
}

#[cfg(test)]
impl Person for Scripted {
    fn is_there(&self) -> bool {
        !self.answers.borrow().is_empty() || !self.asked.borrow().is_empty()
    }
    fn answer(&self, question: &str) -> Result<String, Left> {
        self.asked.borrow_mut().push(question.into());
        let next = self.answers.borrow_mut().pop_front();
        next.map(str::to_string).ok_or_else(gone)
    }
    fn secret(&self, question: &str) -> Result<Zeroizing<String>, Left> {
        self.answer(&format!("(unseen) {question}"))
            .map(Zeroizing::new)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_the_line_as_it_was_corrected() {
        let typed = |keys: &[u8]| unseen(keys).map(|typed| typed.to_string());
        assert_eq!(typed(b"tvly-1\rleft").unwrap(), "tvly-1");
        assert_eq!(typed("ab\u{e9}\x7fc\n".as_bytes()).unwrap(), "abc");
        assert_eq!(typed(b"wrong\x15right\r").unwrap(), "right");
        assert_eq!(typed(b"\x7f\r").unwrap(), "");
        for left in [&b"half\x03"[..], b"\x04", b"half"] {
            assert_eq!(typed(left), Err(gone()));
        }
        assert!(typed(b"\xff\r").is_err());
    }
}
