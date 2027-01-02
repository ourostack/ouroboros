//! The single SQLite WAL database and its generation-checked record API.
//!
//! Every mutable record carries a monotonic `generation`; updates are
//! `UPDATE ... WHERE id = ? AND generation = ?` and a mismatch is [`ArcError::Conflict`].
//! Every write runs inside an `IMMEDIATE` transaction, so a failure leaves nothing behind.

use crate::error::{ArcError, Result, io_err};
use crate::query::open_readonly_connection;
use crate::schema;
use crate::util::{from_i64, to_i64, validate_id};
use ouro_core::private_files;
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, params_from_iter};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

/// How long every SQLite connection waits on lock contention before giving up.
pub(crate) const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const OPEN_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(5);
const OPEN_RETRY_MAX_BACKOFF: Duration = Duration::from_millis(50);

pub const KIND_OBLIGATIONS: &str = "obligations";
pub const KIND_OBLIGATIONS_INNER: &str = "obligations/inner";
pub const KIND_CARES: &str = "cares";
pub const KIND_EPISODES: &str = "episodes";
pub const KIND_PACKETS: &str = "packets";
pub const KIND_HABITS: &str = "habits";
pub const KIND_SCHEDULED_TASKS: &str = "scheduled_tasks";
pub const KIND_PRESENCE: &str = "presence";
pub const KIND_EVOLUTION_CASES: &str = "evolution_cases";
pub const KIND_HABIT_RECEIPTS: &str = "habit_receipts";
/// One for each turn a model provider blocked ([`ArcStore::record_daemon_events`]).
pub const KIND_MODEL_BLOCKS: &str = "model_blocks";
/// What stands in a chat for the turns that a model declined, one for each chat, until the usual
/// model answers there. It quotes the chat, so it stays on this machine as the chat does.
pub const KIND_DECLINED_PARTS: &str = "declined_parts";
pub const KIND_CONTEXT_LOSS_SENTINEL: &str = "context_loss_sentinel";

/// Kinds with their own table. Any other kind string lands in `arc_records`.
pub const TYPED_KINDS: &[&str] = &[
    KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER,
    KIND_CARES,
    KIND_EPISODES,
    KIND_PACKETS,
    KIND_HABITS,
    KIND_SCHEDULED_TASKS,
    KIND_PRESENCE,
    KIND_EVOLUTION_CASES,
    KIND_HABIT_RECEIPTS,
    KIND_CONTEXT_LOSS_SENTINEL,
];

#[derive(Debug, Clone, PartialEq)]
pub struct Record<T = Value> {
    pub id: String,
    pub generation: u64,
    pub body: T,
}

/// Obligation lane: human-facing (`outward`) or agent-facing (`inner`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lane {
    Outward,
    Inner,
}

impl Lane {
    pub fn as_str(self) -> &'static str {
        match self {
            Lane::Outward => "outward",
            Lane::Inner => "inner",
        }
    }

    pub fn kind(self) -> &'static str {
        match self {
            Lane::Outward => KIND_OBLIGATIONS,
            Lane::Inner => KIND_OBLIGATIONS_INNER,
        }
    }
}

/// Where a kind lives: a table plus an optional scope column (`lane` or `kind`).
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub table: &'static str,
    scope: Option<(&'static str, String)>,
    path_col: &'static str,
}

pub(crate) struct RawRow {
    pub generation: u64,
    pub body: String,
    pub source_path: Option<String>,
    pub source_sha: Option<String>,
}

impl Target {
    pub(crate) fn resolve(kind: &str) -> Result<Target> {
        let plain = |table: &'static str| Target {
            table,
            scope: None,
            path_col: "source_path",
        };
        let lane = |l: &str| Target {
            table: "obligations",
            scope: Some(("lane", l.to_string())),
            path_col: "source_path",
        };
        Ok(match kind {
            KIND_OBLIGATIONS => lane("outward"),
            KIND_OBLIGATIONS_INNER => lane("inner"),
            KIND_CARES => plain("cares"),
            "intentions" | "commitments" => {
                return Err(ArcError::Invalid {
                    what: "record kind",
                    detail: format!("`{kind}` are promises; store one under `obligations/inner`"),
                });
            }
            KIND_EPISODES => plain("episodes"),
            KIND_PACKETS => plain("packets"),
            KIND_HABITS => plain("habits"),
            KIND_SCHEDULED_TASKS => plain("scheduled_tasks"),
            KIND_PRESENCE => plain("presence"),
            KIND_EVOLUTION_CASES => plain("evolution_cases"),
            KIND_HABIT_RECEIPTS => plain("habit_receipts"),
            KIND_CONTEXT_LOSS_SENTINEL => plain("context_loss_sentinel"),
            other => {
                validate_id("record kind", other)?;
                Target {
                    table: "arc_records",
                    scope: Some(("kind", other.to_string())),
                    path_col: "path",
                }
            }
        })
    }

    pub(crate) fn is_generic(&self) -> bool {
        self.table == "arc_records"
    }

    fn scope_clause(&self, idx: usize) -> String {
        self.scope
            .as_ref()
            .map(|(c, _)| format!(" AND {c} = ?{idx}"))
            .unwrap_or_default()
    }

    fn scope_param(&self) -> Option<Sql> {
        self.scope.as_ref().map(|(_, v)| Sql::Text(v.clone()))
    }
}

fn parse_body<T: DeserializeOwned>(table: &str, id: &str, text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(|e| ArcError::CorruptRow {
        table: table.into(),
        id: id.into(),
        detail: e.to_string(),
    })
}

/// Operations inside one open transaction. Obtained from [`ArcStore::transaction`].
pub struct Tx<'a> {
    conn: &'a Connection,
    /// Written beside the database once this transaction commits.
    pub(crate) custody: std::cell::Cell<Option<crate::retention::Custody>>,
}

impl<'a> Tx<'a> {
    pub(crate) fn conn(&self) -> &'a Connection {
        self.conn
    }

    pub(crate) fn get_raw(&self, t: &Target, id: &str) -> Result<Option<RawRow>> {
        let sql = format!(
            "SELECT generation, body, {}, source_sha256 FROM {} WHERE id = ?1{}",
            t.path_col,
            t.table,
            t.scope_clause(2)
        );
        let mut args = vec![Sql::Text(id.to_string())];
        args.extend(t.scope_param());
        let row = self
            .conn
            .query_row(&sql, params_from_iter(args), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .optional()?;
        row.map(|(g, body, source_path, source_sha)| {
            Ok(RawRow {
                generation: from_i64(g, t.table, id, "generation")?,
                body,
                source_path,
                source_sha,
            })
        })
        .transpose()
    }

    /// Inserts at generation 1. `or_ignore` makes a key collision a no-op (returns false).
    pub(crate) fn insert_raw(
        &self,
        t: &Target,
        id: &str,
        body: &str,
        source_path: &str,
        source_sha: Option<&str>,
        or_ignore: bool,
    ) -> Result<bool> {
        let mut cols = vec!["id"];
        let mut args = vec![Sql::Text(id.to_string())];
        if let Some((c, v)) = &t.scope {
            cols.push(c);
            args.push(Sql::Text(v.clone()));
        }
        cols.extend(["body", "generation", t.path_col, "source_sha256"]);
        args.extend([
            Sql::Text(body.to_string()),
            Sql::Integer(1),
            Sql::Text(source_path.to_string()),
            source_sha.map_or(Sql::Null, |s| Sql::Text(s.to_string())),
        ]);
        let marks: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "INSERT{} INTO {} ({}) VALUES ({})",
            if or_ignore { " OR IGNORE" } else { "" },
            t.table,
            cols.join(", "),
            marks.join(", ")
        );
        Ok(self.conn.execute(&sql, params_from_iter(args))? == 1)
    }

    /// Creates a new record at generation 1.
    pub fn put_record(&self, kind: &str, id: &str, body: &Value) -> Result<u64> {
        let t = Target::resolve(kind)?;
        validate_id("record id", id)?;
        if kind == KIND_OBLIGATIONS && id.starts_with("inner/") {
            return Err(ArcError::Invalid {
                what: "record id",
                detail: format!("outward obligation id `{id}` would collide with the inner lane"),
            });
        }
        if self.get_raw(&t, id)?.is_some() {
            return Err(ArcError::AlreadyExists {
                kind: kind.into(),
                id: id.into(),
            });
        }
        let default_path = format!("{kind}/{id}.json");
        self.insert_raw(
            &t,
            id,
            &serde_json::to_string(body)?,
            &default_path,
            None,
            false,
        )?;
        Ok(1)
    }

    pub fn get_record(&self, kind: &str, id: &str) -> Result<Option<Record>> {
        let t = Target::resolve(kind)?;
        self.get_raw(&t, id)?
            .map(|raw| {
                Ok(Record {
                    id: id.to_string(),
                    generation: raw.generation,
                    body: parse_body(t.table, id, &raw.body)?,
                })
            })
            .transpose()
    }

    /// Compare-and-swap: replaces the body only if the stored generation is `expected`.
    /// Returns the new generation.
    pub fn cas_update(&self, kind: &str, id: &str, expected: u64, body: &Value) -> Result<u64> {
        let t = Target::resolve(kind)?;
        let sql = format!(
            "UPDATE {} SET body = ?1, generation = generation + 1 \
             WHERE id = ?2 AND generation = ?3{}",
            t.table,
            t.scope_clause(4)
        );
        let mut args = vec![
            Sql::Text(serde_json::to_string(body)?),
            Sql::Text(id.to_string()),
            Sql::Integer(to_i64(expected, "generation")?),
        ];
        args.extend(t.scope_param());
        if self.conn.execute(&sql, params_from_iter(args))? == 1 {
            return Ok(expected + 1);
        }
        match self.get_raw(&t, id)? {
            Some(raw) => Err(ArcError::Conflict {
                kind: kind.into(),
                id: id.into(),
                expected,
                actual: raw.generation,
            }),
            None => Err(ArcError::NotFound {
                kind: kind.into(),
                id: id.into(),
            }),
        }
    }

    /// Compare-and-swap delete: removes the record only if its stored generation is `expected`.
    pub fn delete_record(&self, kind: &str, id: &str, expected: u64) -> Result<()> {
        let t = Target::resolve(kind)?;
        let sql = format!(
            "DELETE FROM {} WHERE id = ?1 AND generation = ?2{}",
            t.table,
            t.scope_clause(3)
        );
        let mut args = vec![
            Sql::Text(id.to_string()),
            Sql::Integer(to_i64(expected, "generation")?),
        ];
        args.extend(t.scope_param());
        if self.conn.execute(&sql, params_from_iter(args))? == 1 {
            self.forget_record_source(kind, id)?;
            return Ok(());
        }
        match self.get_raw(&t, id)? {
            Some(raw) => Err(ArcError::Conflict {
                kind: kind.into(),
                id: id.into(),
                expected,
                actual: raw.generation,
            }),
            None => Err(ArcError::NotFound {
                kind: kind.into(),
                id: id.into(),
            }),
        }
    }

    /// All records of a kind, ordered by id. A corrupt row fails the whole listing.
    pub fn list_records(&self, kind: &str) -> Result<Vec<Record>> {
        let t = Target::resolve(kind)?;
        let sql = format!(
            "SELECT id, generation, body FROM {}{} ORDER BY id",
            t.table,
            t.scope
                .as_ref()
                .map(|(c, _)| format!(" WHERE {c} = ?1"))
                .unwrap_or_default()
        );
        let args: Vec<Sql> = t.scope_param().into_iter().collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(args), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(id, g, body)| {
                Ok(Record {
                    generation: from_i64(g, t.table, &id, "generation")?,
                    body: parse_body(t.table, &id, &body)?,
                    id,
                })
            })
            .collect()
    }

    /// Path (relative to `arc/`) every generic record exports to, without what stays on this machine.
    pub(crate) fn generic_records(&self) -> Result<Vec<(String, String, Value)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, id, body FROM arc_records WHERE kind <> ?1 ORDER BY path")?;
        let rows = stmt
            .query_map([KIND_DECLINED_PARTS], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(path, id, body)| {
                let v = parse_body("arc_records", &id, &body)?;
                Ok((path, id, v))
            })
            .collect()
    }

    fn lines_append(&self, table: &str, key_col: &str, key: &str, value: &Value) -> Result<u64> {
        let next: i64 = self.conn.query_row(
            &format!("SELECT COALESCE(MAX(seq), 0) + 1 FROM {table} WHERE {key_col} = ?1"),
            params![key],
            |r| r.get(0),
        )?;
        self.conn.execute(
            &format!("INSERT INTO {table} ({key_col}, seq, body) VALUES (?1, ?2, ?3)"),
            params![key, next, serde_json::to_string(value)?],
        )?;
        from_i64(next, table, key, "seq")
    }

    pub(crate) fn lines_list(&self, table: &str, key_col: &str, key: &str) -> Result<Vec<Value>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT seq, body FROM {table} WHERE {key_col} = ?1 ORDER BY seq"
        ))?;
        let rows = stmt
            .query_map(params![key], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(seq, body)| parse_body(table, &format!("{key}#{seq}"), &body))
            .collect()
    }

    pub(crate) fn line_keys(&self, table: &str, key_col: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT DISTINCT {key_col} FROM {table} ORDER BY {key_col}"
        ))?;
        Ok(stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Appends one trace line to an evolution case; returns its sequence number.
    pub fn append_trace_line(&self, case_id: &str, line: &Value) -> Result<u64> {
        validate_id("evolution case id", case_id)?;
        self.lines_append("evolution_trace_lines", "case_id", case_id, line)
    }

    pub fn trace_lines(&self, case_id: &str) -> Result<Vec<Value>> {
        self.lines_list("evolution_trace_lines", "case_id", case_id)
    }

    /// Appends a flight-recorder event to the log for `day` (`YYYY-MM-DD`).
    pub fn append_flight_event(&self, day: &str, event: &Value) -> Result<u64> {
        if !crate::util::is_day(day) {
            return Err(ArcError::Invalid {
                what: "flight-recorder day",
                detail: format!("`{day}` is not YYYY-MM-DD"),
            });
        }
        self.lines_append("flight_events", "day", day, event)
    }

    pub fn flight_events(&self, day: &str) -> Result<Vec<Value>> {
        self.lines_list("flight_events", "day", day)
    }
}

pub struct ArcStore {
    /// Idle read-only connections, one for each read that ran at the same time as others. They
    /// come before `conn` so that they close first: only a connection that can write tidies the
    /// WAL away as the last one closes.
    readers: Arc<Mutex<Vec<Connection>>>,
    conn: Arc<Mutex<Connection>>,
    path: PathBuf,
    snapshot_read_failures: Arc<AtomicUsize>,
    pub(crate) receipt_gate: Arc<Mutex<crate::receipts::ReceiptState>>,
    pub(crate) direct_approval: Option<Arc<crate::runtime::DirectApproval>>,
    pub(crate) on_trial: Option<OnTrial>,
    pub(crate) chat_secrets: Arc<crate::chat_secrets::ChatSecrets>,
}

/// Whether the build this process runs is on trial: an update installed it and hasn't seen it run
/// well yet.
pub type OnTrial = Arc<dyn Fn() -> bool + Send + Sync>;

impl Clone for ArcStore {
    fn clone(&self) -> Self {
        Self {
            readers: Arc::clone(&self.readers),
            conn: Arc::clone(&self.conn),
            path: self.path.clone(),
            snapshot_read_failures: Arc::clone(&self.snapshot_read_failures),
            receipt_gate: Arc::clone(&self.receipt_gate),
            direct_approval: self.direct_approval.clone(),
            on_trial: self.on_trial.clone(),
            chat_secrets: self.chat_secrets.clone(),
        }
    }
}

impl std::fmt::Debug for ArcStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArcStore")
            .field("path", &self.path)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenPhase {
    CompatibilityLock,
    Connect,
    Synchronous,
    ForeignKeys,
    JournalRead,
    WalSwitch,
    VersionRead,
    BeginImmediate,
    VersionReread,
    MigrationSql(usize),
    ColumnCheck(usize),
    ColumnAdd(usize),
    VersionUpdate(usize),
    InboundChatIndex,
    InboundActivityIndex,
    InboundReceivedIndex,
    InboundPeerBoardIndex,
    SideEffectAtIndex,
    DaemonEvents,
    ModelCalls,
    Commit(u32),
}

#[derive(Default)]
pub(crate) struct MigrationTiming {
    holds: u32,
    begin: Duration,
    longest: Duration,
    committed: bool,
    steps: Vec<(OpenPhase, Duration)>,
}

impl MigrationTiming {
    pub(crate) fn record(
        &mut self,
        begin: Duration,
        held: Duration,
        committed: bool,
        steps: Vec<(OpenPhase, Duration)>,
    ) {
        // Bound the report by one schema migration, not the number of busy passes.
        self.holds += 1;
        if held >= self.longest {
            self.begin = begin;
            self.longest = held;
            self.committed = committed;
            self.steps = steps;
        }
    }

    fn report(&self) -> String {
        if self.holds == 0 {
            return "migration_write_locks=0".into();
        }
        let steps = self
            .steps
            .iter()
            .enumerate()
            .map(|(idx, (phase, start))| {
                let end = self.steps.get(idx + 1).map_or(self.longest, |s| s.1);
                format!("{phase:?}={}", end.saturating_sub(*start).as_micros())
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "migration_write_locks={}, begin_us={}, longest_held_us={}, committed={}, steps_us=[{steps}]",
            self.holds,
            self.begin.as_micros(),
            self.longest.as_micros(),
            self.committed,
        )
    }
}

pub(crate) struct OpenWait {
    started: Instant,
    first_busy: Option<Instant>,
    budget: Duration,
    phase: OpenPhase,
    passes: u32,
}

impl OpenWait {
    pub(crate) fn new(budget: Duration) -> Self {
        Self {
            started: Instant::now(),
            first_busy: None,
            budget,
            phase: OpenPhase::Connect,
            passes: 0,
        }
    }

    fn report_busy(&self, err: &ArcError, report: impl FnOnce(String)) {
        if err.is_busy()
            && let Some(first_busy) = self.first_busy
        {
            let code = match err {
                ArcError::Sqlite(rusqlite::Error::SqliteFailure(code, _)) => {
                    format!("sqlite_code={}", code.extended_code)
                }
                ArcError::CompatibilityBusy => "compatibility_lock=busy".into(),
                _ => return,
            };
            let now = Instant::now();
            report(format!(
                "open phase={:?}, passes={}, elapsed_ms={}, since_busy_ms={}, budget_ms={}, {}",
                self.phase,
                self.passes,
                now.duration_since(self.started).as_millis(),
                now.duration_since(first_busy).as_millis(),
                self.budget.as_millis(),
                code
            ));
        }
    }

    pub(crate) fn retry<T>(
        &mut self,
        mut op: impl FnMut(&mut OpenPhase) -> Result<T>,
    ) -> Result<T> {
        let mut backoff = OPEN_RETRY_INITIAL_BACKOFF;
        self.passes = 0;
        loop {
            self.passes += 1;
            let err = match op(&mut self.phase) {
                Err(err) if err.is_busy() => err,
                result => return result,
            };
            // Slow file I/O before the first lock is not contention. Once started,
            // the same deadline applies to connect, configuration and migration.
            let now = Instant::now();
            let deadline = *self.first_busy.get_or_insert(now) + self.budget;
            let remaining = deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(err);
            }
            std::thread::sleep(backoff.min(remaining));
            if Instant::now() >= deadline {
                return Err(err);
            }
            backoff = (backoff * 2).min(OPEN_RETRY_MAX_BACKOFF);
        }
    }
}

fn retry_on_busy(
    conn: &mut Connection,
    wait: &mut OpenWait,
    report: impl FnOnce(String),
    mut op: impl FnMut(&mut Connection, &mut OpenPhase) -> Result<()>,
) -> Result<()> {
    // Only the outer loop may wait: SQLite grants each statement its own timeout.
    conn.busy_timeout(Duration::ZERO)?;
    let err = match wait.retry(|phase| op(conn, phase)) {
        Err(err) if err.is_busy() => err,
        result => return result,
    };
    // A migration can commit while we wait. If the probe also hits a lock, report
    // the failed BEGIN IMMEDIATE that exhausted the budget.
    if wait.phase == OpenPhase::BeginImmediate {
        match schema::supported_version(conn) {
            Ok(schema::SCHEMA_VERSION) => return Ok(()),
            Err(probe) if !probe.is_busy() => return Err(probe),
            _ => {}
        }
    }
    wait.report_busy(&err, report);
    Err(err)
}

fn configure_connection(conn: &mut Connection, phase: &mut OpenPhase) -> Result<()> {
    // Setting synchronous reads the schema, so it can hit a lock before the first WAL query.
    *phase = OpenPhase::Synchronous;
    conn.pragma_update(None, "synchronous", "FULL")?;
    *phase = OpenPhase::ForeignKeys;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    *phase = OpenPhase::JournalRead;
    let current: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    let mode = if current.eq_ignore_ascii_case("wal") {
        current
    } else {
        *phase = OpenPhase::WalSwitch;
        conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?
    };
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(ArcError::Invalid {
            what: "journal mode",
            detail: format!("expected WAL, database reports `{mode}`"),
        });
    }
    Ok(())
}

impl ArcStore {
    /// Opens (creating and migrating if needed) the database at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_busy_report(path, |_| {})
    }

    /// Like [`Self::open`], reporting setup context once only if a lock prevents opening.
    #[doc(hidden)]
    pub fn open_with_busy_report(path: &Path, report: impl FnMut(String)) -> Result<Self> {
        Self::open_with_budget(path, SQLITE_BUSY_TIMEOUT, report, None, None)
    }

    /// The concurrent first-open test needs the successful writer's context too.
    #[doc(hidden)]
    pub fn open_with_setup_report(path: &Path) -> (Result<Self>, String) {
        Self::open_with_setup_report_before_migration_lock(path, || {})
    }

    /// Lets the opening regression publish a migration after reading its old version.
    #[doc(hidden)]
    pub fn open_with_setup_report_before_migration_lock(
        path: &Path,
        mut before_lock: impl FnMut(),
    ) -> (Result<Self>, String) {
        let mut timing = MigrationTiming::default();
        let mut busy = String::new();
        let result = Self::open_with_budget(
            path,
            SQLITE_BUSY_TIMEOUT,
            |detail| busy = format!("{detail}, "),
            Some(&mut timing),
            Some(&mut before_lock),
        );
        (result, format!("{busy}{}", timing.report()))
    }

    fn open_with_budget(
        path: &Path,
        budget: Duration,
        mut report: impl FnMut(String),
        mut timing: Option<&mut MigrationTiming>,
        mut before_lock: Option<&mut dyn FnMut()>,
    ) -> Result<Self> {
        let mut wait = OpenWait::new(budget);
        let _installation = crate::compatibility::opening(path, &mut wait)
            .inspect_err(|err| wait.report_busy(err, &mut report))?;
        if let Some(parent) = path.parent() {
            private_files::create_dir(parent).map_err(|e| io_err(parent, e))?;
        }
        // SQLite gives its -wal and -shm files the mode the database has.
        // If this can't create it, neither can SQLite, which says why just below.
        let _ = private_files::create_file(path);
        LIVE.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf());
        let mut conn = wait
            .retry(|phase| {
                *phase = OpenPhase::Connect;
                Connection::open(path).map_err(ArcError::from)
            })
            .inspect_err(|err| wait.report_busy(err, &mut report))?;
        retry_on_busy(&mut conn, &mut wait, &mut report, configure_connection)?;
        retry_on_busy(&mut conn, &mut wait, report, |conn, phase| {
            schema::migrate_with_timing(conn, phase, timing.as_deref_mut(), || {
                if let Some(before_lock) = before_lock.as_deref_mut() {
                    before_lock();
                }
            })
        })?;
        conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        Self::connected(path, conn)
    }

    /// A separate `status` process must never set up the store or queue behind a writer.
    pub fn open_for_status(path: &Path) -> Result<Option<Self>> {
        if !path.try_exists().map_err(|e| io_err(path, e))? {
            return Ok(None);
        }
        let conn = open_readonly_connection(path)?;
        conn.busy_timeout(Duration::ZERO)?;
        let found = schema::supported_version(&conn).map_err(crate::read_budget::explain)?;
        if found < schema::SCHEMA_VERSION {
            return Err(ArcError::SchemaTooOld {
                found,
                supported: schema::SCHEMA_VERSION,
            });
        }
        Ok(Some(Self::connected(path, conn)?))
    }

    fn connected(path: &Path, conn: Connection) -> Result<Self> {
        let chat_secrets = crate::chat_secrets::shared(path);
        crate::chat_secrets::install(&conn, &chat_secrets)?;
        Ok(Self {
            readers: Arc::default(),
            conn: Arc::new(Mutex::new(conn)),
            path: path.to_path_buf(),
            snapshot_read_failures: Arc::new(AtomicUsize::new(0)),
            receipt_gate: crate::receipts::shared_receipts(path),
            direct_approval: None,
            on_trial: None,
            chat_secrets,
        })
    }

    /// Asks `on_trial` at each start of a turn, and doesn't count the start towards the turn's
    /// limit when it says yes.
    pub fn with_trial(mut self, on_trial: OnTrial) -> Self {
        self.on_trial = Some(on_trial);
        self
    }

    #[doc(hidden)]
    pub fn fail_next_approval_snapshot_reads(&self, count: usize) {
        self.snapshot_read_failures.store(count, Ordering::SeqCst);
    }

    pub(crate) fn consume_snapshot_read_failure(&self) -> bool {
        self.snapshot_read_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }

    /// Opens `<bundle>/state/ouro.db`.
    pub fn open_bundle(bundle_dir: &Path) -> Result<Self> {
        Self::open(&bundle_db_path(bundle_dir))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn schema_version(&self) -> Result<u32> {
        schema::read_version(&self.lock())
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The connection, or `None` while anyone has it, this thread's own transaction included.
    pub(crate) fn try_lock_conn(&self) -> Option<MutexGuard<'_, Connection>> {
        match self.conn.try_lock() {
            Ok(conn) => Some(conn),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    pub(crate) fn lock_conn(&self) -> MutexGuard<'_, Connection> {
        self.lock()
    }

    /// Runs `f` in one `IMMEDIATE` transaction: commit on `Ok`, roll back on `Err`.
    pub fn transaction<T>(&self, f: impl FnOnce(&Tx<'_>) -> Result<T>) -> Result<T> {
        let mut guard = self.lock();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inner = Tx {
            conn: &tx,
            custody: Default::default(),
        };
        let out = f(&inner)?;
        let custody = inner.custody.take();
        tx.commit()?;
        self.keep_custody(custody);
        Ok(out)
    }

    /// Saves what a committed transaction raised.
    pub(crate) fn keep_custody(&self, custody: Option<crate::retention::Custody>) {
        if let Some(custody) = custody {
            // Without it, the histories so far stay whole.
            let _ = custody.save(&self.path);
        }
    }

    /// Runs a read-only `f` in one `DEFERRED` transaction, so all queries inside `f` observe the
    /// exact same SQLite WAL snapshot. It has a connection to itself, so however long it takes,
    /// no write and no other read waits for it.
    pub(crate) fn read_transaction<T>(&self, f: impl FnOnce(&Tx<'_>) -> Result<T>) -> Result<T> {
        self.read_transaction_with_timeout(SQLITE_BUSY_TIMEOUT, f)
    }

    fn read_transaction_with_timeout<T>(
        &self,
        timeout: Duration,
        f: impl FnOnce(&Tx<'_>) -> Result<T>,
    ) -> Result<T> {
        if crate::read_budget::ReadBudget::active() {
            let mut conn = open_readonly_connection(&self.path)?;
            if timeout.is_zero() {
                conn.busy_timeout(timeout)?;
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let out = f(&Tx {
                conn: &tx,
                custody: Default::default(),
            })
            .map_err(crate::read_budget::explain)?;
            tx.commit()
                .map_err(ArcError::from)
                .map_err(crate::read_budget::explain)?;
            return Ok(out);
        }
        let idle = self.readers().pop();
        let mut conn = idle.map_or_else(|| open_readonly_connection(&self.path), Ok)?;
        conn.busy_timeout(timeout)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let out = f(&Tx {
            conn: &tx,
            custody: Default::default(),
        })?;
        tx.commit()?;
        conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        self.readers().push(conn);
        Ok(out)
    }

    pub(crate) fn retry_history_read<T>(
        &self,
        budget: Duration,
        mut f: impl FnMut(&Tx<'_>) -> Result<T>,
    ) -> Result<T> {
        OpenWait::new(budget)
            .retry(|_| self.read_transaction_with_timeout(Duration::ZERO, |tx| f(tx)))
    }

    fn readers(&self) -> MutexGuard<'_, Vec<Connection>> {
        self.readers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn put_record(&self, kind: &str, id: &str, body: &Value) -> Result<u64> {
        self.transaction(|tx| tx.put_record(kind, id, body))
    }

    pub fn get_record(&self, kind: &str, id: &str) -> Result<Option<Record>> {
        self.read_transaction(|tx| tx.get_record(kind, id))
    }

    pub fn cas_update(&self, kind: &str, id: &str, expected: u64, body: &Value) -> Result<u64> {
        self.transaction(|tx| tx.cas_update(kind, id, expected, body))
    }

    pub fn delete_record(&self, kind: &str, id: &str, expected: u64) -> Result<()> {
        self.transaction(|tx| tx.delete_record(kind, id, expected))
    }

    pub fn list(&self, kind: &str) -> Result<Vec<Record>> {
        self.read_transaction(|tx| tx.list_records(kind))
    }

    /// How many records of `kind` there are, without reading them.
    pub fn count(&self, kind: &str) -> Result<u64> {
        let t = Target::resolve(kind)?;
        let scope = (t.scope.as_ref()).map(|(c, _)| format!(" WHERE {c} = ?1"));
        let sql = format!(
            "SELECT count(*) FROM {}{}",
            t.table,
            scope.unwrap_or_default()
        );
        self.read_transaction(|tx| {
            let args = params_from_iter(t.scope_param());
            let count: i64 = tx.conn().query_row(&sql, args, |r| r.get(0))?;
            Ok(u64::try_from(count).unwrap_or(0))
        })
    }

    pub fn obligations(&self, lane: Lane) -> Records<'_> {
        Records {
            store: self,
            kind: lane.kind(),
        }
    }

    pub fn cares(&self) -> Records<'_> {
        self.records(KIND_CARES)
    }

    /// Moves every record in the old `intentions` and `commitments` tables to the inner promises,
    /// as it is, and says how many moved. One that was `lapsed` never had an outcome, so it is open
    /// again.
    pub fn fold_old_promises(&self) -> Result<usize> {
        self.transaction(|tx| {
            let mut moved = 0;
            for table in ["intentions", "commitments"] {
                tx.conn().execute(
                    &format!(
                        "INSERT OR IGNORE INTO obligations \
                         (id, lane, body, generation, source_path, source_sha256) \
                         SELECT id, 'inner', body, generation, source_path, source_sha256 FROM {table}"
                    ),
                    [],
                )?;
                moved += tx.conn().execute(&format!("DELETE FROM {table}"), [])?;
            }
            Ok(moved)
        })
    }

    pub fn habits(&self) -> Records<'_> {
        self.records(KIND_HABITS)
    }

    pub fn scheduled_tasks(&self) -> Records<'_> {
        self.records(KIND_SCHEDULED_TASKS)
    }

    pub fn episodes(&self) -> Records<'_> {
        self.records(KIND_EPISODES)
    }

    pub fn packets(&self) -> Records<'_> {
        self.records(KIND_PACKETS)
    }

    pub fn presence(&self) -> Records<'_> {
        self.records(KIND_PRESENCE)
    }

    fn records(&self, kind: &'static str) -> Records<'_> {
        Records { store: self, kind }
    }

    pub fn append_trace_line(&self, case_id: &str, line: &Value) -> Result<u64> {
        self.transaction(|tx| tx.append_trace_line(case_id, line))
    }

    pub fn trace_lines(&self, case_id: &str) -> Result<Vec<Value>> {
        self.read_transaction(|tx| tx.trace_lines(case_id))
    }

    pub fn append_flight_event(&self, day: &str, event: &Value) -> Result<u64> {
        self.transaction(|tx| tx.append_flight_event(day, event))
    }

    pub fn flight_events(&self, day: &str) -> Result<Vec<Value>> {
        self.read_transaction(|tx| tx.flight_events(day))
    }

    /// Keeps `body` as the migration receipt called `name`, in place of an earlier one.
    pub fn put_migration_receipt(&self, name: &str, body: &Value) -> Result<()> {
        let body = serde_json::to_string(body)?;
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO migration_receipts (name, body) VALUES (?1, ?2) \
                 ON CONFLICT(name) DO UPDATE SET body = excluded.body",
                params![name, body],
            )?;
            Ok(())
        })
    }

    /// Persisted migration receipt body by name, if any.
    pub fn migration_receipt(&self, name: &str) -> Result<Option<Value>> {
        self.read_transaction(|tx| {
            let text: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT body FROM migration_receipts WHERE name = ?1",
                    params![name],
                    |r| r.get(0),
                )
                .optional()?;
            text.map(|t| parse_body("migration_receipts", name, &t))
                .transpose()
        })
    }
}

/// The databases this process has opened, which it keeps open or opens again until it ends.
static LIVE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// `path`, or an error when it is, under any name or link, one of this process's own databases or
/// its `-wal` or `-shm`. Closing any handle to one drops the locks SQLite holds on it (POSIX), and
/// then another process truncates the `-shm` this one has mapped, or deletes its `-wal`
/// (sqlite.org/howtocorrupt.html, section 2.2). Ask before opening a path that an agent, or what is
/// in a folder, chose.
pub fn not_live_db(path: &Path) -> std::io::Result<&Path> {
    #[cfg(unix)]
    if let Ok(file) = std::fs::metadata(path) {
        use std::os::unix::fs::MetadataExt;
        let live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
        let same = |live: PathBuf| {
            std::fs::metadata(live).is_ok_and(|l| (l.dev(), l.ino()) == (file.dev(), file.ino()))
        };
        if live.iter().any(|db| {
            ["", "-wal", "-shm"]
                .iter()
                .any(|suffix| same(crate::query::sidecar_path(db, suffix)))
        }) {
            return Err(std::io::Error::other(format!(
                "`{}` is this agent's own running database, which only SQLite can open safely. Fix: query it with `arc_query`.",
                path.display()
            )));
        }
    }
    Ok(path)
}

pub fn bundle_db_path(bundle_dir: &Path) -> PathBuf {
    bundle_dir.join("state").join("ouro.db")
}

/// What under a bundle holds its conversations and job output, for this user only. `state/` comes
/// first, because it closes the way to everything else in it.
pub const PRIVATE_STATE: [&str; 9] = [
    "state",
    "state/ouro.db",
    "state/ouro.db-wal",
    "state/ouro.db-shm",
    "state/backups",
    "state/events",
    "state/jobs",
    "state/session-media",
    "state/sessions",
];

/// Closes `state/` under `root`, and [`PRIVATE_STATE`], to other accounts: an older daemon, or
/// another program, may have left them open. One that can't be closed, or that is a link to a place
/// others may share, is left for doctor to name.
pub fn close_state(root: &Path) {
    #[cfg(unix)]
    {
        // `state/` may be a link to another disk.
        let _ = private_files::close_to_others(&root.join("state/."));
        for private in PRIVATE_STATE {
            let _ = private_files::close_to_others(&root.join(private));
        }
    }
    let _ = root;
}

/// Typed convenience handle over one record kind.
pub struct Records<'a> {
    store: &'a ArcStore,
    kind: &'static str,
}

impl Records<'_> {
    pub fn kind(&self) -> &'static str {
        self.kind
    }

    pub fn put<T: Serialize>(&self, id: &str, body: &T) -> Result<u64> {
        self.store
            .put_record(self.kind, id, &serde_json::to_value(body)?)
    }

    pub fn get<T: DeserializeOwned>(&self, id: &str) -> Result<Option<Record<T>>> {
        self.store
            .get_record(self.kind, id)?
            .map(|r| convert(self.kind, r))
            .transpose()
    }

    pub fn update<T: Serialize>(
        &self,
        id: &str,
        expected_generation: u64,
        body: &T,
    ) -> Result<u64> {
        self.store.cas_update(
            self.kind,
            id,
            expected_generation,
            &serde_json::to_value(body)?,
        )
    }

    pub fn list<T: DeserializeOwned>(&self) -> Result<Vec<Record<T>>> {
        self.store
            .list(self.kind)?
            .into_iter()
            .map(|r| convert(self.kind, r))
            .collect()
    }
}

fn convert<T: DeserializeOwned>(kind: &str, r: Record) -> Result<Record<T>> {
    Ok(Record {
        body: serde_json::from_value(r.body).map_err(|e| ArcError::CorruptRow {
            table: kind.into(),
            id: r.id.clone(),
            detail: e.to_string(),
        })?,
        id: r.id,
        generation: r.generation,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// Before 3.51.3 (and 3.50.7), two connections that write or checkpoint at the same instant can
    /// damage a WAL database (<https://www.sqlite.org/wal.html#walresetbug>). Ours has several.
    #[test]
    fn the_sqlite_we_ship_has_the_wal_reset_fix() {
        assert!(
            rusqlite::version_number() >= 3_051_003,
            "{}",
            rusqlite::version()
        );
    }

    #[test]
    fn history_read_retries_a_busy_database_within_its_budget() {
        for status_scope in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ouro.db");
            let store = ArcStore::open(&path).unwrap();
            store
                .lock()
                .execute_batch("PRAGMA journal_mode = DELETE")
                .unwrap();
            let writer = Connection::open(&path).unwrap();
            writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
            let _budget = status_scope.then(|| {
                crate::ReadBudget::enter(crate::read_budget::DAEMON_STATUS_READ_LIMIT, || false)
            });

            let read = |budget| {
                store.retry_history_read(budget, |tx| {
                    tx.conn()
                        .query_row("SELECT count(*) FROM runtime_blobs", [], |row| {
                            row.get::<_, i64>(0)
                        })
                        .map_err(ArcError::from)
                })
            };
            assert!(read(Duration::ZERO).unwrap_err().is_busy());
            let release = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                writer.execute_batch("COMMIT").unwrap();
            });
            assert_eq!(read(Duration::from_secs(1)).unwrap(), 0);
            release.join().unwrap();
        }
    }

    #[test]
    fn slow_uncontended_setup_does_not_spend_the_migration_lock_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ouro.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE runtime_blobs (key TEXT PRIMARY KEY, body TEXT, generation INTEGER);
                 INSERT INTO runtime_blobs VALUES ('session_history:legacy', '[]', 1);
                 CREATE TABLE jobs (job_id TEXT PRIMARY KEY);
                 CREATE TABLE turn_attempts (inbound_key TEXT PRIMARY KEY);
                 CREATE TABLE inbound_journal (seq INTEGER PRIMARY KEY, idempotency_key, transport, payload, received_at_ms);
                 CREATE TABLE side_effect_journal (attempted_at_ms, resolved_at_ms);
                 PRAGMA user_version = 6;
                 BEGIN IMMEDIATE;",
            )
            .unwrap();
        let mut opener = Connection::open(&path).unwrap();
        let mut wait = OpenWait::new(SQLITE_BUSY_TIMEOUT);
        wait.started -= SQLITE_BUSY_TIMEOUT;
        retry_on_busy(
            &mut opener,
            &mut wait,
            |_| panic!("reported a recovered lock"),
            |conn, phase| {
                let result = schema::migrate(conn, phase);
                if !writer.is_autocommit() {
                    assert!(result.as_ref().is_err_and(ArcError::is_busy));
                    assert_eq!(*phase, OpenPhase::BeginImmediate);
                    writer.execute_batch("ROLLBACK")?;
                }
                result
            },
        )
        .unwrap();
        assert_eq!(
            schema::read_version(&opener).unwrap(),
            schema::SCHEMA_VERSION
        );
        let authoritative: bool = opener
            .query_row("SELECT authoritative FROM runtime_blobs", [], |r| r.get(0))
            .unwrap();
        assert!(!authoritative);
    }

    #[test]
    fn migration_does_not_restart_a_wait_spent_configuring_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ouro.db");
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let mut opener = Connection::open(&path).unwrap();
        let mut wait = OpenWait::new(SQLITE_BUSY_TIMEOUT);
        retry_on_busy(
            &mut opener,
            &mut wait,
            |_| panic!("reported a recovered lock"),
            |conn, phase| {
                let result = configure_connection(conn, phase);
                if !writer.is_autocommit() {
                    assert!(result.as_ref().is_err_and(ArcError::is_busy));
                    writer.execute_batch("ROLLBACK")?;
                }
                result
            },
        )
        .unwrap();

        // Advance both clocks without sleeping through the lock budget.
        wait.started -= SQLITE_BUSY_TIMEOUT;
        *wait.first_busy.as_mut().unwrap() -= SQLITE_BUSY_TIMEOUT;
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut report = String::new();
        let err = retry_on_busy(
            &mut opener,
            &mut wait,
            |detail| report = detail,
            schema::migrate,
        )
        .unwrap_err();
        assert!(err.is_busy());
        assert!(
            report.contains("phase=BeginImmediate, passes=1,"),
            "{report}"
        );
        assert!(report.contains("since_busy_ms="), "{report}");
        assert!(report.contains("budget_ms=5000,"), "{report}");
        assert_eq!(schema::read_version(&opener).unwrap(), 0);
    }

    #[test]
    fn opening_rechecks_the_schema_while_the_next_writer_holds_the_lock() {
        check_migration_handoff(SQLITE_BUSY_TIMEOUT);
    }

    #[test]
    fn opening_recognizes_a_completed_migration_on_the_last_lock_attempt() {
        check_migration_handoff(Duration::ZERO);
    }

    fn check_migration_handoff(budget: Duration) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ouro.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode = WAL; BEGIN IMMEDIATE;")
            .unwrap();
        let mut opener = Connection::open(&path).unwrap();
        let mut published = false;
        retry_on_busy(
            &mut opener,
            &mut OpenWait::new(budget),
            |_| panic!("reported a recovered lock"),
            |conn, phase| {
                assert!(
                    !published || !budget.is_zero(),
                    "retried after the deadline"
                );
                let result = schema::migrate(conn, phase);
                if !published {
                    assert!(result.as_ref().is_err_and(ArcError::is_busy));
                    assert_eq!(*phase, OpenPhase::BeginImmediate);
                    let wait_ms: u32 =
                        conn.pragma_query_value(None, "busy_timeout", |r| r.get(0))?;
                    assert_eq!(wait_ms, 0, "each statement would get its own wait");
                    // Commit the migration before the opener handles BUSY, then hold a new write lock.
                    writer.execute_batch("COMMIT")?;
                    drop(ArcStore::open(&path)?);
                    writer.execute_batch(
                        "BEGIN IMMEDIATE; INSERT INTO counters VALUES ('pending', 1)",
                    )?;
                    published = true;
                }
                result
            },
        )
        .unwrap();
        assert!(published);
        assert!(!writer.is_autocommit());
        assert_eq!(
            schema::read_version(&opener).unwrap(),
            schema::SCHEMA_VERSION
        );
    }

    #[test]
    fn last_version_probe_preserves_the_first_lock_or_rejects_a_newer_schema() {
        for newer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ouro.db");
            let writer = Connection::open(&path).unwrap();
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            let mut opener = Connection::open(&path).unwrap();
            let mut report = None;
            let err = retry_on_busy(
                &mut opener,
                &mut OpenWait::new(Duration::ZERO),
                |detail| report = Some(detail),
                |conn, phase| {
                    let result = schema::migrate(conn, phase);
                    assert!(result.as_ref().is_err_and(ArcError::is_busy));
                    assert_eq!(*phase, OpenPhase::BeginImmediate);
                    if newer {
                        writer.execute_batch("PRAGMA user_version = 99; COMMIT")?;
                    } else {
                        // Rollback mode lets an exclusive writer block even the final read.
                        writer.execute_batch("ROLLBACK; BEGIN EXCLUSIVE")?;
                        assert!(
                            schema::read_version(conn)
                                .as_ref()
                                .is_err_and(ArcError::is_busy)
                        );
                    }
                    result
                },
            )
            .unwrap_err();
            if newer {
                assert!(matches!(err, ArcError::SchemaTooNew { found: 99, .. }));
                assert!(report.is_none());
            } else {
                assert!(matches!(err, ArcError::Sqlite(_)));
                assert!(report.unwrap().contains("phase=BeginImmediate"));
            }
        }
    }

    #[test]
    fn setup_report_keeps_the_longest_hold_and_excludes_acquisition_time() {
        let mut timing = MigrationTiming::default();
        timing.record(
            Duration::from_micros(800),
            Duration::from_micros(90),
            false,
            vec![
                (OpenPhase::VersionReread, Duration::ZERO),
                (OpenPhase::Commit(7), Duration::from_micros(10)),
            ],
        );
        timing.record(
            Duration::ZERO,
            Duration::from_micros(20),
            true,
            vec![(OpenPhase::VersionReread, Duration::ZERO)],
        );
        assert_eq!(
            timing.report(),
            "migration_write_locks=2, begin_us=800, longest_held_us=90, committed=false, steps_us=[VersionReread=10, Commit(7)=80]"
        );
    }

    #[test]
    fn setup_report_distinguishes_the_fresh_writer_from_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private-name.db");
        let (store, writer) = ArcStore::open_with_setup_report(&path);
        assert_eq!(
            store.unwrap().schema_version().unwrap(),
            schema::SCHEMA_VERSION
        );
        assert!(writer.contains("migration_write_locks=1"), "{writer}");
        assert!(writer.contains("longest_held_us="), "{writer}");
        assert!(writer.contains("committed=true"), "{writer}");
        assert!(writer.contains("VersionReread="), "{writer}");
        assert!(writer.contains("MigrationSql(1)="), "{writer}");
        assert!(writer.contains("ColumnCheck(4)="), "{writer}");
        assert!(writer.contains("VersionUpdate(1)="), "{writer}");
        assert!(writer.contains("InboundChatIndex="), "{writer}");
        assert!(writer.contains("InboundActivityIndex="), "{writer}");
        assert!(writer.contains("InboundReceivedIndex="), "{writer}");
        assert!(writer.contains("InboundPeerBoardIndex="), "{writer}");
        assert!(writer.contains("SideEffectAtIndex="), "{writer}");
        assert!(writer.contains("DaemonEvents="), "{writer}");
        assert!(
            writer.contains(&format!("Commit({})=", schema::SCHEMA_VERSION)),
            "{writer}"
        );
        assert!(!writer.contains("private-name"), "{writer}");

        let (store, reader) = ArcStore::open_with_setup_report(&path);
        store.unwrap();
        assert_eq!(reader, "migration_write_locks=0");
    }

    #[test]
    fn blocked_migration_commit_reports_the_target_version_and_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ouro.db");
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT * FROM sqlite_schema")
            .unwrap();
        let mut opener = Connection::open(&path).unwrap();
        let mut report = String::new();
        let mut timing = MigrationTiming::default();
        let err = retry_on_busy(
            &mut opener,
            &mut OpenWait::new(Duration::ZERO),
            |detail| report = detail,
            |conn, phase| schema::migrate_with_timing(conn, phase, Some(&mut timing), || {}),
        )
        .unwrap_err();
        let target = format!("phase=Commit({})", schema::SCHEMA_VERSION);
        assert!(matches!(err, ArcError::Sqlite(_)));
        assert!(report.contains(&target), "{report}");
        assert_eq!(timing.holds, 1);
        assert!(!timing.committed);
        assert_eq!(
            timing.steps.last().unwrap().0,
            OpenPhase::Commit(schema::SCHEMA_VERSION)
        );
        assert!(opener.is_autocommit());
        assert_eq!(schema::read_version(&opener).unwrap(), 0);
    }

    #[test]
    fn an_expired_open_returns_the_lock_error() {
        for (lock, phase) in [
            ("BEGIN EXCLUSIVE", "Synchronous"),
            ("BEGIN; SELECT * FROM sqlite_schema", "WalSwitch"),
            (
                "PRAGMA journal_mode = WAL; BEGIN IMMEDIATE",
                "BeginImmediate",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("private-name.db");
            let holder = Connection::open(&path).unwrap();
            holder.execute_batch(lock).unwrap();
            let mut reports = Vec::new();
            let mut timing = MigrationTiming::default();
            let err = ArcStore::open_with_budget(
                &path,
                Duration::ZERO,
                |detail| reports.push(detail),
                Some(&mut timing),
                None,
            )
            .unwrap_err();
            assert_eq!(timing.holds, 0);
            assert!(err.is_busy(), "{err}");
            assert_eq!(err.to_string(), "sqlite: database is locked");
            let ArcError::Sqlite(sqlite) = err else {
                panic!("changed the SQLite error variant")
            };
            assert_eq!(
                sqlite.sqlite_error().unwrap().extended_code,
                rusqlite::ffi::SQLITE_BUSY
            );
            assert_eq!(sqlite.to_string(), "database is locked");
            assert_eq!(reports.len(), 1);
            let detail = &reports[0];
            assert!(detail.contains(&format!("phase={phase}")), "{detail}");
            assert!(detail.contains("passes=1,"), "{detail}");
            assert!(detail.contains("elapsed_ms="), "{detail}");
            assert!(detail.contains("sqlite_code=5"), "{detail}");
            assert!(!detail.contains("private-name"), "{detail}");
        }
    }

    #[test]
    fn an_expired_compatibility_wait_reports_contention_without_touching_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("engine");
        std::fs::write(&program, crate::compatibility::stamp()).unwrap();
        let installation =
            crate::compatibility::Installation::new(&program, &dir.path().join("tracking"))
                .unwrap();
        let held = installation
            .opening(&dir.path().join("registered.db"))
            .unwrap();
        let path = dir.path().join("private-name.db");
        let mut wait = OpenWait::new(Duration::ZERO);
        let err = installation
            .opening_with_wait(&path, &mut wait)
            .err()
            .unwrap();
        let mut report = String::new();
        wait.report_busy(&err, |detail| report = detail);
        assert!(err.is_busy(), "{err}");
        assert!(report.contains("phase=CompatibilityLock"), "{report}");
        assert!(report.contains("budget_ms=0"), "{report}");
        assert!(report.contains("compatibility_lock=busy"), "{report}");
        assert!(!report.contains("private-name"), "{report}");
        assert!(!path.exists());
        drop(held);
    }

    #[test]
    fn open_configures_sqlite_busy_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        let timeout_ms: i64 = store
            .lock_conn()
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(
            timeout_ms,
            i64::try_from(SQLITE_BUSY_TIMEOUT.as_millis()).unwrap()
        );
    }

    #[test]
    fn ordinary_open_configures_full_durability_for_fresh_and_existing_databases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ouro.db");
        for _ in 0..2 {
            let store = ArcStore::open(&path).unwrap();
            let synchronous: i64 = store
                .lock_conn()
                .pragma_query_value(None, "synchronous", |r| r.get(0))
                .unwrap();
            assert_eq!(synchronous, 2);
        }
    }
}
