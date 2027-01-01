//! Git whose every start can be slow, as on a busy machine (ouroboros#6436). A test that needs it runs
//! once more in a process of its own, where the first `git` on PATH is a script that does what the
//! test says before it goes on as the real one. Only what a daemon starts for the test's own copies
//! is slow: the test's commands aren't, nor what git starts itself.

// No crate needs all of these.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

pub struct SlowGit {
    dir: PathBuf,
}

/// Runs `body` with a git of its own. `test` is the test's whole name: `module_path!()` and the
/// function's.
pub fn with_slow_git(test: &str, body: impl FnOnce(&SlowGit)) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut places = std::env::split_paths(&path);
    let first = places.next().unwrap_or_default();
    if first.join("slow-git").exists() {
        body(&SlowGit { dir: first });
        return;
    }
    let real = std::iter::once(first.clone()).chain(places);
    let real = real.map(|place| place.join("git")).find(|git| git.exists());
    let real = real.expect("git is on PATH");
    let dir = tempfile::tempdir().unwrap();
    let git = SlowGit {
        dir: dir.path().to_path_buf(),
    };
    for file in ["slow-git", "first", "started"] {
        git.write(file, "");
    }
    let script = format!(
        r#"#!/bin/sh
here='{}'
case "$1 $3 $4" in "-C -c core.hooksPath=/dev/null")
  if test -s "$here/of"; then
    case "$2" in "$(cat "$here/of")"*)
      echo "$*" >> "$here/started"
      . "$here/first" ;;
    esac
  fi ;;
esac
exec '{}' "$@"
"#,
        dir.path().display(),
        real.display()
    );
    let at = git.write("git", &script);
    let runs = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(at, runs).unwrap();
    let name = test.split_once("::").map_or(test, |(_, name)| name);
    let places = std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&path));
    let ran = Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--include-ignored", "--nocapture"])
        .env("PATH", std::env::join_paths(places).unwrap())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stdout);
    print!("{said}{}", String::from_utf8_lossy(&ran.stderr));
    assert!(ran.status.success(), "{name} failed: see above");
    assert!(said.contains("1 passed"), "no test is named {name}");
}

impl SlowGit {
    fn write(&self, file: &str, text: &str) -> PathBuf {
        // In one step: a git may be reading it.
        let (new, at) = (self.dir.join(format!("{file}.new")), self.dir.join(file));
        std::fs::write(&new, text).unwrap();
        std::fs::rename(&new, &at).unwrap();
        at
    }

    /// Has each git for a bundle under `place` run the shell commands `first`, and counts them from
    /// here on.
    pub fn before_each(&self, place: &Path, first: &str) {
        self.write("first", first);
        self.write("started", "");
        self.write("of", place.to_str().unwrap());
    }

    /// Holds the first git `command` from here on, and no later one.
    pub fn hold(&self, place: &Path, command: &str) -> HeldGit {
        let held = HeldGit {
            hold: self.dir.join("hold"),
            entered: self.dir.join("entered"),
        };
        std::fs::write(&held.hold, "").unwrap();
        let (entered, hold) = (held.entered.display(), held.hold.display());
        let first = format!(
            "case \" $* \" in *\" {command} \"*) if mkdir '{entered}' 2>/dev/null; then while test -e '{hold}'; do sleep 0.05; done; fi ;; esac"
        );
        self.before_each(place, &first);
        held
    }

    /// The commands that were started since, such as `push`, in the order of the alphabet.
    pub fn started(&self) -> Vec<String> {
        let said = std::fs::read_to_string(self.dir.join("started")).unwrap();
        let command = |line: &str| {
            let mut args = line.split(' ').skip(2);
            loop {
                match args.next() {
                    Some("-c") => drop(args.next()),
                    Some(arg) if arg.starts_with('-') => {}
                    arg => return arg.unwrap_or_default().to_string(),
                }
            }
        };
        let mut started: Vec<_> = said.lines().map(command).collect();
        started.sort();
        started
    }
}

/// Lets the held git go when dropped.
pub struct HeldGit {
    hold: PathBuf,
    entered: PathBuf,
}

impl HeldGit {
    pub fn until_entered(&self) {
        crate::patience::until("git got to where it is held", || self.entered.exists());
    }
}

impl Drop for HeldGit {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.hold);
    }
}
