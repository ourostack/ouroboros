use std::path::Path;
use std::process::Command;

pub(super) fn git(dir: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    if dir.join("HEAD").is_file() && dir.join("objects").is_dir() {
        command.arg("--git-dir").arg(dir);
    } else {
        command.arg("-C").arg(dir);
    }
    let out = command.args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

pub(super) fn git_bare(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git --git-dir {dir:?} {args:?}: {out:?}"
    );
}

pub(super) fn init_remote(dir: &Path) {
    git(dir, &["init", "-q", "--bare", "remote.git"]);
    // This disposable remote needs no automatic clean-up process after every note it receives.
    git_bare(
        &dir.join("remote.git"),
        &["config", "receive.autogc", "false"],
    );
}

pub(super) fn init_bundle(root: &Path, dir: &Path) {
    git(root, &["init", "-q"]);
    // Give the empty bundle its fallback address up front: otherwise every note runs
    // `git log` twice looking for an address in history that doesn't exist.
    git(root, &["config", "user.email", "twin@ouro.local"]);
    let remote = dir.join("remote.git");
    git(root, &["remote", "add", "origin", remote.to_str().unwrap()]);
}
