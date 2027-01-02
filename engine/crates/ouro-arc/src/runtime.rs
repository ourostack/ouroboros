//! Digest-bound approval ledger, outbound notice dedup/rate limit state, and counts-only counters.

use crate::error::{ArcError, Result};
use crate::retention::{Custody, history_saved};
use crate::store::{ArcStore, KIND_MODEL_BLOCKS, SQLITE_BUSY_TIMEOUT, Tx};
use crate::util::{from_i64, to_i64};
use ouro_core::policy::{
    ApprovalCheckpoint, ApprovalDisposition, ApprovalError, ApprovalStore, StoredApproval,
};
use ouro_core::telemetry::{Level, TelemetryEvent};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;

/// Only the handle for this direct resume has this binding. Sense approvals instead
/// have a separate inbound decision, settled with its original by the sense host.
pub(crate) struct DirectApproval {
    checkpoint: String,
    key: String,
    notice: Option<crate::ScheduledTask>,
}

/// Key prefix in `side_effect_payloads` for authoritative shared approval dispositions keyed by
/// `checkpoint_id` (machine-local runtime state, never exported into git).
const APPROVAL_DISPOSITION_PREFIX: &str = "approval_disposition:";

/// Key prefix in `runtime_blobs` for fenced session history JSON snapshots keyed by `session_id`
/// (machine-local runtime state, never exported into git).
const SESSION_HISTORY_BLOB_PREFIX: &str = "session_history:";

const RUNTIME_VERSION: &str = "runtime_version_told";

fn approval_disposition_key(checkpoint_id: &str) -> String {
    format!("{APPROVAL_DISPOSITION_PREFIX}{checkpoint_id}")
}

/// Deletes approval `id` and says how it ended, inside the transaction `tx`.
pub(crate) fn retire_in(tx: &Tx<'_>, id: &str, disposition: ApprovalDisposition) -> Result<()> {
    let body = serde_json::to_string(&serde_json::json!({ "disposition": disposition }))?;
    tx.conn().execute(
        "INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES (?1, ?2) \
         ON CONFLICT(idempotency_key) DO NOTHING",
        params![approval_disposition_key(id), body],
    )?;
    tx.conn()
        .execute("DELETE FROM approvals WHERE id = ?1", params![id])?;
    Ok(())
}

fn session_history_blob_key(session_id: &str) -> String {
    format!("{SESSION_HISTORY_BLOB_PREFIX}{session_id}")
}

const CHAT_NOTE_PREFIX: &str = "chat-note:";

/// Makes the notes `turn` read unread again ([`ArcStore::take_chat_notes`]): put back before it
/// finished a step, it can be completed by another turn that never saw them.
pub(crate) fn unread_chat_notes(conn: &rusqlite::Connection, turn: &str) -> Result<()> {
    conn.execute(
        "UPDATE runtime_blobs SET body = json_remove(body, '$.read_by') \
         WHERE key >= ?1 AND key < ?1 || char(1114111) AND json_extract(body, '$.read_by') = ?2",
        params![CHAT_NOTE_PREFIX, turn],
    )?;
    Ok(())
}

/// A note waiting for the agent in a chat ([`ArcStore::leave_chat_note`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatNote {
    /// The message it is about.
    pub key: String,
    pub note: String,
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

/// How many messages a [`SessionHistoryTail`] holds.
/// 8: #4111 2027-01-01, a second look that says nothing leaves 3 after the last words; guess, not measured
const TAIL: i64 = 8;

/// A candidate preview. The reader must check the message ids against the refusal journal
/// before it can use either the count or the messages.
pub struct SessionHistoryTail {
    pub count: usize,
    /// The last messages, oldest first.
    pub last: Vec<ouro_core::Message>,
    pub ids: Vec<String>,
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

pub(crate) enum HistoryCasOutcome {
    /// The new generation, and what to save beside the database once it has committed.
    Committed(u64, Option<Custody>),
    Stale,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionHistoryWriteError {
    #[error("{0}")]
    Busy(ArcError),
    #[error("{0}")]
    Other(String),
}

impl From<ArcError> for SessionHistoryWriteError {
    fn from(error: ArcError) -> Self {
        if error.is_busy() {
            Self::Busy(error)
        } else {
            Self::Other(error.to_string())
        }
    }
}

impl From<rusqlite::Error> for SessionHistoryWriteError {
    fn from(error: rusqlite::Error) -> Self {
        ArcError::from(error).into()
    }
}

pub(crate) fn apply_session_history_cas_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    blob_key: &str,
    history_json: &str,
    expected_generation: u64,
) -> std::result::Result<HistoryCasOutcome, SessionHistoryWriteError> {
    let existing: Option<(i64, i64)> = tx
        .query_row(
            "SELECT generation, authoritative FROM runtime_blobs WHERE key = ?1",
            params![blob_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(ArcError::from)?;
    if let Some((gen_raw, auth_raw)) = existing {
        if auth_raw == 0 {
            return Err(SessionHistoryWriteError::Other(format!(
                "session history for `{session_id}` is an unreconciled legacy snapshot; \
                 reconcile before writing"
            )));
        }
        if auth_raw != 1 {
            return Err(SessionHistoryWriteError::Other(format!(
                "invalid runtime_blobs authoritative flag {auth_raw} for `{session_id}`"
            )));
        }
        let current_gen = u64::try_from(gen_raw).map_err(|_| {
            SessionHistoryWriteError::Other(format!("invalid runtime_blobs generation {gen_raw}"))
        })?;
        if expected_generation == 0 || expected_generation != current_gen {
            return Ok(HistoryCasOutcome::Stale);
        }
        let next_gen = expected_generation.checked_add(1).ok_or_else(|| {
            SessionHistoryWriteError::Other("session history generation overflow".to_string())
        })?;
        let expected_i64 = to_i64(expected_generation, "generation")
            .map_err(|e| SessionHistoryWriteError::Other(e.to_string()))?;
        let _ = to_i64(next_gen, "generation")
            .map_err(|e| SessionHistoryWriteError::Other(e.to_string()))?;
        let changed = tx
            .execute(
                "UPDATE runtime_blobs \
                 SET body = ?1, generation = generation + 1, authoritative = 1 \
                 WHERE key = ?2 AND generation = ?3 AND authoritative = 1",
                params![history_json, blob_key, expected_i64],
            )
            .map_err(ArcError::from)?;
        if changed != 1 {
            return Ok(HistoryCasOutcome::Stale);
        }
        let custody = history_saved(tx, session_id)?;
        return Ok(HistoryCasOutcome::Committed(next_gen, custody));
    }
    if expected_generation != 0 {
        return Ok(HistoryCasOutcome::Stale);
    }
    let inserted = tx
        .execute(
            "INSERT INTO runtime_blobs (key, body, generation, authoritative) \
             VALUES (?1, ?2, 1, 1) \
             ON CONFLICT(key) DO NOTHING",
            params![blob_key, history_json],
        )
        .map_err(ArcError::from)?;
    if inserted != 1 {
        return Ok(HistoryCasOutcome::Stale);
    }
    let custody = history_saved(tx, session_id)?;
    Ok(HistoryCasOutcome::Committed(1, custody))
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
            if crate::family_requests::review_is_over(tx, &c.session_id)? {
                return Err(ArcError::Invalid {
                    what: "approval",
                    detail: "another session settled this request or gave it a reason to wait, so \
                             the step isn't yours to take. End the turn."
                        .into(),
                });
            }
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

    fn retire_refused_if_generation(
        &self,
        id: &str,
        expected_generation: u64,
        disposition: ApprovalDisposition,
        reason: &str,
        notes: &ouro_core::SteerNotes,
        now_ms: u64,
    ) -> std::result::Result<bool, ApprovalError> {
        self.retire_approval_result(
            id,
            expected_generation,
            disposition,
            Some((reason, notes, now_ms)),
        )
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

    /// A refusal after the tool ran is independent of the tool's write-once disposition.
    pub fn retired_refusal(&self, id: &str) -> Result<Option<String>> {
        self.side_effect_payload(&format!("approval_refusal:{id}"))?
            .map(serde_json::from_value)
            .transpose()
            .map_err(ArcError::from)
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
        self.transaction(|tx| retire_in(tx, id, disposition))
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

    /// Leaves the agent a note about the message `key`, for its next turn in `chat`. A later one
    /// about the same message replaces it, read or not. It quotes what the agent wrote, so where
    /// the chat's agent asks for several people, only a turn for the same `asker` reads it.
    pub fn leave_chat_note(
        &self,
        chat: &str,
        asker: Option<&str>,
        key: &str,
        note: &str,
    ) -> Result<()> {
        let body = serde_json::json!({"chat": chat, "asker": asker, "note": note}).to_string();
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO runtime_blobs (key, body) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET body = excluded.body, generation = generation + 1",
                params![format!("{CHAT_NOTE_PREFIX}{key}"), body],
            )?;
            Ok(())
        })
    }

    /// Leaves the notes `turn` read for the next turn in their chat.
    pub fn give_back_chat_notes(&self, turn: &str) -> Result<()> {
        self.transaction(|tx| unread_chat_notes(tx.conn(), turn))
    }

    /// The notes `turn`, which answers `asker`, reads in `chat`, oldest first. A note goes once a turn that read it has
    /// completed, so one that stops first leaves it for the next. A turn run `again` gets only
    /// what it read before: it may go on from its saved steps and never see a newer note. One left
    /// before notes kept their asker is read as the chat's own.
    pub fn take_chat_notes(
        &self,
        chat: &str,
        asker: Option<&str>,
        turn: &str,
        again: bool,
    ) -> Result<Vec<ChatNote>> {
        const OF_CHAT: &str = "key >= ?1 AND key < ?1 || char(1114111) \
                               AND json_extract(body, '$.chat') = ?2";
        self.transaction(|tx| {
            tx.conn().execute(
                &format!(
                    "DELETE FROM runtime_blobs WHERE {OF_CHAT} \
                     AND json_extract(body, '$.read_by') IS NOT NULL \
                     AND NOT EXISTS (SELECT 1 FROM turn_attempts WHERE status != 'completed' \
                         AND inbound_key = json_extract(runtime_blobs.body, '$.read_by'))"
                ),
                params![CHAT_NOTE_PREFIX, chat],
            )?;
            if !again {
                tx.conn().execute(
                    &format!(
                        "UPDATE runtime_blobs SET body = json_set(body, '$.read_by', ?3) \
                         WHERE {OF_CHAT} AND json_extract(body, '$.asker') IS ?4"
                    ),
                    params![CHAT_NOTE_PREFIX, chat, turn, asker],
                )?;
            }
            let mut notes = tx.conn().prepare(&format!(
                "SELECT substr(key, length(?1) + 1), json_extract(body, '$.note') \
                 FROM runtime_blobs WHERE {OF_CHAT} AND json_extract(body, '$.read_by') = ?3 \
                 ORDER BY rowid"
            ))?;
            let rows = notes.query_map(params![CHAT_NOTE_PREFIX, chat, turn], |r| {
                Ok(ChatNote {
                    key: r.get(0)?,
                    note: r.get(1)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Link a saved tool call to its actual journal key before dispatch. A second writer
    /// cannot replace the association, even if the staged file at the same path changed.
    pub fn bind_send(&self, call: &str, send: &str) -> Result<()> {
        let key = format!("send_call:{call}");
        self.transaction(|tx| {
            let body = serde_json::to_string(send)?;
            tx.conn().execute(
                "INSERT INTO runtime_blobs (key,body) VALUES (?1,?2) ON CONFLICT(key) DO NOTHING",
                params![key, body],
            )?;
            let saved: String = tx.conn().query_row(
                "SELECT body FROM runtime_blobs WHERE key=?1",
                [&key],
                |r| r.get(0),
            )?;
            if saved != body {
                return Err(ArcError::DigestMismatch { key });
            }
            Ok(())
        })
    }

    /// Remember the answering turn independently of the checkpointed tool step.
    /// A reused call ID may retrieve an earlier receipt but cannot take ownership.
    pub fn bind_send_turn(&self, turn: &str, send: &str) -> Result<()> {
        self.transaction(|tx| {
            tx.conn().execute(
                "INSERT INTO runtime_blobs(key, body)
                 SELECT 'send-turn:' || ?1, json_quote(?2)
                 WHERE NOT EXISTS (SELECT 1 FROM side_effect_journal WHERE idempotency_key = ?1)
                 ON CONFLICT(key) DO UPDATE SET body = excluded.body",
                params![send, turn],
            )?;
            Ok(())
        })
    }

    /// The turn that made `send`, with the message it answers as that was journaled, where
    /// [`Self::bind_send_turn`] kept which turn that was.
    pub fn sent_answering(&self, send: &str) -> Result<Option<(String, serde_json::Value)>> {
        self.read_transaction(|tx| {
            let saved: Option<(String, String)> = tx
                .conn()
                .query_row(
                    "SELECT i.idempotency_key, i.payload FROM runtime_blobs owner \
                     JOIN inbound_journal i ON i.idempotency_key = json_extract(owner.body, '$') \
                     WHERE owner.key = 'send-turn:' || ?1",
                    [send],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            saved
                .map(|(turn, message)| Ok((turn, serde_json::from_str(&message)?)))
                .transpose()
        })
    }

    pub fn bound_send(&self, call: &str) -> Result<Option<String>> {
        self.read_transaction(|tx| {
            let saved: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT body FROM runtime_blobs WHERE key=?1",
                    [format!("send_call:{call}")],
                    |r| r.get(0),
                )
                .optional()?;
            saved
                .map(|s| serde_json::from_str(&s).map_err(Into::into))
                .transpose()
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

    /// How often the history of `session_id` has been saved, without reading it: 0 for none. A turn
    /// saves it after each step.
    pub fn session_history_generation(&self, session_id: &str) -> Result<u64> {
        let key = session_history_blob_key(session_id);
        self.read_transaction(|tx| {
            let generation: Option<i64> = tx
                .conn()
                .query_row(
                    "SELECT generation FROM runtime_blobs WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()?;
            from_i64(generation.unwrap_or(0), "runtime_blobs", &key, "generation")
        })
    }

    /// Whether the store has a history for `session_id`, without reading it.
    pub fn has_session_history(&self, session_id: &str) -> Result<bool> {
        let key = session_history_blob_key(session_id);
        self.read_transaction(|tx| {
            Ok(tx.conn().query_row(
                "SELECT EXISTS (SELECT 1 FROM runtime_blobs WHERE key = ?1)",
                params![key],
                |r| r.get(0),
            )?)
        })
    }

    /// Only an authoritative row can be read without checking the original history file.
    pub fn has_authoritative_session_history(&self, session_id: &str) -> Result<bool> {
        let key = session_history_blob_key(session_id);
        self.read_transaction(|tx| {
            Ok(tx.conn().query_row(
                "SELECT EXISTS (SELECT 1 FROM runtime_blobs WHERE key = ?1 AND authoritative = 1)",
                params![key],
                |r| r.get(0),
            )?)
        })
    }

    /// The count and last few messages of an authoritative history, without loading earlier
    /// messages. Legacy rows and histories containing removals need a full read.
    pub fn session_history_tail(&self, session_id: &str) -> Result<Option<SessionHistoryTail>> {
        let key = session_history_blob_key(session_id);
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare_cached(
                "SELECT json_type(body), json_array_length(body),
                        (SELECT json_group_array(json(m.value))
                                FILTER (WHERE m.key >= json_array_length(body) - ?2)
                         FROM json_each(body) m),
                        (SELECT json_group_array(m.value ->> '$.id')
                                FILTER (WHERE m.value ->> '$.id' IS NOT NULL)
                         FROM json_each(body) m HAVING count(m.value ->> '$.removed') = 0)
                 FROM runtime_blobs WHERE key = ?1 AND authoritative = 1 AND generation > 0",
            )?;
            let mut rows = stmt.query(params![key, TAIL])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            let corrupt = |detail| ArcError::CorruptRow {
                table: "runtime_blobs".into(),
                id: key.clone(),
                detail,
            };
            if row.get::<_, String>(0)? != "array" {
                return Err(corrupt("expected a history array".into()));
            }
            let Some(ids) = row.get::<_, Option<String>>(3)? else {
                return Ok(None);
            };
            let last = serde_json::from_str(&row.get::<_, String>(2)?)
                .map_err(|e| corrupt(e.to_string()))?;
            Ok(Some(SessionHistoryTail {
                count: row.get(1)?,
                last,
                ids: serde_json::from_str(&ids).map_err(|e| corrupt(e.to_string()))?,
            }))
        })
    }

    /// Reads the stored session history JSON blob together with its monotonic SQLite generation
    /// and `authoritative` flag from `runtime_blobs` for `session_id`, if any.
    pub fn session_history_blob_with_generation(
        &self,
        session_id: &str,
    ) -> Result<Option<StoredSessionHistory>> {
        self.session_history_blob_with_budget(session_id, SQLITE_BUSY_TIMEOUT)
    }

    fn session_history_blob_with_budget(
        &self,
        session_id: &str,
        budget: std::time::Duration,
    ) -> Result<Option<StoredSessionHistory>> {
        let key = session_history_blob_key(session_id);
        self.retry_history_read(budget, |tx| {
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

    /// Notes which build this copy of the bundle has run, the first time it runs one that tells
    /// its agent of a change, and puts `version` in `bundle-meta.json`. That file syncs between
    /// machines, so it only says what ran before when nothing here does.
    pub fn observe_runtime_version(
        &self,
        bundle: &std::path::Path,
        version: &str,
        build: &str,
    ) -> Result<()> {
        let meta = crate::bundle::read_meta(&crate::bundle::meta_path(bundle));
        // A file that can't be read costs this change, not the next one too.
        let previous = meta
            .as_ref()
            .ok()
            .and_then(|meta| meta.get("runtimeVersion"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-+_".contains(&b))
            });
        self.lock_conn().execute(
            "INSERT INTO runtime_blobs (key, body) VALUES (?1, json_quote(?2)) \
             ON CONFLICT(key) DO NOTHING",
            params![RUNTIME_VERSION, previous.unwrap_or(build)],
        )?;
        meta?;
        crate::update_bundle_runtime_version(bundle, version)?;
        Ok(())
    }

    /// The build the agent last heard it runs on.
    pub fn told_runtime_version(&self) -> Result<Option<String>> {
        Ok(self
            .lock_conn()
            .query_row(
                "SELECT json_extract(body, '$') FROM runtime_blobs WHERE key = ?1",
                [RUNTIME_VERSION],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Persists authoritative session history JSON under `session_history:<session_id>` inside
    /// an `IMMEDIATE` SQLite transaction using strict expected-generation CAS:
    ///
    /// - When `expected_generation == 0`, inserts the initial authoritative row (`generation = 1`,
    ///   `authoritative = 1`) iff no row exists yet.
    /// - When `expected_generation > 0`, updates the row iff it exists with `generation ==
    ///   expected_generation` and `authoritative == 1`, advancing `generation` by 1.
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
        self.put_session_history_blob_cas_detailed(session_id, history_json, expected_generation)
            .map_err(|error| error.to_string())
    }

    /// As [`Self::put_session_history_blob_cas`], retaining whether a failed write was blocked by
    /// another process instead of flattening that distinction into its display text.
    pub fn put_session_history_blob_cas_detailed(
        &self,
        session_id: &str,
        history_json: &str,
        expected_generation: u64,
    ) -> std::result::Result<Option<u64>, SessionHistoryWriteError> {
        self.put_session_history_with_version_cas(
            session_id,
            history_json,
            expected_generation,
            None,
        )
    }

    /// The first saved assistant step and the version it heard have one commit point. A stale
    /// writer or an interruption cannot leave only one half of that receipt behind.
    pub fn put_session_history_with_version_cas(
        &self,
        session_id: &str,
        history_json: &str,
        expected_generation: u64,
        told_version: Option<&str>,
    ) -> std::result::Result<Option<u64>, SessionHistoryWriteError> {
        if session_id.is_empty() {
            return Err(SessionHistoryWriteError::Other(
                "session_id must not be empty".to_string(),
            ));
        }
        let blob_key = session_history_blob_key(session_id);
        let mut guard = self.lock_conn();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match apply_session_history_cas_in_tx(
            &tx,
            session_id,
            &blob_key,
            history_json,
            expected_generation,
        )? {
            HistoryCasOutcome::Committed(new_gen, custody) => {
                if let Some(version) = told_version {
                    let changed = tx.execute(
                        "UPDATE runtime_blobs SET body = json_quote(?1), generation = generation + 1 \
                         WHERE key = ?2",
                        params![version, RUNTIME_VERSION],
                    )?;
                    if changed != 1 {
                        return Err(SessionHistoryWriteError::Other(
                            "could not record the runtime version with the assistant step".into(),
                        ));
                    }
                }
                tx.commit()?;
                self.keep_custody(custody);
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
    /// 2. Strict expected-generation CAS matches (`authoritative = 1` and `generation ==
    ///    expected_generation`, or no row exists when `expected_generation == 0`).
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
        )
        .map_err(|error| error.to_string())?
        {
            HistoryCasOutcome::Committed(generation, custody) => {
                tx.commit().map_err(|e| e.to_string())?;
                self.keep_custody(custody);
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
    /// - If `expected_generation` does not match the live authoritative row's generation (or a row
    ///   already exists when `expected_generation == 0`), rolls back immediately and returns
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
        if fence.is_empty() {
            return Err("ownership fence must not be empty".to_string());
        }
        self.commit_history_with_answer(
            session_id,
            history_json,
            expected_generation,
            fence,
            None,
            write_mirror,
        )
    }

    /// Commits history and its terminal/MCP answer together under the same generation and
    /// ownership checks. An empty fence means an ordinary expected-generation CAS save.
    pub fn commit_history_with_answer<F>(
        &self,
        session_id: &str,
        history_json: &str,
        expected_generation: u64,
        fence: &[(&str, &str)],
        answer: Option<(&str, &str, u64)>,
        write_mirror: F,
    ) -> std::result::Result<FencedHistoryCommit, String>
    where
        F: FnOnce(&str) -> std::result::Result<(), String>,
    {
        if session_id.is_empty() {
            return Err("session_id must not be empty".to_string());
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
            )
            .map_err(|error| error.to_string())?
            {
                HistoryCasOutcome::Committed(committed_gen, custody) => {
                    if let Some((key, text, now_ms)) = answer {
                        crate::now::list_answer_in(&tx, key, session_id, text, now_ms)
                            .map_err(|e| e.to_string())?;
                    }
                    tx.commit().map_err(|e| e.to_string())?;
                    self.keep_custody(custody);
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

    pub fn for_direct_approval(
        &self,
        checkpoint: &str,
        key: &str,
        notice: Option<crate::ScheduledTask>,
    ) -> Self {
        let mut handle = self.clone();
        handle.direct_approval = Some(Arc::new(DirectApproval {
            checkpoint: checkpoint.into(),
            key: key.into(),
            notice,
        }));
        handle
    }

    /// Atomically deletes `id` iff its stored generation equals `expected_generation`, and
    /// persists `disposition` in the same `IMMEDIATE` transaction iff the deletion won.
    pub fn retire_approval_if_generation_with_disposition(
        &self,
        id: &str,
        expected_generation: u64,
        disposition: ApprovalDisposition,
    ) -> Result<bool> {
        self.retire_approval_result(id, expected_generation, disposition, None)
    }

    fn retire_approval_result(
        &self,
        id: &str,
        expected_generation: u64,
        disposition: ApprovalDisposition,
        refusal: Option<(&str, &ouro_core::SteerNotes, u64)>,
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
                if let Some((reason, notes, now)) = refusal {
                    let code = ouro_core::ModelError::refusal_category(reason).unwrap_or("refusal");
                    if let Some(direct) = self.direct_approval.as_ref().filter(|d| d.checkpoint == id) {
                        let mut notice = direct.notice.clone();
                        if let Some(task) = &mut notice {
                            task.next_run_ms = Some(now);
                            task.created_at_ms = Some(now);
                            task.schedule = crate::format_iso8601_utc(now);
                            if !notes.unread.is_empty() {
                                task.prompt.push_str(&format!(" Unread guidance: {}.", notes.unread.len()));
                            }
                        }
                        // No reader can see a retired checkpoint and an unmarked history.
                        Self::refuse_in(tx, &direct.key, code, notice.as_ref(), &[], notes, now)?;
                    } else {
                        // A restarted sense host has a new mailbox. Keep just the IDs
                        // and their disposition here, before its recovery can run.
                        Self::record_refused_notes(tx, notes, now)?;
                    }
                    tx.conn().execute(
                        "INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES (?1, ?2)",
                        params![format!("approval_refusal:{id}"), serde_json::to_string(code)?],
                    )?;
                }
                Ok(true)
            } else {
                Ok(false)
            }
        })
    }

    /// Reads an approval checkpoint together with its monotonic generation.
    pub fn get_approval_with_generation(&self, id: &str) -> Result<Option<StoredApproval>> {
        self.read_transaction(|tx| {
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
        self.read_transaction(|tx| {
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
        self.read_transaction(|tx| {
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
        self.read_transaction(|tx| {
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

    /// Records the events `take` gives, in order: only their diagnostic metadata, never their
    /// arbitrary attribute maps. Startup measurements, a word's request and blocks pass the core's content-free
    /// schema. A block is also kept for good, as a [`KIND_MODEL_BLOCKS`] record, and its
    /// `tries` say what was done to let the usual model go on.
    /// An event can come from inside a transaction of this store, so while the
    /// connection is in use, or another process is writing, this neither waits nor calls `take`.
    pub fn record_daemon_events(&self, take: impl FnOnce() -> Vec<TelemetryEvent>) -> Result<()> {
        let Some(conn) = self.try_lock_conn() else {
            return Ok(());
        };
        conn.busy_timeout(std::time::Duration::ZERO)?;
        let begun = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate);
        conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        let tx = match begun.map_err(ArcError::from) {
            Err(e) if e.is_busy() => return Ok(()),
            begun => begun?,
        };
        for event in take() {
            let level = match event.level {
                Level::Debug => "debug",
                Level::Info => "info",
                Level::Warn => "warn",
                Level::Error => "error",
            };
            let number = |key| event.attrs.get(key).and_then(|n| n.as_i64());
            let session = event.attrs.get("session_id").and_then(|id| id.as_str());
            let preparation = event
                .preparation_summary()
                .map(|safe| serde_json::to_string(&safe.attrs))
                .transpose()?;
            let request = event
                .request_summary()
                .map(|safe| serde_json::to_string(&safe.attrs))
                .transpose()?;
            tx.prepare_cached(
                "INSERT OR REPLACE INTO daemon_events (ts_ms, level, component, kind, turn_id, preparation, session_id, turn_ms, request) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![
                to_i64(event.ts_ms, "ts_ms")?,
                level,
                event.component,
                event.name,
                number("turn_id"),
                preparation,
                session,
                number("turn_ms"),
                request
            ])?;
            // The ring above forgets within hours, and blocks are counted over weeks.
            if let Some(block) = event.block_summary() {
                let mut body = serde_json::to_value(&block.attrs)?;
                body["at_ms"] = event.ts_ms.into();
                for key in ["turn_id", "session_id", "turn_ms"] {
                    body[key] = serde_json::json!(event.attrs.get(key));
                }
                let seq = tx.last_insert_rowid();
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO arc_records (kind, path, id, body, generation) \
                     VALUES (?1, ?1 || '/' || ?2 || '.json', ?2, ?3, 1)",
                )?
                .execute(params![
                    KIND_MODEL_BLOCKS,
                    format!("{:013}-{seq}", event.ts_ms),
                    body.to_string()
                ])?;
            }
            if let (Some(tried), Some(turn)) = (event.block_tried(), number("turn_id")) {
                tx.prepare_cached(
                    "UPDATE arc_records SET body = json_insert(body, '$.tries[#]', json(?1)) \
                     WHERE kind = ?2 AND json_extract(body, '$.turn_id') = ?3",
                )?
                .execute(params![
                    serde_json::to_string(&tried.attrs)?,
                    KIND_MODEL_BLOCKS,
                    turn
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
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

    /// Adds each of `adds` to its counter and raises each of `raises` to its value, all at once.
    pub fn tally(&self, adds: &[(String, u64)], raises: &[(String, u64)]) -> Result<()> {
        self.transaction(|tx| {
            for (rows, merge) in [
                (adds, "MIN(counters.value + ?2, 9223372036854775807)"),
                (raises, "MAX(counters.value, ?2)"),
            ] {
                for (name, by) in rows {
                    tx.conn().execute(
                        &format!(
                            "INSERT INTO counters (name, value) VALUES (?1, ?2) \
                             ON CONFLICT(name) DO UPDATE SET value = {merge}"
                        ),
                        params![name, to_i64(*by, "counter value")?],
                    )?;
                }
            }
            Ok(())
        })
    }

    pub fn counter(&self, name: &str) -> Result<u64> {
        self.read_transaction(|tx| {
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
        self.read_transaction(|tx| {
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
