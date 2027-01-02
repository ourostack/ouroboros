//! One machine's current daemon run and most recent interruption. The descriptor is not
//! evidence of a crash: a normal launchd stop leaves it behind too.

use crate::heart::copies::chat_session;
use crate::heart::hand_off::job_in;
use crate::{Daemon, DaemonError, Result};
use ouro_arc::{ArcStore, format_iso8601_utc};
use ouro_core::{Clock, SystemClock, Trust};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

const RECORD: &str = "state/daemon-run.json";
const PANIC: &str = "state/daemon-panic.json";
/// What `ouro-v2 mind` says of a frozen daemon as it kills it.
const FROZEN: &str = "state/daemon-frozen.json";
/// Held while the daemon runs. Its modification time says when the daemon was last seen running,
/// which is all a kill leaves behind.
const LOCK: &str = "state/daemon-running.lock";
/// 10 s: Claude 2026-12-27, close enough to say when a killed daemon stopped, and one timestamp
/// write each time; guess.
const SEEN_EVERY_MS: u64 = 10_000;
/// 5 s: Claude 2026-12-27, far longer than a stopping daemon holds the lock once asked, and well
/// inside the 25 s `up` waits for an answer. Past it the daemon starts without this record; guess.
const OUTGOING_WAIT: Duration = Duration::from_secs(5);
/// How often a thread of its own looks whether the daemon was told to stop.
/// 10 ms: Copilot 2026-12-31, soon enough to be written well before a kill 5 s later
/// (ouroboros#5904); guess.
#[cfg(unix)]
const STOP_LOOK_EVERY: Duration = Duration::from_millis(10);

#[derive(Clone, Deserialize, Serialize)]
struct Run {
    id: u64,
    pid: u32,
    started_at_ms: u64,
    panic_at_ms: Option<u64>,
    /// The source line that panicked. Its words go only to the daemon's log.
    panic_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frozen: Option<Frozen>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Frozen {
    run: u64,
    /// When it was first found frozen. It may have been so a little before.
    since_ms: u64,
    stopped_at_ms: u64,
    why: String,
}

impl Frozen {
    /// Whether the daemon ran on after this note, because the kill it announced never came.
    fn outlived(&self, last_seen_at_ms: u64) -> bool {
        last_seen_at_ms > self.stopped_at_ms + SEEN_EVERY_MS
    }
}

/// When the daemon last touched its lock, or 0.
fn last_touched_ms(root: &Path) -> u64 {
    std::fs::metadata(root.join(LOCK))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |at| at.as_millis() as u64)
}

/// Says why the daemon running as `pid` is about to be killed, for the next start to tell the
/// agent. Returns whether it wrote that: not for a daemon that isn't recorded, nor for one an
/// earlier kill already stopped, whose note stands.
pub fn note_frozen(root: &Path, pid: u32, since_ms: u64, why: &str) -> io::Result<bool> {
    let record = read::<Record>(&root.join(RECORD))?.unwrap_or_default();
    let Some(run) = record.active.filter(|run| run.pid == pid) else {
        return Ok(false);
    };
    // One that can't be read is replaced.
    if let Ok(Some(earlier)) = read::<Frozen>(&root.join(FROZEN))
        && earlier.run == run.id
        && !earlier.outlived(last_touched_ms(root))
    {
        return Ok(false);
    }
    let frozen = Frozen {
        run: run.id,
        since_ms,
        stopped_at_ms: SystemClock.now_ms(),
        why: why.to_owned(),
    };
    save(root, FROZEN, &frozen).map(|()| true)
}

/// Takes back the note [`note_frozen`] wrote, when the daemon could not be killed.
pub fn forget_frozen(root: &Path) -> io::Result<()> {
    match std::fs::remove_file(root.join(FROZEN)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Interruption {
    run: Run,
    /// When a run that left no reason was last seen, to within [`SEEN_EVERY_MS`].
    last_seen_at_ms: Option<u64>,
    restarted_at_ms: Option<u64>,
}

fn duration(ms: u64) -> String {
    let s = ms.div_ceil(1000);
    match s {
        0..=119 => format!("{s}s"),
        120..=7199 => format!("{}m", s / 60),
        7200..=172_799 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}

impl Interruption {
    fn new(root: &Path, mut run: Run, restarted_at_ms: Option<u64>) -> Self {
        let touched = last_touched_ms(root);
        // One that outlived its note ended otherwise.
        run.frozen =
            (run.frozen).filter(|frozen| run.panic_at_ms.is_none() && !frozen.outlived(touched));
        let last_seen_at_ms = (run.panic_at_ms.is_none() && run.frozen.is_none())
            .then(|| touched.max(run.started_at_ms));
        Self {
            run,
            last_seen_at_ms,
            restarted_at_ms,
        }
    }

    /// The longest it can have been: a build that keeps no record may have run in between. The time
    /// it was frozen comes on top.
    fn downtime_ms(&self) -> Option<u64> {
        let frozen = self.run.frozen.as_ref().map(|frozen| frozen.stopped_at_ms);
        self.restarted_at_ms?
            .checked_sub(self.run.panic_at_ms.or(frozen).or(self.last_seen_at_ms)?)
    }

    fn summary(&self) -> String {
        let stop = match (self.run.panic_at_ms, &self.run.frozen) {
            (Some(at), _) => format!(
                "The daemon panicked at {}{}. Its log has the panic's message.",
                format_iso8601_utc(at),
                (self.run.panic_at.as_ref()).map_or_else(String::new, |at| format!(", in {at}"))
            ),
            (None, Some(frozen)) => format!(
                "The daemon froze ({}). `ouro-v2 mind` first found it so at {} and stopped it at {}, \
                 frozen for at least {}.",
                frozen.why,
                format_iso8601_utc(frozen.since_ms),
                format_iso8601_utc(frozen.stopped_at_ms),
                duration(frozen.stopped_at_ms.saturating_sub(frozen.since_ms))
            ),
            (None, None) => format!(
                "The daemon stopped without a clean exit; no reason recorded, as after a kill, a \
                 power cut{}. It was last seen running at {}.",
                // Windows ends a daemon at sign-out and shutdown without asking it to stop.
                if cfg!(windows) {
                    " or Windows shutting down"
                } else {
                    " or a fatal signal"
                },
                format_iso8601_utc(self.last_seen_at_ms.unwrap_or(self.run.started_at_ms))
            ),
        };
        let restart = match (self.restarted_at_ms, self.downtime_ms()) {
            (None, _) => "No restart recorded since.".into(),
            (Some(at), None) => format!("It restarted at {}.", format_iso8601_utc(at)),
            (Some(at), Some(down)) => format!(
                "It restarted at {}, down for at most {}.",
                format_iso8601_utc(at),
                duration(down)
            ),
        };
        format!("{stop} {restart}")
    }

    fn status(&self) -> Value {
        let frozen = self.run.frozen.as_ref();
        json!({
            "started_at_ms": self.run.started_at_ms,
            "stopped_at_ms": self.run.panic_at_ms.or(frozen.map(|frozen| frozen.stopped_at_ms)),
            "frozen_since_ms": frozen.map(|frozen| frozen.since_ms),
            "last_seen_at_ms": self.last_seen_at_ms,
            "restarted_at_ms": self.restarted_at_ms,
            "reason": self.run.panic_at_ms.map(|_| "panic").or(frozen.map(|_| "frozen")),
            "panic_at": self.run.panic_at,
            "downtime_ms": self.downtime_ms(),
            "summary": self.summary(),
        })
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Record {
    active: Option<Run>,
    last: Option<Interruption>,
    seen_panic: Option<u64>,
    /// The panic of a start that never served, when no start has reported it yet.
    #[serde(skip)]
    panicked: Option<Run>,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid daemon exit evidence")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn save(root: &Path, path: &str, value: &impl Serialize) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(root.join("state"))?;
    serde_json::to_writer(&mut file, value)?;
    file.as_file().sync_all()?;
    replace(file, &root.join(path))
}

/// Puts `file` at `path`. Windows refuses while a `status` has the old file open, which is over
/// in a moment.
pub(crate) fn replace(mut file: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    let mut tries = 0;
    while let Err(e) = file.persist(path) {
        // 5 tries, 20 ms apart: Claude 2026-12-27, far longer than reading a small file; guess.
        tries += 1;
        if tries == 5 {
            return Err(e.error);
        }
        file = e.file;
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

impl Record {
    fn read(root: &Path) -> io::Result<Self> {
        let mut record = read::<Self>(&root.join(RECORD))?.unwrap_or_default();
        // A panic may interrupt the clean-stop write itself. Only the fatal hook writes
        // this separate note; only the next successful start acknowledges its id.
        if let Some(panic) = read::<Run>(&root.join(PANIC))?
            && Some(panic.id) != record.seen_panic
        {
            record.seen_panic = Some(panic.id);
            match &mut record.active {
                Some(run) if run.id == panic.id => *run = panic,
                _ => record.panicked = Some(panic),
            }
        }
        if let Some(run) = &mut record.active
            && let Some(frozen) = read::<Frozen>(&root.join(FROZEN))?
            && frozen.run == run.id
        {
            run.frozen = Some(frozen);
        }
        Ok(record)
    }
}

struct StoppedProbe(File);

impl StoppedProbe {
    fn acquire(lock: File) -> io::Result<Option<Self>> {
        match lock.try_lock_shared() {
            Ok(()) => Ok(Some(Self(lock))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

impl Drop for StoppedProbe {
    fn drop(&mut self) {
        // A fork can retain a copy of the description after this status read.
        let _ = self.0.unlock();
    }
}

fn latest(root: &Path) -> io::Result<Option<Interruption>> {
    // Windows won't let a reader inspect an exclusively locked file. Lock beside the
    // record, not on it, and never create either file for a status request.
    let lock = match File::open(root.join(LOCK)) {
        Ok(lock) => lock,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    latest_with_lock(root, lock)
}

fn latest_with_lock(root: &Path, lock: File) -> io::Result<Option<Interruption>> {
    let stopped = StoppedProbe::acquire(lock)?;
    let record = Record::read(root)?;
    // During startup the lock can already belong to the replacement, while the
    // record still names the process that died.
    let died = record.panicked.or_else(|| {
        (record.active).filter(|run| {
            stopped.is_some()
                || run.panic_at_ms.is_some()
                || !ouro_core::turn::is_os_pid_alive(run.pid)
        })
    });
    if let Some(run) = died {
        return Ok(Some(Interruption::new(root, run, None)));
    }
    Ok(record.last)
}

/// Only `up --foreground` owns a process. In-process servers and one-off commands don't
/// install panic hooks, take the run lock or deliver notices.
pub(crate) struct Foreground {
    root: PathBuf,
    lock: ForegroundLock,
    run: Run,
    /// The sessions whose turns the run before this one left unfinished.
    cut_off: OnceLock<Vec<String>>,
    serving: OnceLock<Record>,
    seen_at_ms: AtomicU64,
    /// Whether the record says this run was asked to stop, or never will.
    stop_noted: Mutex<bool>,
    finished: OnceLock<()>,
}

struct ForegroundLock(File);

impl Drop for ForegroundLock {
    fn drop(&mut self) {
        // A fork can retain a copy during setup or beyond the foreground's lifetime.
        let _ = self.0.unlock();
    }
}

impl Foreground {
    fn prepare(
        root: &Path,
        lock: ForegroundLock,
        run: impl FnOnce() -> io::Result<Run>,
    ) -> io::Result<Arc<Self>> {
        // This start may panic too, and there is one panic file. Keep what it says of a run that
        // served.
        if let Ok(record) = Record::read(root)
            && record.panicked.is_none()
            && record
                .active
                .as_ref()
                .is_some_and(|run| run.panic_at_ms.is_some())
        {
            save(root, RECORD, &record)?;
        }
        Ok(Arc::new(Self {
            root: root.to_owned(),
            lock,
            run: run()?,
            serving: OnceLock::new(),
            cut_off: OnceLock::new(),
            seen_at_ms: AtomicU64::new(0),
            stop_noted: Mutex::new(false),
            finished: OnceLock::new(),
        }))
    }

    fn watch(self: &Arc<Self>) {
        let active = Arc::downgrade(self);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if ouro_core::panics::caught() {
                return previous(info);
            }
            // The time and place first, for the next start. Then the usual report, whose words
            // may be private, goes to the daemon's own log.
            if let Some(active) = active.upgrade()
                && active.finished.get().is_none()
            {
                let panic = Run {
                    panic_at_ms: Some(SystemClock.now_ms()),
                    panic_at: info.location().map(|l| {
                        // A dependency's path starts with the builder's home folder.
                        let file = l.file();
                        let file = file.rsplit_once(".cargo").map_or(file, |(_, rest)| rest);
                        format!("{file}:{}", l.line())
                    }),
                    ..active.run.clone()
                };
                if let Err(e) = save(&active.root, PANIC, &panic) {
                    let _ = writeln!(io::stderr(), "cannot save the panic in {PANIC}: {e}");
                }
            }
            previous(info);
            std::process::abort();
        }));
    }

    /// Records that this run was asked to stop, so its end is no interruption, and answers whether
    /// that is settled. One that fails is tried again at the next call, until the `last`: after
    /// that the record is the next daemon's.
    fn note_stop(&self, last: bool) -> io::Result<bool> {
        let mut noted = self
            .stop_noted
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *noted {
            return Ok(true);
        }
        let saved = self.serving.get().map_or(Ok(false), |record| {
            let stopped = Record {
                active: None,
                ..record.clone()
            };
            save(&self.root, RECORD, &stopped).map(|()| true)
        });
        *noted = last || matches!(saved, Ok(true));
        saved
    }
}

impl Daemon {
    /// Arm fatal reporting before starting workers. Ordinary startup refusals leave
    /// the previous record untouched. Trouble with this record never stops a daemon starting.
    pub fn watch_for_exit(&mut self) {
        match self.foreground() {
            Ok(foreground) => {
                foreground.watch();
                self.foreground = Some(foreground);
            }
            Err(e) => {
                let _ = writeln!(
                    io::stderr(),
                    "this run won't be recorded, so nothing will say how it ends: {LOCK}: {e}"
                );
            }
        }
    }

    /// Has a stop wait for the daemon's loop ([`ouro_sandbox::stop_if_told`]), and records that it
    /// was asked for at once: the loop may be busy for longer than launchd waits before it kills.
    pub fn watch_for_stop(&self) {
        ouro_sandbox::watch_for_stop();
        #[cfg(unix)]
        if let Some(active) = self.foreground.clone() {
            std::thread::spawn(move || {
                while active.finished.get().is_none() {
                    // What keeps it from being written is said when the run finishes.
                    if ouro_sandbox::told_to_stop() && matches!(active.note_stop(false), Ok(true)) {
                        return;
                    }
                    std::thread::sleep(STOP_LOOK_EVERY);
                }
            });
        }
    }

    fn foreground(&self) -> io::Result<Arc<Foreground>> {
        let root = self.bundle().root();
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(LOCK))?;
        // Let an outgoing process say that it stopped cleanly.
        let give_up = Instant::now() + OUTGOING_WAIT;
        while let Err(e) = lock.try_lock() {
            match e {
                std::fs::TryLockError::WouldBlock if Instant::now() < give_up => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                e => return Err(e.into()),
            }
        }
        let lock = ForegroundLock(lock);
        Foreground::prepare(root, lock, || {
            Ok(Run {
                id: getrandom::u64().map_err(|e| io::Error::other(e.to_string()))?,
                pid: std::process::id(),
                started_at_ms: self.clock().now_ms(),
                panic_at_ms: None,
                panic_at: None,
                frozen: None,
            })
        })
    }

    /// Tells the agent of an interruption, then records this run in its place.
    pub(crate) fn begin_run(&self, started_at_ms: u64) {
        if let Some(foreground) = &self.foreground
            && let Err(e) = self.record_run(foreground, started_at_ms)
        {
            let _ = writeln!(io::stderr(), "cannot record this run in {RECORD}: {e}");
        }
    }

    /// Notes the sessions whose turns the last run left unfinished, for the task that tells of it.
    /// Call it before anything here goes on with such a turn or learns that another copy
    /// finished it.
    pub(crate) fn note_cut_off(&self) {
        if let Some(foreground) = &self.foreground {
            self.cut_off_sessions(foreground);
        }
    }

    fn cut_off_sessions<'f>(&self, foreground: &'f Foreground) -> &'f [String] {
        foreground.cut_off.get_or_init(|| {
            self.unfinished_sessions().unwrap_or_else(|e| {
                let _ = writeln!(io::stderr(), "cannot read which turns were cut off: {e}");
                Vec::new()
            })
        })
    }

    fn unfinished_sessions(&self) -> Result<Vec<String>> {
        let arc = self.arc_store()?;
        let elsewhere = arc.elsewhere();
        let found = RefCell::new(BTreeSet::new());
        // It only looks: a turn that isn't claimed stays as it is.
        arc.recover_incomplete_where(u32::MAX, |t| {
            let began = t.attempts > 0 && t.last_error.is_none();
            if began && !elsewhere(t.machine_id.as_deref()) {
                let session = t.payload["session"].as_str().map(str::to_string);
                let chat = || {
                    let params = serde_json::from_value(t.payload["params"].clone()).ok()?;
                    Some(chat_session(&params))
                };
                found.borrow_mut().extend(session.or_else(chat));
            }
            false
        })?;
        Ok(found.into_inner().into_iter().collect())
    }

    /// What other copies sent from the sessions an interruption cut off, for the turn in `session`
    /// when it is of the task that tells of it. It looks for work left half done, and a send
    /// from another machine is in no record of its own (#6454).
    pub(crate) fn sends_from_cut_off(&self, arc: &ArcStore, session: &str) -> Option<String> {
        let copies = self.copies()?;
        let task = arc.get_scheduled_task(job_in(session)?).ok()??.body;
        let sent = task.cut_off_sessions.iter().filter_map(|at| {
            let sessions = [at.as_str(), &self.canonical_session(at)];
            copies.sends_made_from(&sessions, &format!("{at}, which the interruption cut off,"))
        });
        let sent: Vec<String> = sent.collect();
        (!sent.is_empty()).then(|| sent.join("\n"))
    }

    fn record_run(&self, foreground: &Foreground, started_at_ms: u64) -> Result<()> {
        let root = &foreground.root;
        let mut record = match Record::read(root) {
            // Nothing can be read from it, now or at any later start.
            Err(e) if e.kind() == ErrorKind::InvalidData => {
                let _ = writeln!(io::stderr(), "dropped {RECORD}, {PANIC} and {FROZEN}: {e}");
                for path in [RECORD, PANIC, FROZEN] {
                    let _ = std::fs::remove_file(root.join(path));
                }
                Record::default()
            }
            read => read.map_err(|e| DaemonError::ControlApi(e.to_string()))?,
        };
        let cut_off = self.cut_off_sessions(foreground);
        // Both, when a daemon died and the start after it panicked.
        for run in [record.active.take(), record.panicked.take()] {
            let Some(run) = run else { continue };
            let id = format!("daemon-interruption-{:016x}", run.id);
            let interruption = Interruption::new(root, run, Some(started_at_ms));
            // Queue before replacing the marker. Retrying after a failure in between
            // finds the same private one-shot, even if the scheduler already ran it.
            let (title, prompt) = ("Daemon interruption".into(), interruption.summary());
            let (trust, now_ms) = (Trust::Family.as_str(), self.clock().now_ms());
            let mut task = (self.arc_store()?).wake_task(id, title, prompt, trust, now_ms);
            task.cut_off_sessions = cut_off.to_vec();
            self.wake_agent_for("", &task)?;
            record.last = Some(interruption);
        }
        // One that was told to stop while it started is no run to miss.
        record.active = (!ouro_sandbox::told_to_stop()).then(|| foreground.run.clone());
        save(root, RECORD, &record).map_err(|e| DaemonError::ControlApi(e.to_string()))?;
        let _ = foreground.serving.set(record);
        Ok(())
    }

    /// Notes that the daemon still runs, so a kill's time is known. Call it often.
    pub fn seen_running(&self) {
        if let Some(active) = &self.foreground
            && active.serving.get().is_some()
        {
            let now = SystemClock.now_ms();
            // Either way round, since a clock can be set back.
            if active.seen_at_ms.load(Ordering::Relaxed).abs_diff(now) >= SEEN_EVERY_MS {
                active.seen_at_ms.store(now, Ordering::Relaxed);
                let _ = (active.lock.0).set_modified(UNIX_EPOCH + Duration::from_millis(now));
            }
        }
    }

    /// Called as soon as the daemon is asked to stop: what its cleanup does isn't an interruption.
    pub fn finish_run(&self) {
        if let Some(active) = &self.foreground {
            active.finished.get_or_init(|| {
                if let Err(e) = active.note_stop(true) {
                    let _ = writeln!(
                        io::stderr(),
                        "Could not record the daemon exit in {RECORD}: {e}"
                    );
                }
                if let Err(e) = active.lock.0.unlock() {
                    let _ = writeln!(io::stderr(), "Could not release {LOCK}: {e}");
                }
            });
        }
    }

    pub fn add_last_interruption(&self, status: &mut Value) {
        match latest(self.bundle().root()) {
            Ok(Some(last)) => status["last_interruption"] = last.status(),
            Ok(None) => {}
            Err(e) => {
                status["last_interruption_error"] = json!(format!("Cannot read {RECORD}: {e}"))
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("state")).unwrap();
        File::create(root.path().join(LOCK)).unwrap();
        root
    }

    fn open(root: &Path) -> File {
        File::options()
            .read(true)
            .write(true)
            .open(root.join(LOCK))
            .unwrap()
    }

    fn assert_excluded(file: &File) {
        assert!(matches!(
            file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
    }

    fn active_record() -> Record {
        Record {
            active: Some(Run {
                id: 1,
                pid: std::process::id(),
                started_at_ms: 1,
                panic_at_ms: None,
                panic_at: None,
                frozen: None,
            }),
            ..Record::default()
        }
    }

    #[test]
    fn a_stop_that_could_not_be_written_is_written_later_but_never_after_the_last_try() {
        let root = fixture();
        let path = root.path().join(RECORD);
        let run = || Ok(active_record().active.unwrap());
        let lock = ForegroundLock(open(root.path()));
        let foreground = Foreground::prepare(root.path(), lock, run).unwrap();
        // Nothing to settle before it serves.
        assert!(!foreground.note_stop(false).unwrap());
        let _ = foreground.serving.set(active_record());

        std::fs::create_dir_all(path.join("in the way")).unwrap();
        assert!(foreground.note_stop(false).is_err());
        std::fs::remove_dir_all(&path).unwrap();
        assert!(foreground.note_stop(false).unwrap());
        assert!(Record::read(root.path()).unwrap().active.is_none());

        // From here on the record is the next daemon's.
        save(root.path(), RECORD, &active_record()).unwrap();
        assert!(foreground.note_stop(true).unwrap());
        assert!(Record::read(root.path()).unwrap().active.is_some());
    }

    #[test]
    fn foreground_setup_and_drop_release_with_copied_files_retained() {
        for failure in [false, true] {
            let root = fixture();
            let file = open(root.path());
            file.try_lock().unwrap();
            let copy = file.try_clone().unwrap();
            let lock = ForegroundLock(file);
            let observer = open(root.path());
            assert_excluded(&observer);
            let foreground = Foreground::prepare(root.path(), lock, || {
                assert_excluded(&observer);
                if failure {
                    return Err(io::Error::other("synthetic run identity failure"));
                }
                Ok(active_record().active.unwrap())
            });
            if failure {
                assert!(foreground.is_err());
            } else {
                let foreground = foreground.unwrap();
                assert_excluded(&observer);
                drop(foreground);
            }
            observer.try_lock().unwrap();
            drop(copy);
            let contender = open(root.path());
            assert_excluded(&contender);
            observer.unlock().unwrap();
            contender.try_lock().unwrap();
            contender.unlock().unwrap();
        }
    }

    #[test]
    fn stopped_probes_release_with_copied_files_retained() {
        let root = fixture();
        let first = StoppedProbe::acquire(open(root.path())).unwrap().unwrap();
        let first_copy = first.0.try_clone().unwrap();
        let second = StoppedProbe::acquire(open(root.path())).unwrap().unwrap();
        let second_copy = second.0.try_clone().unwrap();
        let observer = open(root.path());
        assert_excluded(&observer);
        let independent = fixture();
        let other = open(independent.path());
        other.try_lock().unwrap();
        other.unlock().unwrap();
        drop(first);
        assert_excluded(&observer);
        drop(second);
        observer.try_lock().unwrap();
        drop(first_copy);
        drop(second_copy);
        let contender = open(root.path());
        assert_excluded(&contender);
        observer.unlock().unwrap();
        contender.try_lock().unwrap();
        contender.unlock().unwrap();
    }

    #[test]
    fn latest_releases_copied_probe_on_success_and_read_errors() {
        for malformed in [None, Some(RECORD), Some(PANIC), Some(FROZEN)] {
            for active in [false, true] {
                let root = fixture();
                if active {
                    save(root.path(), RECORD, &active_record()).unwrap();
                }
                if let Some(path) = malformed {
                    std::fs::write(root.path().join(path), "invalid").unwrap();
                }
                let probe = open(root.path());
                let copy = probe.try_clone().unwrap();
                let result = latest_with_lock(root.path(), probe);
                if malformed.is_some_and(|path| path != FROZEN || active) {
                    assert!(result.is_err());
                } else {
                    assert_eq!(result.unwrap().is_some(), active);
                }
                let successor = open(root.path());
                successor.try_lock().unwrap();
                drop(copy);
                let observer = open(root.path());
                assert_excluded(&observer);
                successor.unlock().unwrap();
                observer.try_lock().unwrap();
                observer.unlock().unwrap();
            }
        }
    }

    #[test]
    fn refused_status_probe_never_unlocks_an_active_owner() {
        let root = fixture();
        save(root.path(), RECORD, &active_record()).unwrap();
        let owner = open(root.path());
        owner.try_lock().unwrap();
        assert!(latest(root.path()).unwrap().is_none());
        let observer = open(root.path());
        assert_excluded(&observer);
        std::fs::write(root.path().join(RECORD), "invalid").unwrap();
        assert!(latest(root.path()).is_err());
        assert_excluded(&observer);
        owner.unlock().unwrap();
        observer.try_lock().unwrap();
        observer.unlock().unwrap();
    }
}
