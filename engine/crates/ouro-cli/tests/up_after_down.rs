//! `ouro-v2 up` straight after `ouro-v2 down`.

use ouro_daemon::control_api::Startup;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["down", "--json", "--bundle"])
            .arg(&self.root)
            .output();
    }
}

/// `down` returns once the daemon's record is gone, which is just before its socket is.
#[test]
fn up_waits_for_a_stopping_daemon_to_close_its_socket() {
    let agent = Agent::new();
    let sock = ouro_daemon::default_sense_socket_path(&agent.root);
    #[cfg(unix)]
    let closing = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    // Windows refuses whatever is at the path, so a plain file stands in for the socket.
    #[cfg(windows)]
    let closing = std::fs::File::create(&sock).unwrap();
    let root = agent.root.clone();
    let old = std::thread::spawn(move || {
        // The new daemon says it is starting shortly before it binds.
        let give_up = Instant::now() + Duration::from_secs(20);
        while !Startup::in_progress(&root) && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_secs(2));
        drop(closing);
        #[cfg(windows)]
        std::fs::remove_file(&sock).unwrap();
    });
    let up = agent.cli(&["up", "--synthetic"]);
    assert_eq!(up["data"]["already_running"], false, "{up}");
    old.join().unwrap();
    agent.cli(&["down"]);
}
