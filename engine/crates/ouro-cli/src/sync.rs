//! Bundle sync: the running daemon keeps the bundle's git remote level with the bundle, for an
//! agent whose `agent.json` has `sync.enabled`. Every quarter of an hour it commits what changed,
//! takes in what the remote has, and pushes. It never forces a push, and a conflict changes no file:
//! it is reported and waits for the agent. It pushes nothing under `state/`, and stops with an
//! error when the bundle's `.gitignore` doesn't keep that folder out.
//!
//! What happened last is in `state/bundle-sync.json`, which `ouro-v2 doctor` reads.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, thread};

use ouro_core::{Clock, SystemClock};
use serde_json::{Value, json};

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
/// Without a finished try for this long, sync has stopped.
const STALE_MS: u64 = 60 * 60 * 1000;
/// An empty `index.lock` this old was left by a git that died: no step here takes so long.
const DEAD_LOCK: Duration = Duration::from_secs(30 * 60);

/// Where the files a merge is replacing have their second names meanwhile.
const HOLD: &str = "state/bundle-sync-hold";

struct Settings {
    agent: String,
    remote: String,
    branch: String,
}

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

/// Runs `command` for at most `limit`, ended early once `stop` is set, and returns its stdout or
/// what went wrong. The command is asked to end before it is killed, so git can tidy up.
fn run_until(
    mut command: Command,
    stdin: Option<&str>,
    limit: Duration,
    stop: &AtomicBool,
) -> Result<String, String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let io = |e: std::io::Error| format!("{name}: {e}");
    let (mut out, mut err) = (
        tempfile::tempfile().map_err(io)?,
        tempfile::tempfile().map_err(io)?,
    );
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(out.try_clone().map_err(io)?)
        .stderr(err.try_clone().map_err(io)?);
    let mut child = command.spawn().map_err(io)?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let _ = pipe.write_all(text.as_bytes());
    }
    let started = Instant::now();
    let status = loop {
        match child.try_wait().map_err(io)? {
            Some(status) => break status,
            None if started.elapsed() > limit || stop.load(Ordering::SeqCst) => {
                let _ = Command::new("kill").arg(child.id().to_string()).status();
                let asked = Instant::now();
                while asked.elapsed() < Duration::from_secs(5)
                    && child.try_wait().map_err(io)?.is_none()
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(if stop.load(Ordering::SeqCst) {
                    format!("{name}: stopped")
                } else {
                    format!("{name}: no answer in {} s", limit.as_secs())
                });
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let read = |file: &mut fs::File| {
        let mut bytes = Vec::new();
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    };
    if status.success() {
        return Ok(read(&mut out));
    }
    let said = read(&mut err);
    let said = said.trim();
    Err(format!(
        "{name}: {}",
        if said.is_empty() {
            status.to_string()
        } else {
            said.into()
        }
    ))
}

/// `git` in the bundle, whatever repository the process that started this one was working in.
fn git_in(root: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(root);
    // The bundle's own hooks guard the agent's commits, not these. Tidying up can take minutes,
    // so only a step that has them asks for it.
    c.args(["-c", "core.hooksPath=/dev/null"]);
    c.args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"]);
    // What `git rev-parse --local-env-vars` lists: they name another repository.
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_GRAFT_FILE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "GIT_REPLACE_REF_BASE",
        "GIT_SHALLOW_FILE",
        "GIT_WORK_TREE",
    ] {
        c.env_remove(name);
    }
    c.env("GIT_TERMINAL_PROMPT", "0");
    c
}

struct Repo<'a> {
    root: &'a Path,
    to: &'a Settings,
    stopped: &'a AtomicBool,
    email: Option<String>,
}

impl Repo<'_> {
    fn run(
        &self,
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
        ] {
            c.args(["-c", set]);
        }
        c.arg("-c").arg(format!("user.name={}", self.to.agent));
        if let Some(email) = &self.email {
            c.arg("-c").arg(format!("user.email={email}"));
        }
        c.args(args);
        run_until(c, stdin, limit, stop)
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
        if !self.git(&["ls-files", "--", "state"])?.is_empty() {
            return Err("git tracks files under state/, which must stay on this machine. In the bundle, run `git rm -r --cached state` and commit".into());
        }
        Ok(())
    }

    /// Commits what changed. Returns what it left out, each with why.
    fn commit(&self) -> Result<Vec<String>, String> {
        let big = |bytes: u64| bytes > FILE_LIMIT;
        let mut left_out = Vec::new();
        let mut add = vec!["add".to_string(), "-A".into(), "--".into(), ".".into()];
        for path in self.list(&["ls-files", "-z", "-m", "-o", "--exclude-standard"])? {
            // Listed as a folder: a git repository of its own, of which git would keep a link.
            let nested = path.ends_with('/');
            if nested || fs::metadata(self.root.join(&path)).is_ok_and(|m| big(m.len())) {
                add.push(format!(":(exclude,literal){}", path.trim_end_matches('/')));
                left_out.push(why_out(&path, nested));
            }
        }
        self.ready()?;
        self.whole(&add.iter().map(String::as_str).collect::<Vec<_>>())?;

        // What is staged now is what counts: a file can grow, or have been staged before.
        let raw = self.list(&[
            "diff",
            "--cached",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--no-ext-diff",
        ])?;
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
        let mut unstage = vec!["--literal-pathspecs", "reset", "--quiet", "--"];
        for ((mode, _, path), size) in staged.iter().zip(sizes.lines()) {
            let nested = *mode == "160000";
            if nested || size.parse().is_ok_and(big) {
                unstage.push(path);
                let said = why_out(path, nested);
                if !left_out.contains(&said) {
                    left_out.push(said);
                }
            }
        }
        let unstaged = unstage.len() - 4;
        if unstaged > 0 {
            self.git(&unstage)?;
        }
        if staged.len() > unstaged {
            self.ready()?;
            let message = format!("{} sync: update", self.to.agent);
            self.git(&["commit", "--quiet", "-m", &message])?;
        }
        Ok(left_out)
    }

    /// Takes in what the remote has and this bundle hasn't. The merge is made beside the files
    /// and only then moved to, so a conflict changes none of them.
    fn merge(&self, ours: &str, theirs: &str) -> Result<(), String> {
        if !self.git(&["ls-tree", theirs, "--", "state"])?.is_empty() {
            return Err("the remote has files under state/, which would replace this machine's own. Remove them there first".into());
        }
        self.ready()?;
        let to = if self.count(&format!("{theirs}..{ours}"))? == 0 {
            theirs.to_string()
        } else {
            let tree = self
                .git(&["merge-tree", "--write-tree", "--name-only", ours, theirs])
                .map_err(|why| {
                    // Exit 1 is git's own word for a conflict; anything else is said as it is.
                    // Windows calls it a code, and everyone else a status.
                    if !["exit status: 1", "exit code: 1"].iter().any(|e| why.ends_with(e)) {
                        return why;
                    }
                    let (remote, branch) = (&self.to.remote, &self.to.branch);
                    format!(
                        "the bundle and its remote changed the same lines. In the bundle, run `git merge {remote}/{branch}`, settle the conflicts and commit"
                    )
                })?;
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
        let changing = self.list(&[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--diff-filter=a",
            ours,
            &to,
        ])?;
        self.hold(&changing);
        let merged = self.whole(&[
            "merge",
            "--quiet",
            "--ff-only",
            "--no-overwrite-ignore",
            &to,
        ]);
        // If this can't be told now, the next try does it.
        let _ = self.settle_held();
        merged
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
                let same = fs::read(&held).ok() == fs::read(self.root.join(file)).ok();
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

/// One try, and `again` more if another copy pushes first. Returns what it pushed, `null` when the
/// remote was level already.
fn cycle(root: &Path, to: &Settings, stopped: &AtomicBool, again: u8) -> Result<Value, String> {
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
    };
    // A work remote may refuse a commit under an address it doesn't know. With none set for this
    // repository, one the remote already took is right: this agent's, or else the last.
    let theirs = format!("refs/remotes/{remote}/{branch}");
    let mine = format!("--author=^{} <", to.agent);
    let known: [&[&str]; 3] = [
        &["config", "--local", "--get", "user.email"],
        &["log", "-1", "--format=%ae", &mine, &theirs, "--"],
        &["log", "-1", "--format=%ae", &theirs, "--"],
    ];
    repo.email = known
        .iter()
        .find_map(|args| repo.git(args).ok().filter(|email| !email.trim().is_empty()))
        .or_else(|| Some(format!("{}@ouro.local", to.agent)));
    clear_dead_lock(root);
    repo.settle_held()?;
    repo.ready()?;
    let left_out = repo.commit()?;

    let head = format!("refs/heads/{branch}");
    if repo.long(&["ls-remote", remote, &head])?.is_empty() {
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
    let behind = format!("{head}..{theirs}");
    if repo.count(&behind)? > 0 {
        let ours = repo.git(&["rev-parse", &head])?;
        repo.merge(&ours, &repo.git(&["rev-parse", &theirs])?)?;
    }

    let mut pushed = Value::Null;
    let commit = repo.git(&["rev-parse", &head])?;
    let ahead = format!("{theirs}..{commit}");
    let commits = repo.count(&ahead)?;
    if commits > 0 {
        // Every commit, on merged branches too, but not one that only takes such a file away.
        if !repo
            .git(&[
                "log",
                "--format=%H",
                "--full-history",
                "-m",
                "--diff-filter=d",
                &ahead,
                "--",
                "state",
            ])?
            .is_empty()
        {
            return Err("a commit that isn't on the remote yet has files under state/, which must stay on this machine. Take them out of that commit".into());
        }
        let bytes = repo
            .long(&["rev-list", "--objects", "--disk-usage", &ahead])?
            .parse::<u64>()
            .unwrap_or(0);
        let fetched = repo.git(&["rev-parse", &theirs])?;
        if let Err(why) = repo.long(&["push", "--quiet", remote, &format!("{commit}:{head}")]) {
            // The other copy's push may still be landing.
            thread::sleep(Duration::from_secs(1));
            let moved = repo
                .long(&["ls-remote", remote, &head])
                .is_ok_and(|now| !now.starts_with(&fetched));
            if moved && again > 0 {
                return cycle(root, to, stopped, again - 1);
            }
            return Err(why);
        }
        pushed = json!({"commit": commit, "commits": commits, "bytes": bytes, "at_ms": SystemClock.now_ms()});
    }
    let sizes = repo.git(&["count-objects", "-v"])?;
    let kib: u64 = sizes
        .lines()
        .filter_map(|l| l.split_once(": "))
        .filter(|(k, _)| matches!(*k, "size" | "size-pack"))
        .filter_map(|(_, v)| v.parse::<u64>().ok())
        .sum();
    Ok(json!({"pushed": pushed, "repo_bytes": kib * 1024, "left_out": left_out}))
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
    let done = cycle(root, to, stopped, 3);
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
    now["at_ms"] = json!(SystemClock.now_ms());
    let pending = record_path(root).with_extension("json.new");
    if let Err(e) = fs::write(&pending, format!("{now:#}\n"))
        .and_then(|()| fs::rename(&pending, record_path(root)))
    {
        eprintln!("bundle sync: could not record what happened: {e}");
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
    let age = last["at_ms"].as_u64().map(|at| now_ms.saturating_sub(at));
    if age.is_none_or(|age| age > STALE_MS) {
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
    let mut said = match pushed["commit"].as_str() {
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
            "add them to the bundle's `.gitignore`, or make them small enough and part of the bundle".to_string()
        });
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

    struct World {
        dir: tempfile::TempDir,
    }

    impl World {
        /// A bundle with a remote that has its first commit, and another clone of that remote.
        fn new() -> Self {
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

        fn bundle(&self) -> PathBuf {
            self.dir.path().join("twin.ouro")
        }

        /// What the script prints, with plain line endings: git on Windows writes files with its
        /// own, and these tests leave that as it is.
        fn sh(&self, script: &str) -> String {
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

        fn sync(&self) -> bool {
            let to = settings(&self.bundle()).unwrap();
            sync(&self.bundle(), &to, &AtomicBool::new(false))
        }

        fn line(&self) -> (bool, String, Option<String>) {
            says(&report(&self.bundle(), SystemClock.now_ms()).unwrap())
        }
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
            !ok && said.contains("same lines") && fix.is_some(),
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
            let there = w.sh("git -C remote.git rev-parse main");
            w.sh(&format!("cd twin.ouro && {setup}"));
            assert!(!w.sync());
            assert!(w.line().1.contains(why), "{}", w.line().1);
            assert_eq!(w.sh("git -C remote.git rev-parse main"), there);
        }
        // Nor by way of a branch that was merged, whose own commits are pushed with it.
        let w = World::new();
        let id = "export GIT_AUTHOR_NAME=o GIT_AUTHOR_EMAIL=o@x GIT_COMMITTER_NAME=o GIT_COMMITTER_EMAIL=o@x";
        w.sh(&format!(
            "cd twin.ouro && {id} && git checkout -qb side && echo secret > state/ouro.db && git add -f state && git commit -qm oops
             git rm -rq --cached state && git commit -qm gone && git checkout -q main && git merge -q --no-ff -m m side"
        ));
        assert!(!w.sync());
        assert!(w.line().1.contains("isn't on the remote"), "{}", w.line().1);
        // A remote that has such a file already is cleaned as doctor says, and sync goes on.
        let w = World::new();
        w.sh(&format!(
            "cd twin.ouro && {id} && echo old > state/x && git add -f state && git commit -qm old && git push -q origin main"
        ));
        assert!(!w.sync());
        w.sh(&format!(
            "cd twin.ouro && {id} && git rm -rq --cached state && git commit -qm clean"
        ));
        assert!(w.sync(), "{}", w.line().1);
        // Nor does the remote's own state/ replace the live one.
        let w = World::new();
        w.sh("echo live > twin.ouro/state/ouro.db
              cd other && mkdir state && echo old > state/ouro.db && git add -f state && git commit -qm state && git push -q");
        assert!(!w.sync());
        assert_eq!(w.sh("cat twin.ouro/state/ouro.db"), "live");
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
        assert_eq!(w.sh("git -C remote.git for-each-ref"), "");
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
        let later = SystemClock.now_ms() + STALE_MS + 1;
        assert!(!says(&report(&w.bundle(), later).unwrap()).0);
        fs::write(w.bundle().join("agent.json"), "{}").unwrap();
        assert!(report(&w.bundle(), later).is_none());
    }
}
