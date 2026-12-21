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
//!   takes the lease. Silent means both that no pull worked and that the ref has not moved: a
//!   holder some standby has stopped pulling from moves the ref itself, so a standby that is only
//!   cut off from the holder's network leaves it alone.
//! - **One last pull.** A new holder first waits for the old one to stop and pulls its final
//!   state. When the old machine can't be reached it goes on with the copy it has.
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
use crate::{COMMANDS, ExecResult, Parsed, Usage, arg, flag, has, model_for, user_home_dir};
use ouro_arc::{bundle_db_path, format_iso8601_utc};
use ouro_core::{Clock, OsRng, SystemClock, random_hex};
use ouro_daemon::{Daemon, heart::scheduler::read_local_machine_id};
use ouro_mind::LaneName;
use ouro_mind::lease::{Machine, Role, Roster};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
pub(crate) const FINISH: Duration = Duration::from_secs(120);
/// What stays on its own machine: the live database (sent as a checked backup instead), sockets,
/// this machine's role, its logs, its processes and the copies it keeps.
const LOCAL: [&str; 12] = [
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
fn run(mut command: Command, stdin: Option<&str>, limit: Duration) -> Result<String, String> {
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
            None if started.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{name}: no answer in {} s", limit.as_secs()));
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
    let last = said.lines().rev().find(|l| !l.trim().is_empty());
    Err(format!(
        "{name}: {}",
        last.map_or_else(|| status.to_string(), |l| l.trim().into())
    ))
}

fn git(root: &Path, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    let mut c = Command::new("git");
    c.arg("-C").arg(root);
    // The bundle's own hooks guard its branches; the lease is not one.
    c.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "user.name=ouro",
        "-c",
        "user.email=ouro@localhost",
    ]);
    c.args(args).env("GIT_TERMINAL_PROMPT", "0");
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
        Err(why) if !why.contains("vanished") => Err(why),
        _ => Ok(()),
    }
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
    from: Option<String>,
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
        from: v["from"].as_str().map(str::to_string),
        at_ms: v["at_ms"].as_u64().unwrap_or(0),
        why: v["why"].as_str().unwrap_or_default().into(),
    }))
}

/// Puts `next` in place of `seen`. Fails, changing nothing, when the ref has moved since.
fn swap(root: &Path, seen: Option<&Lease>, next: &Lease) -> Result<(), String> {
    let body = json!({
        "epoch": next.epoch, "machine": next.machine, "from": next.from,
        "at_ms": next.at_ms, "why": next.why, "beat_ms": now_ms(),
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
fn hand_over(root: &Path, seen: Option<&Lease>, to: &Machine, why: &str) -> Result<(), String> {
    swap(
        root,
        seen,
        &Lease {
            oid: String::new(),
            epoch: seen.map_or(1, |l| l.epoch + 1),
            machine: to.id.clone(),
            from: seen.map(|l| l.machine.clone()).filter(|m| *m != to.id),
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
        Ok(Some(Self {
            root: root.to_path_buf(),
            roster,
            at,
        }))
    }

    fn me(&self) -> &Machine {
        &self.roster.machines[self.at]
    }

    fn machine(&self, id: &str) -> Result<&Machine, String> {
        let at = self.roster.position(id);
        at.map(|i| &self.roster.machines[i])
            .ok_or_else(|| format!("the lease names {id}, which is not in presence.machines"))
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

    fn role(&self, holder: &Machine) -> Role {
        Role {
            machine: self.me().name.clone(),
            runs_on: holder.name.clone(),
            home: self.roster.machines[0].name.clone(),
            cannot: self.me().cannot.clone(),
            ..Role::read(&self.root)
        }
    }

    /// Records that this machine runs the agent under `lease`.
    fn serve(&self, lease: &Lease) -> Result<(), String> {
        Role {
            holder: true,
            served: lease.epoch,
            synced_at_ms: 0,
            problem: None,
            ..self.role(self.me())
        }
        .write(&self.root)
        .map_err(|e| format!("cannot write state/lease.json: {e}"))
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

enum Pull {
    /// The holder's daemon is in the other state: down for a routine pull, up for a last one.
    Not(&'static str),
    Failed(String),
}

impl std::fmt::Display for Pull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Not(what) => write!(f, "its daemon is {what}"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl From<String> for Pull {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// Makes this machine's copy level with `from`: a routine pull from a running holder, or with
/// `last` the final one, once its daemon has stopped.
fn pull(here: &Here, from: &Machine, last: bool) -> Result<(), Pull> {
    let root = &here.root;
    let data = |text: &str| -> Result<Value, String> {
        let v: Value = serde_json::from_str(text.trim())
            .map_err(|_| format!("{} answered without JSON", from.name))?;
        Ok(v["data"].clone())
    };
    let mark = format!(
        "mkdir -p \"$B/state/pulled\" && touch \"$B/state/pulled/{}\" && ",
        here.me().id
    );
    let status = "\"$O\" status --bundle \"$B\" --json";
    let up =
        data(&here.ask(from, &format!("{mark}{status}"), SHORT)?)?["daemon_running"] == json!(true);
    if up == last {
        return Err(Pull::Not(if up { "still running" } else { "not running" }));
    }
    let backup = "rm -f \"$B/state/replica.db\" && \"$O\" backup --bundle \"$B\" --out \"$B/state/replica.db\" --json";
    let receipt = data(&here.ask(from, backup, LONG)?)?;
    let mut more = vec!["--delete".to_string()];
    more.extend(LOCAL.iter().map(|path| format!("--exclude={path}")));
    rsync(format!("{}:{}/", from.ssh, from.bundle), root, &more)?;
    if receipt["db_present"] == json!(true) {
        let copy = root.join("state/replica.db");
        rsync(
            format!("{}:{}/state/replica.db", from.ssh, from.bundle),
            &copy,
            &[],
        )?;
        replace_database(root, &copy, receipt["sha256"].as_str().unwrap_or_default())?;
    }
    Role {
        synced_at_ms: now_ms(),
        problem: None,
        ..here.role(from)
    }
    .write(root)
    .map_err(|e| Pull::Failed(format!("cannot write state/lease.json: {e}")))
}

/// Puts the checked `copy` in place of `state/ouro.db`. No daemon runs here, so nothing has it
/// open. A database this machine wrote as the holder is moved to `state/superseded/` first.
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
        if Role::read(root).synced_at_ms == 0 && live.exists() {
            let kept = root.join("state/superseded");
            let _ = fs::remove_dir_all(&kept);
            fs::create_dir_all(&kept)?;
            for suffix in ["-wal", "-shm", ""] {
                if beside(suffix).exists() {
                    fs::rename(beside(suffix), kept.join(format!("ouro.db{suffix}")))?;
                }
            }
        }
        for suffix in ["-wal", "-shm"] {
            if beside(suffix).exists() {
                fs::remove_file(beside(suffix))?;
            }
        }
        fs::rename(incoming, live)
    };
    put().map_err(|e| format!("could not take in the holder's database: {e}"))
}

/// The new holder's last pull from `from`. Beats the lease while it waits, so no other standby
/// takes this machine for silent. An error means the lease is gone.
fn take_in(here: &Here, lease: &mut Lease, from: &Machine) -> Result<(), String> {
    let started = Instant::now();
    let mut missed = 0;
    loop {
        match pull(here, from, true) {
            Ok(()) => return Ok(()),
            Err(Pull::Not(_)) if started.elapsed() > DRAIN => {
                say(&format!(
                    "{} did not stop by itself; stopping it",
                    from.name
                ));
                let _ = here.ask(from, "\"$O\" down --bundle \"$B\" --json", SHORT);
                missed += 1;
            }
            Err(Pull::Not(_)) => {}
            Err(Pull::Failed(why)) => {
                say(&format!("last pull from {}: {why}", from.name));
                missed += 1;
            }
        }
        // Long enough for an old holder that is only cut off from here to look at the ref and stop.
        if missed >= 3 && started.elapsed() > here.tick(4) {
            say(&format!(
                "{} can't be reached; going on with this machine's copy",
                from.name
            ));
            return Ok(());
        }
        if let Some(now) = read_lease(&here.root).ok().flatten() {
            if now.machine != lease.machine || now.epoch != lease.epoch {
                return Err("another machine took the lease".into());
            }
            let _ = swap(&here.root, Some(&now), &now);
            *lease = now;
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

/// Returns once this machine may run the agent: at once when the agent has no other machine,
/// otherwise when this machine holds the lease and has the newest state it can get.
fn wait_for_lease(root: &Path) -> Result<(), String> {
    let Some(mut here) = Here::open(root)? else {
        // A standby's copy never starts by itself, even when its agent.json names no machines.
        return if stands_by(root) {
            Err("this is a standby's copy, and its agent.json lists no other machine".into())
        } else {
            Ok(())
        };
    };
    let mut role = Role::read(root);
    let held = role.holder;
    role.holder = false;
    role.write(root)
        .map_err(|e| format!("cannot write state/lease.json: {e}"))?;
    let mut said = String::new();
    // The last sign of life from the holder, and since when every pull has worked.
    let (mut seen, mut alive) = (String::new(), Instant::now());
    let mut level_since: Option<Instant> = None;
    loop {
        let problem = match read_lease(root) {
            Ok(None) if here.at == 0 => hand_over(root, None, here.me(), "first start")
                .err()
                .or_else(|| Some(String::new())),
            Ok(None) => Some(format!(
                "no machine holds the lease yet; start the agent on {} first",
                here.roster.machines[0].name
            )),
            Ok(Some(mut lease)) if lease.machine == here.me().id => {
                let from = lease
                    .from
                    .clone()
                    .filter(|_| Role::read(root).served != lease.epoch);
                let taken = match from.as_deref().map(|id| here.machine(id)) {
                    Some(Ok(from)) => take_in(&here, &mut lease, from),
                    _ => Ok(()),
                };
                match taken {
                    Ok(()) => {
                        // The last pull may have brought a newer agent.json.
                        here = Here::open(root)?.unwrap_or(here);
                        here.serve(&lease)?;
                        say(&format!(
                            "{} runs the agent ({})",
                            here.me().name,
                            lease.why
                        ));
                        return Ok(());
                    }
                    Err(why) => Some(why),
                }
            }
            Ok(Some(lease)) => match here.machine(&lease.machine) {
                Err(why) => Some(why),
                Ok(holder) => {
                    if seen != lease.oid {
                        seen.clone_from(&lease.oid);
                        alive = Instant::now();
                    }
                    let why = match pull(&here, holder, false) {
                        Ok(()) => {
                            alive = Instant::now();
                            let since = *level_since.get_or_insert(alive);
                            let nearer = here.roster.position(&lease.machine) > Some(here.at);
                            (nearer && since.elapsed().as_secs() >= here.roster.handback_seconds)
                                .then(|| format!("{} is back and in sync", here.me().name))
                        }
                        Err(why) => {
                            level_since = None;
                            let quiet = alive.elapsed().as_secs() >= here.roster.takeover_seconds;
                            let problem = format!("can't pull from {}: {why}", holder.name);
                            if !quiet || Role::read(root).synced_at_ms == 0 {
                                note(&here, holder, &problem, &mut said);
                                None
                            } else {
                                Some(format!(
                                    "{} has been silent for {} s: {why}",
                                    holder.name,
                                    alive.elapsed().as_secs()
                                ))
                            }
                        }
                    };
                    match why {
                        // Won or lost, the next look at the ref says who runs the agent.
                        Some(why) => {
                            say(&why);
                            let _ =
                                hand_over(root, Some(&lease), here.me(), &why).map_err(|e| say(&e));
                            Some(String::new())
                        }
                        None => None,
                    }
                }
            },
            // The git remote is out. A machine that was running the agent goes on if every other
            // one says it is standing by.
            Err(why) => {
                let stands_by = |m: &Machine| {
                    here.ask(m, "cat \"$B/state/lease.json\"", SHORT)
                        .ok()
                        .and_then(|t| serde_json::from_str::<Role>(&t).ok())
                        .is_some_and(|r| !r.holder)
                };
                if held && here.others().all(stands_by) {
                    role.holder = true;
                    role.write(root)
                        .map_err(|e| format!("cannot write state/lease.json: {e}"))?;
                    say(&format!(
                        "the lease can't be read ({why}); every other machine stands by, so this one goes on"
                    ));
                    return Ok(());
                }
                Some(format!("can't read the lease: {why}"))
            }
        };
        match problem {
            Some(p) if p.is_empty() => continue,
            Some(p) => note(&here, here.me(), &p, &mut said),
            None => {}
        }
        std::thread::sleep(here.tick(3));
        // The roster itself is synced; keep the last good one while a new one can't be read.
        if let Ok(Some(now)) = Here::open(root) {
            here = now;
        }
    }
}

/// Keeps `problem` in `state/lease.json`, and logs it once.
fn note(here: &Here, holder: &Machine, problem: &str, said: &mut String) {
    let role = Role::read(&here.root);
    let _ = Role {
        problem: Some(problem.into()),
        runs_on: if holder.id == here.me().id {
            role.runs_on.clone()
        } else {
            holder.name.clone()
        },
        ..here.role(holder)
    }
    .write(&here.root);
    if said != problem {
        say(problem);
        problem.clone_into(said);
    }
}

/// The holder's watch: `true` in the returned flag means the agent now runs elsewhere and this
/// daemon must stop. Beats the lease while a standby is not pulling. It also takes the first
/// lease of an agent that gets its second machine while it runs.
pub(crate) fn watch(root: &Path) -> Arc<AtomicBool> {
    let lost = Arc::new(AtomicBool::new(false));
    let (root, flag) = (root.to_path_buf(), Arc::clone(&lost));
    std::thread::spawn(move || {
        loop {
            let here = Here::open(&root).ok().flatten();
            let wait = here.as_ref().map_or(Duration::from_secs(5), |h| h.tick(6));
            // Short sleeps by the wall clock, so a machine that was asleep looks at once.
            let due = now_ms() + wait.as_millis() as u64;
            while now_ms() < due {
                std::thread::sleep(wait.min(Duration::from_secs(2)));
            }
            let Some(here) = here else { continue };
            match read_lease(&root) {
                Ok(None) => {
                    if hand_over(&root, None, here.me(), "it was running here").is_ok()
                        && let Ok(Some(lease)) = read_lease(&root)
                    {
                        let _ = here.serve(&lease);
                    }
                }
                Ok(Some(lease)) if lease.machine != here.me().id => {
                    let to = here
                        .machine(&lease.machine)
                        .map_or(lease.machine.as_str(), |m| &m.name);
                    say(&format!("the agent moves to {to} ({})", lease.why));
                    flag.store(true, Ordering::SeqCst);
                    return;
                }
                Ok(Some(lease)) => {
                    let away =
                        |m: &Machine| here.pulled_ago(m).is_none_or(|ago| ago > here.tick(2));
                    if here.others().any(away) {
                        let _ = swap(&root, Some(&lease), &lease);
                    }
                }
                Err(_) => {}
            }
        }
    });
    lost
}

/// Doctor's line on the holder: whether another machine could take over now. `None` when the
/// agent runs on one machine.
pub(crate) fn standbys(root: &Path) -> Option<Value> {
    let here = Here::open(root).ok()??;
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

/// What a command does on a machine of a replicated agent before its bundle is opened: the lease
/// commands answer here, `up` waits for the lease, and a standby refuses anything that would
/// write its copy or speak as the agent. `None` lets the command go on.
pub(crate) fn before(p: &Parsed, root: &Path) -> Option<ExecResult> {
    let command = p.command.as_str();
    match command {
        "lease" => return Some(show(root)),
        "lease move" => return Some(move_to(p, root)),
        "up" if has(p, "foreground") => {
            return wait_for_lease(root).err().map(|why| {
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
            let role = if i == here.at {
                Ok(Role::read(root))
            } else {
                here.ask(m, "cat \"$B/state/lease.json\"", SHORT)
                    .and_then(|t| serde_json::from_str::<Role>(&t).map_err(|e| e.to_string()))
            };
            let holds = holder == Some(m.id.as_str());
            let level = role.as_ref().ok().filter(|r| r.synced_at_ms > 0).map(|r| now_ms().saturating_sub(r.synced_at_ms) / 1000);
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
    let runs = holder
        .and_then(|id| here.machine(id).ok())
        .map_or("no machine yet", |m| &m.name);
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
    if lease.machine != to.id {
        let role = if at == here.at {
            Ok(Role::read(root))
        } else {
            here.ask(to, "cat \"$B/state/lease.json\"", SHORT)
                .and_then(|t| serde_json::from_str::<Role>(&t).map_err(|e| e.to_string()))
        };
        let level =
            role.map(|r| r.synced_at_ms + 2 * here.roster.takeover_seconds * 1000 > now_ms());
        if level != Ok(true) {
            return fail(
                format!("{} has no recent copy of the agent's state", to.name),
                "see `ouro-v2 lease` for what is in the way there",
            );
        }
        if let Err(why) = hand_over(root, Some(&lease), to, "moved by hand") {
            return fail(why, "run `ouro-v2 lease`, then try again");
        }
    }
    // Done once the new machine says it runs the agent.
    let started = Instant::now();
    let holds = loop {
        let role = if at == here.at {
            Role::read(root)
        } else {
            here.ask(to, "cat \"$B/state/lease.json\"", SHORT)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default()
        };
        if role.holder || started.elapsed() > DRAIN + SHORT {
            break role.holder;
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
    for new in [holder, me] {
        match list.iter_mut().find(|m| m["machineId"] == new["machineId"]) {
            Some(known) => {
                for (key, value) in new.as_object().into_iter().flatten() {
                    known[key] = value.clone();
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
    if !Role::read(&root).holder {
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
    if let Err(out) = model_for(p, &daemon, LaneName::Outward, stdin) {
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
    for sense in unserved(&value, &home, &root) {
        cannot
            .entry(sense)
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
