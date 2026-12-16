//! Safe read-only SQLite queries (`arc_query`), database introspection stats, and
//! `flight_events` retention compaction + `VACUUM`.

use crate::error::{ArcError, Result};
use crate::store::ArcStore;
use crate::util::{day_from_ms, to_i64};
use ouro_core::{Clock, SystemClock};
use rusqlite::config::DbConfig;
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params, params_from_iter};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_QUERY_MAX_ROWS: usize = 100;
pub const MAX_QUERY_ROWS_CAP: usize = 500;
pub const DEFAULT_QUERY_MAX_BYTES: usize = 65_536;
pub const MAX_QUERY_BYTES_CAP: usize = 131_072;

const MAX_SINGLE_CELL_CHARS: usize = 16_384;

/// Allowlisted tables exposed by structured lookup and stats.
pub const QUERYABLE_TABLES: &[&str] = &[
    "obligations",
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
    "flight_events",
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

/// Bounds enforced on read-only queries against `ouro.db`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryOptions {
    pub max_rows: usize,
    pub max_bytes: usize,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            max_rows: DEFAULT_QUERY_MAX_ROWS,
            max_bytes: DEFAULT_QUERY_MAX_BYTES,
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
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn file_size_or_zero(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn db_total_disk_bytes(db_path: &Path) -> u64 {
    file_size_or_zero(db_path)
        + file_size_or_zero(&sidecar_path(db_path, "-wal"))
        + file_size_or_zero(&sidecar_path(db_path, "-shm"))
}

/// Opens a dedicated SQLite connection strictly locked to read-only queries.
fn open_readonly_connection(db_path: &Path) -> Result<Connection> {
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

fn sql_cell_to_json(val: ValueRef<'_>, parse_json_col: bool) -> Value {
    match val {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(bytes) => {
            let s = String::from_utf8_lossy(bytes);
            if parse_json_col && let Ok(parsed) = serde_json::from_str::<Value>(&s) {
                return parsed;
            }
            if s.chars().count() > MAX_SINGLE_CELL_CHARS {
                let mut clipped: String = s.chars().take(MAX_SINGLE_CELL_CHARS).collect();
                clipped.push_str("...[truncated]");
                Value::String(clipped)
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
    let columns: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
    let col_count = columns.len();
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
        for (idx, col) in columns.iter().enumerate() {
            let val = row.get_ref(idx)?;
            let should_parse =
                parse_json_cols && matches!(col.as_str(), "body" | "payload" | "receipt");
            obj.insert(col.clone(), sql_cell_to_json(val, should_parse));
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
    Ok(ReadOnlyQueryResult {
        columns,
        rows: out_rows,
        row_count,
        truncated,
        truncation_reason,
    })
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
    execute_readonly_stmt(&conn, &validated, Vec::new(), opts, false)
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
                "unknown table `{table_name}`; queryable tables: {}",
                QUERYABLE_TABLES.join(", ")
            ),
        });
    };
    let conn = open_readonly_connection(db_path)?;
    let mut clauses: Vec<String> = Vec::new();
    let mut bind: Vec<Sql> = Vec::new();

    if let Some(id) = filter.id.as_deref().filter(|s| !s.is_empty()) {
        let col = match table {
            "jobs" => Some("job_id"),
            "inbound_journal" | "side_effect_journal" => Some("idempotency_key"),
            "turn_attempts" => Some("inbound_key"),
            "evolution_trace_lines" => Some("case_id"),
            "counters" | "control_flags" | "migration_receipts" => Some("name"),
            "flight_events" | "notice_dedup" | "notice_rate" | "notice_backoff" => None,
            _ => Some("id"),
        };
        let Some(col) = col else {
            return Err(ArcError::Invalid {
                what: "id",
                detail: format!("table `{table}` does not support an `id` filter"),
            });
        };
        bind.push(Sql::Text(id.to_string()));
        clauses.push(format!("{col} = ?{}", bind.len()));
    }
    if let Some(lane) = filter.lane.as_deref().filter(|s| !s.is_empty()) {
        if table != "obligations" {
            return Err(ArcError::Invalid {
                what: "lane",
                detail: format!("`lane` filter is only valid on `obligations`, not `{table}`"),
            });
        }
        bind.push(Sql::Text(lane.to_string()));
        clauses.push(format!("lane = ?{}", bind.len()));
    }
    if let Some(kind) = filter.kind.as_deref().filter(|s| !s.is_empty()) {
        if table != "arc_records" {
            return Err(ArcError::Invalid {
                what: "kind",
                detail: format!(
                    "`kind` filter is only valid on `arc_records` (`records`), not `{table}`"
                ),
            });
        }
        bind.push(Sql::Text(kind.to_string()));
        clauses.push(format!("kind = ?{}", bind.len()));
    }
    if let Some(day) = filter.day.as_deref().filter(|s| !s.is_empty()) {
        if table != "flight_events" {
            return Err(ArcError::Invalid {
                what: "day",
                detail: format!("`day` filter is only valid on `flight_events`, not `{table}`"),
            });
        }
        bind.push(Sql::Text(day.to_string()));
        clauses.push(format!("day = ?{}", bind.len()));
    }
    if let Some(status) = filter.status.as_deref().filter(|s| !s.is_empty()) {
        if !matches!(table, "jobs" | "turn_attempts" | "side_effect_journal") {
            return Err(ArcError::Invalid {
                what: "status",
                detail: format!(
                    "`status` filter is only valid on `jobs`, `turn_attempts`, or `side_effect_journal`, not `{table}`"
                ),
            });
        }
        bind.push(Sql::Text(status.to_string()));
        clauses.push(format!("status = ?{}", bind.len()));
    }

    let order_by = match table {
        "flight_events" => "day DESC, seq DESC",
        "evolution_trace_lines" => "case_id ASC, seq ASC",
        "inbound_journal" => "seq DESC",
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
    execute_readonly_stmt(&conn, &sql, bind, opts, true)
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
            if let Ok(count) = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                r.get::<_, i64>(0)
            }) {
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
        let before_bytes = db_total_disk_bytes(self.path());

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

        guard.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
        drop(guard);
        let after_bytes = db_total_disk_bytes(self.path());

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
}
