"""Puts back the opener from before 86979b3b5a."""
p = "crates/ouro-arc/src/store.rs"
s = open(p).read()
a = s.index("        retry_on_busy(&mut conn, &mut wait, &mut report, |conn, phase| {\n            configure_with(")
b = s.index("        conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;\n        Ok(Self::connected", a)
s = s[:a] + '''        let _ = &mut report;
        conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        conn.pragma_update(None, "synchronous", synchronous)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let deadline = Instant::now() + SQLITE_BUSY_TIMEOUT;
        old_retry(&mut conn, deadline, |conn| {
            let current: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            if !current.eq_ignore_ascii_case("wal") {
                let _: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
            }
            Ok(())
        })?;
        old_retry(&mut conn, deadline, |conn| {
            schema::migrate_with_timing(conn, &mut OpenPhase::Connect, timing.as_deref_mut())
        })?;
''' + s[b:]
s = s.replace("impl ArcStore {\n    /// Opens (creating", '''fn old_retry<T>(
    conn: &mut Connection,
    deadline: Instant,
    mut op: impl FnMut(&mut Connection) -> Result<T>,
) -> Result<T> {
    let mut backoff = OPEN_RETRY_INITIAL_BACKOFF;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        conn.busy_timeout(remaining.max(Duration::from_millis(1)))?;
        match op(conn) {
            Ok(value) => return Ok(value),
            Err(err) if err.is_busy() => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(err);
                }
                std::thread::sleep(backoff.min(deadline.saturating_duration_since(now)));
                backoff = (backoff * 2).min(OPEN_RETRY_MAX_BACKOFF);
            }
            Err(err) => return Err(err),
        }
    }
}

impl ArcStore {
    /// Opens (creating''', 1)
open(p, "w").write(s)
