#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! An agent whose `agent.json` has no name is named by its bundle's folder, also when `--bundle`
//! is a path without that name in it.

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_relative_bundle_path_still_names_the_agent_and_its_sync_commits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("twin.ouro");
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    std::fs::write(root.join("agent.json"), r#"{"sync": {"enabled": true}}"#).unwrap();
    let ouro = |cwd: &Path, args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        c.current_dir(cwd).args(args).stdin(Stdio::null());
        c
    };
    for (cwd, bundle) in [(root.clone(), "."), (root.join("state"), "..")] {
        let out = ouro(&cwd, &["status", "--bundle", bundle, "--json"])
            .output()
            .unwrap();
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(said["data"]["agent"], "twin", "--bundle {bundle}: {said}");
    }

    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["remote", "add", "origin", "../remote.git"]);
    git(&root, &["add", "-A"]);
    let first = [
        "-c",
        "user.name=o",
        "-c",
        "user.email=o@x",
        "commit",
        "-qm",
        "first",
    ];
    git(&root, &first);
    git(&root, &["push", "-q", "origin", "main"]);
    std::fs::write(root.join("diary.md"), "hi\n").unwrap();

    let up = ["up", "--foreground", "--bundle", ".", "--synthetic"];
    let mut daemon = ouro(&root, &up)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let record = root.join("state/bundle-sync.json");
    let started = Instant::now();
    while !record.exists() && started.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert_eq!(
        git(
            &dir.path().join("remote.git"),
            &["log", "-1", "--format=%an:%s"]
        ),
        "twin:twin sync: update",
        "{}",
        std::fs::read_to_string(record).unwrap_or_default()
    );
}
