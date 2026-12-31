//! Linux pause/resume fixtures. Signals go only to a child created and reaped here.

use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

// Worker on #5441, 2026-12-30: fail a stuck fixture after 10 s, ample for local IPC in CI.
const WAIT: Duration = Duration::from_secs(10);
const PREFIX: &str = "pause-proof ";

pub struct Subject {
    child: Child,
    input: ChildStdin,
    output: Receiver<String>,
}

impl Subject {
    pub fn start(test: &str, config: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--ignored", "--nocapture"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut subject = Self {
            child,
            input,
            output,
        };
        subject.send(config);
        subject
    }

    pub fn send(&mut self, line: &str) {
        writeln!(self.input, "{line}").unwrap();
        self.input.flush().unwrap();
    }

    pub fn receive(&self) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let line = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("child did not report its result");
            if let Some((_, value)) = line.split_once(PREFIX) {
                return value.to_string();
            }
        }
    }

    pub fn pause(&self) {
        self.signal("-STOP");
        // The issue's reported pause, not a pause of another process or the machine.
        std::thread::sleep(Duration::from_millis(5));
        self.signal("-CONT");
        // Let the reader observe the interruption before the parent supplies more data.
        std::thread::sleep(Duration::from_millis(20));
    }

    fn signal(&self, signal: &str) {
        assert!(
            Command::new("kill")
                .args([signal, "--", &self.child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
    }

    pub fn finish(mut self) {
        self.send("quit");
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "child failed: {status}");
                return;
            }
            assert!(Instant::now() < deadline, "child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Subject {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.signal("-CONT");
            self.child.kill().unwrap();
            self.child.wait().unwrap();
        }
    }
}

pub fn input() -> String {
    let mut line = String::new();
    assert!(std::io::stdin().read_line(&mut line).unwrap() > 0);
    line.trim().to_string()
}

pub fn report(value: impl std::fmt::Display) {
    println!("{PREFIX}{value}");
    std::io::stdout().flush().unwrap();
}
