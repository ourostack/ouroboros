//! `ouro-v2 up` starts the agent again, however its last daemon ended.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Agent {
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Agent {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("again.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": "again", "outward": lane, "inner": lane, "desk": false});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
        Self { root, _dir: dir }
    }

    fn cli(&self, args: &[&str]) -> Value {
        let home = self.root.parent().unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .args(["--json", "--bundle"])
            .arg(&self.root)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env_remove("OURO_AGENT_HOME")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {errors}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Starts the daemon and returns its pid.
    fn up(&self) -> u32 {
        let up = self.cli(&["up", "--synthetic"]);
        assert_eq!(up["data"]["already_running"], false, "{up}");
        ouro_daemon::read_descriptor(&self.root).unwrap().pid
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Some(desc) = ouro_daemon::read_descriptor(&self.root) {
            kill(desc.pid);
        }
    }
}

fn kill(pid: u32) {
    let (program, how): (_, &[&str]) = if cfg!(windows) {
        ("taskkill", &["/F", "/PID"])
    } else {
        ("kill", &["-9"])
    };
    let mut cmd = Command::new(program);
    cmd.args(how).arg(pid.to_string());
    let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// `down` returns once the daemon's record is gone, which is just before its socket closes.
#[cfg(unix)]
#[test]
fn up_waits_for_a_stopping_daemon_to_close_its_socket() {
    let agent = Agent::new();
    let sock = ouro_daemon::default_sense_socket_path(&agent.root);
    let closing = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let old = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        drop(closing);
    });
    agent.up();
    old.join().unwrap();
    agent.cli(&["down"]);
}

/// On Windows `down` used to remove the only record that let `up` replace the dead daemon's socket.
#[test]
fn up_works_after_a_crash_and_down() {
    let agent = Agent::new();
    kill(agent.up());
    agent.cli(&["down"]);
    agent.up();
    agent.cli(&["down"]);
}
