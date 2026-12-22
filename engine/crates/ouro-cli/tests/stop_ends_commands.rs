#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! A daemon that stops takes the foreground commands of its turns with it, so the turn that goes
//! on in the next daemon never repeats what one left behind is still doing.

use ouro_daemon::{ControlClient, read_descriptor};
use serde_json::json;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn wait_for<T>(what: &str, look: impl Fn() -> Option<T>) -> T {
    let give_up = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < give_up, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn signal(signal: &str, pid: &str) -> bool {
    let kill = Command::new("kill").args([signal, pid]).output().unwrap();
    kill.status.success()
}

/// Stops a daemon with `stop` while a turn's command runs. Answers the signal that ended it.
fn stopped_by(stop: impl FnOnce(&str, &ControlClient)) -> Option<i32> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("companion.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "companion", "outward": lane, "inner": lane, "desk": false});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["up", "--foreground", "--bundle"])
        .arg(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let client = wait_for("the daemon answers", || {
        let client = ControlClient::from_descriptor(&read_descriptor(&root)?);
        client.health().is_ok().then_some(client)
    });

    let command = "echo $$ > pid.tmp; mv pid.tmp pid; sleep 30; touch x";
    let call = json!({"command": command, "cwd": root});
    let message = json!({"message": format!("/tool shell {call}"), "inbound_key": "k"});
    let asked = std::thread::spawn({
        let desc = read_descriptor(&root).unwrap();
        move || ControlClient::from_descriptor(&desc).post_message("desk", &message)
    });
    let pid = wait_for("the command runs", || {
        assert!(!asked.is_finished(), "the turn ended without running it");
        std::fs::read_to_string(root.join("pid")).ok()
    });
    let pid = pid.trim();
    assert!(signal("-0", pid));

    stop(&daemon.id().to_string(), &client);
    let ended = daemon.wait().unwrap();
    wait_for("the command is gone", || (!signal("-0", pid)).then_some(()));
    assert!(!root.join("x").exists());
    assert!(asked.join().unwrap().is_err(), "no result is reported");
    ended.signal()
}

#[test]
fn a_daemon_told_to_stop_leaves_no_command_running() {
    // It ends by the signal it was sent, so launchd sees what it did before.
    let ended = stopped_by(|daemon, _| assert!(signal("-TERM", daemon)));
    assert_eq!(ended, Some(15));
    let ended = stopped_by(|_, client| drop(client.shutdown().unwrap()));
    assert_eq!(ended, None);
}
