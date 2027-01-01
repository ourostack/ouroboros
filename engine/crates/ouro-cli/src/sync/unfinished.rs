//! Scripts that are still being changed stay on this machine: another copy of the agent runs what
//! the shared branch has, so half an edit there breaks it. A changed script joins the branch once
//! nobody has touched it for [`QUIET_MS`], or when someone commits it. There is no lock: only when
//! a file last changed counts. That is a delay: an edit left alone for longer still goes. Until
//! then each pass pushes the script to this machine's own ref, which no copy checks out, so losing
//! the disk doesn't lose the work.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, Read};
use std::path::Path;
use std::sync::mpsc;
use std::time::UNIX_EPOCH;

use ouro_arc::not_live_db;
use ouro_core::{Clock, SystemClock};
use ouro_daemon::heart::git::read_until;
use serde_json::Value;

use super::{FILE_LIMIT, LONG, Repo};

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

/// `starts_as_script` for a committed file, where blank space before the `#!` doesn't count.
fn started_as_script(file: &mut dyn BufRead) -> io::Result<bool> {
    let mut start = Vec::new();
    for byte in file.bytes() {
        start.push(byte?);
        match std::str::from_utf8(&start) {
            Ok("#") => {}
            Ok(text) if text.trim().is_empty() => start.clear(),
            Ok(text) => return Ok(text == "#!"),
            Err(e) if e.error_len().is_some() => return Ok(false),
            // The middle of a character.
            Err(_) => {}
        }
    }
    Ok(false)
}

fn named_as_script(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|e| SCRIPTS.iter().any(|s| e.eq_ignore_ascii_case(s)))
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
    /// It runs the same number of git commands for any number of files.
    pub(super) fn find_unfinished(&self, changed: &[String]) -> Result<Unfinished, String> {
        self.at("looking for scripts that are still being changed");
        let now = SystemClock.now_ms();
        let changed: BTreeSet<&str> = changed.iter().map(String::as_str).collect();
        let mut rest = Vec::new();
        let mut gone = Vec::new();
        for path in &changed {
            match fs::symlink_metadata(self.root.join(path)) {
                Ok(meta) => rest.extend(self.script(path, &meta)),
                Err(_) => gone.push(*path),
            }
        }
        let mut committed = BTreeMap::new();
        if !gone.is_empty() {
            committed = self.committed(&changed)?;
            rest.extend(self.deleted_scripts(&gone, &committed, now));
        }
        // One dated far ahead, by a clock that was wrong, isn't held until then.
        let mut held: Vec<Script> = rest
            .extract_if(.., |s| now.abs_diff(s.since) < QUIET_MS)
            .collect();
        let mut texts = BTreeMap::new();
        if held.iter().any(|s| s.text.is_some()) && rest.iter().any(|s| s.text.is_none()) {
            let still_here = held.iter().chain(&rest).filter(|s| s.text.is_some());
            let ids = still_here.filter_map(|s| committed.get(&s.path)?.as_deref());
            texts = self.read_blobs(ids.collect(), |file| {
                let mut text = Vec::new();
                file.read_to_end(&mut text)?;
                Ok(String::from_utf8_lossy(&text).into_owned())
            });
        }
        let used = |by: &Script, deleted: &str| {
            let id = match committed.get(&by.path) {
                Some(Some(id)) => id,
                // It took the place of a folder, and git can't keep the folder's files beside it.
                Some(None) => return Path::new(deleted).starts_with(&by.path),
                None => return false,
            };
            match texts.get(id) {
                Some(text) => text.as_ref().is_some_and(|text| uses(text, deleted)),
                // Not read, so it may: they wait together.
                None => true,
            }
        };
        let mut next = 0;
        while let Some(one) = held.get(next) {
            next += 1;
            // Nothing waits for a deletion: the old file does no harm where it still is.
            let Some(text) = &one.text else { continue };
            let with: Vec<Script> = rest
                .extract_if(.., |s| {
                    uses(text, &s.path)
                        || match &s.text {
                            Some(theirs) => uses(theirs, &one.path),
                            None => used(one, &s.path),
                        }
                })
                .collect();
            held.extend(with);
        }
        Ok(held.into_iter().map(|s| (s.path, s.since)).collect())
    }

    /// Which of `paths` the last commit has, each with the id of what it holds when it's a file.
    fn committed(
        &self,
        paths: &BTreeSet<&str>,
    ) -> Result<BTreeMap<String, Option<String>>, String> {
        let head = self.git(&["rev-parse", "--revs-only", "HEAD"])?;
        if head.is_empty() {
            return Ok(BTreeMap::new());
        }
        let list = ["ls-tree", "-r", "-t", "-z", &head];
        let tree = self.run_with(&[], &list, None, LONG, self.stopped)?;
        // `<mode> <type> <id>`, a tab, then the path.
        let entries = tree.split(|b| *b == 0).filter_map(|entry| {
            let (meta, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
            let mut meta = meta.split(' ').skip(1);
            let (kind, id) = (meta.next()?, meta.next()?);
            // A `commit` is a link to another repository, which holds the file itself.
            (kind != "commit" && paths.contains(path))
                .then(|| (path.to_string(), (kind == "blob").then(|| id.to_string())))
        });
        Ok(entries.collect())
    }

    /// Those of the deleted paths that were scripts. One that can't be read counts as one: it
    /// waits its half hour, where letting it go could break the scripts that use it.
    fn deleted_scripts(
        &self,
        gone: &[&str],
        committed: &BTreeMap<String, Option<String>>,
        now: u64,
    ) -> Vec<Script> {
        let before = self.unfinished.borrow();
        let mut scripts = self.scripts.borrow_mut();
        let old = || {
            gone.iter()
                .filter_map(|path| Some((*path, committed.get(*path)?)))
        };
        let unread: BTreeSet<&str> = old()
            .filter(|(path, _)| !named_as_script(path))
            .filter_map(|(_, id)| id.as_deref())
            .filter(|id| !scripts.contains_key(*id))
            .collect();
        let mut read = self.read_blobs(unread.clone(), started_as_script);
        scripts.extend(unread.into_iter().map(|id| {
            let is = read.remove(id).is_none_or(|read| read == Some(true));
            (id.to_string(), is)
        }));
        old()
            .filter(|(path, id)| {
                let is = |id: &String| scripts.get(id) == Some(&true);
                named_as_script(path) || id.as_ref().is_some_and(is)
            })
            .map(|(path, _)| Script {
                path: path.into(),
                since: before.get(path).copied().unwrap_or(now),
                text: None,
            })
            .collect()
    }

    /// What `take` makes of each of these files in the repository, `None` for one it doesn't
    /// have. One that couldn't be read isn't in the answer, and why is said.
    fn read_blobs<T: Send + 'static>(
        &self,
        ids: BTreeSet<&str>,
        take: impl Fn(&mut dyn BufRead) -> io::Result<T> + Send + 'static,
    ) -> BTreeMap<String, Option<T>> {
        if ids.is_empty() {
            return BTreeMap::new();
        }
        let asked: String = ids.iter().map(|id| format!("{id}\n")).collect();
        let files = ids.len();
        let (tell, told) = mpsc::channel();
        let read = self.command(&[], &["cat-file", "--batch"]).and_then(|git| {
            read_until(git, &asked, LONG, self.stopped, move |mut out| {
                for _ in 0..files {
                    // `<id> blob <size>` and the file, or `<id> missing`.
                    let mut line = String::new();
                    out.read_line(&mut line)?;
                    let mut words = line.split_whitespace();
                    let id = words.next().ok_or(io::ErrorKind::UnexpectedEof)?;
                    let mut taken = None;
                    if let Some(size) = words.nth(1).and_then(|size| size.parse().ok()) {
                        let mut file = out.by_ref().take(size);
                        let made = take(&mut file)?;
                        io::copy(&mut file, &mut io::sink())?;
                        // The line's end after it: a file cut short has none.
                        out.read_exact(&mut [0])?;
                        taken = Some(made);
                    }
                    let _ = tell.send((id.to_string(), taken));
                }
                Ok(())
            })
        });
        if let Err(why) = read {
            crate::printing::say_err!(
                "bundle sync: could not read all of {files} committed files, and holds back those that may be scripts: {why}"
            );
        }
        told.try_iter().collect()
    }

    /// A changed file that is still here, if it is a script.
    fn script(&self, path: &str, meta: &fs::Metadata) -> Option<Script> {
        let file = self.root.join(path);
        let named = named_as_script(path);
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
            scripts: RefCell::default(),
            now: self.now,
        };
        let held = self.unfinished.borrow();
        let add = ["--literal-pathspecs", "add", "-A", "-f"];
        let tree = aside
            .whole(&["read-tree", &head])
            .and_then(|()| aside.on_paths(&add, held.keys(), LONG))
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

    /// Windows allows no such names.
    #[cfg(unix)]
    #[test]
    fn a_deleted_script_waits_whatever_its_path_holds() {
        let w = World::new();
        let names = [
            " first",
            "two\nlines",
            "two\nlines.py",
            "a\tb",
            "caf\u{e9}",
            "blank",
        ];
        for name in names {
            fs::write(w.bundle().join(name), "#!/bin/sh\n").unwrap();
        }
        fs::write(w.bundle().join("blank"), "\n\t \u{a0}#!/bin/sh\n").unwrap();
        fs::write(w.bundle().join("plain\nnote"), "text #!").unwrap();
        fs::write(w.bundle().join("empty"), "").unwrap();
        w.sh(
            "cd twin.ouro && git add -A && git -c user.name=o -c user.email=o@x commit -qm old
              git push -q origin main
              echo new > never.py && git add never.py && rm never.py",
        );
        for name in names.iter().chain(&["plain\nnote", "empty"]) {
            fs::remove_file(w.bundle().join(name)).unwrap();
        }
        assert!(w.sync(), "{:?}", w.line());
        let waiting = last_waiting(&w);
        assert_eq!(waiting, BTreeSet::from(names.map(String::from)));
    }

    #[cfg(unix)]
    fn last_waiting(w: &World) -> BTreeSet<String> {
        let record = fs::read_to_string(w.bundle().join("state/bundle-sync.json")).unwrap();
        let record: Value = serde_json::from_str(&record).unwrap();
        record["unfinished"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn a_script_in_place_of_a_folder_keeps_the_folders_scripts_waiting() {
        let w = World::new();
        w.sh("cd twin.ouro && mkdir deploy && echo 1 > deploy/main.py
              git add -A && git -c user.name=o -c user.email=o@x commit -qm old
              git push -q origin main && rm -r deploy && printf '#!/bin/sh\n' > deploy && git add -A
              echo '{\"unfinished\": {\"deploy/main.py\": 1}}' > state/bundle-sync.json");
        assert!(w.sync(), "{:?}", w.line());
        assert!(on_main(&w).contains("deploy/main.py"));
        assert_eq!(saved(&w, "deploy"), "#!/bin/sh");
    }

    #[test]
    fn a_file_in_place_of_a_folder_with_a_script_stops_nothing() {
        for new in ["#!/bin/sh", "plain"] {
            let w = World::new();
            w.sh(&format!(
                "cd twin.ouro && mkdir deploy && echo 1 > deploy/main.py && echo 1 > deploy/readme.md
                  git add -A && git -c user.name=o -c user.email=o@x commit -qm old
                  git push -q origin main && rm -r deploy && echo '{new}' > deploy
                  git add -A && echo 1 > note.md"
            ));
            assert!(w.sync(), "{new}: {:?}", w.line());
            let main = on_main(&w);
            for path in ["deploy/main.py", "deploy/readme.md", "note.md"] {
                assert!(main.contains(path), "{new}: {main}");
            }
            assert_eq!(w.sh("cat twin.ouro/deploy"), new);
        }
    }

    #[test]
    fn a_staged_file_deleted_before_the_first_commit_stops_nothing() {
        let w = World::new();
        w.sh(
            "cd twin.ouro && git checkout -q --orphan fresh && git branch -qD main
              git branch -qm main && echo 1 > gone.py && git add -A && rm gone.py",
        );
        assert!(!w.sync());
        let said = w.line().1;
        // It got as far as the remote's own history, which shares nothing with this one.
        assert!(
            !said.contains("ls-tree") && !said.contains("rev-parse"),
            "{said}"
        );
        assert_eq!(
            w.sh("git -C twin.ouro ls-tree -r --name-only HEAD"),
            ".gitignore\nagent.json"
        );
    }

    #[cfg(unix)]
    mod counted {
        use super::*;
        use crate::patience::eventually;
        use std::os::unix::fs::PermissionsExt;

        /// Runs the calling test again with a `git` that first runs `stand_in`, a shell script.
        /// Returns the folder that git keeps its notes in, in that run only.
        fn with_git(stand_in: &str) -> Option<std::path::PathBuf> {
            if let Some(notes) = std::env::var_os("OURO_TEST_GIT_NOTES") {
                return Some(notes.into());
            }
            let bin = tempfile::tempdir().unwrap();
            let (git, notes) = (bin.path().join("git"), bin.path().join("notes"));
            fs::create_dir(&notes).unwrap();
            let text =
                format!("#!/bin/sh\nexport PATH=\"${{PATH#*:}}\"\n{stand_in}\nexec git \"$@\"\n");
            fs::write(&git, text).unwrap();
            fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
            let path = std::env::var("PATH").unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .arg("--nocapture")
                .env("OURO_TEST_GIT_NOTES", &notes)
                .env("PATH", format!("{}:{path}", bin.path().display()))
                .status()
                .unwrap();
            assert!(status.success());
            None
        }

        #[test]
        fn doctor_names_the_step_a_running_sync_is_at() {
            let held = r#"case "$*" in *ls-remote*)
                touch "$OURO_TEST_GIT_NOTES/asking"
                while [ ! -e "$OURO_TEST_GIT_NOTES/go" ]; do sleep 0.05; done;; esac"#;
            let Some(notes) = with_git(held) else {
                return;
            };
            let w = World::new();
            std::thread::scope(|threads| {
                let sync = threads.spawn(|| w.sync());
                let asking = eventually(|| notes.join("asking").exists());
                let said = w.line().1;
                fs::write(notes.join("go"), "").unwrap();
                assert!(asking && sync.join().unwrap());
                let step = "it has been asking the git remote what it has";
                assert!(said.contains(step), "{said}");
            });
            let (ok, said, _) = w.line();
            assert!(ok && !said.contains("has been running"), "{said}");
        }

        #[test]
        fn a_deleted_script_waits_when_git_cannot_read_what_it_was() {
            let broken = r#"case "$*" in *"cat-file --batch") exit 1;; esac"#;
            if with_git(broken).is_none() {
                return;
            }
            let w = World::new();
            w.sh(
                "cd twin.ouro && printf '#!/bin/sh\n' > tool && echo 1 > part.py
                  echo 'import part' > caller.py && echo 1 > note.md
                  git add -A && git -c user.name=o -c user.email=o@x commit -qm old
                  git push -q origin main && rm tool part.py note.md && echo 2 > caller.py
                  echo '{\"unfinished\": {\"part.py\": 1}}' > state/bundle-sync.json",
            );
            assert!(w.sync(), "{:?}", w.line());
            let main = on_main(&w);
            assert!(main.contains("tool") && main.contains("part.py"), "{main}");
            // Not for longer than any other script.
            w.sh(
                "cd twin.ouro && git checkout -q caller.py
                  echo '{\"unfinished\": {\"part.py\": 1, \"tool\": 1, \"note.md\": 1}}' > state/bundle-sync.json",
            );
            assert!(w.sync(), "{:?}", w.line());
            let main = on_main(&w);
            assert!(
                !main.contains("tool") && !main.contains("part.py"),
                "{main}"
            );
        }

        #[test]
        fn nothing_leaves_when_git_cannot_say_what_was_deleted() {
            let broken = r#"case "$*" in *"ls-tree -r -t -z"*) exit 1;; esac"#;
            if with_git(broken).is_none() {
                return;
            }
            let w = World::new();
            w.sh("cd twin.ouro && echo 1 > part.py
                  git add -A && git -c user.name=o -c user.email=o@x commit -qm old
                  git push -q origin main && rm part.py");
            assert!(!w.sync());
            assert!(on_main(&w).contains("part.py"));
        }

        #[test]
        fn a_try_runs_as_many_git_commands_however_many_files_were_deleted() {
            let Some(notes) = with_git(r#"echo "$@" >> "$OURO_TEST_GIT_NOTES/calls""#) else {
                return;
            };
            let calls = notes.join("calls");
            let tried = |files: usize| {
                let w = World::new();
                let old = w.bundle().join("old");
                fs::create_dir(&old).unwrap();
                for n in 0..files {
                    fs::write(old.join(format!("note{n}.md")), format!("{n}")).unwrap();
                    fs::write(old.join(format!("plain{n}")), format!("{n}")).unwrap();
                    fs::write(old.join(format!("tool{n}")), format!("#!/bin/sh\n{n}")).unwrap();
                    fs::write(old.join(format!("part{n}.py")), format!("{n}")).unwrap();
                    let caller = w.bundle().join(format!("caller{n}.py"));
                    fs::write(caller, format!("import part{n}\n")).unwrap();
                }
                w.sh(
                    "cd twin.ouro && git add -A && git -c user.name=o -c user.email=o@x commit -qm old
                      git push -q origin main && rm -r old
                      for caller in caller*; do echo changed > $caller; done",
                );
                // Seen long ago, so only the scripts that used them keep them back.
                let seen: Unfinished = (0..files).map(|n| (format!("old/part{n}.py"), 1)).collect();
                let record = serde_json::json!({ "unfinished": seen });
                fs::write(
                    w.bundle().join("state/bundle-sync.json"),
                    record.to_string(),
                )
                .unwrap();
                fs::write(&calls, "").unwrap();
                assert!(w.sync(), "{:?}", w.line());
                let ran = fs::read_to_string(&calls).unwrap();
                let main = on_main(&w);
                let left = |name: &str| main.matches(name).count();
                assert_eq!((left("old/note"), left("old/plain")), (0, 0), "{main}");
                assert_eq!((left("old/tool"), left("old/part")), (files, files));
                ran
            };
            let (few, many) = (tried(2), tried(150));
            assert_eq!(few.lines().count(), many.lines().count(), "{few}");
            // A command line can't hold thousands of paths.
            assert!(!few.contains("old/") && !few.contains("caller"), "{few}");
        }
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
