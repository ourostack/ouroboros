//! Compact only the working output of locally created, conclusively finished scheduled runs.
//! Preview reads an ordinary snapshot. Applying it requires sole access to the entire WAL database.

use crate::error::{ArcError, Result, io_err};
use crate::runtime::{HistoryCasOutcome, apply_session_history_cas_in_tx};
use crate::util::sha256_hex;
use crate::{
    ArcStore, JobMonitor, KIND_SCHEDULED_TASKS, ScheduledTask, Tx, WakeOn, bundle_db_path,
};
use ouro_core::{Clock, ContentBlock, Message, OsRng, Role, SystemClock, random_hex};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::NamedTempFile;

// Slugger, 2026-12-27, #3604: keep two weeks for inspection after settlement.
// This is his initial choice, not a measured optimum. Flight-event flags never shorten it.
const KEEP_MS: u64 = 14 * 86_400_000;
const PREFIX: &str = "session_history:scheduled:";

/// The daemon's existing filename convention; a shortened name is not proof of identity.
pub fn session_file_stem(session: &str) -> String {
    let clean: String = session
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if !session.is_empty() && clean == session {
        return clean;
    }
    let prefix = if clean.is_empty() {
        "session".to_string()
    } else {
        clean.chars().take(55).collect()
    };
    format!("{prefix}-{}", &sha256_hex(session.as_bytes())[..8])
}

fn invalid(detail: impl Into<String>) -> ArcError {
    ArcError::Invalid {
        what: "scheduled history",
        detail: detail.into(),
    }
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<String> {
    identity_at(path, path)
}

#[cfg(unix)]
fn identity_at(path: &Path, logical: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return None;
    }
    let birth = meta
        .created()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let canonical = logical
        .parent()?
        .canonicalize()
        .ok()?
        .join(logical.file_name()?);
    Some(sha256_hex(
        format!(
            "{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            birth.as_nanos(),
            canonical.to_str()?
        )
        .as_bytes(),
    ))
}

#[cfg(not(unix))]
fn file_identity(_: &Path) -> Option<String> {
    // Do not guess locality on a filesystem where we cannot bind the original file.
    None
}

#[cfg(not(unix))]
fn identity_at(_: &Path, _: &Path) -> Option<String> {
    None
}

// Background and direct publishers share this directory lock, including the ones that
// stage a send before they have a database connection. Never lock the database file:
// a raw open/close of it can release SQLite's own POSIX locks.
pub struct HistoryLock(pub(crate) File);

impl Drop for HistoryLock {
    fn drop(&mut self) {
        // A fork can retain a copy of the description after this scope ends.
        let _ = self.0.unlock();
    }
}

pub fn history_writer(state: &Path) -> std::io::Result<Option<HistoryLock>> {
    #[cfg(unix)]
    {
        fs::create_dir_all(state)?;
        let guard = File::open(state)?;
        guard.lock_shared()?;
        Ok(Some(HistoryLock(guard)))
    }
    #[cfg(not(unix))]
    {
        let _ = state;
        Ok(None)
    }
}

fn no_history_writers(state: &Path) -> Result<HistoryLock> {
    let guard = File::open(state).map_err(|e| io_err(state, e))?;
    guard
        .try_lock()
        .map_err(|_| invalid("exclusive access to history publishers unavailable"))?;
    Ok(HistoryLock(guard))
}

/// Which database this machine has been writing, so that one put back from a copy is never taken
/// for it. Each local task created or ended and each save of such a task's history raises `mark`, in
/// the database and then, once that has committed, in this file beside it. So a copy put back in
/// place has a lower mark, unless none of that changed after it was taken, and a backup that
/// `ouro-v2` made has none. One put back as a new file, or on another machine, has another identity.
/// So has this file, if an old one is put back too. A restart or a crash changes none of them.
#[derive(Serialize, Deserialize)]
pub(crate) struct Custody {
    db: String,
    file: String,
    copy: String,
    mark: u64,
}

const CUSTODY: &str = "history_custody";

impl Custody {
    fn path(db: &Path) -> PathBuf {
        db.with_file_name("history-custody.json")
    }

    /// The custody of the database at `path`, if it is the one this machine last wrote.
    fn of(db: &Connection, path: &Path) -> Result<Option<Self>> {
        let row: Option<String> = db
            .query_row(
                "SELECT body FROM runtime_blobs WHERE key=?1",
                [CUSTODY],
                |r| r.get(0),
            )
            .optional()?;
        let row = row.and_then(|raw| serde_json::from_str::<(String, u64)>(&raw).ok());
        let file = Self::path(path);
        let saved = fs::read(&file)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Self>(&raw).ok());
        let (Some((copy, mark)), Some(saved)) = (row, saved) else {
            return Ok(None);
        };
        // The database is ahead when a crash came between its commit and this file.
        let same = saved.copy == copy
            && saved.mark <= mark
            && file_identity(path).as_ref() == Some(&saved.db)
            && file_identity(&file).as_ref() == Some(&saved.file);
        Ok(same.then_some(Self { mark, ..saved }))
    }

    /// Raises the mark in the open transaction. A database that isn't the one this machine last
    /// wrote starts anew, which leaves out every task recorded in it before.
    fn advance(db: &Connection, path: &Path) -> Result<Option<Self>> {
        let Some(identity) = file_identity(path) else {
            return Ok(None);
        };
        let mut custody = Self::of(db, path)?.unwrap_or_else(|| Self {
            db: identity,
            file: String::new(),
            copy: random_hex(&OsRng, 16),
            mark: 0,
        });
        custody.mark += 1;
        db.execute(
            "INSERT INTO runtime_blobs(key,body) VALUES(?1,?2)
             ON CONFLICT(key) DO UPDATE SET body=excluded.body,generation=generation+1",
            params![
                CUSTODY,
                serde_json::to_string(&(&custody.copy, custody.mark))?
            ],
        )?;
        Ok(Some(custody))
    }

    /// Records a committed mark. If that fails, no database is this machine's until the next one:
    /// the old file could still vouch for a copy taken before this commit.
    pub(crate) fn save(self, db: &Path) -> Result<()> {
        let saved = self.write(db);
        if saved.is_err() {
            let _ = fs::remove_file(Self::path(db));
        }
        saved
    }

    fn write(mut self, db: &Path) -> Result<()> {
        let name = Self::path(db);
        let dir = name
            .parent()
            .ok_or_else(|| invalid("missing state directory"))?;
        let mut temp = NamedTempFile::new_in(dir).map_err(|e| io_err(dir, e))?;
        // Another process may have committed, and recorded, a later one first.
        let later = fs::read(&name)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Self>(&raw).ok())
            .is_some_and(|at| (&at.copy, &at.db) == (&self.copy, &self.db) && at.mark > self.mark);
        if later {
            return Ok(());
        }
        self.file = identity_at(temp.path(), &name)
            .ok_or_else(|| invalid("no file identity on this disk"))?;
        serde_json::to_writer(&mut temp, &self)?;
        temp.as_file().sync_all().map_err(|e| io_err(dir, e))?;
        temp.persist(&name).map_err(|e| io_err(&name, e.error))?;
        Ok(())
    }
}

/// Takes the mark out of a backup, so that put back it is never taken for this machine's database.
/// The live database isn't written, so a backup still waits for no writer.
pub(crate) fn disown(copy: &Path) -> Result<()> {
    let db = Connection::open_with_flags(
        copy,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.execute("DELETE FROM runtime_blobs WHERE key=?1", [CUSTODY])?;
    db.close().map_err(|(_, e)| ArcError::from(e))
}

/// Raises the mark when a local scheduled task's history is saved in the open transaction. The
/// caller saves what this returns once it has committed.
pub(crate) fn history_saved(db: &Connection, session: &str) -> Result<Option<Custody>> {
    let Some(id) = session.strip_prefix("scheduled:") else {
        return Ok(None);
    };
    let local: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_blobs WHERE key='scheduled_origin:'||?1)",
        [id],
        |r| r.get(0),
    )?;
    match db.path().map(Path::new) {
        Some(path) if local => Custody::advance(db, path),
        _ => Ok(None),
    }
}

impl ArcStore {
    /// Local task creation only. Replication and imports use the ordinary record API.
    pub fn create_local_task(
        &self,
        task: &ScheduledTask,
        source: Option<&crate::Source>,
    ) -> Result<u64> {
        crate::util::validate_id("scheduled task id", &task.id)?;
        self.transaction(|tx| tx.put_local_task(task, source))
    }
}

impl Tx<'_> {
    /// Record origin at birth, never on first read or from `set_machine`'s backfill.
    pub fn put_local_task(
        &self,
        task: &ScheduledTask,
        source: Option<&crate::Source>,
    ) -> Result<u64> {
        let body = serde_json::to_value(task)?;
        let generation = match source {
            Some(source) => self.put_record_from(KIND_SCHEDULED_TASKS, &task.id, &body, source)?,
            None => self.put_record(KIND_SCHEDULED_TASKS, &task.id, &body)?,
        };
        let db = self.conn();
        if let (Some(created), Some(owner)) = (task.created_at_ms, task.machine_id.as_deref())
            && !owner.is_empty()
            && owner != "another machine"
            && task.enabled
            && matches!(task.status.as_str(), "active" | "watching")
            && crate::machine::remembered(self)?.as_deref() == Some(owner)
            && let Some((file, copy)) = self.advance_custody()?
        {
            db.execute(
                "INSERT INTO runtime_blobs(key,body) SELECT 'scheduled_origin:'||?1,
                 json_object('created',?2,'owner',?3,'file',?4,'copy',?6,'watch',?5)
                 WHERE NOT EXISTS (SELECT 1 FROM runtime_blobs WHERE key='session_history:scheduled:'||?1)
                 ON CONFLICT(key) DO UPDATE SET body=excluded.body,generation=generation+1",
                params![task.id,created,owner,file,task.status=="watching",copy],
            )?;
        }
        Ok(generation)
    }

    fn advance_custody(&self) -> Result<Option<(String, String)>> {
        let custody = match self.custody.take() {
            Some(custody) => custody,
            None => {
                let path = self.conn().path().map(Path::new);
                match path.map(|p| Custody::advance(self.conn(), p)).transpose()? {
                    Some(Some(custody)) => custody,
                    _ => return Ok(None),
                }
            }
        };
        let which = (custody.db.clone(), custody.copy.clone());
        self.custody.set(Some(custody));
        Ok(Some(which))
    }

    /// Record the terminal transition in the task's own transaction. For a watch,
    /// whichever settles last (monitor or task) starts the retention period.
    pub fn note_scheduled_end(&self, id: &str) -> Result<()> {
        let ended = self.conn().execute(
            "UPDATE runtime_blobs SET generation=generation+1,
            body=json_set(body,'$.ended',?1,
              '$.task',(SELECT generation FROM scheduled_tasks WHERE id=?2),
              '$.monitor',(SELECT generation FROM arc_records WHERE kind='job_monitors' AND id=?2),
              '$.history',(SELECT generation FROM runtime_blobs WHERE key='session_history:scheduled:'||?2),
              '$.job',json((SELECT json_array(j.job_id,j.start_time_ns,j.generation,j.machine_id,j.status)
                 FROM arc_records m JOIN jobs j ON j.job_id=json_extract(m.body,'$.job_id')
                 WHERE m.kind='job_monitors' AND m.id=?2 AND json_extract(m.body,'$.done')=1
                   AND j.machine_id IS NOT NULL AND j.status IN ('exited','killed'))))
            WHERE key='scheduled_origin:'||?2 AND json_type(body,'$.published') IS NULL",
            params![SystemClock.now_ms(),id],
        )?;
        if ended > 0 {
            self.advance_custody()?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Origin {
    created: u64,
    owner: String,
    file: String,
    copy: String,
    watch: u8,
    ended: Option<u64>,
    task: Option<u64>,
    monitor: Option<u64>,
    job: Option<(String, u64, u64, String, String)>,
    history: Option<u64>,
    published: Option<String>,
    previous: Option<String>,
    mirror: Option<String>,
}

/// Preview counts are prospective. Apply counts describe only committed changes.
#[derive(Default, Debug, Serialize)]
pub struct HistoryCompaction {
    pub eligible: usize,
    pub protected: usize,
    pub payload_bytes: u64,
    pub mirror_bytes: u64,
    pub pending_mirrors: usize,
    pub mirror_errors: Vec<String>,
    /// Old session files a run that was cut off set aside and never deleted.
    pub leftovers: Vec<PathBuf>,
    pub custody_unverified: bool,
    pub conflicts: usize,
    pub database_before: Option<u64>,
    pub database_after: Option<u64>,
    pub allocated_database_change: Option<i128>,
    pub allocated_mirror_change: Option<i128>,
    pub reusable_bytes_before_vacuum: Option<u64>,
    pub vacuumed: bool,
    pub checkpoint_busy: bool,
    pub reclamation_error: Option<String>,
    pub confirmation: Option<String>,
}

fn valid_watch(db: &Connection, id: &str, origin: &Origin) -> Result<bool> {
    let row: Option<(u64, String)> = db
        .query_row(
            "SELECT generation,body FROM arc_records WHERE kind='job_monitors' AND id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((generation, raw)) = row else {
        return Ok(origin.watch == 0 && origin.monitor.is_none() && !id.starts_with("watch-"));
    };
    let fields: Value = serde_json::from_str(&raw)?;
    if !fields["paused_from"].is_null() || fields.get("resume_job").is_some_and(|v| v != false) {
        return Ok(false);
    }
    let m: JobMonitor = serde_json::from_value(fields)?;
    if origin.watch != 1
        || origin.monitor != Some(generation)
        || !m.done
        || m.wake.is_some()
        || !m.matched.is_empty()
        || m.matched_since_ms.is_some()
        || m.wakes > m.max_wakes
    {
        return Ok(false);
    }
    if m.wake_on == WakeOn::Event {
        return Ok(m.job_id.is_empty() && m.pattern.is_some_and(|p| !p.is_empty()));
    }
    let Some((job, start, generation, owner, status)) = &origin.job else {
        return Ok(false);
    };
    Ok(!job.is_empty()
        && *job == m.job_id
        && *owner == origin.owner
        && matches!(status.as_str(), "exited" | "killed")
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE job_id=?1 AND start_time_ns=?2
         AND generation=?3 AND machine_id=?4 AND status=?5)",
            params![job, start, generation, owner, status],
            |r| r.get::<_, bool>(0),
        )?)
}

// Index once per pass. A key and a payload pointing to different sessions disqualify both.
#[derive(Default)]
struct Evidence {
    turns: BTreeSet<String>,
    uncertain: bool,
    started: BTreeMap<String, u64>,
    receipts: BTreeMap<String, (u64, String)>,
}

fn evidence(db: &Connection, owner: &str) -> Result<BTreeMap<String, Evidence>> {
    let mut by_id = BTreeMap::<String, Evidence>::new();
    let mut stmt = db.prepare(
        "SELECT i.idempotency_key, json_extract(i.payload,'$.session'),
          (i.transport='scheduler' AND json_extract(i.payload,'$.transport') IS 'scheduler'
           AND json_extract(i.payload,'$.inbound_key') IS i.idempotency_key
           AND json_type(i.payload,'$.sense_id') IS NULL AND json_type(i.payload,'$.waited') IS NULL
           AND t.status IS 'completed' AND t.attempts>0 AND t.last_started_ms>0
           AND t.machine_id IS ?1 AND t.last_error IS NULL
           AND NOT EXISTS(SELECT 1 FROM control_flags WHERE name='turn-refused:'||i.idempotency_key AND value=1)),
          max(i.received_at_ms,coalesce(t.last_started_ms,0),coalesce(json_extract(i.payload,'$.alive_ms'),0))
         FROM inbound_journal i LEFT JOIN turn_attempts t ON i.idempotency_key=t.inbound_key
         WHERE i.idempotency_key GLOB 'scheduled:*' OR json_extract(i.payload,'$.session') GLOB 'scheduled:*'",
    )?;
    let mut rows = stmt.query([owner])?;
    while let Some(r) = rows.next()? {
        let key: String = r.get(0)?;
        let session: Option<String> = r.get(1)?;
        let pair = key.rsplit_once(':');
        let from_key = pair.map(|(s, _)| s);
        let saved = session.as_deref();
        if saved != from_key
            || saved.is_none()
            || !pair.is_some_and(|(_, n)| n.parse::<u64>().is_ok())
            || r.get::<_, Option<bool>>(2)? != Some(true)
        {
            for s in [saved, from_key].into_iter().flatten() {
                by_id.entry(s.into()).or_default().uncertain = true;
            }
        } else if let Some(s) = saved {
            let e = by_id.entry(s.into()).or_default();
            e.started.insert(key.clone(), r.get(3)?);
            e.turns.insert(key);
        }
    }
    let mut stmt = db.prepare(
        "SELECT id,body,json_extract(body,'$.scheduled_key') FROM habit_receipts WHERE json_extract(body,'$.kind')='scheduled_task'",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let receipt: crate::HabitReceipt = serde_json::from_str(&r.get::<_, String>(1)?)?;
        let e = by_id
            .entry(format!("scheduled:{}", receipt.habit_id))
            .or_default();
        if receipt.id != r.get::<_, String>(0)?
            || !matches!(
                receipt.outcome.as_str(),
                "completed" | "rested" | "submitted"
            )
        {
            e.uncertain = true;
        }
        let Some(key) = r.get::<_, Option<String>>(2)? else {
            e.uncertain = true;
            continue;
        };
        if e.started.get(&key).is_none_or(|at| *at > receipt.ran_at_ms)
            || e.receipts
                .insert(key, (receipt.ran_at_ms, receipt.outcome))
                .is_some()
        {
            e.uncertain = true;
        }
    }
    Ok(by_id)
}

fn settled(
    db: &Connection,
    session: &str,
    task: &ScheduledTask,
    e: &Evidence,
    end: u64,
) -> Result<bool> {
    let Some((last, outcome)) = e.receipts.values().max_by_key(|r| r.0) else {
        return Ok(false);
    };
    if e.uncertain
        || e.turns.len() != e.receipts.len()
        || *last > end
        || task
            .last_run_ms
            .is_none_or(|ran| ran > *last || ran == 0 || Some(ran) < task.created_at_ms)
        || task.status != "cancelled" && task.status != *outcome
    {
        return Ok(false);
    }
    let blocked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM approvals WHERE session_id=?1)
         OR EXISTS(SELECT 1 FROM arc_records WHERE kind='subagents' AND json_extract(body,'$.parent_session')=?1
                    AND json_extract(body,'$.state') IS NOT 'finished')
         OR EXISTS(SELECT 1 FROM side_effect_journal WHERE status IN ('attempted','unknown')
                    AND instr(idempotency_key,':'||?1||':')>0)
         OR EXISTS(SELECT 1 FROM control_flags WHERE value=1 AND name GLOB 'joined:*' AND instr(name,?1||':')>0)
         OR EXISTS(SELECT 1 FROM turn_attempts WHERE inbound_key>=?1||':' AND inbound_key<?1||';'
            AND (status!='completed' OR last_error IS NOT NULL OR NOT EXISTS(
                SELECT 1 FROM inbound_journal WHERE idempotency_key=inbound_key)))",
        [session],|r|r.get(0),
    )?;
    Ok(!blocked)
}

// The agent's own working. Anything else, such as a sense, an MCP server or a shell command, may
// answer with the receipt of something it sent, so its result always stays. A shell command marked
// `repeatable` is no exception: a send whose key makes a repeat harmless is marked so too.
const WORKING_TOOLS: &[&str] = &[
    "append_file",
    "apply_patch",
    "arc_query",
    "desk_search",
    "edit_file",
    "fetch_url",
    "glob",
    "grep",
    "list_scheduled_tasks",
    "list_skills",
    "load_skill",
    "look_up",
    "peek_session",
    "read_file",
    "recall_memory", // Older histories keep the name used when the call ran.
    "web_search",
    "write_file",
];

// Preserve every message, call, delivery and final reply. Only replace the text of a paired
// working result, failed or not. Unknown extensions must round-trip too.
fn shorten(raw: &str, turns: &BTreeSet<String>) -> Result<Option<String>> {
    let mut messages: Vec<Message> = serde_json::from_str(raw)?;
    if serde_json::to_value(&messages)? != serde_json::from_str::<Value>(raw)? {
        return Ok(None);
    }
    let mut seen = BTreeSet::new();
    let mut calls = BTreeMap::new();
    let mut start = None;
    let mut edits = Vec::new();
    for (idx, m) in messages.iter().enumerate() {
        if m.removed.is_some() || m.proactive_outbound || !m.read_notes.is_empty() {
            return Ok(None);
        }
        if let Some(key) = m.id.as_deref().and_then(|s| s.strip_prefix("turn:")) {
            if !calls.is_empty()
                || !turns.contains(key)
                || !seen.insert(key.to_owned())
                || m.role != Role::User
            {
                return Ok(None);
            }
            if let Some(from) = start
                && ouro_core::turn::finished_reply(&messages[from..idx]).is_none()
            {
                return Ok(None);
            }
            start = Some(idx + 1);
        }
        if start.is_none() {
            return Ok(None);
        }
        for (block, b) in m.content.iter().enumerate() {
            match b {
                ContentBlock::ToolUse { id, name, .. } => {
                    if m.role != Role::Assistant
                        || calls
                            .insert(
                                id.as_str(),
                                (name.as_str(), WORKING_TOOLS.contains(&name.as_str())),
                            )
                            .is_some()
                    {
                        return Ok(None);
                    }
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    media,
                    ..
                } => {
                    let Some((name, working)) = calls.remove(tool_use_id.as_str()) else {
                        return Ok(None);
                    };
                    if m.role != Role::User {
                        return Ok(None);
                    }
                    if name == "send_message"
                        && serde_json::from_str::<Value>(content)
                            .ok()
                            .is_none_or(|result| {
                                result["delivered"] != true
                                    && !(result["sense"].as_str().map(str::trim) == Some("a2a")
                                        && matches!(
                                            result["submission"].as_str(),
                                            Some("receiver_accepted" | "relay_queued")
                                        ))
                            })
                    {
                        return Ok(None);
                    }
                    if working && media.is_empty() && content.len() > REPLACEMENT.len() {
                        edits.push((idx, block));
                    }
                }
                ContentBlock::Unknown(_) => return Ok(None),
                _ => {}
            }
        }
    }
    let Some(from) = start else {
        return Ok(None);
    };
    if !calls.is_empty()
        || &seen != turns
        || edits.is_empty()
        || ouro_core::turn::finished_reply(&messages[from..]).is_none()
    {
        return Ok(None);
    }
    for (i, j) in edits {
        if let ContentBlock::ToolResult { content, .. } = &mut messages[i].content[j] {
            *content = REPLACEMENT.into();
        }
    }
    let compact = serde_json::to_string(&messages)?;
    Ok((compact.len() < raw.len()).then_some(compact))
}

const REPLACEMENT: &str = "[working output expired after the scheduled run ended]";

fn present(path: &Path, directory: bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m)
            if (directory && m.is_dir())
                || (!directory && m.is_file() && file_identity(path).is_some()) =>
        {
            Ok(true)
        }
        Ok(_) => Err(invalid(
            "expected a regular file or directory without aliases",
        )),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(io_err(path, err)),
    }
}

const SET_ASIDE: &str = ".retaining-";

struct Mirror {
    path: PathBuf,
    identity: String,
    previous: String,
    bytes: u64,
    missing: bool,
    allocated: u64,
}

impl Mirror {
    fn matches(&self) -> Result<bool> {
        if self.missing {
            return Ok(!present(&self.path, false)?);
        }
        Ok(file_identity(&self.path).as_ref() == Some(&self.identity)
            && sha256_hex(&fs::read(&self.path).map_err(|e| io_err(&self.path, e))?)
                == self.previous)
    }

    fn stage(&self, body: &str) -> Result<tempfile::TempPath> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| invalid("missing sessions directory"))?;
        let mut temp = NamedTempFile::new_in(parent).map_err(|e| io_err(parent, e))?;
        temp.write_all(body.as_bytes())
            .and_then(|()| temp.as_file().sync_all())
            .map_err(|e| io_err(parent, e))?;
        Ok(temp.into_temp_path())
    }

    fn publish(&self, temp: tempfile::TempPath) -> Result<i128> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| invalid("missing mirror directory"))?;
        let new = allocated(&temp)?;
        if self.missing {
            temp.persist_noclobber(&self.path)
                .map_err(|e| io_err(&self.path, e.error))?;
            return Ok(-i128::from(new));
        }
        // Capture the actual directory entry before trusting its identity. Even a
        // publisher outside the lock protocol must never be overwritten by rename.
        let holding = tempfile::Builder::new()
            .prefix(SET_ASIDE)
            .tempdir_in(parent)
            .map_err(|e| io_err(parent, e))?
            .keep();
        let old = holding.join("original");
        if let Err(err) = fs::rename(&self.path, &old) {
            fs::remove_dir(&holding).map_err(|e| io_err(&holding, e))?;
            return Err(io_err(&self.path, err));
        }
        let verified = identity_at(&old, &self.path).as_ref() == Some(&self.identity)
            && fs::read(&old).is_ok_and(|bytes| sha256_hex(&bytes) == self.previous);
        let result = if verified {
            temp.persist_noclobber(&self.path)
                .map_err(|e| io_err(&self.path, e.error))
        } else {
            Err(invalid("mirror changed during publication"))
        };
        if result.is_err() {
            // Restore the displaced file only if no one claimed the name. Never
            // discard an unexpected winner, even when the original name is taken.
            if fs::hard_link(&old, &self.path).is_err() {
                return Err(invalid(format!(
                    "mirror conflict; displaced entry kept at {}",
                    old.display()
                )));
            }
        }
        fs::remove_file(&old).map_err(|e| io_err(&old, e))?;
        fs::remove_dir(&holding).map_err(|e| io_err(&holding, e))?;
        result?;
        Ok(i128::from(self.allocated) - i128::from(new))
    }
}

#[cfg(unix)]
fn allocated(path: &Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::symlink_metadata(path)
        .map_err(|e| io_err(path, e))?
        .blocks()
        * 512)
}

#[cfg(not(unix))]
fn allocated(_: &Path) -> Result<u64> {
    Err(invalid("unknown allocation"))
}

struct Edit {
    session: String,
    generation: u64,
    target: String,
    turns: BTreeSet<String>,
    original: String,
    reduction: u64,
    mirror: Option<Mirror>,
}

fn candidate(
    db: &Connection,
    root: &Path,
    id: &str,
    origin: &Origin,
    now: u64,
    e: &Evidence,
) -> Result<Option<Edit>> {
    let Some(end) = origin.ended else {
        return Ok(None);
    };
    if now.checked_sub(end).is_none_or(|age| age < KEEP_MS)
        || end < origin.created
        || origin.created == 0
    {
        return Ok(None);
    }
    let Some((task_gen, raw)) = db
        .query_row(
            "SELECT generation,body FROM scheduled_tasks WHERE id=?1",
            [id],
            |r| Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let task: ScheduledTask = serde_json::from_str(&raw)?;
    let session = format!("scheduled:{id}");
    if task.id != id
        || task.created_at_ms != Some(origin.created)
        || task.machine_id.as_ref() != Some(&origin.owner)
        || origin.task != Some(task_gen)
        || task.enabled
        || task.next_run_ms.is_some()
        || task.claim_token.is_some()
        || task.claimed_at_ms.is_some()
        || !matches!(
            task.status.as_str(),
            "completed" | "cancelled" | "rested" | "submitted"
        )
        || task.schedule.starts_with("when ") != (origin.watch == 1)
        || !valid_watch(db, id, origin)?
        || !settled(db, &session, &task, e, end)?
    {
        return Ok(None);
    }
    let stem = session_file_stem(&session);
    let state = root.join("state");
    let pending = state.join("outbound-records");
    if present(&pending, true)?
        && present(&pending.join(&stem), true)?
        && fs::read_dir(pending.join(&stem))
            .map_err(|err| io_err(&pending, err))?
            .next()
            .is_some()
    {
        return Ok(None);
    }
    let (body, generation): (String, u64) = db.query_row(
        "SELECT body,generation FROM runtime_blobs WHERE key=?1 AND authoritative=1",
        [format!("{PREFIX}{id}")],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let original = sha256_hex(body.as_bytes());
    let original_len = body.len();
    let repair = origin.published.is_some();
    if repair && origin.mirror.is_none() {
        return Ok(None);
    }
    let Some(expected) = origin.history.filter(|g| *g > 0) else {
        return Ok(None);
    };
    if expected.checked_add(u64::from(repair)) != Some(generation) {
        return Ok(None);
    }
    let replacement = if let Some(published) = &origin.published {
        if *published != original {
            return Ok(None);
        }
        body
    } else {
        let Some(smaller) = shorten(&body, &e.turns)? else {
            return Ok(None);
        };
        smaller
    };
    let reduction = if repair {
        0
    } else {
        (original_len - replacement.len()) as u64
    };
    let dir = state.join("sessions");
    let path = dir.join(format!("{stem}.history.json"));
    let dir_present = present(&dir, true)?;
    let exists = dir_present && present(&path, false)?;
    let mirror = if exists || repair && origin.mirror.is_some() {
        let ids = state.join("session-ids");
        let record = ids.join(format!("{stem}.json"));
        if !dir_present || !present(&ids, true)? || !present(&record, false)? {
            return Err(invalid("mirror directory or owner record unavailable"));
        }
        let mapped: Value =
            serde_json::from_slice(&fs::read(&record).map_err(|e| io_err(&record, e))?)?;
        if mapped["session_id"].as_str() != Some(session.as_str()) {
            return Err(invalid("mirror owner does not match"));
        }
        if !exists {
            Some(Mirror {
                path,
                identity: String::new(),
                previous: String::new(),
                bytes: 0,
                missing: true,
                allocated: 0,
            })
        } else {
            let disk = fs::read(&path).map_err(|err| io_err(&path, err))?;
            if repair && disk == replacement.as_bytes() {
                return Ok(Some(Edit {
                    session,
                    generation,
                    target: original.clone(),
                    turns: e.turns.clone(),
                    original,
                    reduction: 0,
                    mirror: None,
                }));
            }
            let previous = sha256_hex(&disk);
            let expected = if repair {
                origin.previous.as_ref()
            } else {
                Some(&original)
            };
            if expected != Some(&previous) || disk.len() <= replacement.len() {
                return Err(invalid("history mirror differs from the saved generation"));
            }
            let identity =
                file_identity(&path).ok_or_else(|| invalid("mirror identity changed"))?;
            if repair && origin.mirror.as_ref() != Some(&identity) {
                return Err(invalid("the original mirror was replaced"));
            }
            Some(Mirror {
                allocated: allocated(&path)?,
                path,
                identity,
                previous,
                bytes: (disk.len() - replacement.len()) as u64,
                missing: false,
            })
        }
    } else if repair {
        return Ok(None);
    } else {
        None
    };
    Ok(Some(Edit {
        session,
        generation,
        target: sha256_hex(replacement.as_bytes()),
        turns: e.turns.clone(),
        original,
        reduction,
        mirror,
    }))
}

fn plan(
    db: &Connection,
    root: &Path,
    machine: Option<&str>,
    now: u64,
    apply: bool,
) -> Result<(HistoryCompaction, Vec<Edit>)> {
    let protected = db.query_row(
        "SELECT count(*) FROM runtime_blobs WHERE key GLOB 'session_history:scheduled:*'",
        [],
        |r| r.get(0),
    )?;
    let mut report = HistoryCompaction {
        protected,
        pending_mirrors: db.query_row(
            "SELECT count(*) FROM runtime_blobs WHERE key GLOB 'scheduled_origin:*'
             AND json_type(body,'$.published')='text' AND json_type(body,'$.mirror')='text'",
            [],
            |r| r.get(0),
        )?,
        ..HistoryCompaction::default()
    };
    let Some(owner) = machine.filter(|m| !m.is_empty() && *m != "another machine") else {
        return Ok((report, vec![]));
    };
    let Some(file) = file_identity(&bundle_db_path(root)) else {
        return Ok((report, vec![]));
    };
    let Some(Custody { copy, .. }) = Custody::of(db, &bundle_db_path(root))? else {
        report.custody_unverified = true;
        return Ok((report, vec![]));
    };
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_blobs WHERE key='machine' AND authoritative=1 AND json_extract(body,'$')=?1)",
        [owner], |r| r.get::<_,bool>(0),
    )? {return Ok((report,vec![]));}
    let mut hash = Sha256::new();
    let mut edits = Vec::new();
    let evidence = evidence(db, owner)?;
    let mut stmt = db.prepare(
        "SELECT s.id,o.body FROM scheduled_tasks s JOIN runtime_blobs o ON o.key='scheduled_origin:'||s.id
         JOIN runtime_blobs h ON h.key='session_history:scheduled:'||s.id
         WHERE o.authoritative=1 AND h.authoritative=1 AND h.generation>0 ORDER BY s.id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let raw: String = row.get(1)?;
        let origin: Origin = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(error) => {
                report.conflicts += 1;
                report
                    .mirror_errors
                    .push(format!("unreadable local history record: {error}"));
                continue;
            }
        };
        if origin.owner != owner || origin.file != file || origin.copy != copy {
            continue;
        }
        let Some(e) = evidence.get(&format!("scheduled:{id}")) else {
            continue;
        };
        let edit = match candidate(db, root, &id, &origin, now, e) {
            Ok(Some(edit)) => edit,
            Ok(None) => continue,
            Err(err @ (ArcError::Invalid { .. } | ArcError::Io { .. } | ArcError::Json(_))) => {
                report.conflicts += 1;
                report.mirror_errors.push(err.to_string());
                continue;
            }
            Err(err) => return Err(err),
        };
        hash.update(serde_json::to_vec(&(
            &id,
            &raw,
            edit.generation,
            &edit.original,
            &edit.target,
            edit.mirror.as_ref().map(|m| (&m.identity, &m.previous)),
        ))?);
        report.eligible += 1;
        report.protected -= 1;
        report.payload_bytes += edit.reduction;
        report.mirror_bytes += edit.mirror.as_ref().map_or(0, |m| m.bytes);
        if apply {
            edits.push(edit);
        }
    }
    if report.eligible > 0 {
        report.confirmation = Some(format!("{:x}", hash.finalize()));
    }
    Ok((report, edits))
}

// A delayed old binary holds its ArcStore even after COMMIT, until after its mirror
// callback. WAL's EXCLUSIVE locking mode must be requested before the first database
// access. BEGIN EXCLUSIVE alone in normal WAL mode would still admit other connections.
fn exclusive(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::ZERO)?;
    let mode: String = db.query_row("PRAGMA locking_mode=EXCLUSIVE", [], |r| r.get(0))?;
    if mode != "exclusive" {
        return Err(invalid("could not exclude other writers"));
    }
    db.execute_batch("PRAGMA synchronous=FULL; BEGIN EXCLUSIVE; COMMIT;")?;
    let journal: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    if journal != "wal" {
        return Err(invalid("expected the original WAL database"));
    }
    let probe = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    probe.busy_timeout(Duration::ZERO)?;
    match probe.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
        r.get::<_, u64>(0)
    }) {
        Err(rusqlite::Error::SqliteFailure(code, _))
            if code.code == rusqlite::ErrorCode::DatabaseBusy =>
        {
            Ok(db)
        }
        _ => Err(invalid("could not verify exclusive access to the database")),
    }
}

/// With no confirmation, inspect only. A confirmation must match this exact plan
/// recomputed offline; no caller can supply a cutoff or substitute a list of ids.
pub fn scheduled_history(
    root: &Path,
    machine: Option<&str>,
    now: u64,
    confirmation: Option<&str>,
) -> Result<HistoryCompaction> {
    compact(root, machine, now, confirmation, true)
}

fn compact(
    root: &Path,
    machine: Option<&str>,
    now: u64,
    confirmation: Option<&str>,
    vacuum: bool,
) -> Result<HistoryCompaction> {
    let path = bundle_db_path(root);
    if !present(&root.join("state"), true)? || !path.try_exists().map_err(|e| io_err(&path, e))? {
        if confirmation.is_some() {
            return Err(invalid("the previewed database is gone"));
        }
        return Ok(HistoryCompaction::default());
    }
    let apply = confirmation.is_some();
    let _publishers = if apply {
        Some(no_history_writers(&root.join("state"))?)
    } else {
        None
    };
    let mut db = if apply {
        exclusive(&path)?
    } else {
        crate::query::open_readonly_connection(&path)?
    };
    if crate::schema::supported_version(&db)? != crate::SCHEMA_VERSION {
        return Err(invalid("database needs migration"));
    }
    let tx = db.transaction_with_behavior(if apply {
        TransactionBehavior::Exclusive
    } else {
        TransactionBehavior::Deferred
    })?;
    let (mut report, edits) = plan(&tx, root, machine, now, apply)?;
    if !apply {
        report.leftovers = leftovers(root);
        return Ok(report);
    }
    if report.confirmation.as_deref() != confirmation {
        return Err(invalid("the preview no longer matches"));
    }
    report.confirmation = None;
    let (before, allocated_before) = crate::database_footprint(&path)?;
    report.database_before = Some(before);
    let mut staged = Vec::new();
    let mut written = Vec::new();
    for edit in edits {
        // Re-read one body at a time: a large backlog must not live in RAM as a second database.
        let key = format!("session_history:{}", edit.session);
        let body: String = tx.query_row(
            "SELECT body FROM runtime_blobs WHERE key=?1 AND generation=?2 AND authoritative=1",
            params![key, edit.generation],
            |r| r.get(0),
        )?;
        if sha256_hex(body.as_bytes()) != edit.original {
            return Err(invalid("history changed during compaction"));
        }
        let replacement = if edit.reduction == 0 {
            body
        } else {
            shorten(&body, &edit.turns)?.ok_or_else(|| invalid("history no longer eligible"))?
        };
        if sha256_hex(replacement.as_bytes()) != edit.target {
            return Err(invalid("history projection changed"));
        }
        written.push((
            edit.session.clone(),
            edit.target.clone(),
            edit.mirror.as_ref().map(|m| m.path.clone()),
        ));
        let mirror_id = edit.mirror.as_ref().map(|m| m.identity.clone());
        if let Some(mirror) = edit.mirror {
            let temp = mirror.stage(&replacement)?;
            if !mirror.matches()? {
                return Err(invalid("mirror changed since preview"));
            }
            staged.push((
                mirror,
                temp,
                edit.reduction == 0,
                edit.session.clone(),
                edit.target.clone(),
            ));
        } else if edit.reduction == 0 {
            acknowledge(&tx, &edit.session, &edit.target)?;
            report.pending_mirrors -= 1;
        }
        if edit.reduction == 0 {
            continue;
        }
        if !matches!(
            apply_session_history_cas_in_tx(
                &tx,
                &edit.session,
                &key,
                &replacement,
                edit.generation
            )
            .map_err(|error| invalid(error.to_string()))?,
            HistoryCasOutcome::Committed(..)
        ) {
            return Err(invalid("history generation changed"));
        }
        let id = edit
            .session
            .strip_prefix("scheduled:")
            .ok_or_else(|| invalid("not scheduled"))?;
        let n=tx.execute(
            "UPDATE runtime_blobs SET generation=generation+1,
             body=json_set(body,'$.previous',?1,'$.published',?2,'$.mirror',?4) WHERE key='scheduled_origin:'||?3",
            params![edit.original,edit.target,id,mirror_id],
        )?;
        if n != 1 {
            return Err(invalid("lost the local history record"));
        }
    }
    let custody = Custody::advance(&tx, &path)?;
    tx.commit()?;
    if let Some(Err(e)) = custody.map(|c| c.save(&path)) {
        report.mirror_errors.push(e.to_string());
    }
    // Keep both locks across publication. A lost acknowledgment can be retried
    // only if local custody still holds and the committed generation still wins.
    report.mirror_bytes = 0;
    report.allocated_mirror_change = Some(0);
    for (mirror, temp, retry, session, target) in staged {
        match mirror.publish(temp) {
            Ok(delta) => {
                report.mirror_bytes += mirror.bytes;
                report.allocated_mirror_change = report.allocated_mirror_change.map(|n| n + delta);
                if let Err(error) = acknowledge(&db, &session, &target) {
                    if !retry {
                        report.pending_mirrors += 1;
                    }
                    report.mirror_errors.push(error.to_string());
                } else if retry {
                    report.pending_mirrors -= 1;
                }
            }
            Err(e) => {
                if !retry {
                    report.pending_mirrors += 1;
                }
                for (_, _, file) in written.iter_mut().filter(|w| w.0 == session) {
                    *file = None;
                }
                report.mirror_errors.push(e.to_string());
                report.allocated_mirror_change = None;
            }
        }
    }
    // Nothing after the commit may turn a partial result into a pre-commit error.
    // Measure with both locks still held; the connection closing later isn't our saving.
    let reclaimed = (|| -> Result<()> {
        report.reusable_bytes_before_vacuum = Some(db.query_row(
            "SELECT page_size*freelist_count FROM pragma_page_size,pragma_freelist_count",
            [],
            |r| r.get(0),
        )?);
        if vacuum {
            db.execute_batch("VACUUM")?;
            report.vacuumed = true;
            report.checkpoint_busy =
                db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        }
        let (after, allocated_after) = crate::database_footprint(&path)?;
        report.database_after = Some(after);
        report.allocated_database_change = allocated_before
            .zip(allocated_after)
            .map(|(a, b)| i128::from(a) - i128::from(b));
        Ok(())
    })();
    if let Err(e) = reclaimed {
        report.reclamation_error = Some(e.to_string());
    }
    for (session, target, file) in &written {
        if let Err(e) = reads_back(&db, session, target, file.as_deref()) {
            report.conflicts += 1;
            report.mirror_errors.push(e.to_string());
        }
    }
    report.leftovers = leftovers(root);
    Ok(report)
}

/// The old session files that a run cut off in the middle of [`Mirror::publish`] left behind.
fn leftovers(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join("state/sessions")) else {
        return vec![];
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(SET_ASIDE))
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// What the database and the session file hold now, read back after publication.
fn reads_back(db: &Connection, session: &str, target: &str, mirror: Option<&Path>) -> Result<()> {
    let body: String = db.query_row(
        "SELECT body FROM runtime_blobs WHERE key='session_history:'||?1",
        [session],
        |r| r.get(0),
    )?;
    if sha256_hex(body.as_bytes()) != target {
        return Err(invalid(format!("{session} doesn't read back as written")));
    }
    if let Some(path) = mirror {
        let file = fs::read(path).map_err(|e| io_err(path, e))?;
        if sha256_hex(&file) != target {
            return Err(invalid(format!(
                "{} doesn't read back as written",
                path.display()
            )));
        }
    }
    Ok(())
}

fn acknowledge(db: &Connection, session: &str, target: &str) -> Result<()> {
    let n = db.execute(
        "UPDATE runtime_blobs SET body=json_remove(body,'$.previous','$.mirror'), generation=generation+1
         WHERE key='scheduled_origin:'||?1 AND json_extract(body,'$.published')=?2",
        params![session.strip_prefix("scheduled:").ok_or_else(||invalid("not scheduled"))?,target],
    )?;
    if n != 1 {
        return Err(invalid("mirror publication not acknowledged"));
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn shared_history_locks_release_with_copied_files_retained() {
        let dir = tempfile::tempdir().unwrap();
        let first = history_writer(dir.path()).unwrap().unwrap();
        let first_copy = first.0.try_clone().unwrap();
        let second = history_writer(dir.path()).unwrap().unwrap();
        let second_copy = second.0.try_clone().unwrap();
        let observer = File::open(dir.path()).unwrap();
        assert!(matches!(
            observer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        let independent = tempfile::tempdir().unwrap();
        let other = File::open(independent.path()).unwrap();
        other.try_lock().unwrap();
        other.unlock().unwrap();
        drop(first);
        assert!(matches!(
            observer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(second);
        observer.try_lock().unwrap();
        drop(first_copy);
        drop(second_copy);
        let contender = File::open(dir.path()).unwrap();
        assert!(matches!(
            contender.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        observer.unlock().unwrap();
        contender.try_lock().unwrap();
        contender.unlock().unwrap();
    }

    #[test]
    fn exclusive_history_lock_releases_with_a_copied_file_retained() {
        let dir = tempfile::tempdir().unwrap();
        let owner = no_history_writers(dir.path()).unwrap();
        let copy = owner.0.try_clone().unwrap();
        let observer = File::open(dir.path()).unwrap();
        assert!(matches!(
            observer.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        assert!(no_history_writers(dir.path()).is_err());
        assert!(matches!(
            observer.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(owner);
        observer.try_lock().unwrap();
        drop(copy);
        assert!(no_history_writers(dir.path()).is_err());
        observer.unlock().unwrap();
        drop(no_history_writers(dir.path()).unwrap());
        observer.try_lock().unwrap();
    }

    #[test]
    fn an_outside_publisher_winning_after_the_last_check_keeps_its_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.history.json");
        fs::write(&path, "old bytes").unwrap();
        let mirror = Mirror {
            path: path.clone(),
            identity: file_identity(&path).unwrap(),
            previous: sha256_hex(b"old bytes"),
            missing: false,
            allocated: allocated(&path).unwrap(),
            bytes: 6,
        };
        let staged = mirror.stage("new").unwrap();
        assert!(mirror.matches().unwrap());
        let other = dir.path().join("independent");
        fs::write(&other, "not our data").unwrap();
        fs::rename(other, &path).unwrap();
        assert!(mirror.publish(staged).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "not our data");
    }
}
