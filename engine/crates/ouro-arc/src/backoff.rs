//! Persistent notice backoff ladder and durable control flags.
//!
//! A repeating condition (say, a provider outage) notifies the owner once, then at widening
//! intervals; when a later notice goes out it carries how many were held back, and that count
//! restarts from zero. State lives in SQLite so a restart does not replay the same notice.

use crate::error::{ArcError, Result};
use crate::pause;
use crate::store::{ArcStore, Tx};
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

pub(crate) fn set_flag(tx: &Tx<'_>, name: &str, value: bool, now_ms: u64) -> Result<()> {
    tx.conn().execute(
        "INSERT INTO control_flags (name, value, changed_at_ms) VALUES (?1, ?2, ?3) \
         ON CONFLICT(name) DO UPDATE SET value = excluded.value, \
         changed_at_ms = excluded.changed_at_ms",
        params![name, i64::from(value), to_i64(now_ms, "now_ms")?],
    )?;
    Ok(())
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
        self.transaction(|tx| set_flag(tx, name, value, now_ms))
    }

    /// Sets each of `flags`, or none of them.
    pub fn set_flags(&self, flags: &[(&str, bool)], now_ms: u64) -> Result<()> {
        self.transaction(|tx| {
            (flags.iter()).try_for_each(|(name, value)| set_flag(tx, name, *value, now_ms))
        })
    }

    /// An in-flight request must not replace a choice saved since it was sent. On a tie
    /// keep the saved choice. The immediate transaction excludes even another process's write.
    /// A pause or resume saved beside the database counts as saved.
    pub fn set_flag_if_newer(&self, name: &str, value: bool, requested_at_ms: u64) -> Result<bool> {
        self.transaction(|tx| {
            let superseded: bool = tx.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM control_flags WHERE name = ?1 AND changed_at_ms >= ?2)",
                params![name, to_i64(requested_at_ms, "requested_at_ms")?],
                |row| row.get(0),
            )?;
            let superseded = superseded
                || (name == pause::PAUSED
                    && pause::read(self.path()).is_some_and(|c| {
                        c.at_ms > requested_at_ms
                            || (c.at_ms == requested_at_ms && c.paused != value)
                    }));
            if !superseded {
                set_flag(tx, name, value, requested_at_ms)?;
            }
            Ok(!superseded)
        })
    }

    /// The names of the flags that are set and begin with `prefix`.
    pub fn flags_with(&self, prefix: &str) -> Result<Vec<String>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT name FROM control_flags WHERE value = 1 \
                 AND substr(name, 1, length(?1)) = ?1 ORDER BY name",
            )?;
            let names = stmt.query_map(params![prefix], |r| r.get(0))?;
            Ok(names.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn flag(&self, name: &str) -> Result<bool> {
        let saved: Option<(bool, i64)> = self.read_transaction(|tx| {
            Ok(tx
                .conn()
                .query_row(
                    "SELECT value = 1, changed_at_ms FROM control_flags WHERE name = ?1",
                    params![name],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?)
        })?;
        if name == pause::PAUSED
            && let Some(choice) = pause::read(self.path())
            && saved.is_none_or(|(_, at)| i128::from(choice.at_ms) > i128::from(at))
        {
            return Ok(choice.paused);
        }
        Ok(saved.is_some_and(|(value, _)| value))
    }
}

/// Exact approval card identity atomically paired write-once with a journaled side-effect
/// payload so a legacy or pre-existing payload row can never have a later checkpoint's
/// identity attached to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideEffectApprovalIdentity {
    pub checkpoint_id: String,
    pub digest: String,
}

/// Write-once classification of a journaled side-effect payload row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideEffectPayloadKind {
    /// Atomically paired write-once with an approval card `(checkpoint_id, digest)`.
    Approval(SideEffectApprovalIdentity),
    /// Conclusively written as a non-approval outbound payload.
    NonApproval,
    /// Legacy or unclassified row lacking an explicit `payload_kind` marker: fails closed
    /// for replay deferral while never confirming delivery of any pending approval card.
    LegacyUnknown,
}

/// A journaled side-effect payload together with its atomically paired write-once kind
/// (approval identity, conclusive non-approval, or legacy unknown).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSideEffectPayload {
    pub payload: serde_json::Value,
    pub kind: SideEffectPayloadKind,
}

impl StoredSideEffectPayload {
    /// Returns the atomically paired approval identity if and only if this row was written as
    /// an approval card with both `checkpoint_id` and `digest`.
    pub fn approval(&self) -> Option<&SideEffectApprovalIdentity> {
        match &self.kind {
            SideEffectPayloadKind::Approval(ident) => Some(ident),
            SideEffectPayloadKind::NonApproval | SideEffectPayloadKind::LegacyUnknown => None,
        }
    }
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn validate_approval_identity(approval: Option<(&str, &str)>) -> Result<()> {
    if let Some((cp, dig)) = approval
        && (cp.is_empty() || dig.is_empty())
    {
        return Err(ArcError::Invalid {
            what: "side_effect_payloads approval identity",
            detail: "checkpoint_id and digest must be non-empty".into(),
        });
    }
    Ok(())
}

pub(crate) fn payload_kind_matches(
    kind: &SideEffectPayloadKind,
    incoming: Option<(&str, &str)>,
) -> bool {
    match (kind, incoming) {
        (SideEffectPayloadKind::Approval(bound), Some((cp, dig))) => {
            !cp.is_empty()
                && !dig.is_empty()
                && bound.checkpoint_id == cp
                && ct_eq_str(&bound.digest, dig)
        }
        (SideEffectPayloadKind::NonApproval, None) => true,
        _ => false,
    }
}

pub(crate) fn insert_side_effect_payload_with_approval(
    tx: &Tx<'_>,
    key: &str,
    payload: &serde_json::Value,
    approval: Option<(&str, &str)>,
) -> Result<bool> {
    let body = serde_json::to_string(payload)?;
    let (checkpoint_id, digest, kind) = match approval {
        Some((cp, dig)) => (Some(cp), Some(dig), "approval"),
        None => (None, None, "non_approval"),
    };
    let n = tx.conn().execute(
        "INSERT INTO side_effect_payloads \
         (idempotency_key, payload, approval_checkpoint_id, approval_digest, payload_kind) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(idempotency_key) DO NOTHING",
        params![key, body, checkpoint_id, digest, kind],
    )?;
    Ok(n == 1)
}

pub(crate) fn load_side_effect_payload_with_approval(
    tx: &Tx<'_>,
    key: &str,
) -> Result<Option<StoredSideEffectPayload>> {
    struct RawRow {
        payload: String,
        checkpoint_id: Option<String>,
        digest: Option<String>,
        kind: Option<String>,
    }
    let row: Option<RawRow> = tx
        .conn()
        .query_row(
            "SELECT payload, approval_checkpoint_id, approval_digest, payload_kind \
             FROM side_effect_payloads WHERE idempotency_key = ?1",
            params![key],
            |r| {
                Ok(RawRow {
                    payload: r.get(0)?,
                    checkpoint_id: r.get(1)?,
                    digest: r.get(2)?,
                    kind: r.get(3)?,
                })
            },
        )
        .optional()?;
    row.map(|r| {
        let payload = serde_json::from_str(&r.payload)?;
        let kind = match (r.checkpoint_id, r.digest, r.kind.as_deref()) {
            (Some(checkpoint_id), Some(digest), Some("approval") | None)
                if !checkpoint_id.is_empty() && !digest.is_empty() =>
            {
                SideEffectPayloadKind::Approval(SideEffectApprovalIdentity {
                    checkpoint_id,
                    digest,
                })
            }
            (None, None, Some("non_approval")) => SideEffectPayloadKind::NonApproval,
            _ => SideEffectPayloadKind::LegacyUnknown,
        };
        Ok(StoredSideEffectPayload { payload, kind })
    })
    .transpose()
}

impl ArcStore {
    /// Keeps the exact payload of a journaled side effect for same-key retry after a crash
    /// without assigning a `payload_kind` (unclassified / legacy shape).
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

    /// Atomically persists `(payload, approval_checkpoint_id, approval_digest, payload_kind)`
    /// write-once under `key` in a single `INSERT ... ON CONFLICT DO NOTHING` statement.
    ///
    /// - `approval = Some((cp, dig))` marks the row as `approval` with `(cp, dig)`.
    /// - `approval = None` marks the row as conclusively `non_approval`.
    /// - If a row for `key` already exists (including a legacy row with `NULL` columns), its
    ///   payload, kind, and approval identity remain strictly immutable and `Ok(false)` is returned.
    pub fn save_side_effect_payload_with_approval(
        &self,
        key: &str,
        payload: &serde_json::Value,
        approval: Option<(&str, &str)>,
    ) -> Result<bool> {
        self.transaction(|tx| insert_side_effect_payload_with_approval(tx, key, payload, approval))
    }

    pub fn side_effect_payload(&self, key: &str) -> Result<Option<serde_json::Value>> {
        let raw: Option<String> = self.read_transaction(|tx| {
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

    /// The payloads whose key starts with `prefix` and that hold `value` at `path`, by key.
    pub fn side_effect_payloads_with(
        &self,
        prefix: &str,
        path: &str,
        value: &str,
    ) -> Result<Vec<serde_json::Value>> {
        let raw: Vec<String> = self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT payload FROM side_effect_payloads \
                 WHERE idempotency_key >= ?1 AND idempotency_key < ?1 || char(1114111) \
                 AND json_extract(payload, ?2) = ?3 ORDER BY idempotency_key",
            )?;
            let rows = stmt.query_map(params![prefix, path, value], |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })?;
        raw.iter()
            .map(|s| serde_json::from_str(s).map_err(Into::into))
            .collect()
    }

    /// Reads both the stored payload and its atomically paired write-once classification
    /// (`Approval`, `NonApproval`, or `LegacyUnknown`) from `side_effect_payloads` in one lookup.
    pub fn side_effect_payload_with_approval(
        &self,
        key: &str,
    ) -> Result<Option<StoredSideEffectPayload>> {
        self.read_transaction(|tx| load_side_effect_payload_with_approval(tx, key))
    }
}
