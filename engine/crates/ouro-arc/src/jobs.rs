//! Persistent background-job registry. A daemon restart marks jobs whose process is gone
//! as `dead` instead of leaving them `running` forever.

use crate::error::{ArcError, Result};
use crate::machine::remembered;
use crate::store::ArcStore;
use crate::util::{from_i64, sha256_hex, to_i64};
use rusqlite::{OptionalExtension, params};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Exited,
    Dead,
    Killed,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Exited => "exited",
            JobStatus::Dead => "dead",
            JobStatus::Killed => "killed",
        }
    }

    fn parse(s: &str, id: &str) -> Result<Self> {
        Ok(match s {
            "running" => JobStatus::Running,
            "exited" => JobStatus::Exited,
            "dead" => JobStatus::Dead,
            "killed" => JobStatus::Killed,
            other => {
                return Err(ArcError::CorruptRow {
                    table: "jobs".into(),
                    id: id.into(),
                    detail: format!("unknown status `{other}`"),
                });
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewJob {
    pub job_id: String,
    pub pid: u32,
    pub pgid: Option<u32>,
    /// Process start time, so a reused pid is not mistaken for the original process.
    pub start_time_ns: u64,
    /// Native macOS start evidence; absent in legacy records.
    pub start_unix_us: Option<u64>,
    pub command: String,
    pub sandbox_profile: String,
    pub log_path: String,
    /// Where it was started from. Not in [`JobRecord`], which queries and tools show.
    pub source: crate::Source,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    pub job_id: String,
    pub pid: u32,
    pub pgid: Option<u32>,
    pub start_time_ns: u64,
    pub start_unix_us: Option<u64>,
    pub command: String,
    pub sandbox_profile: String,
    pub status: JobStatus,
    pub exit_code: Option<i32>,
    pub log_path: String,
    pub generation: u64,
    /// The machine it was started on ([`ArcStore::machine`]), the only one that can judge its pid.
    pub machine_id: Option<String>,
}

type JobRow = (
    String,
    i64,
    Option<i64>,
    i64,
    String,
    String,
    String,
    Option<i32>,
    String,
    i64,
    Option<String>,
    Option<i64>,
);

const JOB_COLS: &str = "job_id, pid, pgid, start_time_ns, command, sandbox_profile, status, \
                        exit_code, log_path, generation, machine_id";

fn job_columns(conn: &rusqlite::Connection) -> Result<String> {
    let native: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('jobs') WHERE name = 'start_unix_us')",
        [],
        |r| r.get(0),
    )?;
    Ok(format!(
        "{JOB_COLS}, {}",
        if native { "start_unix_us" } else { "NULL" }
    ))
}

fn read_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
        r.get(11)?,
    ))
}

fn build_job(row: JobRow) -> Result<JobRecord> {
    let (
        job_id,
        pid,
        pgid,
        start,
        command,
        profile,
        status,
        exit_code,
        log_path,
        generation,
        machine_id,
        start_unix_us,
    ) = row;
    let narrow = |v: i64, col: &str| -> Result<u32> {
        u32::try_from(from_i64(v, "jobs", &job_id, col)?).map_err(|_| ArcError::CorruptRow {
            table: "jobs".into(),
            id: job_id.clone(),
            detail: format!("`{col}` out of range"),
        })
    };
    Ok(JobRecord {
        pid: narrow(pid, "pid")?,
        pgid: pgid.map(|v| narrow(v, "pgid")).transpose()?,
        start_time_ns: from_i64(start, "jobs", &job_id, "start_time_ns")?,
        start_unix_us: start_unix_us
            .map(|v| from_i64(v, "jobs", &job_id, "start_unix_us"))
            .transpose()?,
        status: JobStatus::parse(&status, &job_id)?,
        generation: from_i64(generation, "jobs", &job_id, "generation")?,
        command,
        sandbox_profile: profile,
        exit_code,
        log_path,
        machine_id,
        job_id,
    })
}

/// Starts the keys in `runtime_blobs` under which jobs' sources are.
pub(crate) const JOB_SOURCE: &str = "job_source:";

fn source_key(job_id: &str) -> String {
    format!("{JOB_SOURCE}{job_id}")
}

impl ArcStore {
    /// A log label, never an authorization check. A random salt local to this database keeps
    /// someone with just the logs from guessing a chat or phone number by hashing candidates.
    pub fn shell_session_id(&self, session: &str) -> Result<String> {
        let db = self.lock_conn();
        let read = || {
            db.query_row(
                "SELECT json_extract(body, '$') FROM runtime_blobs WHERE key = 'shell_session_salt'",
                [],
                |row| row.get::<_, String>(0),
            )
        };
        let salt = match read().optional()? {
            Some(salt) => salt,
            None => {
                // Another daemon may have won the first insert. Both must use the saved salt.
                db.execute(
                    "INSERT INTO runtime_blobs (key, body) VALUES ('shell_session_salt', json_quote(hex(randomblob(32)))) \
                     ON CONFLICT(key) DO NOTHING",
                    [],
                )?;
                read()?
            }
        };
        if salt.len() != 64 || !salt.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ArcError::CorruptRow {
                table: "runtime_blobs".into(),
                id: "shell_session_salt".into(),
                detail: "expected a 32-byte hexadecimal salt".into(),
            });
        }
        Ok(sha256_hex(&serde_json::to_vec(&(session, salt))?))
    }

    pub fn register_job(&self, job: &NewJob) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO jobs (job_id, pid, pgid, start_time_ns, command, sandbox_profile, \
                 status, log_path, generation, machine_id, start_unix_us) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7, 1, ?8, ?9)",
                params![
                    job.job_id,
                    job.pid,
                    job.pgid,
                    to_i64(job.start_time_ns, "start_time_ns")?,
                    job.command,
                    job.sandbox_profile,
                    job.log_path,
                    remembered(tx)?,
                    job.start_unix_us
                        .map(|v| to_i64(v, "start_unix_us"))
                        .transpose()?
                ],
            )?;
            // A job stays on its machine, and so does its source: this table is never exported.
            tx.conn().execute(
                "INSERT INTO runtime_blobs (key, body) VALUES (?1, ?2)",
                params![source_key(&job.job_id), serde_json::to_string(&job.source)?],
            )?;
            Ok(())
        })
    }

    /// Where a job was started from: unknown for one from before this was kept.
    pub fn job_source(&self, job_id: &str) -> Result<crate::Source> {
        let kept: Option<String> = self
            .lock_conn()
            .query_row(
                "SELECT body FROM runtime_blobs WHERE key = ?1",
                [source_key(job_id)],
                |row| row.get(0),
            )
            .optional()?;
        let read = kept.and_then(|body| serde_json::from_str(&body).ok());
        Ok(read.unwrap_or_default())
    }

    pub fn get_job(&self, job_id: &str) -> Result<Option<JobRecord>> {
        self.read_transaction(|tx| {
            tx.conn()
                .query_row(
                    &format!(
                        "SELECT {} FROM jobs WHERE job_id = ?1",
                        job_columns(tx.conn())?
                    ),
                    params![job_id],
                    read_job,
                )
                .optional()?
                .map(build_job)
                .transpose()
        })
    }

    pub fn list_jobs(&self, status: Option<JobStatus>) -> Result<Vec<JobRecord>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(&format!(
                "SELECT {} FROM jobs WHERE (?1 IS NULL OR status = ?1) ORDER BY job_id",
                job_columns(tx.conn())?,
            ))?;
            let rows = stmt
                .query_map(params![status.map(JobStatus::as_str)], read_job)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows.into_iter().map(build_job).collect()
        })
    }

    /// Status needs no job details. Older v7 stores don't yet have the machine column.
    pub fn running_job_count(&self) -> Result<usize> {
        self.read_transaction(|tx| {
            Ok(tx.conn().query_row(
                "SELECT count(*) FROM jobs WHERE status = 'running'",
                [],
                |row| row.get(0),
            )?)
        })
    }

    /// CAS status change (`exited`, `killed`, ...). Returns the new generation.
    pub fn set_job_status(
        &self,
        job_id: &str,
        expected_generation: u64,
        status: JobStatus,
        exit_code: Option<i32>,
    ) -> Result<u64> {
        self.transaction(|tx| {
            let changed = tx.conn().execute(
                "UPDATE jobs SET status = ?1, exit_code = ?2, generation = generation + 1 \
                 WHERE job_id = ?3 AND generation = ?4",
                params![
                    status.as_str(),
                    exit_code,
                    job_id,
                    to_i64(expected_generation, "generation")?
                ],
            )?;
            if changed == 1 {
                return Ok(expected_generation + 1);
            }
            let actual: Option<i64> = tx
                .conn()
                .query_row(
                    "SELECT generation FROM jobs WHERE job_id = ?1",
                    params![job_id],
                    |r| r.get(0),
                )
                .optional()?;
            match actual {
                Some(g) => Err(ArcError::Conflict {
                    kind: "jobs".into(),
                    id: job_id.into(),
                    expected: expected_generation,
                    actual: from_i64(g, "jobs", job_id, "generation")?,
                }),
                None => Err(ArcError::NotFound {
                    kind: "jobs".into(),
                    id: job_id.into(),
                }),
            }
        })
    }

    /// Restart reconciliation: every `running` job for which `is_alive` is false becomes
    /// `dead`. Returns the ids marked dead, in id order.
    pub fn mark_orphans_dead(&self, is_alive: &dyn Fn(&JobRecord) -> bool) -> Result<Vec<String>> {
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(&format!(
                "SELECT {} FROM jobs WHERE status = 'running' ORDER BY job_id",
                job_columns(tx.conn())?,
            ))?;
            let rows = stmt
                .query_map([], read_job)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);
            let mut dead = Vec::new();
            for row in rows {
                let job = build_job(row)?;
                if !is_alive(&job) {
                    tx.conn().execute(
                        "UPDATE jobs SET status = 'dead', generation = generation + 1 \
                         WHERE job_id = ?1",
                        params![job.job_id],
                    )?;
                    dead.push(job.job_id);
                }
            }
            Ok(dead)
        })
    }
}

/// Kind of the generic records that hold job monitors, each kept under the id of the scheduled
/// task it wakes.
pub const KIND_JOB_MONITORS: &str = "job_monitors";
/// Kind of the generic records that hold the jobs handed off with `hand_off`, each kept under the id
/// of the scheduled task that runs it.
pub const KIND_HAND_OFFS: &str = "hand_offs";
/// Status of a scheduled task that waits for its job monitor to fire, or of a handed-off job that
/// waits to be started or answered. Only `active` tasks are
/// claimed, so a daemon that doesn't know monitors leaves it alone.
pub const TASK_WATCHING: &str = "watching";
/// A watch held by request, including any wake already in the queue.
pub const TASK_PAUSED: &str = "paused";

/// What wakes the agent from a monitored background job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeOn {
    /// The job exits.
    Exit,
    /// A line of its output matches `pattern`.
    Line,
    /// An event matches `pattern`: a line in the events log ([`events_log_path`]), with no job.
    Event,
}

/// The events log: one line per event the daemon's senses hear (`github ...`, `appstore ...`,
/// `tailscale ...`), which event monitors read as a line monitor reads its job's output.
pub fn events_log_path(bundle_root: &std::path::Path) -> std::path::PathBuf {
    bundle_root.join("state").join("events").join("events.log")
}

/// A watch can be waiting, due, or between a turn ending and its wake being settled.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WatchPosition {
    pub status: String,
    pub next_run_ms: Option<u64>,
}

/// A background job the daemon watches with no model turn, waking the agent through a scheduled
/// task when its condition holds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct JobMonitor {
    pub job_id: String,
    pub command: String,
    pub cwd: String,
    /// The command only reads a durable condition or history and needs no source-machine files,
    /// directories or sign-in. Undeclared commands are never restarted on another copy.
    #[serde(default)]
    pub portable: bool,
    /// Advances only when another copy takes this watch, so a returning owner can relinquish it.
    #[serde(default)]
    pub copy_epoch: u64,
    /// Explicit pause/resume changes travel independently of the machine that owns the job.
    #[serde(default)]
    pub control_epoch: u64,
    /// Changed settings travel the same way, apart from those, so neither undoes the other.
    #[serde(default)]
    pub settings_epoch: u64,
    /// Matching lines already represented by a wake, for replaying history on another copy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copy_seen: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_reason: Option<String>,
    pub wake_on: WakeOn,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    pub expires_at_ms: u64,
    pub max_wakes: u32,
    #[serde(default)]
    pub debounce_ms: u64,
    /// Wakes fired so far, of the `max_wakes` asked for.
    #[serde(default)]
    pub wakes: u32,
    /// Wakes fired besides those, for nothing but lines an earlier run had printed.
    #[serde(default)]
    pub uncounted_wakes: u32,
    /// How far into the job's log lines have been read.
    #[serde(default)]
    pub offset: u64,
    /// Last successful check of the exit condition or log, saved with the next change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scan_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seen_stopped_ms: Option<u64>,
    /// When the watch read a complete event, whether or not it matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_seen_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scan_failed: bool,
    /// Matching lines not yet woken for, the latest kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched: Vec<String>,
    /// The same, for lines an earlier run of the command had printed too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repeats: Vec<String>,
    /// How many lines before those weren't kept.
    #[serde(default, skip_serializing_if = "LeftOut::is_none")]
    pub left_out: LeftOut,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_since_ms: Option<u64>,
    /// Hashes of the matching lines earlier runs printed, less those this run has printed again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to_repeat: Vec<String>,
    /// How the job ended, once it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<MonitorEnd>,
    /// Times the command was started again after its process vanished, since it last ran well.
    #[serde(default)]
    pub relaunches: u32,
    /// Times in a row the command couldn't be started again.
    #[serde(default)]
    pub failed_starts: u32,
    /// When the next try is due after one that couldn't start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_start_ms: Option<u64>,
    /// When a command started again was first seen running. Unset once it has run well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_since_ms: Option<u64>,
    /// The wake whose turn is queued or running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<MonitorWake>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_from: Option<WatchPosition>,
    /// Drain the previous job's log before starting a fresh command on resume.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume_job: bool,
    /// Asked to run the command afresh, however the job stands: one still running is stopped, and
    /// one that has exited is no news. `resume_job` is set with it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_again: bool,
    /// True once the monitor has nothing left to do.
    #[serde(default)]
    pub done: bool,
}

/// How many matching lines a monitor let go of, because it keeps only the latest.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LeftOut {
    #[serde(default)]
    pub matched: usize,
    /// Those an earlier run of the command had printed too, counted apart.
    #[serde(default)]
    pub repeats: usize,
    /// The jobs whose logs have them: a command started again runs as another job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<String>,
}

impl LeftOut {
    pub fn total(&self) -> usize {
        self.matched + self.repeats
    }

    fn is_none(&self) -> bool {
        self.total() == 0
    }
}

/// How a monitored job ended.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MonitorEnd {
    /// `exited`, `expired` (stopped at its expiry), `crashed` (vanished and could not be started
    /// again) or `stopped` (killed by the agent or a person).
    pub reason: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
}

/// One wake of a monitor: why, and what it saw.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MonitorWake {
    /// `matched`, or the reason the job ended.
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
    /// Lines an earlier run of the command had printed too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repeats: Vec<String>,
    /// How many lines before those weren't kept.
    #[serde(default, skip_serializing_if = "LeftOut::is_none")]
    pub left_out: LeftOut,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub tail: String,
    /// True when the monitor stops after this wake.
    pub last: bool,
    pub at_ms: u64,
    /// Times this wake's turn has been run again after failing or being cut off.
    #[serde(default)]
    pub attempts: u32,
}
