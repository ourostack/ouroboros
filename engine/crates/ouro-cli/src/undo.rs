//! `ouro-v2 undo-later`: a change that could cut the agent off is made with how to undo it, and is
//! undone unless someone confirms it. The undo is kept in the bundle and run by the job that looks
//! at the daemon every minute ([`crate::minder`]), so it needs neither the daemon nor whoever
//! asked for it, and a restart of the machine only delays it.

use crate::ax::OutcomeBuilder;
use crate::backup_cli::reply;
use crate::memory_cli::shell_word;
use crate::minder::{self, Starter};
use crate::{ExecResult, TOOL_NAME, failure};
use ouro_arc::{ArcStore, format_iso8601_utc};
use ouro_core::exec::OutputOnceEnded;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// How long a change stays unconfirmed, unless `--minutes` says.
// 5 min: the harness-overhaul plan's author, 12-25, for #4124, as a starting guess: long enough to
// restart and look, short enough to be cut off for; not measured.
const MINUTES: u64 = 5;
// 1 day: this lane for #4124 12-27, since a change nobody looks at for longer isn't being tried; a
// guess.
pub(crate) const MOST_MINUTES: u64 = 24 * 60;
// 5 min: this lane for #4124 12-27, above `ouro-v2 restart`, which some undos may still end with and
// which waits a minute for the daemon and then for its senses; a guess.
const RUNS_FOR: Duration = Duration::from_secs(5 * 60);
// 10 min: this lane for #4124 12-27, so a daemon someone takes down later isn't started for ever; a
// guess.
const STARTS_FOR_MS: u64 = 10 * 60_000;
// 7 days: this lane for #4124 12-27, so `keep` can say what became of a change from last week; a
// guess.
const REMEMBERED_MS: u64 = 7 * 24 * 60 * 60_000;
// 2 min: this lane for #4124 12-27, so a change is made before an older undo takes its undo along; a
// guess.
const CLOSE_MS: u64 = 2 * 60_000;

/// `state/undo.json`.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Kept {
    last: u64,
    undos: Vec<Undo>,
}

/// One change, and how to undo it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Undo {
    n: u64,
    what: String,
    /// May hold a login, so no message shows it.
    command: String,
    folder: PathBuf,
    env: Vec<(String, String)>,
    pub(crate) agent: String,
    pub(crate) armed_ms: u64,
    due_ms: u64,
    /// When the daemon that ran as it was set had started; 0 when none did.
    pub(crate) daemon: u64,
    pub(crate) starter: Option<Starter>,
    /// When the last run began.
    pub(crate) began: u64,
    /// Whether that run has no result yet.
    running: bool,
    /// When it last failed, and why.
    failed: Option<(u64, String)>,
    /// When a failed one is tried again: as long after a look's tries as they took, so one that
    /// hangs leaves the minder time to look at the daemon.
    again_ms: u64,
    /// Someone confirmed it while it ran, so a failure ends it.
    no_more: bool,
    end: Option<End>,
    /// Until when the daemon is started again after the undo.
    starts_until: Option<u64>,
    told_failed: bool,
    told_undone: bool,
    /// Older changes undone before this one, and so once more after it.
    undone_again: Vec<String>,
    /// Older changes undone before this one, which it may have brought back: something was changed
    /// since, which undoing them once more could take back.
    maybe_back: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
enum End {
    Kept(u64),
    Undone(u64),
}

impl Undo {
    /// A clock set back puts it off, by no more than its own time again.
    fn due(&self, now: u64) -> bool {
        let time = self.due_ms - self.armed_ms;
        let time_is_up = now >= self.due_ms || now + time < self.armed_ms;
        self.waits(now) && (time_is_up || self.failed.is_some())
    }

    /// Whether it has no end yet, and doesn't rest after a failure.
    fn waits(&self, now: u64) -> bool {
        let rests = self.again_ms.saturating_sub(now);
        let rests = rests > 0 && u128::from(rests) <= RUNS_FOR.as_millis();
        self.end.is_none() && !rests
    }

    pub(crate) fn undone(&self) -> bool {
        matches!(self.end, Some(End::Undone(_)))
    }

    /// Whether a run is under way. One cut off with the machine leaves its mark, and counts for as
    /// long as a run may take.
    fn runs(&self, now: u64) -> bool {
        let since = now.checked_sub(self.began);
        self.running && since.is_some_and(|ms| u128::from(ms) <= RUNS_FOR.as_millis())
    }

    /// One for `agent` whose undo began to run at `began`.
    #[cfg(all(test, unix))]
    pub(crate) fn ran(
        agent: &str,
        daemon: u64,
        starter: Starter,
        armed_ms: u64,
        began: u64,
    ) -> Self {
        Self {
            n: 1,
            what: String::new(),
            command: String::new(),
            folder: PathBuf::new(),
            env: Vec::new(),
            agent: agent.into(),
            armed_ms,
            due_ms: armed_ms,
            daemon,
            starter: Some(starter),
            began,
            running: false,
            failed: None,
            again_ms: 0,
            no_more: false,
            end: Some(End::Undone(began)),
            starts_until: None,
            told_failed: false,
            told_undone: false,
            undone_again: Vec::new(),
            maybe_back: Vec::new(),
        }
    }

    fn run(&self) -> Result<(), String> {
        // `output_by` sets a PATH of its own.
        let env = self.env.iter().map(|(key, value)| format!("{key}={value}"));
        let mut command = Command::new("/usr/bin/env");
        // Any user can read a process's arguments, and the command may hold a login.
        command
            .args(env)
            .args(["/bin/sh", "-c"])
            .arg("undo=$OURO_UNDO; unset OURO_UNDO; eval \"$undo\"")
            .env("OURO_UNDO", &self.command)
            .current_dir(&self.folder);
        let out = ouro_core::ouro_cli::output_by(&mut command, Some(Instant::now() + RUNS_FOR));
        let out = out.map_err(|e| match e.kind() {
            std::io::ErrorKind::TimedOut => {
                format!("it was still running after {} s", RUNS_FOR.as_secs())
            }
            _ => format!("it could not be run in {}: {e}", self.folder.display()),
        })?;
        if out.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&out.stderr);
        let last = said.lines().rev().find(|line| !line.trim().is_empty());
        let last = last.map_or(String::new(), |line| format!(": {}", line.trim()));
        let last = ouro_core::redact::SecretRedactor::new().redact(&last);
        Err(format!("it ended with {}{last}", out.status))
    }
}

fn file(bundle: &Path) -> PathBuf {
    bundle.join("state/undo.json")
}

struct UndoLock(std::fs::File);

impl UndoLock {
    fn wait(bundle: &Path) -> std::io::Result<Self> {
        let file = private(&bundle.join("state/undo.lock"), false)?;
        file.lock()?;
        Ok(Self(file))
    }
}

impl Drop for UndoLock {
    fn drop(&mut self) {
        // A fork can retain a copy of the description after this scope ends.
        let _ = self.0.unlock();
    }
}

/// Changes what is kept, with every other `ouro-v2` waiting meanwhile, so never for long.
fn with<T>(bundle: &Path, change: impl FnOnce(&mut Kept) -> T) -> Result<T, String> {
    let path = file(bundle);
    let io = |e: std::io::Error| format!("{} can't be written: {e}", path.display());
    let _lock = UndoLock::wait(bundle).map_err(io)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{} can't be read: {e}", path.display())),
    };
    let before: Kept = text.map_or(Ok(Kept::default()), |text| {
        serde_json::from_str(&text).map_err(|e| format!("{} can't be read: {e}", path.display()))
    })?;
    let mut kept = before.clone();
    let done = change(&mut kept);
    if kept != before {
        let new = bundle.join("state/undo.json.new");
        let mut to = private(&new, true).map_err(io)?;
        to.write_all(json!(kept).to_string().as_bytes())
            .and_then(|()| to.sync_all())
            .and_then(|()| std::fs::rename(&new, &path))
            .map_err(io)?;
    }
    Ok(done)
}

/// Opens a file only its owner can read.
fn private(path: &Path, empty: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(empty);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn one(kept: &mut Kept, n: u64) -> Option<&mut Undo> {
    kept.undos.iter_mut().find(|undo| undo.n == n)
}

/// What a look at the undos did, and the next step when something failed.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Undid {
    pub said: String,
    pub fix: Option<String>,
}

/// Undoes what nobody confirmed in time, then has `up` bring the daemon that ran before the change
/// back to what the undo left. `up` says what it had to do.
pub(crate) fn pass(
    bundle: &Path,
    now: &dyn Fn() -> u64,
    up: &dyn Fn(&Undo) -> Result<Option<&'static str>, String>,
) -> Option<Undid> {
    if !file(bundle).exists() {
        return None;
    }
    let mut did = Undid::default();
    let mut say = |said: String, fix: Option<String>| {
        let between = if did.said.is_empty() { "" } else { "; " };
        did.said = format!("{}{between}{said}", did.said);
        did.fix = did.fix.take().or(fix);
    };
    let ended = undo_due(bundle, now, &mut say)
        .and_then(|()| start_again(bundle, now, up, &mut say))
        .and_then(|()| tell_what_ended(bundle, now, &mut say));
    if let Err(why) = ended {
        let fix = "it holds each waiting undo's command: put it right, or run those by hand and move it away";
        say(why, Some(fix.into()));
    }
    (!did.said.is_empty()).then_some(did)
}

type Say<'a> = &'a mut dyn FnMut(String, Option<String>);

/// A change made later may build on the one before, so undoing one first undoes those set since. A
/// newer undo that fails holds none up: once it works, the older ones that ran meanwhile run again,
/// since it may have brought their changes back.
fn undo_due(bundle: &Path, now: &dyn Fn() -> u64, say: Say<'_>) -> Result<(), String> {
    let look = now();
    let mut tried = Vec::new();
    loop {
        // Marked before it starts, so a second look meanwhile leaves it alone.
        let next = with(bundle, |kept| {
            let at = now();
            // One that failed before leaves newer changes their own time.
            let mut due = kept.undos.iter().filter(|undo| undo.due(at));
            let oldest = due.find(|undo| undo.failed.is_none()).map(|undo| undo.n);
            let undo = kept.undos.iter_mut().rev().find(|undo| {
                let with_older = oldest.is_some_and(|oldest| undo.n > oldest) && undo.waits(at);
                (undo.due(at) || with_older) && !tried.contains(&undo.n)
            })?;
            if undo.runs(at) {
                return None;
            }
            (undo.began, undo.running) = (at, true);
            Some(undo.clone())
        })?;
        let Some(undo) = next else { return Ok(()) };
        let (n, what) = (undo.n, &undo.what);
        tried.push(n);
        let ran = undo.run();
        let last = with(bundle, |kept| {
            let undo = one(kept, n)?;
            let at = now();
            undo.running = false;
            let was_up = undo.daemon > 0 && undo.starter.is_some();
            // A failed one may have put back all that matters.
            if was_up && (ran.is_ok() || undo.failed.is_none()) {
                undo.starts_until = Some(at + STARTS_FOR_MS);
            }
            let (armed, last) = (undo.armed_ms, undo.no_more);
            match &ran {
                Ok(()) => {
                    undo.end = Some(End::Undone(at));
                    // A change set or confirmed since is one to leave alone.
                    let newest = kept.undos.iter().map(|undo| match undo.end {
                        Some(End::Kept(at)) => at.max(undo.armed_ms),
                        _ => undo.armed_ms,
                    });
                    let newest = newest.max();
                    let (mut again, mut back) = (Vec::new(), Vec::new());
                    for older in kept.undos.iter_mut().filter(|undo| undo.n < n) {
                        match older.end {
                            Some(End::Undone(ran)) if newest.is_some_and(|set| set >= ran) => {
                                if ran > armed {
                                    back.push(older.what.clone());
                                }
                            }
                            Some(End::Undone(ran)) if ran > armed => {
                                (older.end, older.failed) = (None, None);
                                (older.again_ms, older.no_more) = (0, false);
                                older.told_failed = false;
                                older.due_ms = older.due_ms.min(at);
                                again.push(older.what.clone());
                            }
                            _ => {}
                        }
                    }
                    if let Some(undo) = one(kept, n) {
                        (undo.undone_again, undo.maybe_back) = (again, back);
                    }
                }
                Err(why) => {
                    undo.failed = Some((at, why.clone()));
                    undo.end = last.then_some(End::Kept(at));
                    let most = u64::try_from(RUNS_FOR.as_millis()).unwrap_or(u64::MAX);
                    let rest = at.saturating_sub(look).min(most);
                    for undo in kept.undos.iter_mut().filter(|undo| undo.failed.is_some()) {
                        undo.again_ms = at + rest;
                    }
                }
            }
            Some(last)
        })?;
        match ran {
            Ok(()) => say(
                format!("nobody confirmed \"{what}\", so it was undone (undo {n})"),
                None,
            ),
            Err(why) => {
                let fix = if last == Some(true) {
                    "it was confirmed meanwhile, so it isn't tried again; check that the change still works".into()
                } else {
                    format!(
                        "the tries go on; put the change back by hand, or leave it as it is with `{}`",
                        keep_command(bundle, n)
                    )
                };
                say(
                    format!("undoing \"{what}\" failed (undo {n}): {why}"),
                    Some(fix),
                );
            }
        }
    }
}

fn start_again(
    bundle: &Path,
    now: &dyn Fn() -> u64,
    up: &dyn Fn(&Undo) -> Result<Option<&'static str>, String>,
    say: Say<'_>,
) -> Result<(), String> {
    for undo in with(bundle, |kept| kept.undos.clone())? {
        let Some(until) = undo.starts_until else {
            continue;
        };
        let back = if now() > until { Ok(None) } else { up(&undo) };
        match back {
            Ok(did) => {
                if let Some(did) = did {
                    say(did.into(), None);
                }
                with(bundle, |kept| {
                    if let Some(undo) = one(kept, undo.n) {
                        undo.starts_until = None;
                    }
                })?;
            }
            Err(why) => {
                let bundle = shell_word(&bundle.to_string_lossy());
                let fix = format!(
                    "the tries go on for 10 minutes; `{TOOL_NAME} up --bundle {bundle}` starts it by hand and says what stops it"
                );
                say(
                    format!("the daemon isn't back after undo {}: {why}", undo.n),
                    Some(fix),
                );
            }
        }
    }
    Ok(())
}

/// Someone takes the daemon down, so an undo that has run doesn't start it again. One that hasn't
/// still does: the `down` may be part of the change that went wrong.
pub(crate) fn stays_down(bundle: &Path) {
    if file(bundle).exists() {
        // One that can't be written is said at the minder's next look.
        let _ = with(bundle, |kept| {
            for undo in &mut kept.undos {
                let ran = undo.undone() || undo.failed.is_some();
                if undo.starts_until.take().is_some() || ran {
                    undo.starter = None;
                }
            }
        });
    }
}

fn tell_what_ended(bundle: &Path, now: &dyn Fn() -> u64, say: Say<'_>) -> Result<(), String> {
    for undo in with(bundle, |kept| kept.undos.clone())? {
        let undone = undo.undone() && !undo.told_undone;
        let fails = undo.end.is_none() && undo.failed.is_some() && !undo.told_failed;
        if !undone && !fails {
            continue;
        }
        if let Err(why) = tell(bundle, &undo, now()) {
            say(format!("the agent isn't told yet: {why}"), None);
            continue;
        }
        with(bundle, |kept| {
            if let Some(undo) = one(kept, undo.n) {
                undo.told_undone |= undone;
                undo.told_failed |= fails;
            }
        })?;
    }
    Ok(())
}

/// Leaves the agent a turn that says what became of its change, which its daemon starts once it
/// runs.
fn tell(bundle: &Path, undo: &Undo, now: u64) -> Result<(), String> {
    let (n, what) = (undo.n, &undo.what);
    let made = format!(
        "At {} you set an undo for a change that could cut you off: \"{what}\".",
        format_iso8601_utc(undo.armed_ms)
    );
    let failure = undo.failed.as_ref();
    let why_at = |at: u64| {
        if (undo.armed_ms..undo.due_ms).contains(&at) {
            "An older change was due to be undone because nobody confirmed it, and this one may build on that"
        } else {
            "Nobody confirmed it in time"
        }
    };
    let (kind, title, prompt) = if let Some(End::Undone(at)) = undo.end {
        let why = why_at(at);
        let at = format_iso8601_utc(at);
        let before = failure.map_or(String::new(), |(_, why)| {
            format!(" An earlier try had failed: {why}.")
        });
        let names = |changes: &[String]| format!("\"{}\"", changes.join("\", \""));
        let again = match undo.undone_again.as_slice() {
            [] => String::new(),
            older => format!(
                " That may have brought back older changes undone before it, so their undos run once more: {}.",
                names(older)
            ),
        };
        let back = match undo.maybe_back.as_slice() {
            [] => String::new(),
            older => format!(
                " That may have brought back older changes undone before it: {}. Their undos don't run again, because you have made changes since.",
                names(older)
            ),
        };
        (
            "undone",
            "A change was undone",
            format!(
                "{made} {why}, so it was undone at {at} (undo {n}).{before}{again}{back} Check that things are as they were. If the change was right and only the confirming was forgotten, make it again: run `{TOOL_NAME} undo-later` first, and once the change works, the `keep` command it prints."
            ),
        )
    } else {
        let (at, why) = failure.map_or((now, "unknown"), |(at, why)| (*at, why.as_str()));
        let due = why_at(at);
        let at = format_iso8601_utc(at);
        let next = format!(
            "It is tried again until it works. Put it back by hand, or clear what stops the undo. To leave the change as it is and end the tries, run `{}`.",
            keep_command(bundle, n)
        );
        (
            "failed",
            "A change could not be undone",
            format!("{made} {due}, and undoing it failed at {at} (undo {n}): {why}. {next}"),
        )
    };
    let store = ArcStore::open_bundle(bundle).map_err(|e| e.to_string())?;
    let when = failure
        .filter(|_| kind == "failed")
        .map_or(0, |(at, _)| *at);
    let id = format!("undo-{}-{n}-{kind}-{when}", undo.armed_ms);
    let there = store.get_scheduled_task(&id).map_err(|e| e.to_string())?;
    if there.is_some() {
        return Ok(());
    }
    let task = store.wake_task(id, title.into(), prompt, "family", now);
    let made = store.create_scheduled_task(&task);
    made.map(drop).map_err(|e| e.to_string())
}

fn keep_command(bundle: &Path, n: u64) -> String {
    let bundle = shell_word(&bundle.to_string_lossy());
    format!("{TOOL_NAME} undo-later keep {n} --bundle {bundle}")
}

type Set = (u64, u64, Option<(u64, Option<u64>)>);

/// A change to be undone, as `undo-later` is asked for it.
struct Asked<'a> {
    command: &'a str,
    what: &'a str,
    minutes: u64,
    agent: &'a str,
    daemon: Option<minder::Running>,
}

/// Keeps `asked` for the minder. Returns its number, when it is due, and the change made before it
/// that is undone next, with when unless it is being tried already.
fn set(bundle: &Path, asked: &Asked<'_>, now: u64) -> Result<Set, String> {
    // `-n` only reads the command, so it ends at once.
    let read = Command::new("/bin/sh")
        .args(["-n", "-c", asked.command])
        .output_once_ended()
        .map_err(|e| format!("/bin/sh can't be run: {e}"))?;
    if asked.command.trim().is_empty() || !read.status.success() {
        // What the shell says repeats the command, which may hold a login.
        return Err(
            "the undo isn't a command `/bin/sh` can read, so check its quotes and brackets".into(),
        );
    }
    let folder = std::env::current_dir().map_err(|e| format!("this folder can't be read: {e}"))?;
    let env = ["PATH", "OURO_AGENT_HOME"]
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), std::env::var(key).ok()?)))
        .collect();
    let due_ms = now + asked.minutes * 60_000;
    let (daemon, starter) = match &asked.daemon {
        Some((started, starter)) => (*started, starter.clone().ok()),
        None => (0, None),
    };
    with(bundle, |kept| {
        kept.undos.retain(|undo| match undo.end {
            Some(End::Kept(at) | End::Undone(at)) => now.saturating_sub(at) < REMEMBERED_MS,
            None => true,
        });
        let older = kept.undos.iter().filter(|undo| undo.end.is_none());
        let older = older.min_by_key(|undo| undo.due_ms);
        let close = kept.undos.iter().find(|undo| {
            undo.end.is_none() && undo.failed.is_none() && undo.due_ms <= now + CLOSE_MS
        });
        if let Some(close) = close {
            return Err(format!(
                "change {} (\"{}\") is about to be undone, at {}, and would take this one's undo along before the change is made; wait until it is undone, or if it works, run `{}`",
                close.n,
                close.what,
                format_iso8601_utc(close.due_ms),
                keep_command(bundle, close.n)
            ));
        }
        let older = older.map(|undo| (undo.n, undo.failed.is_none().then_some(undo.due_ms)));
        kept.last += 1;
        kept.undos.push(Undo {
            n: kept.last,
            what: asked.what.to_owned(),
            command: asked.command.to_owned(),
            folder,
            env,
            agent: asked.agent.to_owned(),
            armed_ms: now,
            due_ms,
            daemon,
            starter,
            began: 0,
            running: false,
            failed: None,
            again_ms: 0,
            no_more: false,
            end: None,
            starts_until: None,
            told_failed: false,
            told_undone: false,
            undone_again: Vec::new(),
            maybe_back: Vec::new(),
        });
        Ok((kept.last, due_ms, older))
    })?
}

fn listed(undos: &[&Undo]) -> String {
    let each = undos.iter().map(|undo| {
        let due = format_iso8601_utc(undo.due_ms);
        format!("{} (\"{}\", undone from {due})", undo.n, undo.what)
    });
    each.collect::<Vec<_>>().join(", ")
}

/// Confirms change `n`, or the only one that waits. Returns what it says.
fn keep(bundle: &Path, n: Option<u64>, now: u64) -> Result<String, String> {
    with(bundle, |kept| {
        let waiting: Vec<&Undo> = kept.undos.iter().filter(|u| u.end.is_none()).collect();
        let n = match (n, waiting.as_slice()) {
            (Some(n), _) => n,
            (None, [only]) => only.n,
            (None, []) => {
                let last = kept.undos.iter().max_by_key(|undo| undo.n);
                last.ok_or("no change waits to be confirmed")?.n
            }
            (None, several) => {
                return Err(format!(
                    "{} changes wait, so say which: {}",
                    several.len(),
                    listed(several)
                ));
            }
        };
        let others = match waiting.as_slice() {
            [] => "none waits".to_owned(),
            some => format!("these wait: {}", listed(some)),
        };
        let older: Vec<&Undo> = waiting.into_iter().filter(|undo| undo.n < n).collect();
        let older = if older.is_empty() {
            String::new()
        } else {
            format!(
                " Undoing an older change may undo it too, so confirm those as well once they work: {}.",
                listed(&older)
            )
        };
        let undo = one(kept, n).ok_or_else(|| format!("there is no change {n}; {others}"))?;
        let what = &undo.what;
        match undo.end {
            Some(End::Kept(at)) => Ok(format!(
                "\"{what}\" was confirmed already, at {}. It stays.",
                format_iso8601_utc(at)
            )),
            Some(End::Undone(at)) => Err(format!(
                "\"{what}\" was undone at {}, before anyone confirmed it",
                format_iso8601_utc(at)
            )),
            None if undo.runs(now) => {
                undo.no_more = true;
                Err(format!(
                    "\"{what}\" is being undone right now; if that fails, it isn't tried again, unless the machine goes off in the middle of it"
                ))
            }
            None => {
                undo.end = Some(End::Kept(now));
                Ok(format!("\"{what}\" stays. It won't be undone.{older}"))
            }
        }
    })?
}

/// `ouro-v2 undo-later keep [<number>]`.
pub(crate) fn keep_cli(bundle: &Path, n: Option<&str>) -> ExecResult {
    const NAME: &str = "undo-later keep";
    let kept = match n.map(str::parse::<u64>).transpose() {
        Err(_) => Err(format!("\"{}\" isn't a number", n.unwrap_or_default())),
        Ok(_) if !file(bundle).exists() => Err("no change waits to be confirmed".into()),
        Ok(n) => keep(bundle, n, minder::now_ms()),
    };
    match kept {
        Ok(said) => reply(OutcomeBuilder::done(NAME, &said), said),
        Err(why) => {
            let fix = format!(
                "`{TOOL_NAME} {NAME} <number>` confirms one that waits; one already undone has to be made again, after a new `{TOOL_NAME} undo-later`"
            );
            reply(failure(NAME, "undo_not_kept", why, fix), String::new())
        }
    }
}

/// `ouro-v2 undo-later "<command>" --what "<the change>"`.
pub(crate) fn command(bundle: &Path, undo: &str, what: &str, minutes: Option<&str>) -> ExecResult {
    const NAME: &str = "undo-later";
    let refuse = |code: &str, why: String, fix: String| {
        let why = format!("no undo is set, so don't make the change yet: {why}");
        reply(failure(NAME, code, why, fix), String::new())
    };
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return refuse(
            "unsupported_target",
            format!("`{TOOL_NAME} {NAME}` works only on macOS and Linux"),
            "make the change only if something else can put it back while you are cut off".into(),
        );
    }
    let minutes = minutes.and_then(|m| m.parse().ok()).unwrap_or(MINUTES);
    let done = minder::for_undo(bundle).and_then(|(agent, daemon, note)| {
        let asked = Asked {
            command: undo,
            what,
            minutes,
            agent: &agent,
            daemon,
        };
        let (n, due, older) = set(bundle, &asked, minder::now_ms())?;
        Ok((n, due, older, asked.daemon, note))
    });
    let (n, due, older, daemon, note) = match done {
        Ok(done) => done,
        Err(why) => {
            let fix = format!(
                "clear what it names, then run `{TOOL_NAME} {NAME}` again; without it, make the change only if something else can put it back while you are cut off"
            );
            return refuse("undo_not_set", why, fix);
        }
    };
    let (due, keep) = (format_iso8601_utc(due), keep_command(bundle, n));
    let left_down = match daemon {
        Some((_, Err(why))) => {
            format!(" The undo won't start or restart the daemon: {why}.")
        }
        _ => String::new(),
    };
    let with_older = older.map_or(String::new(), |(older, due)| {
        let when = due.map_or("is being tried again until it works".to_owned(), |due| {
            format!("runs from {}", format_iso8601_utc(due))
        });
        format!(
            " Change {older} waits too: unless it is confirmed its undo {when}, and that may undo this one."
        )
    });
    let said = format!(
        "Undo {n} is set. Make the change now, and once you have seen it work, run `{keep}`. Without that, \"{what}\" is undone about a minute after {due} at the latest, whether or not the daemon runs, and the agent is told.{note}{with_older}{left_down}"
    );
    let mut out = OutcomeBuilder::done(NAME, &said);
    out.data = Some(json!({"number": n, "due_at": due, "keep": keep}));
    reply(out, said)
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// 2027-01-15T08:00:00Z.
    const START: u64 = 1_800_000_000_000;

    /// An agent's bundle with a setting in it, on a clock of the test's.
    struct Agent {
        dir: tempfile::TempDir,
        now: Cell<u64>,
        /// Each time the daemon was to be started, when the one before had started.
        started: RefCell<Vec<u64>>,
        starts: Cell<Result<Option<&'static str>, &'static str>>,
    }

    impl Agent {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("state")).unwrap();
            let agent = Self {
                dir,
                now: Cell::new(START),
                started: RefCell::default(),
                starts: Cell::new(Ok(Some("a new one answers now"))),
            };
            agent.write("old");
            agent
        }

        fn setting(&self) -> PathBuf {
            self.dir.path().join("setting")
        }

        fn write(&self, value: &str) {
            std::fs::write(self.setting(), value).unwrap();
        }

        fn read(&self) -> String {
            std::fs::read_to_string(self.setting()).unwrap()
        }

        /// Sets an undo that writes `old`, and makes the change.
        fn change(&self, what: &str, old: &str) -> u64 {
            let to = shell_word(&self.setting().to_string_lossy());
            let n = self.set(what, &format!("printf {old} > {to}"));
            self.write(what);
            n
        }

        fn set(&self, what: &str, command: &str) -> u64 {
            let asked = Asked {
                command,
                what,
                minutes: MINUTES,
                agent: "nora",
                daemon: Some((7, Ok(Starter::Up))),
            };
            set(self.dir.path(), &asked, self.now.get()).unwrap().0
        }

        fn after(&self, minutes: u64) -> Option<Undid> {
            self.now.set(self.now.get() + minutes * 60_000);
            pass(self.dir.path(), &|| self.now.get(), &|undo| {
                self.started.borrow_mut().push(undo.daemon);
                self.starts.get().map_err(Into::into)
            })
        }

        fn keep(&self, n: Option<u64>) -> Result<String, String> {
            keep(self.dir.path(), n, self.now.get())
        }

        /// What the agent will be told, oldest first.
        fn told(&self) -> Vec<String> {
            let store = ArcStore::open_bundle(self.dir.path()).unwrap();
            let tasks = store.list_scheduled_tasks().unwrap();
            tasks.into_iter().map(|task| task.prompt).collect()
        }
    }

    #[test]
    fn undo_lock_releases_with_a_copied_file_retained() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        let owner = UndoLock::wait(dir.path()).unwrap();
        let copy = owner.0.try_clone().unwrap();
        let observer = private(&dir.path().join("state/undo.lock"), false).unwrap();
        assert!(matches!(
            observer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(owner);
        observer.try_lock().unwrap();
        drop(copy);
    }

    #[test]
    fn a_change_nobody_confirms_is_undone() {
        let agent = Agent::new();
        assert_eq!(agent.after(0), None, "nothing was ever set");
        agent.change("a new model", "old");
        assert_eq!(agent.after(4), None);
        assert_eq!(agent.read(), "a new model");

        let did = agent.after(1).unwrap();
        assert!(did.fix.is_none(), "{did:?}");
        assert_eq!(
            did.said,
            "nobody confirmed \"a new model\", so it was undone (undo 1); a new one answers now"
        );
        assert_eq!(agent.read(), "old");
        assert_eq!(*agent.started.borrow(), [7]);
        let told = agent.told();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("\"a new model\""), "{told:?}");
        assert!(
            told[0].contains("undone at 2027-01-15T08:05:00"),
            "{told:?}"
        );

        // Once only, and `keep` says it came too late.
        agent.write("something newer");
        assert_eq!(agent.after(1), None);
        assert_eq!(agent.read(), "something newer");
        assert_eq!(agent.told().len(), 1);
        let late = agent.keep(None).unwrap_err();
        assert!(late.contains("was undone at 2027-01-15T08:05:00"), "{late}");
    }

    #[test]
    fn a_confirmed_change_stays() {
        let agent = Agent::new();
        let n = agent.change("a new model", "old");
        agent.after(1);
        assert!(agent.keep(None).unwrap().contains("stays"));
        assert_eq!(agent.after(60), None);
        assert_eq!(agent.read(), "a new model");
        assert!(agent.told().is_empty());
        assert!(agent.keep(Some(n)).unwrap().contains("already"));
    }

    #[test]
    fn several_changes_are_undone_newest_first_and_kept_one_by_one() {
        let agent = Agent::new();
        agent.change("first", "old");
        agent.change("second", "first");
        let which = agent.keep(None).unwrap_err();
        assert!(which.contains("1 (\"first\""), "{which}");
        assert!(which.contains("2 (\"second\""), "{which}");
        assert!(agent.keep(Some(9)).unwrap_err().contains("no change 9"));
        agent.after(5);
        assert_eq!(agent.read(), "old");

        agent.change("third", "old");
        let fourth = agent.set("fourth", "exit 1");
        agent.keep(Some(fourth)).unwrap();
        let did = agent.after(5).unwrap();
        assert!(did.fix.is_none(), "{did:?}");
        assert_eq!(agent.read(), "old");
    }

    #[test]
    fn a_change_made_on_top_of_an_older_one_is_undone_with_it() {
        let agent = Agent::new();
        agent.change("first", "old");
        agent.after(2);
        agent.change("second", "first");
        // Only the first is due.
        let did = agent.after(3).unwrap();
        assert!(did.fix.is_none(), "{did:?}");
        assert_eq!(agent.read(), "old");
        assert_eq!(agent.after(2), None);
        assert_eq!(agent.read(), "old");
        assert!(
            agent
                .told()
                .iter()
                .any(|told| told.contains("\"second\". An older change was due")),
            "{:?}",
            agent.told()
        );

        // Confirming the newer one says what the older one may do to it.
        agent.change("third", "old");
        let fourth = agent.change("fourth", "third");
        let kept = agent.keep(Some(fourth)).unwrap();
        assert!(kept.contains("confirm those as well"), "{kept}");
    }

    #[test]
    fn a_newer_undo_that_fails_is_tried_again_and_leaves_the_older_change_undone() {
        let agent = Agent::new();
        agent.change("first", "old");
        let path = |name: &str| agent.dir.path().join(name);
        let word = |path: PathBuf| shell_word(&path.to_string_lossy());
        let (gate, to, rule) = (path("gate"), word(agent.setting()), path("rule"));
        // Puts back the older change's setting, and one of its own.
        let undo = format!(
            "cat {} && printf first > {to} && printf open > {}",
            word(gate.clone()),
            word(rule.clone())
        );
        agent.set("second", &undo);
        assert!(agent.after(5).unwrap().fix.is_some());
        assert_eq!(agent.read(), "old");
        std::fs::write(gate, "").unwrap();
        assert!(agent.after(1).unwrap().fix.is_none());
        assert_eq!(std::fs::read_to_string(rule).unwrap(), "open");
        assert_eq!(agent.read(), "old");
        assert_eq!(agent.after(1), None);
        let told = agent.told();
        assert_eq!(told.len(), 3, "{told:?}");
        assert!(
            told.iter()
                .any(|told| told.contains("run once more: \"first\"")),
            "{told:?}"
        );
    }

    #[test]
    fn a_change_confirmed_since_is_not_taken_back_by_an_older_undo() {
        let agent = Agent::new();
        agent.change("a new model", "old");
        let gate = agent.dir.path().join("gate");
        let cat = format!("cat {}", shell_word(&gate.to_string_lossy()));
        agent.set("a firewall rule", &cat);
        agent.after(5);
        assert_eq!(agent.read(), "old");
        agent.after(1);
        let third = agent.change("a new model", "old");
        assert!(agent.keep(Some(third)).unwrap().contains("stays"));
        std::fs::write(gate, "").unwrap();
        assert!(agent.after(1).unwrap().fix.is_none());
        assert_eq!(agent.after(1), None);
        assert_eq!(agent.read(), "a new model");
        let told = agent.told();
        assert!(
            told.iter()
                .any(|told| told.contains("brought back") && told.contains("don't run again")),
            "{told:?}"
        );
    }

    #[test]
    fn a_change_made_again_and_confirmed_under_its_first_undo_stays() {
        let agent = Agent::new();
        let path = |name: &str| agent.dir.path().join(name);
        let gated = |name: &str, then: &str| {
            format!(
                "cat {} && {then}",
                shell_word(&path(name).to_string_lossy())
            )
        };
        let to = shell_word(&agent.setting().to_string_lossy());
        agent.set("first", &gated("one", &format!("printf old > {to}")));
        agent.after(5);
        let second = agent.set("second", "true");
        agent.now.set(agent.now.get() + 1_000);
        agent.set("third", &gated("three", "true"));
        std::fs::write(path("one"), "").unwrap();
        agent.after(1);
        assert_eq!(agent.read(), "old");
        agent.write("second");
        assert!(agent.keep(Some(second)).unwrap().contains("stays"));
        std::fs::write(path("three"), "").unwrap();
        agent.after(5);
        assert_eq!(agent.after(1), None);
        assert_eq!(agent.read(), "second");
    }

    #[test]
    fn a_change_just_before_an_older_one_is_undone_is_put_off() {
        let agent = Agent::new();
        let n = agent.change("a new model", "old");
        agent.now.set(START + 4 * 60_000);
        let asked = Asked {
            command: "true",
            what: "a firewall rule",
            minutes: MINUTES,
            agent: "nora",
            daemon: None,
        };
        let why = set(agent.dir.path(), &asked, agent.now.get()).unwrap_err();
        assert!(why.contains("undo-later keep 1"), "{why}");
        agent.keep(Some(n)).unwrap();
        set(agent.dir.path(), &asked, agent.now.get()).unwrap();
    }

    #[test]
    fn an_undo_that_keeps_failing_leaves_a_newer_change_its_time() {
        let agent = Agent::new();
        agent.set("a new network", "exit 1");
        assert!(agent.after(5).unwrap().fix.is_some());
        let n = agent.change("a new model", "old");
        agent.after(4);
        assert_eq!(agent.read(), "a new model");
        assert!(agent.keep(Some(n)).unwrap().contains("stays"));
    }

    #[test]
    fn undos_that_hang_rest_together() {
        let agent = Agent::new();
        agent.set("a new network", "exit 1");
        agent.set("a new login", "exit 1");
        agent.now.set(START + 5 * 60_000);
        let look = || {
            // Five readings of the clock, 20 s apart: as when both tries take long.
            let readings = Cell::new(0);
            pass(
                agent.dir.path(),
                &|| {
                    readings.set(readings.get() + 1);
                    if readings.get() <= 5 {
                        agent.now.set(agent.now.get() + 20_000);
                    }
                    agent.now.get()
                },
                &|_| Ok(None),
            )
        };
        assert!(look().is_some());
        let kept = with(agent.dir.path(), |kept| kept.undos.clone()).unwrap();
        assert_eq!(kept[0].again_ms, kept[1].again_ms);
        assert!(kept[0].again_ms > agent.now.get());
        assert_eq!(agent.after(0), None);
    }

    #[test]
    fn a_failing_undo_rests_as_long_as_it_ran_and_can_be_ended_while_it_runs() {
        let agent = Agent::new();
        let runs = agent.dir.path().join("runs");
        let to = shell_word(&runs.to_string_lossy());
        agent.set("a new network", &format!("echo x >> {to}; exit 1"));
        let ran = || {
            std::fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count()
        };
        agent.after(5);
        assert_eq!(ran(), 1);
        // As a try leaves it that took three minutes.
        let again = agent.now.get() + 180_000;
        with(agent.dir.path(), |kept| kept.undos[0].again_ms = again).unwrap();
        assert_eq!(agent.after(2).map(|did| did.said), None);
        assert_eq!(ran(), 1);
        agent.after(1);
        assert_eq!(ran(), 2);

        // Confirmed while it runs: that run is the last.
        with(agent.dir.path(), |kept| kept.undos[0].running = true).unwrap();
        assert!(agent.keep(None).unwrap_err().contains("isn't tried again"));
        with(agent.dir.path(), |kept| kept.undos[0].running = false).unwrap();
        agent.after(1);
        assert_eq!(ran(), 3);
        assert_eq!(agent.after(1), None);
        assert_eq!(ran(), 3);
    }

    #[test]
    fn a_daemon_taken_down_after_the_undo_stays_down() {
        let agent = Agent::new();
        agent.starts.set(Err("it won't start"));
        agent.change("a new model", "old");
        // Before the undo it may be part of the change, so it doesn't count.
        stays_down(agent.dir.path());
        assert!(agent.after(5).unwrap().said.contains("it won't start"));
        stays_down(agent.dir.path());
        assert_eq!(agent.after(1), None);
        assert_eq!(agent.started.borrow().len(), 1);

        // Nor does one that has run and brought it back start it when it runs once more.
        let agent = Agent::new();
        agent.change("a new model", "old");
        assert!(agent.after(5).unwrap().fix.is_none());
        stays_down(agent.dir.path());
        let kept = with(agent.dir.path(), |kept| kept.undos.clone()).unwrap();
        assert!(kept.iter().all(|undo| undo.starter.is_none()), "{kept:?}");
    }

    #[test]
    fn an_undo_that_fails_says_so() {
        let agent = Agent::new();
        let missing = agent.dir.path().join("saved");
        let saved = shell_word(&missing.to_string_lossy());
        let to = shell_word(&agent.setting().to_string_lossy());
        agent.set("a new model", &format!("cp {saved} {to}"));
        agent.write("a new model");
        let did = agent.after(5).unwrap();
        assert!(did.fix.is_some(), "{did:?}");
        assert!(
            did.said.contains("undoing \"a new model\" failed"),
            "{did:?}"
        );
        assert!(did.said.contains("No such file"), "{did:?}");
        // Every look tries again and says so; the agent hears it once.
        assert!(agent.after(1).unwrap().fix.is_some());
        let told = agent.told();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("undoing it failed"), "{told:?}");
        assert!(told[0].contains("undo-later keep 1"), "{told:?}");

        std::fs::write(&missing, "old").unwrap();
        assert!(agent.after(1).unwrap().fix.is_none());
        assert_eq!(agent.read(), "old");
        let told = agent.told();
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[1].contains("An earlier try had failed"), "{told:?}");
    }

    #[test]
    fn a_running_undo_shows_no_login_to_other_users() {
        let agent = Agent::new();
        let seen = agent.dir.path().join("seen");
        let to = shell_word(&seen.to_string_lossy());
        agent.set(
            "a new key",
            &format!(": hunter2pass; ps -ww -o args= -p $$ > {to}; test -z \"$OURO_UNDO\""),
        );
        assert!(agent.after(5).unwrap().fix.is_none());
        let seen = std::fs::read_to_string(seen).unwrap();
        assert!(seen.contains("sh -c"), "{seen}");
        assert!(!seen.contains("hunter2pass"), "{seen}");
    }

    #[test]
    fn a_failure_shows_no_login() {
        let agent = Agent::new();
        let key = format!("ghp_{}", "a1B2c3".repeat(6));
        agent.set("a new key", &format!("echo 'refused {key}' >&2; exit 3"));
        let did = agent.after(5).unwrap();
        assert!(did.said.contains("refused"), "{did:?}");
        assert!(!did.said.contains(&key), "{did:?}");
        assert!(!agent.told()[0].contains(&key));
    }

    #[test]
    fn a_daemon_that_stays_down_is_tried_again_and_not_for_ever() {
        let agent = Agent::new();
        agent.starts.set(Err("it won't start"));
        agent.change("a new model", "old");
        assert!(agent.after(5).unwrap().fix.is_some());
        assert!(agent.after(1).unwrap().said.contains("it won't start"));
        assert_eq!(agent.after(10), None);
        assert_eq!(agent.started.borrow().len(), 2);
    }

    #[test]
    fn an_undo_cut_off_with_the_machine_runs_again() {
        let agent = Agent::new();
        agent.change("a new model", "old");
        agent.now.set(START + 5 * 60_000);
        with(agent.dir.path(), |kept| {
            (kept.undos[0].began, kept.undos[0].running) = (agent.now.get(), true);
        })
        .unwrap();
        assert_eq!(agent.after(1), None, "another look may be running it");
        assert!(agent.keep(None).unwrap_err().contains("right now"));
        assert!(agent.after(5).is_some());
        assert_eq!(agent.read(), "old");
    }

    #[test]
    fn a_clock_set_back_does_not_put_the_undo_off() {
        let agent = Agent::new();
        agent.change("a new clock", "old");
        // A small correction doesn't undo it before it is even made.
        agent.now.set(START - 2_000);
        assert_eq!(agent.after(0), None);
        agent.now.set(START - 86_400_000);
        assert!(agent.after(0).is_some());
        assert_eq!(agent.read(), "old");
    }

    #[test]
    fn a_file_that_cannot_be_read_is_said_and_left_as_it_is() {
        let agent = Agent::new();
        agent.change("a new model", "old");
        let kept = file(agent.dir.path());
        std::fs::write(&kept, "{").unwrap();
        let did = agent.after(5).unwrap();
        assert!(did.fix.is_some(), "{did:?}");
        assert!(did.said.contains("can't be read"), "{did:?}");
        assert!(agent.keep(None).is_err());
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "{");
    }

    #[test]
    fn a_command_the_shell_cannot_read_is_refused_and_the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let agent = Agent::new();
        let kept = file(agent.dir.path());
        let ask = |command| {
            let asked = Asked {
                command,
                what: "x",
                minutes: 1,
                agent: "nora",
                daemon: None,
            };
            set(agent.dir.path(), &asked, START)
        };
        for bad in ["echo 'x", " ", "curl -H \"token hunter2pass\" ) x"] {
            let why = ask(bad).unwrap_err();
            assert!(why.contains("isn't a command"), "{why}");
            assert!(!why.contains("hunter2pass"), "{why}");
        }
        assert!(!kept.exists());
        ask("true").unwrap();
        let mode = std::fs::metadata(kept).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
