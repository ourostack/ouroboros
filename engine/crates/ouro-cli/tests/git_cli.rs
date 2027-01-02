//! `ouro-v2 git`, and what needs git, on a Linux computer that has none.

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

/// What `ouro-v2` answers in a home of its own, with nothing at all on its `PATH`.
fn ouro(home: &Path, args: &[&str]) -> Value {
    ouro_with(home, &home.join("no-programs"), None, args)
}

fn ouro_with(home: &Path, path: &Path, parts: Option<&Path>, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(args)
        .arg("--json")
        .env_clear()
        .env("HOME", home)
        .env("PATH", path)
        .envs(parts.map(|parts| ("GIT_EXEC_PATH", parts)))
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {out:?}"))
}

#[test]
fn a_computer_with_no_git_uses_the_portable_one_by_itself() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let clone = ["clone", "https://git.example/ada.ouro.git"];

    let status = ouro(home, &["git", "status"]);
    assert_eq!(status["data"]["in_use"], Value::Null, "{status}");
    let refused = ouro(home, &clone);
    assert_eq!(refused["error"]["code"], "git_missing", "{refused}");
    let fix = refused["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("`ouro-v2 git install`"), "{fix}");

    // As `git install` leaves it.
    let tools = home.join(".ouro-cli/tools");
    let bin = tools.join("git-v0/bin");
    std::fs::create_dir_all(&bin).unwrap();
    // Only the child opens the script for writing: another test's fork could hold it open until
    // its exec, and Linux then refuses to run it.
    let script = "#!/bin/sh\ncase \"$*\" in *--version) ;; \
                  *) echo \"made-up git, parts in $GIT_EXEC_PATH\" >&2; exit 1;; esac\n";
    let wrote = Command::new("/bin/sh")
        .args(["-c", "printf '%s' \"$1\" > \"$2\"", "sh", script])
        .arg(bin.join("git"))
        .status()
        .unwrap();
    assert!(wrote.success());
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("git-v0", tools.join("git")).unwrap();

    let status = ouro(home, &["git", "status"]);
    assert_eq!(status["data"]["in_use"], "portable", "{status}");
    assert_eq!(status["data"]["system"], Value::Null, "{status}");
    let asked = ouro(home, &clone);
    let problem = asked["error"]["problem"].as_str().unwrap();
    let parts = format!("parts in {}", tools.join("git/libexec/git-core").display());
    assert!(problem.contains(&parts), "{problem}");

    // Somebody installs git, and a daemon that had none restarts itself.
    let own = home.join("own");
    std::fs::create_dir(&own).unwrap();
    std::os::unix::fs::symlink(bin.join("git"), own.join("git")).unwrap();
    let path = std::env::join_paths([&tools.join("git/bin"), &own]).unwrap();
    let parts = tools.join("git/libexec/git-core");
    let status = ouro_with(home, Path::new(&path), Some(&parts), &["git", "status"]);
    assert_eq!(status["data"]["in_use"], "system", "{status}");
    let asked = ouro_with(home, Path::new(&path), Some(&parts), &clone);
    let problem = asked["error"]["problem"].as_str().unwrap();
    assert!(problem.contains("made-up git"), "{problem}");
    assert!(!problem.contains("libexec"), "{problem}");
}
