//! What this user started, even when the copy never reached git. A machine may have several
//! bundles of the same agent, sharing one machine id and one note. Keep one fact per folder,
//! outside the folders, not a history and never a source of routing or takeover decisions.

use crate::doctor_report::Line;
use ouro_arc::format_iso8601_utc;
use ouro_core::ouro_cli::shell_word;
use ouro_core::turn::{local_host_id, local_machine_id, read_local_machine_name};
use ouro_daemon::heart::copies::SILENT;
use ouro_daemon::{ControlClient, Daemon, DaemonDescriptor, heart::launchd};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

mod shared;
pub(crate) use shared::confirm_gone;

const TEST: &str = "state/test-copy";

pub(crate) fn is_test(root: &Path) -> io::Result<bool> {
    root.join(TEST).try_exists()
}

pub(crate) fn check_test_start(root: &Path) -> io::Result<()> {
    let bundle = root.canonicalize()?;
    if previous(&bundle)?.is_some_and(|r| !r.test_copy)
        || bundle.join("state/copies.git").try_exists()?
    {
        return Err(io::Error::other(
            "this bundle has already run as a real copy; use a fresh clone for a test",
        ));
    }
    Ok(())
}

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
    test_copy: bool,
    #[serde(default)]
    copy_id: String,
    #[serde(default)]
    start_warning: Option<String>,
    pid: u32,
    started_ms: u64,
    last_seen_ms: u64,
    #[serde(skip_deserializing)]
    stopped_ms: Option<u64>,
    note_problem: Option<String>,
    failed_since_ms: Option<u64>,
}

fn read(path: &Path) -> io::Result<Start> {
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

fn write(path: PathBuf, value: &impl Serialize) -> io::Result<()> {
    let mut next = tempfile::NamedTempFile::new_in(directory()?)?;
    serde_json::to_writer(&mut next, value)?;
    next.as_file().sync_all()?;
    next.persist(path)?;
    Ok(())
}

/// A copied descriptor can still reach the original daemon. For older builds without
/// a reported bundle, require the process itself to name the folder.
pub(crate) fn belongs_to(root: &Path, desc: &DaemonDescriptor, health: &Value) -> bool {
    if health["pid"] != desc.pid || health["agent"] != desc.agent {
        return false;
    }
    match health["bundle"].as_str() {
        Some(path) => root.canonicalize().is_ok_and(|here| {
            Path::new(path)
                .canonicalize()
                .is_ok_and(|there| here == there)
        }),
        None => launchd::daemons(&launchd::system, root, None)
            .iter()
            .any(|(pid, _)| *pid == desc.pid.to_string()),
    }
}

pub(crate) fn isolation_unconfirmed(root: &Path) -> bool {
    let Some(desc) = ouro_daemon::read_descriptor(root) else {
        return false;
    };
    match ControlClient::from_descriptor(&desc)
        .with_read_timeout(crate::SOON)
        .health()
    {
        Ok(health) => health["test_copy"] != true || !belongs_to(root, &desc, &health),
        Err(_) => crate::still_runs(&desc),
    }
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
        let registered = previous(&bundle)?.filter(|old| {
            old.pid == desc.pid && old.stopped_ms.is_none() && old.test_copy == test_copy
        });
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
        record.started_ms = desc.started_at_ms;
        record.build = format!("ouro-v2 {version} ({commit})");
        record.start_warning = Some(
            "this daemon did not register a shared start; check its build with `ouro-v2 status`"
                .into(),
        );
        record.save()?;
        Ok(record.start_warning)
    }

    pub(crate) fn register(daemon: &Daemon, test_copy: bool) -> io::Result<Self> {
        let bundle = daemon.bundle().root().canonicalize()?;
        let old = previous(&bundle)?;
        if test_copy {
            check_test_start(&bundle)?;
            if !is_test(&bundle)? {
                fs::File::create_new(bundle.join(TEST))?;
            }
        } else if is_test(&bundle)? || old.as_ref().is_some_and(|r| r.test_copy) {
            return Err(io::Error::other(
                "this is a test copy; start it with `ouro-v2 up --test-copy --bundle <path>`",
            ));
        }
        let mut record = Self::new(daemon, bundle, test_copy);
        if let Some(old) = old {
            if !old.copy_id.is_empty() {
                record.copy_id = old.copy_id;
            }
            if old.stopped_ms.is_none() {
                record.note_problem = old.note_problem;
                record.failed_since_ms = old.failed_since_ms;
            }
        }
        record.save()?;
        if let Err(why) = shared::publish(&record, None) {
            eprintln!("copy start: {why}. Check `ouro-v2 doctor`.");
            record.start_warning = Some(why.into());
            if let Err(e) = record.save() {
                eprintln!("could not record the start warning: {e}");
            }
        }
        Ok(record)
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
            test_copy,
            pid: std::process::id(),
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

    pub(crate) fn pulse(&mut self, daemon: &Daemon) {
        let now = daemon.clock().now_ms();
        let copies = daemon.copies();
        let problem = copies.and_then(|copies| copies.note_problem());
        let pending = problem.is_none()
            && self.note_problem.is_some()
            && copies.is_some_and(|copies| !copies.has_published());
        // #3913, 2026-12-27: three chances to hear from the daemon in the copies' existing
        // silence window; a note failure shows up on the first pass, not after that window.
        let due = now.saturating_sub(self.last_seen_ms) >= SILENT / 3;
        if !due && (pending || self.note_problem.as_deref() == problem.map(|(why, _)| why)) {
            return;
        }
        if ouro_daemon::read_descriptor(&self.bundle).is_none_or(|d| d.pid != self.pid) {
            return;
        }
        if due {
            self.last_seen_ms = now;
            self.start_warning = shared::publish(self, None).err().map(String::from);
        }
        if !pending {
            self.note_problem = problem.map(|(why, _)| why.into());
            self.failed_since_ms = problem.map(|(_, at)| self.failed_since_ms.unwrap_or(at));
        }
        if let Err(e) = self.save() {
            eprintln!("could not update the local copy inventory: {e}");
        }
    }
}

/// Only an observed shutdown or an explicit `down` can retire a start. The old daemon's
/// shutdown can finish after its replacement has started.
pub(crate) fn stopped(root: &Path, pid: Option<u32>, now: u64) -> io::Result<bool> {
    let Some(record) = previous(root)? else {
        return Ok(false);
    };
    if record.stopped_ms.is_some() || pid.is_some_and(|pid| pid != record.pid) {
        return Ok(false);
    }
    if pid.is_none() && ouro_core::turn::is_os_pid_alive(record.pid) {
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
    if !record.copy_id.is_empty()
        && let Err(why) = shared::publish(&record, Some(now))
    {
        eprintln!("copy stopped locally, but the shared stop could not be recorded: {why}");
    }
    Ok(true)
}

fn records(agent: &str, now: u64, all: &mut Vec<Value>) -> io::Result<()> {
    let entries = match fs::read_dir(directory()?) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut problem = None;
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let record = match read(&path) {
            Ok(record) => record,
            Err(e) => {
                problem = Some(io::Error::other(format!("{}: {e}", path.display())));
                continue;
            }
        };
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
                && let Some(sync) = crate::sync::report(&record.bundle, now)
                && sync["failed_since_ms"].is_u64()
            {
                row["sync_failed_since_ms"] = sync["failed_since_ms"].clone();
            }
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

pub(crate) fn add(data: &mut Value, daemon: &Daemon, now: u64) {
    let mut local = Vec::new();
    if let Err(e) = records(&daemon.bundle().agent.name, now, &mut local) {
        data["inventory_error"] = json!(e.to_string());
    }
    data["local_copies"] = Value::Array(local);
    if data["test_copy"] != true {
        shared::add(data, daemon.bundle().root(), now);
    }
    if lines(data).iter().any(|line| !line.ok) {
        data["ok"] = json!(false);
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
            " (marked test)"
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
            if let (Some(why), Some(at)) = (
                copy["note_problem"].as_str(),
                copy["failed_since_ms"].as_u64(),
            ) {
                line.ok = false;
                line.problem = Some("copy_notes_failed".into());
                line.says.push_str(&format!(
                    "; {why} since {}. It may miss other copies' work or answer twice",
                    format_iso8601_utc(at)
                ));
                line.actor = Some("agent-runnable".into());
                line.fix = Some("check the copies key and the bundle's git remote, then run `ouro-v2 doctor` again".into());
            }
            line.says
                .push_str(&format!(". To stop this copy: `{stop}`"));
        }
        lines.push(line);
    }
    shared::lines(data, &mut lines);
    lines
}
