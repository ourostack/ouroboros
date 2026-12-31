//! Scripts that are still being changed stay on this machine: another copy of the agent runs what
//! the shared branch has, so half an edit there breaks it. A changed script joins the branch once
//! nobody has touched it for [`QUIET_MS`], or when someone commits it. There is no lock: only when
//! a file last changed counts. That is a delay: an edit left alone for longer still goes. Until
//! then each pass pushes the script to this machine's own ref, which no copy checks out, so losing
//! the disk doesn't lose the work.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::UNIX_EPOCH;

use ouro_arc::not_live_db;
use ouro_core::{Clock, SystemClock};
use serde_json::Value;

use super::{FILE_LIMIT, Repo};

// 30 min: agent 2026-12-28, about half the repeat changes to a script in one busy bundle came
// sooner, and a longer wait keeps finished work from the other copy; guess, not measured
const QUIET_MS: u64 = 30 * 60 * 1000;

const REFS: &str = "refs/ouro/unfinished/";

const SCRIPTS: [&str; 20] = [
    "bash", "cjs", "command", "cts", "fish", "js", "jsx", "ksh", "lua", "mjs", "mts", "php", "pl",
    "ps1", "py", "rb", "sh", "ts", "tsx", "zsh",
];

/// Each path that waits, with when it last changed, or when its deletion was first seen.
pub(super) type Unfinished = BTreeMap<String, u64>;

struct Script {
    path: String,
    since: u64,
    /// `None` for one that was deleted.
    text: Option<String>,
}

fn starts_as_script(mut file: impl Read) -> bool {
    let mut start = [0; 2];
    file.read_exact(&mut start).is_ok() && &start == b"#!"
}

/// Whether `text` has `word` with nothing around it that would make it part of a longer name.
fn has_word(text: &str, word: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    text.match_indices(word)
        .any(|(at, _)| !text[..at].ends_with(part) && !text[at + word.len()..].starts_with(part))
}

/// Whether a script with this text uses the one at `path`: by its file name anywhere, or by its
/// module name where it loads modules.
fn uses(text: &str, path: &str) -> bool {
    let path = Path::new(path);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    has_word(text, &name)
        || text.lines().any(|line| {
            let loads = ["import", "from", "require", "source"];
            loads.iter().any(|load| has_word(line, load)) && has_word(line, &stem)
        })
}

/// A machine's own ref on the bundle's remote.
pub(super) fn own_ref(machine: &str) -> String {
    format!("{REFS}{machine}")
}

/// What doctor says of the scripts that wait, and what to do when they aren't saved elsewhere.
pub(super) fn says(report: &Value) -> Option<(String, Option<String>)> {
    let waiting = report["unfinished"].as_object()?;
    if waiting.is_empty() {
        return None;
    }
    let paths = Vec::from_iter(waiting.keys().map(String::as_str)).join(", ");
    let said = format!(
        ". Not on the agent's other machines until {} minutes after the last change, or until committed, so they don't run half an edit: {paths}",
        QUIET_MS / 60_000
    );
    Some(match report["unsaved"].as_str() {
        // The try that failed may have stopped before it saved them.
        None if report["problem"].is_string() => (
            format!("{said} (perhaps only on this machine until a try works)"),
            None,
        ),
        None => (format!("{said} (saved on the remote meanwhile)"), None),
        Some(why) => (
            format!(
                "{said}. Warning: they are only on this machine, since saving them failed: {why}"
            ),
            Some(
                "commit them in the bundle once they work, and sync takes them to the remote"
                    .into(),
            ),
        ),
    })
}

impl Repo<'_> {
    /// Which of `changed` are scripts somebody may still be changing, and the scripts that go
    /// with those: a caller mustn't leave before its helper, nor a file before its last user.
    pub(super) fn find_unfinished(&self, changed: &[String]) -> Unfinished {
        let now = SystemClock.now_ms();
        let before = self.unfinished.borrow();
        let changed: BTreeSet<&String> = changed.iter().collect();
        let mut rest: Vec<Script> = changed
            .into_iter()
            .filter_map(|path| self.script(path, &before, now))
            .collect();
        // One dated far ahead, by a clock that was wrong, isn't held until then.
        let mut held: Vec<Script> = rest
            .extract_if(.., |s| now.abs_diff(s.since) < QUIET_MS)
            .collect();
        let mut next = 0;
        while let Some(one) = held.get(next) {
            next += 1;
            // Nothing waits for a deletion: the old file does no harm where it still is.
            let Some(text) = &one.text else { continue };
            let old = if rest.iter().any(|s| s.text.is_none()) {
                self.committed(&one.path).unwrap_or_default()
            } else {
                String::new()
            };
            let with: Vec<Script> = rest
                .extract_if(.., |s| {
                    uses(text, &s.path)
                        || match &s.text {
                            Some(theirs) => uses(theirs, &one.path),
                            None => uses(&old, &s.path),
                        }
                })
                .collect();
            held.extend(with);
        }
        held.into_iter().map(|s| (s.path, s.since)).collect()
    }

    fn committed(&self, path: &str) -> Option<String> {
        self.git(&["show", &format!("HEAD:./{path}")]).ok()
    }

    fn script(&self, path: &str, before: &Unfinished, now: u64) -> Option<Script> {
        let file = self.root.join(path);
        let named = Path::new(path)
            .extension()
            .is_some_and(|e| SCRIPTS.iter().any(|s| e.eq_ignore_ascii_case(s)));
        let Ok(meta) = fs::symlink_metadata(&file) else {
            let old = self.committed(path)?;
            return (named || old.starts_with("#!")).then(|| Script {
                path: path.into(),
                since: before.get(path).copied().unwrap_or(now),
                text: None,
            });
        };
        if meta.is_dir() || meta.len() > FILE_LIMIT {
            return None;
        }
        // A link isn't followed: it can lead to a pipe, or to a file of any size.
        let open = || not_live_db(&file).and_then(fs::File::open);
        if !named && !(meta.is_file() && open().is_ok_and(starts_as_script)) {
            return None;
        }
        let mut text = Vec::new();
        if meta.is_file() {
            let _ = open().and_then(|mut f| f.read_to_end(&mut text));
        }
        let at = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Script {
            path: path.into(),
            since: u64::try_from(at.as_millis()).ok()?,
            text: Some(String::from_utf8_lossy(&text).into_owned()),
        })
    }

    /// Puts the waiting scripts, on top of what this machine has committed, on its own ref.
    /// `there` is the commit that ref has now.
    pub(super) fn save_unfinished(&self, theirs: &str, there: Option<&str>) -> Result<(), String> {
        let machine = self.to.machine.as_deref();
        let machine = machine.ok_or("this machine has no id yet")?;
        let head = self.git(&["rev-parse", "--verify", "HEAD"])?;
        // Its own index: the bundle's says what the agent staged. In a new folder each time, since
        // a git that was killed leaves a lock beside the index, and that would stop every later one.
        let scratch = tempfile::tempdir_in(self.root.join("state")).map_err(|e| e.to_string())?;
        // `canonicalize` gives a `\\?\` path on Windows, where git can't write.
        let index = std::path::absolute(scratch.path().join("index")).map_err(|e| e.to_string())?;
        let aside = Repo {
            root: self.root,
            to: self.to,
            stopped: self.stopped,
            email: self.email.clone(),
            index: Some(index),
            unfinished: self.unfinished,
        };
        let held = self.unfinished.borrow();
        let mut add = vec!["--literal-pathspecs", "add", "-A", "-f", "--"];
        add.extend(held.keys().map(String::as_str));
        let tree = aside
            .whole(&["read-tree", &head])
            .and_then(|()| aside.whole(&add))
            .and_then(|()| aside.git(&["write-tree"]))?;
        // The same work may be there already.
        if let Some(there) = there {
            let (its_tree, its_parent) = (format!("{there}^{{tree}}"), format!("{there}^"));
            if self
                .git(&["rev-parse", &its_tree, &its_parent])
                .is_ok_and(|has| has.lines().eq([tree.as_str(), head.as_str()]))
            {
                return Ok(());
            }
        }
        let message = format!("{} sync: unfinished", self.to.agent);
        let commit = self.git(&["commit-tree", &tree, "-p", &head, "-m", &message])?;
        self.check_outgoing_state(Some(theirs), &commit, &[])?;
        let to = format!("+{commit}:{}", own_ref(machine));
        self.long(&["push", "--quiet", &self.to.remote, &to])
            .map(drop)
    }

    /// Why a merge has to wait: it would replace a script that is being changed here.
    pub(super) fn unfinished_in(&self, ours: &str, to: &str) -> Result<(), String> {
        let held = self.unfinished.borrow();
        if held.is_empty() {
            return Ok(());
        }
        let incoming = self.list(&[
            "diff",
            "--name-status",
            "-z",
            "--no-renames",
            ours,
            to,
            "--",
        ])?;
        let both: Vec<String> = incoming
            .as_chunks::<2>()
            .0
            .iter()
            // Deleted on both sides is agreed.
            .filter(|[what, path]| {
                held.contains_key(path)
                    && !(what == "D" && fs::symlink_metadata(self.root.join(path)).is_err())
            })
            .map(|[_, path]| path)
            .map(|path| format!("`{path}`"))
            .collect();
        if both.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{} changed on the remote while being changed here. Sync tries to merge them {} minutes after the last change here, or once the one here is committed",
            both.join(", "),
            QUIET_MS / 60_000
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::INTERRUPTED;
    use super::super::tests::{
        World, assert_waits_for, stopped_before, stopped_partway, while_checking_out,
    };
    use super::*;

    const SAVED: &str = "refs/ouro/unfinished/here";
    const OLD: &str = "touch -t 202001010000";

    fn on_main(w: &World) -> String {
        w.sh("git -C remote.git ls-tree -r --name-only main")
    }

    fn saved(w: &World, path: &str) -> String {
        w.sh(&format!("git -C remote.git show {SAVED}:{path}"))
    }

    fn refs(w: &World) -> String {
        w.sh("git -C remote.git for-each-ref --format='%(refname)' refs/ouro")
    }

    #[test]
    fn a_script_waits_until_it_is_quiet_and_is_saved_off_the_machine_meanwhile() {
        let w = World::new();
        w.sh("cd twin.ouro && echo half > run.py && echo card > card.md
              printf '#!/bin/sh\\n' > tool && git add run.py
              echo gone > gone.py && git add gone.py && rm gone.py");
        assert!(w.sync(), "{:?}", w.line());
        let main = on_main(&w);
        assert!(main.contains("card.md"), "{main}");
        assert!(!main.contains("run.py") && !main.contains("tool"), "{main}");
        assert_eq!(saved(&w, "run.py"), "half");
        let (ok, said, fix) = w.line();
        assert!(
            ok && fix.is_none() && said.contains("run.py, tool"),
            "{said}"
        );

        // The first pass saved it before the card was pushed. The same work isn't pushed twice.
        assert!(w.sync());
        let first = w.sh(&format!("git -C remote.git rev-parse {SAVED}"));
        assert!(w.sync());
        assert_eq!(w.sh(&format!("git -C remote.git rev-parse {SAVED}")), first);
        w.sh("echo more > twin.ouro/run.py");
        assert!(w.sync());
        assert_eq!(saved(&w, "run.py"), "more");

        w.sh(&format!("cd twin.ouro && {OLD} run.py tool"));
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git show main:run.py"), "more");
        assert_eq!(refs(&w), "");
        assert!(!w.line().1.contains("run.py"), "{:?}", w.line());
    }

    #[test]
    fn a_failed_try_does_not_claim_the_waiting_scripts_are_saved() {
        let mut report = serde_json::json!({"unfinished": {"run.py": {}}});
        assert!(says(&report).unwrap().0.contains("saved on the remote"));
        report["problem"] = "git: no answer in 900 s".into();
        let (said, _) = says(&report).unwrap();
        assert!(!said.contains("saved on the remote"), "{said}");
        assert!(said.contains("perhaps only on this machine"), "{said}");
    }

    #[test]
    fn a_committed_script_leaves_at_once() {
        let w = World::new();
        w.sh("echo done > twin.ouro/run.py");
        assert!(w.sync(), "{:?}", w.line());
        assert!(!on_main(&w).contains("run.py"));
        w.sh("cd twin.ouro && git add run.py
              git -c user.name=o -c user.email=o@x commit -qm done");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git show main:run.py"), "done");
        assert_eq!(refs(&w), "");
    }

    #[test]
    fn scripts_that_use_each_other_leave_together() {
        let w = World::new();
        w.sh(
            "cd twin.ouro && echo 'import old_helper' > caller.py && echo x > old_helper.py
              echo x > alone.sh && git add -A
              git -c user.name=o -c user.email=o@x commit -qm first",
        );
        assert!(w.sync(), "{:?}", w.line());
        w.sh(&format!(
            "cd twin.ouro && rm old_helper.py && echo 'from helper import x' > caller.py
             echo 'x = ' > helper.py && echo yy > alone.sh && {OLD} caller.py alone.sh"
        ));
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git show main:alone.sh"), "yy");
        let caller = w.sh("git -C remote.git show main:caller.py");
        assert_eq!(caller, "import old_helper");
        assert!(on_main(&w).contains("old_helper.py"));
        assert_eq!(saved(&w, "caller.py"), "from helper import x");

        // The deletion was seen long ago, and still waits for the script that used the file.
        let record = w.bundle().join("state/bundle-sync.json");
        let mut last: Value = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
        last["unfinished"]["old_helper.py"] = 1.into();
        fs::write(&record, last.to_string()).unwrap();
        assert!(w.sync(), "{:?}", w.line());
        assert!(on_main(&w).contains("old_helper.py"));

        w.sh(&format!("cd twin.ouro && {OLD} helper.py"));
        assert!(w.sync(), "{:?}", w.line());
        let main = on_main(&w);
        assert!(!main.contains("old_helper.py"), "{main}");
        assert!(main.contains("helper.py"), "{main}");
        assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
    }

    #[test]
    fn work_from_the_other_machine_comes_in_beside_an_unfinished_script() {
        let w = World::new();
        w.sh("echo half > twin.ouro/run.py
              cd other && echo theirs > note.md && git add -A && git commit -qm n && git push -q");
        assert!(w.sync(), "{:?}", w.line());
        let both = w.sh("cat twin.ouro/note.md twin.ouro/run.py");
        assert_eq!(both, "theirs\nhalf");
        assert!(!on_main(&w).contains("run.py"));
    }

    #[test]
    fn a_commit_during_a_merge_does_not_stop_sync_while_a_script_waits() {
        let w = while_checking_out("desk.md");
        w.sh("echo half > twin.ouro/run.py");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git show main:desk.md"), "writer");
        assert_eq!(w.sh("git -C remote.git show main:a.md"), "remote");
        assert!(!on_main(&w).contains("run.py"));
        assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "?? run.py");
        assert!(w.sync(), "{:?}", w.line());
    }

    #[test]
    fn a_merge_that_stopped_is_finished_beside_a_script_that_waits() {
        // Sync's own marker names the script when it waited before the merge too. The last is a
        // merge left to somebody, who put the files back instead.
        for (marker, listed) in [
            ("files $at $to $to", ""),
            ("files $at $to $to", "\0run.py"),
            ("merge $to $at $to", "\0run.py"),
        ] {
            let w = stopped_partway(marker);
            let pending = w.bundle().join(INTERRUPTED);
            let mut text = fs::read_to_string(&pending).unwrap().trim_end().to_string();
            text.push_str(listed);
            fs::write(&pending, text).unwrap();
            if marker.starts_with("merge") {
                w.sh("cd twin.ouro && git checkout -q -- a.md arc/x");
            }
            w.sh("echo half > twin.ouro/run.py");
            for _ in 0..2 {
                assert!(w.sync(), "{marker}: {:?}", w.line());
            }
            assert_eq!(
                w.sh("git -C remote.git show main:a.md main:b.md main:c.md main:card.md"),
                "remote\nremote\nremote\ncard",
                "{marker}"
            );
            assert!(!on_main(&w).contains("run.py"), "{marker}");
            assert_eq!(saved(&w, "run.py"), "half", "{marker}");
            let left = w.sh("git -C twin.ouro status --porcelain");
            assert_eq!(left, "?? run.py", "{marker}");
            assert!(!pending.exists(), "{marker}");
        }
    }

    #[test]
    fn a_script_cut_short_is_not_taken_for_one_that_waited_before() {
        let w = stopped_before(
            "run.py",
            &format!(r"git checkout -q -- a.md && printf '0\n1\n2\n' > run.py && {OLD} run.py"),
        );
        // The pass that died after this one had committed the script, and recorded nothing.
        let seen = r#"{"unfinished": {"run.py": 1}}"#;
        fs::write(w.bundle().join("state/bundle-sync.json"), seen).unwrap();
        assert_waits_for(&w, "run.py");
    }

    #[test]
    fn a_script_that_recovery_replaces_no_longer_counts_as_waiting() {
        // Both machines made the same change, so the merge replaces no script. The one that waited
        // here undoes that change and was committed meanwhile, so recovery has to write it.
        let w = World::new();
        w.sh(r"cd other && printf '0\n1\n2\n3\n4\n5\n' > run.py
               git add -A && git commit -qm base && git push -q
               cd ../twin.ouro && git pull -q origin main
               git config user.name w && git config user.email w@x
               cd ../other && printf 'new\n1\n2\n3\n4\n5\n' > run.py
               git commit -qam theirs && git push -q
               cd ../twin.ouro && git fetch -q && to=$(git rev-parse origin/main)
               printf 'new\n1\n2\n3\n4\n5\n' > run.py && git commit -qm ours run.py
               at=$(git rev-parse HEAD)
               target=$(git commit-tree 'HEAD^{tree}' -p $at -p $to -m merge)
               printf '0\n1\n2\n3\n4\nedit\n' > run.py && git commit -qm edit run.py
               printf 'files %s %s %s\0run.py' $at $target $to > state/bundle-sync-interrupted
               printf 'new\n1\n2\n' > run.py && echo x > note.md");
        w.sh(&format!("{OLD} twin.ouro/run.py"));
        assert!(!w.sync(), "{:?}", w.line());
        w.sh("rm twin.ouro/note.md");
        assert_waits_for(&w, "run.py");
    }

    #[test]
    fn a_script_that_waited_still_does_after_recovery_failed() {
        let w = stopped_before(
            "c.md",
            r"git checkout -q -- a.md && printf '0\n1\n' > c.md && echo half > run.py
              printf 'files %s %s %s\0run.py' $at $to $to > state/bundle-sync-interrupted",
        );
        assert_waits_for(&w, "c.md");
        // As a daemon that dies leaves it: no pass recorded the script.
        fs::remove_file(w.bundle().join("state/bundle-sync.json")).unwrap();
        w.sh("cd twin.ouro && git checkout -q -- c.md && git add run.py");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(
            w.sh("git -C remote.git show main:a.md main:c.md"),
            "remote\n0\n1\n2\n3\nremote"
        );
        assert!(!on_main(&w).contains("run.py"));
        assert_eq!(saved(&w, "run.py"), "half");
    }

    #[test]
    fn a_deletion_first_seen_while_a_merge_is_half_done_waits_from_then() {
        let w = stopped_before(
            "c.md",
            r"git checkout -q -- a.md && printf '0\n1\n' > c.md && echo x > gone.py
              git add gone.py && git -c user.name=w -c user.email=w@x commit -qm gone gone.py
              rm gone.py",
        );
        let since = |w: &World| super::super::last(&w.bundle())["unfinished"]["gone.py"].clone();
        assert!(!w.sync());
        let first = since(&w);
        assert!(first.is_u64(), "{first}");
        assert!(!w.sync());
        assert_eq!(since(&w), first);
    }

    #[test]
    fn a_script_edited_after_the_merge_that_replaces_it_stopped_is_not_sent() {
        let w = stopped_before("run.py", r"printf 'half\n1\n2\n3\n4\n' > run.py");
        assert_waits_for(&w, "run.py");
    }

    #[test]
    fn a_script_changed_on_both_machines_waits_and_is_saved_meanwhile() {
        let w = World::new();
        w.sh(
            "cd other && echo theirs > run.py && git add -A && git commit -qm n && git push -q
              cd ../twin.ouro && echo half > run.py && echo card > card.md",
        );
        assert!(!w.sync());
        let (_, said, _) = w.line();
        assert!(said.contains("`run.py` changed on the remote"), "{said}");
        assert_eq!(w.sh("cat twin.ouro/run.py"), "half");
        assert_eq!(saved(&w, "run.py"), "half");
        assert_eq!(saved(&w, "card.md"), "card");
        assert_eq!(w.sh("git -C remote.git show main:run.py"), "theirs");
    }

    #[test]
    fn a_script_deleted_on_both_machines_stops_nothing() {
        let w = World::new();
        w.sh("cd other && echo x > run.py && echo x > two.py && git add -A && git commit -qm n && git push -q
              cd ../twin.ouro && git pull -q origin main && rm run.py
              cd ../other && git rm -q run.py && git commit -qm gone && git push -q");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");

        // One that changed there waits, from when a pass first saw the deletion, though it failed.
        w.sh("rm twin.ouro/two.py
              cd other && echo new > two.py && git commit -qam new && git push -q");
        let since = |w: &World| super::super::last(&w.bundle())["unfinished"]["two.py"].clone();
        assert!(!w.sync());
        let first = since(&w);
        assert!(first.is_u64());
        assert!(!w.sync());
        assert_eq!(since(&w), first);
    }

    #[cfg(unix)]
    #[test]
    fn a_remote_that_refuses_the_saved_copy_still_gets_the_rest() {
        let w = World::new();
        w.sh("mkdir -p remote.git/hooks
              printf '#!/bin/sh\\ncase $1 in refs/ouro/*) exit 1;; esac\\n' > remote.git/hooks/update
              chmod +x remote.git/hooks/update
              cd twin.ouro && echo half > run.py && echo card > card.md");
        assert!(w.sync(), "{:?}", w.line());
        assert!(on_main(&w).contains("card.md"));
        let (ok, said, fix) = w.line();
        assert!(ok && fix.is_some(), "{said}");
        assert!(said.contains("only on this machine"), "{said}");
    }

    #[cfg(unix)]
    #[test]
    fn a_save_killed_partway_does_not_stop_the_next() {
        let w = World::new();
        // Only the save reads the waiting script through this, and it kills the git that does.
        w.sh(r#"cd twin.ouro && echo half > run.py && touch state/stop
                echo 'run.py filter=stop' > .git/info/attributes
                git config filter.stop.clean 'if test -e state/stop; then rm state/stop; kill -9 $PPID; fi; cat'"#);
        assert!(w.sync(), "{:?}", w.line());
        assert!(!w.bundle().join("state/stop").exists());
        assert_eq!(refs(&w), "", "that save was lost");
        assert!(w.line().1.contains("only on this machine"));

        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(saved(&w, "run.py"), "half");
        assert!(!on_main(&w).contains("run.py"));
    }

    #[test]
    fn a_script_uses_another_by_file_name_or_by_module() {
        assert!(uses("sh ./bin/take-in.sh now", "x/take-in.sh"));
        assert!(uses("from tools.helper import x", "tools/helper.py"));
        assert!(uses("const a = require('./helper')", "helper.js"));
        assert!(!uses("sh ./bin/take-in.sh now", "in.sh"));
        assert!(!uses("the helper is gone", "helper.py"));
    }
}
