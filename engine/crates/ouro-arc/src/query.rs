//! Safe read-only SQLite queries (`arc_query`), database introspection stats, and
//! `flight_events` retention compaction + `VACUUM`.

use crate::blocked::{BlockedRuns, in_json};
use crate::error::{ArcError, Result};
use crate::places::SOURCES;
use crate::schema;
use crate::store::{ArcStore, OpenPhase};
use crate::util::{day_from_ms, to_i64};
use ouro_core::{Clock, SystemClock};
use rusqlite::config::DbConfig;
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params, params_from_iter};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const DEFAULT_QUERY_MAX_ROWS: usize = 100;
pub const MAX_QUERY_ROWS_CAP: usize = 500;
pub const DEFAULT_QUERY_MAX_BYTES: usize = 65_536;
pub const MAX_QUERY_BYTES_CAP: usize = 131_072;

const MAX_SINGLE_CELL_CHARS: usize = 16_384;

/// Allowlisted tables exposed by structured lookup and stats.
pub const QUERYABLE_TABLES: &[&str] = &[
    "obligations",
    "cares",
    "episodes",
    "packets",
    "habits",
    "scheduled_tasks",
    "presence",
    "evolution_cases",
    "habit_receipts",
    "context_loss_sentinel",
    "flight_events",
    "daemon_events",
    "evolution_trace_lines",
    "arc_records",
    "jobs",
    "inbound_journal",
    "turn_attempts",
    "side_effect_journal",
    "approvals",
    "notice_dedup",
    "notice_rate",
    "notice_backoff",
    "control_flags",
    "counters",
    "migration_receipts",
];

const ALLOWED_READONLY_PRAGMAS: &[&str] = &[
    "TABLE_INFO",
    "TABLE_XINFO",
    "TABLE_LIST",
    "INDEX_LIST",
    "INDEX_INFO",
    "FOREIGN_KEY_LIST",
    "USER_VERSION",
    "PAGE_COUNT",
    "PAGE_SIZE",
    "FREELIST_COUNT",
    "JOURNAL_MODE",
];

/// Columns that keep the store straight and answer nothing an agent asks its memory.
const HOUSEKEEPING: &[&str] = &["generation", "source_path", "source_sha256"];

/// Columns that hold a JSON document, whose fields can be asked for like columns.
const DOCUMENTS: &[&str] = &["body", "payload", "receipt"];

/// The session a message belongs to. A thread is its own, except where
/// [`crate::UNIFIED_THREAD_TRANSPORTS`] keeps it in the chat's.
const SESSION: &str = "coalesce(payload->>'$.session', transport || ':' || \
     (payload->>'$.params.conversation_id') || CASE WHEN transport = 'imessage' \
     THEN '' ELSE coalesce('#' || (payload->>'$.params.thread_id'), '') END)";
/// Where a `turn_attempts` row's message is.
const MESSAGE: &str = "main.inbound_journal WHERE idempotency_key = inbound_key";
/// Where what a `side_effect_journal` row sent is.
const SENT: &str = "main.side_effect_payloads AS sent \
     WHERE sent.idempotency_key = side_effect_journal.idempotency_key";

/// Names agents used for what a table does hold, taken from lookups that failed: the table, the
/// names, the SQL that reads it, and the row that SQL reads when it isn't the table's own. A name
/// belongs here only when it means exactly that. These win over a JSON field of the same name: a
/// few `flight_events` have a `payload` field, and reading that would find next to nothing. A
/// moment is listed as `*_ms`; its name without `_ms` reads it as ISO text.
#[rustfmt::skip]
const OTHER_NAMES: &[(&str, &[&str], &str, &str)] = &[
    ("inbound_journal", &["id", "key", "inbound_key", "source_id"], "idempotency_key", ""),
    ("inbound_journal", &["sense"], "transport", ""),
    ("inbound_journal", &["body", "payload_json"], "payload", ""),
    ("inbound_journal", &["created_at_ms", "ts_ms"], "received_at_ms", ""),
    ("inbound_journal", &["session_id", "session_key"], SESSION, ""),
    ("inbound_journal", &["conversation_id"], "coalesce(payload->>'$.params.conversation_id', \
        substr(payload->>'$.session', instr(payload->>'$.session', ':') + 1))", ""),
    ("inbound_journal", &["sender_id"], "payload->>'$.params.sender_external_id'", ""),
    ("inbound_journal", &["text"], "coalesce(payload->>'$.message', \
        (SELECT group_concat(value->>'$.text', char(10)) \
         FROM json_each(payload, '$.params.content_blocks')))", ""),
    ("turn_attempts", &["id", "key", "idempotency_key"], "inbound_key", ""),
    ("turn_attempts", &["error"], "last_error", ""),
    ("turn_attempts", &["started_at_ms"], "last_started_ms", ""),
    ("turn_attempts", &["created_at_ms", "received_at_ms"], "received_at_ms", MESSAGE),
    ("turn_attempts", &["session_id", "session_key"], SESSION, MESSAGE),
    ("turn_attempts", &["body", "payload"], "payload", MESSAGE),
    ("side_effect_journal", &["id", "key"], "idempotency_key", ""),
    ("side_effect_journal", &["kind"], "action", ""),
    ("side_effect_journal", &["created_at_ms", "ts_ms"], "attempted_at_ms", ""),
    ("side_effect_journal", &["payload", "payload_json", "body", "request"], "payload", SENT),
    ("side_effect_journal", &["sense"], "payload->>'$.transport'", SENT),
    ("side_effect_journal", &["conversation_id"], "payload->>'$.conversation_id'", SENT),
    ("side_effect_journal", &["text"], "payload->>'$.text'", SENT),
    ("side_effect_journal", &["session_id", "session_key"], "coalesce(receipt->>'$.session', \
        (SELECT (payload->>'$.transport') || ':' || (payload->>'$.conversation_id') || \
         CASE WHEN payload->>'$.transport' = 'imessage' \
         THEN '' ELSE coalesce('#' || (payload->>'$.thread_id'), '') END \
         FROM main.side_effect_payloads AS sent \
         WHERE sent.idempotency_key = side_effect_journal.idempotency_key))", ""),
    ("flight_events", &["payload"], "body", ""),
    ("flight_events", &["kind", "event"], "coalesce(body->>'$.event', body->>'$.kind')", ""),
    ("flight_events", &["created_at_ms", "ts_ms"], "coalesce(body->>'$.at_ms', \
        CAST(unixepoch(body->>'$.recordedAt', 'subsec') * 1000 AS INTEGER))", ""),
    ("scheduled_tasks", &["last_run_at_ms"], "body->>'$.last_run_ms'", ""),
    ("scheduled_tasks", &["next_run_at_ms"], "body->>'$.next_run_ms'", ""),
    ("jobs", &["id"], "job_id", ""),
    ("evolution_trace_lines", &["id"], "case_id", ""),
    ("counters", &["id", "key"], "name", ""),
    ("control_flags", &["id", "key"], "name", ""),
    ("migration_receipts", &["id"], "name", ""),
];

/// Every queryable table with its columns, read from the schema itself; tables with the same
/// columns are listed together.
pub static TABLES_IN_WORDS: LazyLock<String> = LazyLock::new(|| {
    let read = || -> Result<BTreeMap<String, Vec<&str>>> {
        let mut conn = Connection::open_in_memory()?;
        schema::migrate(&mut conn, &mut OpenPhase::VersionRead)?;
        let mut same = BTreeMap::<String, Vec<&str>>::new();
        for &table in QUERYABLE_TABLES {
            same.entry(told(&columns(&conn, table)?))
                .or_default()
                .push(table);
        }
        Ok(same)
    };
    let Ok(same) = read() else {
        return QUERYABLE_TABLES.join(", ");
    };
    let mut lines: Vec<String> = (same.iter())
        .map(|(columns, tables)| format!("{} ({columns})", tables.join(", ")))
        .collect();
    lines.sort();
    lines.join("; ")
});

/// Bounds enforced on read-only queries against `ouro.db`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryOptions {
    pub max_rows: usize,
    pub max_bytes: usize,
    /// Leave out the words of messages and notes whose turn the model provider blocked. Shown to a
    /// model, they could get its turn blocked too.
    pub without_blocked: bool,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            max_rows: DEFAULT_QUERY_MAX_ROWS,
            max_bytes: DEFAULT_QUERY_MAX_BYTES,
            without_blocked: false,
        }
    }
}

/// Structured filters for safe table lookup without writing raw SQL.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableLookupFilter {
    pub id: Option<String>,
    pub lane: Option<String>,
    pub kind: Option<String>,
    pub day: Option<String>,
    pub status: Option<String>,
    pub offset: usize,
}

/// Result of a bounded read-only query against `ouro.db`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReadOnlyQueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Value>,
    pub row_count: usize,
    pub truncated: bool,
    pub truncation_reason: Option<String>,
    /// The SQL behind each name the query used that its table doesn't have.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub read_as: BTreeMap<String, String>,
}

/// On-disk size and table row counts for `state/ouro.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DbStats {
    pub path: String,
    pub exists: bool,
    pub size_bytes: u64,
    pub wal_bytes: u64,
    pub tables: BTreeMap<String, u64>,
}

/// Summary of `flight_events` retention pruning and `VACUUM`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompactReceipt {
    pub before_rows: u64,
    pub after_rows: u64,
    pub deleted_by_age: u64,
    pub deleted_by_cap: u64,
    pub deleted_total: u64,
    pub cutoff_day: String,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub vacuumed: bool,
    pub checkpoint_busy: bool,
    pub reusable_bytes_before_vacuum: u64,
}

pub(crate) fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn file_size_or_zero(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Observed file lengths and, where available, allocated bytes including WAL and SHM.
/// Only absent sidecars count as zero.
pub fn database_footprint(path: &Path) -> Result<(u64, Option<u64>)> {
    let mut bytes = 0;
    #[cfg(unix)]
    let mut allocated = Some(0);
    #[cfg(not(unix))]
    let allocated = None;
    for suffix in ["", "-wal", "-shm"] {
        let file = sidecar_path(path, suffix);
        let meta = match std::fs::symlink_metadata(&file) {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                return Err(ArcError::Invalid {
                    what: "database",
                    detail: "expected regular database files".into(),
                });
            }
            Err(e) if !suffix.is_empty() && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(crate::error::io_err(&file, e)),
        };
        bytes += meta.len();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // POSIX st_blocks counts 512-byte units, independently of the filesystem block size.
            allocated = allocated.map(|n| n + meta.blocks() * 512);
        }
    }
    Ok((bytes, allocated))
}

/// The same UTC age and row cap as compact, without opening the database for writing.
pub fn preview_flight_events(
    path: &Path,
    now_ms: u64,
    retain_days: u32,
    max_rows: Option<u64>,
) -> Result<u64> {
    let db = open_readonly_connection(path)?;
    let cutoff = day_from_ms(now_ms.saturating_sub(u64::from(retain_days) * 86_400_000));
    let (total, recent): (u64, u64) = db.query_row(
        "SELECT count(*),count(*) FILTER (WHERE day>=?1) FROM flight_events",
        [cutoff],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(total - recent.min(max_rows.unwrap_or(recent)))
}

/// Opens a dedicated SQLite connection strictly locked to read-only queries.
pub(crate) fn open_readonly_connection(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true);
    conn.busy_timeout(crate::store::SQLITE_BUSY_TIMEOUT)?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    Ok(conn)
}

/// Scans SQL outside string literals/comments to reject stacked statements (`;`) and return
/// the statement starting at its first SQL token.
fn validate_readonly_sql(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ArcError::Invalid {
            what: "sql",
            detail: "query must not be empty".into(),
        });
    }

    let bytes = trimmed.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut first_token_start: Option<usize> = None;
    let mut seen_semicolon = false;

    while i < len {
        let b = bytes[i];
        // Line comment: `-- ... \n`
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment: `/* ... */`
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(ArcError::Invalid {
                    what: "sql",
                    detail: "unterminated block comment".into(),
                });
            }
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if seen_semicolon {
            return Err(ArcError::Invalid {
                what: "sql",
                detail: "multiple SQL statements are not permitted; pass one read-only statement"
                    .into(),
            });
        }
        if first_token_start.is_none() {
            first_token_start = Some(i);
        }
        if b == b';' {
            seen_semicolon = true;
            i += 1;
            continue;
        }
        // Quoted strings / identifiers
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            i += 1;
            while i < len {
                if bytes[i] == quote {
                    if bytes.get(i + 1) == Some(&quote) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'[' {
            i += 1;
            while i < len && bytes[i] != b']' {
                i += 1;
            }
            if i < len {
                i += 1;
            }
            continue;
        }
        i += 1;
    }

    let Some(start) = first_token_start else {
        return Err(ArcError::Invalid {
            what: "sql",
            detail: "query contains only comments".into(),
        });
    };

    let body = trimmed[start..].trim_end();
    let body = body.strip_suffix(';').unwrap_or(body).trim();
    if body.is_empty() {
        return Err(ArcError::Invalid {
            what: "sql",
            detail: "query must not be empty".into(),
        });
    }

    let words: Vec<String> = body
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .take(4)
        .map(|w| w.to_ascii_uppercase())
        .collect();
    let Some(first) = words.first().map(String::as_str) else {
        return Err(ArcError::Invalid {
            what: "sql",
            detail: "query must begin with SELECT, WITH, or an allowed read-only PRAGMA".into(),
        });
    };

    match first {
        "SELECT" | "WITH" => Ok(body.to_string()),
        "EXPLAIN" => {
            if words.get(1).map(String::as_str) == Some("QUERY")
                && words.get(2).map(String::as_str) == Some("PLAN")
                && matches!(words.get(3).map(String::as_str), Some("SELECT" | "WITH"))
            {
                Ok(body.to_string())
            } else {
                Err(ArcError::Invalid {
                    what: "sql",
                    detail: "only `EXPLAIN QUERY PLAN SELECT ...` is permitted".into(),
                })
            }
        }
        "PRAGMA" => {
            if body.contains('=') {
                return Err(ArcError::Invalid {
                    what: "sql",
                    detail: "PRAGMA assignments are forbidden in read-only mode".into(),
                });
            }
            let Some(pragma_name) = words.get(1).map(String::as_str) else {
                return Err(ArcError::Invalid {
                    what: "sql",
                    detail: "PRAGMA requires an allowlisted introspection name".into(),
                });
            };
            if ALLOWED_READONLY_PRAGMAS.contains(&pragma_name) {
                Ok(body.to_string())
            } else {
                Err(ArcError::Invalid {
                    what: "sql",
                    detail: format!(
                        "PRAGMA `{pragma_name}` is not allowed; permitted PRAGMAs: {}",
                        ALLOWED_READONLY_PRAGMAS.join(", ")
                    ),
                })
            }
        }
        other => Err(ArcError::Invalid {
            what: "sql",
            detail: format!(
                "statement `{other}` is refused; only read-only SELECT, WITH, or allowlisted PRAGMA queries are allowed"
            ),
        }),
    }
}

const BLOCKED: &str = "[words left out: the model provider blocked a turn on this]";

/// `text` in lower case with single spaces, as transports may quote it.
fn plain(text: &str) -> String {
    let words: Vec<_> = text.split_whitespace().collect();
    words.join(" ").to_lowercase()
}

/// What turns the model provider blocked held.
#[derive(Default)]
pub(crate) struct Blocked {
    /// The words too short for `runs`, and each as it reads inside JSON.
    words: Vec<(String, String)>,
    /// Any longer piece of them.
    runs: BlockedRuns,
    /// All of them, as [`Self::has`] compares them.
    plain: Vec<String>,
    keys: std::collections::HashSet<String>,
}

impl Blocked {
    /// Shorter words could be anybody's, so they are left out only of their own record.
    const TELLING: usize = 12;

    pub(crate) fn read(conn: &Connection) -> Result<Self> {
        let mut query = conn.prepare(
            "WITH blocked(whose, payload) AS (SELECT i.idempotency_key, i.payload \
             FROM main.control_flags f JOIN main.inbound_journal i \
             ON i.idempotency_key = substr(f.name, 14) \
             WHERE f.name > 'turn-refused:' AND f.name < 'turn-refused;' AND f.value = 1) \
             SELECT whose, json_extract(b.value, '$.text') FROM blocked, \
             json_each(blocked.payload, '$.params.content_blocks') b \
             UNION SELECT whose, json_extract(payload, '$.message') FROM blocked \
             UNION SELECT j.idempotency_key, json_extract(j.receipt, '$.text') \
             FROM main.control_flags f JOIN main.side_effect_journal j \
             ON j.idempotency_key = substr(f.name, 12) AND j.action = 'steer' \
             WHERE f.name > 'steer-read:' AND f.name < 'steer-read;'",
        )?;
        let rows = query.query_map([], |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?)))?;
        let mut held = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        held.extend(Self::unjournaled(conn)?);
        let mut found = Self::default();
        let mut long = Vec::new();
        for (key, words) in held {
            found.keys.insert(key);
            let Some(words) = words.filter(|w| !w.trim().is_empty()) else {
                continue;
            };
            found.plain.push(plain(&words));
            if words.chars().count() < BlockedRuns::CHARS {
                let inside = in_json(&words);
                found.words.push((words, inside));
            } else {
                long.push(words);
            }
        }
        found.runs = BlockedRuns::of(long.iter().map(String::as_str));
        Ok(found)
    }

    /// The words of blocked turns no journal holds, which only their sessions' histories have,
    /// without what the harness added to them.
    fn unjournaled(conn: &Connection) -> Result<Vec<(String, Option<String>)>> {
        const ADDED: [&str; 2] = ["<turn_context", "[harness: now]"];
        let mut flags = conn.prepare(
            "SELECT substr(name, 21) FROM main.control_flags \
             WHERE name > 'refused-unjournaled:' AND name < 'refused-unjournaled;'",
        )?;
        let mut histories = conn.prepare(
            "SELECT body FROM main.runtime_blobs \
             WHERE key GLOB 'session_history:*' AND instr(body, ?1)",
        )?;
        let mut found = Vec::new();
        for flag in flags.query_map([], |r| r.get::<_, String>(0))? {
            let flag = flag?;
            let key = flag.rsplit_once('\n').map_or(&*flag, |(key, _)| key);
            let id = format!("{}{key}", ouro_core::effort::TURN_MARK);
            let written = Value::from(id.as_str()).to_string();
            for body in histories.query_map([written], |r| r.get::<_, String>(0))? {
                let history: Vec<Value> = serde_json::from_str(&body?)?;
                let texts = (history.iter().filter(|m| m["id"] == id.as_str()))
                    .filter_map(|m| m["content"].as_array())
                    .flatten()
                    .filter_map(|block| block["text"].as_str())
                    .filter(|text| !ADDED.iter().any(|added| text.starts_with(added)));
                found.extend(texts.map(|text| (key.to_owned(), Some(text.to_owned()))));
            }
        }
        Ok(found)
    }

    /// Whether `quote`, however short, may be a piece of one. Only for words a transport says are
    /// quoted from a message nobody here holds: anybody's own few words could be in one by chance.
    pub(crate) fn has(&self, quote: &str) -> bool {
        let quote = plain(quote.trim_end_matches(['.', '\u{2026}']));
        self.plain.iter().any(|words| words.contains(&quote))
    }

    /// `text` without them, or any long piece of them. `own` is whether it stands in the record
    /// of a blocked turn. Inside JSON, each string is read as what it says, however deep, so what
    /// is left is still JSON.
    pub(crate) fn left_out(&self, text: &str, own: bool) -> Option<String> {
        if self.keys.is_empty() {
            return None;
        }
        let found = self.found(text, own);
        // A blocked message that was JSON itself matches across the quotes, and only as written.
        let is_json = |at: &Range<usize>| {
            text[at.clone()].match_indices('"').any(|(quote, _)| {
                let before = &text[..at.start + quote];
                (before.len() - before.trim_end_matches('\\').len()).is_multiple_of(2)
            })
        };
        let inside = |text: &str| {
            let mut held = serde_json::from_str::<Value>(text).ok()?;
            self.leave_out_of(&mut held, own).then(|| held.to_string())
        };
        if found.iter().any(is_json) {
            // What is left may no longer be JSON to look inside, so more in there takes it all.
            return match inside(text) {
                Some(_) => Some(BLOCKED.into()),
                None => Self::masked(text, found),
            };
        }
        match inside(text) {
            // What is left can be a field's name.
            Some(text) => Self::masked(&text, self.found(&text, own)).or(Some(text)),
            None => Self::masked(text, found),
        }
    }

    /// Whether it held any.
    fn leave_out_of(&self, held: &mut Value, own: bool) -> bool {
        let mut any = false;
        match held {
            Value::String(text) => {
                if let Some(shorter) = self.left_out(text, own) {
                    *text = shorter;
                    any = true;
                }
            }
            Value::Array(items) => {
                for item in items {
                    any |= self.leave_out_of(item, own);
                }
            }
            Value::Object(fields) => {
                for item in fields.values_mut() {
                    any |= self.leave_out_of(item, own);
                }
            }
            _ => {}
        }
        any
    }

    /// Where `text` repeats them, in order.
    fn found(&self, text: &str, own: bool) -> Vec<Range<usize>> {
        // The name of a field isn't what somebody wrote.
        let of_json = serde_json::from_str::<Value>(text).is_ok();
        let names_a_field = |at: &Range<usize>| {
            let after = text[at.end..].trim_start_matches('\\').strip_prefix('"');
            of_json
                && text[..at.start].ends_with('"')
                && after.is_some_and(|after| after.trim_start().starts_with(':'))
        };
        let mut found: Vec<_> = self.runs.find(text).collect();
        for (words, inside) in &self.words {
            if words.chars().count() >= Self::TELLING {
                for form in [words, inside] {
                    let whole = text.match_indices(form.as_str());
                    let whole = whole.map(|(at, m)| at..at + m.len());
                    found.extend(whole.filter(|at| !names_a_field(at)));
                }
            } else if own && text == words {
                found.push(0..text.len());
            } else if own {
                let quoted = format!("\"{inside}\"");
                let whole = text.match_indices(&quoted);
                let whole = whole.map(|(at, m)| at + 1..at + m.len() - 1);
                found.extend(whole.filter(|at| !names_a_field(at)));
            }
        }
        found.sort_by_key(|at| at.start);
        found
    }

    fn masked(text: &str, found: Vec<Range<usize>>) -> Option<String> {
        let (mut out, mut done) = (String::new(), 0);
        for at in &found {
            if at.start > done || done == 0 {
                out += &text[done..at.start];
                out += BLOCKED;
            }
            done = done.max(at.end);
        }
        out += &text[done..];
        (!found.is_empty()).then_some(out)
    }
}

fn sql_cell_to_json(
    val: ValueRef<'_>,
    parse_json_col: bool,
    without: impl Fn(&str) -> Option<String>,
) -> Value {
    match val {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(bytes) => {
            let mut s = String::from_utf8_lossy(bytes);
            // Before it is cut short, when they could no longer be told.
            if let Some(shorter) = without(&s) {
                s = shorter.into();
            }
            if parse_json_col && let Ok(parsed) = serde_json::from_str::<Value>(&s) {
                return parsed;
            }
            if s.chars().count() > MAX_SINGLE_CELL_CHARS {
                let clipped = ouro_core::redact::cut_before_key(&s, MAX_SINGLE_CELL_CHARS);
                Value::String(format!("{clipped}...[truncated]"))
            } else {
                Value::String(s.into_owned())
            }
        }
        ValueRef::Blob(bytes) => json!(format!("<blob {} bytes>", bytes.len())),
    }
}

fn execute_readonly_stmt(
    conn: &Connection,
    sql: &str,
    bind: Vec<Sql>,
    opts: QueryOptions,
    parse_json_cols: bool,
    given: &Given,
) -> Result<ReadOnlyQueryResult> {
    let max_rows = opts.max_rows.clamp(1, MAX_QUERY_ROWS_CAP);
    let max_bytes = opts.max_bytes.clamp(1024, MAX_QUERY_BYTES_CAP);

    let mut stmt = conn.prepare(sql)?;
    if !stmt.readonly() {
        return Err(ArcError::Invalid {
            what: "sql",
            detail: "SQLite refused statement because it is not read-only".into(),
        });
    }
    let mut columns: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
    let col_count = columns.len();
    // `SELECT *` also returns the names a table was given; one that only repeats a column is noise.
    let repeats: Vec<Option<usize>> = (columns.iter().enumerate())
        .map(|(at, name)| {
            let sql = given.values().find_map(|names| names.get(name))?;
            let column = columns.iter().position(|column| column == sql);
            column.filter(|column| *column != at)
        })
        .collect();
    let blocked = match opts.without_blocked {
        true => Blocked::read(conn)?,
        false => Blocked::default(),
    };
    let mut rows_iter = stmt.query(params_from_iter(bind))?;

    let mut out_rows = Vec::new();
    let mut total_bytes = 2usize;
    let mut truncated = false;
    let mut truncation_reason = None;

    while let Some(row) = rows_iter.next()? {
        if out_rows.len() >= max_rows {
            truncated = true;
            truncation_reason = Some("row_limit".into());
            break;
        }
        let mut obj = Map::with_capacity(col_count);
        // Whether it is a blocked turn's, when the row says whose it is.
        let mut own = None;
        for (idx, col) in columns.iter().enumerate() {
            if matches!(
                col.as_str(),
                "idempotency_key" | "inbound_key" | "id" | "key"
            ) && let Ok(key) = row.get_ref(idx)?.as_str()
            {
                own = Some(own == Some(true) || blocked.keys.contains(key));
            }
        }
        for (idx, col) in columns.iter().enumerate() {
            let val = row.get_ref(idx)?;
            if let Some(column) = repeats[idx]
                && row.get_ref(column)? == val
            {
                continue;
            }
            let should_parse =
                parse_json_cols && matches!(col.as_str(), "body" | "payload" | "receipt");
            // A row that doesn't say may be one, but only what people wrote is worth leaving out.
            let own = own.unwrap_or(matches!(
                col.as_str(),
                "body" | "message" | "payload" | "receipt" | "text"
            ));
            let without = |text: &str| blocked.left_out(text, own);
            obj.insert(col.clone(), sql_cell_to_json(val, should_parse, without));
        }
        let row_val = Value::Object(obj);
        let row_bytes = row_val.to_string().len() + 1;
        if !out_rows.is_empty() && total_bytes.saturating_add(row_bytes) > max_bytes {
            truncated = true;
            truncation_reason = Some("byte_limit".into());
            break;
        }
        total_bytes = total_bytes.saturating_add(row_bytes);
        out_rows.push(row_val);
    }

    let row_count = out_rows.len();
    columns.retain(|name| row_count == 0 || out_rows.iter().any(|row| row.get(name).is_some()));
    Ok(ReadOnlyQueryResult {
        columns,
        rows: out_rows,
        row_count,
        truncated,
        truncation_reason,
        read_as: BTreeMap::new(),
    })
}

/// What a query sees of `table`: all of it, but for where records came from ([`crate::places`]).
fn shown(table: &str) -> String {
    match table {
        "arc_records" => format!("main.{table} WHERE kind <> '{SOURCES}'"),
        _ => format!("main.{table}"),
    }
}

/// `sql` with `main.arc_records` as plain `arc_records`, for which a query gets a view.
fn unqualified(sql: &str) -> String {
    const MAIN: &str = "main.";
    let mut sql = sql.to_string();
    while let Some(at) = sql.to_ascii_lowercase().find("main.arc_records") {
        sql.replace_range(at..at + MAIN.len(), "");
    }
    sql
}

/// For one query: each table, as the query writes it, with the names it was given and their SQL.
type Given = BTreeMap<String, BTreeMap<String, String>>;

/// Runs a statement. When it uses a name its table doesn't have, but the thing is there under
/// another name or inside the row's JSON, the table is given that name and the statement runs
/// again as it was written. When it isn't there, the error says what is.
fn execute_by_name(
    conn: &Connection,
    sql: &str,
    bind: &[Sql],
    opts: QueryOptions,
    parse_json_cols: bool,
) -> Result<ReadOnlyQueryResult> {
    let tables: BTreeMap<String, &'static str> = sql
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(str::to_ascii_lowercase)
        .filter_map(|word| resolve_queryable_table(&word).map(|table| (word, table)))
        .collect();
    let mut given = Given::new();
    let mut read_as = BTreeMap::new();
    let unqualified = unqualified(sql);
    let mut sql = sql;
    let pragma = |sql: &str| {
        sql.get(..6)
            .is_some_and(|s| s.eq_ignore_ascii_case("pragma"))
    };
    if tables.contains_key("arc_records") && !pragma(sql) {
        sql = &unqualified;
        given.insert("arc_records".into(), BTreeMap::new());
        name_tables(conn, &given, &tables)?;
    }
    loop {
        let ran = execute_readonly_stmt(conn, sql, bind.to_vec(), opts, parse_json_cols, &given);
        let msg = match ran {
            Ok(found) => return Ok(ReadOnlyQueryResult { read_as, ..found }),
            // SQLite says where a missing column is in the statement, but not a missing table.
            Err(ArcError::Sqlite(
                rusqlite::Error::SqlInputError { msg, .. }
                | rusqlite::Error::SqliteFailure(_, Some(msg)),
            )) if msg.starts_with("no such ") => msg,
            Err(other) => return Err(other),
        };
        let mut helped = false;
        if let Some(column) = msg.strip_prefix("no such column: ") {
            let name = column.rsplit('.').next().unwrap_or(column);
            for (said, &table) in &tables {
                let has = |column: &String| column.eq_ignore_ascii_case(name);
                if given
                    .get(said)
                    .is_some_and(|names| names.contains_key(name))
                    || columns(conn, table)?.iter().any(has)
                {
                    continue;
                }
                if let Some(found) = find_name(conn, table, name)? {
                    if found.sql != name {
                        read_as.insert(format!("{said}.{name}"), found.to_string());
                    }
                    let names = given.entry(said.clone()).or_default();
                    names.insert(name.to_string(), found.sql);
                    helped = true;
                }
            }
        } else if let Some(said) = msg.strip_prefix("no such table: ") {
            let said = said.to_ascii_lowercase();
            if tables.contains_key(&said) && !given.contains_key(&said) {
                given.insert(said, BTreeMap::new());
                helped = true;
            }
        }
        if !helped {
            let mut there = Vec::new();
            for table in tables.values() {
                there.push(format!("`{table}` has {}", contents(conn, table)?));
            }
            if there.is_empty() || msg.starts_with("no such table") {
                there = vec![format!("The tables are {}", *TABLES_IN_WORDS)];
            }
            return Err(ArcError::Invalid {
                what: "sql",
                detail: format!("{msg}. {}", there.join(". ")),
            });
        }
        name_tables(conn, &given, &tables)?;
    }
}

/// Gives each table in `given` its names, for the statement that uses them.
fn name_tables(
    conn: &Connection,
    given: &Given,
    tables: &BTreeMap<String, &'static str>,
) -> Result<()> {
    for (said, names) in given {
        let names: String = (names.iter())
            .map(|(name, sql)| format!(", {sql} AS \"{name}\""))
            .collect();
        // A view on this connection alone, in memory. The file itself is open read-only, and
        // `query_only`, which would refuse the view too, is back on before the query runs.
        conn.execute_batch(&format!(
            "PRAGMA query_only = OFF; DROP VIEW IF EXISTS temp.{said}; \
             CREATE TEMP VIEW {said} AS SELECT *{names} FROM {}; PRAGMA query_only = ON;",
            shown(tables[said])
        ))?;
    }
    Ok(())
}

/// Where a name a table doesn't have was found.
struct Found {
    sql: String,
    /// `(rows with it, rows)`, for a JSON field that not every row has.
    in_rows: Option<(u64, u64)>,
}

impl std::fmt::Display for Found {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.sql)?;
        match self.in_rows {
            Some((some, all)) if some < all => {
                write!(f, " ({some} of {all} rows have it; the rest are null)")
            }
            _ => Ok(()),
        }
    }
}

/// Finds what `name` means in `table`: a column spelled a little differently, a name agents are
/// known to use, a field in the row's JSON, or the ISO text of a moment kept as `<name>_ms`.
fn find_name(conn: &Connection, table: &str, name: &str) -> Result<Option<Found>> {
    let plain = |name: &str| name.replace('_', "").to_ascii_lowercase();
    let wanted = plain(name);
    let found = |sql: String| Ok(Some(Found { sql, in_rows: None }));
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Ok(None);
    }
    // A view has no `rowid` unless it is given one.
    if wanted == "rowid" || wanted == "oid" {
        return found("rowid".into());
    }
    if let Some(column) = (columns(conn, table)?.into_iter()).find(|c| plain(c) == wanted) {
        return found(column);
    }
    let known = (OTHER_NAMES.iter())
        .find(|(of, names, ..)| *of == table && names.iter().any(|name| plain(name) == wanted));
    if let Some((_, _, sql, row)) = known {
        return found(match *row {
            "" => (*sql).to_string(),
            row => format!("(SELECT {sql} FROM {row})"),
        });
    }
    let same = fields(conn, table)?
        .into_iter()
        .find(|f| plain(&f.name) == wanted);
    if let Some(Field {
        document,
        name,
        rows,
    }) = same
    {
        let all = conn.query_row(&format!("SELECT count(*) FROM {}", shown(table)), [], |r| {
            r.get(0)
        })?;
        return Ok(Some(Found {
            sql: format!("{document}->>'$.\"{name}\"'"),
            in_rows: Some((rows, all)),
        }));
    }
    if wanted.ends_with("ms") {
        return Ok(None);
    }
    Ok(
        find_name(conn, table, &format!("{name}_ms"))?.map(|Found { sql, in_rows }| Found {
            sql: format!("strftime('%Y-%m-%dT%H:%M:%fZ', ({sql}) / 1000.0, 'unixepoch')"),
            in_rows,
        }),
    )
}

fn columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1, 'main')")?;
    let names = stmt.query_map([table], |r| r.get(0))?;
    Ok(names.collect::<rusqlite::Result<_>>()?)
}

/// A field in a table's JSON documents, and how many rows have it.
struct Field {
    document: String,
    name: String,
    rows: u64,
}

/// The fields a table's JSON documents have, the most common first.
fn fields(conn: &Connection, table: &str) -> Result<Vec<Field>> {
    let mut found = Vec::new();
    for document in columns(conn, table)? {
        if !DOCUMENTS.contains(&document.as_str()) {
            continue;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT key, count(*) FROM (SELECT * FROM {}), json_each({document}) \
             WHERE json_type({document}) = 'object' AND key NOT GLOB '*[^A-Za-z0-9_]*' \
             GROUP BY key ORDER BY count(*) DESC, key",
            shown(table)
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(Field {
                document: document.clone(),
                name: r.get(0)?,
                rows: r.get(1)?,
            })
        })?;
        found.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
    }
    Ok(found)
}

/// A table's columns as an agent is told them.
fn told(columns: &[String]) -> String {
    let useful = |c: &&str| !HOUSEKEEPING.contains(c);
    let columns: Vec<&str> = columns.iter().map(String::as_str).filter(useful).collect();
    columns.join(", ")
}

/// A table's columns, and the fields in its JSON.
fn contents(conn: &Connection, table: &str) -> Result<String> {
    let mut said = told(&columns(conn, table)?);
    let fields = fields(conn, table)?;
    for document in DOCUMENTS {
        let names: Vec<&str> = (fields.iter())
            .filter(|f| f.document == *document)
            .map(|f| f.name.as_str())
            .collect();
        if !names.is_empty() {
            said.push_str(&format!("; in `{document}`: {}", names.join(", ")));
        }
    }
    Ok(said)
}

/// Resolves a table name (accepting `"records"` as alias for `"arc_records"`).
pub fn resolve_queryable_table(name: &str) -> Option<&'static str> {
    let trimmed = name.trim();
    if trimmed == "records" {
        return Some("arc_records");
    }
    QUERYABLE_TABLES.iter().copied().find(|&t| t == trimmed)
}

/// Runs a bounded, strictly read-only SQL query (`SELECT`, `WITH ... SELECT`, or allowlisted
/// `PRAGMA`) against `db_path` using `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`.
pub fn query_readonly_sql(
    db_path: &Path,
    sql: &str,
    opts: QueryOptions,
) -> Result<ReadOnlyQueryResult> {
    let validated = validate_readonly_sql(sql)?;
    let conn = open_readonly_connection(db_path)?;
    execute_by_name(&conn, &validated, &[], opts, false)
}

/// Runs a structured, parameterized read-only table lookup against `db_path`.
pub fn query_readonly_table(
    db_path: &Path,
    table_name: &str,
    filter: &TableLookupFilter,
    opts: QueryOptions,
) -> Result<ReadOnlyQueryResult> {
    let Some(table) = resolve_queryable_table(table_name) else {
        return Err(ArcError::Invalid {
            what: "table",
            detail: format!(
                "no such table: {table_name}. The tables are {}",
                *TABLES_IN_WORDS
            ),
        });
    };
    let conn = open_readonly_connection(db_path)?;
    let mut clauses: Vec<String> = Vec::new();
    let mut bind: Vec<Sql> = Vec::new();

    for (name, value) in [
        ("id", &filter.id),
        ("lane", &filter.lane),
        ("kind", &filter.kind),
        ("day", &filter.day),
        ("status", &filter.status),
    ] {
        if let Some(value) = value.as_deref().filter(|v| !v.is_empty()) {
            bind.push(Sql::Text(value.to_string()));
            clauses.push(format!("{name} = ?{}", bind.len()));
        }
    }

    let order_by = match table {
        "flight_events" => "day DESC, seq DESC",
        "evolution_trace_lines" => "case_id ASC, seq ASC",
        "inbound_journal" | "daemon_events" => "seq DESC",
        "turn_attempts" => "last_started_ms DESC, inbound_key ASC",
        "side_effect_journal" => "attempted_at_ms DESC, idempotency_key ASC",
        "jobs" => "start_time_ns DESC, job_id ASC",
        "approvals" => "expires_at_ms ASC, id ASC",
        "obligations" => "lane ASC, id ASC",
        "arc_records" => "kind ASC, id ASC",
        "notice_dedup" | "notice_backoff" => "channel ASC",
        "notice_rate" => "channel ASC",
        "counters" | "control_flags" | "migration_receipts" => "name ASC",
        _ => "id ASC",
    };

    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let fetch_limit = opts.max_rows.clamp(1, MAX_QUERY_ROWS_CAP).saturating_add(1);
    bind.push(Sql::Integer(to_i64(fetch_limit as u64, "limit")?));
    let limit_idx = bind.len();
    bind.push(Sql::Integer(to_i64(filter.offset as u64, "offset")?));
    let offset_idx = bind.len();
    let sql = format!(
        "SELECT * FROM {table}{where_sql} ORDER BY {order_by} LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
    );
    execute_by_name(&conn, &sql, &bind, opts, true)
}

/// Returns database file size, WAL size, and live row counts for `db_path` without creating it.
pub fn inspect_db_stats(db_path: &Path) -> Result<DbStats> {
    let exists = db_path.is_file();
    let size_bytes = file_size_or_zero(db_path);
    let wal_bytes = file_size_or_zero(&sidecar_path(db_path, "-wal"));
    let mut tables = BTreeMap::new();
    if exists {
        let conn = open_readonly_connection(db_path)?;
        for &table in QUERYABLE_TABLES {
            if let Ok(count) =
                conn.query_row(&format!("SELECT COUNT(*) FROM {}", shown(table)), [], |r| {
                    r.get::<_, i64>(0)
                })
            {
                tables.insert(table.to_string(), u64::try_from(count).unwrap_or(0));
            }
        }
    }
    Ok(DbStats {
        path: db_path.display().to_string(),
        exists,
        size_bytes,
        wal_bytes,
        tables,
    })
}

impl ArcStore {
    /// Runs a bounded, strictly read-only SQL query over this store's SQLite file.
    pub fn query_readonly(&self, sql: &str, opts: QueryOptions) -> Result<ReadOnlyQueryResult> {
        query_readonly_sql(self.path(), sql, opts)
    }

    /// Runs a bounded, parameterized read-only table lookup over this store's SQLite file.
    pub fn query_table_readonly(
        &self,
        table: &str,
        filter: &TableLookupFilter,
        opts: QueryOptions,
    ) -> Result<ReadOnlyQueryResult> {
        query_readonly_table(self.path(), table, filter, opts)
    }

    /// Returns on-disk byte sizes and row counts for every table in `ouro.db`.
    pub fn db_stats(&self) -> Result<DbStats> {
        inspect_db_stats(self.path())
    }

    /// Prunes `flight_events` older than `retain_days` (UTC) and optionally caps total remaining
    /// rows to `max_rows` (keeping the newest `(day, seq)` rows), then runs `VACUUM` and WAL
    /// checkpoint truncation to reclaim disk space.
    pub fn compact_flight_events(
        &self,
        retain_days: u32,
        max_rows: Option<u64>,
    ) -> Result<CompactReceipt> {
        self.compact_flight_events_at(SystemClock.now_ms(), retain_days, max_rows)
    }

    /// Deterministic clock variant of [`Self::compact_flight_events`].
    pub fn compact_flight_events_at(
        &self,
        now_ms: u64,
        retain_days: u32,
        max_rows: Option<u64>,
    ) -> Result<CompactReceipt> {
        let cutoff_ms = now_ms.saturating_sub(u64::from(retain_days).saturating_mul(86_400_000));
        let cutoff_day = day_from_ms(cutoff_ms);
        let mut guard = self.lock_conn();
        let before_bytes = database_footprint(self.path())?.0;

        let (before_rows, after_rows, deleted_by_age, deleted_by_cap) = {
            let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let before: i64 =
                tx.query_row("SELECT COUNT(*) FROM flight_events", [], |r| r.get(0))?;
            let before_rows = u64::try_from(before).unwrap_or(0);

            let deleted_by_age = tx.execute(
                "DELETE FROM flight_events WHERE day < ?1",
                params![&cutoff_day],
            )? as u64;

            let deleted_by_cap = if let Some(cap) = max_rows {
                let remaining: i64 =
                    tx.query_row("SELECT COUNT(*) FROM flight_events", [], |r| r.get(0))?;
                let remaining_u64 = u64::try_from(remaining).unwrap_or(0);
                if remaining_u64 > cap {
                    let excess = to_i64(remaining_u64 - cap, "max_rows excess")?;
                    tx.execute(
                        "DELETE FROM flight_events WHERE rowid IN (\
                            SELECT rowid FROM flight_events ORDER BY day ASC, seq ASC LIMIT ?1\
                        )",
                        params![excess],
                    )? as u64
                } else {
                    0
                }
            } else {
                0
            };

            let after: i64 =
                tx.query_row("SELECT COUNT(*) FROM flight_events", [], |r| r.get(0))?;
            let after_rows = u64::try_from(after).unwrap_or(0);
            tx.commit()?;
            (before_rows, after_rows, deleted_by_age, deleted_by_cap)
        };

        let committed = |e: rusqlite::Error| ArcError::Invalid {
            what: "db compact",
            detail: format!(
                "{} flight events already removed; space reclamation failed: {e}",
                before_rows - after_rows
            ),
        };
        let reusable_bytes_before_vacuum = guard
            .query_row(
                "SELECT page_size*freelist_count FROM pragma_page_size,pragma_freelist_count",
                [],
                |r| r.get(0),
            )
            .map_err(committed)?;
        guard.execute_batch("VACUUM;").map_err(committed)?;
        let checkpoint_busy = guard
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .map_err(committed)?;
        drop(guard);
        let after_bytes = database_footprint(self.path())
            .map_err(|e| ArcError::Invalid {
                what: "db compact",
                detail: format!(
                    "{} flight events removed; final measurement failed: {e}",
                    before_rows - after_rows
                ),
            })?
            .0;

        Ok(CompactReceipt {
            before_rows,
            after_rows,
            deleted_by_age,
            deleted_by_cap,
            deleted_total: deleted_by_age.saturating_add(deleted_by_cap),
            cutoff_day,
            before_bytes,
            after_bytes,
            vacuumed: true,
            checkpoint_busy,
            reusable_bytes_before_vacuum,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::store::SQLITE_BUSY_TIMEOUT;

    #[test]
    fn readonly_connection_configures_sqlite_busy_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ouro.db");
        let _store = ArcStore::open(&db).unwrap();
        let conn = open_readonly_connection(&db).unwrap();
        let timeout_ms: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        let query_only: i64 = conn
            .pragma_query_value(None, "query_only", |r| r.get(0))
            .unwrap();
        assert_eq!(
            timeout_ms,
            i64::try_from(SQLITE_BUSY_TIMEOUT.as_millis()).unwrap()
        );
        assert_eq!(query_only, 1);
    }

    #[test]
    fn every_other_name_reads_in_its_table() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ouro.db");
        let _store = ArcStore::open(&db).unwrap();
        let conn = open_readonly_connection(&db).unwrap();
        for (table, names, ..) in OTHER_NAMES {
            let columns = columns(&conn, table).unwrap();
            let without_ms = names.iter().filter_map(|name| name.strip_suffix("_ms"));
            for name in names.iter().copied().chain(without_ms) {
                assert!(
                    !columns.contains(&name.to_string()),
                    "{table}.{name} is a column"
                );
                let read = query_readonly_sql(
                    &db,
                    &format!("SELECT {name} FROM {table}"),
                    QueryOptions::default(),
                );
                let read = read.unwrap_or_else(|e| panic!("{table}.{name}: {e}"));
                assert!(read.read_as.contains_key(&format!("{table}.{name}")));
            }
        }
    }
}
