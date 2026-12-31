//! What this user started, even when the copy never reached git. A machine may have several
//! bundles of the same agent, sharing one machine id and one note. Keep one fact per folder,
//! outside the folders, not a history and never a source of routing or takeover decisions.

use crate::doctor_report::Line;
use crate::test_copy;
use ouro_arc::format_iso8601_utc;
use ouro_core::ouro_cli::shell_word;
use ouro_core::telemetry::{EchoSink, Level, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{local_host_id, local_machine_id, read_local_machine_name};
use ouro_core::{Clock, SystemClock};
use ouro_daemon::heart::copies::{CANT_FETCH, NO_KEY, SILENT};
use ouro_daemon::{ControlClient, Daemon, DaemonDescriptor, heart::launchd};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod shared;
pub(crate) use shared::{Last, confirm_gone, last_word, note_id, only_late, told_of};

fn directory() -> io::Result<PathBuf> {
    crate::user_home_dir()
        .map(|home| home.join(".ouro-cli/copies"))
        .ok_or_else(|| io::Error::other("no home folder for the local copy inventory"))
}

fn file(root: &Path) -> io::Result<PathBuf> {
    let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
    Ok(directory()?.join(format!("{key:x}.json")))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Start {
    agent: String,
    bundle: PathBuf,
    machine: Option<String>,
    name: String,
    build: String,
    #[serde(default)]
    test_copy: bool,
    #[serde(default)]
    copy_id: String,
    #[serde(default)]
    start_warning: Option<String>,
    /// Its first start record is still on its way to the remote.
    #[serde(default)]
    sharing: bool,
    pid: u32,
    /// [`process_of`] that number at the start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process: Option<String>,
    started_ms: u64,
    last_seen_ms: u64,
    #[serde(skip_deserializing)]
    stopped_ms: Option<u64>,
    note_problem: Option<String>,
    failed_since_ms: Option<u64>,
}

/// How often a record is tried while Windows refuses it, [`PAUSE`] apart, so about a second. Lane
/// ouroboros-3913 chose both on 2026-12-28 (ourostack/ouroboros#4682), a guess: a record is a few
/// hundred bytes, and a person waits for `down` and doctor. Tries, not time, since a busy machine
/// may let a second go by between two of them.
const TRIES: u32 = 100;
const PAUSE: Duration = Duration::from_millis(10);

/// Whether Windows refuses a record, as it does for the moment in which another process replaces,
/// deletes or scans that file: ERROR_ACCESS_DENIED or ERROR_SHARING_VIOLATION.
fn refused(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32))
}

/// Does `step` on a record, again while it is refused. A daemon that stops and the `down` that
/// asked it to both write the stop. The other may be an older build, so nothing here counts on it
/// to wait its turn.
fn on_record<T>(mut step: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 1..TRIES {
        match step() {
            Err(e) if refused(&e) => std::thread::sleep(PAUSE),
            done => return done,
        }
    }
    step()
}

fn read(path: &Path) -> io::Result<Start> {
    on_record(|| read_once(path))
}

/// The records at `paths` that can be read, and what kept one from it. However many are refused,
/// they are waited for together.
fn read_all(mut paths: Vec<PathBuf>) -> (Vec<Start>, Option<io::Error>) {
    let (mut found, mut problem) = (Vec::new(), None);
    let named = |path: &Path, e: &io::Error| io::Error::other(format!("{}: {e}", path.display()));
    let mut last = PathBuf::new();
    let waited = on_record(|| {
        let mut again = Ok(());
        paths.retain(|path| match read_once(path) {
            Ok(record) => {
                found.push(record);
                false
            }
            Err(e) if refused(&e) => {
                last.clone_from(path);
                again = Err(e);
                true
            }
            Err(e) => {
                problem = Some(named(path, &e));
                false
            }
        });
        again
    });
    if let Err(e) = waited {
        problem = Some(named(&last, &e));
    }
    (found, problem)
}

fn read_once(path: &Path) -> io::Result<Start> {
    let mut start: Start = serde_json::from_slice(&fs::read(path)?)?;
    match fs::read(path.with_extension("stopped")) {
        Ok(bytes) => {
            let (pid, started, stopped): (u32, u64, u64) = serde_json::from_slice(&bytes)?;
            if (start.pid, start.started_ms) == (pid, started) {
                start.stopped_ms = Some(stopped);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(start)
}

fn remove(path: &Path) -> io::Result<()> {
    on_record(|| fs::remove_file(path))
}

fn write(path: PathBuf, value: &impl Serialize) -> io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    let mut next = tempfile::NamedTempFile::new_in(folder)?;
    serde_json::to_writer(&mut next, value)?;
    next.as_file().sync_all()?;
    let (open, next) = next.keep()?;
    drop(open);
    on_record(|| fs::rename(&next, &path)).inspect_err(|_| {
        let _ = fs::remove_file(&next);
    })
}

/// A copied descriptor can still reach the original daemon. For older builds without
/// a reported bundle, require the process itself to name the folder.
pub(crate) fn belongs_to(root: &Path, desc: &DaemonDescriptor, health: &Value) -> bool {
    if health["pid"] != desc.pid || health["agent"] != desc.agent {
        return false;
    }
    match health["bundle"].as_str() {
        Some(path) => match Path::new(path).canonicalize() {
            Ok(there) => root.canonicalize().is_ok_and(|here| here == there),
            // The folder may have been moved while the daemon ran. A copy of it has another id.
            Err(e) => {
                e.kind() == io::ErrorKind::NotFound
                    && health["bundle_id"].as_str().is_some_and(|id| {
                        ouro_daemon::folder_id(root).is_some_and(|here| here == id)
                    })
            }
        },
        // Windows has no `ps` to ask, so there the descriptor's word is all there is.
        None => {
            cfg!(windows)
                || launchd::daemons(&launchd::system, root, Some(desc.pid))
                    .iter()
                    .any(|(pid, _)| *pid == desc.pid.to_string())
        }
    }
}

/// How long `up` waits to hear whether the start record reached the remote. The daemon already
/// answers by then and keeps trying.
const FIRST_WORD: Duration = Duration::from_secs(10);

/// What a copy says when this machine can't keep its record. It runs all the same.
pub(crate) fn unrecorded(why: &io::Error) -> String {
    format!(
        "this machine couldn't keep a record of this copy, so doctor may not name it if it is forgotten ({why})"
    )
}

/// The same for a test copy, which has to be known to be one.
pub(crate) fn unconfirmed(why: &io::Error) -> Box<crate::OutcomeBuilder> {
    Box::new(crate::failure(
        "up",
        "inventory_error",
        format!("couldn't confirm that a test copy runs here: {why}"),
        "check `ouro-v2 doctor --bundle <path>` and `~/.ouro-cli/copies`".into(),
    ))
}

fn unshared(why: &str) -> String {
    format!(
        "couldn't leave this copy's start record on the bundle's git remote, so doctor on another machine may not show it ({why}). It answers all the same and keeps trying"
    )
}

fn previous(root: &Path) -> io::Result<Option<Start>> {
    match read(&file(root)?) {
        Ok(record) => Ok(Some(record)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

impl Start {
    /// LaunchAgent jobs can still start an older binary. Record what actually answered, not
    /// the build of the CLI that asked launchd. Never replace a current daemon's own record.
    pub(crate) fn observed(
        daemon: &Daemon,
        desc: &DaemonDescriptor,
        client: &ControlClient,
        test_copy: bool,
    ) -> io::Result<Option<String>> {
        let bundle = daemon.bundle().root().canonicalize()?;
        let asked = Instant::now();
        let registered = loop {
            let found = previous(&bundle)?.filter(|old| {
                old.pid == desc.pid && old.stopped_ms.is_none() && old.test_copy == test_copy
            });
            if !found.as_ref().is_some_and(|old| old.sharing) {
                break found;
            }
            if asked.elapsed() >= FIRST_WORD {
                return Ok(Some(unshared("no answer yet")));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if let Some(old) = &registered
            && !test_copy
        {
            return Ok(old.start_warning.clone());
        }
        let health = client
            .clone()
            .with_read_timeout(crate::SOON)
            .health()
            .map_err(io::Error::other)?;
        if health["agent"] != daemon.bundle().agent.name
            || (health["test_copy"] == true) != test_copy
            || !belongs_to(&bundle, desc, &health)
        {
            return Err(io::Error::other(
                "the answering daemon did not confirm the requested copy",
            ));
        }
        if let Some(old) = registered {
            return Ok(old.start_warning);
        }
        let engine = &health["engine"];
        let version = engine["version"].as_str().unwrap_or("unknown");
        let commit = engine["commit"].as_str().unwrap_or("unknown");
        let mut record = Self::new(daemon, bundle, test_copy);
        record.pid = desc.pid;
        record.process = process_of(desc.pid);
        record.started_ms = desc.started_at_ms;
        record.build = format!("ouro-v2 {version} ({commit})");
        record.start_warning = Some(
            "this daemon did not register a shared start; check its build with `ouro-v2 status`"
                .into(),
        );
        record.save()?;
        Ok(record.start_warning)
    }

    /// Whether the last copy that started in this folder was a real one.
    pub(crate) fn was_real(root: &Path) -> io::Result<bool> {
        Ok(previous(root)?.is_some_and(|old| !old.test_copy))
    }

    pub(crate) fn register(daemon: &Daemon, test_copy: bool) -> io::Result<Running> {
        let bundle = daemon.bundle().root().canonicalize()?;
        if test_copy {
            test_copy::mark(&bundle)?;
        }
        // A damaged record is replaced, and one of a test copy that was in this folder before.
        let old = previous(&bundle).ok().flatten();
        let mut record = Self::new(daemon, bundle, test_copy);
        if let Some(old) = old.filter(|old| old.test_copy == test_copy) {
            if !old.copy_id.is_empty() {
                record.copy_id = old.copy_id;
            }
            // A stop doesn't mend what kept its notes from going out: its next note tells.
            record.note_problem = old.note_problem;
            record.failed_since_ms = old.failed_since_ms;
        }
        record.sharing = shared::shares(&record);
        // The last start's stop, which may be damaged.
        let _ = remove(&file(&record.bundle)?.with_extension("stopped"));
        record.save()?;
        let mut running = Running {
            shared_ms: record.last_seen_ms,
            start: record,
            word: None,
            ending: Arc::default(),
        };
        if running.start.sharing {
            running.share();
        }
        Ok(running)
    }

    fn new(daemon: &Daemon, bundle: PathBuf, test_copy: bool) -> Self {
        let now = daemon.clock().now_ms();
        let machine = match local_machine_id() {
            Ok(id) => Some(id),
            Err(e) => {
                eprintln!("local copy inventory: no machine id, recording this host by name: {e}");
                None
            }
        };
        Self {
            agent: daemon.bundle().agent.name.clone(),
            bundle,
            machine,
            name: read_local_machine_name().unwrap_or_else(|| local_host_id().into()),
            build: ouro_core::build::describe("ouro-v2"),
            // Opaque like the machine id, so sibling folders never overwrite one another
            // and no part of a local path appears in a ref.
            copy_id: ouro_core::random_hex(&ouro_core::OsRng, 16),
            start_warning: None,
            sharing: false,
            test_copy,
            pid: std::process::id(),
            process: process_of(std::process::id()),
            started_ms: now,
            last_seen_ms: now,
            stopped_ms: None,
            note_problem: None,
            failed_since_ms: None,
        }
    }

    fn save(&self) -> io::Result<()> {
        fs::create_dir_all(directory()?)?;
        write(file(&self.bundle)?, self)
    }
}

/// This process's own copy, for as long as it runs.
pub(crate) struct Running {
    start: Start,
    /// When the remote was last tried.
    shared_ms: u64,
    /// The try under way. Nothing waits for it: a slow or missing remote holds up no start and no
    /// answer, and a stop ends the try.
    word: Option<std::thread::JoinHandle<std::result::Result<(), String>>>,
    ending: Arc<AtomicBool>,
}

/// However the daemon ends short of a crash or a kill, also when it never got to serve.
impl Drop for Running {
    fn drop(&mut self) {
        self.ending.store(true, Ordering::SeqCst);
        let now = SystemClock.now_ms();
        match stop(
            &self.start.bundle,
            Some(self.start.pid),
            now,
            shared::PARTING,
        ) {
            Ok(stop) => {
                if let Some(why) = stop.warning {
                    eprintln!("copy stop: {why}");
                }
            }
            Err(e) => eprintln!("copy stop: could not record it on this machine: {e}"),
        }
    }
}

impl Running {
    fn share(&mut self) {
        let bundle = self.start.bundle.clone();
        let ending = Arc::clone(&self.ending);
        self.word = Some(std::thread::spawn(move || {
            shared::publish(&bundle, shared::PATIENT, ending)
        }));
    }

    /// Takes in how the last try went. Whether that changed what doctor and `up` say.
    fn heard(&mut self) -> bool {
        let Some(word) = self.word.take_if(|word| word.is_finished()) else {
            return false;
        };
        let warning = match word.join() {
            Ok(Ok(())) => None,
            Ok(Err(why)) => Some(unshared(&why)),
            Err(_) => Some(unshared("the try ended early")),
        };
        if let Some(why) = warning
            .as_ref()
            .filter(|_| self.start.start_warning != warning)
        {
            eprintln!("copy start: {why}");
        }
        let changed = self.start.sharing || self.start.start_warning != warning;
        self.start.sharing = false;
        self.start.start_warning = warning;
        changed
    }

    pub(crate) fn pulse(&mut self, daemon: &Daemon) {
        let now = daemon.clock().now_ms();
        let copies = daemon.copies();
        let problem = copies.and_then(|copies| copies.note_problem());
        let pending = problem.is_none()
            && self.start.note_problem.is_some()
            && copies.is_some_and(|copies| !copies.has_published());
        // #3913, 2026-12-27: three chances to hear from the daemon in the copies' existing
        // silence window; a note failure shows up on the first pass, not after that window.
        let due = now.saturating_sub(self.start.last_seen_ms) >= SILENT / 3;
        let heard = self.heard();
        if !due
            && !heard
            && (pending || self.start.note_problem.as_ref() == problem.as_ref().map(|(why, _)| why))
        {
            return;
        }
        if ouro_daemon::read_descriptor(&self.start.bundle).is_none_or(|d| d.pid != self.start.pid)
        {
            return;
        }
        if due {
            self.start.last_seen_ms = now;
        }
        if !pending {
            let since = self.start.failed_since_ms;
            log_notes(daemon, now, since, problem.as_ref());
            self.start.failed_since_ms = problem.as_ref().map(|(_, at)| since.unwrap_or(*at));
            self.start.note_problem = problem.map(|(why, _)| why);
        }
        if let Err(e) = self.start.save() {
            eprintln!("could not update the local copy inventory: {e}");
        }
        // After a failure, at the next heartbeat.
        let every = if self.start.start_warning.is_some() {
            SILENT / 3
        } else {
            shared::EVERY_MS
        };
        if due
            && self.word.is_none()
            && now.saturating_sub(self.shared_ms) >= every
            && shared::shares(&self.start)
        {
            self.shared_ms = now;
            self.share();
        }
    }
}

/// Logs that notes began to fail, or that they go out again: not each failed try, nor a restart in
/// between, nor notes that were only switched off.
fn log_notes(daemon: &Daemon, now: u64, failed_since: Option<u64>, is: Option<&(String, u64)>) {
    let works = || daemon.copies().is_some_and(|copies| copies.has_published());
    let event = match (failed_since, is) {
        (None, Some((why, _))) => TelemetryEvent::new("copies", "notes_failing", Level::Warn, now)
            .attr("error", why.as_str()),
        (Some(since), None) if works() => {
            TelemetryEvent::new("copies", "notes_working_again", Level::Info, now)
                .attr("failed_s", now.saturating_sub(since) / 1_000)
        }
        _ => return,
    };
    EchoSink::stderr(daemon.telemetry_sink(), Level::Info).emit(event);
}

/// The same for a copy that can't keep a record, so its log is the only place that says.
pub(crate) fn log_unkept(daemon: &Daemon, failed_since: &mut Option<u64>) {
    let problem = daemon.copies().and_then(|copies| copies.note_problem());
    if problem.is_some() != failed_since.is_some() {
        let now = daemon.clock().now_ms();
        log_notes(daemon, now, *failed_since, problem.as_ref());
        *failed_since = problem.map(|(_, at)| at);
    }
}

/// What came of recording a stop.
#[derive(Default)]
pub(crate) struct Stop {
    /// This call is the one that recorded it.
    pub confirmed: bool,
    /// Why doctor on another machine may still name the copy.
    pub warning: Option<String>,
}

/// Only an observed shutdown or an explicit `down` can retire a start. The old daemon's
/// shutdown can finish after its replacement has started.
pub(crate) fn stopped(root: &Path, pid: Option<u32>, now: u64) -> io::Result<Stop> {
    stop(root, pid, now, shared::BRIEF)
}

pub(crate) fn stop_error(command: &str, e: io::Error) -> crate::ExecResult {
    crate::refused(Box::new(crate::failure(command, "inventory_error",
        format!("could not confirm the stop in the local copy inventory: {e}"),
        "check `ouro-v2 status --bundle <path>` and `~/.ouro-cli/copies`, then retry `ouro-v2 down --bundle <path>`".into())))
}

/// The end of `down`'s answer when other machines couldn't be told of the stop.
pub(crate) fn unsaid(warning: Option<&str>) -> String {
    warning.map(|why| format!(" {why}.")).unwrap_or_default()
}

/// `down`, and the record of the stop. A daemon that hasn't ended is never recorded as stopped.
pub(crate) fn down(daemon: &Daemon, test_copy: bool) -> crate::ExecResult {
    let root = daemon.bundle().root();
    let prior = ouro_daemon::read_descriptor(root);
    if let Some(refusal) = prior.as_ref().and_then(|desc| not_to_stop(root, desc)) {
        return refusal;
    }
    let mut result = crate::run_down(daemon, test_copy);
    let crate::ExecResult::Outcome { outcome, text } = &mut result else {
        return result;
    };
    if outcome.error.is_some() {
        return result;
    }
    // Its record in the bundle is gone by now. This user's own still names the process.
    if let Some(pid) = unfinished(root, prior.as_ref()) {
        let agent = &daemon.bundle().agent.name;
        let root = shell_word(&root.to_string_lossy());
        return crate::refused(Box::new(crate::failure(
            "down",
            "still_running",
            format!("the daemon for `{agent}` no longer answers, but process {pid} hasn't ended"),
            format!(
                "it may be finishing a turn; once process {pid} has ended, run `ouro-v2 down --bundle {root}` again"
            ),
        )));
    }
    let stop = root.canonicalize().and_then(|root| {
        let pid = prior.as_ref().map(|desc| desc.pid);
        stopped(&root, pid, daemon.clock().now_ms())
    });
    let warning = match stop {
        Ok(stop) => stop.warning,
        Err(e) => return stop_error("down", e),
    };
    let said = unsaid(warning.as_deref());
    outcome.summary.push_str(&said);
    text.push_str(&crate::after(said.trim_end_matches('.')));
    if let Some(data) = outcome.data.as_mut() {
        data["stop_warning"] = json!(warning);
    }
    result
}

/// Why `down` leaves the daemon that `desc` names alone. One too slow to answer is stopped.
fn not_to_stop(root: &Path, desc: &DaemonDescriptor) -> Option<crate::ExecResult> {
    // A record whose process has ended may name a port another program has by now.
    #[cfg(windows)]
    if crate::process_exited(desc) || !desc.belongs_to_bundle(root) {
        return None;
    }
    let client = ControlClient::from_descriptor(desc).with_read_timeout(crate::SOON);
    let health = client.health().ok()?;
    (!belongs_to(root, desc, &health)).then(|| {
        crate::refused(Box::new(crate::failure(
            "down",
            "stop_failed",
            "can't confirm this daemon belongs to the intended bundle; it was not stopped".into(),
            "run `ouro-v2 doctor` and check the path of the intended copy".into(),
        )))
    })
}

/// The process of this bundle's daemon if it still runs after the 3 seconds `run_down` gives one
/// too. It can close its port and still have a turn or a sync to finish.
fn unfinished(root: &Path, prior: Option<&DaemonDescriptor>) -> Option<u32> {
    let give_up = Instant::now() + Duration::from_secs(3);
    loop {
        let record = root
            .canonicalize()
            .and_then(|root| previous(&root))
            .ok()??;
        let named = prior.is_none_or(|desc| desc.pid == record.pid && !crate::process_exited(desc));
        if !named || record.stopped_ms.is_some() || !record.may_run() {
            return None;
        }
        if Instant::now() >= give_up {
            return Some(record.pid);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// How much later than its record a process may seem to have begun. Lane ouroboros-3913 chose ten
/// minutes on 2026-12-31 (ourostack/ouroboros#4682), a guess: enough for a clock set right after
/// a start, and a process number comes round again only after a restart or thousands of others.
const CLOCK_SET: Duration = Duration::from_secs(600);

/// What tells a process on Linux from every other that has its number, before or after a restart.
/// `None` elsewhere: a Mac's start token depends on the asking program's time zone and language.
fn process_of(pid: u32) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let began = ouro_daemon::inspect_process(pid).ok()??.start_token;
    Some(format!("{} {began}", boot.trim()))
}

/// Whether what `ps` says of a process, its running time and its program, fits a daemon that
/// started at `started_ms`. Another program can have its number by now, or another daemon.
fn fits(ps: &str, started_ms: u64, now: u64) -> bool {
    let Some((time, program)) = ps.trim().split_once(char::is_whitespace) else {
        return true;
    };
    let named = Path::new(program.trim())
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("ouro-v2"));
    let (days, clock) = time.split_once('-').unwrap_or(("0", time));
    let clock = clock
        .split(':')
        .try_fold(0, |sum, part| Some(sum * 60 + part.parse::<u64>().ok()?));
    let began = days
        .parse::<u64>()
        .ok()
        .zip(clock)
        .map(|(days, clock)| now.saturating_sub((days * 86_400 + clock) * 1_000));
    let late = started_ms.saturating_add(CLOCK_SET.as_millis() as u64);
    named && began.is_none_or(|began| began <= late)
}

impl Start {
    /// Whether the daemon this names may still run.
    fn may_run(&self) -> bool {
        let pid = self.pid.to_string();
        // Linux counts running time apart from the clock, which can jump by hours after a start.
        let started_ms = if cfg!(target_os = "linux") {
            u64::MAX
        } else {
            self.started_ms
        };
        let another = self
            .process
            .as_ref()
            .zip(process_of(self.pid))
            .is_some_and(|(recorded, now)| *recorded != now);
        !another
            && ouro_core::turn::is_os_pid_alive(self.pid)
            && (cfg!(windows)
                || launchd::system("ps", &["-p", &pid, "-o", "etime=", "-o", "comm="])
                    .map_or(true, |ps| fits(&ps, started_ms, SystemClock.now_ms())))
    }
}

fn stop(root: &Path, pid: Option<u32>, now: u64, limit: Duration) -> io::Result<Stop> {
    let Some(record) = previous(root)? else {
        return Ok(Stop::default());
    };
    if pid.is_some_and(|pid| pid != record.pid) {
        return Ok(Stop::default());
    }
    let confirmed = record.stopped_ms.is_none();
    if confirmed {
        if pid.is_none() && record.may_run() {
            return Err(io::Error::other(format!(
                "no daemon descriptor, but process {} still exists; check that process before confirming a stop",
                record.pid
            )));
        }
        // A late stop never replaces the start it is reporting on, or a newer one.
        write(
            file(root)?.with_extension("stopped"),
            &(record.pid, record.started_ms, now),
        )?;
    }
    // Also when the stop is known here already: the remote may not have it yet.
    let told = shared::publish(root, limit, Arc::default());
    let warning = told.err().map(|why| {
        let next = if root.exists() {
            "`ouro-v2 down` tries again"
        } else {
            "Doctor there prints the command that says it is gone"
        };
        format!("Couldn't say so on the bundle's git remote, so doctor on another machine may still name this copy ({why}). {next}")
    });
    Ok(Stop { confirmed, warning })
}

fn records(agent: &str, now: u64, all: &mut Vec<Value>) -> io::Result<()> {
    let entries = match fs::read_dir(directory()?) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        }
    }
    let (found, problem) = read_all(paths);
    for record in found {
        if record.agent != agent {
            continue;
        }
        let mut row = json!(record);
        row["silent"] = json!(
            record.stopped_ms.is_none()
                && (now.saturating_sub(record.last_seen_ms) >= SILENT
                    || !ouro_core::turn::is_os_pid_alive(record.pid))
        );
        if record.stopped_ms.is_none() {
            if !record.test_copy
                && let Some(at) = sync_failed_since(&record.bundle, now)
            {
                row["sync_failed_since_ms"] = json!(at);
            }
            row["running"] = json!(record.may_run());
            row["stop"] = json!(format!(
                "ouro-v2 down --bundle {}",
                shell_word(&record.bundle.to_string_lossy())
            ));
        }
        all.push(row);
    }
    all.sort_by(|a, b| a["bundle"].as_str().cmp(&b["bundle"].as_str()));
    problem.map_or(Ok(()), Err)
}

/// Since when that bundle's sync fails, by the same judgement as its own `sync` line.
fn sync_failed_since(bundle: &Path, now: u64) -> Option<u64> {
    let sync = crate::sync::report(bundle, now)?;
    let (ok, ..) = crate::sync::says(&sync);
    sync["failed_since_ms"].as_u64().filter(|_| !ok)
}

pub(crate) fn add(data: &mut Value, daemon: &Daemon, now: u64) {
    let mut local = Vec::new();
    if let Err(e) = records(&daemon.bundle().agent.name, now, &mut local) {
        data["inventory_error"] = json!(e.to_string());
    }
    let root = daemon.bundle().root().canonicalize();
    for copy in &mut local {
        copy["here"] = json!(
            root.as_ref()
                .is_ok_and(|root| copy["bundle"] == json!(root))
        );
    }
    data["local_copies"] = Value::Array(local);
    if data["test_copy"] != true {
        shared::add(data, daemon.bundle().root(), now);
    }
    if lines(data).iter().any(|line| !line.ok) {
        data["ok"] = json!(false);
    }
}

/// What keeps this running copy and the others from hearing each other, and since when, unless it
/// was stopped.
pub(crate) fn note_fault(copy: &Value) -> Option<(&str, String)> {
    let why = copy["note_problem"]
        .as_str()
        .filter(|_| copy["stopped_ms"].is_null())?;
    let since = format_iso8601_utc(copy["failed_since_ms"].as_u64()?);
    Some(match why.split_once(": ") {
        Some((what, said)) => (why, format!("{what} since {since}: {said}")),
        None => (why, format!("{why} since {since}")),
    })
}

/// This bundle's own row of the local copies.
pub(crate) fn own(data: &Value) -> Option<&Value> {
    let mut local = data["local_copies"].as_array()?.iter();
    local.find(|copy| copy["here"] == true)
}

/// How to have notes that fail for `why` go again, on a copy that runs.
pub(crate) fn note_fix(why: &str) -> &'static str {
    if why.starts_with(NO_KEY) {
        crate::doctor_report::COPIES_KEY_FIX
    } else if why.starts_with(CANT_FETCH) {
        crate::doctor_report::NOTES_FETCH_FIX
    } else {
        "fix what that message names, and the next note goes out by itself. If the remote refuses it, have it let this machine push to `refs/ouro/copies/*`; pushing the bundle or a dry run can work while that is refused"
    }
}

pub(crate) fn lines(data: &Value) -> Vec<Line> {
    let mut lines = Vec::new();
    if let Some(error) = data["inventory_error"].as_str() {
        lines.push(Line {
            area: "local copy".into(),
            says: format!("can't read the local copy inventory: {error}"),
            fix: Some("check ~/.ouro-cli/copies and run `ouro-v2 doctor` again".into()),
            actor: Some("agent-runnable".into()),
            problem: Some("inventory_unreadable".into()),
            ..Line::default()
        });
    }
    for copy in data["local_copies"].as_array().into_iter().flatten() {
        let name = copy["name"].as_str().unwrap_or_default();
        let build = copy["build"].as_str().unwrap_or_default();
        let kind = if copy["test_copy"] == true {
            " (test copy)"
        } else {
            ""
        };
        let mut line = Line::green("local copy", format!("{name}{kind}, {build}"));
        if let Some(at) = copy["stopped_ms"].as_u64() {
            let bundle = copy["bundle"].as_str().unwrap_or_default();
            line.says
                .push_str(&format!(", {bundle}: stopped {}", format_iso8601_utc(at)));
        } else {
            let seen = format_iso8601_utc(copy["last_seen_ms"].as_u64().unwrap_or_default());
            let stop = copy["stop"].as_str().unwrap_or_default();
            line.says.push_str(&format!(", last heard from {seen}"));
            if let Some(why) = copy["start_warning"].as_str() {
                line.unread = true;
                line.says.push_str(&format!("; {why}"));
            }
            if copy["silent"] == true {
                line.unread = true;
                line.says.push_str("; not confirmed stopped");
            }
            if let Some(at) = copy["sync_failed_since_ms"].as_u64() {
                line.ok = false;
                line.problem = Some("copy_sync_failed".into());
                line.says.push_str(&format!(
                    "; bundle sync failing since {}",
                    format_iso8601_utc(at)
                ));
                line.actor = Some("agent-runnable".into());
                let path = shell_word(copy["bundle"].as_str().unwrap_or_default());
                line.fix = Some(format!(
                    "check the sync line in `ouro-v2 doctor --bundle {path}`"
                ));
            }
            // This copy's own is on the `copies` line, where there is one.
            let said = copy["here"] == true && data["copies"].is_array();
            if let Some((why, fault)) = note_fault(copy).filter(|_| !said) {
                line.ok = false;
                line.problem = Some("copy_notes_failed".into());
                line.says.push_str(&format!(
                    "; {fault}. It may miss other copies' work or answer twice"
                ));
                line.actor = Some("agent-runnable".into());
                line.fix = Some(if copy["running"] == true {
                    note_fix(why).into()
                } else {
                    let path = shell_word(copy["bundle"].as_str().unwrap_or_default());
                    format!("start it with `ouro-v2 up --bundle {path}`")
                });
            }
            line.says
                .push_str(&format!(". To stop this copy: `{stop}`"));
        }
        lines.push(line);
    }
    shared::lines(data, &mut lines);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_number_another_daemon_has_by_now_is_not_this_one() {
        let hour = 3_600_000;
        let now = 100 * hour;
        for (ps, started, fits_it) in [
            ("   05:00 /opt/bin/ouro-v2\n", now - hour / 12, true),
            ("01-02:00:00 ouro-v2", now - 26 * hour, true),
            // It began after the daemon that the record names.
            ("   05:00 /opt/bin/ouro-v2", now - 26 * hour, false),
            ("01-02:00:00 /usr/bin/python3", now - 26 * hour, false),
            // Unknown is no proof that it ended.
            ("? ouro-v2", now - 26 * hour, true),
            ("", now, true),
        ] {
            assert_eq!(fits(ps, started, now), fits_it, "{ps}");
        }
    }

    /// A stopping daemon, the `down` that asked it to, a new start and doctor, beside an older
    /// build that writes its own way.
    #[test]
    fn a_record_can_be_written_read_and_removed_by_several_at_once() {
        let folder = tempfile::tempdir().unwrap();
        let path = &folder.path().join("a.stopped");
        let done = &AtomicBool::new(false);
        std::thread::scope(|all| {
            all.spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    let mut next = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
                    serde_json::to_writer(&mut next, &(9u32, 1u64, 0u64)).unwrap();
                    // An older build can be refused, and that is its own affair.
                    let _ = next.persist(path);
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            let mut parties = Vec::new();
            for writer in 0..2u32 {
                parties.push(all.spawn(move || {
                    for at in 0..30u64 {
                        write(path.clone(), &(writer, 1u64, at))
                            .unwrap_or_else(|e| panic!("write {at} by {writer}: {e}"));
                    }
                }));
                parties.push(all.spawn(move || {
                    for at in 0..300 {
                        match on_record(|| fs::read(path)) {
                            Ok(bytes) => {
                                serde_json::from_slice::<(u32, u64, u64)>(&bytes).unwrap();
                            }
                            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                            Err(e) => panic!("read {at}: {e}"),
                        }
                    }
                }));
            }
            parties.push(all.spawn(move || {
                for at in 0..30 {
                    match on_record(|| fs::remove_file(path)) {
                        Err(e) if e.kind() != io::ErrorKind::NotFound => {
                            panic!("removal {at}: {e}")
                        }
                        _ => {}
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }));
            let ended: Vec<_> = parties.into_iter().map(|party| party.join()).collect();
            done.store(true, Ordering::SeqCst);
            assert!(ended.iter().all(|party| party.is_ok()));
        });
        for left in fs::read_dir(folder.path()).unwrap() {
            assert_eq!(left.unwrap().file_name(), "a.stopped");
        }
    }

    fn record(folder: &Path, name: &str) -> PathBuf {
        let path = folder.join(name).with_extension("json");
        let start = json!({"agent": name, "bundle": "b", "name": "n", "build": "v",
            "pid": 1, "started_ms": 2, "last_seen_ms": 3});
        fs::write(&path, start.to_string()).unwrap();
        fs::write(path.with_extension("stopped"), "[1,2,4]").unwrap();
        path
    }

    #[cfg(windows)]
    fn hold(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        let mut alone = fs::OpenOptions::new();
        alone.read(true).share_mode(0);
        // A virus scanner may have it open first.
        on_record(|| alone.open(path)).unwrap()
    }

    /// Each thing done to a record, while another program has it open for a moment.
    #[cfg(windows)]
    #[test]
    fn a_record_held_for_a_moment_is_waited_for() {
        let folder = tempfile::tempdir().unwrap();
        let path = &record(folder.path(), "a");
        let stopped = &path.with_extension("stopped");
        let during = |held: &Path, act: &dyn Fn()| {
            let held = hold(held);
            std::thread::scope(|all| {
                all.spawn(move || {
                    std::thread::sleep(PAUSE * 10);
                    drop(held);
                });
                act();
            });
        };
        during(path, &|| {
            assert_eq!(read(path).unwrap().stopped_ms, Some(4))
        });
        during(stopped, &|| {
            assert_eq!(read(path).unwrap().stopped_ms, Some(4))
        });
        during(stopped, &|| write(stopped.clone(), &(1, 2, 5)).unwrap());
        assert_eq!(read(path).unwrap().stopped_ms, Some(5));
        during(path, &|| {
            let (found, problem) = read_all(vec![path.clone()]);
            assert!(found.len() == 1 && problem.is_none(), "{problem:?}");
        });
        during(stopped, &|| remove(stopped).unwrap());
        assert_eq!(read(path).unwrap().stopped_ms, None);
    }

    #[cfg(windows)]
    #[test]
    fn records_held_for_good_are_reported_after_one_wait() {
        let folder = tempfile::tempdir().unwrap();
        let mut paths: Vec<_> = (0..20)
            .map(|n| record(folder.path(), &n.to_string()))
            .collect();
        let held: Vec<_> = paths.iter().map(|path| hold(path)).collect();
        paths.push(record(folder.path(), "free"));
        let begun = Instant::now();
        let (found, problem) = read_all(paths.clone());
        // One wait each would be 20 of about a second.
        assert!(begun.elapsed() < Duration::from_secs(10));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].agent, "free");
        assert!(problem.unwrap().to_string().contains("19.json"));
        assert!(refused(&read(&paths[0]).err().unwrap()));
        assert!(write(paths[0].clone(), &1).is_err());
        drop(held);
        assert_eq!(read(&paths[0]).unwrap().agent, "0");
        // The refused write left nothing behind.
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 42);
    }

    #[cfg(windows)]
    #[test]
    fn a_slow_machine_does_not_use_up_the_tries() {
        let mut tries = 0;
        on_record(|| {
            tries += 1;
            if tries < 3 {
                std::thread::sleep(PAUSE * TRIES);
                return Err(io::Error::from_raw_os_error(5));
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_copy_whose_sync_failed_says_since_when() {
        let folder = tempfile::tempdir().unwrap();
        let bundle = folder.path();
        fs::create_dir_all(bundle.join("state")).unwrap();
        fs::write(bundle.join("agent.json"), r#"{"sync":{"enabled":true}}"#).unwrap();
        let last =
            json!({"pushed": null, "problem": "timed out", "failed_since_ms": 5, "at_ms": 9});
        fs::write(bundle.join("state/bundle-sync.json"), last.to_string()).unwrap();
        assert_eq!(sync_failed_since(bundle, 10), Some(5));
    }

    #[test]
    fn a_damaged_record_hides_no_other() {
        let folder = tempfile::tempdir().unwrap();
        let bad = folder.path().join("bad.json");
        fs::write(&bad, "{").unwrap();
        let (found, problem) = read_all(vec![bad, record(folder.path(), "good")]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].stopped_ms, Some(4));
        assert!(problem.unwrap().to_string().contains("bad.json"));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_looked_in_is_not_one_without_records() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let above = home.path().join(".ouro-cli");
        let path = above.join("copies/a.json");
        let absent = read(&path).err().unwrap();
        assert_eq!(absent.kind(), io::ErrorKind::NotFound);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        record(path.parent().unwrap(), "a");
        fs::set_permissions(&above, fs::Permissions::from_mode(0o000)).unwrap();
        // Nothing is shut to root.
        if fs::read_dir(&above).is_err() {
            let shut = read(&path).err().unwrap();
            assert_eq!(shut.kind(), io::ErrorKind::PermissionDenied);
        }
        fs::set_permissions(&above, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
