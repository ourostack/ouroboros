use ouro_daemon::DaemonDescriptor;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

    let down = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["down", "--bundle", root_text, "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    drop(held_open);

    assert!(
        down.status.success(),
        "down failed: stdout={} stderr={}",
        String::from_utf8_lossy(&down.stdout),
        String::from_utf8_lossy(&down.stderr)
    );
    let result: Value = serde_json::from_slice(&down.stdout).unwrap();
    assert_eq!(result["data"]["was_running"], true, "{result}");
    assert!(!descriptor_path.exists());
}
