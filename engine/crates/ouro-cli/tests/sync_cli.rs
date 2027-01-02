//! `ouro-v2 sync` brings a bundle level with its git remote once and says what it did.

use crate::patience::until;
use ouro_cli::{EXIT_DONE, EXIT_ERROR, Output, ax::validate_outcome, run};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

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

/// `ouro-v2` in a home of its own, with no `ouro` of the Node program to call.
fn ouro_v2(dir: &Path, args: &[&str]) -> Command {
    let path = std::env::var_os("PATH").unwrap();
    let without = std::env::split_paths(&path).filter(|at| !at.join("ouro").exists());
    let mut c = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    c.args(args)
        .arg("--bundle")
        .arg(dir.join("twin.ouro"))
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("PATH", std::env::join_paths(without).unwrap())
        .env_remove("OURO_AGENT_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    c
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What a `sync --json` in another process said, once it has ended.
fn said(mut sync: Running) -> Value {
    until("the sync to end", || sync.0.try_wait().unwrap().is_some());
    let v: Value = serde_json::from_reader(sync.0.stdout.take().unwrap()).unwrap();
    assert_eq!(v["state"], "done", "{v}");
    v
}

/// Holds the first push in the remote until the test writes `release`.
fn hold_the_first_push(dir: &Path) {
    let hook = dir.join("remote.git/hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    // It ends by itself long after a test would have given up.
    let wait = "#!/bin/sh\ncd ..\nif mkdir pushing 2>/dev/null; then i=0\nwhile test ! -f release && test $i -lt 600; do sleep 1; i=$((i+1)); done; fi\n";
    std::fs::write(&hook, wait).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Starts `first`, which syncs, and a second sync while the first one's push is held. What is
/// written meanwhile is left alone by the first and brought by the second. Returns the first.
fn two_at_once(dir: &Path, first: &[&str]) -> Running {
    let root = bundle(dir, true);
    hold_the_first_push(dir);
    let remote = dir.join("remote.git");
    let there = git(&remote, &["rev-parse", "main"]);
    std::fs::write(root.join("diary.md"), "morning\n").unwrap();
    std::fs::write(root.join("old.md"), "old\n").unwrap();
    let first = Running(ouro_v2(dir, first).spawn().unwrap());
    until("the first sync's push", || dir.join("pushing").exists());
    let head = git(&root, &["rev-parse", "main"]);

    std::fs::write(root.join("diary.md"), "evening\n").unwrap();
    std::fs::write(root.join("new.md"), "new\n").unwrap();
    std::fs::remove_file(root.join("old.md")).unwrap();
    let mut second = Running(ouro_v2(dir, &["sync", "--json"]).spawn().unwrap());
    // Long enough for a sync that didn't wait to commit.
    std::thread::sleep(Duration::from_secs(2));
    assert!(second.0.try_wait().unwrap().is_none());
    assert_eq!(git(&root, &["rev-parse", "main"]), head);
    assert_eq!(git(&remote, &["rev-parse", "main"]), there);

    std::fs::write(dir.join("release"), "").unwrap();
    let v = said(second);
    assert!(v["data"]["pushed"]["commits"].is_u64(), "{v}");
    let show = |what: &str| git(&remote, &["show", what]);
    assert_eq!(show(&format!("{head}:diary.md")), "morning");
    assert_eq!(show("main:diary.md"), "evening");
    assert_eq!(show("main:new.md"), "new");
    assert!(!git(&remote, &["ls-tree", "--name-only", "main"]).contains("old.md"));
    let here = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
    assert_eq!(
        (here("diary.md"), here("new.md")),
        ("evening\n".into(), "new\n".into())
    );
    assert!(!root.join("old.md").exists());
    first
}

#[test]
fn two_syncs_at_once_take_turns_and_what_changes_meanwhile_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let first = two_at_once(dir.path(), &["sync", "--json"]);
    assert_eq!(said(first)["data"]["pushed"]["commits"], 1);
}

#[test]
fn a_sync_waits_for_the_daemons_and_what_changes_meanwhile_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let up = ["up", "--synthetic", "--foreground", "--addr", "127.0.0.1:0"];
    let mut daemon = two_at_once(dir.path(), &up);
    assert!(daemon.0.try_wait().unwrap().is_none());
}

/// A file somebody edits just as a merge replaces it has both texts afterwards, and the answer says
/// where.
#[test]
fn an_edit_a_merge_replaces_is_kept_and_said() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), true);
    let other = dir.path().join("other");
    git(dir.path(), &["clone", "-q", "remote.git", "other"]);
    let push = |text: &str| {
        std::fs::write(other.join("a.md"), text).unwrap();
        std::fs::write(other.join("b.md"), text).unwrap();
        git(&other, &["add", "-A"]);
        git(&other, &["commit", "-qm", "there"]);
        git(&other, &["push", "-q"]);
    };
    push("1\n");
    assert_eq!(sync(&root).0.exit, EXIT_DONE);
    push("2\n");
    // Git writes a.md through this filter after it has checked b.md and before it replaces it.
    std::fs::write(
        dir.path().join("late.sh"),
        "if [ \"$1\" = a.md ]; then echo late >> \"${0%/*}/twin.ouro/b.md\"; fi\nexec cat\n",
    )
    .unwrap();
    std::fs::write(root.join(".git/info/attributes"), "*.md filter=late\n").unwrap();
    let at = dir.path().join("late.sh").display().to_string();
    let filter = format!("sh '{}' %f", at.replace('\\', "/"));
    git(&root, &["config", "filter.late.smudge", &filter]);

    let (out, v) = sync(&root);
    assert_eq!(out.exit, EXIT_DONE, "{v}");
    let summary = v["summary"].as_str().unwrap();
    assert!(summary.contains("state/bundle-sync-kept"), "{v}");
    assert!(v["data"]["fix"].is_string(), "{v}");
    assert_eq!(std::fs::read_to_string(root.join("b.md")).unwrap(), "2\n");
    let kept = std::fs::read_dir(root.join("state/bundle-sync-kept")).unwrap();
    let texts: Vec<String> = kept
        .map(|at| std::fs::read_to_string(at.unwrap().path().join("b.md")).unwrap())
        .collect();
    assert_eq!(texts, ["1\nlate\n"]);
}
