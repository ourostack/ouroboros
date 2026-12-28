//! `ouro-v2 up` starts the agent again, however its last daemon ended.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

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
        let out = self.run(args);
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {errors}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        let home = self.root.parent().unwrap();
        Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .args(["--json", "--bundle"])
            .arg(&self.root)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env_remove("OURO_AGENT_HOME")
            .stdin(Stdio::null())
            .output()
            .unwrap()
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

/// Another program can get a dead daemon's process id. The record has to stay until that program
/// ends, because `up` can't replace the socket without it.
#[cfg(windows)]
#[test]
fn down_keeps_the_record_while_the_dead_daemons_socket_stays() {
    let agent = Agent::new();
    let dead = agent.up();
    kill(dead);
    let record = agent.root.join("state/daemon.json");
    let give_pid = |pid: u32| {
        let mut desc: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        desc["pid"] = json!(pid);
        std::fs::write(&record, desc.to_string()).unwrap();
    };
    let mut other = Command::new("ping")
        .args(["-n", "300", "127.0.0.1"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    give_pid(other.id());
    let down = agent.run(&["down"]);
    let kept = record.exists();
    let _ = other.kill();
    let _ = other.wait();
    let said = String::from_utf8_lossy(&down.stdout) + String::from_utf8_lossy(&down.stderr);
    assert!(
        !down.status.success() && said.contains("socket_left") && kept,
        "{said}"
    );
    give_pid(dead);
    agent.cli(&["down"]);
    agent.up();
    agent.cli(&["down"]);
}
