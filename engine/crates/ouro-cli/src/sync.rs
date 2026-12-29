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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

use ouro_arc::{MERGED, MERGING as INTERRUPTED, MERGING_FILES as HALF, SAVED, not_live_db};
use ouro_core::{Clock, SystemClock};
use ouro_daemon::heart::git::{SYNC_STALE_MS, address, bytes_until, git_in};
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

const STOPPED: &str = "the daemon stopped before this was done";
/// Where the files a merge is replacing have their second names meanwhile.
const HOLD: &str = "state/bundle-sync-hold";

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

const RESTAGED: &str = "the staged files changed during sync; check `git status`";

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
/// A merge's tree or commit, and its clashes.
type Merged = (String, Vec<Clash>);

/// A commit, and what it made one path, as `<mode> <id>`, if it changed that.
struct Step {
    id: String,
    parents: Vec<String>,
    made: Option<String>,
}

/// Each path's `<mode> <id>`, in a commit, in the index or on disk.
type Entries = BTreeMap<String, String>;

/// The paths that two listings don't have alike.
fn differ<'a>(a: &'a Entries, b: &'a Entries) -> BTreeSet<&'a str> {
    a.iter()
        .filter(|(path, entry)| b.get(*path) != Some(*entry))
        .chain(b.iter().filter(|(path, _)| !a.contains_key(*path)))
        .map(|(path, _)| path.as_str())
        .collect()
}

/// How a text stands to a change that somebody made to the same file.
#[derive(PartialEq)]
enum Fit {
    /// It has the change already.
    Has,
    /// It hasn't, and the change goes in without a conflict.
    Lacks,
    Clashes,
    /// Git can't merge such a file, as with a binary one.
    Unknown,
}

/// A merge that was replacing files when something stopped it.
struct Half {
    /// The commit it started from.
    old: String,
    /// The commit it was moving the bundle to.
    target: String,
    /// The remote's commit it was taking in.
    theirs: String,
    /// The tree of every commit recovery has worked from or toward. The index and files can be as
    /// any of them has it. Trees, since each try makes the same merge as a new commit.
    seen: Vec<String>,
    /// The scripts that waited when it started, without any it replaces. Never looked up again: a
    /// later pass can't tell a script that waits from one the merge left half written.
    held: Vec<String>,
}

impl Half {
    fn read(pending: &str, held: &[&str]) -> Option<Self> {
        let mut ids = pending
            .strip_prefix(HALF)?
            .split_whitespace()
            .map(str::to_string);
        Some(Self {
            old: ids.next()?,
            target: ids.next()?,
            theirs: ids.next()?,
            seen: ids.collect(),
            held: held.iter().map(ToString::to_string).collect(),
        })
    }

    fn text(&self) -> String {
        let seen = self.seen.join(" ");
        format!("{HALF}{} {} {} {seen}", self.old, self.target, self.theirs)
    }

    /// The marker for a merge that somebody finishes by hand.
    fn by_hand(&self) -> String {
        format!("merge {} {} {}", self.theirs, self.old, self.target)
    }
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
            .map(|out| String::from_utf8_lossy(&out).into_owned())
    }

    fn run_with(
        &self,
        env: &[(&str, &str)],
        args: &[&str],
        stdin: Option<&str>,
        limit: Duration,
        stop: &AtomicBool,
    ) -> Result<Vec<u8>, String> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(STOPPED.into());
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
        bytes_until(c, stdin, limit, stop)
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
        self.run(args, None, LONG, self.stopped)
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

    /// Marks a merge: what `about` says of it, and the scripts that waited when it started.
    fn mark_half(&self, half: &Half, about: String) -> Result<(), String> {
        let mut parts = vec![about];
        parts.extend(half.held.iter().cloned());
        self.mark(&parts.join("\0"))
    }

    fn mark(&self, pending: &str) -> Result<(), String> {
        // Renamed into place, so if sync dies here, the marker is the one before or all of this one.
        let whole = self.root.join(format!("{INTERRUPTED}.new"));
        fs::write(&whole, pending)
            .and_then(|()| fs::rename(&whole, self.root.join(INTERRUPTED)))
            .map_err(|e| format!("could not record the pending bundle update: {e}"))
    }

    fn clear(&self) -> Result<(), String> {
        let marker = self.root.join(INTERRUPTED);
        let half = fs::read_to_string(&marker).is_ok_and(|text| text.starts_with(HALF));
        if half {
            fs::rename(&marker, self.root.join(MERGED))
        } else {
            fs::remove_file(&marker)
        }
        .map_err(|e| format!("could not clear the pending bundle update: {e}"))?;
        // If this can't be done now, the next pass does it.
        let _ = self.settle_saved();
        Ok(())
    }

    /// The remote's commit that a marker without one was about: the last one fetched, unless that
    /// was after the marker was written.
    fn fetched_before_marker(&self) -> Result<Option<String>, String> {
        let theirs = format!("refs/remotes/{}/{}", self.to.remote, self.to.branch);
        // Without a reflog nobody can tell.
        let last = self
            .git(&["log", "-g", "-1", "--date=unix", "--format=%H %gd", &theirs])
            .unwrap_or_default();
        let marked = fs::metadata(self.root.join(INTERRUPTED))
            .and_then(|about| about.modified())
            .map_err(|e| format!("could not read the pending bundle update: {e}"))?;
        let marked = marked.duration_since(UNIX_EPOCH).unwrap_or_default();
        Ok(last.split_once(' ').and_then(|(id, when)| {
            let when = when.rsplit_once("@{")?.1.trim_end_matches('}');
            (when.parse::<u64>().ok()? <= marked.as_secs()).then(|| id.to_string())
        }))
    }

    /// The merge a marker is about. Versions before 2026-12-28 wrote only the commit it started
    /// from, and the same merge made again has the same files.
    fn half(&self, pending: &str, held: &[&str]) -> Result<Option<Half>, String> {
        if let Some(half) = Half::read(pending, held) {
            return Ok(self.remade(half));
        }
        let old = pending.trim();
        if old.len() < 40 || !old.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let Some(theirs) = self.fetched_before_marker()? else {
            return Ok(None);
        };
        if self.count(&format!("{old}..{theirs}"))? == 0 {
            return Ok(None); // No merge started from here with that commit.
        }
        let (target, clashes) = self.joined(old, &theirs)?;
        Ok(clashes.is_empty().then(|| Half {
            old: old.to_string(),
            target,
            theirs,
            seen: Vec::new(),
            held: held.iter().map(ToString::to_string).collect(),
        }))
    }

    /// The same merge, made again if git has dropped it: no branch has it, so that takes two weeks.
    fn remade(&self, mut half: Half) -> Option<Half> {
        let kept = format!("{}^{{commit}}", half.target);
        if self.git(&["cat-file", "-e", &kept]).is_err() {
            let (target, clashes) = self.joined(&half.old, &half.theirs).ok()?;
            if !clashes.is_empty() {
                return None;
            }
            half.target = target;
        }
        Some(half)
    }

    /// Stops when the next commit would take the remote's change back out of a file, after somebody
    /// finished the merge.
    fn took_in(&self, half: &Half) -> Result<(), String> {
        let of = |commit: &str| self.entries(&["ls-tree", "-r", "-z", commit]);
        let (old, target, now) = (of(&half.old)?, of(&half.target)?, of("HEAD")?);
        let merged = differ(&old, &target);
        let disk = self.on_disk(&merged)?;
        let mut undone = Vec::new();
        for path in merged {
            if self.undoes(path, disk.get(path), &now, &old, &target)? {
                undone.push(format!("`{path}`"));
            }
        }
        if undone.is_empty() {
            return Ok(());
        }
        Err(half_done(&undone.join(", ")))
    }

    /// Finishes what a stopped pass left, before any staging. A failed commit left nothing: it
    /// changed no file, so the next one starts from the files as they are. Returns the commit the
    /// index is level with, when this moved the bundle.
    fn settled(&self, again: &mut u8) -> Result<Option<String>, String> {
        let pending = match fs::read_to_string(self.root.join(INTERRUPTED)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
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
            self.clear()?;
            return Ok(None);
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
            // When somebody finished it, what `git status` lists is newer edits.
            if let Some(theirs) = what.strip_prefix("merge") {
                let mut ids = theirs.split_whitespace().map(str::to_string);
                let theirs = match ids.next() {
                    None => self.fetched_before_marker()?,
                    id => id,
                };
                let Some(theirs) = theirs.filter(|id| self.count(&format!("HEAD..{id}")) == Ok(0))
                else {
                    return Err(self.manual_merge());
                };
                // Versions before 2026-12-29 didn't write what the merge changed.
                if let (Some(old), Some(target)) = (ids.next(), ids.next()) {
                    let half = Half {
                        old,
                        target,
                        theirs,
                        seen: Vec::new(),
                        held: Vec::new(),
                    };
                    let half = self.remade(half).ok_or_else(|| half_done("some"))?;
                    self.took_in(&half)?;
                }
            } else {
                let Some(mut half) = self.half(what, &held)? else {
                    return Err(half_done("some"));
                };
                return self.finish(&mut half, again, false).map(Some);
            }
        }
        self.clear()?;
        Ok(None)
    }

    /// Notes the scripts that wait. Returns what differs from the index, every path that may have
    /// changed, and those scripts.
    fn note_unfinished(&self) -> Result<(Vec<String>, Vec<String>, Unfinished), String> {
        let changed = self.list(&["ls-files", "-z", "-m", "-o", "--exclude-standard"])?;
        let mut maybe = self.list(&["diff", "--cached", "--name-only", "-z", "--no-renames"])?;
        maybe.extend(changed.iter().cloned());
        let waiting = self.find_unfinished(&maybe);
        // Only added to until the commit is made: one tried again, now or in a later pass, still
        // has to know when a deletion was first seen.
        self.unfinished.borrow_mut().extend(waiting.clone());
        Ok((changed, maybe, waiting))
    }

    /// Stages what changed. Returns the commit it was staged on, what it left out, each with why,
    /// whether agent.json is among those, and every path that may have changed.
    fn stage(&self, again: &mut u8) -> Result<(String, Vec<String>, bool, Vec<String>), String> {
        self.ready()?;
        let branch = format!("refs/heads/{}", self.to.branch);
        // An unborn branch has no revision yet, but can still take its first commit.
        let before = self.git(&["rev-parse", "--revs-only", &branch])?;
        // Noted first, since recovery can stop here: a deletion waits from when it was first seen.
        self.note_unfinished()?;
        let before = self.settled(again)?.unwrap_or(before);
        let mut left_out = Vec::from_iter(self.new_limits());
        let unowned = !left_out.is_empty();
        let mut add = vec!["add".to_string(), "-A".into(), "--".into(), ".".into()];
        let (changed, maybe, waiting) = self.note_unfinished()?;
        for path in waiting.keys() {
            add.push(format!(":(exclude,literal){path}"));
        }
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
        self.whole(&add.iter().map(String::as_str).collect::<Vec<_>>())?;
        Ok((before, left_out, unowned, maybe))
    }

    /// Commits what changed. Returns what it left out, each with why.
    fn commit(&self, again: &mut u8) -> Result<Vec<String>, String> {
        let big = |bytes: u64| bytes > FILE_LIMIT;
        let branch = format!("refs/heads/{}", self.to.branch);
        let (before, mut left_out, unowned, mut maybe) = self.unheld(|| self.stage(again))?;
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
                .map(|out| String::from_utf8_lossy(&out).trim().to_string())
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

    /// The commit that has both sides, made if there is none yet, or `ours` and what they clash on.
    fn joined(&self, ours: &str, theirs: &str) -> Result<Merged, String> {
        if self.count(&format!("{ours}..{theirs}"))? == 0 {
            return Ok((ours.to_string(), Vec::new()));
        }
        if self.count(&format!("{theirs}..{ours}"))? == 0 {
            return Ok((theirs.to_string(), Vec::new()));
        }
        let (tree, clashes) = self.settled_tree(ours, theirs)?;
        if !clashes.is_empty() {
            return Ok((ours.to_string(), clashes));
        }
        let message = format!("{} sync: merge", self.to.agent);
        let both = [
            "commit-tree",
            &tree,
            "-p",
            ours,
            "-p",
            theirs,
            "-m",
            &message,
        ];
        Ok((self.git(&both)?, Vec::new()))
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
        let (to, clashes) = self.joined(ours, theirs)?;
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
        if to == ours {
            return Ok(());
        }
        let mut half = Half {
            old: ours.to_string(),
            target: to.clone(),
            theirs: theirs.to_string(),
            seen: Vec::new(),
            held: self.unfinished.borrow().keys().cloned().collect(),
        };
        self.unfinished_in(ours, &to)?;
        self.mark_half(&half, half.text())?;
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
        } else if self.moved_head(ours)?.is_some() {
            self.finish(&mut half, again, true)?;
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

    /// Finishes a merge that stopped while it was replacing files, on top of what was committed
    /// since, or takes its files back out where the two clash. Commits can land during this too, so
    /// the marker keeps every commit it works with, for the next try or the next pass. Returns the
    /// commit the bundle is at then. `first` says it's the pass whose merge stopped.
    fn finish(&self, half: &mut Half, again: &mut u8, first: bool) -> Result<String, String> {
        loop {
            let local = self
                .moved_head(&half.old)
                .map_err(|why| format!("{why}. {}", half_done("some")))?
                .unwrap_or_else(|| half.old.clone());
            if self.finished(half, &local)? {
                self.clear()?;
                return Ok(local);
            }
            let goal = self.joined(&local, &half.theirs)?.0;
            for commit in [&local, &goal] {
                let tree = self.git(&["rev-parse", &format!("{commit}^{{tree}}")])?;
                if !half.seen.contains(&tree) {
                    half.seen.push(tree);
                }
            }
            // A script that was committed meanwhile can be among what this replaces.
            let goes = self.list(&["diff", "--name-only", "-z", "--no-renames", &local, &goal])?;
            half.held.retain(|path| !goes.contains(path));
            self.mark_half(half, half.text())?;
            match self.move_to(half, &local, &goal, first) {
                Ok(at) => {
                    self.catch_up(&at)?;
                    return Ok(at);
                }
                Err(why) if *again == 0 || !matches!(self.moved_head(&local), Ok(Some(_))) => {
                    return Err(why);
                }
                Err(_) => *again -= 1,
            }
        }
    }

    /// Whether the merge is done, by the pass that stopped or by somebody else, so that what
    /// differs now is newer edits. A file that is missing, cut short or still as it was before the
    /// merge, or that lacks only the remote's change, was changed since, or the branch was only
    /// pointed at the remote's commit. Nobody can tell which, so that stops.
    fn finished(&self, half: &Half, local: &str) -> Result<bool, String> {
        if self.count(&format!("{local}..{}", half.theirs))? > 0 {
            return Ok(false);
        }
        let of = |commit: &str| self.entries(&["ls-tree", "-r", "-z", commit]);
        let (old, target, now) = (of(&half.old)?, of(&half.target)?, of(local)?);
        let index = self.entries(&["ls-files", "-s", "-z"])?;
        let mut merged = differ(&old, &target);
        merged.retain(|path| now.get(*path) != old.get(*path));
        let disk = self.on_disk(&merged)?;
        let earlier: Vec<Entries> = half.seen.iter().filter_map(|tree| of(tree).ok()).collect();
        let mut written = vec![&now, &target];
        written.extend(&earlier);
        let mut unsure = Vec::new();
        for path in merged {
            let (has, before) = (disk.get(path), old.get(path));
            if index.get(path) == before
                || !same(has, now.get(path))
                    && (has.is_none()
                        || same(has, before)
                        || self.cut_short(path, &written)?
                        || self.undoes(path, has, &now, &old, &target)?)
            {
                unsure.push(format!("`{path}`"));
            }
        }
        if unsure.is_empty() {
            return Ok(true);
        }
        Err(half_done(&unsure.join(", ")))
    }

    /// How the text `has` fits the change to `path` from `old` to `new`. None when either has no
    /// such file. `has` is an entry whose text git may not have stored yet, when it's from disk.
    fn fit(
        &self,
        path: &str,
        has: &str,
        old: &Entries,
        new: &Entries,
    ) -> Result<Option<Fit>, String> {
        let (Some(old), Some(new)) = (old.get(path), new.get(path)) else {
            return Ok(None);
        };
        // All three as git stores them. On disk the line endings can differ, as on Windows, and
        // then every line would look changed.
        let scratch = tempfile::tempdir_in(self.root.join("state")).map_err(|e| e.to_string())?;
        let (mut files, mut texts) = (Vec::new(), Vec::new());
        for (name, entry) in [("has", has), ("old", old), ("new", new)] {
            let id = entry.get(7..).unwrap_or_default();
            let file = scratch.path().join(name);
            let text = self.run_with(&[], &["cat-file", "blob", id], None, SHORT, self.stopped)?;
            fs::write(&file, &text).map_err(|e| e.to_string())?;
            files.push(file);
            texts.push(text);
        }
        let mut merge = vec!["merge-file", "-q"];
        let names: Vec<_> = files.iter().map(|f| f.to_string_lossy()).collect();
        merge.extend(names.iter().map(AsRef::as_ref));
        let clean = self.run(&merge, None, SHORT, self.stopped).is_ok();
        // A conflict fails too, but only after git wrote it into the first file.
        let changed = fs::read(&files[0]).map_err(|e| e.to_string())? != texts[0];
        Ok(Some(match (clean, changed) {
            (true, false) => Fit::Has,
            (true, true) => Fit::Lacks,
            (false, true) => Fit::Clashes,
            (false, false) => Fit::Unknown,
        }))
    }

    /// `fit` for the text on disk.
    fn fit_disk(&self, path: &str, old: &Entries, new: &Entries) -> Result<Option<Fit>, String> {
        let id = self.git(&["hash-object", "-w", "--", path])?;
        self.fit(path, &format!("100644 {id}"), old, new)
    }

    /// Whether committing the file on disk would take out the change from `old` to `target` that
    /// `now` has, as when it was written over a file the merge hadn't reached. Not asked of `arc/`:
    /// the daemon writes whole records there from its database, after any merge, and would leave
    /// sync waiting for somebody.
    fn undoes(
        &self,
        path: &str,
        disk: Option<&String>,
        now: &Entries,
        old: &Entries,
        target: &Entries,
    ) -> Result<bool, String> {
        let Some(at) = now.get(path) else {
            return Ok(false);
        };
        // A symlink has no text.
        Ok(!path.starts_with("arc/")
            && disk.is_some_and(|entry| entry.starts_with("100"))
            && !same(disk, Some(at))
            && self.fit_disk(path, old, target)? == Some(Fit::Lacks)
            && self.fit(path, at, old, target)? == Some(Fit::Has))
    }

    /// Whether the text on disk may have been written without a change that was committed to the
    /// file since the merge started. It was if it has the remote's change and not that one: git
    /// put the remote's file over the committed one, and then somebody edited it.
    fn drops_a_save(
        &self,
        path: &str,
        old: &Entries,
        target: &Entries,
        now: &Entries,
    ) -> Result<bool, String> {
        Ok(old.get(path) != target.get(path)
            && now.get(path) != old.get(path)
            && self.fit_disk(path, old, now)? != Some(Fit::Has)
            // Text that would take the remote's change was most likely not written on the remote's.
            && self.fit_disk(path, old, target)? != Some(Fit::Lacks))
    }

    /// Moves the bundle from a half-replaced state to `goal`, while the branch is at `local`, or
    /// back to `local` when the daemon has written a file the merge hadn't reached. Returns which.
    /// Stops before it changes anything when it can't account for a file the merge was replacing.
    fn move_to(&self, half: &Half, local: &str, goal: &str, first: bool) -> Result<String, String> {
        self.still_at(local)?;
        let index = self.entries(&["ls-files", "-s", "-z"])?;
        let of = |commit: &str| self.entries(&["ls-tree", "-r", "-z", commit]);
        let (old, target, now, want) = (of(&half.old)?, of(&half.target)?, of(local)?, of(goal)?);
        // Git drops a tree nothing uses after two weeks. A file as it had it is then unaccounted for.
        let earlier: Vec<Entries> = half.seen.iter().filter_map(|tree| of(tree).ok()).collect();
        let mut known = vec![&target, &old, &now, &want];
        known.extend(&earlier);
        let mut restaged = differ(&index, &want);
        restaged.retain(|path| !known.iter().any(|k| k.get(*path) == index.get(*path)));
        if !restaged.is_empty() {
            let each = Vec::from_iter(restaged.iter().map(|path| format!("`{path}`")));
            return Err(format!("{RESTAGED}. {}", half_done(&each.join(", "))));
        }

        let mut replacing = differ(&old, &target);
        replacing.extend(differ(&now, &want));
        let disk = self.on_disk(&replacing)?;
        let mut from = want.clone();
        let mut odd = Vec::new();
        let mut unreached = false;
        for path in replacing {
            let has = disk.get(path);
            if same(has, want.get(path)) {
                continue;
            }
            if same(has, old.get(path)) && now.get(path) != old.get(path) {
                // The merge wrote no file back to this, so it reads as an undo of what was committed.
                odd.push(format!("`{path}`"));
            } else if let Some(as_in) = known.iter().find(|k| same(has, k.get(path))) {
                // A commit has this text, and the merge or recovery can have put it here.
                match as_in.get(path) {
                    Some(entry) => from.insert(path.to_string(), entry.clone()),
                    None => from.remove(path),
                };
            } else if !path.starts_with("arc/")
                || has.is_none()
                || self.cut_short(path, &known)?
                || self.drops_a_save(path, &old, &target, &now)?
            {
                odd.push(format!("`{path}`"));
            } else if old.get(path) != target.get(path)
                && (index.get(path) == old.get(path)
                    || now.get(path) != want.get(path)
                        && ![&target, &want]
                            .iter()
                            .any(|k| k.get(path) == index.get(path))
                    || !matches!(
                        self.fit_disk(path, &old, &target)?,
                        None | Some(Fit::Clashes)
                    ))
            {
                // Git can stage a file it never put in place, so an index that has the remote's
                // doesn't show that this text does. Merging the two is right either way.
                unreached = true;
            }
            // Else it's an edit on `goal`, for the next commit.
        }
        if !odd.is_empty() {
            if first && index == target && self.needs_handoff(half, local)? {
                self.handoff(half, local)?;
            }
            return Err(half_done(&odd.join(", ")));
        }
        if unreached && goal != local {
            // That text knows nothing of the remote's, so it is merged with it, not put over it.
            return self.move_to(half, local, local, first);
        }

        let none = "0".repeat(local.len());
        let staged: String = differ(&index, &from)
            .into_iter()
            .map(|path| match from.get(path) {
                Some(entry) => format!("{entry}\t{path}\0"),
                None => format!("0 {none}\t{path}\0"),
            })
            .collect();
        self.unheld(|| {
            self.still_at(local)?;
            if self.entries(&["ls-files", "-s", "-z"])? != index {
                return Err(RESTAGED.into());
            }
            self.run(
                &["update-index", "-z", "--index-info"],
                Some(&staged),
                LONG,
                &AtomicBool::new(false),
            )
        })?;
        let tree = self.staged_tree()?;
        // Moving the files takes out whatever else was staged meanwhile, on disk too.
        if of(&tree)? != from {
            return Err(RESTAGED.into());
        }
        self.unheld(|| {
            self.still_at(local)?;
            self.checkout(&tree, goal, || {
                // The index has no file times yet, and the hard links changed them. This also
                // fails when a file has an edit, which `read-tree` keeps or stops at.
                if let Err(why) = self.whole(&["update-index", "--refresh"])
                    && why.contains(HELD)
                {
                    return Err(why);
                }
                self.still_at(local)?;
                self.whole(&["read-tree", "-m", "-u", &tree, goal])
            })
        })?;
        self.still_at(local)?;
        if goal != local {
            let branch = format!("refs/heads/{}", self.to.branch);
            self.git(&["update-ref", &branch, goal, local])?;
        }
        Ok(goal.to_string())
    }

    /// What `ls-tree` or `ls-files -s` lists.
    fn entries(&self, args: &[&str]) -> Result<Entries, String> {
        let entry = |line: String| {
            let (about, path) = line.split_once('\t')?;
            let id = about.split(' ').find(|part| part.len() >= 40)?;
            Some((path.to_string(), format!("{} {id}", about.get(..6)?)))
        };
        Ok(self.list(args)?.into_iter().filter_map(entry).collect())
    }

    /// The files among `paths`, as git would record them. A folder is no file.
    fn on_disk(&self, paths: &BTreeSet<&str>) -> Result<Entries, String> {
        let mut found = Entries::new();
        let mut files = Vec::new();
        let mut alike: BTreeMap<String, u8> = BTreeMap::new();
        for path in paths {
            let count = alike.entry(path.to_lowercase()).or_default();
            *count = count.saturating_add(1);
        }
        for path in paths {
            // Where case doesn't count, both names of a renamed file would find it.
            if alike[&path.to_lowercase()] > 1 && !named_so(self.root, path) {
                continue;
            }
            let file = self.root.join(path);
            let Ok(about) = fs::symlink_metadata(&file) else {
                continue;
            };
            if about.is_symlink() {
                let to = fs::read_link(&file).map_err(|e| format!("could not read {path}: {e}"))?;
                let id = self.run(
                    &["hash-object", "--stdin"],
                    Some(&to.to_string_lossy()),
                    SHORT,
                    self.stopped,
                )?;
                found.insert((*path).to_string(), format!("120000 {}", id.trim()));
            } else if about.is_file() {
                files.push((*path, if runs(&about) { "100755" } else { "100644" }));
            }
        }
        if !files.is_empty() {
            let names: String = files.iter().map(|(path, _)| format!("{path}\n")).collect();
            let ids = self.run(
                &["hash-object", "--stdin-paths"],
                Some(&names),
                LONG,
                self.stopped,
            )?;
            for ((path, mode), id) in files.iter().zip(ids.lines()) {
                found.insert((*path).to_string(), format!("{mode} {id}"));
            }
        }
        Ok(found)
    }

    /// Whether the file has only the start of what a checkout was writing.
    fn cut_short(&self, path: &str, known: &[&Entries]) -> Result<bool, String> {
        let file = self.root.join(path);
        if file.is_symlink() {
            return Ok(false);
        }
        let has = not_live_db(&file)
            .and_then(fs::read)
            .map_err(|e| format!("could not read {path}: {e}"))?;
        let ids: BTreeSet<&str> = known.iter().filter_map(|k| k.get(path)?.get(7..)).collect();
        for id in ids {
            let as_file = ["cat-file", "--filters", &format!("--path={path}"), id];
            let whole = self.run_with(&[], &as_file, None, SHORT, self.stopped)?;
            if whole.starts_with(&has) {
                return Ok(true);
            }
        }
        Ok(false)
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
    fn needs_handoff(&self, half: &Half, local: &str) -> Result<bool, String> {
        let (target, theirs) = (half.target.as_str(), half.theirs.as_str());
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
            self.mark_half(half, half.by_hand())?;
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
    fn handoff(&self, half: &Half, local: &str) -> Result<(), String> {
        let (target, theirs) = (half.target.as_str(), half.theirs.as_str());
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
        if self.root.join(".git/MERGE_HEAD").exists() {
            // Somebody finishes it now. Once the remote's commit is in, what differs is newer edits,
            // unless they lack its changes.
            self.mark_half(half, half.by_hand())?;
        }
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
    /// commit. This catches one made in place, and [`ouro_arc::Saving`] what the engine itself
    /// saves. What another program then renames in, or writes to a path the merge adds, is lost.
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
            let saves = self.saves();
            let ours = |text: &[u8], file: &Path| {
                let now = |save: &PathBuf| fs::read(save.join("now").join(file));
                saves.iter().any(|s| now(s).is_ok_and(|now| now == text))
            };
            for (file, known) in files.iter().zip(known.lines()) {
                let held = hold.join(file);
                let text = |p: &Path| not_live_db(p).and_then(fs::read).ok();
                let has = text(&held);
                let same = has == text(&self.root.join(file));
                // `settle_saved` sees to the engine's own.
                if known.ends_with(" missing") && !same && !has.is_some_and(|t| ours(&t, file)) {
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

    /// The copies of what the engine saved during a merge, oldest first.
    fn saves(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(self.root.join(SAVED));
        let mut saves: Vec<PathBuf> = entries
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                // Not whole yet, and never if whoever was writing it died.
                let part = entry.file_name().to_string_lossy().starts_with('.');
                let about = entry.metadata().and_then(|about| about.modified()).ok();
                if part
                    && about
                        .and_then(|at| at.elapsed().ok())
                        .is_some_and(|age| age > DEAD_LOCK)
                {
                    let _ = fs::remove_dir_all(entry.path());
                }
                !part
            })
            .map(|entry| entry.path())
            .collect();
        saves.sort();
        saves
    }

    /// Goes over what the engine saved during a merge ([`ouro_arc::Saving`]), and keeps what git
    /// then replaced. It writes to none of the bundle's own files: a save could land there again.
    fn settle_saved(&self) -> Result<(), String> {
        // Git may still be replacing files, as one does that a dead daemon started.
        if self.root.join(INTERRUPTED).exists() && self.root.join(".git/index.lock").exists() {
            return Ok(());
        }
        let mut files: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        for save in self.saves() {
            match files_in(&save.join("now")).pop() {
                Some(path) => files.entry(path).or_default().push(save),
                // Settled by a pass that died before it removed this.
                None => drop(fs::remove_dir_all(save)),
            }
        }
        for (path, saves) in &files {
            self.settle_file(path, saves)
                .map_err(|e| format!("could not settle a save of {}: {e}", path.display()))?;
        }
        Ok(())
    }

    fn settle_file(&self, path: &Path, saves: &[PathBuf]) -> Result<(), String> {
        let text = |p: &Path| not_live_db(p).and_then(fs::read).ok();
        let mut texts = Vec::new();
        for dir in saves {
            let was = dir.join("was");
            texts.push(Save {
                dir,
                was: was.is_dir().then(|| fs::read(was.join(path)).ok()),
                now: fs::read(dir.join("now").join(path)).map_err(|e| e.to_string())?,
            });
        }
        let disk = text(&self.root.join(path));
        // Mostly each save is what the next one found, and the last is in the file.
        let mut next = disk.as_ref();
        let plain = texts.iter().rev().all(|save| {
            let there = save.is_plainly_in(next);
            next = save.was.as_ref().and_then(Option::as_ref);
            there
        });
        if !plain && let Some(merge) = self.merge_of(path, &texts)? {
            self.keep_lost(path, texts, disk, &merge)?;
        }
        let gone = saves.iter().try_for_each(fs::remove_dir_all);
        gone.map_err(|e| e.to_string())
    }

    /// Keeps each of `saves` that isn't in the file any more, unless the agent took it back.
    fn keep_lost(
        &self,
        path: &Path,
        mut saves: Vec<Save>,
        disk: Option<Vec<u8>>,
        merge: &Put,
    ) -> Result<(), String> {
        let follows = |save: &Save, before: &Save| save.found(&before.now);
        // Saves in a row that end where they began changed nothing.
        let mut last = 0;
        while last < saves.len() {
            let mut first = last;
            let mut from = saves[last].found(&saves[last].now).then_some(last);
            while first > 0 && follows(&saves[first], &saves[first - 1]) {
                first -= 1;
                if saves[first].found(&saves[last].now) {
                    from = Some(first);
                }
            }
            match from {
                Some(from) => {
                    saves.drain(from..=last);
                    last = from;
                }
                None => last += 1,
            }
        }
        let added: Vec<Added> = saves.iter().filter_map(Save::added).collect();
        let mut there: Vec<Option<&Vec<u8>>> = vec![disk.as_ref()];
        // Whether the save after this one is kept with this one in it.
        let mut covered = false;
        for (i, save) in saves.iter().enumerate().rev() {
            covered = covered && follows(&saves[i + 1], save);
            if covered || save.is_added_in(disk.as_ref(), merge.wrote.as_deref(), &added) {
                continue;
            }
            let mut found = false;
            for text in &there {
                found = found || self.is_in(save, *text)?;
            }
            if !found {
                self.keep(path, save.dir, &save.now)?;
                there.push(Some(&save.now));
                covered = true;
            }
        }
        Ok(())
    }

    /// Whether `text` has what a save changed, where the save changed it: merging the save into it
    /// leaves it as it is.
    fn is_in(&self, save: &Save, text: Option<&Vec<u8>>) -> Result<bool, String> {
        if save.is_plainly_in(text) {
            return Ok(true);
        }
        let (Some(text), Some(was)) = (text, &save.was) else {
            return Ok(false);
        };
        let mut args = vec!["merge-file".to_string(), "-p".to_string()];
        let was = was.as_deref().unwrap_or_default();
        for (name, bytes) in [("text", &text[..]), ("base", was), ("save", &save.now[..])] {
            let file = save.dir.join(name);
            fs::write(&file, bytes).map_err(|e| e.to_string())?;
            args.push(file.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // Git fails when the two clash, and for a file that isn't text.
        Ok(self.ask(&args)?.is_some_and(|merged| merged == *text))
    }

    /// What git says, or `None` if it can't. Only a stop is an error.
    fn ask(&self, args: &[&str]) -> Result<Option<Vec<u8>>, String> {
        match self.run_with(&[], args, None, SHORT, self.stopped) {
            Err(_) if self.stopped.load(Ordering::SeqCst) => Err(STOPPED.to_string()),
            said => Ok(said.ok()),
        }
    }

    /// Moves a save to where `doctor` finds it, unless [`Self::settle_held`] had it there already.
    fn keep(&self, path: &Path, save: &Path, now: &[u8]) -> Result<(), String> {
        let kept = kept_path(self.root);
        let there = |dir: &fs::DirEntry| fs::read(dir.path().join(path)).is_ok_and(|t| t == now);
        let dirs = fs::read_dir(&kept);
        if dirs.into_iter().flatten().flatten().any(|dir| there(&dir)) {
            return Ok(());
        }
        let to = kept.join(save.file_name().unwrap_or_default()).join(path);
        to.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::rename(save.join("now").join(path), &to))
            .map_err(|e| e.to_string())
    }

    /// What the merge that `saves` were made in did to `path`, with any recovery of it. `None`
    /// when it left it alone.
    fn merge_of(&self, path: &Path, saves: &[Save]) -> Result<Option<Put>, String> {
        let names: Vec<_> = path.iter().map(|name| name.to_string_lossy()).collect();
        let name = names.join("/");
        // Recovery adds to the marker as it goes on, so the last one can say more than a save's.
        // The scripts that waited, after a NUL, say nothing of what git wrote.
        let what = |text: String| text.split('\0').next().unwrap_or_default().to_string();
        let marker = |file: &str| fs::read_to_string(self.root.join(file)).ok();
        let last = marker(INTERRUPTED).filter(|text| text.starts_with(HALF));
        let mut markers = vec![what(last.or_else(|| marker(MERGED)).unwrap_or_default())];
        markers.extend(
            saves
                .iter()
                .map(|save| what(fs::read_to_string(save.dir.join("merge")).unwrap_or_default())),
        );
        markers.dedup();
        let mut touched = false;
        for marker in &markers {
            let Some(half) = Half::read(marker, &[]) else {
                touched = true;
                continue;
            };
            for to in [&half.target].into_iter().chain(&half.seen) {
                let changed = self.ask(&[
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    "--no-ext-diff",
                    &half.old,
                    to,
                    "--",
                ])?;
                touched = touched
                    || changed.is_none_or(|changed| {
                        let changed = String::from_utf8_lossy(&changed);
                        changed
                            .split_terminator('\0')
                            .any(|to| reaches(self.root, to, &name))
                    });
            }
        }
        if !touched {
            return Ok(None);
        }
        // Recovery can write a file more than once.
        let half = match &markers[..] {
            [one] => Half::read(one, &[]).filter(|half| half.seen.is_empty()),
            _ => None,
        };
        // As git writes it to the disk, with the line endings it has there.
        let wrote = match half {
            Some(Half { target, .. }) => {
                self.ask(&["cat-file", "--filters", &format!("{target}:{name}")])?
            }
            None => None,
        };
        Ok(Some(Put { wrote }))
    }
}

/// What a merge put in the place of a file.
struct Put {
    /// Its text, if that is known.
    wrote: Option<Vec<u8>>,
}

/// What the engine saved to a file during a merge.
struct Save<'a> {
    dir: &'a Path,
    /// The file before it, `Some(None)` if there was none, and `None` if that isn't known.
    was: Option<Option<Vec<u8>>>,
    now: Vec<u8>,
}

/// The file that something was added to the end of, and what that was.
type Added<'a> = (&'a [u8], &'a [u8]);

impl Save<'_> {
    /// Whether the file was `text` before.
    fn found(&self, text: &[u8]) -> bool {
        matches!(&self.was, Some(Some(was)) if was == text)
    }

    fn added(&self) -> Option<Added<'_>> {
        let was = self.was.as_ref()?.as_deref().unwrap_or_default();
        let added = self.now.strip_prefix(was)?;
        added.ends_with(b"\n").then_some((was, added))
    }

    /// Whether `text` is what was saved, or that with more after what the save added at the end.
    fn is_plainly_in(&self, text: Option<&Vec<u8>>) -> bool {
        text.is_some_and(|text| {
            *text == self.now || self.added().is_some() && text.starts_with(&self.now)
        })
    }

    /// Whether `text` goes on from what this save found, or from what git `wrote` just before it was
    /// added, with nothing but what others `added` at the same moment before what this one added.
    fn is_added_in(&self, text: Option<&Vec<u8>>, wrote: Option<&[u8]>, added: &[Added]) -> bool {
        let (Some(text), Some((was, mine))) = (text, self.added()) else {
            return false;
        };
        [Some(was), wrote].into_iter().flatten().any(|from| {
            let mut others: Vec<&[u8]> = added
                .iter()
                .filter(|(found, _)| *found == was)
                .map(|(_, text)| *text)
                .collect();
            let mut rest = text.strip_prefix(from).unwrap_or_default();
            while !rest.starts_with(mine) {
                let Some(at) = others.iter().position(|other| rest.starts_with(other)) else {
                    return false;
                };
                rest = &rest[others.swap_remove(at).len()..];
            }
            true
        })
    }
}

/// Whether both paths lead to one file, as two ways to write an accent do on a Mac. One that is
/// gone could be any.
#[cfg(unix)]
fn one_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => true,
    }
}

#[cfg(not(unix))]
fn one_file(_: &Path, _: &Path) -> bool {
    false
}

/// Whether a change to `path` can reach the file `name`: the same one as the disk may see it, or a
/// folder in the place of the other.
fn reaches(root: &Path, path: &str, name: &str) -> bool {
    let (a, b) = (path.to_lowercase(), name.to_lowercase());
    let within = |a: &str, b: &str| a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'));
    a == b
        || within(&a, &b)
        || within(&b, &a)
        || !a.is_ascii() && !b.is_ascii() && one_file(&root.join(path), &root.join(name))
}

fn half_done(files: &str) -> String {
    format!(
        "a merge stopped while it was replacing files, so {files} may be half done. Look at `git diff HEAD` and put back what nobody meant to change. When all that is left is edits to keep, delete `{INTERRUPTED}` and sync goes on"
    )
}

/// Whether a file on disk is what a commit has. Windows has no mode to compare.
fn same(disk: Option<&String>, commit: Option<&String>) -> bool {
    let known = |entry: &String| entry[if cfg!(unix) { 0 } else { 7 }..].to_string();
    disk.map(known) == commit.map(known)
}

/// Whether the disk spells `path` this way.
fn named_so(root: &Path, path: &str) -> bool {
    let mut folder = root.to_path_buf();
    path.split('/').all(|name| {
        let here = fs::read_dir(&folder)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| entry.file_name() == name);
        folder.push(name);
        here
    })
}

#[cfg(unix)]
fn runs(about: &fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&about.permissions()) & 0o100 != 0
}

#[cfg(not(unix))]
fn runs(_: &fs::Metadata) -> bool {
    false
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
    repo.settle_saved()?;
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
    // The one step that also tidies the repository, and not behind this process's back.
    repo.long(&[
        "-c",
        "gc.auto=6700",
        "-c",
        "maintenance.auto=true",
        "-c",
        "gc.autoDetach=false",
        "-c",
        "maintenance.autoDetach=false",
        "fetch",
        "--quiet",
        remote,
        &format!("+{head}:{theirs}"),
    ])?;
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

/// Runs one try and records it. Returns whether it worked.
fn sync(root: &Path, to: &Settings, stopped: &AtomicBool) -> bool {
    let before = last(root);
    let unfinished =
        RefCell::new(serde_json::from_value(before["unfinished"].clone()).unwrap_or_default());
    let done = cycle(root, to, stopped, &unfinished, 3);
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
    let pending = record_path(root).with_extension("json.new");
    if let Err(e) = fs::write(&pending, format!("{now:#}\n"))
        .and_then(|()| fs::rename(&pending, record_path(root)))
    {
        eprintln!("bundle sync: could not record what happened: {e}");
    }
    ok
}

/// While sync is off it only goes over the edits that a merge it had begun may have replaced.
fn paused(root: &Path, stopped: &AtomicBool) -> bool {
    let to = Settings {
        agent: String::new(),
        remote: String::new(),
        branch: String::new(),
        machine: None,
    };
    let repo = Repo {
        root,
        to: &to,
        stopped,
        email: None,
        index: None,
        unfinished: &RefCell::default(),
    };
    if root.join(INTERRUPTED).exists() {
        clear_dead_lock(root);
        // Git may still be replacing files, as one does that a dead daemon started.
        if root.join(".git/index.lock").exists() {
            return true;
        }
    }
    if let Err(why) = repo.settle_held().and_then(|()| repo.settle_saved()) {
        eprintln!("bundle sync: {why}");
    }
    true
}

/// Keeps the bundle synced until it is told to stop.
pub(crate) fn start(root: &Path) -> Syncing {
    let stopped = Arc::new(AtomicBool::new(false));
    let (root, stop) = (root.to_path_buf(), stopped.clone());
    let thread = thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            // Read each time: sync can be turned on or off while the daemon runs.
            let ok = match settings(&root) {
                Some(to) => sync(&root, &to, &stop),
                None => paused(&root, &stop),
            };
            thread::park_timeout(if ok { EVERY } else { RETRY });
        }
    });
    Syncing { stopped, thread }
}

/// What `doctor` says about sync; `None` for an agent that has it off, unless it kept something.
pub(crate) fn report(root: &Path, now_ms: u64) -> Option<Value> {
    let kept = fs::read_dir(kept_path(root)).is_ok_and(|mut d| d.next().is_some());
    if settings(root).is_none() {
        return kept.then(|| json!({"off": true, "kept": true}));
    }
    let mut last = last(root);
    let age = last["at_ms"].as_u64().map(|at| now_ms.saturating_sub(at));
    if age.is_none_or(|age| age > SYNC_STALE_MS) {
        last = json!({"pushed": last["pushed"], "problem": match age {
            None => "it has not run yet: the daemon syncs when it starts and every 15 minutes".to_string(),
            Some(age) => format!("it last ran {} h ago", age / 3_600_000),
        }, "stopped": true});
    }
    last["kept"] = json!(kept);
    Some(last)
}

const KEPT: &str = ". Warning: a file was edited while a merge replaced it; the edited copy is in state/bundle-sync-kept";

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
        let kept = if report["kept"] == json!(true) {
            KEPT
        } else {
            ""
        };
        let fix = if report["stopped"] == json!(true) {
            "check the daemon is up and on this build (`ouro-v2 status`)"
        } else {
            "fix what it says in the bundle's git repository; the daemon tries again within 3 minutes"
        };
        return (
            false,
            format!("the bundle is not reaching its git remote: {why}{kept}"),
            Some(fix.into()),
        );
    }
    let pushed = &report["pushed"];
    let mut said = match pushed["commit"].as_str() {
        _ if report["off"] == json!(true) => "bundle sync is off".to_string(),
        Some(commit) => format!(
            "the bundle is level with its git remote; last push {} ({}), repository {}",
            size(&pushed["bytes"]),
            commit.get(..9).unwrap_or(commit),
            size(&report["repo_bytes"])
        ),
        None => format!(
            "the bundle is level with its git remote; repository {}",
            size(&report["repo_bytes"])
        ),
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
        said.push_str(KEPT);
        fix.get_or_insert_with(|| {
            "bring what is missing back into the bundle's own files, then delete state/bundle-sync-kept".to_string()
        });
    }
    (true, said, fix)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        race_on_a(&w, file);
        w
    }

    /// Commits `file` through another index while git writes `a.md`.
    fn race_on_a(w: &World, file: &str) {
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
    }

    /// Takes in `theirs` as the remote's agent.json, and makes `save` after git has compared the
    /// bundle's `ours` with what it expects and before it replaces it.
    fn save_while_git_replaces(ours: &str, theirs: &str, save: impl Fn(&Path) + Sync) -> World {
        save_to_while_git_replaces("agent.json", ours, theirs, save)
    }

    /// The same for another file, which sorts after a.md.
    fn save_to_while_git_replaces(
        file: &str,
        ours: &str,
        theirs: &str,
        save: impl Fn(&Path) + Sync,
    ) -> World {
        let w = World::new();
        fs::write(w.dir.path().join("other").join(file), ours).unwrap();
        w.sh(
            "cd other && echo 1 > a.md && git add -A && git commit -qm 1 && git push -q
              git -C ../twin.ouro pull -q origin main",
        );
        fs::write(w.dir.path().join("other").join(file), theirs).unwrap();
        w.sh("cd other && echo 2 > a.md && git commit -qam 2 && git push -q");
        // Git writes a.md through this, before it replaces agent.json. It gives the save a minute.
        fs::write(
            w.bundle().join("state/gap.sh"),
            "touch state/gap
             i=0; while ! test -e state/saved && test $i -lt 600; do i=$((i+1)); sleep 0.1; done
             exec cat",
        )
        .unwrap();
        w.sh(
            "cd twin.ouro && echo 'a.md filter=gap' > .git/info/attributes
              git config filter.gap.smudge 'sh state/gap.sh'",
        );
        let bundle = w.bundle();
        thread::scope(|s| {
            let saving = s.spawn(|| {
                let since = Instant::now();
                while !bundle.join("state/gap").exists() {
                    assert!(since.elapsed() < Duration::from_secs(60), "no merge began");
                    thread::sleep(Duration::from_millis(10));
                }
                save(&bundle);
                fs::write(bundle.join("state/saved"), "").unwrap();
            });
            assert!(w.sync(), "{:?}", w.line());
            saving.join().unwrap();
        });
        assert_eq!(left(&bundle), 0);
        w
    }

    /// How many copies of saves wait to be settled.
    fn left(bundle: &Path) -> usize {
        let saves = bundle.join(SAVED).read_dir();
        saves.map_or(0, Iterator::count)
    }

    /// What `state/bundle-sync-kept` has of a file, once for each time it was kept.
    fn kept(w: &World, file: &str) -> Vec<String> {
        let kept = kept_path(&w.bundle()).read_dir();
        let mut kept: Vec<String> = kept
            .into_iter()
            .flatten()
            .map(|dir| fs::read_to_string(dir.unwrap().path().join(file)).unwrap())
            .collect();
        kept.sort();
        kept
    }

    #[test]
    fn a_save_that_git_replaces_is_kept_and_named() {
        let (ours, theirs) = (
            r#"{"sync": {"enabled": true}}"#,
            r#"{"sync": {"enabled": true}, "theirs": 1}"#,
        );
        let w = save_while_git_replaces(ours, theirs, |bundle| {
            for sense in ["mail", "teams"] {
                assert!(ouro_daemon::agent_json::enable_sense(bundle, sense, None).unwrap());
            }
        });
        assert_eq!(w.sh("cat twin.ouro/agent.json"), theirs);
        // Once, as the last save left it.
        let kept_now = kept(&w, "agent.json");
        assert!(
            kept_now.len() == 1 && kept_now[0].contains("mail") && kept_now[0].contains("teams"),
            "{kept_now:?}"
        );
        assert!(w.line().1.contains("bundle-sync-kept"), "{:?}", w.line());

        // One made in place, which `hold` has as well.
        let w = save_while_git_replaces(ours, theirs, |bundle| {
            let path = bundle.join("agent.json");
            let saving = ouro_arc::Saving::of(bundle, &path);
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            std::io::Write::write_all(&mut file, b"\n").unwrap();
            saving.added(b"\n");
        });
        assert_eq!(kept(&w, "agent.json"), [format!("{ours}\n")]);
    }

    #[test]
    fn a_replaced_save_is_kept_though_its_lines_are_elsewhere_in_the_merged_file() {
        let senses = |mail: bool, teams: bool| {
            format!(
                "{{\n  \"senses\": {{\n    \"mail\": {{\n      \"enabled\": {mail}\n    }},\n    \"teams\": {{\n      \"enabled\": {teams}\n    }}\n  }},\n  \"sync\": {{\n    \"enabled\": true\n  }}\n}}\n"
            )
        };
        for (ours, theirs, saved) in [
            (
                senses(false, false),
                senses(false, true),
                senses(true, false),
            ),
            (
                "a\nDrop me.\n".into(),
                "a\nDrop me later.\n".into(),
                "a\n".into(),
            ),
            (
                "Mon\nTue\n".into(),
                "Mon\n- walked\nTue\n".into(),
                "Mon\nTue\n- walked\n".into(),
            ),
            // The merge turns sync off.
            (
                "{\"sync\": {\"enabled\": true}}".into(),
                "{}".into(),
                "{\"mine\": 1}".into(),
            ),
        ] {
            let ours: String = ours;
            let (theirs, saved): (String, String) = (theirs, saved);
            // These aren't settings, so they go in a file beside them.
            let name = if ours.starts_with('{') {
                "agent.json"
            } else {
                "n.md"
            };
            let w = save_to_while_git_replaces(name, &ours, &theirs, |bundle| {
                let file = bundle.join(name);
                let saving = ouro_arc::Saving::of(bundle, &file);
                fs::write(bundle.join("state/new"), &saved).unwrap();
                fs::rename(bundle.join("state/new"), &file).unwrap();
                saving.made(saved.as_bytes());
            });
            let file = fs::read_to_string(w.bundle().join(name)).unwrap();
            // Git on Windows writes its own line endings.
            assert_eq!(file.replace("\r\n", "\n"), theirs);
            assert_eq!(kept(&w, name), [saved]);
            assert!(w.line().1.contains("bundle-sync-kept"), "{:?}", w.line());
        }
    }

    #[test]
    fn a_save_is_matched_to_its_file_however_an_accent_or_case_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (one, two, other) = ("caf\u{e9}.md", "cafe\u{301}.md", "\u{fc}.md");
        fs::write(root.join(one), "").unwrap();
        fs::write(root.join(other), "").unwrap();
        assert_eq!(reaches(root, one, two), cfg!(unix), "or nobody can tell");
        assert!(!reaches(root, one, other) && !reaches(root, one, "a.md"));
        assert!(reaches(root, "Notes.md", "notes.md") && !reaches(root, "a.md", "b.md"));
        assert!(reaches(root, "a/b.md", "a") && reaches(root, "a", "a/b.md"));
    }

    #[test]
    fn a_replaced_save_is_kept_whatever_the_saves_after_it_did() {
        let text = |two: &str, four: &str, six: &str| format!("1\n{two}\n3\n{four}\n5\n{six}\n7\n");
        let (first, mine) = (text("2", "4", "6"), text("mine", "4", "6"));
        let merged = text("2", "theirs", "6");
        let w = World::new();
        // The files below are as git writes them then, on Windows too.
        w.sh("git -C twin.ouro config core.autocrlf false");
        let bundle = w.bundle();
        let file = bundle.join("n.md");
        let commit = |text: &str| {
            fs::write(&file, text).unwrap();
            w.sh("cd twin.ouro && git add -A && git -c user.name=o -c user.email=o@x commit -qm n && git rev-parse HEAD")
        };
        let (old, target) = (commit(&first), commit(&merged));
        let to = settings(&bundle).unwrap();
        let stopped = AtomicBool::new(false);
        let unfinished = RefCell::default();
        let repo = Repo {
            root: &bundle,
            to: &to,
            stopped: &stopped,
            email: None,
            index: None,
            unfinished: &unfinished,
        };
        let both = text("mine", "theirs", "6");
        let more = text("mine", "4", "more");
        let last = text("mine", "4", "last");
        let saves: [(&[&str], &[&str]); 7] = [
            // The remote made the second change as well.
            (&[&first, &mine, &both], &[&mine]),
            // The same file written twice, and something added and taken out again.
            (&[&first, &mine, &mine], &[&mine]),
            (&[&first, &mine, &more, &mine], &[&mine]),
            (&[&first, &mine, &more, &last, &mine], &[&mine]),
            // The last one has them all.
            (&[&first, &mine, &more], &[&more]),
            // Taken back by the agent itself.
            (&[&first, &mine, &more, &first], &[]),
            // Another program had written what the remote has.
            (&[&merged, &both], &[&both]),
        ];
        for recovered in ["", old.as_str()] {
            for (texts, expected) in &saves {
                let _ = fs::remove_dir_all(kept_path(&bundle));
                let marker = format!("{HALF}{old} {target} {target} {recovered}");
                fs::write(bundle.join(INTERRUPTED), marker).unwrap();
                fs::write(&file, texts[0]).unwrap();
                for now in &texts[1..] {
                    let saving = ouro_arc::Saving::of(&bundle, &file);
                    fs::write(&file, now).unwrap();
                    saving.made(now.as_bytes());
                }
                fs::write(&file, &merged).unwrap();
                repo.clear().unwrap();
                assert_eq!(kept(&w, "n.md"), *expected, "{texts:?}");
            }
        }

        // Added at the end, where the remote added something that ends the same way.
        for (add, theirs) in [("done\n", "Not done\n"), ("- ok\n", "Wed\n- ok\n")] {
            let _ = fs::remove_dir_all(kept_path(&bundle));
            let target = commit(&format!("{first}{theirs}"));
            let marker = format!("{HALF}{old} {target} {target} ");
            fs::write(bundle.join(INTERRUPTED), marker).unwrap();
            fs::write(&file, &first).unwrap();
            let saving = ouro_arc::Saving::of(&bundle, &file);
            fs::write(&file, format!("{first}{theirs}")).unwrap();
            saving.added(add.as_bytes());
            repo.clear().unwrap();
            assert_eq!(kept(&w, "n.md"), [format!("{first}{add}")]);
        }

        // The agent took the remote's change out of git's file before sync looked.
        let _ = fs::remove_dir_all(kept_path(&bundle));
        let target = commit(&merged);
        let marker = format!("{HALF}{old} {target} {target} ");
        fs::write(bundle.join(INTERRUPTED), marker).unwrap();
        for (from, now) in [(&first, &mine), (&merged, &first)] {
            fs::write(&file, from).unwrap();
            let saving = ouro_arc::Saving::of(&bundle, &file);
            fs::write(&file, now).unwrap();
            saving.made(now.as_bytes());
        }
        repo.clear().unwrap();
        assert_eq!(kept(&w, "n.md"), [mine.as_str()]);

        // One that found the old file, and landed in git's.
        let _ = fs::remove_dir_all(kept_path(&bundle));
        let theirs = format!("{first}theirs\n");
        let target = commit(&theirs);
        let marker = format!("{HALF}{old} {target} {target} ");
        fs::write(bundle.join(INTERRUPTED), marker).unwrap();
        fs::write(&file, &first).unwrap();
        let saving = ouro_arc::Saving::of(&bundle, &file);
        fs::write(&file, format!("{theirs}mine\n")).unwrap();
        saving.added(b"mine\n");
        repo.clear().unwrap();
        assert!(!kept_path(&bundle).exists());

        // A daemon died in the merge, and sync was turned off since.
        let _ = fs::remove_dir_all(kept_path(&bundle));
        let marker = format!("{HALF}{old} {target} {target} ");
        fs::write(bundle.join(INTERRUPTED), marker).unwrap();
        fs::write(&file, &first).unwrap();
        let saving = ouro_arc::Saving::of(&bundle, &file);
        saving.made(mine.as_bytes());
        fs::write(&file, &merged).unwrap();
        fs::create_dir_all(bundle.join(HOLD)).unwrap();
        fs::write(bundle.join(HOLD).join("n.md"), "in place\n").unwrap();
        fs::write(bundle.join("agent.json"), "{}").unwrap();
        fs::write(bundle.join(".git/index.lock"), "").unwrap();
        assert!(paused(&bundle, &stopped));
        assert_eq!(left(&bundle), 1, "git may still be at it");
        if cfg!(unix) {
            w.sh("touch -t 202001010000 twin.ouro/.git/index.lock");
        } else {
            fs::remove_file(bundle.join(".git/index.lock")).unwrap();
        }
        assert!(paused(&bundle, &stopped));
        assert_eq!(left(&bundle), 0);
        assert_eq!(kept(&w, "n.md"), [&mine, "in place\n"]);
    }

    #[test]
    fn only_a_save_that_git_replaced_is_kept() {
        let (first, second, merged) = ("1\n", "mine\n", "2\n");
        let w = World::new();
        let bundle = w.bundle();
        let file = bundle.join("n.md");
        let commit = |text: &str| {
            fs::write(&file, text).unwrap();
            w.sh("cd twin.ouro && git add -A && git -c user.name=o -c user.email=o@x commit -qm n && git rev-parse HEAD")
        };
        let (old, target) = (commit(first), commit(merged));
        let to = settings(&bundle).unwrap();
        let stopped = AtomicBool::new(false);
        let unfinished = RefCell::default();
        let repo = Repo {
            root: &bundle,
            to: &to,
            stopped: &stopped,
            email: None,
            index: None,
            unfinished: &unfinished,
        };
        let begin = || {
            let _ = fs::remove_dir_all(kept_path(&bundle));
            let marker = format!("{HALF}{old} {target} {target} ");
            fs::write(bundle.join(INTERRUPTED), marker).unwrap();
        };
        let save = |from: &str, to: &str| {
            fs::write(&file, from).unwrap();
            let saving = ouro_arc::Saving::of(&bundle, &file);
            fs::write(&file, to).unwrap();
            saving.made(to.as_bytes());
        };
        // Two at once, each at the end of the file.
        let both = || {
            fs::write(&file, first).unwrap();
            let (one, two) = (
                ouro_arc::Saving::of(&bundle, &file),
                ouro_arc::Saving::of(&bundle, &file),
            );
            fs::write(&file, "1\none\ntwo\n").unwrap();
            one.added(b"one\n");
            two.added(b"two\n");
        };
        let none: [&str; 0] = [];

        save(first, second);
        both();
        assert_eq!(left(&bundle), 0, "no merge was on");

        // The second was made on what git had put over the first.
        begin();
        save(first, second);
        save(merged, "more\n");
        fs::write(bundle.join(".git/index.lock"), "").unwrap();
        repo.settle_saved().unwrap();
        assert_eq!(left(&bundle), 2, "git may still be at it");
        fs::remove_file(bundle.join(".git/index.lock")).unwrap();
        repo.clear().unwrap();
        assert_eq!(kept(&w, "n.md"), [second]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "more\n");

        // Git put its file over both, the second made on the first.
        begin();
        save(first, second);
        save(second, "more\n");
        fs::write(&file, merged).unwrap();
        repo.clear().unwrap();
        assert_eq!(kept(&w, "n.md"), ["more\n"]);

        // The old text is back by now. Git had replaced the save, so nobody can tell why.
        begin();
        save(first, second);
        fs::write(&file, first).unwrap();
        repo.settle_saved().unwrap();
        assert_eq!(kept(&w, "n.md"), [second]);

        // Changed elsewhere by somebody else, saved again after git replaced it, and two that the
        // agent made on git's file and took back itself.
        begin();
        save("1\n2\n3\n4\n5\n", "1\nmine\n3\n4\n5\n");
        fs::write(&file, "1\nmine\n3\n4\ntheirs\n").unwrap();
        repo.settle_saved().unwrap();
        save(first, second);
        save(merged, second);
        repo.settle_saved().unwrap();
        save(merged, second);
        save(second, merged);
        repo.clear().unwrap();
        assert_eq!(kept(&w, "n.md"), none);

        // Somebody changed git's file before sync looked.
        begin();
        save(first, second);
        fs::write(&file, "2\ntheirs\n").unwrap();
        repo.clear().unwrap();
        assert_eq!(kept(&w, "n.md"), [second]);

        // The path as somebody typed it, on a disk that ignores case.
        if bundle.join("N.MD").exists() {
            begin();
            save(first, second);
            let copy = bundle.join(SAVED).read_dir().unwrap().next().unwrap();
            let now = copy.unwrap().path().join("now");
            fs::rename(now.join("n.md"), now.join("N.MD")).unwrap();
            fs::write(&file, merged).unwrap();
            repo.clear().unwrap();
            assert_eq!(kept(&w, "n.md"), [second]);
        }

        // A merge that changed only the file's mode puts the old text back. One that left the file
        // alone does nothing to it.
        fs::write(&file, first).unwrap();
        let mode = w.sh("cd twin.ouro && git add -A && git update-index --chmod=+x n.md && tree=$(git write-tree) && git reset -q && git -c user.name=o -c user.email=o@x commit-tree -m n $tree");
        for (to, times) in [(&mode, 1), (&old, 0)] {
            begin();
            fs::write(bundle.join(INTERRUPTED), format!("{HALF}{old} {to} {to} ")).unwrap();
            save(first, second);
            fs::write(&file, first).unwrap();
            repo.clear().unwrap();
            assert_eq!(kept(&w, "n.md").len(), times);
        }

        // Recovery wrote more, whatever the first save's marker says.
        begin();
        save(first, second);
        fs::write(&file, first).unwrap();
        let marker = format!("{HALF}{old} {target} {target} {old}");
        fs::write(bundle.join(INTERRUPTED), marker).unwrap();
        repo.clear().unwrap();
        assert_eq!(kept(&w, "n.md"), [second]);

        // The remote's text, saved here first.
        begin();
        save(first, merged);
        save(merged, "more\n");
        fs::write(&file, merged).unwrap();
        repo.clear().unwrap();
        assert_eq!(kept(&w, "n.md"), ["more\n"]);

        // While sync is paused only this goes over them, and `doctor` still names what it kept.
        begin();
        let config = fs::read(bundle.join("agent.json")).unwrap();
        fs::write(bundle.join("agent.json"), "{}").unwrap();
        save(first, second);
        fs::write(&file, merged).unwrap();
        assert!(paused(&bundle, &stopped));
        assert_eq!((left(&bundle), kept(&w, "n.md").len()), (0, 1));
        let said = says(&report(&bundle, SystemClock.now_ms()).unwrap()).1;
        assert!(
            said.contains("is off") && said.contains("bundle-sync-kept"),
            "{said}"
        );
        fs::write(bundle.join("agent.json"), config).unwrap();

        // Two at once are both in the file, or git put its own over both.
        begin();
        both();
        repo.settle_saved().unwrap();
        assert_eq!(kept(&w, "n.md"), none);
        both();
        fs::write(&file, merged).unwrap();
        repo.clear().unwrap();
        assert_eq!(kept(&w, "n.md"), ["1\none\n", "1\ntwo\n"]);

        // A merge that began and ended while one was made.
        fs::write(&file, first).unwrap();
        let saving = ouro_arc::Saving::of(&bundle, &file);
        begin();
        fs::write(&file, merged).unwrap();
        fs::write(
            bundle.join(INTERRUPTED),
            format!("{HALF}{old} {target} {old} "),
        )
        .unwrap();
        repo.clear().unwrap();
        saving.made(second.as_bytes());
        repo.settle_saved().unwrap();
        assert_eq!(kept(&w, "n.md"), [second]);

        // The same, and the merge deleted the file.
        fs::write(&file, first).unwrap();
        let saving = ouro_arc::Saving::of(&bundle, &file);
        begin();
        fs::remove_file(&file).unwrap();
        repo.clear().unwrap();
        saving.made(second.as_bytes());
        repo.settle_saved().unwrap();
        assert_eq!(kept(&w, "n.md"), [second]);

        // The same, and the save only took a line out.
        fs::write(&file, "1\n2\n").unwrap();
        let saving = ouro_arc::Saving::of(&bundle, &file);
        begin();
        // Not the marker of the merge before.
        fs::write(
            bundle.join(INTERRUPTED),
            format!("{HALF}{old} {target} {old} "),
        )
        .unwrap();
        fs::write(&file, "1\n2\n3\n").unwrap();
        repo.clear().unwrap();
        saving.made(b"1\n");
        repo.settle_saved().unwrap();
        assert_eq!(kept(&w, "n.md"), ["1\n"]);

        // What a crash left, half written and half removed.
        let saved = bundle.join(SAVED);
        fs::create_dir_all(saved.join(".1-1-1/now")).unwrap();
        fs::create_dir_all(saved.join("1-1-1/was")).unwrap();
        repo.settle_saved().unwrap();
        assert!(saved.join(".1-1-1").exists(), "it may still be written");
        if cfg!(unix) {
            w.sh("touch -t 202001010000 twin.ouro/state/bundle-sync-saved/.1-1-1");
            repo.settle_saved().unwrap();
            assert!(!saved.join(".1-1-1").exists());
        }
        let _ = fs::remove_dir_all(saved.join(".1-1-1"));
        assert_eq!(left(&bundle), 0);

        // A stop leaves them for the next pass.
        begin();
        save(first, second);
        fs::write(&file, merged).unwrap();
        stopped.store(true, Ordering::SeqCst);
        assert!(repo.settle_saved().is_err());
        assert_eq!((left(&bundle), kept(&w, "n.md").len()), (1, 0));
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

    /// The next sync leaves its merge for somebody to settle: `b.md` clashes, `a.md` has an edit.
    fn handed_over() -> World {
        let w = while_checking_out("b.md");
        // This writer is also available when Git checks out the merge away
        // from the working files. The next test covers a worktree-only filter.
        w.sh(r#"cd twin.ouro && git config filter.race.smudge "cd '$(pwd)' && sh state/write.sh""#);
        w.sh(
            "cd twin.ouro && echo 'b.md filter=edit' >> .git/info/attributes
              git config filter.edit.smudge 'echo unsaved >> a.md; cat'",
        );
        w
    }

    #[test]
    fn a_record_removed_after_somebody_finished_a_handed_over_merge_does_not_stop_sync() {
        let w = handed_over();
        assert!(!w.sync());
        assert!(w.bundle().join(".git/MERGE_HEAD").exists());
        // It says what the merge changed, for the check on what was written meanwhile.
        assert_eq!(
            w.sh("wc -w < twin.ouro/state/bundle-sync-interrupted | tr -d ' '"),
            "4"
        );
        w.sh("cd twin.ouro && echo resolved > b.md && git add a.md b.md
              git -c user.name=w -c user.email=w@x commit -qm resolved && rm a.md");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(
            w.sh("git -C remote.git ls-tree --name-only main a.md b.md"),
            "b.md"
        );
    }

    #[test]
    fn a_later_edit_blocks_restoring_the_checkout_without_hiding_the_conflict() {
        let w = handed_over();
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
    fn a_record_written_over_one_the_merge_had_not_reached_is_merged_with_the_remotes() {
        // The last is what Windows does: git's line endings aren't the daemon's.
        for staged in [
            "",
            "git read-tree $to",
            "git config core.autocrlf true && git read-tree $to",
        ] {
            unreached_record(staged);
        }
    }

    fn unreached_record(staged: &str) {
        let w = World::new();
        w.sh(&format!(
            r"cd other && mkdir arc && echo base > a.md && printf '0\n1\n2\n3\n4\n' > arc/x.json
               git add -A && git commit -qm base && git push -q
               cd ../twin.ouro && git pull -q origin main
               cd ../other && echo remote > a.md && printf '0\n1\n2\n3\nremote\n' > arc/x.json
               git commit -qam remote && git push -q
               cd ../twin.ouro && git fetch -q
               at=$(git rev-parse HEAD) to=$(git rev-parse origin/main)
               echo files $at $to $to > state/bundle-sync-interrupted
               echo remote > a.md && printf 'daemon\n1\n2\n3\n4\n' > arc/x.json
               {staged}",
        ));
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(
            w.sh("git -C remote.git show main:arc/x.json"),
            "daemon\n1\n2\n3\nremote"
        );
        assert_eq!(w.sh("git -C remote.git show main:a.md"), "remote");
        assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
    }

    #[test]
    fn a_record_committed_before_the_merge_reached_it_is_not_put_over_the_remotes() {
        // A second commit can go around the index, which then has neither what is committed nor
        // the remote's.
        for second in [
            "",
            "export GIT_INDEX_FILE=.git/writer-index && git read-tree HEAD
             printf 'local\n1\nsecond\n3\n4\n' > arc/x.json && git add arc/x.json
             git -c user.name=w -c user.email=w@x commit -qm second",
        ] {
            committed_record(second);
        }
    }

    fn committed_record(second: &str) {
        let w = World::new();
        w.sh(&format!(
            r"cd other && mkdir arc && echo base > a.md && printf '0\n1\n2\n3\n4\n' > arc/x.json
               git add -A && git commit -qm base && git push -q
               cd ../twin.ouro && git pull -q origin main
               cd ../other && echo remote > a.md && printf '0\n1\n2\n3\nremote\n' > arc/x.json
               git commit -qam remote && git push -q
               cd ../twin.ouro && git fetch -q
               at=$(git rev-parse HEAD) to=$(git rev-parse origin/main)
               echo remote > a.md && printf 'local\n1\n2\n3\n4\n' > arc/x.json
               git add arc/x.json && git -c user.name=w -c user.email=w@x commit -qm local
               echo files $at $to $to $(git rev-parse 'HEAD^{{tree}}') > state/bundle-sync-interrupted
               {second}
               printf 'local\n1\n2\n3\ndaemon\n' > arc/x.json",
        ));
        let remote = w.sh("git -C remote.git rev-parse main");
        assert!(!w.sync(), "{:?}", w.line());
        // Without a second commit the text has all that was committed, so the two can be compared.
        let said = if second.is_empty() {
            "`arc/x.json` (changed on both sides)"
        } else {
            "so `arc/x.json` may be half done"
        };
        assert!(w.line().1.contains(said), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
        assert_eq!(w.sh("cat twin.ouro/arc/x.json"), "local\n1\n2\n3\ndaemon");
    }

    /// The remote changed the last line of `file` and `a.md`, and the merge got as far as `a.md`.
    /// `then` has the commit it started from in `$at` and the remote's in `$to`.
    pub(super) fn stopped_before(file: &str, then: &str) -> World {
        let w = World::new();
        w.sh(&format!(
            r"cd other && mkdir -p arc && echo base > a.md && printf '0\n1\n2\n3\n4\n' > {file}
               git add -A && git commit -qm base && git push -q
               cd ../twin.ouro && git pull -q origin main
               cd ../other && echo remote > a.md && printf '0\n1\n2\n3\nremote\n' > {file}
               git commit -qam remote && git push -q
               cd ../twin.ouro && git fetch -q
               at=$(git rev-parse HEAD) to=$(git rev-parse origin/main)
               echo files $at $to $to > state/bundle-sync-interrupted
               echo remote > a.md
               {then}",
        ));
        w
    }

    /// Sync stops, names `file` and leaves it and the remote as they are.
    pub(super) fn assert_waits_for(w: &World, file: &str) {
        let read = format!("cat twin.ouro/{file}; git -C remote.git rev-parse main");
        let before = w.sh(&read);
        for _ in 0..2 {
            assert!(!w.sync(), "{:?}", w.line());
            let said = w.line().1;
            assert!(said.contains(&format!("`{file}`")), "{said}");
            assert!(said.contains(INTERRUPTED), "{said}");
            assert_eq!(w.sh(&read), before);
        }
    }

    #[test]
    fn an_undone_save_is_not_taken_for_a_file_the_merge_had_not_reached() {
        for file in ["c.md", "arc/x.json"] {
            let w = stopped_before(
                file,
                &format!(
                    r"printf 'saved\n1\n2\n3\n4\n' > {file} && git add {file}
                       git -c user.name=w -c user.email=w@x commit -qm save
                       printf '0\n1\n2\n3\n4\n' > {file}"
                ),
            );
            assert_waits_for(&w, file);
        }
    }

    #[test]
    fn an_edit_of_the_remotes_text_does_not_undo_the_save_it_replaced() {
        for staged in ["git read-tree $to", "git read-tree $at"] {
            let w = stopped_before(
                "arc/x.json",
                &format!(
                    r"printf 'saved\n1\n2\n3\n4\n' > arc/x.json && git add arc/x.json
                       git -c user.name=w -c user.email=w@x commit -qm save
                       {staged}
                       printf '0\n1\nedit\n3\nremote\n' > arc/x.json"
                ),
            );
            assert_waits_for(&w, "arc/x.json");
        }
    }

    const BY_HAND: [&str; 2] = [
        "git checkout -q -- a.md && git merge -q origin/main
         echo merge $to $at $to > state/bundle-sync-interrupted",
        "git reset -q --mixed origin/main",
    ];

    #[test]
    fn a_merge_finished_by_hand_does_not_let_a_file_undo_the_remotes_change() {
        for finished in BY_HAND {
            let w = stopped_before(
                "c.md",
                &format!("{finished}\nprintf 'edit\\n1\\n2\\n3\\n4\\n' > c.md"),
            );
            assert_waits_for(&w, "c.md");
            // An edit of what the merge left goes on.
            w.sh(r"printf 'edit\n1\n2\n3\nremote\n' > twin.ouro/c.md");
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(
                w.sh("git -C remote.git show main:c.md"),
                "edit\n1\n2\n3\nremote"
            );
        }
    }

    #[test]
    fn a_record_the_daemon_wrote_again_after_a_merge_finished_by_hand_does_not_stop_sync() {
        for finished in BY_HAND {
            let w = stopped_before(
                "arc/x.json",
                &format!("{finished}\nprintf 'daemon\\n1\\n2\\n3\\n4\\n' > arc/x.json"),
            );
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(
                w.sh("git -C remote.git show main:arc/x.json main:a.md"),
                "daemon\n1\n2\n3\n4\nremote"
            );
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
        }
    }

    /// A record both sides changed in the same place, with the remote's already staged. `old`,
    /// `remote` and `daemon` are `printf` formats.
    fn clashing_record(old: &str, remote: &str, daemon: &str) -> World {
        let w = World::new();
        w.sh(&format!(
            r"cd other && mkdir arc && printf '{old}' > arc/x
               git add -A && git commit -qm base && git push -q
               cd ../twin.ouro && git pull -q origin main
               cd ../other && printf '{remote}' > arc/x
               git commit -qam remote && git push -q
               cd ../twin.ouro && git fetch -q
               at=$(git rev-parse HEAD) to=$(git rev-parse origin/main)
               echo files $at $to $to > state/bundle-sync-interrupted
               git read-tree $to && printf '{daemon}' > arc/x",
        ));
        w
    }

    #[test]
    fn a_later_edit_that_is_not_utf_8_is_told_from_the_remotes() {
        let w = clashing_record(r"caf\351\n", r"caf\350\n", r"caf\352\n");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(
            w.sh("git -C remote.git show main:arc/x | od -An -to1 | tr -d ' '"),
            "143141146352012"
        );
    }

    #[test]
    fn a_binary_record_is_not_put_over_the_remotes() {
        let w = clashing_record(r"old\0", r"remote\0", r"daemon\0");
        let remote = w.sh("git -C remote.git rev-parse main");
        assert!(!w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
        let kept = w.sh("cd twin.ouro && { cat arc/x; git show HEAD:arc/x; } | tr -d '\\0'");
        assert!(kept.contains("daemon"), "{kept}");
    }

    /// A merge that stopped after `a.md`, a card save that committed, and what the daemon wrote.
    pub(super) fn stopped_partway(marker: &str) -> World {
        let w = World::new();
        w.sh(&format!(
            r#"cd other && mkdir arc && echo base > a.md && echo base > b.md && echo base > arc/x
               git add -A && git commit -qm base && git push -q
               cd ../twin.ouro && git pull -q origin main
               cd ../other && echo remote > a.md && echo remote > b.md && echo remote > c.md
               git add -A && git commit -qm remote && git push -q
               cd ../twin.ouro && git fetch -q
               at=$(git rev-parse HEAD) to=$(git rev-parse origin/main)
               echo {marker} > state/bundle-sync-interrupted
               echo remote > a.md && echo card > card.md && git add card.md
               git -c user.name=w -c user.email=w@x commit -qm card card.md
               echo daemon > arc/x"#
        ));
        w
    }

    #[test]
    fn a_merge_stopped_partway_is_finished_whichever_version_marked_it() {
        // In the last, git has dropped the merge.
        let dropped = format!("files $at {} $to", "1".repeat(40));
        for marker in ["files $at $to $to", "$at", &dropped] {
            let w = stopped_partway(marker);
            assert!(w.sync(), "{marker}: {:?}", w.line());
            assert_eq!(
                w.sh("cd remote.git && for f in a.md b.md c.md card.md arc/x; do git show main:$f; done"),
                "remote\nremote\nremote\ncard\ndaemon",
                "{marker}"
            );
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "", "{marker}");
        }
    }

    #[test]
    fn an_old_marker_from_before_the_last_fetch_still_stops_sync() {
        let w = stopped_partway("$at");
        w.sh("touch -t 202001010000 twin.ouro/state/bundle-sync-interrupted");
        assert!(!w.sync());
        assert!(w.line().1.contains(INTERRUPTED), "{:?}", w.line());
        assert_eq!(w.sh("cat twin.ouro/b.md"), "base");
    }

    const FINISHED: &str = "git checkout -q -- a.md
        git -c user.name=w -c user.email=w@x merge -q --no-edit origin/main";

    #[test]
    fn an_edit_made_after_the_merge_finished_is_kept_though_its_marker_stayed() {
        let w = stopped_partway("files $at $to $to");
        w.sh(&format!(
            "cd twin.ouro && {FINISHED}
             echo newer > b.md"
        ));
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(
            w.sh("git -C remote.git show main:a.md main:b.md"),
            "remote\nnewer"
        );
    }

    #[test]
    fn a_file_put_back_after_the_merge_finished_waits_for_somebody_to_say_so() {
        for staged in ["", "git add b.md"] {
            let w = stopped_partway("files $at $to $to");
            w.sh(&format!(
                "cd twin.ouro && {FINISHED}
                 echo base > b.md
                 {staged}"
            ));
            assert!(!w.sync());
            assert!(w.line().1.contains("`b.md`"), "{staged}: {:?}", w.line());
            assert_eq!(w.sh("cat twin.ouro/b.md"), "base", "{staged}");
            w.sh("rm twin.ouro/state/bundle-sync-interrupted");
            assert!(w.sync(), "{staged}: {:?}", w.line());
            assert_eq!(
                w.sh("git -C remote.git show main:a.md main:b.md"),
                "remote\nbase",
                "{staged}"
            );
        }
    }

    #[test]
    fn a_branch_only_pointed_at_the_remote_publishes_nothing_half_done() {
        let written = "echo remote > b.md; echo remote > c.md";
        for (file, reset) in [
            ("c.md", "git reset -q --soft origin/main".to_string()),
            (
                "c.md",
                "git reset -q --soft origin/main; git add a.md".into(),
            ),
            ("c.md", "git reset -q --mixed origin/main".into()),
            (
                "b.md",
                format!("{written}; rm b.md; git reset -q --mixed origin/main"),
            ),
            (
                "b.md",
                format!("{written}; printf rem > b.md; git reset -q --mixed origin/main"),
            ),
            // The remote moved on after the checkout that was cut short.
            (
                "b.md",
                format!(
                    "{written}; printf rem > b.md
                     (cd ../other; echo newer > b.md; git commit -qam newer; git push -q)
                     git fetch -q; git reset -q --mixed origin/main"
                ),
            ),
        ] {
            let w = stopped_partway("files $at $to $to");
            w.sh(&format!("cd twin.ouro; {reset}"));
            let remote = w.sh("git -C remote.git rev-parse main");
            assert!(!w.sync(), "{reset}");
            assert!(
                w.line().1.contains(&format!("`{file}`")),
                "{reset}: {:?}",
                w.line()
            );
            assert_eq!(w.sh("git -C remote.git rev-parse main"), remote, "{reset}");
        }
    }

    #[test]
    fn a_file_that_recovery_was_writing_when_it_was_cut_short_is_not_published() {
        let w = stopped_partway("files $at $to $to");
        // A tree an earlier try worked with, whose b.md is neither the remote's nor the branch's.
        w.sh("cd twin.ouro && echo remote > c.md && echo 'card and remote' > b.md && git add b.md
              echo \"$(cat state/bundle-sync-interrupted) $(git write-tree)\" > state/bundle-sync-interrupted
              printf 'card a' > b.md && git reset -q --mixed origin/main");
        let remote = w.sh("git -C remote.git rev-parse main");
        assert_eq!(w.sh("git -C twin.ouro rev-parse HEAD"), remote);
        assert!(!w.sync());
        assert!(w.line().1.contains("`b.md`"), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
    }

    #[test]
    fn a_binary_file_cut_short_is_not_published() {
        let w = World::new();
        w.sh(r"cd other && printf 'old\377' > a.bin && git add -A && git commit -qm base && git push -q
               cd ../twin.ouro && git pull -q origin main
               cd ../other && printf 'new\377\376\303\251end' > a.bin && git commit -qam remote && git push -q
               cd ../twin.ouro && git fetch -q
               at=$(git rev-parse HEAD) to=$(git rev-parse origin/main)
               echo files $at $to $to > state/bundle-sync-interrupted
               printf 'new\377\376\303' > a.bin && git reset -q --mixed origin/main");
        let remote = w.sh("git -C remote.git rev-parse main");
        assert_eq!(w.sh("git -C twin.ouro rev-parse HEAD"), remote);
        assert!(!w.sync());
        assert!(w.line().1.contains("`a.bin`"), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
    }

    #[test]
    fn a_remote_that_went_back_does_not_finish_a_hand_merge() {
        let w = stopped_partway("merge $to");
        w.sh("cd other && git reset -q --hard HEAD~1 && git push -qf && cd ../twin.ouro && git fetch -q");
        assert!(!w.sync());
        assert!(w.line().1.contains("git merge"), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git show main:a.md"), "base");
    }

    #[test]
    fn a_merge_somebody_finished_does_not_stop_sync() {
        let w = World::new();
        w.sh("echo daemon > twin.ouro/new.md
              cd other && echo remote > a.md && git add -A && git commit -qm remote && git push -q
              cd ../twin.ouro && git fetch -q && printf merge > state/bundle-sync-interrupted");
        assert!(!w.sync());
        assert!(w.line().1.contains("git merge"), "{:?}", w.line());
        w.sh("git -C twin.ouro merge -q origin/main");
        assert!(w.sync(), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git show main:new.md"), "daemon");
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
                "ls-files -s",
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
            waits_in("update-index -z --index-info", NOTHING, false, || {
                while_checking_out("desk.md")
            });
        }

        #[test]
        fn a_held_index_does_not_stop_recovery_of_the_files() {
            waits_in("read-tree -m -u", NOTHING, false, || {
                while_checking_out("desk.md")
            });
        }

        /// The remote changed `arc/both.json`, made `arc/new.json`, and changed two names only in
        /// case, which many disks can't tell apart. A card save lands while the
        /// merge replaces files, and another at each of the first `times` tries to recover.
        fn saved_during_recovery(times: u8) -> Option<World> {
            let action = format!(
                "test -e state/writer && test $(($(wc -l < state/tries))) -le {times} || exit 0\n{WRITER}"
            );
            if !with_git("update-index --refresh", &action) {
                return None;
            }
            let w = World::new();
            w.sh(
                r#"cd other && mkdir arc Notes && echo base > a.md && echo base > b.md
                    echo one > Notes/one.md && echo foo > Foo.md
                    echo '{"by":"base"}' > arc/both.json && echo '{"by":"base"}' > arc/here.json
                    git add -A && git commit -qm base && git push -q
                    cd ../twin.ouro && git pull -q origin main && echo local > diary.md
                    cd ../other && echo remote > a.md && echo remote > b.md
                    git mv Foo.md foo.md && git mv Notes tmp && git mv tmp notes
                    echo '{"by":"remote"}' > arc/both.json && echo '{"by":"remote"}' > arc/new.json
                    git add -A && git commit -qm remote && git push -q"#,
            );
            race_on_a(&w, "desk.md");
            Some(w)
        }

        #[test]
        fn a_second_save_during_recovery_syncs_in_the_same_pass() {
            let Some(w) = saved_during_recovery(1) else {
                return;
            };
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(
                w.sh("git -C remote.git show main:desk.md"),
                "writer\nwriter"
            );
            assert_eq!(w.sh("git -C remote.git show main:b.md"), "remote");
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "local");
            assert_eq!(
                w.sh("cat twin.ouro/foo.md twin.ouro/notes/one.md"),
                "foo\none"
            );
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
            assert!(!w.bundle().join(INTERRUPTED).exists());
        }

        #[test]
        fn saves_at_every_try_to_recover_sync_in_a_later_pass_beside_the_daemons_writes() {
            let Some(w) = saved_during_recovery(4) else {
                return;
            };
            assert!(!w.sync());
            assert!(w.bundle().join(INTERRUPTED).exists());
            for file in ["both", "here", "new"] {
                w.sh(&format!(
                    r#"echo '{{"by":"daemon"}}' > twin.ouro/arc/{file}.json"#
                ));
            }
            w.sh("echo edit > twin.ouro/note.md");
            assert!(w.sync(), "{:?}", w.line());
            for file in ["both", "here", "new"] {
                let pushed = w.sh(&format!("git -C remote.git show main:arc/{file}.json"));
                assert_eq!(pushed, r#"{"by":"daemon"}"#, "{file}");
            }
            assert_eq!(
                w.sh("git -C remote.git show main:desk.md"),
                "writer\nwriter\nwriter\nwriter\nwriter"
            );
            assert_eq!(w.sh("git -C remote.git show main:a.md"), "remote");
            assert_eq!(w.sh("git -C remote.git show main:diary.md"), "local");
            assert_eq!(w.sh("git -C remote.git show main:note.md"), "edit");
            w.sh("git -C remote.git merge-base --is-ancestor \"$(git -C other rev-parse HEAD)\" main");
            assert_eq!(w.sh("git -C twin.ouro status --porcelain"), "");
            assert!(!w.bundle().join(INTERRUPTED).exists());
        }

        #[test]
        fn a_file_recovery_cannot_account_for_stops_sync_until_someone_looks() {
            let Some(w) = saved_during_recovery(4) else {
                return;
            };
            assert!(!w.sync());
            let marker = || fs::read_to_string(w.bundle().join(INTERRUPTED)).unwrap();
            let remembered = marker();
            let remote = w.sh("git -C remote.git rev-parse main");
            for (file, text) in [("b.md", "remo"), ("arc/both.json", r#"{"by":"rem"#)] {
                let path = w.bundle().join(file);
                let whole = fs::read(&path).unwrap();
                fs::write(&path, text).unwrap();
                assert!(!w.sync());
                let said = w.line().1;
                assert!(said.contains(&format!("`{file}`")), "{said}");
                assert!(said.contains(INTERRUPTED), "{said}");
                assert_eq!(fs::read_to_string(&path).unwrap(), text);
                fs::write(&path, whole).unwrap();
            }
            // The first try after the last save adds that save and its merge, and later ones nothing.
            let ids = |text: &str| text.split_whitespace().count();
            assert_eq!(ids(&marker()), ids(&remembered) + 2);
            assert_eq!(w.sh("git -C remote.git rev-parse main"), remote);
            assert!(w.sync(), "{:?}", w.line());
            assert_eq!(w.sh("git -C remote.git show main:b.md"), "remote");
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

        // Said while something else is wrong, too.
        let mut report = last(&w.bundle());
        report["kept"] = json!(true);
        report["problem"] = json!("no network");
        let (ok, said, _) = says(&report);
        assert!(!ok && said.contains("no network") && said.contains("bundle-sync-kept"));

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
            let said = ouro_daemon::heart::git::run_until(c, None, LONG, &stop);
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
