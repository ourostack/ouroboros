//! Digest-bound approval ledger, outbound notice dedup/rate limit state, and counts-only counters.

use crate::error::{ArcError, Result};
use crate::store::ArcStore;
use crate::util::{from_i64, to_i64};
use ouro_core::policy::{ApprovalCheckpoint, ApprovalError, ApprovalStore, StoredApproval};
use rusqlite::{OptionalExtension, params};

fn store_err(e: ArcError) -> ApprovalError {
    ApprovalError::Store(e.to_string())
}

/// The approval ledger: one row per suspended turn; `remove` is what makes a nonce single-use,
/// and `compare_and_swap` enforces atomic single-winner stage transitions across SQLite
/// connections.
impl ApprovalStore for ArcStore {
    fn put(&self, c: &ApprovalCheckpoint) -> std::result::Result<(), ApprovalError> {
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO approvals (id, session_id, expires_at_ms, body, generation) \
                 VALUES (?1, ?2, ?3, ?4, 1) \
                 ON CONFLICT(id) DO UPDATE SET session_id = excluded.session_id, \
                 expires_at_ms = excluded.expires_at_ms, body = excluded.body, \
                 generation = approvals.generation + 1",
                params![
                    c.id,
                    c.session_id,
                    to_i64(c.expires_at_ms, "expires_at_ms")?,
                    serde_json::to_string(c)?
                ],
            )?;
            Ok(())
        })
        .map_err(store_err)
    }

    fn get(&self, id: &str) -> std::result::Result<Option<ApprovalCheckpoint>, ApprovalError> {
        self.get_approval_with_generation(id)
            .map(|opt| opt.map(|s| s.checkpoint))
            .map_err(store_err)
    }

    fn get_with_generation(
        &self,
        id: &str,
    ) -> std::result::Result<Option<StoredApproval>, ApprovalError> {
        self.get_approval_with_generation(id).map_err(store_err)
    }

    fn compare_and_swap(
        &self,
        expected_generation: u64,
        updated: &ApprovalCheckpoint,
    ) -> std::result::Result<bool, ApprovalError> {
        self.compare_and_swap_approval(expected_generation, updated)
            .map_err(store_err)
    }

    fn remove_if_generation(
        &self,
        id: &str,
        expected_generation: u64,
    ) -> std::result::Result<bool, ApprovalError> {
        self.remove_approval_if_generation(id, expected_generation)
            .map_err(store_err)
    }

    fn list_session(
        &self,
        session_id: &str,
    ) -> std::result::Result<Vec<ApprovalCheckpoint>, ApprovalError> {
        self.list_session_approvals(session_id).map_err(store_err)
    }

    fn remove(&self, id: &str) -> std::result::Result<(), ApprovalError> {
        self.transaction(|tx| {
            tx.conn()
                .execute("DELETE FROM approvals WHERE id = ?1", params![id])?;
            Ok(())
        })
        .map_err(store_err)
    }
}

impl ArcStore {
    /// Reads an approval checkpoint together with its monotonic generation.
    pub fn get_approval_with_generation(&self, id: &str) -> Result<Option<StoredApproval>> {
        self.transaction(|tx| {
            let row: Option<(String, i64)> = tx
                .conn()
                .query_row(
                    "SELECT body, generation FROM approvals WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            row.map(|(body, generation)| {
                let checkpoint = serde_json::from_str(&body).map_err(|e| ArcError::CorruptRow {
                    table: "approvals".into(),
                    id: id.into(),
                    detail: e.to_string(),
                })?;
                let generation = from_i64(generation, "approvals", id, "generation")?;
                Ok(StoredApproval {
                    checkpoint,
                    generation,
                })
            })
            .transpose()
        })
    }

    /// Atomically updates an approval checkpoint inside an `IMMEDIATE` transaction iff its
    /// stored generation matches `expected_generation`, advancing `generation` by 1.
    pub fn compare_and_swap_approval(
        &self,
        expected_generation: u64,
        updated: &ApprovalCheckpoint,
    ) -> Result<bool> {
        self.transaction(|tx| {
            let n = tx.conn().execute(
                "UPDATE approvals SET session_id = ?1, expires_at_ms = ?2, body = ?3, \
                 generation = generation + 1 WHERE id = ?4 AND generation = ?5",
                params![
                    updated.session_id,
                    to_i64(updated.expires_at_ms, "expires_at_ms")?,
                    serde_json::to_string(updated)?,
                    updated.id,
                    to_i64(expected_generation, "generation")?,
                ],
            )?;
            Ok(n == 1)
        })
    }

    /// Atomically deletes an approval checkpoint iff its stored generation matches
    /// `expected_generation`.
    pub fn remove_approval_if_generation(
        &self,
        id: &str,
        expected_generation: u64,
    ) -> Result<bool> {
        self.transaction(|tx| {
            let n = tx.conn().execute(
                "DELETE FROM approvals WHERE id = ?1 AND generation = ?2",
                params![id, to_i64(expected_generation, "generation")?],
            )?;
            Ok(n == 1)
        })
    }

    /// Lists all approval checkpoints for `session_id`, ordered by expiry then id.
    pub fn list_session_approvals(&self, session_id: &str) -> Result<Vec<ApprovalCheckpoint>> {
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT id, body FROM approvals WHERE session_id = ?1 \
                 ORDER BY expires_at_ms ASC, id ASC",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut out = Vec::with_capacity(rows.len());
            for (id, body) in rows {
                let cp = serde_json::from_str(&body).map_err(|e| ArcError::CorruptRow {
                    table: "approvals".into(),
                    id,
                    detail: e.to_string(),
                })?;
                out.push(cp);
            }
            Ok(out)
        })
    }

    /// Lists pending approval checkpoints, ordered by expiry then id.
    /// When `now_ms` is `Some`, expired checkpoints are excluded.
    pub fn list_approvals(&self, now_ms: Option<u64>) -> Result<Vec<ApprovalCheckpoint>> {
        let cutoff = now_ms.map(|ms| to_i64(ms, "now_ms")).transpose()?;
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT id, body FROM approvals WHERE (?1 IS NULL OR expires_at_ms > ?1) \
                 ORDER BY expires_at_ms ASC, id ASC",
            )?;
            let rows = stmt
                .query_map(params![cutoff], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut out = Vec::with_capacity(rows.len());
            for (id, body) in rows {
                let cp = serde_json::from_str(&body).map_err(|e| ArcError::CorruptRow {
                    table: "approvals".into(),
                    id,
                    detail: e.to_string(),
                })?;
                out.push(cp);
            }
            Ok(out)
        })
    }

    /// Drops expired approvals; returns how many.
    pub fn purge_expired_approvals(&self, now_ms: u64) -> Result<u64> {
        self.transaction(|tx| {
            let n = tx.conn().execute(
                "DELETE FROM approvals WHERE expires_at_ms <= ?1",
                params![to_i64(now_ms, "now_ms")?],
            )?;
            Ok(n as u64)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticePolicy {
    /// Identical content on a channel inside this window is suppressed.
    pub dedup_window_ms: u64,
    /// Fixed rate-limit window per channel.
    pub rate_window_ms: u64,
    /// Notices allowed per channel per rate window.
    pub rate_limit: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeDecision {
    Send,
    Duplicate,
    RateLimited,
}

fn age_ms(now: i64, then: i64) -> u64 {
    u64::try_from(now.saturating_sub(then)).unwrap_or(0)
}

impl ArcStore {
    /// Atomically decides whether a notice may go out and records the decision's state.
    /// Duplicates do not consume rate budget; rate-limited notices are not remembered as sent.
    pub fn admit_notice(
        &self,
        channel: &str,
        content_key: &str,
        now_ms: u64,
        policy: &NoticePolicy,
    ) -> Result<NoticeDecision> {
        let now = to_i64(now_ms, "now_ms")?;
        self.transaction(|tx| {
            let c = tx.conn();
            let last: Option<i64> = c
                .query_row(
                    "SELECT last_sent_ms FROM notice_dedup WHERE channel = ?1 AND content_key = ?2",
                    params![channel, content_key],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(last) = last
                && age_ms(now, last) < policy.dedup_window_ms
            {
                c.execute(
                    "UPDATE notice_dedup SET suppressed_count = suppressed_count + 1 \
                     WHERE channel = ?1 AND content_key = ?2",
                    params![channel, content_key],
                )?;
                return Ok(NoticeDecision::Duplicate);
            }
            let window: Option<(i64, i64)> = c
                .query_row(
                    "SELECT window_start_ms, sent_count FROM notice_rate WHERE channel = ?1",
                    params![channel],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match window {
                Some((start, count)) if age_ms(now, start) < policy.rate_window_ms => {
                    if count >= i64::from(policy.rate_limit) {
                        return Ok(NoticeDecision::RateLimited);
                    }
                    c.execute(
                        "UPDATE notice_rate SET sent_count = sent_count + 1 WHERE channel = ?1",
                        params![channel],
                    )?;
                }
                _ => {
                    c.execute(
                        "INSERT INTO notice_rate (channel, window_start_ms, sent_count) \
                         VALUES (?1, ?2, 1) ON CONFLICT(channel) DO UPDATE SET \
                         window_start_ms = excluded.window_start_ms, sent_count = 1",
                        params![channel, now],
                    )?;
                }
            }
            c.execute(
                "INSERT INTO notice_dedup (channel, content_key, last_sent_ms, suppressed_count) \
                 VALUES (?1, ?2, ?3, 0) ON CONFLICT(channel, content_key) DO UPDATE SET \
                 last_sent_ms = excluded.last_sent_ms",
                params![channel, content_key, now],
            )?;
            Ok(NoticeDecision::Send)
        })
    }

    /// How many identical notices were suppressed for this key.
    pub fn suppressed_count(&self, channel: &str, content_key: &str) -> Result<u64> {
        self.transaction(|tx| {
            let n: Option<i64> = tx
                .conn()
                .query_row(
                    "SELECT suppressed_count FROM notice_dedup WHERE channel = ?1 AND content_key = ?2",
                    params![channel, content_key],
                    |r| r.get(0),
                )
                .optional()?;
            from_i64(n.unwrap_or(0), "notice_dedup", content_key, "suppressed_count")
        })
    }

    /// Forgets dedup entries last sent before `before_ms`.
    pub fn prune_notice_dedup(&self, before_ms: u64) -> Result<u64> {
        self.transaction(|tx| {
            let n = tx.conn().execute(
                "DELETE FROM notice_dedup WHERE last_sent_ms < ?1",
                params![to_i64(before_ms, "before_ms")?],
            )?;
            Ok(n as u64)
        })
    }

    /// Counts-only telemetry. Names are short identifiers, never content.
    pub fn incr_counter(&self, name: &str, by: u64) -> Result<u64> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        {
            return Err(ArcError::Invalid {
                what: "counter name",
                detail: format!("`{name}` must be a non-empty identifier ([A-Za-z0-9_.:-])"),
            });
        }
        let by = to_i64(by, "counter increment")?;
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO counters (name, value) VALUES (?1, ?2) \
                 ON CONFLICT(name) DO UPDATE SET \
                 value = MIN(counters.value + ?2, 9223372036854775807)",
                params![name, by],
            )?;
            let v: i64 = tx.conn().query_row(
                "SELECT value FROM counters WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )?;
            from_i64(v, "counters", name, "value")
        })
    }

    pub fn counter(&self, name: &str) -> Result<u64> {
        self.transaction(|tx| {
            let v: Option<i64> = tx
                .conn()
                .query_row(
                    "SELECT value FROM counters WHERE name = ?1",
                    params![name],
                    |r| r.get(0),
                )
                .optional()?;
            from_i64(v.unwrap_or(0), "counters", name, "value")
        })
    }

    pub fn counters(&self) -> Result<Vec<(String, u64)>> {
        self.transaction(|tx| {
            let mut stmt = tx
                .conn()
                .prepare("SELECT name, value FROM counters ORDER BY name")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut out = Vec::with_capacity(rows.len());
            for (name, v) in rows {
                let v = from_i64(v, "counters", &name, "value")?;
                out.push((name, v));
            }
            Ok(out)
        })
    }
}
