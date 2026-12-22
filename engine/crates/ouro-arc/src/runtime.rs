//! Digest-bound approval ledger, outbound notice dedup/rate limit state, and counts-only counters.

use crate::error::{ArcError, Result};
use crate::places::{Kept, Places, SharedHistory};
use crate::store::ArcStore;
use crate::util::{from_i64, to_i64};
use ouro_core::Message;
use ouro_core::policy::{
    ApprovalCheckpoint, ApprovalDisposition, ApprovalError, ApprovalStore, StoredApproval,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::collections::HashMap;

/// Key prefix in `side_effect_payloads` for authoritative shared approval dispositions keyed by
/// `checkpoint_id` (machine-local runtime state, never exported into git).
const APPROVAL_DISPOSITION_PREFIX: &str = "approval_disposition:";

/// Key prefix in `runtime_blobs` for fenced session history JSON snapshots keyed by `session_id`
/// (machine-local runtime state, never exported into git).
const SESSION_HISTORY_BLOB_PREFIX: &str = "session_history:";

fn approval_disposition_key(checkpoint_id: &str) -> String {
    format!("{APPROVAL_DISPOSITION_PREFIX}{checkpoint_id}")
}

fn history_places_key(session_id: &str) -> String {
    format!("history_places:{session_id}")
}

/// A history and its places as stored; `None` when there is none, or one that isn't messages.
/// One saved by a build that keeps no places gets them here, the same ones each time.
fn read_kept_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
) -> std::result::Result<Option<Kept>, String> {
    let row: Option<(String, i64, Option<String>)> = tx
        .query_row(
            "SELECT h.body, h.generation, p.body FROM runtime_blobs h \
             LEFT JOIN runtime_blobs p ON p.key = ?2 \
             WHERE h.key = ?1 AND h.authoritative = 1",
            params![
                session_history_blob_key(session_id),
                history_places_key(session_id)
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((body, generation, places)) = row else {
        return Ok(None);
    };
    let Ok(messages) = serde_json::from_str::<Vec<Message>>(&body) else {
        return Ok(None);
    };
    let generation = u64::try_from(generation).map_err(|e| e.to_string())?;
    let places = places.and_then(|p| serde_json::from_str::<Places>(&p).ok());
    Ok(Some(match places {
        Some(places) if places.generation == generation => Kept { messages, places },
        known => known.unwrap_or_default().catch_up(&messages, generation),
    }))
}

/// Stores a history with its places and returns its JSON.
fn put_kept_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    kept: &Kept,
) -> std::result::Result<String, String> {
    let json = serde_json::to_string(&kept.messages).map_err(|e| e.to_string())?;
    let places = serde_json::to_string(&kept.places).map_err(|e| e.to_string())?;
    let generation = kept.places.generation;
    put_blob_in_tx(tx, &session_history_blob_key(session_id), &json, generation)?;
    put_blob_in_tx(tx, &history_places_key(session_id), &places, generation)?;
    Ok(json)
}

fn put_blob_in_tx(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    body: &str,
    generation: u64,
) -> std::result::Result<(), String> {
    let generation = to_i64(generation, "generation").map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT INTO runtime_blobs (key, body, generation, authoritative) VALUES (?1, ?2, ?3, 1) \
         ON CONFLICT(key) DO UPDATE SET body = excluded.body, generation = excluded.generation",
        params![key, body, generation],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn session_history_blob_key(session_id: &str) -> String {
    format!("{SESSION_HISTORY_BLOB_PREFIX}{session_id}")
}

/// A session history JSON row stored in SQLite `runtime_blobs`, carrying its monotonic
/// generation and whether it is authoritative (`true` for v7+ commits and reconciled rows;
/// `false` for pre-v7 legacy rows requiring one-time ordered reconciliation against disk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSessionHistory {
    pub body: String,
    pub generation: u64,
    pub authoritative: bool,
}

/// Outcome of an ownership-fenced, expected-generation CAS session history commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FencedHistoryCommit {
    /// Both the approval ownership fence and expected-generation CAS matched; SQLite committed
    /// first and advanced history to `generation`.
    Committed { generation: u64 },
    /// At least one fenced checkpoint was retired or taken over by another claimant; zero bytes
    /// were written to SQLite or disk.
    OwnershipLost,
    /// Authoritative session history generation advanced concurrently past `expected_generation`;
    /// zero bytes were written to SQLite or disk.
    StaleGeneration,
}

/// Outcome of an expected-generation CAS proactive outbound history commit gated on the absence
/// of any active approval checkpoint for the target session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundHistoryCommit {
    /// Zero active approval checkpoints existed for the session and expected-generation CAS
    /// matched; SQLite committed first and advanced history to `generation`.
    Committed { generation: u64 },
    /// At least one unresolved approval checkpoint (`Pending`, `Executing`, or `Executed`) exists
    /// for the session; the transaction rolled back without modifying SQLite so pending outbound
    /// records remain deferred until the approval retires.
    DeferredActiveApproval,
    /// Authoritative session history generation advanced concurrently past `expected_generation`;
    /// zero bytes were written to SQLite.
    StaleGeneration,
}

enum HistoryCasOutcome {
    Committed(u64),
    Stale,
}

fn apply_session_history_cas_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    blob_key: &str,
    history_json: &str,
    expected_generation: u64,
) -> std::result::Result<HistoryCasOutcome, String> {
    let existing: Option<(i64, i64)> = tx
        .query_row(
            "SELECT generation, authoritative FROM runtime_blobs WHERE key = ?1",
            params![blob_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let current = match existing {
        Some((_, 0)) => {
            return Err(format!(
                "session history for `{session_id}` is an unreconciled legacy snapshot; \
                 reconcile before writing"
            ));
        }
        Some((generation, 1)) => u64::try_from(generation)
            .map_err(|_| format!("invalid runtime_blobs generation {generation}"))?,
        Some((_, flag)) => {
            return Err(format!(
                "invalid runtime_blobs authoritative flag {flag} for `{session_id}`"
            ));
        }
        None => 0,
    };
    if current >= i64::MAX as u64 - 2 {
        return Err("session history generation overflow".to_string());
    }
    let kept = if current == 0 {
        Some(Kept::default())
    } else {
        read_kept_in_tx(tx, session_id)?
    };
    let new = serde_json::from_str::<Vec<Message>>(history_json).ok();
    let (Some(kept), Some(new)) = (kept, new) else {
        // A history that isn't messages is kept as it is and has no places.
        if expected_generation != current {
            return Ok(HistoryCasOutcome::Stale);
        }
        put_blob_in_tx(tx, blob_key, history_json, current + 1)?;
        return Ok(HistoryCasOutcome::Committed(current + 1));
    };
    // Since the writer looked, others may only have joined in what another copy said.
    if expected_generation > current || expected_generation < kept.places.saved {
        return Ok(HistoryCasOutcome::Stale);
    }
    let kept = kept.places.save(&kept.messages, &new, expected_generation);
    put_kept_in_tx(tx, session_id, &kept)?;
    Ok(HistoryCasOutcome::Committed(kept.places.saved))
}

fn has_history_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
) -> std::result::Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM runtime_blobs WHERE key = ?1)",
        params![session_history_blob_key(session_id)],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

fn asking_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
) -> std::result::Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM approvals WHERE session_id = ?1)",
        params![session_id],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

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

    fn compare_and_swap_many(
        &self,
        updates: &[(u64, &ApprovalCheckpoint)],
    ) -> std::result::Result<bool, ApprovalError> {
        self.compare_and_swap_approvals_atomic(updates)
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

    fn record_disposition(
        &self,
        checkpoint_id: &str,
        disposition: ApprovalDisposition,
    ) -> std::result::Result<(), ApprovalError> {
        self.record_approval_disposition(checkpoint_id, disposition)
            .map_err(store_err)
    }

    fn disposition(
        &self,
        checkpoint_id: &str,
    ) -> std::result::Result<Option<ApprovalDisposition>, ApprovalError> {
        self.approval_disposition(checkpoint_id).map_err(store_err)
    }

    fn retire_with_disposition(
        &self,
        id: &str,
        disposition: ApprovalDisposition,
    ) -> std::result::Result<(), ApprovalError> {
        self.retire_approval_with_disposition(id, disposition)
            .map_err(store_err)
    }

    fn retire_if_generation_with_disposition(
        &self,
        id: &str,
        expected_generation: u64,
        disposition: ApprovalDisposition,
    ) -> std::result::Result<bool, ApprovalError> {
        self.retire_approval_if_generation_with_disposition(id, expected_generation, disposition)
            .map_err(store_err)
    }

    fn retire_many_with_dispositions(
        &self,
        entries: &[(&str, u64, ApprovalDisposition)],
    ) -> std::result::Result<bool, ApprovalError> {
        self.retire_approval_checkpoints_atomic(entries)
            .map_err(store_err)
    }

    fn retire_and_update_atomic(
        &self,
        retirements: &[(&str, u64, ApprovalDisposition)],
        updates: &[(u64, &ApprovalCheckpoint)],
    ) -> std::result::Result<bool, ApprovalError> {
        self.retire_and_update_approvals_atomic(retirements, updates)
            .map_err(store_err)
    }
}

impl ArcStore {
    /// Persists the authoritative final [`ApprovalDisposition`] for `checkpoint_id` into shared
    /// machine-local runtime storage (`approval_disposition:<checkpoint_id>`). Write-once: the
    /// first recorded disposition stands.
    pub fn record_approval_disposition(
        &self,
        checkpoint_id: &str,
        disposition: ApprovalDisposition,
    ) -> Result<()> {
        let payload = serde_json::json!({ "disposition": disposition });
        self.save_side_effect_payload(&approval_disposition_key(checkpoint_id), &payload)
    }

    /// Reads the authoritative final [`ApprovalDisposition`] for `checkpoint_id` from shared
    /// machine-local runtime storage (`approval_disposition:<checkpoint_id>`).
    pub fn approval_disposition(&self, checkpoint_id: &str) -> Result<Option<ApprovalDisposition>> {
        let Some(raw) = self.side_effect_payload(&approval_disposition_key(checkpoint_id))? else {
            return Ok(None);
        };
        let Some(val) = raw.get("disposition").cloned() else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_value(val)?))
    }

    /// Reads both the stored [`ApprovalCheckpoint`] and the authoritative shared
    /// [`ApprovalDisposition`] for `id` inside a single SQLite WAL read-snapshot transaction so
    /// a concurrent atomic [`Self::retire_approval_with_disposition`] can never be torn into
    /// `(None, None)`.
    pub fn get_approval_checkpoint_and_disposition(
        &self,
        id: &str,
    ) -> Result<(Option<ApprovalCheckpoint>, Option<ApprovalDisposition>)> {
        if self.consume_snapshot_read_failure() {
            return Err(ArcError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("simulated transient approval snapshot read failure".into()),
            )));
        }
        let disp_key = approval_disposition_key(id);
        self.read_transaction(|tx| {
            let body: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT body FROM approvals WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            let checkpoint = body
                .map(|raw| {
                    serde_json::from_str::<ApprovalCheckpoint>(&raw).map_err(|e| {
                        ArcError::CorruptRow {
                            table: "approvals".into(),
                            id: id.into(),
                            detail: e.to_string(),
                        }
                    })
                })
                .transpose()?;
            let disp_raw: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT payload FROM side_effect_payloads WHERE idempotency_key = ?1",
                    params![disp_key],
                    |r| r.get(0),
                )
                .optional()?;
            let disposition = disp_raw
                .map(|raw| -> Result<Option<ApprovalDisposition>> {
                    let v: serde_json::Value = serde_json::from_str(&raw)?;
                    let Some(val) = v.get("disposition").cloned() else {
                        return Ok(None);
                    };
                    Ok(Some(serde_json::from_value(val)?))
                })
                .transpose()?
                .flatten();
            Ok((checkpoint, disposition))
        })
    }

    /// Atomically persists `disposition` for `id` and deletes the approval checkpoint in a single
    /// `IMMEDIATE` SQLite transaction so no crash window exists between recording the shared
    /// disposition and retiring the checkpoint.
    pub fn retire_approval_with_disposition(
        &self,
        id: &str,
        disposition: ApprovalDisposition,
    ) -> Result<()> {
        if id.is_empty() {
            return Err(ArcError::Invalid {
                what: "approval checkpoint id",
                detail: "checkpoint id must not be empty".into(),
            });
        }
        let key = approval_disposition_key(id);
        let body = serde_json::to_string(&serde_json::json!({ "disposition": disposition }))?;
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES (?1, ?2) \
                 ON CONFLICT(idempotency_key) DO NOTHING",
                params![key, body],
            )?;
            tx.conn()
                .execute("DELETE FROM approvals WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    /// Atomically deletes every listed approval checkpoint iff EVERY checkpoint's stored
    /// generation matches its `expected_generation`, and persists all `(checkpoint_id,
    /// disposition)` records inside ONE single SQLite `IMMEDIATE` transaction. If ANY
    /// checkpoint is missing or has a different generation (`rows_affected != 1`), rolls back
    /// the ENTIRE transaction (writing zero dispositions and deleting zero checkpoints) and
    /// returns `Ok(false)`.
    pub fn retire_approval_checkpoints_atomic(
        &self,
        entries: &[(&str, u64, ApprovalDisposition)],
    ) -> Result<bool> {
        self.retire_and_update_approvals_atomic(entries, &[])
    }

    /// Atomically retires EVERY checkpoint in `retirements` (deleting each iff its stored
    /// generation matches `expected_generation` and recording its write-once disposition) AND
    /// updates EVERY checkpoint in `updates` (swapping each iff its stored generation matches
    /// `expected_generation`, advancing its generation by 1) inside ONE single SQLite
    /// `IMMEDIATE` transaction.
    ///
    /// If ANY ID is duplicated (within either slice or across both), missing, or has a
    /// generation mismatch (`rows_affected != 1`), rolls back the ENTIRE transaction (zero
    /// deletions, zero dispositions, zero updates) and returns `Ok(false)`.
    pub fn retire_and_update_approvals_atomic(
        &self,
        retirements: &[(&str, u64, ApprovalDisposition)],
        updates: &[(u64, &ApprovalCheckpoint)],
    ) -> Result<bool> {
        if retirements.is_empty() && updates.is_empty() {
            return Ok(true);
        }
        let mut seen = std::collections::HashSet::with_capacity(retirements.len() + updates.len());
        let mut prepared_retirements = Vec::with_capacity(retirements.len());
        for &(id, expected_generation, disposition) in retirements {
            if id.is_empty() {
                return Err(ArcError::Invalid {
                    what: "approval checkpoint id",
                    detail: "checkpoint id must not be empty".into(),
                });
            }
            if !seen.insert(id) {
                return Ok(false);
            }
            let gen_i64 = to_i64(expected_generation, "generation")?;
            let key = approval_disposition_key(id);
            let body = serde_json::to_string(&serde_json::json!({ "disposition": disposition }))?;
            prepared_retirements.push((id, gen_i64, key, body));
        }
        let mut prepared_updates = Vec::with_capacity(updates.len());
        for &(expected_generation, updated) in updates {
            if updated.id.is_empty() {
                return Err(ArcError::Invalid {
                    what: "approval checkpoint id",
                    detail: "checkpoint id must not be empty".into(),
                });
            }
            if !seen.insert(updated.id.as_str()) {
                return Ok(false);
            }
            prepared_updates.push((
                updated.session_id.as_str(),
                to_i64(updated.expires_at_ms, "expires_at_ms")?,
                serde_json::to_string(updated)?,
                updated.id.as_str(),
                to_i64(expected_generation, "generation")?,
            ));
        }
        let mut guard = self.lock_conn();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (id, expected_gen, key, body) in &prepared_retirements {
            let deleted = tx.execute(
                "DELETE FROM approvals WHERE id = ?1 AND generation = ?2",
                params![id, expected_gen],
            )?;
            if deleted != 1 {
                tx.rollback()?;
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES (?1, ?2) \
                 ON CONFLICT(idempotency_key) DO NOTHING",
                params![key, body],
            )?;
        }
        for (session_id, expires_at_ms, body, id, expected_gen) in &prepared_updates {
            let changed = tx.execute(
                "UPDATE approvals SET session_id = ?1, expires_at_ms = ?2, body = ?3, \
                 generation = generation + 1 WHERE id = ?4 AND generation = ?5",
                params![session_id, expires_at_ms, body, id, expected_gen],
            )?;
            if changed != 1 {
                tx.rollback()?;
                return Ok(false);
            }
        }
        tx.commit()?;
        Ok(true)
    }

    /// Compare and replace one habit's machine-local body reading in a single transaction.
    /// The callback only handles measurements already collected outside the write lock.
    pub fn observe_body<T, R>(&self, session: &str, compare: impl FnOnce(&mut T) -> R) -> Result<R>
    where
        T: Default + serde::Serialize + serde::de::DeserializeOwned,
    {
        let key = format!("inner.body:{session}");
        self.transaction(|tx| {
            let body: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT body FROM runtime_blobs WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()?;
            let mut reading: T = body
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            let result = compare(&mut reading);
            tx.conn().execute(
                "INSERT INTO runtime_blobs (key, body) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET body = excluded.body, generation = generation + 1",
                params![key, serde_json::to_string(&reading)?],
            )?;
            Ok(result)
        })
    }

    /// Reads the latest authoritative (`authoritative = 1`) session history JSON blob persisted
    /// in SQLite (`runtime_blobs`) for `session_id`, if any. Returns `Ok(None)` when no row
    /// exists or when only an unreconciled legacy (`authoritative = 0`) row exists.
    pub fn session_history_blob(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self
            .session_history_blob_with_generation(session_id)?
            .filter(|row| row.authoritative)
            .map(|row| row.body))
    }

    /// Reads the stored session history JSON blob together with its monotonic SQLite generation
    /// and `authoritative` flag from `runtime_blobs` for `session_id`, if any.
    pub fn session_history_blob_with_generation(
        &self,
        session_id: &str,
    ) -> Result<Option<StoredSessionHistory>> {
        let key = session_history_blob_key(session_id);
        self.read_transaction(|tx| {
            let row: Option<(String, i64, i64)> = tx
                .conn()
                .query_row(
                    "SELECT body, generation, authoritative FROM runtime_blobs WHERE key = ?1",
                    params![key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            row.map(|(body, generation, authoritative)| {
                let generation = from_i64(generation, "runtime_blobs", &key, "generation")?;
                if generation == 0 {
                    return Err(ArcError::CorruptRow {
                        table: "runtime_blobs".into(),
                        id: key.clone(),
                        detail: "generation must be >= 1".into(),
                    });
                }
                let authoritative = match authoritative {
                    0 => false,
                    1 => true,
                    other => {
                        return Err(ArcError::CorruptRow {
                            table: "runtime_blobs".into(),
                            id: key.clone(),
                            detail: format!("invalid authoritative flag {other}"),
                        });
                    }
                };
                Ok(StoredSessionHistory {
                    body,
                    generation,
                    authoritative,
                })
            })
            .transpose()
        })
    }

    /// The generation of a history's last save here, 0 with none. Unlike the history's own, it
    /// stands still while only news from other copies arrives.
    pub fn session_history_last_save(&self, session_id: &str) -> std::result::Result<u64, String> {
        let mut guard = self.lock_conn();
        let tx = guard.transaction().map_err(|e| e.to_string())?;
        let saved: Option<i64> = tx
            .query_row(
                "SELECT CASE WHEN p.generation = h.generation THEN p.body ->> '$.saved' \
                 ELSE h.generation END FROM runtime_blobs h \
                 LEFT JOIN runtime_blobs p ON p.key = ?2 \
                 WHERE h.key = ?1 AND h.authoritative = 1",
                params![
                    session_history_blob_key(session_id),
                    history_places_key(session_id)
                ],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        u64::try_from(saved.unwrap_or(0)).map_err(|e| e.to_string())
    }

    /// Each session's history as [`Self::histories_unlike`] compares it, by session id.
    pub fn history_digests(&self) -> std::result::Result<HashMap<String, String>, String> {
        let mut out = HashMap::new();
        for (session, digest, held) in self.history_sessions()? {
            if let Some(digest) = digest.as_ref().filter(|_| !held) {
                out.insert(session, digest.clone());
                continue;
            }
            // One at a time, so a turn's save never waits for all of them.
            let mut guard = self.lock_conn();
            let tx = guard
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            let Some(mut kept) = read_kept_in_tx(&tx, &session)? else {
                continue;
            };
            // What waited for an approval joins the history once that is over.
            let over = held && !asking_in_tx(&tx, &session)?;
            let places = kept.places.clone();
            if let Some(whole) = over.then(|| places.unheld(&kept.messages)).flatten() {
                kept = whole;
            }
            if over || digest.is_none() {
                put_kept_in_tx(&tx, &session, &kept)?;
                tx.commit().map_err(|e| e.to_string())?;
            }
            out.insert(session, kept.places.digest);
        }
        Ok(out)
    }

    /// The histories that differ from those another copy has, by the digests it sent.
    pub fn histories_unlike(
        &self,
        theirs: &HashMap<String, String>,
    ) -> std::result::Result<Vec<SharedHistory>, String> {
        let mut out = Vec::new();
        for (session, digest, _) in self.history_sessions()? {
            let same = |mine: &String| theirs.get(&session) == Some(mine);
            if digest.as_ref().is_some_and(same) {
                continue;
            }
            let mut guard = self.lock_conn();
            let tx = guard.transaction().map_err(|e| e.to_string())?;
            if let Some(kept) = read_kept_in_tx(&tx, &session)?
                && !same(&kept.places.digest)
            {
                out.push(kept.places.share(&session, &kept.messages));
            }
        }
        Ok(out)
    }

    /// Joins what another copy has of a conversation into the history here, and returns the
    /// new history when that changed it. Unlike a save, it takes nothing from a writer at work:
    /// that one's next save keeps both. With an approval open, what belongs after the call that
    /// waits for it is kept back until that is over.
    pub fn join_history(
        &self,
        theirs: &SharedHistory,
    ) -> std::result::Result<Option<String>, String> {
        let session = theirs.session.as_str();
        if session.is_empty() {
            return Ok(None);
        }
        if !theirs.is_sound() {
            return Err("the other copy sent counts that no history reaches".into());
        }
        let mut guard = self.lock_conn();
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let kept = match read_kept_in_tx(&tx, session)? {
            Some(kept) => kept,
            // Not one to join anything into: an older build's, or not messages.
            None if has_history_in_tx(&tx, session)? => return Ok(None),
            None => Kept::default(),
        };
        let asking = asking_in_tx(&tx, session)?;
        let Some(joined) = kept.places.join(&kept.messages, theirs, asking) else {
            return Ok(None);
        };
        let json = put_kept_in_tx(&tx, session, &joined)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(Some(json))
    }

    /// Each session with a history, its digest when that is up to date, and whether something is
    /// held back from it.
    #[allow(clippy::type_complexity)]
    fn history_sessions(&self) -> std::result::Result<Vec<(String, Option<String>, bool)>, String> {
        self.read_transaction(|tx| {
            let mut found = tx.conn().prepare(
                "SELECT substr(h.key, length(?1) + 1), \
                 CASE WHEN p.generation = h.generation THEN p.body ->> '$.digest' END, \
                 coalesce(json_array_length(p.body, '$.held'), 0) > 0 \
                 FROM runtime_blobs h \
                 LEFT JOIN runtime_blobs p ON p.key = 'history_places:' || substr(h.key, length(?1) + 1) \
                 WHERE substr(h.key, 1, length(?1)) = ?1 AND h.authoritative = 1 ORDER BY h.key",
            )?;
            let rows = found.query_map(params![SESSION_HISTORY_BLOB_PREFIX], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
        .map_err(|e| e.to_string())
    }

    /// Persists authoritative session history JSON under `session_history:<session_id>` inside
    /// an `IMMEDIATE` SQLite transaction, over the generation the writer loaded or last saved:
    ///
    /// - `expected_generation` is 0 when there was no row.
    /// - A writer is stale once another writer here has saved since. One that only missed what
    ///   other copies of the agent said ([`Self::join_history`]) isn't: its save keeps that too,
    ///   and the stored generation may then be past the one returned.
    /// - Refuses writes against an unreconciled legacy (`authoritative = 0`) row with `Err(...)`
    ///   so no caller can bypass one-time reconciliation.
    /// - Returns `Ok(Some(new_gen))` on win, or `Ok(None)` on stale generation conflict while
    ///   writing ZERO bytes to SQLite.
    pub fn put_session_history_blob_cas(
        &self,
        session_id: &str,
        history_json: &str,
        expected_generation: u64,
    ) -> std::result::Result<Option<u64>, String> {
        if session_id.is_empty() {
            return Err("session_id must not be empty".to_string());
        }
        let blob_key = session_history_blob_key(session_id);
        let mut guard = self.lock_conn();
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        match apply_session_history_cas_in_tx(
            &tx,
            session_id,
            &blob_key,
            history_json,
            expected_generation,
        )? {
            HistoryCasOutcome::Committed(new_gen) => {
                tx.commit().map_err(|e| e.to_string())?;
                Ok(Some(new_gen))
            }
            HistoryCasOutcome::Stale => {
                let _ = tx.rollback();
                Ok(None)
            }
        }
    }

    /// Persists proactive outbound session history JSON under `session_history:<session_id>`
    /// inside ONE SQLite `IMMEDIATE` transaction iff:
    ///
    /// 1. ZERO unresolved approval checkpoints exist in `approvals` for `session_id` (checked
    ///    inside the SAME `IMMEDIATE` transaction under the exclusive write lock, serialized
    ///    against approval creation, stage transitions, fenced history commits, and retirement);
    /// 2. No other writer here has saved since `expected_generation`, as
    ///    [`Self::put_session_history_blob_cas`] has it.
    ///
    /// - If ANY unresolved approval checkpoint exists for `session_id`, rolls back immediately and
    ///   returns `Ok(OutboundHistoryCommit::DeferredActiveApproval)` while writing ZERO bytes.
    /// - If `expected_generation` is stale, rolls back immediately and returns
    ///   `Ok(OutboundHistoryCommit::StaleGeneration)` while writing ZERO bytes.
    /// - If SQLite holds an unreconciled legacy (`authoritative = 0`) row, returns `Err(...)`.
    pub fn put_session_history_blob_cas_if_no_active_approval(
        &self,
        session_id: &str,
        history_json: &str,
        expected_generation: u64,
    ) -> std::result::Result<OutboundHistoryCommit, String> {
        if session_id.is_empty() {
            return Err("session_id must not be empty".to_string());
        }
        let blob_key = session_history_blob_key(session_id);
        let mut guard = self.lock_conn();
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let active_approval: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM approvals WHERE session_id = ?1 LIMIT 1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if active_approval.is_some() {
            let _ = tx.rollback();
            return Ok(OutboundHistoryCommit::DeferredActiveApproval);
        }
        match apply_session_history_cas_in_tx(
            &tx,
            session_id,
            &blob_key,
            history_json,
            expected_generation,
        )? {
            HistoryCasOutcome::Committed(generation) => {
                tx.commit().map_err(|e| e.to_string())?;
                Ok(OutboundHistoryCommit::Committed { generation })
            }
            HistoryCasOutcome::Stale => {
                let _ = tx.rollback();
                Ok(OutboundHistoryCommit::StaleGeneration)
            }
        }
    }

    /// Atomically promotes an unreconciled pre-v7 legacy `session_history:<session_id>` row
    /// (`authoritative = 0`) at `expected_generation` to `authoritative = 1` with `history_json`
    /// inside an `IMMEDIATE` SQLite transaction, advancing its monotonic generation.
    ///
    /// Returns `Ok(Some(new_gen))` on win, or `Ok(None)` if another writer already reconciled or
    /// modified the row concurrently.
    pub fn reconcile_legacy_session_history_cas(
        &self,
        session_id: &str,
        history_json: &str,
        expected_generation: u64,
    ) -> std::result::Result<Option<u64>, String> {
        if session_id.is_empty() {
            return Err("session_id must not be empty".to_string());
        }
        if expected_generation == 0 {
            return Err("legacy reconciliation requires expected_generation >= 1".to_string());
        }
        let next_gen = expected_generation
            .checked_add(1)
            .ok_or_else(|| "session history generation overflow".to_string())?;
        let expected_i64 = to_i64(expected_generation, "generation").map_err(|e| e.to_string())?;
        let _ = to_i64(next_gen, "generation").map_err(|e| e.to_string())?;
        let blob_key = session_history_blob_key(session_id);
        let mut guard = self.lock_conn();
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let changed = tx
            .execute(
                "UPDATE runtime_blobs \
                 SET body = ?1, generation = generation + 1, authoritative = 1 \
                 WHERE key = ?2 AND generation = ?3 AND authoritative = 0",
                params![history_json, blob_key, expected_i64],
            )
            .map_err(|e| e.to_string())?;
        if changed != 1 {
            let _ = tx.rollback();
            return Ok(None);
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(Some(next_gen))
    }

    /// Removes the session history JSON blob for `session_id` from `runtime_blobs`, if present.
    pub fn delete_session_history_blob(&self, session_id: &str) -> Result<()> {
        let key = session_history_blob_key(session_id);
        self.transaction(|tx| {
            tx.conn()
                .execute("DELETE FROM runtime_blobs WHERE key = ?1", params![key])?;
            Ok(())
        })
    }

    /// Atomically verifies EVERY `(checkpoint_id, expected_claim_id)` entry in `fence` AND
    /// expected-generation CAS (`expected_generation`) inside a single SQLite `IMMEDIATE`
    /// transaction (serialized under the exact same exclusive write lock as `compare_and_swap` /
    /// `compare_and_swap_many` / checkpoint retirement / ordinary CAS saves), writes authoritative
    /// `history_json` under `session_history:<session_id>` in `runtime_blobs` (advancing its
    /// monotonic SQLite generation), and **commits SQLite FIRST**.
    ///
    /// - If ANY fence entry is missing/retired or no longer carries `expected_claim_id`, rolls
    ///   back immediately and returns `Ok(FencedHistoryCommit::OwnershipLost)` while writing ZERO
    ///   bytes to SQLite and NEVER invoking `write_mirror`.
    /// - If another writer here has saved since `expected_generation`, as
    ///   [`Self::put_session_history_blob_cas`] has it, rolls back immediately and returns
    ///   `Ok(FencedHistoryCommit::StaleGeneration)` while writing ZERO bytes and NEVER invoking
    ///   `write_mirror`.
    /// - If SQLite has an unreconciled legacy (`authoritative = 0`) row or fails/rolls back before
    ///   `COMMIT`, returns `Err(...)` and NEVER invokes `write_mirror`.
    /// - ONLY AFTER SQLite `COMMIT` succeeds is `write_mirror` invoked to update the best-effort
    ///   on-disk JSON mirror. Because SQLite is strictly authoritative, a mirror failure or crash
    ///   after `COMMIT` leaves SQLite holding the committed history.
    pub fn commit_history_if_owned<F>(
        &self,
        session_id: &str,
        history_json: &str,
        expected_generation: u64,
        fence: &[(&str, &str)],
        write_mirror: F,
    ) -> std::result::Result<FencedHistoryCommit, String>
    where
        F: FnOnce(&str) -> std::result::Result<(), String>,
    {
        if session_id.is_empty() {
            return Err("session_id must not be empty".to_string());
        }
        if fence.is_empty() {
            return Err("ownership fence must not be empty".to_string());
        }
        let new_gen = {
            let mut guard = self.lock_conn();
            let tx = guard
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            for &(checkpoint_id, expected_claim_id) in fence {
                if checkpoint_id.is_empty() || expected_claim_id.is_empty() {
                    let _ = tx.rollback();
                    return Ok(FencedHistoryCommit::OwnershipLost);
                }
                let body: Option<String> = tx
                    .query_row(
                        "SELECT body FROM approvals WHERE id = ?1",
                        params![checkpoint_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                let Some(raw) = body else {
                    let _ = tx.rollback();
                    return Ok(FencedHistoryCommit::OwnershipLost);
                };
                let cp: ApprovalCheckpoint =
                    serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                if cp.active_claim_id() != Some(expected_claim_id) {
                    let _ = tx.rollback();
                    return Ok(FencedHistoryCommit::OwnershipLost);
                }
            }
            let blob_key = session_history_blob_key(session_id);
            match apply_session_history_cas_in_tx(
                &tx,
                session_id,
                &blob_key,
                history_json,
                expected_generation,
            )? {
                HistoryCasOutcome::Committed(committed_gen) => {
                    tx.commit().map_err(|e| e.to_string())?;
                    committed_gen
                }
                HistoryCasOutcome::Stale => {
                    let _ = tx.rollback();
                    return Ok(FencedHistoryCommit::StaleGeneration);
                }
            }
        };
        write_mirror(history_json)?;
        Ok(FencedHistoryCommit::Committed {
            generation: new_gen,
        })
    }

    /// Atomically deletes `id` iff its stored generation equals `expected_generation`, and
    /// persists `disposition` in the same `IMMEDIATE` transaction iff the deletion won.
    pub fn retire_approval_if_generation_with_disposition(
        &self,
        id: &str,
        expected_generation: u64,
        disposition: ApprovalDisposition,
    ) -> Result<bool> {
        let key = approval_disposition_key(id);
        let body = serde_json::to_string(&serde_json::json!({ "disposition": disposition }))?;
        let gen_i64 = to_i64(expected_generation, "generation")?;
        self.transaction(|tx| {
            let n = tx.conn().execute(
                "DELETE FROM approvals WHERE id = ?1 AND generation = ?2",
                params![id, gen_i64],
            )?;
            if n == 1 {
                tx.conn().execute(
                    "INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES (?1, ?2) \
                     ON CONFLICT(idempotency_key) DO NOTHING",
                    params![key, body],
                )?;
                Ok(true)
            } else {
                Ok(false)
            }
        })
    }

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

    /// Atomically updates every listed approval checkpoint iff EVERY checkpoint exists and its
    /// stored generation matches its `expected_generation`, advancing every updated row's
    /// generation by 1 inside ONE single SQLite `IMMEDIATE` transaction. If ANY entry is
    /// duplicated, missing, or has a different generation (`rows_affected != 1`), rolls back
    /// the ENTIRE transaction (mutating zero rows) and returns `Ok(false)`.
    pub fn compare_and_swap_approvals_atomic(
        &self,
        updates: &[(u64, &ApprovalCheckpoint)],
    ) -> Result<bool> {
        if updates.is_empty() {
            return Ok(true);
        }
        let mut seen = std::collections::HashSet::with_capacity(updates.len());
        let mut prepared = Vec::with_capacity(updates.len());
        for &(expected_generation, updated) in updates {
            if updated.id.is_empty() {
                return Err(ArcError::Invalid {
                    what: "approval checkpoint id",
                    detail: "checkpoint id must not be empty".into(),
                });
            }
            if !seen.insert(updated.id.as_str()) {
                return Ok(false);
            }
            prepared.push((
                updated.session_id.as_str(),
                to_i64(updated.expires_at_ms, "expires_at_ms")?,
                serde_json::to_string(updated)?,
                updated.id.as_str(),
                to_i64(expected_generation, "generation")?,
            ));
        }
        let mut guard = self.lock_conn();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (session_id, expires_at_ms, body, id, expected_gen) in &prepared {
            let changed = tx.execute(
                "UPDATE approvals SET session_id = ?1, expires_at_ms = ?2, body = ?3, \
                 generation = generation + 1 WHERE id = ?4 AND generation = ?5",
                params![session_id, expires_at_ms, body, id, expected_gen],
            )?;
            if changed != 1 {
                tx.rollback()?;
                return Ok(false);
            }
        }
        tx.commit()?;
        Ok(true)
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
        self.counters_with_prefix("")
    }

    /// Counters whose names start with `prefix`, in name order.
    pub fn counters_with_prefix(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT name, value FROM counters WHERE substr(name, 1, length(?1)) = ?1 \
                 ORDER BY name",
            )?;
            let rows = stmt
                .query_map(params![prefix], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut out = Vec::with_capacity(rows.len());
            for (name, v) in rows {
                let v = from_i64(v, "counters", &name, "value")?;
                out.push((name, v));
            }
            Ok(out)
        })
    }

    /// Deletes counters that start with `prefix` and sort before `below`; returns how many.
    /// Day-bucketed counters (`<prefix>YYYY-MM-DD:...`) prune by age this way.
    pub fn prune_counters(&self, prefix: &str, below: &str) -> Result<u64> {
        self.transaction(|tx| {
            let n = tx.conn().execute(
                "DELETE FROM counters WHERE substr(name, 1, length(?1)) = ?1 AND name < ?2",
                params![prefix, below],
            )?;
            Ok(n as u64)
        })
    }
}
