//! `ouro-v2 sync` brings a bundle level with its git remote once and says what it did.

use ouro_cli::{EXIT_DONE, EXIT_ERROR, Output, ax::validate_outcome, run};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(at: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=o", "-c", "user.email=o@x"])
        .args(args)
        .current_dir(at)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {err}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A bundle whose remote has its first commit.
fn bundle(dir: &Path, sync: bool) -> PathBuf {
    let root = dir.join("twin.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::create_dir_all(root.join("state")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    std::fs::write(
        root.join("agent.json"),
        json!({"name": "twin", "outward": lane, "inner": lane, "sync": {"enabled": sync}})
            .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    git(dir, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["remote", "add", "origin", "../remote.git"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "first"]);
    git(&root, &["push", "-q", "origin", "main"]);
    root
}

fn sync(root: &Path) -> (Output, Value) {
    let args = ["sync", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
    let out = run(&args, &mut Cursor::new(Vec::new()));
    let text = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    let v: Value = serde_json::from_str(text.trim()).unwrap();
    assert!(validate_outcome(&v).is_empty(), "{v}");
    (out, v)
}

#[test]
fn a_sync_pushes_what_changed_and_the_next_has_nothing_to_push() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), true);
    std::fs::write(root.join("diary.md"), "today\n").unwrap();

    let (out, v) = sync(&root);
    assert_eq!(out.exit, EXIT_DONE, "{v}");
    assert_eq!(v["data"]["pushed"]["commits"], 1, "{v}");
    assert_eq!(v["data"]["place"], "origin/main", "{v}");
    let there = git(&dir.path().join("remote.git"), &["show", "main:diary.md"]);
    assert_eq!(there, "today");

    let (out, v) = sync(&root);
    assert_eq!(out.exit, EXIT_DONE, "{v}");
    assert!(v["data"]["pushed"].is_null(), "{v}");
    let said = v["summary"].as_str().unwrap();
    assert!(said.contains("nothing to push"), "{said}");
}

#[test]
fn a_sync_that_is_off_or_fails_exits_1_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), false);
    let (out, v) = sync(&root);
    assert_eq!(
        (out.exit, &v["error"]["code"]),
        (EXIT_ERROR, &json!("sync_off")),
        "{v}"
    );

    let there = tempfile::tempdir().unwrap();
    let root = bundle(there.path(), true);
    git(&root, &["remote", "set-url", "origin", "../gone.git"]);
    let (out, v) = sync(&root);
    assert_eq!(
        (out.exit, &v["error"]["code"]),
        (EXIT_ERROR, &json!("sync_failed")),
        "{v}"
    );
    // `doctor` reads what this pass left there.
    let kept = std::fs::read_to_string(root.join("state/bundle-sync.json")).unwrap();
    assert!(kept.contains("\"problem\""), "{kept}");
}
