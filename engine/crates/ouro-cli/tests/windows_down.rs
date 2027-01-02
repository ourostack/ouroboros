use ouro_daemon::{ControlClient, DaemonDescriptor, read_descriptor};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("held.ouro");
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    std::fs::write(
        root.join("agent.json"),
        json!({"name": "held", "outward": lane, "inner": lane, "desk": false}).to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    root
}

struct DownGuard(PathBuf);

impl Drop for DownGuard {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["down", "--bundle"])
            .arg(&self.0)
            .arg("--json")
            .stdin(Stdio::null())
            .output();
    }
}

#[test]
fn down_succeeds_when_the_daemon_removes_its_open_record() {
    down_with_open_record(false);
}

#[test]
fn down_succeeds_after_the_daemon_has_deleted_its_still_open_record() {
    down_with_open_record(true);
}

fn down_with_open_record(removed_before_down: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let root_text = root.to_str().unwrap();
    let up = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["up", "--synthetic", "--bundle", root_text, "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "up failed: stdout={} stderr={}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );
    let _guard = DownGuard(root.clone());
    let descriptor_path = DaemonDescriptor::path_for(&root);
    let held_open = std::fs::File::open(&descriptor_path).unwrap();
    if removed_before_down {
        let desc = read_descriptor(&root).unwrap();
        ControlClient::from_descriptor(&desc).shutdown().unwrap();
        let deadline = Instant::now() + ControlClient::DEFAULT_READ_TIMEOUT;
        // A deleted file that is still held open can answer "access denied" instead of yes or no.
        while !matches!(descriptor_path.try_exists(), Ok(false)) {
            assert!(
                Instant::now() < deadline,
                "daemon did not remove its record"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    let down = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["down", "--bundle", root_text, "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(held_open.metadata().unwrap().len() > 0);
    drop(held_open);

    assert!(
        down.status.success(),
        "down failed: stdout={} stderr={}",
        String::from_utf8_lossy(&down.stdout),
        String::from_utf8_lossy(&down.stderr)
    );
    let result: Value = serde_json::from_slice(&down.stdout).unwrap();
    assert_eq!(
        result["data"]["was_running"], !removed_before_down,
        "{result}"
    );
    assert!(!descriptor_path.exists());
}
