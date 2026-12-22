//! One agent, several machines, one at a time: the lease that says which one runs it.
//!
//! The machines are `presence.machines` in `agent.json` ([`ouro_mind::lease::Roster`]). The lease
//! is one ref on the bundle's git remote, [`REF`], moved only by compare-and-swap
//! (`git push --force-with-lease`), so two machines can never both win it. `ouro-v2 up
//! --foreground` asks for it before it opens the bundle: the holder goes on to run the agent, and
//! every other machine waits inside `up` as a standby. A standby has no daemon, so its senses have
//! nothing to connect to, no habit runs there and nothing writes its copy.
//!
//! - **Sync.** A standby pulls from the holder over ssh every third of `takeoverSeconds`: a
//!   checked backup of the live database, then the rest of the bundle with rsync.
//! - **Takeover.** When the holder has been silent for `takeoverSeconds`, a standby with a copy
//!   takes the lease, if the agent's model can start there. Silent means both that its daemon did
//!   not answer and that the ref has not moved: a holder some standby has stopped pulling from
//!   moves the ref itself, so a standby that can't reach it, or can't copy, leaves it alone.
//! - **One last pull.** A new holder first waits for the old one to stop and pulls its final
//!   state. When the old machine can't be reached it goes on with the copy it has.
//! - **Serving.** The last step before the agent starts is one more swap that marks the lease
//!   served. A machine that lost the lease while it was copying fails there.
//! - **Handback.** A machine nearer the top of the list takes the agent back once it has stayed
//!   in sync for `handbackSeconds`.
//!
//! A holder that can reach neither the git remote nor any standby keeps running, so an outage at
//! the git host does not take the agent down. If a standby takes over meanwhile, the old holder
//! stops at its first look at the ref, and the database it had is kept in `state/superseded/`.

use crate::ax::{
    AxErrorShape, AxRef, EXIT_ERROR, OutcomeBuilder, Postcondition, TOOL_NAME, error_line,
    next_step,
};
use crate::{
    COMMANDS, ExecResult, Parsed, Usage, arg, flag, has, model_for, parse_lane, user_home_dir,
};
use ouro_arc::{bundle_db_path, format_iso8601_utc};
use ouro_core::turn::read_local_machine_id;
use ouro_core::{Clock, OsRng, SystemClock, random_hex};
use ouro_daemon::Daemon;
use ouro_mind::lease::{Machine, Role, Roster};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const REF: &str = "refs/ouro/lease";
const SSH: [&str; 6] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=10",
];
const SHORT: Duration = Duration::from_secs(60);
const LONG: Duration = Duration::from_secs(15 * 60);
/// How long a new holder waits for the old one to finish its turns and stop.
const DRAIN: Duration = Duration::from_secs(180);
/// How long the old holder lets its turns run before it stops.
const FINISH: Duration = Duration::from_secs(120);
/// The same after the holder was silent, when the new one waits for it only briefly.
const FINISH_SILENT: Duration = Duration::from_secs(15);
/// How long a new holder tries to copy the last state from a machine that answers.
const COPY: Duration = Duration::from_secs(10 * 60);
/// Succeeds while the pid the daemon wrote is still this agent's process, and leaves it in `$P`.
/// Run again, it checks that same `$P`: a daemon that stops removes the file the pid comes from.
const HOLDER_PID: &str = r#"P=${P:-$(sed -n 's/.*"pid": *\([0-9][0-9]*\).*/\1/p' "$B/state/daemon.json" 2>/dev/null | head -1)}; [ -n "$P" ] && ps -ww -p "$P" -o command= | grep "up --foreground" | grep -qE "[ /]$(basename "$B" .ouro)(\.ouro/?)?( |$)""#;
/// What stays on its own machine: the live database (sent as a checked backup instead), sockets,
/// this machine's role, its logs, its processes and the copies it keeps.
const LOCAL: [&str; 12] = [
    // First: `keep_own` keeps this one.
    "/state/ouro.db*",
    "/state/replica.db*",
    "/state/lease.json*",
    "/state/pulled",
    "/state/superseded",
    "/state/backups",
    "/state/quarantine",
    "/state/daemon.json",
    "/state/daemon/logs",
    "/state/sense.sock",
    "/state/jobs",
    "/.git/index.lock",
];

/// Runs `command` for at most `limit` and returns its stdout, or what went wrong.
fn run(command: Command, stdin: Option<&str>, limit: Duration) -> Result<String, String> {
    run_until(command, stdin, limit, &AtomicBool::new(false))
}

/// [`run`], ended early once `stop` is set. The command is asked to end before it is killed, so
/// git can take its locks away.
pub(crate) fn run_until(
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
pub(crate) fn git_in(root: &Path) -> Command {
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

fn git(root: &Path, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    let mut c = git_in(root);
    c.args(["-c", "user.name=ouro", "-c", "user.email=ouro@localhost"]);
    c.args(args);
    run(c, stdin, SHORT).map(|s| s.trim().to_string())
}

fn on(ssh: &str, script: &str, stdin: Option<&str>, limit: Duration) -> Result<String, String> {
    let mut c = Command::new("ssh");
    c.args(SSH).arg(ssh).arg(script);
    run(c, stdin, limit)
}

fn rsync(from: String, to: &Path, more: &[String]) -> Result<(), String> {
    let mut c = Command::new("rsync");
    c.arg("-a").arg("-e").arg(format!("ssh {}", SSH.join(" ")));
    c.args(more).arg(from).arg(to);
    match run(c, None, LONG) {
        // A file the agent removed while it was being copied; the next pull settles it.
        Err(why) if !why.lines().all(gone) => Err(why),
        _ => Ok(()),
    }
}

/// Whether a line rsync printed only says that a file is no longer there.
fn gone(line: &str) -> bool {
    line.contains("vanished") || line.contains("No such file or directory")
}

fn now_ms() -> u64 {
    SystemClock.now_ms()
}

/// The lease as it stands on the git remote.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lease {
    /// The commit the ref names. It changes at every handover and every beat.
    oid: String,
    /// Counts handovers.
    epoch: u64,
    machine: String,
    /// Whether `machine` has started the agent under this handover.
    served: bool,
    /// The machine that served last before this handover: it has the newest state until then.
    from: Option<String>,
    /// The machine before was silent, so nobody could wait for it.
    silent: bool,
    at_ms: u64,
    why: String,
}

fn read_lease(root: &Path) -> Result<Option<Lease>, String> {
    let listed = git(root, &["ls-remote", "origin", REF], None)?;
    let Some(oid) = listed.split_whitespace().next() else {
        return Ok(None);
    };
    let show = ["show", "-s", "--format=%B", oid];
    let body = match git(root, &show, None) {
        Ok(body) => body,
        Err(_) => {
            git(
                root,
                &["fetch", "-q", "--no-write-fetch-head", "origin", REF],
                None,
            )?;
            git(root, &show, None)?
        }
    };
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("{REF} is not a lease: {e}"))?;
    let machine = v["machine"]
        .as_str()
        .ok_or_else(|| format!("{REF} names no machine"))?;
    Ok(Some(Lease {
        oid: oid.into(),
        epoch: v["epoch"].as_u64().unwrap_or(0),
        machine: machine.into(),
        served: v["served"] == json!(true),
        from: v["from"].as_str().map(str::to_string),
        silent: v["silent"] == json!(true),
        at_ms: v["at_ms"].as_u64().unwrap_or(0),
        why: v["why"].as_str().unwrap_or_default().into(),
    }))
}

/// Puts `next` in place of `seen`. Fails, changing nothing, when the ref has moved since.
fn swap(root: &Path, seen: Option<&Lease>, next: &Lease) -> Result<(), String> {
    let body = json!({
        "epoch": next.epoch, "machine": next.machine, "served": next.served,
        "from": next.from, "silent": next.silent, "at_ms": next.at_ms, "why": next.why, "beat_ms": now_ms(),
    });
    let tree = git(root, &["mktree"], Some(""))?;
    let commit = git(root, &["commit-tree", &tree, "-m", &body.to_string()], None)?;
    let expected = format!("--force-with-lease={REF}:{}", seen.map_or("", |l| &l.oid));
    git(
        root,
        &[
            "push",
            "-q",
            &expected,
            "origin",
            &format!("{commit}:{REF}"),
        ],
        None,
    )
    .map(drop)
}

/// Hands the lease to `to`.
fn hand_over(
    root: &Path,
    seen: Option<&Lease>,
    to: &Machine,
    why: &str,
    silent: bool,
) -> Result<(), String> {
    // A planned move only needs the same handover: the holder may have beaten since. A takeover
    // needs the very commit it saw, so one beat from the holder stops it.
    let fresh = match seen {
        Some(seen) if !silent => {
            read_lease(root)?.filter(|l| l.epoch == seen.epoch && l.machine == seen.machine)
        }
        _ => None,
    };
    let seen = fresh.as_ref().or(seen);
    let newest = seen.and_then(|l| {
        if l.served {
            Some(l.machine.clone())
        } else {
            l.from.clone()
        }
    });
    swap(
        root,
        seen,
        &Lease {
            oid: String::new(),
            epoch: seen.map_or(1, |l| l.epoch + 1),
            machine: to.id.clone(),
            served: false,
            from: newest.filter(|m| *m != to.id),
            silent,
            at_ms: now_ms(),
            why: why.into(),
        },
    )
}

struct Here {
    root: PathBuf,
    roster: Roster,
    /// This machine's place in the roster.
    at: usize,
    /// Every machine a roster here has listed, the newest entry of each. A holder that was just
    /// taken off the roster is still pulled from, until a listed machine has taken over.
    known: Vec<Machine>,
}

impl Here {
    /// `None` when the agent runs on one machine.
    fn open(root: &Path) -> Result<Option<Self>, String> {
        let Some(roster) = Roster::read(root)? else {
            return Ok(None);
        };
        let id = read_local_machine_id().unwrap_or_default();
        let at = roster.position(&id).ok_or_else(|| {
            "this machine is not one of the agent's presence.machines".to_string()
        })?;
        let mut known = Role::read(root).known;
        known.retain(|k| roster.position(&k.id).is_none());
        known.extend(roster.machines.iter().cloned());
        Ok(Some(Self {
            root: root.to_path_buf(),
            roster,
            at,
            known,
        }))
    }

    fn me(&self) -> &Machine {
        &self.roster.machines[self.at]
    }

    fn machine(&self, id: &str) -> Option<&Machine> {
        self.known.iter().find(|m| m.id == id || m.name == id)
    }

    /// The machine's name, or its id when the roster no longer has it.
    fn name<'a>(&'a self, id: &'a str) -> &'a str {
        self.machine(id).map_or(id, |m| &m.name)
    }

    fn others(&self) -> impl Iterator<Item = &Machine> {
        let me = self.at;
        self.roster
            .machines
            .iter()
            .enumerate()
            .filter(move |(i, _)| *i != me)
            .map(|(_, m)| m)
    }

    fn tick(&self, share: u64) -> Duration {
        Duration::from_millis((self.roster.takeover_seconds * 1000 / share).max(200))
    }

    /// Changes this machine's role file.
    fn note(&self, runs_on: &str, change: impl FnOnce(&mut Role)) -> Result<(), String> {
        let mut role = Role {
            machine: self.me().name.clone(),
            runs_on: runs_on.into(),
            home: self.roster.machines[0].name.clone(),
            cannot: self.me().cannot.clone(),
            known: self.known.clone(),
            ..Role::read(&self.root)
        };
        change(&mut role);
        write_role(&self.root, &role)
    }

    /// Takes the lease for this machine, once `can_start` says the agent would run here.
    fn take(
        &self,
        seen: &Lease,
        why: &str,
        silent: bool,
        can_start: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        can_start().map_err(|e| format!("this machine would take over, but {e}"))?;
        // Written before the swap: after a power cut during a git outage, the old holder reads
        // here that the lease may have moved on.
        self.note(self.name(&seen.machine), |r| r.saw = seen.epoch + 1)?;
        hand_over(&self.root, Some(seen), self.me(), why, silent)
    }

    /// Marks the lease served and records it here. Fails when the lease moved on meanwhile.
    fn serve(&self, epoch: u64) -> Result<(), String> {
        let now = read_lease(&self.root)?
            .filter(|l| l.machine == self.me().id && l.epoch == epoch)
            .ok_or("another machine took the lease")?;
        // Starting again under the same handover leaves the ref as it is: a daemon that keeps
        // failing to start must look silent.
        if !now.served {
            swap(
                &self.root,
                Some(&now),
                &Lease {
                    served: true,
                    ..now.clone()
                },
            )?;
        }
        self.note(&self.me().name, |r| {
            r.holder = true;
            r.served = epoch;
            r.saw = epoch;
            r.synced_at_ms = 0;
            r.problem = None;
        })
    }

    /// Runs `work` while beating the lease, so no other standby takes this machine for silent.
    fn beating<T>(&self, epoch: u64, work: impl FnOnce() -> T) -> T {
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut last = Instant::now();
                while !done.load(Ordering::SeqCst) {
                    if last.elapsed() > self.tick(6) {
                        if let Ok(Some(now)) = read_lease(&self.root)
                            && now.machine == self.me().id
                            && now.epoch == epoch
                        {
                            let _ = swap(&self.root, Some(&now), &now);
                        }
                        last = Instant::now();
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            let result = work();
            done.store(true, Ordering::SeqCst);
            result
        })
    }

    /// A machine's role and how many seconds ago its copy was level, by its own clock.
    fn role_of(&self, m: &Machine) -> Result<(Role, Option<u64>), String> {
        let (role, now) = if m.id == self.me().id {
            (Role::read(&self.root), now_ms() / 1000)
        } else {
            let said = self.ask(m, "cat \"$B/state/lease.json\" && echo && date +%s", SHORT)?;
            let (role, now) = said
                .trim()
                .rsplit_once('\n')
                .ok_or("it has no state/lease.json")?;
            (
                serde_json::from_str::<Role>(role).map_err(|e| format!("state/lease.json: {e}"))?,
                now.trim()
                    .parse()
                    .map_err(|_| "it did not say its time".to_string())?,
            )
        };
        let level = (role.synced_at_ms > 0).then(|| now.saturating_sub(role.synced_at_ms / 1000));
        Ok((role, level))
    }

    /// When `machine` last pulled this machine's state, for the holder.
    fn pulled_ago(&self, machine: &Machine) -> Option<Duration> {
        let mark = self.root.join("state/pulled").join(&machine.id);
        fs::metadata(mark).ok()?.modified().ok()?.elapsed().ok()
    }

    /// Runs a script on `m` with `$B` its bundle and `$O` its `ouro-v2`.
    fn ask(&self, m: &Machine, script: &str, limit: Duration) -> Result<String, String> {
        on(
            &m.ssh,
            &format!("B={}; O={}; {script}", m.bundle, m.ouro),
            None,
            limit,
        )
    }
}

/// Why a pull did not happen.
enum Pull {
    /// The other machine did not answer.
    Silent(String),
    /// Its daemon is in the other state: down for a routine pull, up for a last one.
    Not(&'static str),
    /// It answered, and the copy failed.
    Copy(String),
}

impl std::fmt::Display for Pull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Not(what) => write!(f, "its daemon is {what}"),
            Self::Silent(why) | Self::Copy(why) => f.write_str(why),
        }
    }
}

/// Makes this machine's copy level with `from`: a routine pull from a running holder, or with
/// `last` the final one, once its daemon has stopped.
fn pull(here: &Here, from: &Machine, last: bool) -> Result<(), Pull> {
    let data = |text: &str| -> Result<Value, String> {
        let v: Value = serde_json::from_str(text.trim())
            .map_err(|_| format!("{} answered without JSON", from.name))?;
        Ok(v["data"].clone())
    };
    // One that hangs doesn't answer, but its process may still write and speak.
    if last
        && here
            .ask(from, &format!("{HOLDER_PID} && echo up || true"), SHORT)
            .map_err(Pull::Silent)?
            .contains("up")
    {
        return Err(Pull::Not("still running"));
    }
    let status = here
        .ask(from, "\"$O\" status --bundle \"$B\" --json", SHORT)
        .and_then(|t| data(&t))
        .map_err(Pull::Silent)?;
    let up = status["daemon_running"] == json!(true);
    if up == last {
        return Err(Pull::Not(if up { "still running" } else { "not running" }));
    }
    let copy = || -> Result<(), String> {
        let root = &here.root;
        // What this machine wrote as the holder and may never have sent is kept, not overwritten.
        let role = Role::read(root);
        let superseded = root.join("state/superseded");
        if role.synced_at_ms == 0 && role.served > 0 {
            keep_own(root, &superseded.join(format!("{:06}", role.served)))
                .map_err(|e| format!("can't keep this machine's own state: {e}"))?;
            keep_newest(&superseded, 3);
        }
        let backup = "rm -f \"$B/state/replica.db\" && \"$O\" backup --bundle \"$B\" --out \"$B/state/replica.db\" --json";
        let receipt = data(&here.ask(from, backup, LONG)?)?;
        let mut more = vec!["--delete".to_string()];
        more.extend(LOCAL.iter().map(|path| format!("--exclude={path}")));
        rsync(format!("{}:{}/", from.ssh, from.bundle), root, &more)?;
        // A commit made during that copy can bring its ref without its objects.
        let objects = root.join(".git/objects");
        if objects.exists() {
            rsync(
                format!("{}:{}/.git/objects/", from.ssh, from.bundle),
                &objects,
                &[],
            )?;
        }
        if receipt["db_present"] == json!(true) {
            let copy = root.join("state/replica.db");
            rsync(
                format!("{}:{}/state/replica.db", from.ssh, from.bundle),
                &copy,
                &[],
            )?;
            replace_database(root, &copy, receipt["sha256"].as_str().unwrap_or_default())?;
        }
        here.note(&from.name, |r| {
            r.synced_at_ms = now_ms();
            r.problem = None;
        })?;
        // Tells the holder that this machine is level, so it need not beat for it.
        let mark = format!(
            "mkdir -p \"$B/state/pulled\" && touch \"$B/state/pulled/{}\"",
            here.me().id
        );
        here.ask(from, &mark, SHORT).map(drop)
    };
    copy().map_err(Pull::Copy)
}

/// Copies what this machine wrote as the holder to `keep`: the bundle and its database, without
/// the rest of [`LOCAL`]. Does nothing when `keep` is there already. `fs::copy` clones on APFS, so this takes little time or space there.
fn keep_own(root: &Path, keep: &Path) -> std::io::Result<()> {
    if keep.exists() {
        return Ok(());
    }
    let partial = keep.with_extension("partial");
    if partial.exists() {
        fs::remove_dir_all(&partial)?;
    }
    let skip = |rel: &str| {
        LOCAL.iter().skip(1).any(|l| match l.strip_suffix('*') {
            Some(start) => rel.starts_with(start),
            None => rel == *l,
        })
    };
    let mut folders = vec![String::new()];
    while let Some(folder) = folders.pop() {
        fs::create_dir_all(partial.join(folder.trim_start_matches('/')))?;
        for entry in fs::read_dir(root.join(folder.trim_start_matches('/')))? {
            let entry = entry?;
            let rel = format!("{folder}/{}", entry.file_name().to_string_lossy());
            let kind = entry.file_type()?;
            if skip(&rel) {
                continue;
            } else if kind.is_dir() {
                folders.push(rel);
            } else if kind.is_file() {
                match fs::copy(entry.path(), partial.join(rel.trim_start_matches('/'))) {
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                        say(&format!("could not keep {rel}: {e}"));
                    }
                    copied => drop(copied?),
                }
            }
        }
    }
    fs::rename(partial, keep)
}

/// Leaves the `count` folders in `dir` whose names sort last.
fn keep_newest(dir: &Path, count: usize) {
    let mut all: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|f| f.path())
        .collect();
    all.sort();
    for old in all.iter().rev().skip(count) {
        let _ = fs::remove_dir_all(old);
    }
}

fn write_role(root: &Path, role: &Role) -> Result<(), String> {
    role.write(root)
        .map_err(|e| format!("cannot write state/lease.json: {e}"))
}

/// Puts the checked `copy` in place of `state/ouro.db`. No daemon runs here, so nothing has it
/// open.
fn replace_database(root: &Path, copy: &Path, sha256: &str) -> Result<(), String> {
    let put = || -> std::io::Result<()> {
        let mut hasher = Sha256::new();
        std::io::copy(&mut fs::File::open(copy)?, &mut hasher)?;
        let found: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if found != sha256 {
            return Err(std::io::Error::other(
                "the copy does not match the holder's SHA-256",
            ));
        }
        let live = bundle_db_path(root);
        let beside = |suffix: &str| PathBuf::from(format!("{}{suffix}", live.display()));
        let incoming = beside(".incoming");
        fs::copy(copy, &incoming)?;
        for suffix in ["-wal", "-shm"] {
            if beside(suffix).exists() {
                fs::remove_file(beside(suffix))?;
            }
        }
        fs::rename(incoming, live)
    };
    put().map_err(|e| format!("could not take in the holder's database: {e}"))
}

/// The new holder's last pull from `from`. An error means the lease is gone.
fn take_in(here: &Here, lease: &Lease, from: &Machine) -> Result<(), String> {
    let epoch = lease.epoch;
    let started = Instant::now();
    // As long as an old holder that is only cut off from here needs to look at the ref and stop.
    let look = here.tick(6);
    let stopped = look
        + if lease.silent {
            FINISH_SILENT.min(look / 2)
        } else {
            FINISH.min(look * 4)
        };
    let mut missed = 0;
    loop {
        let on_with_copy = match here.beating(epoch, || pull(here, from, true)) {
            Ok(()) => return Ok(()),
            // It answers and still runs the agent: never start beside it.
            Err(Pull::Not(_)) => {
                missed = 0;
                // One that was silent is hung, and has had its time to stop.
                if started.elapsed() > if lease.silent { stopped } else { DRAIN } {
                    say(&format!(
                        "{} did not stop by itself; stopping it",
                        from.name
                    ));
                    // Only one that still answers can stop cleanly.
                    let down = if lease.silent {
                        ""
                    } else {
                        "\"$O\" down --bundle \"$B\" --json; sleep 5;"
                    };
                    let _ = here.ask(
                        from,
                        &format!("{HOLDER_PID}; {down} {HOLDER_PID} && kill -9 $P"),
                        SHORT,
                    );
                }
                false
            }
            Err(Pull::Copy(why)) => {
                missed = 0;
                say(&format!("last copy from {}: {why}", from.name));
                started.elapsed() > COPY
            }
            Err(Pull::Silent(why)) => {
                missed += 1;
                say(&format!("last copy from {}: {why}", from.name));
                missed >= 3 && started.elapsed() > stopped
            }
        };
        if on_with_copy {
            say(&format!(
                "going on with this machine's copy; what {} had since stays there, in state/superseded once it is back",
                from.name
            ));
            return Ok(());
        }
        if let Ok(now) = read_lease(&here.root)
            && !now.is_some_and(|l| l.machine == here.me().id && l.epoch == epoch)
        {
            return Err("another machine took the lease".into());
        }
        std::thread::sleep(here.tick(60));
    }
}

fn say(what: &str) {
    let _ = writeln!(
        std::io::stderr(),
        "{} lease: {what}",
        format_iso8601_utc(now_ms())
    );
}

/// Whether this bundle is a copy of an agent that runs on another machine.
fn stands_by(root: &Path) -> bool {
    Role::path(root).exists() && !Role::read(root).holder
}

/// Whether this machine may start an agent whose `agent.json` lists no other machine. One that was
/// never replicated always may. Otherwise another machine may still be running it.
fn alone(root: &Path) -> Result<(), String> {
    if !Role::path(root).exists() {
        return Ok(());
    }
    let id = read_local_machine_id().unwrap_or_default();
    match read_lease(root) {
        Ok(Some(l)) if l.machine == id => Ok(()),
        Ok(Some(l)) => Err(format!(
            "agent.json lists no other machine, but {} holds the lease",
            l.machine
        )),
        _ if Role::read(root).holder => Ok(()),
        _ => Err("this is a standby's copy, and its agent.json lists no other machine".into()),
    }
}

/// What a standby does after one look at the lease.
enum Next {
    Serve,
    LookAgain,
    Wait(Option<String>),
}

/// Returns once this machine may run the agent: at once when the agent has no other machine,
/// otherwise when this machine holds the lease and has the newest state it can get.
fn wait_for_lease(
    root: &Path,
    can_start: &mut dyn FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let readable =
        |text: String| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).is_ok();
    if !fs::read_to_string(root.join("agent.json")).is_ok_and(readable) {
        // Opening the bundle fails on this next, and says why.
        return Ok(());
    }
    let Some(mut here) = Here::open(root)? else {
        return alone(root);
    };
    here.note(&Role::read(root).runs_on, |r| r.holder = false)?;
    let mut watch = Watch {
        seen: String::new(),
        alive: Instant::now(),
        level_since: None,
    };
    let mut said = String::new();
    loop {
        let problem = match look(&here, &mut watch, can_start) {
            Next::Serve => return Ok(()),
            Next::LookAgain => continue,
            Next::Wait(problem) => problem,
        };
        if let Some(problem) = problem {
            here.note(&Role::read(root).runs_on, |r| {
                r.problem = Some(problem.clone())
            })?;
            if said != problem {
                say(&problem);
                said = problem;
            }
        }
        std::thread::sleep(here.tick(3));
        // The roster is synced too. A machine it no longer lists stops standing by; one that
        // can't read it goes on with the last it could.
        match Here::open(root) {
            Ok(Some(now)) => here = now,
            Ok(None) => return Err("agent.json no longer lists any machines".into()),
            Err(why) if Roster::read(root).is_ok() => return Err(why),
            Err(_) => {}
        }
    }
}

/// What a standby remembers between looks.
struct Watch {
    /// The ref's commit at the last look.
    seen: String,
    /// The holder's last sign of life.
    alive: Instant,
    /// Since when every pull has worked.
    level_since: Option<Instant>,
}

fn look(here: &Here, watch: &mut Watch, can_start: &mut dyn FnMut() -> Result<(), String>) -> Next {
    let root = &here.root;
    let role = Role::read(root);
    let lease = match read_lease(root) {
        Ok(Some(lease)) => lease,
        Ok(None) if here.at == 0 => {
            return match hand_over(root, None, here.me(), "first start", false) {
                Ok(()) => Next::LookAgain,
                Err(why) => Next::Wait(Some(why)),
            };
        }
        Ok(None) => {
            return Next::Wait(Some(format!(
                "no machine holds the lease yet; start the agent on {} first",
                here.roster.machines[0].name
            )));
        }
        Err(why) => return without_git(here, &role, &why),
    };
    let _ = here.note(here.name(&lease.machine), |r| r.saw = lease.epoch);
    if lease.machine == here.me().id {
        if let Err(why) = can_start() {
            return Next::Wait(Some(format!("this machine holds the lease, but {why}")));
        }
        let from = lease.from.as_deref().filter(|_| !lease.served);
        if let Some(from) = from.and_then(|id| here.machine(id))
            && let Err(why) = take_in(here, &lease, from)
        {
            return Next::Wait(Some(why));
        }
        // The last pull may have brought a newer agent.json.
        let now = Here::open(root).ok().flatten();
        return match now.as_ref().unwrap_or(here).serve(lease.epoch) {
            Ok(()) => {
                say(&format!(
                    "{} runs the agent ({})",
                    here.me().name,
                    lease.why
                ));
                Next::Serve
            }
            Err(why) => Next::Wait(Some(why)),
        };
    }

    if watch.seen != lease.oid {
        watch.seen.clone_from(&lease.oid);
        watch.alive = Instant::now();
    }
    let holder = here.name(&lease.machine);
    let pulled = match here.machine(&lease.machine) {
        Some(m) => pull(here, m, false),
        None => Err(Pull::Silent("it is not in presence.machines".into())),
    };
    let (why, silent) = match pulled {
        Ok(()) => {
            watch.alive = Instant::now();
            let since = *watch.level_since.get_or_insert(watch.alive);
            let nearer = here
                .roster
                .position(&lease.machine)
                .is_none_or(|at| at > here.at);
            if !nearer || since.elapsed().as_secs() < here.roster.handback_seconds {
                return Next::Wait(None);
            }
            (
                format!("{} is in sync and comes before {holder}", here.me().name),
                false,
            )
        }
        Err(why) => {
            watch.level_since = None;
            let problem = format!("can't pull from {holder}: {why}");
            if matches!(why, Pull::Copy(_)) {
                watch.alive = Instant::now();
            }
            // A machine that has not been level since it last served lets a level one go first.
            let turns = if role.synced_at_ms > 0 { 1 } else { 2 };
            let quiet = watch.alive.elapsed().as_secs();
            if quiet < turns * here.roster.takeover_seconds
                || (role.synced_at_ms == 0 && role.served == 0)
            {
                return Next::Wait(Some(problem));
            }
            (
                format!("{holder} has been silent for {quiet} s: {why}"),
                true,
            )
        }
    };
    say(&why);
    // Won or lost, the next look at the ref says who runs the agent.
    match here.take(&lease, &why, silent, can_start) {
        Ok(()) => Next::LookAgain,
        Err(why) => Next::Wait(Some(why)),
    }
}

/// The git remote is out. The machine that served last goes on when every other one answers that
/// it stands by and has seen no later handover.
fn without_git(here: &Here, role: &Role, why: &str) -> Next {
    let earlier = |m: &Machine| {
        here.role_of(m)
            .is_ok_and(|(r, _)| !r.holder && r.served.max(r.saw) <= role.served)
    };
    let last = role.served > 0 && role.saw <= role.served;
    if last && here.others().all(earlier) && here.note(&here.me().name, |r| r.holder = true).is_ok()
    {
        say(&format!(
            "the lease can't be read ({why}); every other machine stands by, so this one goes on"
        ));
        return Next::Serve;
    }
    Next::Wait(Some(format!("can't read the lease: {why}")))
}

/// The holder's watch. The returned number stays 0 while this machine holds the lease; after that
/// it is how many seconds the turns under way have to finish. Beats the lease while a standby is
/// not level, and takes the first lease of an agent that gets its second machine while it runs.
pub(crate) fn watch(root: &Path) -> Arc<AtomicU64> {
    let lost = Arc::new(AtomicU64::new(0));
    let (root, flag) = (root.to_path_buf(), Arc::clone(&lost));
    std::thread::spawn(move || {
        let mut missed = false;
        loop {
            let here = Here::open(&root).ok().flatten();
            let wait = match &here {
                Some(h) if missed => h.tick(90),
                Some(h) => h.tick(6),
                None => Duration::from_secs(5),
            };
            // Short sleeps by the wall clock, so a machine that was asleep looks at once.
            let start = now_ms();
            while (start..start + wait.as_millis() as u64).contains(&now_ms()) {
                std::thread::sleep(wait.min(Duration::from_secs(1)));
            }
            if here.is_none() && !Role::path(&root).exists() {
                continue;
            }
            let me = read_local_machine_id().unwrap_or_default();
            let lease = read_lease(&root);
            missed = lease.is_err();
            match (lease, here) {
                (Ok(Some(lease)), here) if lease.machine != me => {
                    let to = here
                        .as_ref()
                        .map_or(lease.machine.as_str(), |h| h.name(&lease.machine));
                    say(&format!("the agent moves to {to} ({})", lease.why));
                    let finish = if lease.silent { FINISH_SILENT } else { FINISH };
                    flag.store(finish.as_secs(), Ordering::SeqCst);
                    // The daemon stops by itself. One that hangs is ended.
                    std::thread::sleep(finish + Duration::from_secs(10));
                    say("the daemon did not stop; ending it");
                    std::process::exit(EXIT_ERROR);
                }
                (Ok(Some(lease)), here) => {
                    let level = |h: &Here| {
                        h.others()
                            .all(|m| h.pulled_ago(m).is_some_and(|ago| ago <= h.tick(2)))
                    };
                    // A daemon that no longer answers must look silent, or nobody replaces it.
                    if here.is_some_and(|h| !level(&h)) && crate::live_client_for(&root).is_some() {
                        let _ = swap(&root, Some(&lease), &lease);
                    }
                }
                (Ok(None), Some(here))
                    if hand_over(&root, None, here.me(), "it was running here", false).is_ok() =>
                {
                    let _ = here.serve(1);
                }
                _ => {}
            }
        }
    });
    lost
}

/// Doctor's line on the holder: whether another machine could take over now. `None` when the
/// agent runs on one machine.
pub(crate) fn standbys(root: &Path) -> Option<Value> {
    let here = Here::open(root).ok()??;
    if here.roster.machines.len() < 2 {
        return None;
    }
    let list: Vec<Value> = here
        .others()
        .map(|m| {
            let ago = here.pulled_ago(m).map(|d| d.as_secs());
            json!({"name": m.name, "pulled_seconds_ago": ago,
                "ready": ago.is_some_and(|s| s <= here.roster.takeover_seconds)})
        })
        .collect();
    Some(json!(list))
}

fn failed(action: &str, code: &str, problem: String, fix: String) -> ExecResult {
    let shape = AxErrorShape {
        code: code.into(),
        exit: EXIT_ERROR,
        thing: action.into(),
        problem,
        fix: Some(fix),
        actor: Some("agent-runnable".into()),
        valid: None,
        detail: None,
    };
    ExecResult::Outcome {
        text: error_line(TOOL_NAME, &shape),
        outcome: Box::new(OutcomeBuilder::failed(action, shape)),
    }
}

fn ago(seconds: u64) -> String {
    match seconds {
        0..120 => format!("{seconds} s ago"),
        120..7200 => format!("{} min ago", seconds / 60),
        _ => format!("{} h ago", seconds / 3600),
    }
}

/// Whether the agent's model would start here. A credential on stdin can be read only once, so it
/// is left for the start itself.
fn can_start(p: &Parsed, root: &Path, stdin: &mut dyn Read) -> Result<(), String> {
    if has(p, "credential-stdin") {
        return Ok(());
    }
    let daemon = Daemon::open(root).map_err(|e| format!("its bundle does not open here: {e}"))?;
    model_for(p, &daemon, parse_lane(p), stdin)
        .map(drop)
        .map_err(|out| {
            format!(
                "its model can't start here: {}",
                out.error.map_or(out.summary, |e| e.problem)
            )
        })
}

/// What a command does on a machine of a replicated agent before its bundle is opened: the lease
/// commands answer here, `up` waits for the lease, and a standby refuses anything that would
/// write its copy or speak as the agent. `None` lets the command go on.
pub(crate) fn before(p: &Parsed, root: &Path, stdin: &mut dyn Read) -> Option<ExecResult> {
    let command = p.command.as_str();
    match command {
        "lease" => return Some(show(root)),
        "lease move" => return Some(move_to(p, root)),
        "up" if has(p, "foreground") => {
            return wait_for_lease(root, &mut || can_start(p, root, stdin)).err().map(|why| {
                failed("up", "lease_unavailable", why, format!("run `{TOOL_NAME} lease join --agent <name> --from <ssh-host>` on this machine, or fix presence.machines in agent.json"))
            });
        }
        _ => {}
    }
    if Roster::read(root).ok()?.is_none() && !stands_by(root) {
        return None;
    }
    let role = Role::read(root);
    let reads = COMMANDS.iter().any(|c| c.name == command && c.read_only);
    match command {
        "up" => Some(failed(
            "up",
            "standby",
            "this agent runs on more than one machine, so `up` waits for its turn and has to stay in the foreground".into(),
            format!("run `{TOOL_NAME} up --foreground` under launchd or systemd, set to restart it"),
        )),
        _ if role.holder => None,
        "doctor" => Some(show(root)),
        "down" | "backup" => None,
        _ if reads => None,
        _ => Some(failed(
            command,
            "standby",
            format!("this machine stands by for the agent, which runs on {}; a change made here would be lost", role.runs_on),
            format!("run it there, or `{TOOL_NAME} lease move <machine>` to bring the agent here"),
        )),
    }
}

fn show(root: &Path) -> ExecResult {
    let here = match Here::open(root) {
        Ok(Some(here)) => here,
        Ok(None) => {
            let mut out = OutcomeBuilder::done("lease", "This agent runs on one machine.");
            out.data = Some(json!({"machines": []}));
            out.next = vec![next_step(
                format!("{TOOL_NAME} lease join --agent <name> --from <ssh-host>"),
                "run on another machine to make it a standby",
            )];
            return ExecResult::Outcome {
                text: "this agent runs on one machine, and nothing takes over if it goes down"
                    .into(),
                outcome: Box::new(out),
            };
        }
        Err(why) => {
            return failed(
                "lease",
                "lease_unavailable",
                why,
                "fix presence.machines in agent.json".into(),
            );
        }
    };
    let lease = match read_lease(root) {
        Ok(lease) => lease,
        Err(why) => {
            return failed(
                "lease",
                "lease_unavailable",
                why,
                "check that `git ls-remote origin` works in the bundle on this machine".into(),
            );
        }
    };
    let holder = lease.as_ref().map(|l| l.machine.as_str());
    let mut ready = 0;
    let mut lines = Vec::new();
    let machines: Vec<Value> = here
        .roster
        .machines
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let holds = holder == Some(m.id.as_str());
            let (role, level) = match here.role_of(m) {
                Ok((role, level)) => (Ok(role), level),
                Err(why) => (Err(why), None),
            };
            let is_ready = !holds && level.is_some_and(|s| s <= here.roster.takeover_seconds);
            ready += usize::from(is_ready);
            let state = match (&role, holds) {
                (Ok(r), true) if r.holder => "runs the agent".to_string(),
                (Ok(_), true) => "holds the lease and is taking in the last state".into(),
                (Err(why), true) => format!("holds the lease; can't be reached ({why})"),
                (Err(why), false) => format!("can't be reached ({why})"),
                (Ok(r), false) => {
                    let level = level.map_or("no copy yet".into(), |s| format!("copy level {}", ago(s)));
                    let problem = r.problem.as_ref().map(|p| format!("; {p}")).unwrap_or_default();
                    format!("stands by, {level}{problem}")
                }
            };
            let cannot: Vec<String> = m.cannot.iter().map(|(k, v)| format!("{k} ({v})")).collect();
            let off = if cannot.is_empty() { String::new() } else { format!("; can't serve {}", cannot.join(", ")) };
            lines.push(format!("  {}{}: {state}{off}", m.name, if i == 0 { " (home)" } else { "" }));
            json!({"machine": m.id, "name": m.name, "home": i == 0, "holds_lease": holds, "ready": is_ready,
                "copy_age_seconds": level, "cannot": m.cannot, "state": state,
                "problem": role.as_ref().err().cloned().or_else(|| role.as_ref().ok().and_then(|r| r.problem.clone()))})
        })
        .collect();
    let runs = holder.map_or("no machine yet", |id| here.name(id));
    let summary = if ready > 0 {
        format!("The agent runs on {runs}; {ready} standby ready to take over.")
    } else {
        format!("The agent runs on {runs}; no standby is ready to take over.")
    };
    lines.insert(0, summary.clone());
    let mut out = OutcomeBuilder::done("lease", &summary);
    out.findings = ready == 0;
    out.postcondition.how = format!(
        "read {REF} on the bundle's git remote and each machine's state/lease.json over ssh"
    );
    out.data = Some(json!({
        "runs_on": runs,
        "since": lease.as_ref().map(|l| format_iso8601_utc(l.at_ms)),
        "why": lease.as_ref().map(|l| l.why.clone()),
        "machines": machines,
    }));
    ExecResult::Outcome {
        outcome: Box::new(out),
        text: lines.join("\n"),
    }
}

fn move_to(p: &Parsed, root: &Path) -> ExecResult {
    let fail =
        |problem: String, fix: &str| failed("lease move", "lease_unavailable", problem, fix.into());
    let here = match Here::open(root) {
        Ok(Some(here)) => here,
        Ok(None) => {
            return fail(
                "this agent runs on one machine".into(),
                "add one with `ouro-v2 lease join`",
            );
        }
        Err(why) => return fail(why, "fix presence.machines in agent.json"),
    };
    let to = arg(p, "machine").unwrap_or_default();
    let Some(at) = here.roster.position(to) else {
        let names: Vec<&str> = here
            .roster
            .machines
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        return fail(
            format!("no machine `{to}`"),
            &format!("name one of: {}", names.join(", ")),
        );
    };
    let to = &here.roster.machines[at];
    let lease = match read_lease(root) {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            return fail(
                "no machine holds the lease yet".into(),
                "start the agent on its home machine first",
            );
        }
        Err(why) => {
            return fail(
                why,
                "check that `git ls-remote origin` works in the bundle on this machine",
            );
        }
    };
    let epoch = lease.epoch + u64::from(lease.machine != to.id);
    if lease.machine != to.id {
        let recent = |(_, level): (Role, Option<u64>)| {
            level.is_some_and(|s| s <= 2 * here.roster.takeover_seconds)
        };
        // The machine that served last before a handover nobody has served has the newest state.
        let newest = !lease.served && lease.from.as_ref() == Some(&to.id);
        if !newest && !here.role_of(to).is_ok_and(recent) {
            return fail(
                format!("{} has no recent copy of the agent's state", to.name),
                "see `ouro-v2 lease` for what is in the way there",
            );
        }
        if let Err(why) = hand_over(root, Some(&lease), to, "moved by hand", false) {
            return fail(why, "run `ouro-v2 lease`, then try again");
        }
    }
    // Done once the new machine says it runs the agent.
    let started = Instant::now();
    let holds = loop {
        let runs = |(r, _): (Role, _)| r.holder && r.served >= epoch;
        let holds = here.role_of(to).is_ok_and(runs);
        if holds || started.elapsed() > DRAIN + SHORT {
            break holds;
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    let text = if holds {
        format!("the agent runs on {}", to.name)
    } else {
        format!(
            "{} holds the lease and is still taking in the last state",
            to.name
        )
    };
    let mut out = OutcomeBuilder::done("lease move", &text);
    out.target = Some(AxRef {
        kind: "machine".into(),
        id: to.id.clone(),
        name: Some(to.name.clone()),
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(holds),
        how: format!(
            "moved {REF} by compare-and-swap, then read state/lease.json on {}",
            to.name
        ),
    };
    out.data = Some(json!({"runs_on": to.name, "running": holds}));
    if to.id != here.roster.machines[0].id {
        out.next = vec![next_step(
            format!("{TOOL_NAME} lease"),
            format!(
                "{} takes the agent back once it has been in sync for {} s",
                here.roster.machines[0].name, here.roster.handback_seconds
            ),
        )];
    }
    ExecResult::Outcome {
        outcome: Box::new(out),
        text,
    }
}

/// This machine's id, made on first use.
fn local_machine_id(home: &Path) -> Result<String, String> {
    if let Some(id) = read_local_machine_id() {
        return Ok(id);
    }
    let id = format!("machine_{}", random_hex(&OsRng, 16));
    let path = home.join(".ouro-cli/machine.json");
    fs::create_dir_all(home.join(".ouro-cli"))
        .and_then(|()| {
            fs::write(
                &path,
                format!("{:#}\n", json!({"schemaVersion": 1, "machineId": id})),
            )
        })
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(id)
}

/// Senses the bundle turns on that have no launchd job here pointing at it, so this machine says
/// it can't serve them instead of leaving people unanswered.
fn unserved(agent: &Value, home: &Path, root: &Path) -> Vec<String> {
    let jobs: Vec<String> = fs::read_dir(home.join("Library/LaunchAgents"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|f| fs::read_to_string(f.path()).ok())
        .filter(|text| text.contains(&*root.to_string_lossy()))
        .collect();
    let on = |v: &Value| v == &json!(true) || v["enabled"] == json!(true);
    agent["senses"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, v)| name.as_str() != "cli" && on(v))
        .filter(|(name, _)| {
            !jobs
                .iter()
                .any(|job| job.contains(&format!("sense-{name}")))
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// `agent.json` with this machine and the holder in `presence.machines`. The roster's order says
/// which one is home and the lease says who runs what, so the old `home` and `owners` go.
fn enlist(agent: &mut Value, holder: &Value, me: &Value) -> Result<(), String> {
    let top = agent.as_object_mut().ok_or("agent.json is not an object")?;
    top.remove("home");
    let presence = top
        .entry("presence")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("agent.json `presence` is not an object")?;
    presence.remove("owners");
    let list = presence
        .entry("machines")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or("agent.json `presence.machines` is not a list")?;
    for (new, checked) in [(holder, false), (me, true)] {
        match list.iter_mut().find(|m| m["machineId"] == new["machineId"]) {
            Some(known) => {
                // The holder's ssh name in use stays: every machine reaches it by that one.
                for (key, value) in new.as_object().into_iter().flatten() {
                    if checked || key != "ssh" || known["ssh"].is_null() {
                        known[key] = value.clone();
                    }
                }
            }
            None => list.push(new.clone()),
        }
    }
    Ok(())
}

/// `lease join`: makes this machine a standby for an agent that runs on another one.
pub(crate) fn join(p: &Parsed, stdin: &mut dyn Read) -> Result<ExecResult, Usage> {
    let words = |thing: &str, value: &str| {
        let plain = !value.is_empty()
            && !value.starts_with('-')
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c));
        if plain {
            Ok(value.to_string())
        } else {
            Err(Usage {
                thing: thing.into(),
                problem: format!("`{value}` is not a plain name"),
                fix: "use letters, digits and . _ - @".into(),
                valid: vec![],
            })
        }
    };
    let agent = words("--agent", flag(p, "agent").unwrap_or_default())?;
    let from = words("--from", flag(p, "from").unwrap_or_default())?;
    let me = match flag(p, "as") {
        Some(name) => words("--as", name)?,
        None => run(Command::new("hostname"), None, SHORT)
            .map(|h| h.trim().split('.').next().unwrap_or_default().to_string())
            .unwrap_or_default(),
    };
    Ok(match join_steps(p, stdin, &agent, &from, &me) {
        Ok(result) => result,
        Err((problem, fix)) => failed("lease join", "join_failed", problem, fix),
    })
}

fn join_steps(
    p: &Parsed,
    stdin: &mut dyn Read,
    agent: &str,
    from: &str,
    me: &str,
) -> Result<ExecResult, (String, String)> {
    let fix = |text: &str| {
        let text = text.to_string();
        move |why: String| (why, text)
    };
    let home =
        user_home_dir().ok_or_else(|| ("no home folder".to_string(), "set HOME".to_string()))?;
    let id = local_machine_id(&home).map_err(fix("make ~/.ouro-cli writable"))?;
    let folder = format!("{agent}.ouro");
    let root = home.join("AgentBundles").join(&folder);
    let bundle = format!("~/AgentBundles/{folder}");

    let there = |script: &str| on(from, script, None, SHORT);
    let text = there(&format!("cat {bundle}/agent.json")).map_err(fix("check that `ssh <from>` works here without a password and that the agent's bundle is there"))?;
    let theirs = there("cat ~/.ouro-cli/machine.json").map_err(fix(
        "start the agent once on that machine, which makes ~/.ouro-cli/machine.json",
    ))?;
    let their_id = serde_json::from_str::<Value>(&theirs)
        .ok()
        .and_then(|v| v["machineId"].as_str().map(str::to_string));
    let their_id = their_id.ok_or_else(|| {
        (
            "the other machine has no machineId".to_string(),
            "check ~/.ouro-cli/machine.json there".to_string(),
        )
    })?;
    if their_id == id {
        return Err((
            format!("{from} is this machine"),
            "name the machine the agent runs on now".into(),
        ));
    }
    // Only the holder's agent.json counts; a standby's is overwritten by its next pull.
    let role = there(&format!(
        "cat {bundle}/state/lease.json 2>/dev/null || true"
    ))
    .unwrap_or_default();
    if let Ok(role) = serde_json::from_str::<Role>(&role)
        && !role.holder
    {
        return Err((
            format!(
                "{from} is a standby itself; the agent runs on {}",
                role.runs_on
            ),
            "pass the machine it runs on as --from".into(),
        ));
    }
    if Role::read(&root).holder {
        return Err((
            "this machine runs the agent now".into(),
            format!("move it first: `{TOOL_NAME} lease move <machine> --agent {agent}`"),
        ));
    }
    // The other machine has to reach this one too, or it could never come back.
    let back = there(&format!(
        "ssh {} {me} cat .ouro-cli/machine.json",
        SSH.join(" ")
    ))
    .unwrap_or_default();
    if !back.contains(&id) {
        return Err((
            format!("{from} can't reach this machine as `{me}` over ssh"),
            format!(
                "let {from} sign in here with its key, or pass `--as <name {from} uses for this machine>`"
            ),
        ));
    }

    let ours = Role::path(&root).exists();
    if !ours && fs::read_dir(&root).is_ok_and(|mut d| d.next().is_some()) {
        return Err((
            format!(
                "{} already has files that did not come from {from}",
                root.display()
            ),
            "move that folder aside, then run this again".into(),
        ));
    }
    if !ours {
        Role::default()
            .write(&root)
            .map_err(|e| (e.to_string(), "make ~/AgentBundles writable".into()))?;
    }
    // One that ran the agent before may have state it never sent; standing by keeps that first.
    if Role::read(&root).served == 0 {
        let mut more = vec!["--delete".to_string()];
        more.extend(LOCAL.iter().map(|path| format!("--exclude={path}")));
        rsync(format!("{from}:{bundle}/"), &root, &more)
            .map_err(fix("run this again; the copy picks up where it stopped"))?;
    }
    git(&root, &["ls-remote", "origin", REF], None).map_err(fix(
        "sign git in to the bundle's remote on this machine: the lease lives there",
    ))?;
    let daemon = Daemon::open(&root).map_err(|e| {
        (
            e.to_string(),
            "fix the bundle on the machine it runs on".into(),
        )
    })?;
    if let Err(out) = model_for(p, &daemon, parse_lane(p), stdin) {
        let why = out.error.map(|e| e.problem).unwrap_or(out.summary);
        return Err((
            format!("the agent can't think here: {why}"),
            format!(
                "give this machine the agent's vault or provider sign-in (`{TOOL_NAME} auth --bundle {}`), then run this again",
                root.display()
            ),
        ));
    }

    let mut value: Value = serde_json::from_str(&text).map_err(|e| {
        (
            format!("agent.json is not JSON: {e}"),
            "fix it there".into(),
        )
    })?;
    let mut cannot: BTreeMap<String, String> = BTreeMap::new();
    for entry in flag(p, "cannot")
        .unwrap_or_default()
        .split(';')
        .filter(|s| !s.trim().is_empty())
    {
        let (what, why) = entry
            .split_once('=')
            .unwrap_or((entry, "not available on this machine"));
        cannot.insert(what.trim().into(), why.trim().into());
    }
    let unset = unserved(&value, &home, &root);
    for sense in &unset {
        cannot
            .entry(sense.clone())
            .or_insert_with(|| format!("no sense process for it is set up on {me}"));
    }
    enlist(
        &mut value,
        &json!({"machineId": their_id, "ssh": from}),
        &json!({"machineId": id, "name": me, "ssh": me, "cannot": cannot}),
    )
    .map_err(fix("fix agent.json there"))?;
    Roster::parse(&value, &folder).map_err(fix("fix presence.machines in agent.json there"))?;
    // Here first, so this copy knows it is a standby whatever happens next.
    let new = format!("{value:#}\n");
    fs::write(root.join("agent.json"), &new)
        .map_err(|e| (e.to_string(), "make ~/AgentBundles writable".to_string()))?;
    // Written only if nobody has changed agent.json since it was read.
    let had: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let write = format!(
        "cd {bundle} && [ \"$( (shasum -a 256 || sha256sum) < agent.json 2>/dev/null | cut -c1-64)\" = {had} ] && cat > agent.json.join && mv agent.json.join agent.json"
    );
    on(from, &write, Some(&new), SHORT).map_err(|_| {
        (
            format!("agent.json changed on {from} meanwhile"),
            "run this again".to_string(),
        )
    })?;

    // The running agent takes the first lease within seconds of seeing the new roster.
    let started = Instant::now();
    while !matches!(read_lease(&root), Ok(Some(_))) && started.elapsed() < Duration::from_secs(90) {
        std::thread::sleep(Duration::from_secs(1));
    }
    let leased = matches!(read_lease(&root), Ok(Some(_)));
    let job = if has(p, "no-service") {
        Ok(None)
    } else {
        install_job(&home, agent, &root)
    };
    let mut summary = format!("{me} is enrolled as a standby for {agent}");
    if !cannot.is_empty() {
        let list: Vec<&str> = cannot.keys().map(String::as_str).collect();
        summary.push_str(&format!("; it can't serve {}", list.join(", ")));
    }
    let mut out = OutcomeBuilder::done("lease join", &summary);
    out.target = Some(AxRef {
        kind: "machine".into(),
        id,
        name: Some(me.into()),
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(leased),
        how: format!(
            "checked ssh both ways, the git remote and the agent's sign-in here, wrote presence.machines on {from} and read {REF}"
        ),
    };
    out.data = Some(
        json!({"machine": me, "cannot": cannot, "bundle": root, "lease_held": leased,
        "service": job.as_ref().ok().cloned().flatten()}),
    );
    if !leased {
        out.next.push(next_step(
            format!("ssh {from} ouro-v2 up --foreground"),
            "the agent there has not taken the lease: restart its daemon on this build",
        ));
    }
    if !unset.is_empty() {
        out.next.push(next_step(
            format!("{TOOL_NAME} lease join --agent {agent} --from {from}"),
            format!(
                "run again once this machine has the sense process for {}",
                unset.join(", ")
            ),
        ));
    }
    if !matches!(job, Ok(Some(_))) {
        out.next.push(next_step(
            format!("{TOOL_NAME} up --foreground --bundle {}", root.display()),
            "keep this running under a service manager that restarts it; the machine stands by while it runs",
        ));
    }
    out.next.push(next_step(
        format!("{TOOL_NAME} lease --agent {agent}"),
        "see that the copy is level",
    ));
    let mut text = summary;
    if let Err(why) = job {
        text.push_str(&format!("\n  its launchd job did not start: {why}"));
    }
    Ok(ExecResult::Outcome {
        outcome: Box::new(out),
        text,
    })
}

/// The launchd job that keeps this machine standing by; `None` where there is no launchd.
fn install_job(home: &Path, agent: &str, root: &Path) -> Result<Option<String>, String> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let label = format!("bot.ouro.v2.{agent}");
    let plist = home.join(format!("Library/LaunchAgents/{label}.plist"));
    let io = |e: std::io::Error| e.to_string();
    if !plist.exists() {
        let exe = std::env::current_exe().map_err(io)?;
        let logs = home.join(format!(".ouro-cli/v2/{agent}/logs"));
        fs::create_dir_all(&logs).map_err(io)?;
        let word = |s: &str| {
            format!(
                "<string>{}</string>",
                s.replace('&', "&amp;").replace('<', "&lt;")
            )
        };
        let path = std::env::var("PATH").unwrap_or_default();
        let text = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n<key>Label</key>{}\n<key>ProgramArguments</key><array>{}{}{}{}{}</array>\n<key>EnvironmentVariables</key><dict><key>PATH</key>{}</dict>\n<key>RunAtLoad</key><true/>\n<key>KeepAlive</key><true/>\n<key>StandardOutPath</key>{}\n<key>StandardErrorPath</key>{}\n</dict></plist>\n",
            word(&label),
            word(&exe.to_string_lossy()),
            word("up"),
            word("--foreground"),
            word("--bundle"),
            word(&root.to_string_lossy()),
            word(&path),
            word(&logs.join("daemon.stdout.log").to_string_lossy()),
            word(&logs.join("daemon.stderr.log").to_string_lossy()),
        );
        fs::create_dir_all(home.join("Library/LaunchAgents")).map_err(io)?;
        fs::write(&plist, text).map_err(io)?;
    }
    let uid = run(
        {
            let mut c = Command::new("id");
            c.arg("-u");
            c
        },
        None,
        SHORT,
    )?;
    let domain = format!("gui/{}", uid.trim());
    let mut c = Command::new("launchctl");
    c.arg("bootstrap").arg(&domain).arg(&plist);
    let started = run(c, None, SHORT);
    let mut c = Command::new("launchctl");
    c.arg("print").arg(format!("{domain}/{label}"));
    // Bootstrapping a job that is already loaded fails; being loaded is what counts.
    run(c, None, SHORT).map_err(|_| started.err().unwrap_or_default())?;
    Ok(Some(label))
}
