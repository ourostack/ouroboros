//! Persistent notice backoff ladder and durable control flags.
//!
//! A repeating condition (say, a provider outage) notifies the owner once, then at widening
//! intervals; when a later notice goes out it carries how many were held back, and that count
//! restarts from zero. State lives in SQLite so a restart does not replay the same notice.

use crate::error::Result;
use crate::store::ArcStore;
use crate::util::{from_i64, to_i64};
use rusqlite::{OptionalExtension, params};

/// Waits between notices for one `(channel, dedupe_key)`, widening per step; the last step
/// repeats. The default ladder is 5 minutes, 15 minutes, 1 hour, 6 hours.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackoffPolicy {
    pub ladder_ms: Vec<u64>,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        const MIN: u64 = 60_000;
        Self {
            ladder_ms: vec![5 * MIN, 15 * MIN, 60 * MIN, 360 * MIN],
        }
    }
}

impl BackoffPolicy {
    fn wait_for(&self, level: u64) -> u64 {
        let idx = usize::try_from(level).unwrap_or(usize::MAX);
        self.ladder_ms
            .get(idx)
            .or_else(|| self.ladder_ms.last())
            .copied()
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackoffDecision {
    /// Send now; `summarized` earlier notices were held back since the last one.
    Send { summarized: u64 },
    /// Hold back until `next_allowed_ms`.
    Suppressed { next_allowed_ms: u64 },
}

impl ArcStore {
    pub fn admit_backoff_notice(
        &self,
        channel: &str,
        dedupe_key: &str,
        now_ms: u64,
        policy: &BackoffPolicy,
    ) -> Result<BackoffDecision> {
        let now = to_i64(now_ms, "now_ms")?;
        self.transaction(|tx| {
            let c = tx.conn();
            let row: Option<(i64, i64, i64)> = c
                .query_row(
                    "SELECT level, next_allowed_ms, suppressed_count FROM notice_backoff \
                     WHERE channel = ?1 AND dedupe_key = ?2",
                    params![channel, dedupe_key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (level, summarized) = match row {
                Some((_, next, _)) if now < next => {
                    c.execute(
                        "UPDATE notice_backoff SET suppressed_count = suppressed_count + 1 \
                         WHERE channel = ?1 AND dedupe_key = ?2",
                        params![channel, dedupe_key],
                    )?;
                    return Ok(BackoffDecision::Suppressed {
                        next_allowed_ms: from_i64(next, "notice_backoff", dedupe_key, "next")?,
                    });
                }
                Some((level, _, held)) => (level.saturating_add(1), held),
                None => (0, 0),
            };
            let wait = to_i64(policy.wait_for(u64::try_from(level).unwrap_or(0)), "wait")?;
            c.execute(
                "INSERT INTO notice_backoff (channel, dedupe_key, level, next_allowed_ms, \
                 suppressed_count) VALUES (?1, ?2, ?3, ?4, 0) \
                 ON CONFLICT(channel, dedupe_key) DO UPDATE SET level = excluded.level, \
                 next_allowed_ms = excluded.next_allowed_ms, suppressed_count = 0",
                params![channel, dedupe_key, level, now.saturating_add(wait)],
            )?;
            Ok(BackoffDecision::Send {
                summarized: from_i64(summarized, "notice_backoff", dedupe_key, "suppressed")?,
            })
        })
    }

    /// The condition cleared: the next occurrence starts the ladder over.
    pub fn clear_backoff(&self, channel: &str, dedupe_key: &str) -> Result<bool> {
        self.transaction(|tx| {
            let n = tx.conn().execute(
                "DELETE FROM notice_backoff WHERE channel = ?1 AND dedupe_key = ?2",
                params![channel, dedupe_key],
            )?;
            Ok(n > 0)
        })
    }

    pub fn set_flag(&self, name: &str, value: bool, now_ms: u64) -> Result<()> {
        let now = to_i64(now_ms, "now_ms")?;
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO control_flags (name, value, changed_at_ms) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(name) DO UPDATE SET value = excluded.value, \
                 changed_at_ms = excluded.changed_at_ms",
                params![name, i64::from(value), now],
            )?;
            Ok(())
        })
    }

    pub fn flag(&self, name: &str) -> Result<bool> {
        self.transaction(|tx| {
            let v: Option<i64> = tx
                .conn()
                .query_row(
                    "SELECT value FROM control_flags WHERE name = ?1",
                    params![name],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(v == Some(1))
        })
    }
}

impl ArcStore {
    /// Keeps the exact payload of a journaled side effect for same-key retry after a crash.
    pub fn save_side_effect_payload(&self, key: &str, payload: &serde_json::Value) -> Result<()> {
        let body = serde_json::to_string(payload)?;
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES (?1, ?2) \
                 ON CONFLICT(idempotency_key) DO NOTHING",
                params![key, body],
            )?;
            Ok(())
        })
    }

    pub fn side_effect_payload(&self, key: &str) -> Result<Option<serde_json::Value>> {
        let raw: Option<String> = self.transaction(|tx| {
            Ok(tx
                .conn()
                .query_row(
                    "SELECT payload FROM side_effect_payloads WHERE idempotency_key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()?)
        })?;
        raw.map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }
}
