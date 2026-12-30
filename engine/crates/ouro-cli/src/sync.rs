//! Bundle sync: the running daemon keeps the bundle's git remote level with the bundle, for an
//! agent whose `agent.json` has `sync.enabled`. Every quarter of an hour it commits what changed,
//! takes in what the remote has, and pushes. It never forces a push, and a conflict changes no file:
//! it is reported and waits for the agent. It pushes nothing under `state/`, and stops with an
//! error when the bundle's `.gitignore` doesn't keep that folder out. A script that is still being
//! changed waits (see `sync/unfinished.rs`).
//!
//! What happened last is in `state/bundle-sync.json`, which `ouro-v2 doctor` reads.

use ouro_mind::origins::unowned_limits;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, thread};

use ouro_arc::not_live_db;
use ouro_core::{CancelToken, Clock, SystemClock};
use ouro_daemon::heart::git::{SYNC_STALE_MS, address, git_in, run_until, sync_lock, tidying};
use ouro_sandbox::{BackendKind, Launch, Limits, run_foreground};
use serde_json::{Value, json};

mod unfinished;
use unfinished::Unfinished;

const EVERY: Duration = Duration::from_secs(15 * 60);
/// After a failed try, so a dropped network doesn't cost a quarter of an hour.
const RETRY: Duration = Duration::from_secs(3 * 60);
const SHORT: Duration = Duration::from_secs(120);
/// For a step that reads or changes a big bundle, and for the network.
const LONG: Duration = Duration::from_secs(15 * 60);
/// GitHub refuses a push with a file over 100 MB, and one such commit blocks every later push.
const FILE_LIMIT: u64 = 50 * 1024 * 1024;
/// A push this big is worth a look before it meets GitHub's 2 GB limit.
const BIG_PUSH: u64 = 200 * 1024 * 1024;
/// An empty `index.lock` this old was left by a git that died: no step here takes so long.
const DEAD_LOCK: Duration = Duration::from_secs(30 * 60);

/// How long a step waits for another git command to let go of the index.
// 10 s: slugger-mini-ouroboros-4104 2026-12-28, #4426 proposed it and three commits in a row there took 6; guess, not measured
const INDEX_WAIT: Duration = Duration::from_secs(10);

/// When tidying counts as hung. It has its own limit, so that a slow one never fails a sync.
// 1 day: slugger-mini-ouroboros-4080 2026-12-30, #4791 saw one outlast 15 min on a busy Mac; guess, far past any seen
const TIDY_LIMIT_MS: u64 = 24 * 60 * 60 * 1000;

/// Where the files a merge is replacing have their second names meanwhile.
const HOLD: &str = "state/bundle-sync-hold";
/// A failed checkout can change files without changing the index. Survives daemon restarts.
const INTERRUPTED: &str = "state/bundle-sync-interrupted";

struct Settings {
    agent: String,
    remote: String,
    branch: String,
    /// This machine's id, which names its own ref on the remote.
    machine: Option<String>,
}

/// What a git step says when another git command holds the index. It changed nothing then.
const HELD: &str = "index.lock': File exists";

/// Starts the marker of an index that lacks what commits after the one it names changed.
const BEHIND: &str = "behind ";

/// What `git merge --ff-only` says when it stops before it changes any file or the index.
const UNTOUCHED: [&str; 5] = [
    "would be overwritten by merge",
    "would be removed by merge",
    "would lose untracked files in them",
    "Not possible to fast-forward",
    HELD,
];

fn settings(root: &Path) -> Option<Settings> {
    let text = fs::read_to_string(root.join("agent.json")).ok()?;
    let sync = serde_json::from_str::<Value>(&text).ok()?["sync"].take();
    let name = |key: &str, default: &str| sync[key].as_str().unwrap_or(default).to_string();
    (sync["enabled"] == json!(true)).then(|| Settings {
        agent: root
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        remote: name("remote", "origin"),
        branch: name("branch", "main"),
        machine: ouro_core::turn::read_local_machine_id(),
    })
}

/// A daemon's sync, to stop it with.
pub(crate) struct Syncing {
    stopped: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

impl Syncing {
    /// Ends a step that only reads the bundle or talks to the remote, and lets any other finish,
    /// so the process doesn't end in the middle of it.
    pub(crate) fn stop(self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.thread.thread().unpark();
        let _ = self.thread.join();
    }
}

/// A path that both sides touched, and what each did to it.
type Clash = (String, &'static str);
/// A merge's tree, and its clashes.
type Merged = (String, Vec<Clash>);

/// A commit, and what it made one path, as `<mode> <id>`, if it changed that.
struct Step {
    id: String,
    parents: Vec<String>,
    made: Option<String>,
}

const CHANGED_HERE: &str = "changed here, deleted there";
const CHANGED_THERE: &str = "deleted here, changed there";
const CHANGED_BOTH: &str = "changed on both sides";

struct Repo<'a> {
    root: &'a Path,
    to: &'a Settings,
    stopped: &'a AtomicBool,
    email: Option<String>,
    /// Another index than the bundle's own.
    index: Option<PathBuf>,
    /// The scripts that the last commit here left for later, or the last pass before one.
    unfinished: &'a RefCell<Unfinished>,
}

impl Repo<'_> {
    fn run(
        &self,
        args: &[&str],
        stdin: Option<&str>,
        limit: Duration,
        stop: &AtomicBool,
    ) -> Result<String, String> {
        self.run_with(&[], args, stdin, limit, stop)
    }

    fn run_with(
        &self,
        env: &[(&str, &str)],
        args: &[&str],
        stdin: Option<&str>,
        limit: Duration,
        stop: &AtomicBool,
    ) -> Result<String, String> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err("the daemon stopped before this was done".into());
        }
        let mut c: Command = git_in(self.root);
        // The owner's own settings must not sign, stash or watch here.
        for set in [
            "commit.gpgsign=false",
            "core.fsmonitor=false",
            "merge.autoStash=false",
            "advice.diverging=false",
        ] {
            c.args(["-c", set]);
        }
        c.arg("-c").arg(format!("user.name={}", self.to.agent));
        if let Some(email) = &self.email {
            c.arg("-c").arg(format!("user.email={email}"));
        }
        c.args(args);
        // What git says is read here, so it says it untranslated.
        c.env("LC_ALL", "C");
        if let Some(index) = &self.index {
            c.env("GIT_INDEX_FILE", index);
        }
        c.envs(env.iter().copied());
        run_until(c, stdin, limit, stop)
    }

    /// Runs `step`, which changes the index, again until no other git command holds it. That
    /// command may commit, so `step` looks at what it relies on itself.
    fn unheld<T>(&self, mut step: impl FnMut() -> Result<T, String>) -> Result<T, String> {
        let since = Instant::now();
        loop {
            match step() {
                Err(why)
                    if why.contains(HELD)
                        && since.elapsed() < INDEX_WAIT
                        && !self.stopped.load(Ordering::SeqCst) =>
                {
                    thread::sleep(Duration::from_millis(100));
                }
                done => return done,
            }
        }
    }

    /// The tree of what is staged. Git takes the index for this too.
    fn staged_tree(&self) -> Result<String, String> {
        self.unheld(|| self.git(&["write-tree"]))
    }

    /// A short step, always let finish.
    fn git(&self, args: &[&str]) -> Result<String, String> {
        self.run(args, None, SHORT, &AtomicBool::new(false))
            .map(|s| s.trim().to_string())
    }

    /// A step that changes files or the index and may take minutes, let finish when the daemon
    /// stops: git killed in the middle leaves files half changed or its lock behind.
    fn whole(&self, args: &[&str]) -> Result<(), String> {
        self.run(args, None, LONG, &AtomicBool::new(false))
            .map(drop)
    }

    /// A step that may take minutes, and that a stopping daemon ends.
    fn long(&self, args: &[&str]) -> Result<String, String> {
        #[cfg(test)]
        let limit = if args.iter().any(|arg| matches!(*arg, "fetch" | "push")) {
            tests::NETWORK_LIMIT.with(Cell::get)
        } else {
            LONG
        };
        #[cfg(not(test))]
        let limit = LONG;
        self.run(args, None, limit, self.stopped)
            .map(|s| s.trim().to_string())
    }

    /// The paths of a `-z` listing, as they are: a name can start with a space.
    fn list(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let text = self.run(args, None, LONG, self.stopped)?;
        Ok(text
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect())
    }

    fn count(&self, range: &str) -> Result<u64, String> {
        let n = self.git(&["rev-list", "--count", range])?;
        n.parse().map_err(|_| format!("git rev-list said `{n}`"))
    }

    fn tracking_ref(&self) -> String {
        format!("refs/remotes/{}/{}", self.to.remote, self.to.branch)
    }

    fn state_files(&self, revision: &str) -> Result<Vec<String>, String> {
        self.list(&[
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            revision,
            "--",
            "state",
        ])
    }

    /// Apple Git 2.50.1 can report no commits for this filter without an explicit diff.
    /// Ask for names, including on merged branches, but allow a deletion from the remote.
    fn check_outgoing_state(
        &self,
        base: Option<&str>,
        tip: &str,
        tracked: &[String],
    ) -> Result<(), String> {
        let range = base.map_or_else(|| tip.to_string(), |base| format!("{base}..{tip}"));
        let mut paths = self.list(&[
            "log",
            "--format=",
            "--name-only",
            "-z",
            "--full-history",
            "-m",
            "--root",
            "--no-renames",
            "--diff-filter=d",
            &range,
            "--",
            "state",
        ])?;
        if paths.is_empty() {
            return Ok(());
        }
        paths.extend_from_slice(tracked);
        paths.sort();
        paths.dedup();
        let Some(base) = base else {
            return Err(format!(
                "the bundle's history includes {paths:?}. If the remote branch exists, fetch it and let sync retry. Before a first push, remove state/ from every commit that includes it"
            ));
        };
        let fork = self.git(&["merge-base", base, tip])?;
        Err(format!(
            "a commit that isn't on the remote yet includes state/ files. Keep these local: {paths:?}. A later deletion still sends the earlier commit. Pause sync, save any staged edits and fetch the remote. If the base is still current and all commits since it are private, combine them with `git reset --soft {fork} && git rm -rf --cached --ignore-unmatch -- state` in the bundle. This keeps the files on disk. Resume sync to commit the rest"
        ))
    }

    /// Whether the bundle is as sync needs it. Asked again before each change, since the agent
    /// or a person may use git here meanwhile.
    fn ready(&self) -> Result<(), String> {
        let on = self.git(&["symbolic-ref", "--short", "HEAD"])?;
        if on != self.to.branch {
            return Err(format!(
                "the bundle is on branch `{on}`, and sync pushes `{}`",
                self.to.branch
            ));
        }
        for unfinished in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
        ] {
            if self.root.join(".git").join(unfinished).exists() {
                if unfinished == "MERGE_HEAD" && self.root.join(INTERRUPTED).exists() {
                    return Err("the bundle has an unfinished merge. Review conflicts with `git status`, `git diff --ours` and `git diff --theirs`, settle the files, then stage and commit the resolution".into());
                }
                return Err(format!(
                    "a merge, revert or rebase in the bundle is unfinished (.git/{unfinished})"
                ));
            }
        }
        if !self.git(&["ls-files", "-u"])?.is_empty() {
            return Err(
                "files in the bundle have conflicts to settle (`git status` lists them)".into(),
            );
        }
        ouro_arc::assert_state_ignored(self.root).map_err(|e| e.to_string())?;
        let tracked = self.list(&["ls-files", "-z", "--", "state"])?;
        if !tracked.is_empty() {
            // This check runs before fetch. Don't suggest a removal commit on top of a local add.
            let head = self.git(&["rev-parse", "--revs-only", "HEAD"])?;
            if !head.is_empty() {
                let base = self.git(&["rev-parse", "--revs-only", &self.tracking_ref()])?;
                self.check_outgoing_state(
                    (!base.is_empty()).then_some(base.as_str()),
                    &head,
                    &tracked,
                )?;
                // The remote may have removed a published file that HEAD still tracks.
                if !self.state_files(&head)?.is_empty() {
                    return Err(format!(
                        "git tracks {tracked:?} and state/ files are in published history. Save any staged edits, then run `git rm -rf --cached -- state` in the bundle. Sync will commit the removal. The files stay on disk and in earlier remote history"
                    ));
                }
            }
            return Err(format!(
                "git tracks {tracked:?}. These files are only staged. Save any edits that exist only in the index, then run `git rm -rf --cached -- state` in the bundle. This keeps the files on disk"
            ));
        }
        Ok(())
    }

    /// Why `agent.json` stays out: it has a limit that no commit has yet and nobody owns.
    fn new_limits(&self) -> Option<String> {
        let unowned = |text: &str| {
            let agent: Value = serde_json::from_str(text).unwrap_or_default();
            agent.as_object().map(unowned_limits).unwrap_or_default()
        };
        let before = unowned(&self.git(&["show", "HEAD:./agent.json"]).unwrap_or_default());
        let mut now = unowned(&fs::read_to_string(self.root.join("agent.json")).ok()?);
        now.retain(|limit| !before.contains(limit));
        let named: Vec<String> = now.iter().map(|(p, v)| format!("`{p}`: {v}")).collect();
        (!named.is_empty()).then(|| format!("agent.json (nobody owns {})", named.join(", ")))
    }

    fn moved_head(&self, before: &str) -> Result<Option<String>, String> {
        let branch = format!("refs/heads/{}", self.to.branch);
        let now = self.git(&["rev-parse", "--revs-only", &branch])?;
        if now == before {
            return Ok(None);
        }
        if before.is_empty() || now.is_empty() || self.count(&format!("{now}..{before}"))? != 0 {
            return Err(
                "the bundle's branch changed history during sync; check `git status`".into(),
            );
        }
        Ok(Some(now))
    }

    fn still_at(&self, head: &str) -> Result<(), String> {
        self.ready()?;
        if self.git(&["rev-parse", "--verify", "HEAD"])? != head {
            return Err("the bundle moved again during recovery; check `git status`".into());
        }
        Ok(())
    }

    fn mark(&self, pending: &str) -> Result<(), String> {
        fs::write(self.root.join(INTERRUPTED), self.marked(pending))
            .map_err(|e| format!("could not record the pending bundle update: {e}"))
    }

    fn clear(&self) -> Result<(), String> {
        fs::remove_file(self.root.join(INTERRUPTED))
            .map_err(|e| format!("could not clear the pending bundle update: {e}"))
    }

    /// A failed checkout needs a clean working tree before any staging. A failed commit doesn't:
    /// it changed no file, so the next one starts from the files as they are.
    fn settled(&self) -> Result<(), String> {
        let pending = match fs::read_to_string(self.root.join(INTERRUPTED)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("could not read the pending bundle update: {e}")),
        };
        let mut pending = pending.split('\0');
        let what = pending.next().unwrap_or_default();
        let held: Vec<&str> = pending.collect();
        if let Some(before) = what.strip_prefix(BEHIND) {
            let branch = format!("refs/heads/{}", self.to.branch);
            let now = self.git(&["rev-parse", "--revs-only", &branch])?;
            if !now.is_empty() {
                let base = if before.is_empty() {
                    self.git(&["mktree"])?
                } else {
                    before.to_string()
                };
                self.take_in(&base, &now)?;
            }
            return self.clear();
        }
        // Versions before 2026-12-24 marked commits too.
        if !what.starts_with("commit ")
            && self
                .list(&[
                    "status",
                    "--porcelain",
                    "-z",
                    "--no-renames",
                    "--untracked-files=all",
                ])?
                .iter()
                .any(|line| line.get(3..).is_none_or(|path| !held.contains(&path)))
        {
            if what == "merge" {
                return Err(self.manual_merge());
            }
            return Err(format!(
                "a merge stopped while it was replacing files, so some may be half done. Look at `git diff HEAD` and put back what nobody meant to change. When all that is left is edits to keep, delete `{INTERRUPTED}` and sync goes on"
            ));
        }
        self.clear()
    }

    /// Stages what changed. Returns the commit it was staged on, what it left out, each with why,
    /// whether agent.json is among those, and every path that may have changed.
    fn stage(&self) -> Result<(String, Vec<String>, bool, Vec<String>), String> {
        let mut left_out = Vec::from_iter(self.new_limits());
        let unowned = !left_out.is_empty();
        let mut add = vec!["add".to_string(), "-A".into(), "--".into(), ".".into()];
        let changed = self.list(&["ls-files", "-z", "-m", "-o", "--exclude-standard"])?;
        let mut maybe = self.list(&["diff", "--cached", "--name-only", "-z", "--no-renames"])?;
        maybe.extend(changed.iter().cloned());
        let waiting = self.find_unfinished(&maybe);
        for path in waiting.keys() {
            add.push(format!(":(exclude,literal){path}"));
        }
        // Only added to until the commit is made: one tried again, now or in a later pass, still
        // has to know when a deletion was first seen.
        self.unfinished.borrow_mut().extend(waiting);
        for path in changed {
            // Listed as a folder: a git repository of its own, of which git would keep a link.
            let nested = path.ends_with('/');
            if unowned && path == "agent.json" {
                add.push(":(exclude,literal)agent.json".into());
            } else if nested
                || fs::metadata(self.root.join(&path)).is_ok_and(|m| m.len() > FILE_LIMIT)
            {
                add.push(format!(":(exclude,literal){}", path.trim_end_matches('/')));
                left_out.push(why_out(&path, nested));
            }
        }
        self.ready()?;
        let branch = format!("refs/heads/{}", self.to.branch);
        // An unborn branch has no revision yet, but can still take its first commit.
        let before = self.git(&["rev-parse", "--revs-only", &branch])?;
        self.settled()?;
        self.whole(&add.iter().map(String::as_str).collect::<Vec<_>>())?;
        Ok((before, left_out, unowned, maybe))
    }

    /// Commits what changed. Returns what it left out, each with why.
    fn commit(&self, again: &mut u8) -> Result<Vec<String>, String> {
        const RESTAGED: &str = "the staged files changed during sync; check `git status`";
        let big = |bytes: u64| bytes > FILE_LIMIT;
        let branch = format!("refs/heads/{}", self.to.branch);
        let (before, mut left_out, unowned, mut maybe) = self.unheld(|| self.stage())?;
        let mut tree = self.staged_tree()?;

        // What is staged now is what counts: a file can grow, or have been staged before.
        let base = if before.is_empty() {
            self.git(&["mktree"])?
        } else {
            before.clone()
        };
        let changes = |tree: &str| {
            self.list(&[
                "diff",
                "--raw",
                "-z",
                "--no-renames",
                "--no-abbrev",
                "--no-ext-diff",
                &base,
                tree,
                "--",
            ])
        };
        let raw = changes(&tree)?;
        // `:<old mode> <new mode> <old id> <new id> <status>`, then the path.
        let staged: Vec<(&str, &str, &str)> = raw
            .as_chunks()
            .0
            .iter()
            .filter_map(|[meta, path]| {
                let mut f = meta.split(' ').skip(1);
                let mode = f.next()?;
                Some((mode, f.nth(1)?, path.as_str()))
            })
            .collect();
        let ids: String = staged.iter().map(|(_, id, _)| format!("{id}\n")).collect();
        let sizes = self.run(
            &["cat-file", "--batch-check=%(objectsize)"],
            Some(&ids),
            LONG,
            self.stopped,
        )?;
        // Asked again: one could have been saved since.
        maybe.extend(staged.iter().map(|(_, _, path)| path.to_string()));
        let unfinished = self.find_unfinished(&maybe);
        let mut unstage = vec!["--literal-pathspecs", "reset", "--quiet", &base, "--"];
        let paths = unstage.len();
        for ((mode, _, path), size) in staged.iter().zip(sizes.lines()) {
            let nested = *mode == "160000";
            if unfinished.contains_key(*path) || (unowned && *path == "agent.json") {
                unstage.push(path);
            } else if nested || size.parse().is_ok_and(big) {
                unstage.push(path);
                let said = why_out(path, nested);
                if !left_out.contains(&said) {
                    left_out.push(said);
                }
            }
        }
        let unstaged = unstage.len() - paths;
        if self.staged_tree()? != tree {
            return self.start_over(&before, again, RESTAGED.into());
        }
        if unstaged > 0 {
            let same = self.unheld(|| {
                self.ready()?;
                let same = self.git(&["rev-parse", "--revs-only", &branch])? == before
                    && self.git(&["write-tree"])? == tree;
                if same {
                    self.git(&unstage)?;
                }
                Ok(same)
            })?;
            if !same {
                return self.start_over(&before, again, RESTAGED.into());
            }
            let kept = self.staged_tree()?;
            // Compare complete entries, including modes and blob IDs. Even an
            // excluded path could have been staged again after the reset.
            let expected = raw
                .as_chunks::<2>()
                .0
                .iter()
                .filter(|[_, path]| !unstage[paths..].contains(&path.as_str()))
                .flatten();
            if !changes(&kept)?.iter().eq(expected) {
                return self.start_over(&before, again, RESTAGED.into());
            }
            tree = kept;
        }
        if staged.len() == unstaged {
            self.unfinished.replace(unfinished);
            return Ok(left_out);
        }
        // Bind the tree to the parent we inspected. `git commit` would choose its own, possibly
        // after a commit made through a separate index.
        let message = format!("{} sync: update", self.to.agent);
        let mut args = vec!["commit-tree", &tree, "-m", &message];
        if !before.is_empty() {
            args.extend(["-p", &before]);
        }
        let commit = self.git(&args)?;
        self.ready()?;
        match self.git(&["update-ref", &branch, &commit, &before]) {
            Ok(_) => {
                self.unfinished.replace(unfinished);
                Ok(left_out)
            }
            Err(why) => self.start_over(&before, again, why),
        }
    }

    /// Commits again, from the files, when a commit moved the branch from `before` meanwhile.
    /// Fails with `why` when none did, or no try is left.
    fn start_over(&self, before: &str, again: &mut u8, why: String) -> Result<Vec<String>, String> {
        if !self.catch_up(before)? || *again == 0 {
            return Err(why);
        }
        *again -= 1;
        self.commit(again)
    }

    /// Whether commits moved the branch from `before`. If so, the index takes what they changed.
    /// Until it has, a marker says so: `add` skips ignored and big files, so the next pass would
    /// commit those of theirs as deleted.
    fn catch_up(&self, before: &str) -> Result<bool, String> {
        self.mark(&format!("{BEHIND}{before}"))?;
        let moved = self.unheld(|| {
            let Some(now) = self.moved_head(before)? else {
                return Ok(false);
            };
            self.take_in(before, &now)?;
            Ok(true)
        })?;
        self.clear()?;
        Ok(moved)
    }

    /// Gives the index every path that differs between two commits, as the second has it.
    fn take_in(&self, before: &str, now: &str) -> Result<(), String> {
        let theirs = self.list(&["diff", "--name-only", "-z", "--no-renames", before, now])?;
        if theirs.is_empty() {
            return Ok(());
        }
        let mut reset = vec!["--literal-pathspecs", "reset", "--quiet", now, "--"];
        reset.extend(theirs.iter().map(String::as_str));
        self.ready()?;
        self.git(&reset)?;
        Ok(())
    }

    /// The merge of two commits, made beside the files, and every path the two sides clash on.
    fn merged_tree(&self, ours: &str, theirs: &str, how: &str) -> Result<Merged, String> {
        // With --stdin git exits 0 on a conflict too. All it says is NUL-separated: whether the
        // merge is clean, its tree, then `<mode> <id> <stage>\t<path>` for each side of a conflict.
        let output = self.run(
            &[
                "merge-tree",
                "--write-tree",
                "--stdin",
                "--no-messages",
                "-z",
                how,
            ],
            Some(&format!("{ours} {theirs}\n")),
            SHORT,
            self.stopped,
        )?;
        let mut fields = output.split('\0');
        let (Some(clean @ ("0" | "1")), Some(tree)) = (fields.next(), fields.next()) else {
            return Err("git merge-tree did not report a merge result".into());
        };
        let mut stages: BTreeMap<&str, String> = BTreeMap::new();
        for (side, path) in fields.filter_map(|f| f.split_once('\t')) {
            stages.entry(path).or_default().extend(side.chars().last());
        }
        let mut clashes: Vec<Clash> = stages
            .into_iter()
            .map(|(path, has)| {
                let what = match has.as_str() {
                    "12" => CHANGED_HERE,
                    "13" => CHANGED_THERE,
                    _ => CHANGED_BOTH,
                };
                (path.to_string(), what)
            })
            .collect();
        // Git can stop without naming a file, as when one side split a folder in two.
        if clean == "0" && clashes.is_empty() {
            clashes.push((
                ".".into(),
                "folders moved on one side, changed on the other",
            ));
        }
        Ok((tree.to_string(), clashes))
    }

    /// What `path` is in a commit, as `<mode> <id>`. None when it isn't there, or is a folder.
    fn entry(&self, commit: &str, path: &str) -> Result<Option<String>, String> {
        let said = self.git(&["--literal-pathspecs", "ls-tree", "-z", commit, "--", path])?;
        let mut f = said.split(['\t', ' ']);
        Ok(match (f.next(), f.next(), f.next()) {
            (Some(mode), Some(kind), Some(id)) if kind != "tree" => Some(format!("{mode} {id}")),
            _ => None,
        })
    }

    /// Every commit from `base` to `tip`, newest first, with what it made `path`. Only commits that
    /// come after `base` count: an older branch merged since then still has what `base` replaced.
    fn steps(&self, base: &str, tip: &str, path: &str) -> Result<Vec<Step>, String> {
        let commits = self.long(&[
            "rev-list",
            "--topo-order",
            "--parents",
            "--ancestry-path",
            tip,
            &format!("^{base}"),
        ])?;
        let mut steps: Vec<Step> = commits
            .lines()
            .map(|line| {
                let mut ids = line.split(' ').map(str::to_string);
                Step {
                    id: ids.next().unwrap_or_default(),
                    parents: ids.collect(),
                    made: None,
                }
            })
            .collect();
        let ids: String = steps.iter().map(|s| format!("{}\n", s.id)).collect();
        let said = self.run(
            &[
                "--literal-pathspecs",
                "diff-tree",
                "--stdin",
                "-r",
                "-m",
                "--raw",
                "-z",
                "--no-renames",
                "--no-abbrev",
                "--",
                path,
            ],
            Some(&ids),
            LONG,
            self.stopped,
        )?;
        // The commit, then for each change
        // `:<old mode> <new mode> <old id> <new id> <status>` and the path.
        let (mut made, mut commit) = (BTreeMap::new(), "");
        let mut fields = said.split('\0');
        while let Some(field) = fields.next() {
            let mut f = field.split_whitespace();
            if !field.starts_with(':') {
                commit = f.next().unwrap_or_default();
                continue;
            }
            if let (Some(mode), Some(id)) = (f.nth(1), f.nth(1)) {
                made.insert(commit, format!("{mode} {id}"));
            }
            fields.next();
        }
        for step in &mut steps {
            step.made = made.remove(step.id.as_str());
        }
        Ok(steps)
    }

    /// Whether `ahead` was where `behind` is now, and what else it took in is new to `behind`. A
    /// side that had any of that and went back did so on purpose.
    fn built_on(
        &self,
        base: &str,
        behind: &str,
        ahead: &str,
        path: &str,
        entry: &str,
    ) -> Result<bool, String> {
        let left: BTreeSet<String> = self
            .steps(base, behind, path)?
            .into_iter()
            .filter_map(|s| s.made)
            .filter(|made| made != entry)
            .collect();
        let steps = self.steps(base, ahead, path)?;
        let met = |s: &Step| s.made.as_deref() == Some(entry);
        // The commits that lead to a meeting, and those that come after one.
        let (mut before, mut after) = (BTreeSet::new(), BTreeSet::new());
        for s in &steps {
            if met(s) || before.contains(s.id.as_str()) {
                before.insert(s.id.as_str());
                before.extend(s.parents.iter().map(String::as_str));
            }
        }
        for s in steps.iter().rev() {
            if met(s) || s.parents.iter().any(|p| after.contains(p.as_str())) {
                after.insert(s.id.as_str());
            }
        }
        if after.is_empty() {
            return Ok(false);
        }
        let (led, rest): (Vec<&Step>, Vec<&Step>) =
            steps.iter().partition(|s| before.contains(s.id.as_str()));
        // Every way to a meeting starts at the base, whose version a merge can bring in again.
        let start = self.entry(base, path)?;
        let led: BTreeSet<&String> = led
            .iter()
            .filter_map(|s| s.made.as_ref())
            .chain(&start)
            .collect();
        // Another copy's branch may bring a version again that both sides had moved on from.
        Ok(!rest.iter().any(|s| {
            s.made.as_ref().is_some_and(|made| {
                left.contains(made) && (after.contains(s.id.as_str()) || !led.contains(made))
            })
        }))
    }

    /// The commit that `commit` would be with these paths as given, reached by no branch.
    fn with_entries(&self, commit: &str, entries: &[(&str, String)]) -> Result<String, String> {
        if entries.is_empty() {
            return Ok(commit.to_string());
        }
        let scratch = tempfile::tempdir_in(self.root.join("state")).map_err(|e| e.to_string())?;
        // `canonicalize` gives a `\\?\` path on Windows, where git can't write.
        let index = std::path::absolute(scratch.path().join("index")).map_err(|e| e.to_string())?;
        let index = index
            .to_str()
            .ok_or("the temporary index path is not UTF-8")?;
        // One date for every try, so a clash that stays doesn't leave another commit each time.
        let env = [
            ("GIT_INDEX_FILE", index),
            ("GIT_AUTHOR_DATE", "@0 +0000"),
            ("GIT_COMMITTER_DATE", "@0 +0000"),
        ];
        let git = |args: &[&str], stdin: Option<&str>| {
            self.run_with(&env, args, stdin, LONG, self.stopped)
                .map(|s| s.trim().to_string())
        };
        let lines: String = entries
            .iter()
            .map(|(path, entry)| format!("{entry}\t{path}\0"))
            .collect();
        git(&["read-tree", commit], None)?;
        git(&["update-index", "-z", "--index-info"], Some(&lines))?;
        let tree = git(&["write-tree"], None)?;
        git(
            &["commit-tree", &tree, "-p", commit, "-m", "caught up"],
            None,
        )
    }

    /// The two commits with every clashing file as the side that already took in the other's left
    /// it: git compares only the ends with their base, so the same change committed twice and then
    /// built on is a clash to it. None unless that settles every clash, so what is reported is all
    /// that a person will meet.
    fn caught_up(
        &self,
        ours: &str,
        theirs: &str,
        clashes: &[Clash],
    ) -> Result<Option<(String, String)>, String> {
        if clashes.is_empty() || clashes.iter().any(|(_, what)| *what != CHANGED_BOTH) {
            return Ok(None);
        }
        // With no base or several, which version came first can't be told.
        let bases = self.git(&["merge-base", "--all", ours, theirs])?;
        let mut bases = bases.lines();
        let (Some(base), None) = (bases.next(), bases.next()) else {
            return Ok(None);
        };
        let (mut to_ours, mut to_theirs) = (vec![], vec![]);
        for (path, _) in clashes {
            let (Some(here), Some(there)) = (self.entry(ours, path)?, self.entry(theirs, path)?)
            else {
                return Ok(None);
            };
            match (
                self.built_on(base, ours, theirs, path, &here)?,
                self.built_on(base, theirs, ours, path, &there)?,
            ) {
                (true, false) => to_ours.push((path.as_str(), there)),
                (false, true) => to_theirs.push((path.as_str(), here)),
                _ => return Ok(None),
            }
        }
        Ok(Some((
            self.with_entries(ours, &to_ours)?,
            self.with_entries(theirs, &to_theirs)?,
        )))
    }

    /// `merged_tree`, with only the clashes that a person has to settle. A file under `arc/` that
    /// one side deleted and the other changed needs nobody. The merge keeps it, as git does: a
    /// machine deletes only its own export of a record it no longer has, and the change is the
    /// other machine's. Nor does a file whose one side is an earlier version of the other.
    fn settled_tree(&self, ours: &str, theirs: &str) -> Result<Merged, String> {
        let left = |mut merged: Merged| {
            merged.1.retain(|(path, what)| {
                // Git gives a file whose name is now a folder's another name, with a `~`.
                !path.starts_with("arc/")
                    || path.contains('~')
                    || ![CHANGED_HERE, CHANGED_THERE].contains(what)
            });
            merged
        };
        let settle = |how: &str| {
            let merged = left(self.merged_tree(ours, theirs, how)?);
            // Git makes this merge too, so a clash it named no file for still shows.
            match self.caught_up(ours, theirs, &merged.1)? {
                Some((ours, theirs)) => self.merged_tree(&ours, &theirs, how).map(left),
                None => Ok(merged),
            }
        };
        let merged = settle("-Xfind-renames")?;
        // Records look alike, so git can take one deleted and another added for a rename.
        if !merged.1.is_empty()
            && merged.1.iter().all(|(path, _)| path.starts_with("arc/"))
            && let Ok(apart) = settle("-Xno-renames")
            && apart.1.is_empty()
        {
            return Ok(apart);
        }
        Ok(merged)
    }

    /// Takes in what the remote has and this bundle hasn't. The merge is made beside the files
    /// and only then moved to, so a conflict changes none of them.
    fn merge(
        &self,
        ours: &str,
        theirs: &str,
        again: &mut u8,
        left_out: &mut Vec<String>,
    ) -> Result<(), String> {
        let state = self.state_files(theirs)?;
        if !state.is_empty() {
            return Err(format!(
                "the remote has {state:?}, which would replace this machine's own files. In a checkout that already tracks them, save any staged edits, run `git rm -rf --cached -- state`, commit the removal and push. This keeps the files on disk"
            ));
        }
        self.ready()?;
        let to = if self.count(&format!("{theirs}..{ours}"))? == 0 {
            theirs.to_string()
        } else {
            let (tree, clashes) = self.settled_tree(ours, theirs)?;
            if !clashes.is_empty() {
                let (remote, branch) = (&self.to.remote, &self.to.branch);
                let each = clashes
                    .iter()
                    .map(|(path, what)| format!("`{path}` ({what})"));
                return Err(format!(
                    "the bundle and its remote don't agree on {}. In the bundle, run `git merge {remote}/{branch}`, settle the conflicts and commit",
                    Vec::from_iter(each).join(", ")
                ));
            }
            let message = format!("{} sync: merge", self.to.agent);
            self.git(&[
                "commit-tree",
                &tree,
                "-p",
                ours,
                "-p",
                theirs,
                "-m",
                &message,
            ])?
        };
        self.unfinished_in(ours, &to)?;
        self.mark(ours)?;
        let started = Cell::new(false);
        let merged = self.unheld(|| {
            started.set(false);
            self.checkout(ours, &to, || {
                self.still_at(ours)?;
                started.set(true);
                self.whole(&[
                    "merge",
                    "--quiet",
                    "--ff-only",
                    "--no-overwrite-ignore",
                    &to,
                ])
            })
        });
        let Err(why) = merged else {
            return self.clear();
        };
        // Nothing was changed: git never ran, or it says so. Something here, as the running daemon
        // does all day, wrote or committed after sync's commit. What it wrote is the next one's.
        let refused = !started.get() || UNTOUCHED.iter().any(|said| why.contains(said));
        if refused {
            self.catch_up(ours)?;
        } else if let Some(now) = self.moved_head(ours)? {
            self.recover(ours, &to, &now, theirs)?;
        } else {
            return Err(why);
        }
        if *again == 0 {
            return Err(why);
        }
        *again -= 1;
        if refused {
            *left_out = self.commit(again)?;
        }
        let now = self.git(&["rev-parse", "HEAD"])?;
        self.merge(&now, theirs, again, left_out)
    }

    /// Restore a known checkout even on the last try. Anything we cannot account
    /// for must stay out of the next pass's `git add`, including partial checkouts.
    fn recover(&self, old: &str, target: &str, local: &str, theirs: &str) -> Result<(), String> {
        let tree = |rev: &str| self.git(&["rev-parse", &format!("{rev}^{{tree}}")]);
        let index = self.staged_tree()?;
        if index == tree(target)? {
            // The writer's separate index may make its files look like edits.
            let edits = self.list(&["ls-files", "-z", "-m", "-o", "--exclude-standard"])?;
            if !edits.is_empty() {
                if self.others_in(&edits) && self.needs_handoff(target, local, theirs)? {
                    return self.handoff(target, local, theirs);
                }
                self.read_index(local, old, local)?;
            }
            self.unheld(|| {
                self.still_at(local)?;
                self.checkout(target, local, || {
                    // The hard links changed ctime. Refresh before checking for edits.
                    self.still_at(local)?;
                    if self.unfinished.borrow().is_empty() {
                        self.whole(&["update-index", "--refresh"])?;
                    } else {
                        // Quietly, since a script that waits always has edits. No other file may.
                        self.whole(&["update-index", "-q", "--refresh"])?;
                        if self.others_in(&self.list(&["diff-files", "--name-only", "-z"])?) {
                            return Err("files changed during sync; check `git status`".into());
                        }
                    }
                    self.still_at(local)?;
                    self.whole(&["read-tree", "-m", "-u", target, local])
                })
            })?;
        } else if index == tree(old)? {
            self.read_index(local, old, local)?;
        } else if index != tree(local)? {
            return Err("the staged files changed during sync; check `git status`".into());
        }
        self.still_at(local)?;
        self.settled()
    }

    /// Moves only the index from one commit to another, while the branch is at `local`.
    fn read_index(&self, local: &str, from: &str, to: &str) -> Result<(), String> {
        self.unheld(|| {
            self.still_at(local)?;
            self.whole(&["read-tree", "-m", "-i", from, to])
        })
    }

    /// A scratch merge can leave a cleanly merged file in the index only.
    /// Staging the actual checkout during resolution would undo that merge.
    fn needs_handoff(&self, target: &str, local: &str, theirs: &str) -> Result<bool, String> {
        if self.settled_tree(local, theirs)?.1.is_empty() {
            return Ok(false);
        }
        let (tree, clashes) = self.merged_tree(local, theirs, "-Xfind-renames")?;
        let changed = self.list(&[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            target,
            &tree,
            "--",
        ])?;
        if changed
            .iter()
            .any(|path| !clashes.iter().any(|(p, _)| p == path))
        {
            self.mark("merge")?;
            return Err(self.manual_merge());
        }
        Ok(true)
    }

    fn manual_merge(&self) -> String {
        format!(
            "the interrupted checkout differs from the merge outside the conflicts. Save unsaved edits separately, restore the affected files and index from HEAD, run `git merge {}/{}`, settle the conflicts, reapply your edits and commit",
            self.to.remote, self.to.branch
        )
    }

    /// Let Git record the real merge parents and conflict stages, but send its
    /// checkout to scratch space: the bundle has edits that must stay in place.
    fn handoff(&self, target: &str, local: &str, theirs: &str) -> Result<(), String> {
        let scratch = tempfile::tempdir_in(self.root.join("state")).map_err(|e| e.to_string())?;
        let work = scratch.path().canonicalize().map_err(|e| e.to_string())?;
        let work = work
            .to_str()
            .ok_or("the temporary merge path is not UTF-8")?;
        self.read_index(local, target, local)?;
        self.still_at(local)?;
        let result = self.unheld(|| {
            self.still_at(local)?;
            self.whole(&[
                "--git-dir=.git",
                &format!("--work-tree={work}"),
                "merge",
                "--no-commit",
                "--no-ff",
                "--no-overwrite-ignore",
                theirs,
            ])
        });
        // No MERGE_HEAD and no unmerged entries: Git refused the handoff (for
        // example a required filter could not run outside the bundle). Reverse
        // only our index transition. The working files never moved.
        self.read_index(local, local, target)?;
        result?;
        Err("the bundle changed while starting the merge; check `git status`".into())
    }

    fn checkout(
        &self,
        from: &str,
        to: &str,
        apply: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let changing = self.list(&[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--diff-filter=a",
            from,
            to,
        ])?;
        self.hold(&changing);
        let result = apply();
        // If this can't be told now, the next try does it.
        let _ = self.settle_held();
        result
    }

    /// Gives each file a merge is about to replace a second name. Git checks them all for edits
    /// first and then replaces them one by one, so an edit in between would be in no file and no
    /// commit. This catches one made in place, not one that swaps a new file in by rename.
    fn hold(&self, paths: &[String]) {
        for path in paths {
            let (file, held) = (self.root.join(path), self.root.join(HOLD).join(path));
            // Best effort: a file that can't have a second name is merged without one.
            if fs::symlink_metadata(&file).is_ok_and(|m| m.is_file())
                && let Some(folder) = held.parent()
                && fs::create_dir_all(folder).is_ok()
            {
                let _ = fs::hard_link(&file, &held);
            }
        }
    }

    /// Drops the second names, after a merge or a daemon that died in one. A file whose text is
    /// neither in git nor in the bundle was edited while it was replaced: it is kept.
    fn settle_held(&self) -> Result<(), String> {
        let hold = self.root.join(HOLD);
        let files = files_in(&hold);
        if !files.is_empty() {
            let names: String = files
                .iter()
                .map(|f| format!("{HOLD}/{}\n", f.to_string_lossy()))
                .collect();
            let none = AtomicBool::new(false);
            let ids = self.run(&["hash-object", "--stdin-paths"], Some(&names), LONG, &none)?;
            let known = self.run(&["cat-file", "--batch-check"], Some(&ids), LONG, &none)?;
            let kept = kept_path(self.root).join(SystemClock.now_ms().to_string());
            for (file, known) in files.iter().zip(known.lines()) {
                let held = hold.join(file);
                let text = |p: &Path| not_live_db(p).and_then(fs::read).ok();
                let same = text(&held) == text(&self.root.join(file));
                if known.ends_with(" missing") && !same {
                    let to = kept.join(file);
                    to.parent()
                        .map_or(Ok(()), fs::create_dir_all)
                        .and_then(|()| fs::rename(&held, &to))
                        .map_err(|e| format!("could not keep an edited file: {e}"))?;
                }
            }
        }
        let _ = fs::remove_dir_all(&hold);
        Ok(())
    }
}

fn kept_path(root: &Path) -> PathBuf {
    root.join("state/bundle-sync-kept")
}

/// Every file under `dir`, as paths from it.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(dir.join(&folder))
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = folder.join(entry.file_name());
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}

fn why_out(path: &str, nested: bool) -> String {
    let path = path.trim_end_matches('/');
    if nested {
        format!("{path} (a git repository of its own)")
    } else {
        format!("{path} (over 50 MB)")
    }
}

fn clear_dead_lock(root: &Path) {
    let lock = root.join(".git/index.lock");
    // Only an empty one: a commit that waits in an editor holds a full lock for as long.
    let dead = fs::metadata(&lock).is_ok_and(|m| {
        m.len() == 0
            && m.modified()
                .ok()
                .and_then(|at| SystemTime::now().duration_since(at).ok())
                .is_some_and(|age| age > DEAD_LOCK)
    });
    if dead && fs::remove_file(&lock).is_ok() {
        eprintln!("bundle sync: removed an index.lock that a git process left behind");
    }
}

/// One try, and `again` more shared between competing local commits and remote pushes.
/// Returns what it pushed, `null` when the remote was level already.
fn cycle(
    root: &Path,
    to: &Settings,
    stopped: &AtomicBool,
    unfinished: &RefCell<Unfinished>,
    mut again: u8,
) -> Result<Value, String> {
    let (remote, branch) = (to.remote.as_str(), to.branch.as_str());
    if !root.join(".git").is_dir() {
        return Err("the bundle is not a git repository of its own".into());
    }
    if remote.starts_with('-') || remote.contains([':', '/']) {
        return Err("`sync.remote` in agent.json must be the name of a git remote, such as `origin`, not an address".into());
    }
    let mut repo = Repo {
        root,
        to,
        stopped,
        email: None,
        index: None,
        unfinished,
    };
    let theirs = repo.tracking_ref();
    repo.email = Some(address(|args| repo.git(args), &to.agent, &theirs));
    clear_dead_lock(root);
    repo.settle_held()?;
    repo.ready()?;
    let mut left_out = repo.commit(&mut again)?;

    let head = format!("refs/heads/{branch}");
    let own = to.machine.as_deref().map(unfinished::own_ref);
    let mut ask = vec!["ls-remote", remote, &head];
    ask.extend(own.as_deref());
    let refs = repo.long(&ask)?;
    let has = |name: &str| {
        let mut refs = refs.lines().filter_map(|line| line.split_once('\t'));
        refs.find(|(_, at)| *at == name).map(|(commit, _)| commit)
    };
    if has(&head).is_none() {
        repo.check_outgoing_state(None, &head, &[])?;
        return Err(format!(
            "the remote has no `{branch}` yet, and a first push puts the whole bundle there. Once its owner agrees, run `git push {remote} {branch}` in the bundle"
        ));
    }
    repo.long(&["fetch", "--quiet", remote, &format!("+{head}:{theirs}")])?;
    let saved = own.as_deref().and_then(has);
    let mut unsaved = None;
    if !repo.unfinished.borrow().is_empty() {
        // Before the merge, which may have to wait.
        unsaved = repo.save_unfinished(&theirs, saved).err();
    }
    let behind = format!("{head}..{theirs}");
    if repo.count(&behind)? > 0 {
        let ours = repo.git(&["rev-parse", &head])?;
        let theirs = repo.git(&["rev-parse", &theirs])?;
        repo.merge(&ours, &theirs, &mut again, &mut left_out)
            .map_err(|why| match &unsaved {
                Some(unsaved) => format!("{why}. The scripts that wait here couldn't be saved on the remote either: {unsaved}"),
                None => why,
            })?;
    }

    let mut pushed = Value::Null;
    let commit = repo.git(&["rev-parse", &head])?;
    let fetched = repo.git(&["rev-parse", &theirs])?;
    let ahead = format!("{fetched}..{commit}");
    let commits = repo.count(&ahead)?;
    if commits > 0 {
        repo.check_outgoing_state(Some(&fetched), &commit, &[])?;
        let bytes = repo
            .long(&["rev-list", "--objects", "--disk-usage", &ahead])?
            .parse::<u64>()
            .unwrap_or(0);
        if let Err(why) = repo.long(&["push", "--quiet", remote, &format!("{commit}:{head}")]) {
            // The other copy's push may still be landing.
            thread::sleep(Duration::from_secs(1));
            let moved = repo
                .long(&["ls-remote", remote, &head])
                .is_ok_and(|now| !now.starts_with(&fetched));
            if moved && again > 0 {
                return cycle(root, to, stopped, unfinished, again - 1);
            }
            return Err(why);
        }
        pushed = json!({"commit": commit, "commits": commits, "bytes": bytes, "at_ms": SystemClock.now_ms()});
    }
    if let (Some(own), Some(_)) = (&own, saved)
        && repo.unfinished.borrow().is_empty()
        && let Err(why) = repo.long(&["push", "--quiet", remote, &format!(":{own}")])
    {
        // Harmless there, and the next pass tries again.
        eprintln!("bundle sync: could not remove {own}: {why}");
    }
    let sizes = repo.git(&["count-objects", "-v"])?;
    let kib: u64 = sizes
        .lines()
        .filter_map(|l| l.split_once(": "))
        .filter(|(k, _)| matches!(*k, "size" | "size-pack"))
        .filter_map(|(_, v)| v.parse::<u64>().ok())
        .sum();
    Ok(
        json!({"pushed": pushed, "repo_bytes": kib * 1024, "left_out": left_out, "unsaved": unsaved}),
    )
}

fn record_path(root: &Path) -> PathBuf {
    root.join("state/bundle-sync.json")
}

fn last(root: &Path) -> Value {
    fs::read_to_string(record_path(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

fn lock(root: &Path, stopped: &AtomicBool) -> Result<fs::File, String> {
    let _ = fs::create_dir_all(root.join("state"));
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sync_lock(root))
        .map_err(|e| format!("could not open the bundle sync lock: {e}"))?;
    loop {
        if stopped.load(Ordering::SeqCst) {
            return Err("the daemon stopped before this was done".into());
        }
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("could not take the bundle sync lock: {e}")),
        }
    }
}

fn record(root: &Path, now: &Value) {
    let pending = record_path(root).with_extension("json.new");
    if let Err(e) = fs::write(&pending, format!("{now:#}\n"))
        .and_then(|()| fs::rename(&pending, record_path(root)))
    {
        eprintln!("bundle sync: could not record what happened: {e}");
    }
}

/// Tidies the repository when git finds it due, by git's own thresholds. The sync thread waits, so
/// neither another tidy nor the next sync overlaps it, and a stop ends all that git started.
fn tidy(root: &Path, stopped: &AtomicBool) {
    // `gc` and not `maintenance`: git skips that without a word while `maintenance.lock` is there,
    // and one that was killed leaves it. `gc` sees that the process its own lock names is gone.
    let mut command = git_in(root);
    command.args(["-c", "gc.auto=6700", "-c", "gc.autoDetach=false"]);
    command.args(["gc", "--auto", "--quiet"]);
    ouro_core::exec::find_program(&mut command);
    let launch = Launch {
        command,
        backend: BackendKind::Unsandboxed,
        container: None,
    };
    let limits = Limits {
        timeout_ms: TIDY_LIMIT_MS,
        ..Limits::default()
    };
    let cancel = CancelToken::new();
    let ended = thread::scope(|scope| {
        let tidying = scope.spawn(|| run_foreground(launch, false, &limits, &cancel, None));
        while !tidying.is_finished() {
            if stopped.load(Ordering::SeqCst) {
                cancel.cancel();
            }
            thread::sleep(Duration::from_millis(20));
        }
        tidying.join()
    });
    let why = match ended {
        Ok(Ok(out)) if out.exit_code == Some(0) || out.cancelled => return,
        Ok(Ok(out)) if out.timed_out => "it took longer than a day".to_string(),
        Ok(Ok(out)) => format!("exit {:?}: {}", out.exit_code, out.stderr.trim()),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "the step that runs it panicked".to_string(),
    };
    eprintln!("bundle sync: could not tidy the repository after a sync: {why}");
}

/// Runs one try and records it. Returns whether it worked.
fn sync(root: &Path, to: &Settings, stopped: &AtomicBool) -> bool {
    // A replacement daemon may start while this one still finishes a step.
    let locked = lock(root, stopped);
    let mut before = last(root);
    if locked.is_ok() && before["maintenance"] == json!(true) {
        before["maintenance"] = json!(false);
        record(root, &before);
    }
    let unfinished =
        RefCell::new(serde_json::from_value(before["unfinished"].clone()).unwrap_or_default());
    let done = locked
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|_| cycle(root, to, stopped, &unfinished, 3));
    if stopped.load(Ordering::SeqCst) {
        // Cut short, not failed: the next daemon says how it stands.
        return false;
    }
    let ok = done.is_ok();
    let mut now = match done {
        Ok(now) => now,
        Err(why) => {
            if before["problem"] != json!(why) {
                eprintln!("bundle sync: {why}");
            }
            json!({"pushed": null, "repo_bytes": before["repo_bytes"], "left_out": before["left_out"], "problem": why})
        }
    };
    if now["pushed"].is_null() {
        now["pushed"] = before["pushed"].clone();
    }
    // Also after a failure: a deletion waits from when it was first seen.
    now["unfinished"] = json!(unfinished.into_inner());
    now["at_ms"] = json!(SystemClock.now_ms());
    let maintaining = ok && !stopped.load(Ordering::SeqCst);
    now["maintenance"] = json!(maintaining);
    record(root, &now);
    if maintaining {
        tidy(root, stopped);
        now["maintenance"] = json!(false);
        now["at_ms"] = json!(SystemClock.now_ms());
        record(root, &now);
    }
    ok
}

/// Keeps the bundle synced until it is told to stop.
pub(crate) fn start(root: &Path) -> Syncing {
    let stopped = Arc::new(AtomicBool::new(false));
    let (root, stop) = (root.to_path_buf(), stopped.clone());
    let thread = thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            // Read each time: sync can be turned on or off while the daemon runs.
            let ok = settings(&root).is_none_or(|to| sync(&root, &to, &stop));
            thread::park_timeout(if ok { EVERY } else { RETRY });
        }
    });
    Syncing { stopped, thread }
}

/// What `doctor` says about sync; `None` for an agent that has it off.
pub(crate) fn report(root: &Path, now_ms: u64) -> Option<Value> {
    settings(root)?;
    let mut last = last(root);
    let maintaining = tidying(root, &last);
    last["maintenance"] = json!(maintaining);
    let age = last["at_ms"].as_u64().map(|at| now_ms.saturating_sub(at));
    if !maintaining && age.is_none_or(|age| age > SYNC_STALE_MS) {
        last = json!({"pushed": last["pushed"], "problem": match age {
            None => "it has not run yet: the daemon syncs when it starts and every 15 minutes".to_string(),
            Some(age) => format!("it last ran {} h ago", age / 3_600_000),
        }, "stopped": true});
    }
    last["kept"] = json!(fs::read_dir(kept_path(root)).is_ok_and(|mut d| d.next().is_some()));
    Some(last)
}

fn size(bytes: &Value) -> String {
    let mb = bytes.as_f64().unwrap_or(0.0) / (1024.0 * 1024.0);
    if mb < 1.0 {
        format!("{:.0} KB", (mb * 1024.0).ceil())
    } else {
        format!("{mb:.0} MB")
    }
}

/// The `sync` line: whether it works, what it says, and what to do about it. A big push or a file
/// left out is said, with a fix, but is not a failure.
pub(crate) fn says(report: &Value) -> (bool, String, Option<String>) {
    if let Some(why) = report["problem"].as_str() {
        let fix = if report["stopped"] == json!(true) {
            "check the daemon is up and on this build (`ouro-v2 status`)"
        } else {
            "fix what it says in the bundle's git repository; the daemon tries again within 3 minutes"
        };
        return (
            false,
            format!("the bundle is not reaching its git remote: {why}"),
            Some(fix.into()),
        );
    }
    let pushed = &report["pushed"];
    let level = if report["maintenance"] == json!(true) {
        "the bundle was level with its git remote when it last synced. Repository maintenance is running, and later changes are pushed after it"
    } else {
        "the bundle is level with its git remote"
    };
    let mut said = match pushed["commit"].as_str() {
        Some(commit) => format!(
            "{level}; last push {} ({}), repository {}",
            size(&pushed["bytes"]),
            commit.get(..9).unwrap_or(commit),
            size(&report["repo_bytes"])
        ),
        None => format!("{level}; repository {}", size(&report["repo_bytes"])),
    };
    let mut fix = None;
    if pushed["bytes"].as_u64().is_some_and(|b| b > BIG_PUSH) {
        said.push_str(". Warning: that push was over 200 MB, and GitHub refuses one over 2 GB");
        fix = Some("find what grew and add it to the bundle's `.gitignore` if it needn't be kept off this machine".to_string());
    }
    let left_out: Vec<&str> = report["left_out"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !left_out.is_empty() {
        said.push_str(&format!(". Warning: left out: {}", left_out.join(", ")));
        fix.get_or_insert_with(|| {
            if left_out.iter().any(|f| f.contains("nobody owns")) {
                "who chose that limit? If nobody, delete it; if someone did, record it under `origins` (`ouro-v2 doctor --json` shows how)".to_string()
            } else {
                "add them to the bundle's `.gitignore`, or make them small enough and part of the bundle".to_string()
            }
        });
    }
    if let Some((waits, todo)) = unfinished::says(report) {
        said.push_str(&waits);
        fix = fix.or(todo);
    }
    if report["kept"] == json!(true) {
        said.push_str(
            ". Warning: a file was edited while a merge replaced it; the edited copy is in state/bundle-sync-kept",
        );
        fix.get_or_insert_with(|| {
            "bring what is missing back into the bundle's own files, then delete state/bundle-sync-kept".to_string()
        });
    }
    (true, said, fix)
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static NETWORK_LIMIT: Cell<Duration> = const { Cell::new(LONG) };
    }

    fn packs(w: &World) -> usize {
        let packs = fs::read_dir(w.bundle().join(".git/objects/pack")).unwrap();
        packs
            .flatten()
            .filter(|f| f.path().extension().is_some_and(|e| e == "pack"))
            .count()
    }

    #[test]
    fn a_sync_tidies_a_repository_over_its_threshold() {
        let w = World::new();
        w.sh("cd twin.ouro && git config gc.autoPackLimit 1 && git repack -q
              git -c user.name=o -c user.email=o@x commit -q --allow-empty -m more && git repack -q");
        assert_eq!(packs(&w), 2);
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(packs(&w), 1);
    }

    #[cfg(unix)]
    mod maintenance {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        // A child test alone sees this git. Its two copies, commits, remote and repack are real.
        fn with_git(mode: &str) -> bool {
            if std::env::var_os("OURO_TEST_TIDY").is_some() {
                // A loaded Mac exceeded 200 ms in ordinary Git work, so a real transfer has 5 s:
                // less than slow maintenance takes, and than a hung one would.
                let budget = match mode {
                    "failed" => LONG,
                    _ => Duration::from_secs(5),
                };
                NETWORK_LIMIT.with(|limit| limit.set(budget));
                return true;
            }
            let bin = tempfile::tempdir().unwrap();
            let git = bin.path().join("git");
            fs::write(
                &git,
                r#"#!/bin/sh
set -e
export PATH="${PATH#*:}"
case " $* " in
  *" -C "*" fetch "*|*" -C "*" push "*)
    case " $* " in
      *" $OURO_TEST_TIDY "*)
        touch "$2/state/transfer"
        exec sleep 60 ;;
    esac ;;
esac
tidy() {
    root=$2
    test ! -e "$root/state/tidying"
    touch "$root/state/tidying"
    echo start >> "$root/state/tidy-tries"
    if test "$OURO_TEST_TIDY" = failed; then
        rm "$root/state/tidying"
        echo 'controlled maintenance failure' >&2
        exit 1
    fi
    sleep 6
    export GIT_TRACE2_EVENT="$root/state/tidy-trace"
    git "$@"
    echo end >> "$root/state/tidy-tries"
    rm "$root/state/tidying"
}
case " $* " in
  *" fetch "*" maintenance.auto=true "*|*" maintenance.auto=true "*" fetch "*)
    git "$@"
    tidy "$@"
    exit 0 ;;
  *" gc --auto "*)
    test -f "$2/state/bundle-sync.json"
    ! grep -q '"problem"' "$2/state/bundle-sync.json"
    tidy "$@"
    exit 0 ;;
esac
exec git "$@"
"#,
            )
            .unwrap();
            fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
                .env("OURO_TEST_TIDY", mode)
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.path().display(),
                        std::env::var("PATH").unwrap()
                    ),
                )
                .status()
                .unwrap();
            assert!(status.success());
            false
        }

        fn copies() -> World {
            let w = World::new();
            w.sh("echo local > twin.ouro/diary.md
                  cd other && echo remote > remote.md && git add -A && git commit -qm remote && git push -q");
            w
        }

        fn both_reached(w: &World) {
            assert!(last(&w.bundle()).get("problem").is_none());
            assert!(w.line().0, "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "local");
            assert_eq!(w.sh("git -C remote.git show main:remote.md"), "remote");
            w.sh("git -C remote.git merge-base --is-ancestor \"$(git -C other rev-parse HEAD)\" main
                  git -C remote.git merge-base --is-ancestor \"$(git -C twin.ouro rev-parse HEAD)\" main");
        }

        #[test]
        fn slow_maintenance_finishes_after_both_copies_are_saved_without_restarting() {
            if !with_git("slow") {
                return;
            }
            let w = copies();
            w.sh("cd twin.ouro && mkdir state/objects
                  i=0; while test $i -lt 32768; do
                    echo \"synthetic object $i\" > state/objects/$i
                    echo state/objects/$i
                    i=$((i + 1))
                  done > state/objects/list
                  git hash-object -w --stdin-paths < state/objects/list > /dev/null");
            let started = Instant::now();
            assert!(w.sync(), "{:?}", w.line());
            assert!(started.elapsed() > Duration::from_secs(6));
            both_reached(&w);
            assert_eq!(w.sh("cat twin.ouro/state/tidy-tries"), "start\nend");
            assert!(!w.bundle().join("state/tidying").exists());
            w.sh("git -C twin.ouro fsck --no-dangling");
            assert!(!w.sh("ls twin.ouro/.git/objects/pack/*.pack").is_empty());
            let trace = fs::read_to_string(w.bundle().join("state/tidy-trace")).unwrap();
            assert!(trace.contains("\"repack\""), "{trace}");
            assert!(!trace.contains("\"--detach\""), "{trace}");
            assert!(w.sync(), "{:?}", w.line());
            both_reached(&w);
            assert_eq!(
                w.sh("cat twin.ouro/state/tidy-tries"),
                "start\nend\nstart\nend"
            );
        }

        #[test]
        fn failed_maintenance_does_not_turn_a_saved_sync_red() {
            if !with_git("failed") {
                return;
            }
            let w = copies();
            assert!(w.sync(), "{:?}", w.line());
            both_reached(&w);
            assert_eq!(w.sh("cat twin.ouro/state/tidy-tries"), "start");
            assert!(!w.bundle().join("state/tidying").exists());
        }

        fn hung_transfer(step: &str) {
            if !with_git(step) {
                return;
            }
            let w = copies();
            let remote = w.sh("git -C remote.git rev-parse main");
            let started = Instant::now();
            assert!(!w.sync());
            assert!(started.elapsed() < Duration::from_secs(50));
            assert!(w.bundle().join("state/transfer").exists());
            assert!(w.line().1.contains("no answer"), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
            assert!(!w.bundle().join("state/tidy-tries").exists());
        }

        #[test]
        fn a_hung_fetch_still_times_out_and_is_reported() {
            hung_transfer("fetch");
        }

        #[test]
        fn a_hung_push_still_times_out_and_is_reported() {
            hung_transfer("push");
        }

        #[test]
        fn a_replacement_fetch_does_not_revive_abandoned_maintenance() {
            if !with_git("fetch") {
                return;
            }
            let w = copies();
            let root = w.bundle();
            record(&root, &json!({"at_ms": 1, "maintenance": true}));
            let to = settings(&root).unwrap();
            thread::scope(|scope| {
                let replacing = scope.spawn(|| {
                    NETWORK_LIMIT.with(|limit| limit.set(Duration::from_secs(5)));
                    sync(&root, &to, &AtomicBool::new(false))
                });
                let started = Instant::now();
                while !root.join("state/transfer").exists() {
                    assert!(started.elapsed() < Duration::from_secs(60));
                    thread::sleep(Duration::from_millis(1));
                }
                let stale = report(&root, SystemClock.now_ms()).unwrap();
                assert_eq!(stale["stopped"], json!(true), "{stale}");
                assert!(
                    !says(&stale)
                        .1
                        .contains("maintenance is running, and later changes")
                );
                assert!(!replacing.join().unwrap());
            });
        }

        #[test]
        fn stopping_ends_maintenance_and_the_next_sync_does_it_again() {
            if !with_git("slow") {
                return;
            }
            let w = copies();
            let syncing = start(&w.bundle());
            let started = Instant::now();
            while !w.bundle().join("state/tidying").exists() {
                assert!(started.elapsed() < Duration::from_secs(60));
                thread::sleep(Duration::from_millis(5));
            }
            both_reached(&w);
            let later = SystemClock.now_ms() + SYNC_STALE_MS + 1;
            let active = report(&w.bundle(), later).unwrap();
            assert!(active["problem"].is_null(), "{active}");
            assert!(
                says(&active)
                    .1
                    .contains("maintenance is running, and later changes")
            );
            syncing.stop();
            // Longer than the rest of it would have taken.
            thread::sleep(Duration::from_secs(7));
            assert_eq!(w.sh("cat twin.ouro/state/tidy-tries"), "start");
            assert_eq!(last(&w.bundle())["maintenance"], json!(false));
            let stopped_at = SystemClock.now_ms() + SYNC_STALE_MS + 1;
            assert!(!says(&report(&w.bundle(), stopped_at).unwrap()).0);
            // The lock git leaves when it is killed, by a process that is gone.
            w.sh("cd twin.ouro && rm state/tidying && touch .git/objects/maintenance.lock
                  echo \"999999 $(hostname)\" > .git/gc.pid
                  git config gc.autoPackLimit 1 && git repack -q
                  git -c user.name=o -c user.email=o@x commit -q --allow-empty -m more && git repack -q");
            assert!(w.sync(), "{:?}", w.line());
            both_reached(&w);
            assert_eq!(w.sh("cat twin.ouro/state/tidy-tries"), "start\nstart\nend");
            assert_eq!(packs(&w), 1);
        }

        #[test]
        fn automatic_maintenance_leaves_a_small_repository_unpacked() {
            if !with_git("slow") {
                return;
            }
            let w = copies();
            assert!(w.sync(), "{:?}", w.line());
            both_reached(&w);
            let trace = fs::read_to_string(w.bundle().join("state/tidy-trace")).unwrap();
            assert!(!trace.contains("\"repack\""), "{trace}");
            assert_eq!(w.sh("ls twin.ouro/.git/objects/pack | wc -l"), "0");
        }

        #[test]
        fn another_sync_waits_for_maintenance_and_can_stop_while_waiting() {
            if !with_git("slow") {
                return;
            }
            let w = copies();
            let root = w.bundle();
            let to = settings(&root).unwrap();
            let (going, stopped) = (AtomicBool::new(false), AtomicBool::new(false));
            thread::scope(|scope| {
                let first = scope.spawn(|| sync(&root, &to, &going));
                let started = Instant::now();
                while !root.join("state/tidying").exists() {
                    assert!(started.elapsed() < Duration::from_secs(60));
                    thread::sleep(Duration::from_millis(5));
                }
                // The shim refuses to tidy beside another, so a second that didn't wait is missing
                // from the tries below.
                let second = scope.spawn(|| sync(&root, &to, &going));
                let third = scope.spawn(|| sync(&root, &to, &stopped));
                thread::sleep(Duration::from_millis(200));
                stopped.store(true, Ordering::SeqCst);
                assert!(!third.join().unwrap());
                assert_eq!(w.sh("cat twin.ouro/state/tidy-tries"), "start");
                assert!(first.join().unwrap());
                assert!(second.join().unwrap());
            });
            both_reached(&w);
            assert_eq!(
                w.sh("cat twin.ouro/state/tidy-tries"),
                "start\nend\nstart\nend"
            );
        }
    }

    pub(super) struct World {
        dir: tempfile::TempDir,
    }

    impl World {
        /// A bundle with a remote that has its first commit, and another clone of that remote.
        pub(super) fn new() -> Self {
            let w = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            fs::create_dir_all(w.bundle().join("state")).unwrap();
            fs::write(
                w.bundle().join("agent.json"),
                r#"{"sync": {"enabled": true}}"#,
            )
            .unwrap();
            fs::write(w.bundle().join(".gitignore"), "state/\n").unwrap();
            w.sh("git init -q --bare -b main remote.git
                  git init -q -b main twin.ouro && cd twin.ouro
                  git remote add origin ../remote.git
                  git add -A && git -c user.name=o -c user.email=o@x commit -qm first
                  git push -q origin main && cd .. && git clone -q remote.git other
                  cd other && git config user.name o && git config user.email o@x");
            w
        }

        pub(super) fn bundle(&self) -> PathBuf {
            self.dir.path().join("twin.ouro")
        }

        /// What the script prints, with plain line endings: git on Windows writes files with its
        /// own, and these tests leave that as it is.
        pub(super) fn sh(&self, script: &str) -> String {
            let out = Command::new("sh")
                .args(["-ec", script])
                .current_dir(self.dir.path())
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{script}: {err}");
            let said = String::from_utf8_lossy(&out.stdout);
            said.replace("\r\n", "\n").trim().to_string()
        }

        pub(super) fn sync(&self) -> bool {
            let mut to = settings(&self.bundle()).unwrap();
            to.machine = Some("here".into());
            sync(&self.bundle(), &to, &AtomicBool::new(false))
        }

        pub(super) fn line(&self) -> (bool, String, Option<String>) {
            says(&report(&self.bundle(), SystemClock.now_ms()).unwrap())
        }

        fn diverge(&self) {
            self.sh("cd other && echo base > a.md && echo base > b.md && echo base > z.md && git add -A && git commit -qm base && git push -q
                     cd ../twin.ouro && git pull -q origin main && echo local > diary.md
                     cd ../other && echo remote > a.md && echo remote > b.md && git commit -qam remote && git push -q");
        }

        fn assert_synced(&self) {
            assert!(self.line().0, "{:?}", self.line());
            assert!(last(&self.bundle()).get("problem").is_none());
            self.sh("git -C remote.git merge-base --is-ancestor \"$(cat twin.ouro/state/writer)\" main
                     git -C remote.git merge-base --is-ancestor \"$(git -C other rev-parse HEAD)\" main");
            assert_eq!(self.sh("git -C remote.git show main:desk.md"), "writer");
            assert_eq!(self.sh("git -C remote.git show main:diary.md"), "local");
            assert_eq!(self.sh("git -C remote.git show main:b.md"), "remote");
            assert_eq!(self.sh("git -C twin.ouro status --porcelain"), "");
        }
    }

    // Another writer can commit even while checkout holds the bundle's index.
    const WRITER: &str = r#"export GIT_INDEX_FILE="$PWD/.git/writer-index"
git read-tree HEAD
echo writer >> "$file"
git add "$file"
git -c user.name=w -c user.email=w@x commit -qm writer
git rev-parse HEAD > state/writer"#;

    pub(super) fn while_checking_out(file: &str) -> World {
        let w = World::new();
        w.diverge();
        fs::write(
            w.bundle().join("state/write.sh"),
            format!(
                "set -e\nif ! test -e state/writer; then\nfile={file}\n{WRITER}\nfi\nexec cat\n"
            ),
        )
        .unwrap();
        w.sh(
            "cd twin.ouro && echo 'a.md filter=race' > .git/info/attributes
              git config filter.race.smudge 'sh state/write.sh'
              git config filter.race.clean cat && git config filter.race.required true",
        );
        w
    }

    #[test]
    fn a_commit_during_checkout_reaches_the_remote_in_the_same_pass() {
        let w = while_checking_out("desk.md");
        assert!(w.sync(), "{:?}", w.line());
        w.assert_synced();
    }

    #[test]
    fn a_failed_checkout_never_commits_over_the_writer_it_displaced() {
        // Git has checked both files when it writes a.md, then replaces the writer's b.md.
        let w = while_checking_out("b.md");
        let remote = w.sh("git -C remote.git rev-parse main");
        for _ in 0..2 {
            assert!(!w.sync(), "{:?}", w.line());
            let (ok, said, _) = w.line();
            assert!(
                !ok && said.contains("`b.md` (changed on both sides)"),
                "{said}"
            );
            assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
            assert_eq!(
                w.sh("git -C twin.ouro rev-parse HEAD"),
                w.sh("cat twin.ouro/state/writer")
            );
            assert_eq!(w.sh("cat twin.ouro/b.md"), "base\nwriter");
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
        }
    }

    #[test]
    fn a_later_edit_blocks_restoring_the_checkout_without_hiding_the_conflict() {
        let w = while_checking_out("b.md");
        // This writer is also available when Git checks out the merge away
        // from the working files. The next test covers a worktree-only filter.
        w.sh(r#"cd twin.ouro && git config filter.race.smudge "cd '$(pwd)' && sh state/write.sh""#);
        w.sh(
            "cd twin.ouro && echo 'b.md filter=edit' >> .git/info/attributes
              git config filter.edit.smudge 'echo unsaved >> a.md; cat'",
        );
        let remote = w.sh("git -C remote.git rev-parse main");
        for _ in 0..2 {
            assert!(!w.sync(), "{:?}", w.line());
            assert!(w.line().1.contains("conflicts"), "{:?}", w.line());
            assert_eq!(w.sh("cat twin.ouro/a.md"), "remote\nunsaved");
            assert_eq!(w.sh("git -C twin.ouro show HEAD:b.md"), "base\nwriter");
            assert_eq!(w.sh("git -C twin.ouro show :2:b.md"), "base\nwriter");
            assert_eq!(w.sh("git -C twin.ouro show :3:b.md"), "remote");
            assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
        }
        w.sh("cd twin.ouro && echo resolved > b.md && git add a.md b.md
              git -c user.name=w -c user.email=w@x commit -qm resolved");
        let resolved = w.sh("git -C twin.ouro rev-parse HEAD");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git rev-parse main"), resolved);
        assert_eq!(
            w.sh("git -C remote.git rev-parse main^1"),
            w.sh("cat twin.ouro/state/writer")
        );
        assert_eq!(w.sh("git -C remote.git rev-parse main^2"), remote);
        assert_eq!(w.sh("git -C remote.git show main:a.md"), "remote\nunsaved");
        assert_eq!(w.sh("git -C remote.git show main:b.md"), "resolved");
        assert!(w.sync() && w.line().0);
    }

    #[test]
    fn a_clean_merge_beside_a_conflict_cannot_be_lost_during_resolution() {
        let w = World::new();
        w.sh(r#"cd other && echo base > a.md && echo base > b.md
                printf 'top\nmiddle\nbottom\n' > d.md && git add -A && git commit -qm base && git push -q
                cd ../twin.ouro && git pull -q origin main && echo local > diary.md
                cd ../other && echo remote > a.md && echo remote > b.md
                printf 'top\nmiddle\nremote\n' > d.md && git commit -qam remote && git push -q"#);
        fs::write(
            w.bundle().join("state/write.sh"),
            r#"set -e
if ! test -e state/writer; then
    export GIT_INDEX_FILE="$PWD/.git/writer-index"
    git read-tree HEAD
    echo writer > b.md
    printf 'writer\nmiddle\nbottom\n' > d.md
    echo writer > extra.md
    git add b.md d.md extra.md
    git -c user.name=w -c user.email=w@x commit -qm writer
    git rev-parse HEAD > state/writer
fi
exec cat
"#,
        )
        .unwrap();
        w.sh(
            r#"cd twin.ouro && echo 'a.md filter=race' > .git/info/attributes
                echo 'b.md filter=edit' >> .git/info/attributes
                git config filter.race.smudge "cd '$(pwd)' && sh state/write.sh"
                git config filter.race.clean cat && git config filter.race.required true
                git config filter.edit.smudge 'echo unsaved >> a.md; cat'"#,
        );
        let remote = w.sh("git -C remote.git rev-parse main");
        assert!(!w.sync(), "{:?}", w.line());
        let writer = w.sh("cat twin.ouro/state/writer");
        assert_eq!(w.sh("cat twin.ouro/a.md"), "remote\nunsaved");
        assert_eq!(
            w.sh("git -C twin.ouro show HEAD:d.md"),
            "writer\nmiddle\nbottom"
        );
        assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
        for _ in 0..2 {
            assert!(!w.bundle().join(".git/MERGE_HEAD").exists());
            assert!(
                w.line().1.contains("git merge origin/main"),
                "{:?}",
                w.line()
            );
            assert_eq!(w.sh("git -C twin.ouro rev-parse HEAD"), writer);
            assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
            assert_eq!(w.sh("cat twin.ouro/a.md"), "remote\nunsaved");
            assert_eq!(w.sh("cat twin.ouro/extra.md"), "writer");
            assert_eq!(w.sh("git -C twin.ouro show :d.md"), "top\nmiddle\nremote");
            assert!(!w.sync());
        }
        // Save the late edit and start a normal merge from the writer's files.
        w.sh(
            "cd twin.ouro && cp a.md state/saved && git config filter.edit.smudge cat
                  git restore --source=HEAD --staged --worktree -- a.md b.md d.md extra.md
                  git -c user.name=w -c user.email=w@x merge origin/main || test -f .git/MERGE_HEAD
                  cp state/saved a.md",
        );
        let index = w.sh("git -C twin.ouro show :d.md");
        let work = w.sh("cat twin.ouro/d.md");
        w.sh("cd twin.ouro && echo resolved > b.md && git add -A && git -c user.name=w -c user.email=w@x commit -qm resolved");
        assert!(w.sync(), "{:?}", w.line());
        let pushed = w.sh("git -C remote.git show main:d.md");
        println!("clean merge d.md: index={index:?} working={work:?} remote={pushed:?}");
        for text in [index, work, pushed] {
            assert_eq!(text, "writer\nmiddle\nremote");
        }
        assert_eq!(w.sh("git -C remote.git rev-parse main^1"), writer);
        assert_eq!(w.sh("git -C remote.git rev-parse main^2"), remote);
        assert_eq!(w.sh("git -C remote.git show main:extra.md"), "writer");
        assert_eq!(w.sh("git -C remote.git show main:a.md"), "remote\nunsaved");
        assert_eq!(w.sh("git -C remote.git show main:b.md"), "resolved");
        let tip = w.sh("git -C remote.git rev-parse main");
        assert!(w.sync() && w.line().0);
        assert_eq!(w.sh("git -C remote.git rev-parse main"), tip);
        assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
    }

    #[test]
    fn a_required_filter_that_refuses_the_merge_preserves_the_index_and_edits() {
        let w = while_checking_out("b.md");
        w.sh(
            "cd twin.ouro && echo 'b.md filter=edit' >> .git/info/attributes
              git config filter.edit.smudge 'echo unsaved >> a.md; cat'",
        );
        let remote = w.sh("git -C remote.git rev-parse main");
        for _ in 0..2 {
            assert!(!w.sync(), "{:?}", w.line());
            assert!(!w.bundle().join(".git/MERGE_HEAD").exists());
            assert_eq!(w.sh("git -C twin.ouro show :a.md"), "remote");
            assert_eq!(w.sh("git -C twin.ouro show :b.md"), "remote");
            assert_eq!(w.sh("cat twin.ouro/a.md"), "remote\nunsaved");
            assert_eq!(w.sh("cat twin.ouro/b.md"), "remote");
            assert_eq!(w.sh("git -C twin.ouro show HEAD:b.md"), "base\nwriter");
            assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
            w.sh("git -C twin.ouro config filter.race.smudge cat");
        }
    }

    #[test]
    fn a_partial_checkout_is_not_local_work_on_the_next_pass() {
        let w = while_checking_out("b.md");
        w.sh(
            "cd other && echo last > z.md && git add z.md && git commit -qm last && git push -q
              cd ../twin.ouro && echo 'z.md filter=fail' >> .git/info/attributes
              git config filter.fail.clean cat && git config filter.fail.smudge 'exit 1' && git config filter.fail.required true",
        );
        let remote = w.sh("git -C remote.git rev-parse main");
        assert!(!w.sync());
        assert_eq!(w.sh("cat twin.ouro/b.md"), "remote");
        w.sh("git -C twin.ouro config filter.fail.smudge cat");
        assert!(!w.sync(), "{:?}", w.line());
        assert!(w.line().1.contains(INTERRUPTED), "{:?}", w.line());
        assert_eq!(w.sh("git -C twin.ouro show HEAD:b.md"), "base\nwriter");
        assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
        w.sh("cd twin.ouro && git restore --source=HEAD --staged --worktree -- a.md b.md z.md
              git -c user.name=w -c user.email=w@x merge --no-commit origin/main || test -f .git/MERGE_HEAD
              echo resolved > b.md && git add b.md && git -c user.name=w -c user.email=w@x commit -qm resolved");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git show main:b.md"), "resolved");
    }

    #[test]
    fn a_reverted_remote_change_is_not_republished_after_exhaustion() {
        let w = while_checking_out("desk.md");
        let root = w.bundle();
        let to = settings(&root).unwrap();
        assert!(cycle(&root, &to, &AtomicBool::new(false), &RefCell::default(), 0).is_err());
        assert!(root.join("state/writer").exists());
        w.sh("cd other && git revert --no-edit HEAD && git push -q");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git show main:a.md"), "base");
        assert_eq!(w.sh("git -C remote.git show main:desk.md"), "writer");
        assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
    }

    #[cfg(unix)]
    mod race {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        // Only this test's subprocess sees the stand-in for git. All refs and trees are real.
        fn with_git(step: &str, action: &str) -> bool {
            if std::env::var_os("OURO_TEST_SYNC_GIT").is_some() {
                return true;
            }
            let bin = tempfile::tempdir().unwrap();
            let git = bin.path().join("git");
            fs::write(
                &git,
                format!(
                    r#"#!/bin/sh
set -e
export PATH="${{PATH#*:}}"
case " $* " in
  *" merge --quiet "*) for target do :; done; echo "$target" > "$2/state/target" ;;
esac
case " $* " in
  *" {step} "*)
    (cd "$2"
     echo x >> state/tries
     before=$(git rev-parse HEAD)
     file=desk.md
     {action}
    ) ;;
esac
exec git "$@"
"#
                ),
            )
            .unwrap();
            fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
                .env("OURO_TEST_SYNC_GIT", "1")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.path().display(),
                        std::env::var("PATH").unwrap()
                    ),
                )
                .status()
                .unwrap();
            assert!(status.success());
            false
        }

        #[test]
        fn a_failed_state_history_check_stops_the_push() {
            if !with_git("--full-history", "echo 'cannot read history' >&2; exit 1") {
                return;
            }
            let w = World::new();
            let before = w.sh("git --git-dir=remote.git rev-parse main");
            w.sh("echo local > twin.ouro/diary.md");
            assert!(!w.sync());
            assert!(w.line().1.contains("cannot read history"), "{:?}", w.line());
            assert_eq!(w.sh("git --git-dir=remote.git rev-parse main"), before);
        }

        #[test]
        fn an_excluded_path_must_match_the_base_after_unstaging() {
            if !with_git(
                "write-tree",
                r#"
                if git diff --cached --quiet HEAD -- agent.json; then
                    if test -e state/mode; then git update-index --cacheinfo 100755 "$(git rev-parse HEAD:agent.json)" agent.json
                    else git add agent.json; fi
                    touch state/restaged
                fi"#,
            ) {
                return;
            }
            let outcomes = [false, true].map(|mode| {
                let w = World::new();
                let remote = w.sh("git -C remote.git rev-parse main");
                let before = w.sh("git -C remote.git ls-tree main agent.json");
                w.sh(r#"cd twin.ouro && echo '{"sync":{"enabled":true},"habitPaidTurnsPerDay":48}' > agent.json
                        git add agent.json && echo eligible > diary.md"#);
                if mode {
                    w.sh("touch twin.ouro/state/mode");
                }
                let ok = w.sync();
                let after = w.sh("git -C remote.git ls-tree main agent.json");
                let content = w.sh("git -C remote.git show main:agent.json");
                println!("mode-only={mode} success={ok} before={before} after={after} contents={content}");
                assert!(w.bundle().join("state/restaged").exists());
                !ok && before == after && w.sh("git -C remote.git rev-parse main") == remote
                    && w.sh("git -C twin.ouro rev-parse HEAD") == remote
            });
            assert_eq!(outcomes, [true, true]);
        }

        #[test]
        fn a_new_exclusion_stays_out_after_an_interrupted_commit() {
            if !with_git(
                "commit-tree",
                "test -f state/failed || { touch state/failed; echo refused >&2; exit 1; }",
            ) {
                return;
            }
            let w = World::new();
            let file = w.bundle().join("agent.json");
            let original = w.sh("git -C remote.git show main:agent.json");
            let staged = r#"{"sync":{"enabled":true},"phrases":{}}"#;
            let later = r#"{"sync":{"enabled":true},"habitPaidTurnsPerDay":48}"#;
            fs::write(&file, staged).unwrap();
            w.sh("echo eligible > twin.ouro/diary.md");
            assert!(
                !w.sync() && w.line().1.contains("refused"),
                "{:?}",
                w.line()
            );
            fs::write(&file, later).unwrap();
            assert!(w.sync(), "{:?}", w.line());
            assert!(w.line().1.contains("agent.json"), "{:?}", w.line());
            assert_eq!(fs::read_to_string(&file).unwrap(), later);
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "eligible");
            assert_eq!(w.sh("git -C remote.git show main:agent.json"), original);
        }

        #[test]
        fn an_unchanged_exclusion_does_not_block_an_interrupted_commit() {
            if !with_git(
                "commit-tree",
                "test -f state/failed || { touch state/failed; echo refused >&2; exit 1; }",
            ) {
                return;
            }
            let w = World::new();
            let big = fs::File::create(w.bundle().join("big.bin")).unwrap();
            big.set_len(FILE_LIMIT + 1).unwrap();
            w.sh("echo eligible > twin.ouro/diary.md");
            assert!(
                !w.sync() && w.line().1.contains("refused"),
                "{:?}",
                w.line()
            );
            let resumed = w.sync();
            let pushed = w.sh("git -C remote.git ls-tree --name-only main diary.md big.bin");
            println!("resumed={resumed} remote={pushed:?} doctor={:?}", w.line());
            assert!(resumed && w.line().0 && w.line().1.contains("big.bin"));
            assert_eq!(pushed, "diary.md");
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "eligible");

            let w = World::new();
            let big = fs::File::create(w.bundle().join("big.bin")).unwrap();
            big.set_len(FILE_LIMIT + 1).unwrap();
            w.sh("echo eligible > twin.ouro/diary.md");
            assert!(!w.sync());
            w.sh("echo later > twin.ouro/big.bin");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "eligible");
            assert_eq!(w.sh("git -C remote.git show main:big.bin"), "later");
        }

        #[test]
        fn a_failed_commit_tree_does_not_block_the_next_pass() {
            if !with_git(
                "commit-tree",
                "test -f state/failed || { touch state/failed; echo refused >&2; exit 1; }",
            ) {
                return;
            }
            let w = World::new();
            w.sh("echo eligible > twin.ouro/diary.md");
            assert!(
                !w.sync() && w.line().1.contains("refused"),
                "{:?}",
                w.line()
            );
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "eligible");

            let w = World::new();
            w.sh("echo eligible > twin.ouro/diary.md");
            assert!(!w.sync());
            w.sh("echo later > twin.ouro/diary.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "later");
        }

        #[test]
        fn a_save_over_a_staged_file_is_what_syncs() {
            if !with_git(
                "update-ref refs/heads/main",
                r#"test ! -e state/writer || exit 0
                export GIT_INDEX_FILE="$PWD/.git/writer-index"
                git read-tree HEAD && echo writer > diary.md && git add diary.md
                git -c user.name=w -c user.email=w@x commit -qm writer
                git rev-parse HEAD > state/writer"#,
            ) {
                return;
            }
            let w = World::new();
            w.sh("echo staged > twin.ouro/diary.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "writer");
        }

        #[test]
        fn a_merge_tree_diagnostic_is_not_a_content_conflict() {
            if !with_git(
                "merge-tree --write-tree",
                "echo 'failed to read a tree' >&2; exit 1",
            ) {
                return;
            }
            let w = World::new();
            w.diverge();
            assert!(!w.sync());
            assert!(
                w.line().1.contains("failed to read a tree"),
                "{:?}",
                w.line()
            );
        }

        #[test]
        fn during_commit() {
            // Fail the compare-and-swap before the ref update reaches Git.
            if !with_git(
                "update-ref refs/heads/main",
                &format!(
                    "test ! -e state/writer || exit 0\n{WRITER}\ngit update-ref HEAD \"$before\" \"$before\""
                ),
            ) {
                return;
            }

            let w = World::new();
            w.diverge();
            assert!(w.sync(), "{:?}", w.line());
            w.assert_synced();
        }

        #[test]
        fn an_alternate_index_commit_before_parent_selection_is_not_undone() {
            if !with_git(
                "update-ref refs/heads/main",
                &format!("test ! -e state/writer || exit 0\n{WRITER}"),
            ) {
                return;
            }
            let w = World::new();
            w.sh("echo local > twin.ouro/diary.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(
                w.sh("git -C remote.git rev-parse main^"),
                w.sh("cat twin.ouro/state/writer")
            );
            assert_eq!(w.sh("git -C remote.git show main:desk.md"), "writer");
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "local");
        }

        /// Card saves land at the first `times` steps where sync is about to move the branch, or
        /// to make its commit again on top of one.
        fn saved_during_the_commit(times: u8) -> Option<World> {
            let action =
                format!("test $(($(wc -l < state/tries))) -le {times} || exit 0\n{WRITER}");
            if !with_git(
                r#"update-ref refs/heads/main "*|*" merge-tree"#,
                &format!("file=desk.md\n{action}"),
            ) {
                return None;
            }
            let w = World::new();
            w.sh("echo local > twin.ouro/diary.md");
            Some(w)
        }

        fn assert_saves_synced(w: &World, saves: &str) {
            assert!(!w.bundle().join(INTERRUPTED).exists());
            assert_eq!(w.sh("git -C remote.git show main:desk.md"), saves);
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "local");
            assert_eq!(w.sh("git -C remote.git show main:arc.md"), "daemon");
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
        }

        #[test]
        fn two_saves_during_the_commit_do_not_stop_sync() {
            let Some(w) = saved_during_the_commit(2) else {
                return;
            };
            w.sync();
            // The daemon never leaves the bundle clean for long.
            w.sh("echo daemon > twin.ouro/arc.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_saves_synced(&w, "writer\nwriter");
        }

        #[test]
        fn a_deletion_that_waited_long_enough_leaves_though_the_commit_is_tried_again() {
            let Some(w) = saved_during_the_commit(1) else {
                return;
            };
            w.sh("cd twin.ouro && echo x > gone.py && git add gone.py
                  git -c user.name=o -c user.email=o@x commit -qm first
                  git push -q origin HEAD:main && rm gone.py");
            fs::create_dir_all(w.bundle().join("state")).unwrap();
            let seen = json!({"unfinished": {"gone.py": 1}});
            fs::write(record_path(&w.bundle()), seen.to_string()).unwrap();
            assert!(w.sync(), "{:?}", w.line());
            let main = w.sh("git -C remote.git ls-tree --name-only main");
            assert!(!main.contains("gone.py"), "{main}");
            assert_eq!(w.sh("git -C remote.git show main:desk.md"), "writer");
        }

        #[test]
        fn a_save_at_every_try_of_the_commit_syncs_in_a_later_pass() {
            let Some(w) = saved_during_the_commit(4) else {
                return;
            };
            w.sh("echo mine > twin.ouro/desk.md");
            assert!(!w.sync());
            w.sh("echo daemon > twin.ouro/arc.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_saves_synced(&w, "mine\nwriter\nwriter\nwriter\nwriter");
        }

        #[test]
        fn files_sync_leaves_out_stay_in_a_commit_someone_makes_during_its_own() {
            if !with_git(
                "update-ref refs/heads/main",
                &format!(
                    "test ! -e state/writer || exit 0\nfile=big.bin\ndd if=/dev/zero of=big.bin bs=1 count=0 seek={}\necho '*.log' >> .git/info/exclude; echo forced > a.log\n{}",
                    FILE_LIMIT + 1,
                    WRITER.replace("git add", "git add -f a.log")
                ),
            ) {
                return;
            }
            let w = World::new();
            w.sh("echo local > twin.ouro/diary.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(
                w.sh("git -C remote.git ls-tree --name-only main a.log big.bin diary.md"),
                "a.log\nbig.bin\ndiary.md"
            );
        }

        #[test]
        fn a_mark_an_older_version_left_on_a_commit_does_not_stop_sync() {
            let w = World::new();
            fs::write(w.bundle().join(INTERRUPTED), "commit 1 2").unwrap();
            w.sh("echo local > twin.ouro/diary.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "local");
            assert!(!w.bundle().join(INTERRUPTED).exists());
        }

        #[test]
        fn a_commit_tried_again_takes_the_files_as_they_are() {
            if !with_git(
                "update-ref refs/heads/main",
                &format!(
                    "test ! -e state/writer || exit 0\n({WRITER})\necho staged > note.md; git add note.md\necho later > note.md; echo later > diary.md\ngit update-ref HEAD \"$before\" \"$before\""
                ),
            ) {
                return;
            }
            let w = World::new();
            w.sh("echo local > twin.ouro/diary.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:note.md"), "later");
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "later");
            assert_eq!(w.sh("git -C remote.git show main:desk.md"), "writer");
        }

        #[test]
        fn a_writer_staging_during_the_size_check_does_not_bypass_it() {
            if !with_git(
                "cat-file --batch-check=%(objectsize)",
                &format!(
                    "test ! -e state/writer || exit 0\n({WRITER})\ndd if=/dev/zero of=big.bin bs=1 count=0 seek={}; git add big.bin",
                    FILE_LIMIT + 1
                ),
            ) {
                return;
            }
            let w = World::new();
            w.sh("echo local > twin.ouro/diary.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(
                w.sh("git -C remote.git ls-tree --name-only main big.bin desk.md diary.md"),
                "desk.md\ndiary.md"
            );
        }

        #[test]
        fn unrelated_staging_survives_a_displaced_writer_and_the_next_pass() {
            if !with_git(
                "merge --quiet",
                "echo staged > note.md; git add note.md; echo later > note.md",
            ) {
                return;
            }
            let w = while_checking_out("b.md");
            for _ in 0..2 {
                assert!(!w.sync(), "{:?}", w.line());
                assert_eq!(w.sh("git -C twin.ouro show HEAD:b.md"), "base\nwriter");
                assert_eq!(w.sh("git -C twin.ouro show :note.md"), "staged");
                assert_eq!(w.sh("cat twin.ouro/note.md"), "later");
            }
        }

        #[test]
        fn a_switch_to_the_attempted_target_stops_recovery() {
            if !with_git(
                "write-tree",
                "test -f state/writer || exit 0\ngit update-ref refs/heads/side \"$(cat state/target)\"; git symbolic-ref HEAD refs/heads/side",
            ) {
                return;
            }
            let w = while_checking_out("b.md");
            assert!(!w.sync());
            assert_eq!(w.sh("git -C twin.ouro branch --show-current"), "side");
            assert_eq!(
                w.sh("git -C twin.ouro rev-parse HEAD"),
                w.sh("cat twin.ouro/state/target")
            );
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
            assert_eq!(w.sh("cat twin.ouro/b.md"), "remote");
        }

        #[test]
        fn after_building_the_merge_before_fast_forward() {
            if !with_git(
                "merge --quiet",
                &format!("test ! -e state/writer || exit 0\n{WRITER}"),
            ) {
                return;
            }
            let w = World::new();
            w.diverge();
            assert!(w.sync(), "{:?}", w.line());
            w.assert_synced();
            assert_eq!(w.sh("cat twin.ouro/state/tries"), "x\nx");
        }

        /// The first `times` that sync is about to take the remote's work in, the daemon rewrites
        /// a file the remote changed too and makes one the remote also made, after `first`.
        fn written_before_the_merge(times: u8, first: &str) -> Option<World> {
            let action = format!(
                r#"n=$(($(wc -l < state/tries)))
     test $n -le {times} || exit 0
     {first}
     {{ echo "here $n"; tail -n +2 a.md; }} > state/a.new
     mv state/a.new a.md
     echo same > new.md"#
            );
            if !with_git("merge --quiet", &action) {
                return None;
            }
            let w = World::new();
            w.sh("cd other && printf '0\n1\n2\n3\n4\n5\n' > a.md && git add -A && git commit -qm base && git push -q
                  cd ../twin.ouro && git pull -q origin main && echo local > diary.md
                  cd ../other && printf '0\n1\n2\n3\n4\nremote\n' > a.md && echo same > new.md
                  git add -A && git commit -qm remote && git push -q");
            Some(w)
        }

        fn assert_both_edits_synced(w: &World, times: u8) {
            assert_eq!(
                w.sh("git -C remote.git show main:a.md"),
                format!("here {times}\n1\n2\n3\n4\nremote")
            );
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "local");
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
            assert!(!w.bundle().join(INTERRUPTED).exists());
        }

        #[test]
        fn a_file_written_just_before_the_merge_syncs_in_the_same_pass() {
            let Some(w) = written_before_the_merge(1, "") else {
                return;
            };
            assert!(w.sync(), "{:?}", w.line());
            assert_both_edits_synced(&w, 1);
        }

        #[test]
        fn a_file_written_at_every_try_syncs_in_a_later_pass() {
            let Some(w) = written_before_the_merge(5, "") else {
                return;
            };
            assert!(!w.sync());
            assert!(w.line().1.contains("overwritten"), "{:?}", w.line());
            assert!(w.sync(), "{:?}", w.line());
            assert_both_edits_synced(&w, 5);
        }

        #[test]
        fn a_file_written_beside_a_commit_just_before_the_merge_syncs_in_the_same_pass() {
            let commits = format!("({WRITER})");
            let Some(w) = written_before_the_merge(1, &commits) else {
                return;
            };
            assert!(w.sync(), "{:?}", w.line());
            assert_both_edits_synced(&w, 1);
            assert_eq!(w.sh("git -C remote.git show main:desk.md"), "writer");
        }

        /// Each stops the first try with the daemon's edit in place, and changes nothing itself.
        fn goes_on_after(step: &str, first: &str) {
            let action = format!("test ! -e state/once || exit 0; touch state/once\n{first}");
            if !with_git(step, &action) {
                return;
            }
            let w = World::new();
            w.diverge();
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:z.md"), "daemon");
            assert_eq!(w.sh("git -C remote.git show main:b.md"), "remote");
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
        }

        #[test]
        fn a_commit_before_git_starts_the_merge_does_not_stop_sync() {
            // Listing what the merge changes comes after sync's marker and before its last look.
            let commits = format!("({WRITER})\necho daemon > z.md");
            goes_on_after("--diff-filter=a", &commits);
        }

        // Another git command: it holds the index for two seconds, and may commit held.md as
        // `git commit -- held.md` does, before it lets go.
        const HOLDS: &str = r#"cp .git/index .git/index.lock
(sleep 2
 if test -n "$commits"; then
 echo held > held.md
 GIT_INDEX_FILE="$PWD/.git/index.lock" git add held.md
 export GIT_INDEX_FILE="$PWD/.git/next-index"
 git read-tree HEAD && git add held.md
 git -c user.name=h -c user.email=h@x commit -qm held
 fi
 mv .git/index.lock .git/index) >/dev/null 2>&1 &"#;

        /// The index is held as sync reaches `step`. `before` runs ahead of another step.
        fn waits_at(step: &str, before: (&str, &str), commits: bool) {
            waits_in(step, before, commits, || {
                let w = World::new();
                w.diverge();
                w
            });
        }

        fn waits_in(step: &str, before: (&str, &str), commits: bool, world: fn() -> World) {
            let commits = if commits { "yes" } else { "" };
            let action = format!(
                r#"case " $* " in *" {} "*) test -e state/before || {{ touch state/before; ({}); }} ;; esac
case " $* " in *" {step} "*) test -e state/once || {{ touch state/once; commits={commits}; {HOLDS}
}} ;; esac"#,
                before.0, before.1
            );
            // Any step sync takes in the bundle, and none of this test's own.
            if !with_git(r#"-C /"*"/twin.ouro"#, &action) {
                return;
            }
            let w = world();
            assert!(w.sync(), "{:?}", w.line());
            w.sh("test -e twin.ouro/state/once");
            assert!(last(&w.bundle()).get("problem").is_none());
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "local");
            assert_eq!(w.sh("git -C remote.git show main:b.md"), "remote");
            if w.bundle().join("state/writer").exists() {
                assert_eq!(w.sh("git -C remote.git show main:desk.md"), "writer");
            }
            if !commits.is_empty() {
                assert_eq!(w.sh("git -C remote.git show main:held.md"), "held");
            }
            let left = w.sh("git -C twin.ouro status --porcelain");
            assert!(["", "?? inner/"].contains(&left.as_str()), "{left}");
        }

        const NOTHING: (&str, &str) = ("nothing", "true");
        /// Moves the branch as sync's own commit is about to.
        const MOVED: (&str, &str) = ("update-ref refs/heads/main", WRITER);
        /// Moves the branch as the merge is about to start, so that git changes no file.
        const REFUSED: (&str, &str) = ("--diff-filter=a", WRITER);
        /// Stages a repository of its own, which sync takes out again.
        const INNER: (&str, &str) = (
            "ls-files -z -m -o --exclude-standard",
            "git init -q inner && git -C inner -c user.name=i -c user.email=i@x commit -q --allow-empty -m i && git add inner 2>/dev/null",
        );

        #[test]
        fn a_held_index_does_not_stop_staging() {
            waits_at("add -A", NOTHING, false);
        }

        #[test]
        fn a_commit_made_while_staging_waits_reaches_the_remote_too() {
            waits_at("add -A", NOTHING, true);
        }

        #[test]
        fn a_held_index_does_not_stop_leaving_a_path_out() {
            waits_at("reset --quiet", INNER, false);
        }

        #[test]
        fn a_commit_made_while_leaving_a_path_out_waits_reaches_the_remote_too() {
            waits_at("reset --quiet", INNER, true);
        }

        #[test]
        fn a_held_index_does_not_stop_starting_over() {
            waits_at("reset --quiet", MOVED, false);
        }

        #[test]
        fn a_commit_made_while_starting_over_waits_reaches_the_remote_too() {
            waits_at("reset --quiet", MOVED, true);
        }

        #[test]
        fn a_held_index_does_not_stop_the_merge() {
            waits_at("merge --quiet", NOTHING, false);
        }

        #[test]
        fn a_commit_made_while_the_merge_waits_reaches_the_remote_too() {
            waits_at("merge --quiet", NOTHING, true);
        }

        #[test]
        fn a_held_index_does_not_stop_sync_after_a_refused_merge() {
            waits_at("reset --quiet", REFUSED, false);
        }

        #[test]
        fn a_commit_made_while_a_refused_merge_waits_reaches_the_remote_too() {
            waits_at("reset --quiet", REFUSED, true);
        }

        #[test]
        fn a_held_index_does_not_stop_recovery_of_the_index() {
            waits_in("read-tree -m -i", NOTHING, false, || {
                while_checking_out("desk.md")
            });
        }

        #[test]
        fn a_held_index_does_not_stop_recovery_of_the_files() {
            waits_in("read-tree -m -u", NOTHING, false, || {
                while_checking_out("desk.md")
            });
        }

        /// A commit moves the branch as sync reaches `step`, and the index stays held.
        fn lock_stays_after(step: &str) {
            let action = format!(
                "test ! -e state/writer || exit 0\necho '*.log' >> .git/info/exclude; echo forced > a.log\n({})\necho edit > note.md; touch .git/index.lock",
                WRITER.replace("git add", "git add -f a.log")
            );
            if !with_git(step, &action) {
                return;
            }
            let w = World::new();
            w.diverge();
            assert!(!w.sync());
            assert!(w.line().1.contains("index.lock"), "{:?}", w.line());
            w.sh("rm twin.ouro/.git/index.lock");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:note.md"), "edit");
            assert_eq!(w.sh("git -C remote.git show main:desk.md"), "writer");
            assert_eq!(w.sh("git -C remote.git show main:a.log"), "forced");
            assert!(!w.bundle().join(INTERRUPTED).exists());
        }

        #[test]
        fn a_lock_that_stays_after_a_refused_merge_loses_nothing_in_the_next_pass() {
            lock_stays_after("--diff-filter=a");
        }

        #[test]
        fn a_lock_that_stays_after_a_refused_commit_loses_nothing_in_the_next_pass() {
            lock_stays_after("update-ref refs/heads/main");
        }

        #[test]
        fn the_same_merge_made_by_someone_else_does_not_stop_sync() {
            goes_on_after(
                "merge --quiet",
                "git -c user.name=w -c user.email=w@x merge -q --no-edit origin/main
                 echo daemon > z.md",
            );
        }

        fn stationary(step: &str) {
            if !with_git(step, "echo refused >&2; exit 1") {
                return;
            }
            let w = World::new();
            w.diverge();
            assert!(!w.sync());
            assert!(w.line().1.contains("refused"), "{:?}", w.line());
            assert_eq!(w.sh("cat twin.ouro/state/tries"), "x");
        }

        #[test]
        fn a_stationary_commit_failure_is_reported_immediately() {
            stationary("update-ref refs/heads/main");
        }

        #[test]
        fn a_stationary_merge_failure_is_reported_immediately() {
            stationary("merge --quiet");
        }

        #[test]
        fn repeated_fast_forward_refusals_stop_without_git_hints() {
            if !with_git("merge --quiet", WRITER) {
                return;
            }
            let w = World::new();
            w.diverge();
            assert!(!w.sync());
            assert_eq!(w.sh("cat twin.ouro/state/tries"), "x\nx\nx\nx");
            let (ok, said, _) = w.line();
            assert!(
                !ok && said.contains("fast-forward") && !said.contains("hint:"),
                "{said}"
            );
        }
    }

    #[test]
    fn the_first_local_commit_still_waits_for_approval_to_push() {
        let w = World::new();
        w.sh("git -C twin.ouro update-ref -d refs/heads/main
              git -C remote.git update-ref -d refs/heads/main
              echo first > twin.ouro/diary.md");
        assert!(!w.sync());
        assert!(w.line().1.contains("owner"), "{:?}", w.line());
        assert_eq!(w.sh("git -C twin.ouro show HEAD:diary.md"), "first");
        assert_eq!(w.sh("git -C remote.git for-each-ref"), "");
    }

    #[test]
    fn commits_carry_the_repositorys_address_or_one_the_remote_took() {
        let w = World::new();
        let last = "git -C remote.git log -1 --format='%an %ae' main";
        w.sh("echo hi > twin.ouro/diary.md");
        assert!(w.sync());
        assert_eq!(w.sh(last), "twin o@x", "the last one the remote took");
        w.sh(
            "cd other && git pull -q origin main && echo hi > theirs.md && git add -A
              git -c user.name=not-twin -c user.email=p@y commit -qm theirs && git push -q origin HEAD:main
              cd ../twin.ouro && git fetch -q && echo again > diary.md",
        );
        assert!(w.sync());
        assert_eq!(w.sh(last), "twin o@x", "its own, not someone else's");
        w.sh("cd twin.ouro && git config user.email set@here && echo more > diary.md");
        assert!(w.sync());
        assert_eq!(w.sh(last), "twin set@here");
        w.sh(
            "cd twin.ouro && git config --unset user.email && echo new > diary.md
              git -C ../remote.git update-ref -d refs/heads/main
              git update-ref -d refs/remotes/origin/main",
        );
        assert!(!w.sync(), "a first push is its owner's");
        let here = "git -C twin.ouro log -1 --format=%ae";
        assert_eq!(w.sh(here), "twin@ouro.local");
    }

    #[test]
    fn a_push_that_another_copy_beat_is_merged_and_pushed_at_once() {
        let w = World::new();
        // The other copy's push lands while the remote is taking this one.
        w.sh("cd other && echo hi > theirs.md && git add -A && git commit -qm theirs
              git push -q origin HEAD:refs/heads/next
              cd ../remote.git && printf '%s\n' '#!/bin/sh' 'unset GIT_QUARANTINE_PATH' \
                'git show-ref -q refs/heads/next || exit 0' \
                'git update-ref refs/heads/main refs/heads/next && git update-ref -d refs/heads/next' \
                > hooks/pre-receive && chmod +x hooks/pre-receive
              echo hi > ../twin.ouro/ours.md");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(
            w.sh("git -C remote.git ls-tree --name-only main ours.md theirs.md"),
            "ours.md\ntheirs.md"
        );
        assert_eq!(
            w.sh("git -C remote.git for-each-ref --format='%(refname)' refs/heads/next"),
            ""
        );
    }

    #[test]
    fn a_push_the_remote_refuses_is_said_after_one_try() {
        let w = World::new();
        w.sh("cd remote.git && printf '%s\n' '#!/bin/sh' 'echo x >> tries' 'echo not today >&2' 'exit 1' \
                > hooks/pre-receive && chmod +x hooks/pre-receive
              echo hi > ../twin.ouro/ours.md");
        assert!(!w.sync());
        assert!(w.line().1.contains("not today"), "{:?}", w.line());
        assert_eq!(w.sh("cat remote.git/tries"), "x");
    }

    #[test]
    fn changes_reach_the_remote_and_state_stays_here() {
        let w = World::new();
        assert!(!w.line().0, "sync that never ran is red");
        w.sh("cd twin.ouro && echo hi > diary.md && echo secret > state/x && rm .gitignore && printf 'state/\\ntmp/\\n' > .gitignore");
        assert!(w.sync());
        assert_eq!(
            w.sh("git -C remote.git show --name-only --format=%an:%s main"),
            "twin:twin sync: update\n\n.gitignore\ndiary.md"
        );
        let head = w.sh("git -C remote.git rev-parse main");
        let (ok, said, _) = w.line();
        assert!(ok && said.contains(&head[..9]), "{said}");
        // Nothing new: no commit, and the last push is still shown.
        assert!(w.sync());
        assert_eq!(w.sh("git -C remote.git rev-parse main"), head);
        assert!(w.line().1.contains(&head[..9]));
    }

    #[test]
    fn work_from_another_machine_is_merged_and_never_overwritten() {
        let w = World::new();
        w.sh("cd other && echo theirs > theirs.md && git add -A && git commit -qm theirs && git push -q
              cd ../twin.ouro && echo ours > ours.md");
        assert!(w.sync());
        assert_eq!(w.sh("cat twin.ouro/theirs.md"), "theirs");
        let there = w.sh("git -C remote.git ls-tree --name-only main");
        assert!(there.contains("ours.md") && there.contains("theirs.md"));
    }

    #[test]
    fn a_conflict_is_red_and_changes_neither_side() {
        let w = World::new();
        w.sh("cd other && echo theirs > note.md && git add -A && git commit -qm theirs && git push -q
              cd ../twin.ouro && echo ours > note.md");
        let theirs = w.sh("git -C remote.git rev-parse main");
        assert!(!w.sync());
        let (ok, said, fix) = w.line();
        assert!(
            !ok && said.contains("`note.md` (changed on both sides)") && fix.is_some(),
            "{said}"
        );
        assert_eq!(w.sh("cat twin.ouro/note.md"), "ours");
        assert_eq!(w.sh("git -C remote.git rev-parse main"), theirs);
        assert!(!w.bundle().join(".git/MERGE_HEAD").exists());
        // Once the agent has settled it, sync goes on by itself.
        w.sh("cd twin.ouro && git fetch -q && { git -c user.name=o -c user.email=o@x merge -q origin/main || true; }
              echo both > note.md && git add -A && git -c user.name=o -c user.email=o@x commit -qm settled");
        assert!(w.sync() && w.line().0);
        assert_eq!(w.sh("git -C remote.git show main:note.md"), "both");
    }

    /// `f` is `old` on both sides, then each version in turn, a commit each. The remote also
    /// merges a branch from before `old`, where `f` was `older`. Returns the remote's commit.
    fn versions(w: &World, here: &[&str], there: &[&str]) -> String {
        w.sh(
            "cd other && echo older > f && git add -A && git commit -qm older && git branch before
              echo old > f && git commit -qam old && git push -q
              cd ../twin.ouro && git config user.name o && git config user.email o@x
              git pull -q origin main
              cd ../other && git checkout -q before && echo side > side && git add -A
              git commit -qm side && git checkout -q main && git merge -q -m side before",
        );
        for (copy, all) in [("twin.ouro", here), ("other", there)] {
            for text in all {
                w.sh(&format!(
                    "cd {copy} && echo {text} > f && git commit -qam {text}"
                ));
            }
        }
        w.sh("cd other && git push -q && git rev-parse HEAD")
    }

    #[test]
    fn a_file_one_side_already_built_on_is_kept_as_that_side_has_it() {
        for (here, there) in [
            (&["same"][..], &["same", "newer"][..]),
            (&["same", "newer"], &["same"]),
            (&["same"], &["same", "newer", "newest", "newer"]),
            (&["first", "same"], &["first", "same", "newer"]),
        ] {
            let w = World::new();
            let theirs = versions(&w, here, there);
            assert!(w.sync() && w.line().0, "{here:?} {there:?}: {:?}", w.line());
            w.sh(&format!(
                "git -C remote.git merge-base --is-ancestor {theirs} main"
            ));
            assert_eq!(w.sh("git -C remote.git show main:f"), "newer");
            assert_eq!(w.sh("cat twin.ouro/f twin.ouro/side"), "newer\nside");
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
            assert_eq!(
                w.sh("git -C twin.ouro rev-parse HEAD"),
                w.sh("git -C remote.git rev-parse main")
            );
        }
    }

    #[test]
    fn a_file_whose_sides_part_or_go_back_still_waits() {
        for (here, there) in [
            // The same change, then each its own.
            (&["same", "mine"][..], &["same", "theirs"][..]),
            // Each side has been what the other is now.
            (&["one", "two"], &["two", "one"]),
            // One side undid what the other built on.
            (&["same", "newer", "same"], &["same", "newer", "newest"]),
            (&["newer", "same"], &["same", "newer", "newest"]),
            (&["same", "newer", "newest"], &["same", "newer", "same"]),
            // Put back on purpose; the remote has it only from before.
            (&["older"], &["theirs"]),
        ] {
            let w = World::new();
            let theirs = versions(&w, here, there);
            let ours = w.sh("git -C twin.ouro rev-parse HEAD");
            assert!(!w.sync(), "{here:?} {there:?}");
            assert!(
                w.line().1.contains("`f` (changed on both sides)"),
                "{:?}",
                w.line()
            );
            assert_eq!(&w.sh("cat twin.ouro/f"), here.last().unwrap());
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
            assert_eq!(w.sh("git -C twin.ouro rev-parse HEAD"), ours);
            assert_eq!(w.sh("git -C remote.git rev-parse main"), theirs);
        }
    }

    #[test]
    fn a_third_copys_branch_neither_stops_a_catch_up_nor_hides_an_undo() {
        for (here, there, third, merged, settles) in [
            (&["same"][..], &["same", "newer"][..], "same", "newer", true),
            (
                &["first", "same"],
                &["first", "same", "newer"],
                "first",
                "newer",
                true,
            ),
            (
                &["same", "newer", "same"],
                &["same", "newer", "newest"],
                "same",
                "newest",
                false,
            ),
            // The third copy brought what this side undid, and the merge reworded it.
            (
                &["same", "newer", "same"],
                &["same"],
                "newer",
                "reworded",
                false,
            ),
        ] {
            let w = World::new();
            versions(&w, here, there);
            w.sh(&format!(
                "cd other && git checkout -qb third main~{} && echo {third} > f
                 git commit -qam third && git checkout -q main && git merge -q -s ours -m both third
                 echo {merged} > f && git commit -qa --amend -m settled && git push -q origin main",
                there.len()
            ));
            assert_eq!(w.sync(), settles, "{here:?} {there:?}: {:?}", w.line());
            let left = if settles {
                merged
            } else {
                here.last().unwrap()
            };
            assert_eq!(w.sh("cat twin.ouro/f"), left);
        }
    }

    #[test]
    fn copies_that_only_took_in_what_the_base_had_do_not_stop_a_catch_up() {
        let w = World::new();
        w.sh(
            "cd other && echo older > f && git add -A && git commit -qm older && git push -q
              git branch third && cd ../twin.ouro && git config user.name o
              git config user.email o@x && git pull -q origin main
              echo ours > work && git add -A && git commit -qm work
              cd ../other && echo old > f && git commit -qam old && git push -q
              git checkout -q third && echo third > side && git add -A && git commit -qm side
              git merge -q -m took main && git checkout -q main
              echo same > f && git commit -qam same && echo newer > f && git commit -qam newer
              cd ../twin.ouro && git pull -q --no-rebase --no-edit origin main
              echo same > f && git commit -qam ours
              cd ../other && git merge -q -m both third && git push -q origin main",
        );
        assert!(w.sync() && w.line().0, "{:?}", w.line());
        assert_eq!(
            w.sh("cat twin.ouro/f twin.ouro/side twin.ouro/work"),
            "newer\nthird\nours"
        );
    }

    #[test]
    fn a_file_that_can_be_settled_hides_no_other_clash() {
        // A page both changed, and a folder git names no file for.
        for (base, here, there, said) in [
            (
                "echo old > page",
                "echo mine > page",
                "echo theirs > page",
                "`page` (changed on both sides)",
            ),
            (
                "mkdir d && for n in 1 2 3 4; do seq $n 9$n > d/$n; done",
                "mkdir x y && mv d/1 d/2 x && mv d/3 d/4 y",
                "echo five > d/5",
                "folders moved",
            ),
        ] {
            let w = World::new();
            w.sh(&format!("cd other && {base}"));
            versions(&w, &["same"], &["same", "newer"]);
            w.sh(&format!(
                "cd other && {there} && git add -A && git commit -qm there && git push -q
                 cd ../twin.ouro && {here}"
            ));
            let remote = w.sh("git -C remote.git rev-parse main");
            assert!(!w.sync());
            assert!(w.line().1.contains(said), "{:?}", w.line());
            assert_eq!(w.sh("cat twin.ouro/f"), "same");
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
            assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
        }
    }

    /// `one` and `two` are changed on one side and deleted on the other, both ways round.
    fn delete_against_change(folder: &str) -> World {
        let w = World::new();
        w.sh(&format!(
            "cd other && mkdir -p {folder} && echo old > {folder}/one && echo old > {folder}/two
             git add -A && git commit -qm base && git push -q
             cd ../twin.ouro && git pull -q origin main && rm {folder}/one && echo new > {folder}/two
             cd ../other && echo new > {folder}/one && git rm -q {folder}/two && echo hi > diary.md
             git add -A && git commit -qm theirs && git push -q"
        ));
        w
    }

    #[test]
    fn a_record_one_machine_deleted_and_the_other_changed_is_kept_on_both() {
        let w = delete_against_change("arc/job_monitors");
        assert!(w.sync() && w.line().0, "{:?}", w.line());
        assert!(w.sync());
        w.sh("cd other && git pull -q");
        for copy in ["other", "twin.ouro"] {
            let read =
                format!("cd {copy} && cat arc/job_monitors/one arc/job_monitors/two diary.md");
            assert_eq!(w.sh(&read), "new\nnew\nhi", "{copy}");
            assert_eq!(w.sh(&format!("git -C {copy} status --porcelain")), "");
        }
    }

    #[test]
    fn a_record_that_looks_like_a_deleted_one_is_not_taken_for_it() {
        let w = World::new();
        let record = |job: u8, done: bool| {
            format!(
                "printf 'a watch\\nin its folder\\nwaits for a line\\njob {job}\\ndone {done}\\n'"
            )
        };
        w.sh(&format!(
            "cd other && mkdir arc && {} > arc/one && git add -A && git commit -qm base && git push -q
             cd ../twin.ouro && git pull -q origin main && rm arc/one && {} > arc/two
             cd ../other && {} > arc/one && git commit -qam theirs && git push -q",
            record(1, false),
            record(2, false),
            record(1, true)
        ));
        assert!(w.sync() && w.line().0, "{:?}", w.line());
        let read = "git -C remote.git show main:arc/one main:arc/two | grep -v ' .* '";
        assert_eq!(
            w.sh(read),
            "a watch\njob 1\ndone true\na watch\njob 2\ndone false"
        );
    }

    #[test]
    fn a_clash_that_git_names_no_file_for_still_waits() {
        let w = World::new();
        w.sh("cd other && mkdir -p desk/d && for n in 1 2 3 4; do seq $n 9$n > desk/d/$n; done
              git add -A && git commit -qm base && git push -q
              cd ../twin.ouro && git pull -q origin main && mkdir desk/x desk/y
              mv desk/d/1 desk/d/2 desk/x && mv desk/d/3 desk/d/4 desk/y
              cd ../other && echo five > desk/d/5 && git add -A && git commit -qm theirs && git push -q");
        assert!(!w.sync());
        assert!(w.line().1.contains("folders moved"), "{:?}", w.line());
    }

    #[test]
    fn a_page_deleted_on_one_side_and_changed_on_the_other_is_named_and_waits() {
        let w = delete_against_change("desk");
        assert!(!w.sync());
        let said = w.line().1;
        for each in [
            "`desk/one` (deleted here, changed there)",
            "`desk/two` (changed here, deleted there)",
        ] {
            assert!(said.contains(each), "{said}");
        }
    }

    #[test]
    fn a_huge_file_is_left_out_and_said() {
        let w = World::new();
        let big = fs::File::create(w.bundle().join("big [1].bin")).unwrap();
        big.set_len(FILE_LIMIT + 1).unwrap();
        w.sh("cd twin.ouro && echo hi > small.md");
        assert!(w.sync());
        assert!(
            !w.sh("git -C remote.git ls-tree --name-only main")
                .contains("big")
        );
        let (ok, said, fix) = w.line();
        assert!(
            ok && said.contains("big [1].bin") && fix.is_some(),
            "{said}"
        );
    }

    #[test]
    fn a_limit_nobody_owns_is_not_committed_until_someone_does() {
        let w = World::new();
        let agent = |rest: &str| {
            let text = format!(r#"{{"sync": {{"enabled": true}}{rest}}}"#);
            fs::write(w.bundle().join("agent.json"), text).unwrap();
        };
        let remote = || w.sh("git -C remote.git show main:agent.json");
        agent(r#", "habitPaidTurnsPerDay": 48"#);
        // Staged by hand or not, it stays out, and everything else goes.
        for file in ["one.md", "two.md"] {
            w.sh(&format!("cd twin.ouro && echo hi > {file}"));
            assert!(w.sync());
            assert!(
                w.sh("git -C remote.git ls-tree --name-only main")
                    .contains(file)
            );
            assert!(!remote().contains("48"));
            w.sh("cd twin.ouro && git add agent.json");
        }
        let (ok, said, fix) = w.line();
        assert!(
            ok && said.contains("nobody owns `habitPaidTurnsPerDay`: 48"),
            "{said}"
        );
        assert!(
            fix.unwrap()
                .starts_with("who chose that limit? If nobody, delete it")
        );

        let owned = r#", "habitPaidTurnsPerDay": 48, "origins": {"habitPaidTurnsPerDay": "Ari 12-22, a try; guess"}"#;
        agent(owned);
        assert!(w.sync());
        assert!(remote().contains("Ari 12-22"));
        assert!(!w.line().1.contains("left out"));

        // One the bundle already has stays as it is: doctor names it, and sync goes on.
        agent(r#", "habitPaidTurnsPerDay": 48"#);
        w.sh("cd twin.ouro && git -c user.name=o -c user.email=o@x commit -qam old");
        agent(r#", "habitPaidTurnsPerDay": 48, "phrases": {}"#);
        assert!(w.sync());
        assert!(remote().contains("phrases"));
    }

    #[test]
    fn a_big_file_staged_before_or_oddly_named_is_left_out_too() {
        let w = World::new();
        for name in [" spaced.bin", "staged.bin"] {
            let big = fs::File::create(w.bundle().join(name)).unwrap();
            big.set_len(FILE_LIMIT + 1).unwrap();
        }
        w.sh("cd twin.ouro && git add staged.bin && echo hi > small.md");
        assert!(w.sync());
        assert_eq!(
            w.sh("git -C remote.git ls-tree --name-only main"),
            ".gitignore\nagent.json\nsmall.md"
        );
        let said = w.line().1;
        assert!(
            said.contains(" spaced.bin") && said.contains("staged.bin"),
            "{said}"
        );
    }

    #[test]
    fn a_repository_inside_the_bundle_is_left_out_and_said() {
        let w = World::new();
        w.sh("cd twin.ouro && echo hi > small.md && git init -q empty && touch empty/x && git init -q full
              cd full && touch y && git add y && git -c user.name=o -c user.email=o@x commit -qm y");
        assert!(w.sync(), "{}", w.line().1);
        assert_eq!(
            w.sh("git -C remote.git ls-tree --name-only main"),
            ".gitignore\nagent.json\nsmall.md"
        );
        let said = w.line().1;
        assert!(
            said.contains("empty (a git") && said.contains("full (a git"),
            "{said}"
        );
    }

    #[test]
    fn nothing_under_state_is_ever_pushed() {
        for (setup, why) in [
            ("printf 'tmp/\\n' > .gitignore && echo secret > state/ouro.db", ".gitignore"),
            ("echo secret > state/ouro.db && git add -f state", "tracks"),
            (
                "echo secret > state/ouro.db && git add -f state && git -c user.name=o -c user.email=o@x commit -qm oops
                 git rm -rq --cached state && git -c user.name=o -c user.email=o@x commit -qm gone",
                "isn't on the remote",
            ),
        ] {
            let w = World::new();
            let there = w.sh("git --git-dir=remote.git rev-parse main");
            w.sh(&format!("cd twin.ouro && {setup}"));
            assert!(!w.sync());
            assert!(w.line().1.contains(why), "{}", w.line().1);
            if why != ".gitignore" {
                assert!(w.line().1.contains("state/ouro.db"), "{}", w.line().1);
            }
            assert_eq!(w.sh("git --git-dir=remote.git rev-parse main"), there);
        }
        // Nor by way of a branch that was merged, whose own commits are pushed with it.
        let w = World::new();
        let there = w.sh("git --git-dir=remote.git rev-parse main");
        let id = "export GIT_AUTHOR_NAME=o GIT_AUTHOR_EMAIL=o@x GIT_COMMITTER_NAME=o GIT_COMMITTER_EMAIL=o@x";
        w.sh(&format!(
            "cd twin.ouro && {id} && git checkout -qb side && echo secret > state/ouro.db && git add -f state && git commit -qm oops
             git rm -rq --cached state && git commit -qm gone && git checkout -q main && git merge -q --no-ff -m m side"
        ));
        assert!(!w.sync());
        assert!(w.line().1.contains("isn't on the remote"), "{}", w.line().1);
        assert!(w.line().1.contains("state/ouro.db"), "{}", w.line().1);
        assert_eq!(w.sh("git --git-dir=remote.git rev-parse main"), there);
        follow_state_advice(&w);
        assert_eq!(w.sh("git --git-dir=remote.git rev-parse main"), there);
        // A remote that has such a file already is cleaned as doctor says, and sync goes on.
        let w = World::new();
        w.sh(&format!(
            "cd twin.ouro && {id} && echo old > state/x && git add -f state && git commit -qm old && git push -q origin main"
        ));
        assert!(!w.sync());
        let said = w.line().1;
        assert!(
            said.contains("state/x") && said.contains("published history"),
            "{said}"
        );
        assert!(!said.contains("git reset"), "{said}");
        follow_state_advice(&w);
        assert_eq!(w.sh("cat twin.ouro/state/x"), "old");
        assert_eq!(w.sh("git --git-dir=remote.git ls-tree main -- state"), "");
        assert_eq!(w.sh("git --git-dir=remote.git show main^:state/x"), "old");
        // Nor does the remote's own state/ replace the live one.
        let w = World::new();
        w.sh("echo live > twin.ouro/state/ouro.db
              cd other && mkdir state && echo old > state/ouro.db && git add -f state && git commit -qm state && git push -q");
        assert!(!w.sync());
        assert_eq!(w.sh("cat twin.ouro/state/ouro.db"), "live");
        let said = w.line().1;
        assert!(said.contains("state/ouro.db"), "{said}");
        let repair = said.split('`').find(|s| s.starts_with("git rm ")).unwrap();
        w.sh(&format!(
            "cd other && {repair} && git commit -qm cleanup && git push -q"
        ));
        assert!(w.sync() && w.line().0, "{:?}", w.line());
        assert_eq!(w.sh("cat twin.ouro/state/ouro.db"), "live");
        assert_eq!(w.sh("cat other/state/ouro.db"), "old");
    }

    fn follow_state_advice(w: &World) {
        let (ok, said, _) = w.line();
        assert!(!ok, "{said}");
        let repair = said
            .split('`')
            .find(|s| s.starts_with("git rm ") || s.starts_with("git reset "))
            .unwrap();
        w.sh(&format!("cd twin.ouro && git fetch -q && {repair}"));
        assert!(w.sync() && w.line().0, "{:?}", w.line());
    }

    #[test]
    fn doctor_keeps_state_on_disk_and_out_of_every_pushed_commit() {
        for committed in [false, true] {
            let w = World::new();
            w.sh("cd twin.ouro && git config user.name o && git config user.email o@x
                  echo local > diary.md && echo staged > 'state/one note' && git add diary.md && git add -f 'state/one note'");
            if committed {
                w.sh("cd twin.ouro && git commit -qm oops && echo second > state/two && git add -f state/two && git commit -qm more");
            }
            w.sh("echo edited > 'twin.ouro/state/one note'");
            assert!(!w.sync());
            let said = w.line().1;
            assert!(said.contains("state/one note"), "{said}");
            assert_eq!(said.contains("git reset --soft"), committed, "{said}");
            if committed {
                assert!(said.contains("state/two"), "{said}");
            } else {
                assert!(said.contains("only staged"), "{said}");
            }
            follow_state_advice(&w);
            assert_eq!(w.sh("cat 'twin.ouro/state/one note'"), "edited");
            assert_eq!(w.sh("git --git-dir=remote.git show main:diary.md"), "local");
            assert_eq!(
                w.sh("git --git-dir=remote.git log --full-history --format=%H main -- state"),
                ""
            );
        }
    }

    #[test]
    fn a_remote_cleanup_fetched_but_not_merged_is_not_a_staged_add() {
        let w = World::new();
        w.sh("cd twin.ouro && echo local > state/x && git add -f state/x
              git -c user.name=o -c user.email=o@x commit -qm old && git push -q origin main
              cd ../other && git pull -q --ff-only && git rm -q --cached state/x && git commit -qm clean && git push -q
              cd ../twin.ouro && git fetch -q origin");
        assert!(!w.sync());
        let said = w.line().1;
        assert!(
            said.contains("state/x") && said.contains("published"),
            "{said}"
        );
        assert!(
            !said.contains("only staged") && !said.contains("git reset"),
            "{said}"
        );
        follow_state_advice(&w);
        assert_eq!(w.sh("cat twin.ouro/state/x"), "local");
        assert_eq!(w.sh("git --git-dir=remote.git ls-tree main -- state"), "");
    }

    #[test]
    fn doctor_waits_for_a_missing_remote_ref_before_suggesting_a_rewrite() {
        let w = World::new();
        w.sh("cd twin.ouro && git branch -dr origin/main && echo local > state/x && git add -f state/x
              git -c user.name=o -c user.email=o@x commit -qm oops");
        assert!(!w.sync());
        let said = w.line().1;
        assert!(
            said.contains("state/x") && !said.contains("git reset"),
            "{said}"
        );
        w.sh("git -C twin.ouro fetch -q origin");
        assert!(!w.sync());
        assert!(w.line().1.contains("git reset --soft"), "{:?}", w.line());
    }

    #[test]
    fn unsettled_conflicts_are_never_committed() {
        let w = World::new();
        w.sh("cd twin.ouro && export GIT_AUTHOR_NAME=o GIT_AUTHOR_EMAIL=o@x GIT_COMMITTER_NAME=o GIT_COMMITTER_EMAIL=o@x
              echo a > note.md && git add -A && git commit -qm a && echo b > note.md && git stash -q
              echo c > note.md && git commit -qam c && { git stash pop -q 2>/dev/null || true; }");
        let there = w.sh("git -C remote.git rev-parse main");
        assert!(!w.sync());
        assert!(w.line().1.contains("conflicts"), "{}", w.line().1);
        assert_eq!(w.sh("git -C remote.git rev-parse main"), there);
    }

    #[test]
    fn someone_who_switches_branches_or_merges_meanwhile_keeps_their_work() {
        // The far end of a fetch runs the script, so it lands between sync's commit and its merge.
        let meanwhile = |script: &str| {
            let w = World::new();
            w.sh(r#"cd other && echo theirs > theirs.md && echo '{"sync": {"enabled": true}, "theirs": 1}' > agent.json
                    git add -A && git commit -qm theirs && git push -q"#);
            let id = "export GIT_AUTHOR_NAME=o GIT_AUTHOR_EMAIL=o@x GIT_COMMITTER_NAME=o GIT_COMMITTER_EMAIL=o@x";
            fs::write(
                w.dir.path().join("far.sh"),
                format!("if mkdir \"${{0%/*}}/ran\" 2>/dev/null; then ( cd \"${{0%/*}}/twin.ouro\" && {id} && {script} ) >&2 </dev/null; fi\nexec git upload-pack \"$@\"\n"),
            )
            .unwrap();
            w.sh(r#"git -C twin.ouro config remote.origin.uploadpack "sh '$(pwd)/far.sh'""#);
            assert!(!w.sync());
            assert!(w.dir.path().join("ran").exists());
            w
        };
        let w = meanwhile(
            "git checkout -qb wip && echo wip > wip.md && git add -A && git commit -qm wip",
        );
        assert!(
            !w.sh("git -C remote.git ls-tree --name-only main")
                .contains("wip")
        );

        let w = meanwhile(
            "echo 1 > n.md && git add -A && git commit -qm 1 && git checkout -qb side HEAD~1 && echo 2 > n.md && git add -A && git commit -qm 2
             git checkout -q main && { git merge -q side >/dev/null 2>&1 || true; } && echo settled > n.md",
        );
        assert!(w.bundle().join(".git/MERGE_HEAD").exists());
        assert_eq!(w.sh("cat twin.ouro/n.md"), "settled");

        // An edit made just then stays as it is, even where git is set to stash it.
        let w = meanwhile("git config merge.autoStash true && echo mine > theirs.md");
        assert_eq!(w.sh("cat twin.ouro/theirs.md"), "mine");
        let w = meanwhile(
            "git config merge.autoStash true && echo '{\"sync\": {\"enabled\": true}, \"mine\": 1}' > agent.json",
        );
        assert!(w.sh("cat twin.ouro/agent.json").contains("mine"));
    }

    #[test]
    fn an_edit_made_while_a_merge_replaces_the_file_is_kept_and_said() {
        let w = World::new();
        w.sh("cd other && echo 1 > a.md && echo 1 > b.md && git add -A && git commit -qm 1 && git push -q");
        assert!(w.sync());
        assert!(!w.line().1.contains("bundle-sync-kept"));
        w.sh("cd other && echo 2 > a.md && echo 2 > b.md && git commit -qam 2 && git push -q");
        // Git writes a.md through this filter after it has checked b.md and before it replaces it.
        fs::write(
            w.dir.path().join("late.sh"),
            "if [ \"$1\" = a.md ]; then echo late >> \"${0%/*}/twin.ouro/b.md\"; fi\nexec cat\n",
        )
        .unwrap();
        w.sh(r#"echo '*.md filter=late' > twin.ouro/.git/info/attributes
                git -C twin.ouro config filter.late.smudge "sh '$(pwd)/late.sh' %f""#);
        assert!(w.sync());
        assert_eq!(w.sh("cat twin.ouro/b.md"), "2");
        assert_eq!(
            w.sh("cat twin.ouro/state/bundle-sync-kept/*/b.md"),
            "1\nlate"
        );
        assert_eq!(w.sh("ls twin.ouro/state/bundle-sync-kept/*"), "b.md");
        assert!(!w.bundle().join(HOLD).exists());
        let (ok, said, fix) = w.line();
        assert!(
            ok && said.contains("bundle-sync-kept") && fix.is_some(),
            "{said}"
        );

        // What a daemon that died in a merge left: only the edited one is worth keeping.
        w.sh("rm -r twin.ouro/state/bundle-sync-kept && mkdir -p twin.ouro/state/bundle-sync-hold/deep
              cd twin.ouro/state/bundle-sync-hold && echo 1 > a.md && echo mine > deep/c.md
              ln ../../agent.json agent.json && echo ' ' >> agent.json");
        assert!(w.sync());
        assert_eq!(
            w.sh("cd twin.ouro/state/bundle-sync-kept/* && find . -type f"),
            "./deep/c.md"
        );
        assert!(!w.bundle().join(HOLD).exists());
    }

    #[test]
    fn a_stopped_sync_starts_nothing_and_a_dead_lock_is_cleared() {
        let w = World::new();
        w.sh("cd twin.ouro && echo hi > small.md && touch -t 202001010000 .git/index.lock");
        let there = w.sh("git -C remote.git rev-parse main");
        let to = settings(&w.bundle()).unwrap();
        assert!(!sync(&w.bundle(), &to, &AtomicBool::new(true)));
        assert_eq!(w.sh("git -C remote.git rev-parse main"), there);
        assert!(w.sync(), "{}", w.line().1);
        assert_ne!(w.sh("git -C remote.git rev-parse main"), there);
    }

    #[test]
    fn a_lock_that_stays_is_reported_and_left_alone_and_a_stop_ends_the_wait() {
        let w = World::new();
        w.sh("cd twin.ouro && echo hi > small.md && touch .git/index.lock");
        let to = settings(&w.bundle()).unwrap();
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(500));
                stop.store(true, Ordering::SeqCst);
            });
            assert!(!sync(&w.bundle(), &to, &stop));
        });
        assert!(started.elapsed() < INDEX_WAIT);
        assert_eq!(last(&w.bundle()), Value::Null);

        assert!(!w.sync());
        assert!(w.line().1.contains("index.lock"), "{:?}", w.line());
        assert!(w.bundle().join(".git/index.lock").exists());
    }

    #[test]
    fn a_step_that_is_told_to_stop_ends_at_once() {
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(200));
                stop.store(true, Ordering::SeqCst);
            });
            let mut c = Command::new("sleep");
            c.arg("600");
            let said = run_until(c, None, LONG, &stop);
            assert_eq!(said, Err("sleep: stopped".into()));
        });
        assert!(started.elapsed() < Duration::from_secs(60));
    }

    #[test]
    fn an_empty_remote_waits_for_its_owner() {
        let w = World::new();
        w.sh("rm -rf remote.git && git init -q --bare -b main remote.git");
        assert!(!w.sync());
        assert!(w.line().1.contains("owner"), "{}", w.line().1);
        assert_eq!(w.sh("git --git-dir=remote.git for-each-ref"), "");

        w.sh(
            "cd twin.ouro && git config user.name o && git config user.email o@x
              echo local > state/x && git add -f state/x && git commit -qm oops
              git rm -q --cached state/x && git commit -qm gone",
        );
        assert!(!w.sync());
        let said = w.line().1;
        assert!(
            said.contains("state/x") && !said.contains("git push"),
            "{said}"
        );
        assert_eq!(w.sh("git --git-dir=remote.git for-each-ref"), "");
    }

    #[test]
    fn a_big_push_is_said_before_it_is_too_big() {
        let (ok, said, fix) = says(&json!({
            "pushed": {"commit": "0123456789abcdef", "bytes": BIG_PUSH + 1},
            "repo_bytes": 562 * 1024 * 1024, "left_out": []
        }));
        assert!(ok && said.contains("Warning") && said.contains("562 MB") && fix.is_some());
    }

    #[test]
    fn sync_that_stopped_is_red_and_sync_turned_off_says_nothing() {
        let w = World::new();
        assert!(w.sync());
        let later = SystemClock.now_ms() + SYNC_STALE_MS + 1;
        assert!(!says(&report(&w.bundle(), later).unwrap()).0);
        fs::write(w.bundle().join("agent.json"), "{}").unwrap();
        assert!(report(&w.bundle(), later).is_none());
    }
}
