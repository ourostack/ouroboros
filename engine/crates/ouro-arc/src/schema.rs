//! Versioned schema. `PRAGMA user_version` records the last applied migration; every
//! migration is idempotent (`IF NOT EXISTS`) and runs in one transaction.

use crate::error::{ArcError, Result};
use crate::store::{MigrationTiming, OpenPhase};
use rusqlite::Connection;
use std::time::Instant;

/// Tables sharing the `(id, body, generation, source_path, source_sha256)` shape.
pub(crate) const UNIFORM_TABLES: &[&str] = &[
    "cares",
    "intentions",
    "commitments",
    "episodes",
    "packets",
    "habits",
    "scheduled_tasks",
    "presence",
    "evolution_cases",
    "habit_receipts",
    "context_loss_sentinel",
];

fn migration_1() -> String {
    let mut sql = String::new();
    for t in UNIFORM_TABLES {
        sql.push_str(&format!(
            "CREATE TABLE IF NOT EXISTS {t} (
                id TEXT PRIMARY KEY,
                body TEXT NOT NULL CHECK (json_valid(body)),
                generation INTEGER NOT NULL CHECK (generation >= 1),
                source_path TEXT,
                source_sha256 TEXT
            );\n"
        ));
    }
    sql.push_str(
        "CREATE TABLE IF NOT EXISTS obligations (
            id TEXT NOT NULL,
            lane TEXT NOT NULL CHECK (lane IN ('outward','inner')),
            body TEXT NOT NULL CHECK (json_valid(body)),
            generation INTEGER NOT NULL CHECK (generation >= 1),
            source_path TEXT,
            source_sha256 TEXT,
            PRIMARY KEY (lane, id)
        );
        CREATE TABLE IF NOT EXISTS evolution_trace_lines (
            case_id TEXT NOT NULL,
            seq INTEGER NOT NULL CHECK (seq >= 1),
            body TEXT NOT NULL CHECK (json_valid(body)),
            source_path TEXT,
            source_sha256 TEXT,
            PRIMARY KEY (case_id, seq)
        );
        CREATE TABLE IF NOT EXISTS flight_events (
            day TEXT NOT NULL,
            seq INTEGER NOT NULL CHECK (seq >= 1),
            body TEXT NOT NULL CHECK (json_valid(body)),
            source_path TEXT,
            source_sha256 TEXT,
            PRIMARY KEY (day, seq)
        );
        CREATE TABLE IF NOT EXISTS arc_records (
            kind TEXT NOT NULL,
            path TEXT NOT NULL PRIMARY KEY,
            id TEXT NOT NULL,
            body TEXT NOT NULL CHECK (json_valid(body)),
            generation INTEGER NOT NULL CHECK (generation >= 1),
            source_sha256 TEXT,
            UNIQUE (kind, id)
        );
        CREATE TABLE IF NOT EXISTS jobs (
            job_id TEXT PRIMARY KEY,
            pid INTEGER NOT NULL,
            pgid INTEGER,
            start_time_ns INTEGER NOT NULL,
            command TEXT NOT NULL,
            sandbox_profile TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('running','exited','dead','killed')),
            exit_code INTEGER,
            log_path TEXT NOT NULL,
            generation INTEGER NOT NULL CHECK (generation >= 1)
        );
        CREATE TABLE IF NOT EXISTS inbound_journal (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            idempotency_key TEXT NOT NULL UNIQUE,
            transport TEXT NOT NULL,
            payload TEXT NOT NULL CHECK (json_valid(payload)),
            received_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS turn_attempts (
            inbound_key TEXT PRIMARY KEY REFERENCES inbound_journal(idempotency_key),
            attempts INTEGER NOT NULL CHECK (attempts >= 0),
            status TEXT NOT NULL CHECK (status IN ('pending','running','completed','abandoned')),
            last_started_ms INTEGER,
            last_error TEXT,
            generation INTEGER NOT NULL CHECK (generation >= 1)
        );
        CREATE TABLE IF NOT EXISTS side_effect_journal (
            idempotency_key TEXT PRIMARY KEY,
            action TEXT NOT NULL,
            digest TEXT NOT NULL,
            supports_idempotency INTEGER NOT NULL CHECK (supports_idempotency IN (0,1)),
            can_reconcile INTEGER NOT NULL CHECK (can_reconcile IN (0,1)),
            status TEXT NOT NULL CHECK (status IN ('attempted','receipt','unknown','cleared')),
            attempts INTEGER NOT NULL CHECK (attempts >= 1),
            receipt TEXT CHECK (receipt IS NULL OR json_valid(receipt)),
            attempted_at_ms INTEGER NOT NULL,
            resolved_at_ms INTEGER,
            generation INTEGER NOT NULL CHECK (generation >= 1)
        );
        CREATE TABLE IF NOT EXISTS approvals (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            expires_at_ms INTEGER NOT NULL,
            body TEXT NOT NULL CHECK (json_valid(body)),
            generation INTEGER NOT NULL CHECK (generation >= 1)
        );
        CREATE TABLE IF NOT EXISTS notice_dedup (
            channel TEXT NOT NULL,
            content_key TEXT NOT NULL,
            last_sent_ms INTEGER NOT NULL,
            suppressed_count INTEGER NOT NULL,
            PRIMARY KEY (channel, content_key)
        );
        CREATE TABLE IF NOT EXISTS notice_rate (
            channel TEXT PRIMARY KEY,
            window_start_ms INTEGER NOT NULL,
            sent_count INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS counters (
            name TEXT PRIMARY KEY,
            value INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS migration_receipts (
            name TEXT PRIMARY KEY,
            body TEXT NOT NULL CHECK (json_valid(body))
        );\n",
    );
    sql
}

/// Notice backoff ladder state, durable control switches (pause/resume) and the payloads of
/// journaled side effects, so a same-key retry after a crash resends exactly what was attempted.
fn migration_2() -> String {
    "CREATE TABLE IF NOT EXISTS notice_backoff (
        channel TEXT NOT NULL,
        dedupe_key TEXT NOT NULL,
        level INTEGER NOT NULL CHECK (level >= 0),
        next_allowed_ms INTEGER NOT NULL,
        suppressed_count INTEGER NOT NULL CHECK (suppressed_count >= 0),
        PRIMARY KEY (channel, dedupe_key)
    );
    CREATE TABLE IF NOT EXISTS control_flags (
        name TEXT PRIMARY KEY,
        value INTEGER NOT NULL CHECK (value IN (0,1)),
        changed_at_ms INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS side_effect_payloads (
        idempotency_key TEXT PRIMARY KEY,
        payload TEXT NOT NULL CHECK (json_valid(payload))
    );\n"
        .to_string()
}

/// SQLite FTS5 personal memory index (`memory_fts`) and incremental sync metadata
/// (`memory_fts_meta`) for BM25 + recency full-text recall.
fn migration_3() -> String {
    "CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
        doc_id UNINDEXED,
        kind UNINDEXED,
        title,
        body,
        updated_at_ms UNINDEXED,
        tokenize='porter unicode61'
    );
    CREATE TABLE IF NOT EXISTS memory_fts_meta (
        doc_id TEXT PRIMARY KEY,
        fts_rowid INTEGER NOT NULL,
        kind TEXT NOT NULL,
        content_sha256 TEXT NOT NULL,
        updated_at_ms INTEGER NOT NULL
    );\n"
        .to_string()
}

/// Atomically pairs optional approval card identity `(approval_checkpoint_id, approval_digest)`
/// write-once on each `side_effect_payloads` row so an existing or legacy payload can never
/// have a later checkpoint's identity attached to it.
fn migration_4() -> String {
    "CREATE TABLE IF NOT EXISTS side_effect_payloads (
        idempotency_key TEXT PRIMARY KEY,
        payload TEXT NOT NULL CHECK (json_valid(payload))
    );\n"
        .to_string()
}

/// Machine-local runtime blobs (such as fenced session history snapshots) stored inside
/// SQLite so cross-process fenced history publication serializes atomically with approval CAS
/// transitions under the same `IMMEDIATE` write lock.
fn migration_5() -> String {
    "CREATE TABLE IF NOT EXISTS runtime_blobs (
        key TEXT PRIMARY KEY,
        body TEXT NOT NULL CHECK (json_valid(body))
    );\n"
        .to_string()
}

/// Adds monotonic `generation` to `runtime_blobs` so authoritative SQLite session history rows
/// carry a strict monotonic revision alongside every commit.
fn migration_6() -> String {
    "CREATE TABLE IF NOT EXISTS runtime_blobs (
        key TEXT PRIMARY KEY,
        body TEXT NOT NULL CHECK (json_valid(body)),
        generation INTEGER NOT NULL DEFAULT 1
    );\n"
        .to_string()
}

/// Adds an explicit `authoritative` flag to `runtime_blobs` so fresh v7+ session history commits
/// are immediately authoritative (`authoritative = 1`) while pre-v7 SQLite session history rows
/// are explicitly marked `authoritative = 0` for one-time ordered reconciliation against disk.
fn migration_7() -> String {
    "CREATE TABLE IF NOT EXISTS runtime_blobs (
        key TEXT PRIMARY KEY,
        body TEXT NOT NULL CHECK (json_valid(body)),
        generation INTEGER NOT NULL DEFAULT 1,
        authoritative INTEGER NOT NULL DEFAULT 1 CHECK (authoritative IN (0,1))
    );\n"
        .to_string()
}

/// The tables whose rows say which machine made them ([`crate::ArcStore::set_machine`]), in a
/// `machine_id` column that may be empty. It came without a new schema version, so that the older
/// build an update goes back to still opens the database.
pub(crate) const MADE_ON_A_MACHINE: [&str; 2] = ["jobs", "turn_attempts"];

/// Finds a chat's newest message without opening the others ([`crate::ArcStore::chat_identity`]).
/// It came without a new schema version, for the same reason.
const INBOUND_CHAT: &str = "\
CREATE INDEX IF NOT EXISTS inbound_chat ON inbound_journal
(transport, json_extract(payload, '$.params.conversation_id'), seq);";

/// Finds when someone last messaged the agent without opening every message
/// ([`crate::ArcStore::last_activity_ms`]). It came without a new schema version too.
const INBOUND_ACTIVITY: &str = "\
CREATE INDEX IF NOT EXISTS inbound_activity ON inbound_journal (received_at_ms)
WHERE json_type(payload, '$.sense_id') IS NOT NULL;";

/// Finds the messages since a time without opening the older ones
/// ([`crate::ArcStore::owed_anywhere`]). It came without a new schema version too.
const INBOUND_RECEIVED: &str = "\
CREATE INDEX IF NOT EXISTS inbound_received ON inbound_journal (received_at_ms);";

/// Finds each peer's newest board without opening every message it ever sent
/// ([`crate::ArcStore::peer_boards`]). It came without a new schema version too.
const INBOUND_PEER_BOARD: &str = "\
CREATE INDEX IF NOT EXISTS inbound_peer_board ON inbound_journal
(json_extract(payload, '$.params.sender_external_id'),
 json_type(payload, '$.params.transport_meta.board'),
 json_type(payload, '$.params.transport_meta.relay'), seq, received_at_ms, transport)
WHERE json_extract(payload, '$.params.transport_meta.peer') = 1;";

/// A message somebody sent, with words in it, and not one handed on, back or late: a file's words
/// that come after its message have a row of their own. The phone line files notes as the person's
/// (`[call connected: you called …]`); only the one that says they rang counts.
pub(crate) const WRITTEN: &str = "\
json_extract(payload, '$.params.sender_external_id') IS NOT NULL
  AND json_extract(payload, '$.params.conversation_id') IS NOT NULL
  AND json_type(payload, '$.params.transport_meta.relay') IS NULL
  AND json_type(payload, '$.side_turn') IS NULL
  AND json_extract(payload, '$.params.transport_meta.late_transcript') IS NOT 1
  AND coalesce(json_extract(payload, '$.params.idempotency_key'), '') NOT GLOB 'late-file:*'
  AND trim(coalesce(json_extract(payload, '$.params.content_blocks[0].text'), '')) NOT IN
      ('', '[attachment]', '[attachment could not be fetched]', '[a file that is still on its way]')
  AND (transport <> 'voice_pstn'
       OR json_extract(payload, '$.params.transport_meta.direction') = 'inbound'
       OR substr(json_extract(payload, '$.params.content_blocks[0].text'), 1, 1) <> '[')";

/// Counts what people have written since a time without opening any of it
/// ([`crate::ArcStore::written_since`]): each turn asks, and a limit can stand for years. It came
/// without a new schema version too.
fn inbound_written() -> String {
    format!(
        "CREATE INDEX IF NOT EXISTS inbound_written ON inbound_journal
         (received_at_ms, json_extract(payload, '$.params.sent_at'), transport,
          json_extract(payload, '$.params.sender_external_id'),
          json_extract(payload, '$.params.transport_meta.tenant_id'),
          json_extract(payload, '$.params.transport_meta.tenantId'),
          json_extract(payload, '$.params.conversation_id'),
          json_extract(payload, '$.params.transport_meta.message_id'),
          json_extract(payload, '$.params.transport_meta.message_guid'),
          json_extract(payload, '$.params.transport_meta.call_id'), seq, idempotency_key)
         WHERE {WRITTEN};"
    )
}

/// Finds what was sent and why turns rested since a time without opening the older ones
/// ([`crate::ArcStore::timeline`]). It came without a new schema version too.
const SIDE_EFFECT_AT: &str = "\
CREATE INDEX IF NOT EXISTS side_effect_at ON side_effect_journal
(max(coalesce(resolved_at_ms, attempted_at_ms), attempted_at_ms));";

// 512 rows: Copilot 2026-12-27, room for hundreds of recent turn boundaries and warnings; guess.
// INSERT OR REPLACE reuses the oldest slot in one statement, even across writers and restarts.
const DAEMON_EVENTS: &str = "
CREATE TABLE IF NOT EXISTS daemon_events (
    seq INTEGER PRIMARY KEY,
    ts_ms INTEGER NOT NULL,
    level TEXT NOT NULL,
    component TEXT NOT NULL,
    kind TEXT NOT NULL,
    turn_id INTEGER,
    preparation TEXT,
    session_id TEXT,
    turn_ms INTEGER,
    request TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS daemon_event_slot ON daemon_events (seq % 512);";

/// Each model call, by the job that made it ([`crate::ArcStore::record_model_call`]). It came without
/// a new schema version too.
const MODEL_CALLS: &str = "
CREATE TABLE IF NOT EXISTS model_calls (
    id TEXT PRIMARY KEY,
    started_ms INTEGER NOT NULL,
    ended_ms INTEGER,
    job TEXT NOT NULL,
    session TEXT NOT NULL,
    account TEXT,
    model TEXT NOT NULL,
    response_id TEXT,
    input_tokens INTEGER,
    cached_tokens INTEGER,
    cache_write_tokens INTEGER,
    output_tokens INTEGER,
    usd REAL
);
CREATE INDEX IF NOT EXISTS model_calls_at ON model_calls (started_ms);";

/// Whether the database has what came without a new schema version.
fn has_unversioned(conn: &Connection) -> Result<bool> {
    let found: usize = conn.query_row(
        "SELECT count(*) FROM pragma_table_info('jobs') j, pragma_table_info('turn_attempts') t \
         WHERE j.name = 'machine_id' AND t.name = 'machine_id' \
         AND EXISTS (SELECT 1 FROM pragma_table_info('jobs') WHERE name = 'start_unix_us') \
         AND EXISTS (SELECT 1 FROM pragma_table_info('turn_attempts') WHERE name = 'outcome') \
         AND EXISTS (SELECT 1 FROM pragma_table_info('turn_attempts') WHERE name = 'activity_tracked') \
         AND 4 = (SELECT count(*) FROM pragma_table_info('model_calls') \
                  WHERE name IN ('turn_id', 'requested_model', 'actual_model', 'total_input_tokens')) \
         AND 4 = (SELECT count(*) FROM pragma_table_info('daemon_events') \
                  WHERE name IN ('preparation', 'session_id', 'turn_ms', 'request')) \
         AND 8 = (SELECT count(*) FROM sqlite_master \
                  WHERE type = 'index' AND name IN ('inbound_chat', 'inbound_activity', 'inbound_received', \
                                                 'inbound_peer_board', 'inbound_written', 'side_effect_at', 'daemon_event_slot', \
                                                 'model_calls_at'))",
        [],
        |r| r.get(0),
    )?;
    Ok(found == 1)
}

/// Highest schema version this build understands.
pub const SCHEMA_VERSION: u32 = 7;

pub(crate) fn migrations() -> Vec<String> {
    vec![
        migration_1(),
        migration_2(),
        migration_3(),
        migration_4(),
        migration_5(),
        migration_6(),
        migration_7(),
    ]
}

pub(crate) fn read_version(conn: &Connection) -> Result<u32> {
    let v: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    Ok(u32::try_from(v).unwrap_or(0))
}

fn ensure_column(
    tx: &rusqlite::Transaction<'_>,
    step: &mut impl FnMut(OpenPhase),
    version: usize,
    table: &str,
    column: &str,
    sql_type: &str,
) -> Result<()> {
    step(OpenPhase::ColumnCheck(version));
    let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    if !columns.iter().any(|c| c == column) {
        step(OpenPhase::ColumnAdd(version));
        tx.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {sql_type};"
        ))?;
    }
    Ok(())
}

pub(crate) fn supported_version(conn: &Connection) -> Result<u32> {
    let found = read_version(conn)?;
    if found > SCHEMA_VERSION {
        return Err(ArcError::SchemaTooNew {
            found,
            supported: SCHEMA_VERSION,
        });
    }
    Ok(found)
}

pub(crate) fn migrate(conn: &mut Connection, phase: &mut OpenPhase) -> Result<()> {
    migrate_with_timing(conn, phase, None, || {})
}

pub(crate) fn migrate_with_timing(
    conn: &mut Connection,
    phase: &mut OpenPhase,
    timing: Option<&mut MigrationTiming>,
    mut before_lock: impl FnMut(),
) -> Result<()> {
    *phase = OpenPhase::VersionRead;
    if supported_version(conn)? == SCHEMA_VERSION && has_unversioned(conn)? {
        return Ok(());
    }
    before_lock();
    let all = migrations();
    *phase = OpenPhase::BeginImmediate;
    let begin = timing.as_ref().map(|_| Instant::now());
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let (Some(timing), Some(begin)) = (timing, begin) {
        let acquired = Instant::now();
        let mut steps = Vec::new();
        let result = migrate_locked(tx, &all, |next| {
            *phase = next;
            steps.push((next, acquired.elapsed()));
        });
        // The transaction has committed or dropped, before freeing the SQL strings.
        timing.record(acquired - begin, acquired.elapsed(), result.is_ok(), steps);
        result
    } else {
        migrate_locked(tx, &all, |next| *phase = next)
    }
}

fn migrate_locked(
    tx: rusqlite::Transaction<'_>,
    all: &[String],
    mut step: impl FnMut(OpenPhase),
) -> Result<()> {
    step(OpenPhase::VersionReread);
    let live = supported_version(&tx)?;
    for (idx, sql) in all.iter().enumerate().skip(live as usize) {
        let version = idx + 1;
        step(OpenPhase::MigrationSql(version));
        tx.execute_batch(sql)?;
        let mut column =
            |table, name, sql_type| ensure_column(&tx, &mut step, version, table, name, sql_type);
        if version == 4 {
            column("side_effect_payloads", "approval_checkpoint_id", "TEXT")?;
            column("side_effect_payloads", "approval_digest", "TEXT")?;
            column("side_effect_payloads", "payload_kind", "TEXT")?;
        }
        if version == 6 {
            column("runtime_blobs", "generation", "INTEGER NOT NULL DEFAULT 1")?;
        }
        if version == 7 {
            column(
                "runtime_blobs",
                "authoritative",
                "INTEGER NOT NULL DEFAULT 1 CHECK (authoritative IN (0,1))",
            )?;
            step(OpenPhase::MigrationSql(version));
            tx.execute(
                "UPDATE runtime_blobs SET authoritative = 0 \
                 WHERE substr(key, 1, 16) = 'session_history:'",
                [],
            )?;
        }
        step(OpenPhase::VersionUpdate(version));
        tx.execute_batch(&format!("PRAGMA user_version = {version}"))?;
    }
    for table in MADE_ON_A_MACHINE {
        let version = SCHEMA_VERSION as usize;
        ensure_column(&tx, &mut step, version, table, "machine_id", "TEXT")?;
    }
    ensure_column(
        &tx,
        &mut step,
        SCHEMA_VERSION as usize,
        "jobs",
        "start_unix_us",
        "INTEGER",
    )?;
    step(OpenPhase::InboundChatIndex);
    tx.execute_batch(INBOUND_CHAT)?;
    step(OpenPhase::InboundActivityIndex);
    tx.execute_batch(INBOUND_ACTIVITY)?;
    step(OpenPhase::InboundReceivedIndex);
    tx.execute_batch(INBOUND_RECEIVED)?;
    step(OpenPhase::InboundPeerBoardIndex);
    tx.execute_batch(INBOUND_PEER_BOARD)?;
    tx.execute_batch(&inbound_written())?;
    step(OpenPhase::SideEffectAtIndex);
    tx.execute_batch(SIDE_EFFECT_AT)?;
    step(OpenPhase::DaemonEvents);
    tx.execute_batch(DAEMON_EVENTS)?;
    for (column, sql_type) in [
        ("preparation", "TEXT"),
        ("session_id", "TEXT"),
        ("turn_ms", "INTEGER"),
        ("request", "TEXT"),
    ] {
        let version = SCHEMA_VERSION as usize;
        ensure_column(&tx, &mut step, version, "daemon_events", column, sql_type)?;
    }
    step(OpenPhase::ModelCalls);
    tx.execute_batch(MODEL_CALLS)?;
    for column in ["turn_id", "requested_model", "actual_model"] {
        ensure_column(
            &tx,
            &mut step,
            SCHEMA_VERSION as usize,
            "model_calls",
            column,
            "TEXT",
        )?;
    }
    ensure_column(
        &tx,
        &mut step,
        SCHEMA_VERSION as usize,
        "model_calls",
        "total_input_tokens",
        "INTEGER",
    )?;
    ensure_column(
        &tx,
        &mut step,
        SCHEMA_VERSION as usize,
        "turn_attempts",
        "outcome",
        "TEXT CHECK (outcome IN ('acted', 'rested'))",
    )?;
    ensure_column(
        &tx,
        &mut step,
        SCHEMA_VERSION as usize,
        "turn_attempts",
        "activity_tracked",
        "INTEGER NOT NULL DEFAULT 0 CHECK (activity_tracked IN (0, 1))",
    )?;
    step(OpenPhase::Commit(SCHEMA_VERSION));
    tx.commit()?;
    Ok(())
}
