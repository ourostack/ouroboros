//! `ouro-v2 chat` in one of Orca's terminals says what it is doing (OSC 7501).

use base64::Engine as _;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// `ouro-v2 chat` in a pseudo-terminal of its own, which `script` makes.
struct Terminal {
    child: Child,
    output: Receiver<Vec<u8>>,
    seen: String,
}

impl Terminal {
    fn open(dir: &Path, env: &[(&str, &str)]) -> Self {
        let root = dir.join("agent.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        let lane = r#"{"provider": "synthetic", "model": "synthetic-1"}"#;
        std::fs::write(
            root.join("agent.json"),
            format!(r#"{{"name": "agent", "outward": {lane}, "inner": {lane}}}"#),
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Be brief.").unwrap();

        let chat = dir.join("chat.sh");
        let line = format!(
            "#!/bin/sh\nexec '{}' chat --synthetic --trust family --bundle '{}'\n",
            env!("CARGO_BIN_EXE_ouro-v2"),
            root.display()
        );
        std::fs::write(&chat, line).unwrap();
        let mut script = Command::new("script");
        if cfg!(target_os = "macos") {
            script.args(["-q", "/dev/null", "/bin/sh"]).arg(&chat);
        } else {
            let run = format!("/bin/sh '{}'", chat.display());
            script.args(["-qec", &run, "/dev/null"]);
        }
        let mut child = script
            .env_remove("TERM_PROGRAM")
            .env_remove("ORCA_PANE_KEY")
            .envs(env.iter().copied())
            .env("HOME", dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (tx, output) = channel();
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = stdout.read(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            output,
            seen: String::new(),
        }
    }

    /// Types `keys`, then reads until the output from here on holds `until`.
    fn type_until(&mut self, keys: &str, until: &str) {
        let from = self.seen.len();
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(keys.as_bytes()).unwrap();
        stdin.flush().unwrap();
        while !self.seen[from..].contains(until) {
            // Far longer than any step takes, so only a chat that hangs runs into it.
            let bytes = self
                .output
                .recv_timeout(Duration::from_secs(60))
                .unwrap_or_else(|e| panic!("no {until:?} ({e}) in {:?}", self.seen));
            self.seen.push_str(&String::from_utf8_lossy(&bytes));
        }
    }

    /// Every report so far: its state, and its message in plain text.
    fn reports(&self) -> Vec<(String, String)> {
        self.seen
            .split("\x1b]7501;")
            .skip(1)
            .map(|rest| {
                let mut report = (String::new(), String::new());
                for pair in rest.split_once("\x1b\\").unwrap().0.split(':') {
                    match pair.split_once('=').unwrap() {
                        ("state", state) => report.0 = state.into(),
                        ("msg", msg) => {
                            let msg = base64::engine::general_purpose::STANDARD
                                .decode(msg)
                                .unwrap();
                            report.1 = String::from_utf8(msg).unwrap();
                        }
                        ("app", app) => assert_eq!(app, "ouro"),
                        _ => {}
                    }
                }
                report
            })
            .collect()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_chat_in_orca_reports_each_change_of_what_it_is_doing() {
    let dir = tempfile::tempdir().unwrap();
    let mut chat = Terminal::open(dir.path(), &[("ORCA_PANE_KEY", "tab:1")]);
    chat.type_until("", "ouro[");
    chat.type_until("hello\r", "state=done");
    chat.type_until("/tool list_skills {}\r", "state=done");
    chat.type_until("/quit\r", "state=clear\x1b\\");
    let reports = chat.reports();
    let states: Vec<&str> = reports.iter().map(|(state, _)| state.as_str()).collect();
    assert_eq!(
        states,
        [
            "idle", "working", "done", "working", "working", "done", "clear"
        ],
        "{reports:?}"
    );
    assert_eq!(reports[2].1, "synthetic reply: hello");
    assert_eq!(reports[4].1, "Using list skills");
}

#[test]
fn a_chat_in_another_terminal_reports_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut chat = Terminal::open(dir.path(), &[("TERM_PROGRAM", "Apple_Terminal")]);
    chat.type_until("", "ouro[");
    chat.type_until("hello\r", "synthetic reply: hello");
    chat.type_until("/quit\r", "goodbye.");
    assert_eq!(chat.reports(), []);
}
