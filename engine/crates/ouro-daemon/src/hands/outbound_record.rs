//! Records a proactive send in the conversation it went to.
//!
//! `send_message` and the Control API's `POST /v1/senses/{id}/send` deliver
//! through the sense host outside any turn in the conversation they reach. Unless the send is
//! written into that conversation's history, the next turn there has no idea the agent said
//! anything, and a reply to the agent's own message arrives with no context. So a delivered send is
//! appended to the `{transport}:{conversation_id}` session, the one the sense host runs that
//! conversation's inbound turns in, as the agent's message `[you sent this via <how>] <text>`. A
//! send with files names each one first, `[sent attachment: <name>]`; the record never holds a
//! file's bytes.
//!
//! Each record is first written to `state/outbound-records/<session>/`, then appended by
//! [`drain_pending_with_store`] under that session's lock, oldest first, so history keeps the order
//! things were sent and each delivery is appended once. A send reports how it was recorded:
//!
//! - `recorded`: appended now.
//! - `deferred`: a turn holds that conversation, or its history ends in a tool call waiting for
//!   approval. The turn boundary appends it: when the running turn (or the approval) ends, and
//!   again before the next turn starts. A turn running there now is also handed the send as live
//!   guidance (`[you sent this to this chat via <how> from <session> at <time>] <text>`) so it
//!   knows what the person has already seen before it answers; the receipt then says
//!   `steered_running_turn`. When the turn took that guidance, its history already holds the
//!   send, so the boundary appends nothing more.
//! - `already_recorded`: a retry of a delivery that already went out under the same idempotency
//!   key. The sense host did not send it again, and the first delivery was recorded.
//! - `skipped_current_session`: the send went to the conversation the current turn is in, whose
//!   history already holds the tool call.
//! - `failed`: the record could not be written; the delivery itself stands.
//!
//! `steer_session`'s guidance to another session takes the same path as a [`OutboundRecorder::note`]:
//! a running turn is handed it, and what no turn took is in the session's history for its next one.

use crate::heart::scheduler::truncate_summary;
use crate::{
    SessionLocks, load_session_history_authoritative, lock_for_session, sanitize,
    session_history_path, write_session_history_raw,
};
use ouro_arc::{ArcStore, Moment, OutboundHistoryCommit};
use ouro_core::{Clock, ContentBlock, Message, OsRng, Role, random_hex};
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::host::Host;
use ouro_sense_host::media::OutboundMedia;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, TryLockError};

/// How a delivered proactive send was recorded in its conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRecord {
    Recorded,
    Deferred,
    AlreadyRecorded,
    SkippedCurrentSession,
    Failed(String),
}

/// A delivered proactive send and how it was recorded in its conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProactiveSend {
    pub message_id: String,
    /// The session the conversation's turns run in, `{transport}:{conversation_id}`.
    pub session: Option<String>,
    /// True when the idempotency key had already been used: nothing was sent again.
    pub replayed: bool,
    pub record: SessionRecord,
    /// True when a turn running in that conversation was handed the send as guidance.
    pub steered: bool,
}

impl ProactiveSend {
    /// The receipt both senders return.
    pub fn receipt(&self, sense: &str, conversation_id: &str) -> Value {
        let mut out = json!({
            "delivered": true,
            "sense": sense,
            "conversation_id": conversation_id,
            "message_id": self.message_id,
            "session": self.session,
        });
        if self.replayed {
            out["replayed"] = json!(true);
        }
        if self.steered {
            out["steered_running_turn"] = json!(true);
        }
        // Saving into the chat's history is said only when it failed: the message still went.
        if let SessionRecord::Failed(error) = &self.record {
            out["session_record"] = json!("failed");
            out["session_record_error"] = json!(error);
        }
        out
    }
}

/// A message the sense host delivered: the id the sense gave it, and what it said, as its
/// conversation's history records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub message_id: String,
    pub said: String,
}

/// One delivered send waiting to be appended to its conversation's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingRecord {
    session: String,
    delivery_id: String,
    via: String,
    text: String,
    sent_at_ms: u64,
    /// The guidance a running turn there was handed for this send. When the session's history
    /// holds it, the turn took it and the record is not appended again.
    #[serde(default)]
    guidance: Option<String>,
    /// `text` is a note from another of the agent's sessions, not something the chat was sent.
    #[serde(default)]
    note: bool,
}

/// How a note from another of the agent's sessions starts.
pub(crate) const NOTE_PREFIX: &str = "[from your own session ";

/// The agent's message a recorded send leaves in its conversation.
pub fn recorded_text(via: &str, text: &str) -> String {
    format!("[you sent this via {via}] {text}")
}

/// The words a turn reads for a note, as its history keeps them.
fn note_text(from: &str, at_ms: u64, guidance: &str) -> String {
    let at = crate::format_utc_iso8601(at_ms);
    neutralize_turn_context_tags(&format!("{NOTE_PREFIX}{from} at {at}] {guidance}")).into_owned()
}

/// Whether `session` has read the note `steer`, which came from `from`: the agent has spoken
/// since it entered the history, or it has left both the queue and the history.
pub(crate) fn note_read(
    bundle_root: &Path,
    arc: &ArcStore,
    from: &str,
    steer: &Moment,
) -> Result<bool, String> {
    // The queue first: a note leaves it only once the history holds it.
    let queued = load_pending(bundle_root, &steer.session)?
        .iter()
        .any(|(_, record)| record.delivery_id == steer.key);
    let path = session_history_path(bundle_root, &steer.session);
    let history = load_session_history_authoritative(arc, &steer.session, &path)?.messages;
    let text = note_text(from, steer.at_ms, &steer.text);
    let after = (0..history.len())
        .rev()
        .find(|i| holds_guidance(&history[*i..=*i], &text));
    Ok(match after {
        Some(at) => history[at..]
            .iter()
            .any(|m| m.role == Role::Assistant && !m.proactive_outbound),
        None => !queued,
    })
}

/// The guidance a turn running in the conversation gets for a send, written as the turn's history
/// keeps steered text ([`neutralize_turn_context_tags`]), so the drain can find it there.
fn live_guidance(via: &str, from: Option<&str>, sent_at_ms: u64, text: &str) -> String {
    let from = from.map(|s| format!(" from {s}")).unwrap_or_default();
    let at = crate::format_utc_iso8601(sent_at_ms);
    let guidance = format!("[you sent this to this chat via {via}{from} at {at}] {text}");
    neutralize_turn_context_tags(&guidance).into_owned()
}

/// What a send said, files named ahead of the text: `[sent attachment: <name>]`, one line each.
pub fn sent_text(text: &str, attachments: &[OutboundMedia]) -> String {
    attachments
        .iter()
        .map(|m| format!("[sent attachment: {}]", m.name))
        .chain(
            Some(text.trim())
                .filter(|t| !t.is_empty())
                .map(str::to_string),
        )
        .collect::<Vec<_>>()
        .join("\n")
}

/// Sends proactive messages and records each in the conversation it went to.
#[derive(Clone)]
pub struct OutboundRecorder {
    bundle_root: PathBuf,
    session_locks: SessionLocks,
    clock: Arc<dyn Clock>,
    via: String,
    store: Option<Arc<ArcStore>>,
    store_error: Option<String>,
}

impl OutboundRecorder {
    /// `session_locks` must be the ones the daemon's turns hold, and `via` names how the sends
    /// go out in the recorded text (`send_message`, `the Control API`).
    pub fn new(
        bundle_root: &Path,
        session_locks: SessionLocks,
        clock: Arc<dyn Clock>,
        via: &str,
    ) -> Self {
        Self {
            bundle_root: bundle_root.to_path_buf(),
            session_locks,
            clock,
            via: via.to_string(),
            store: None,
            store_error: None,
        }
    }

    /// Attaches the bundle's authoritative SQLite store so recorded outbound messages stay
    /// consistent with SQLite-authoritative session history.
    pub fn with_store(mut self, store: Arc<ArcStore>) -> Self {
        self.store = Some(store);
        self.store_error = None;
        self
    }

    /// Records a failure opening the bundle's authoritative SQLite store so `record` retains
    /// pending outbound records on disk without attempting any storeless disk-only overwrite.
    pub(crate) fn with_store_error(mut self, error: impl Into<String>) -> Self {
        self.store = None;
        self.store_error = Some(error.into());
        self
    }

    /// Delivers `text` through `host`, then records it in the conversation it went to. Only the
    /// delivery can fail: recording is best-effort and reported in [`ProactiveSend::record`].
    /// `current_session` is the session of the turn sending it, if any.
    pub fn send(
        &self,
        host: &Host,
        sense: &str,
        conversation_id: &str,
        text: &str,
        idempotency_key: &str,
        current_session: Option<&str>,
    ) -> Result<ProactiveSend, String> {
        self.send_with_attachments(
            host,
            sense,
            conversation_id,
            None,
            text,
            &[],
            idempotency_key,
            current_session,
        )
    }

    /// [`Self::send`] with files the host checked and staged ([`Host::prepare_attachments`]).
    /// The text may be empty when there is at least one file.
    #[allow(clippy::too_many_arguments)]
    pub fn send_with_attachments(
        &self,
        host: &Host,
        sense: &str,
        conversation_id: &str,
        in_reply_to: Option<&str>,
        text: &str,
        attachments: &[OutboundMedia],
        idempotency_key: &str,
        current_session: Option<&str>,
    ) -> Result<ProactiveSend, String> {
        self.send_through(host, idempotency_key, current_session, |host| {
            let message_id = host.send_proactive_with_attachments(
                sense,
                conversation_id,
                in_reply_to,
                text,
                attachments,
                idempotency_key,
            )?;
            Ok(Sent {
                message_id,
                said: sent_text(text, attachments),
            })
        })
    }

    /// Runs `deliver`, which sends one message through `host` under `idempotency_key`, then
    /// records what it said in the conversation it went to, as [`Self::send`] does. Only the
    /// delivery can fail. A key already in the host's journal is a retry: `deliver` sends nothing
    /// and answers with the first delivery, which was recorded then.
    pub fn send_through(
        &self,
        host: &Host,
        idempotency_key: &str,
        current_session: Option<&str>,
        deliver: impl FnOnce(&Host) -> Result<Sent, String>,
    ) -> Result<ProactiveSend, String> {
        let replayed = matches!(host.store().get_side_effect(idempotency_key), Ok(Some(_)));
        let delivered = deliver(host)?;
        let conversation = delivered_conversation(host, idempotency_key);
        let session = conversation.as_ref().map(|(t, c)| format!("{t}:{c}"));
        let mut steered = false;
        let record = match (&conversation, session.as_deref()) {
            (Some((transport, conversation_id)), Some(target)) => {
                if current_session == Some(target) {
                    SessionRecord::SkippedCurrentSession
                } else if replayed {
                    SessionRecord::AlreadyRecorded
                } else {
                    let guidance = live_guidance(
                        &self.via,
                        current_session,
                        self.clock.now_ms(),
                        &delivered.said,
                    );
                    let record =
                        self.record(target, idempotency_key, &delivered.said, Some(&guidance));
                    // Only a turn holding the conversation defers the record; a turn waiting on
                    // an approval runs nothing, so the steer finds none.
                    steered = record == SessionRecord::Deferred
                        && host
                            .steer_active_turn(transport, conversation_id, &guidance)
                            .is_ok();
                    record
                }
            }
            _ => SessionRecord::Failed(format!(
                "the sense host journaled no payload for `{idempotency_key}`"
            )),
        };
        Ok(ProactiveSend {
            message_id: delivered.message_id,
            session,
            replayed,
            record,
            steered,
        })
    }

    fn record(
        &self,
        session: &str,
        delivery_id: &str,
        text: &str,
        guidance: Option<&str>,
    ) -> SessionRecord {
        self.keep(PendingRecord {
            session: session.to_string(),
            delivery_id: delivery_id.to_string(),
            via: self.via.clone(),
            text: text.to_string(),
            sent_at_ms: self.clock.now_ms(),
            guidance: guidance.map(str::to_string),
            note: false,
        })
    }

    /// Leaves `guidance` from the agent's session `from` for `session`, and returns its id, the
    /// words its turn reads and how they were kept: `Recorded` in its history for its next turn, or
    /// `Deferred` while a turn holds the session, which the caller then hands them to. Words that
    /// turn never takes are appended when it ends.
    pub fn note(
        &self,
        session: &str,
        from: &str,
        guidance: &str,
        sent_at_ms: u64,
    ) -> (String, String, SessionRecord) {
        let text = note_text(from, sent_at_ms, guidance);
        let id = format!("note:{from}:{}", random_hex(&OsRng, 8));
        let record = self.keep(PendingRecord {
            session: session.to_string(),
            delivery_id: id.clone(),
            via: self.via.clone(),
            text: text.clone(),
            sent_at_ms,
            guidance: Some(text.clone()),
            note: true,
        });
        (id, text, record)
    }

    fn keep(&self, pending: PendingRecord) -> SessionRecord {
        let (session, delivery_id) = (pending.session.as_str(), pending.delivery_id.as_str());
        if let Err(error) = write_pending(&self.bundle_root, &pending) {
            return SessionRecord::Failed(error);
        }
        let lock = lock_for_session(&self.session_locks, session);
        // Never wait for the lock: the turn holding it may be the one sending (a sub-agent's
        // parent), or may be sending here in turn. It appends the record when it ends.
        let _guard = match lock.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return SessionRecord::Deferred,
        };
        let opened_store;
        let store: &ArcStore = if let Some(store) = self.store.as_deref() {
            store
        } else if let Some(error) = self.store_error.as_deref() {
            return SessionRecord::Failed(format!(
                "cannot open authoritative store for `{session}`: {error}"
            ));
        } else {
            match ArcStore::open_bundle(&self.bundle_root) {
                Ok(store) => {
                    opened_store = store;
                    &opened_store
                }
                Err(error) => {
                    return SessionRecord::Failed(format!(
                        "cannot open authoritative store for `{session}`: {error}"
                    ));
                }
            }
        };
        match drain_pending_with_store(&self.bundle_root, store, session) {
            Ok(appended) if appended.iter().any(|id| id == delivery_id) => SessionRecord::Recorded,
            Ok(_) => SessionRecord::Deferred,
            Err(error) => SessionRecord::Failed(error),
        }
    }
}

/// The delivered conversation, `(transport, conversation_id)`, read from the payload the sense
/// host journaled for `key`, so it always names the transport the host really sent on. Its turns
/// run in the session `{transport}:{conversation_id}`.
fn delivered_conversation(host: &Host, key: &str) -> Option<(String, String)> {
    let payload = host.store().side_effect_payload(key).ok().flatten()?;
    let transport = payload.get("transport")?.as_str()?;
    let conversation_id = payload.get("conversation_id")?.as_str()?;
    Some((transport.to_string(), conversation_id.to_string()))
}

/// True when a user message in `history` holds `guidance` as one of its text blocks: a running
/// turn took it as steering.
fn holds_guidance(history: &[Message], guidance: &str) -> bool {
    history
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| &m.content)
        .any(|b| matches!(b, ContentBlock::Text { text, .. } if text == guidance))
}

fn pending_dir(bundle_root: &Path, session: &str) -> PathBuf {
    bundle_root
        .join("state")
        .join("outbound-records")
        .join(sanitize(session))
}

fn write_pending(bundle_root: &Path, pending: &PendingRecord) -> Result<(), String> {
    let digest = Sha256::digest(pending.delivery_id.as_bytes());
    let name: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    let dir = pending_dir(bundle_root, &pending.session);
    let path = dir.join(format!("{name}.json"));
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    std::fs::create_dir_all(&dir).map_err(fail)?;
    let text = serde_json::to_string(pending).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(fail)?;
    std::fs::rename(&tmp, &path).map_err(fail)
}

/// Tells `session`'s next turn what `turn`, whose history save was refused, said and did, so it
/// neither repeats that nor is surprised by an answer to it. Steps the history already holds are
/// left out.
pub(crate) fn keep_unsaved(
    bundle_root: &Path,
    arc: &ArcStore,
    session: &str,
    turn: &[Message],
    now_ms: u64,
) -> Result<(), String> {
    let path = session_history_path(bundle_root, session);
    let held = load_session_history_authoritative(arc, session, &path)?.messages;
    let mut lines = Vec::new();
    for message in turn
        .iter()
        .filter(|m| m.role == Role::Assistant && !held.contains(m))
    {
        for block in &message.content {
            match block {
                ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                    lines.push(format!("- you wrote: {}", text.trim()));
                }
                ContentBlock::ToolUse { name, input, .. } => {
                    let input = truncate_summary(&input.to_string());
                    lines.push(format!("- you called {name}: {input}"));
                }
                _ => {}
            }
        }
    }
    if lines.is_empty() {
        return Ok(());
    }
    let at = crate::format_utc_iso8601(now_ms);
    let text = neutralize_turn_context_tags(&format!(
        "[an earlier turn here ended at {at}, but its history could not be saved. People may \
         have seen what it wrote, and its calls may have taken effect: check before you repeat \
         any of it]\n{}",
        lines.join("\n")
    ))
    .into_owned();
    write_pending(
        bundle_root,
        &PendingRecord {
            session: session.to_string(),
            delivery_id: format!("unsaved:{}", random_hex(&OsRng, 8)),
            via: String::new(),
            guidance: Some(text.clone()),
            text,
            sent_at_ms: now_ms,
            note: true,
        },
    )
}

/// Returns `true` when at least one pending outbound record file exists for `session`.
pub(crate) fn has_pending_records(bundle_root: &Path, session: &str) -> Result<bool, String> {
    let dir = pending_dir(bundle_root, session);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The records waiting for `session`, oldest first. A file that can't be read is set aside as
/// `.unreadable`.
fn load_pending(
    bundle_root: &Path,
    session: &str,
) -> Result<Vec<(PathBuf, PendingRecord)>, String> {
    let dir = pending_dir(bundle_root, session);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
    };
    let mut pending: Vec<(PathBuf, PendingRecord)> = Vec::new();
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let parsed = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PendingRecord>(&bytes).ok());
        match parsed {
            Some(record) if record.session == session => pending.push((path, record)),
            // Another session whose name sanitizes to this folder drains its own records.
            Some(_) => {}
            None => {
                let _ = std::fs::rename(&path, path.with_extension("unreadable"));
            }
        }
    }
    pending.sort_by(|a, b| (a.1.sent_at_ms, &a.0).cmp(&(b.1.sent_at_ms, &b.0)));
    Ok(pending)
}

/// Guidance waiting for `session` that `history` doesn't hold, for a turn that goes on from an
/// approval: the history takes no record until that approval is settled.
pub(crate) fn waiting_guidance(
    bundle_root: &Path,
    session: &str,
    history: &[Message],
) -> Vec<String> {
    load_pending(bundle_root, session)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, record)| record.guidance)
        .filter(|guidance| !holds_guidance(history, guidance))
        .collect()
}

/// Appends every record waiting for `session` to its authoritative SQLite history, oldest first,
/// and returns their delivery ids. A record whose guidance the history already holds (a running
/// turn took it) is done without a second copy. The caller must hold the session's lock. While the history
/// ends in a tool call still waiting for its result OR ANY unresolved approval checkpoint exists
/// in SQLite for `session`, the records keep waiting untouched, because resuming that approval
/// needs the turn boundary and history generation to stay intact.
pub(crate) fn drain_pending_with_store(
    bundle_root: &Path,
    arc: &ArcStore,
    session: &str,
) -> Result<Vec<String>, String> {
    let pending = load_pending(bundle_root, session)?;
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let history_path = session_history_path(bundle_root, session);
    const MAX_CAS_RETRIES: usize = 8;
    let mut committed = false;
    for _ in 0..MAX_CAS_RETRIES {
        let loaded =
            load_session_history_authoritative(arc, session, &history_path).map_err(|e| {
                format!(
                    "session history at `{}` is unreadable: {e}",
                    history_path.display()
                )
            })?;
        let mut history = loaded.messages;
        if history
            .last()
            .is_some_and(|m| m.role == Role::Assistant && m.has_tool_use())
        {
            return Ok(Vec::new());
        }
        let before = history.len();
        for (_, record) in &pending {
            if record
                .guidance
                .as_deref()
                .is_some_and(|g| holds_guidance(&history[..before], g))
            {
                continue;
            }
            let said = if record.note {
                Message::user_text(&record.text)
            } else {
                Message::assistant_text(recorded_text(&record.via, &record.text))
                    .with_proactive_outbound()
            };
            history.push(said.said_at(record.sent_at_ms));
        }
        if history.len() == before {
            committed = true;
            break;
        }
        let text = serde_json::to_string(&history).map_err(|e| e.to_string())?;
        match arc
            .put_session_history_blob_cas_if_no_active_approval(session, &text, loaded.generation)
            .map_err(|e| format!("cannot save authoritative history for `{session}`: {e}"))?
        {
            OutboundHistoryCommit::Committed { .. } => {
                let _ = write_session_history_raw(&history_path, &text);
                committed = true;
                break;
            }
            OutboundHistoryCommit::DeferredActiveApproval => {
                return Ok(Vec::new());
            }
            OutboundHistoryCommit::StaleGeneration => continue,
        }
    }
    if !committed {
        return Err(format!(
            "cannot save authoritative history for `{session}`: \
             concurrent history updates exceeded CAS retries"
        ));
    }
    for (path, _) in &pending {
        let _ = std::fs::remove_file(path);
    }
    Ok(pending
        .into_iter()
        .map(|(_, record)| record.delivery_id)
        .collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::{read_session_history, write_session_history};
    use ouro_core::ToolCall;
    use ouro_core::policy::{ApprovalCheckpoint, ApprovalDisposition, ApprovalStage};
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn record(session: &str, id: &str, text: &str, sent_at_ms: u64) -> PendingRecord {
        PendingRecord {
            session: session.into(),
            delivery_id: id.into(),
            via: "send_message".into(),
            text: text.into(),
            sent_at_ms,
            guidance: None,
            note: false,
        }
    }

    #[test]
    fn guidance_a_turn_already_took_does_not_wait_for_it_again() {
        let dir = tempfile::tempdir().unwrap();
        for (id, text) in [("a", "taken"), ("b", "still waiting")] {
            let mut pending = record("s", id, text, 1);
            pending.guidance = Some(text.into());
            write_pending(dir.path(), &pending).unwrap();
        }
        let history = [Message::user_text("taken")];
        let waiting = waiting_guidance(dir.path(), "s", &history);
        assert_eq!(waiting, ["still waiting"]);
    }

    fn history_texts(root: &Path, session: &str) -> Vec<String> {
        read_session_history(&session_history_path(root, session))
            .unwrap()
            .iter()
            .map(Message::text)
            .collect()
    }

    #[test]
    fn drain_appends_oldest_first_once_and_sets_aside_unreadable_or_foreign_records() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = ArcStore::open_bundle(root).unwrap();
        let session = "imessage:chat-1";
        write_pending(root, &record(session, "late", "second", 20)).unwrap();
        write_pending(root, &record(session, "early", "first", 10)).unwrap();
        let folder = pending_dir(root, session);
        std::fs::write(folder.join("broken.json"), "{not json").unwrap();
        let foreign = record("imessage:chat-2", "other", "not here", 5);
        std::fs::write(
            folder.join("foreign.json"),
            serde_json::to_string(&foreign).unwrap(),
        )
        .unwrap();

        let drained = drain_pending_with_store(root, &store, session).unwrap();
        assert_eq!(drained, vec!["early".to_string(), "late".to_string()]);
        assert_eq!(
            history_texts(root, session),
            vec![
                "[you sent this via send_message] first",
                "[you sent this via send_message] second"
            ]
        );
        let stored_msgs: Vec<Message> =
            serde_json::from_str(&store.session_history_blob(session).unwrap().unwrap()).unwrap();
        assert_eq!(stored_msgs.len(), 2);
        assert!(stored_msgs.iter().all(|m| m.proactive_outbound));
        assert!(folder.join("broken.unreadable").exists());
        assert!(folder.join("foreign.json").exists());
        assert!(
            drain_pending_with_store(root, &store, session)
                .unwrap()
                .is_empty()
        );
        assert_eq!(history_texts(root, session).len(), 2);
    }

    #[test]
    fn drain_appends_only_the_sends_a_running_turn_did_not_take_as_guidance() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = ArcStore::open_bundle(root).unwrap();
        let session = "imessage:chat-1";
        let taken = live_guidance("send_message", Some("mcp-v1:w"), 0, "<turn_context> link");
        assert_eq!(
            taken,
            "[you sent this to this chat via send_message from mcp-v1:w at \
             1970-01-01T00:00:00Z] &lt;turn_context> link"
        );
        let missed = live_guidance("the Control API", None, 0, "code");
        let history = vec![
            Message::user(vec![ContentBlock::text("yes"), ContentBlock::text(&taken)]),
            Message::assistant_text("Got it, the link is on its way."),
        ];
        write_session_history(&session_history_path(root, session), &history).unwrap();
        for (id, text, guidance, at) in [
            ("a", "<turn_context> link", &taken, 1),
            ("b", "code", &missed, 2),
        ] {
            let pending = PendingRecord {
                guidance: Some(guidance.clone()),
                ..record(session, id, text, at)
            };
            write_pending(root, &pending).unwrap();
        }

        let drained = drain_pending_with_store(root, &store, session).unwrap();
        assert_eq!(drained, vec!["a".to_string(), "b".to_string()]);
        let texts = history_texts(root, session);
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert_eq!(texts[2], "[you sent this via send_message] code");

        write_pending(
            root,
            &PendingRecord {
                guidance: Some(taken.clone()),
                ..record(session, "c", "<turn_context> link", 3)
            },
        )
        .unwrap();
        assert_eq!(
            drain_pending_with_store(root, &store, session).unwrap(),
            vec!["c".to_string()]
        );
        assert_eq!(history_texts(root, session).len(), 3);
        assert!(!has_pending_records(root, session).unwrap());
    }

    #[test]
    fn drain_waits_behind_a_tool_call_awaiting_approval_and_never_clobbers_bad_history() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = ArcStore::open_bundle(root).unwrap();
        let session = "teams:conv-1";
        let path = session_history_path(root, session);
        let awaiting = vec![
            Message::user_text("please deploy"),
            Message::assistant(vec![ouro_core::ContentBlock::ToolUse {
                id: "call-1".into(),
                name: "shell".into(),
                input: json!({"command": "deploy"}),
            }]),
        ];
        write_session_history(&path, &awaiting).unwrap();
        write_pending(root, &record(session, "d1", "heads up", 1)).unwrap();
        assert!(
            drain_pending_with_store(root, &store, session)
                .unwrap()
                .is_empty()
        );
        assert_eq!(read_session_history(&path).unwrap(), awaiting);

        std::fs::write(&path, "[not history").unwrap();
        let err = drain_pending_with_store(root, &store, session).unwrap_err();
        assert!(err.contains("history"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[not history");
        assert_eq!(
            std::fs::read_dir(pending_dir(root, session))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn record_recovers_a_poisoned_session_lock_and_defers_behind_a_held_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let locks: SessionLocks = Arc::new(Mutex::new(HashMap::new()));
        let clock: Arc<dyn Clock> = Arc::new(ouro_core::ManualClock::new(7));
        let recorder = OutboundRecorder::new(dir.path(), Arc::clone(&locks), clock, "send_message")
            .with_store(Arc::clone(&store));

        let poisoned = lock_for_session(&locks, "teams:poisoned");
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison the session lock");
        })
        .join();
        assert_eq!(
            recorder.record("teams:poisoned", "p1", "still recorded", None),
            SessionRecord::Recorded
        );

        let held = lock_for_session(&locks, "teams:busy");
        let guard = held.lock().unwrap();
        assert_eq!(
            recorder.record("teams:busy", "b1", "waits", None),
            SessionRecord::Deferred
        );
        drop(guard);
        assert_eq!(
            drain_pending_with_store(dir.path(), &store, "teams:busy").unwrap(),
            vec!["b1"]
        );
    }

    #[test]
    fn record_reports_failure_when_its_folder_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state"), "a file, not a folder").unwrap();
        let locks: SessionLocks = Arc::new(Mutex::new(HashMap::new()));
        let clock: Arc<dyn Clock> = Arc::new(ouro_core::ManualClock::new(7));
        let recorder = OutboundRecorder::new(dir.path(), locks, clock, "send_message");
        let SessionRecord::Failed(error) = recorder.record("teams:x", "f1", "lost", None) else {
            panic!("expected a failed record");
        };
        assert!(error.contains("cannot write"), "{error}");
        let send = |record| ProactiveSend {
            message_id: "m1".into(),
            session: None,
            replayed: false,
            record,
            steered: false,
        };
        let failed = send(SessionRecord::Failed(error.clone())).receipt("teams", "x");
        assert_eq!(failed["delivered"], true, "{failed}");
        assert_eq!(failed["session_record"], "failed");
        assert_eq!(failed["session_record_error"], error.as_str());
        let saved = send(SessionRecord::Recorded).receipt("teams", "x");
        assert!(saved.get("session_record").is_none(), "{saved}");
    }

    #[test]
    fn record_retains_pending_when_store_unavailable_then_drains_via_sqlite_cas_once_healthy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let session = "teams:store-outage";
        let history_path = session_history_path(root, session);
        let initial_disk = vec![Message::user_text("hi"), Message::assistant_text("hello")];
        write_session_history(&history_path, &initial_disk).unwrap();

        // Corrupt `state/ouro.db` (replace it with a directory so SQLite open fails).
        let db_path = ouro_arc::bundle_db_path(root);
        std::fs::create_dir_all(&db_path).unwrap();

        let locks: SessionLocks = Arc::new(Mutex::new(HashMap::new()));
        let clock: Arc<dyn Clock> = Arc::new(ouro_core::ManualClock::new(100));
        let recorder =
            OutboundRecorder::new(root, Arc::clone(&locks), Arc::clone(&clock), "send_message");
        let SessionRecord::Failed(err) = recorder.record(session, "d-outage", "urgent ping", None)
        else {
            panic!("expected Failed when ArcStore cannot open");
        };
        assert!(err.contains("cannot open authoritative store"), "{err}");

        // Pending record MUST stay untouched on disk and disk JSON MUST NOT be overwritten!
        assert!(has_pending_records(root, session).unwrap());
        assert_eq!(
            std::fs::read_dir(pending_dir(root, session))
                .unwrap()
                .count(),
            1,
            "pending outbound record must be retained when ArcStore cannot open"
        );
        assert_eq!(
            read_session_history(&history_path).unwrap(),
            initial_disk,
            "disk-only JSON must NEVER be overwritten without SQLite CAS"
        );

        // Restore `state/ouro.db` health and drain through `ArcStore` CAS!
        std::fs::remove_dir_all(&db_path).unwrap();
        let store = ArcStore::open_bundle(root).unwrap();
        let drained = drain_pending_with_store(root, &store, session).unwrap();
        assert_eq!(drained, vec!["d-outage".to_string()]);
        assert!(!has_pending_records(root, session).unwrap());
        let stored = store
            .session_history_blob_with_generation(session)
            .unwrap()
            .expect("history committed authoritatively in SQLite");
        assert!(stored.authoritative);
        assert_eq!(stored.generation, 1);
        let msgs: Vec<Message> = serde_json::from_str(&stored.body).unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(
            msgs[2].text(),
            "[you sent this via send_message] urgent ping"
        );
        assert!(msgs[2].proactive_outbound);
    }

    #[test]
    fn drain_defers_while_executed_approval_active_then_commits_as_gen4_after_retirement() {
        use ouro_core::policy::ApprovalStore;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store_a = Arc::new(ArcStore::open_bundle(root).unwrap());
        let store_b = Arc::new(ArcStore::open_bundle(root).unwrap());
        let session = "teams:approval-race";
        let history_path = session_history_path(root, session);

        // Gen 1: Pending approval tool call.
        let gen1_msgs = vec![
            Message::user_text("ship"),
            Message::assistant(vec![ContentBlock::tool_use(
                "call-1",
                "deploy",
                json!({"env": "prod"}),
            )])
            .with_id("step-1"),
        ];
        let gen1_json = serde_json::to_string(&gen1_msgs).unwrap();
        assert_eq!(
            store_a
                .put_session_history_blob_cas(session, &gen1_json, 0)
                .unwrap(),
            Some(1)
        );
        // Active Executed approval checkpoint for `session`.
        let call = ToolCall {
            id: "call-1".into(),
            name: "deploy".into(),
            input: json!({"env": "prod"}),
        };
        let mut cp = ApprovalCheckpoint::new(
            &ouro_core::SeqRng::default(),
            "bundle",
            session,
            &call,
            100,
            99_999,
            0,
            vec![],
        );
        cp.assistant_message_id = Some("step-1".into());
        cp.stage = ApprovalStage::executed(
            true,
            vec![ContentBlock::tool_result("call-1", "deployed", false)],
            false,
            Some(ApprovalDisposition::Executed),
            101,
            "host-a",
            "claim-a",
            99_999,
        );
        store_a.put(&cp).unwrap();

        // Gen 2: Executed tool result committed under fence.
        let mut gen2_msgs = gen1_msgs.clone();
        gen2_msgs.push(Message::user(vec![ContentBlock::tool_result(
            "call-1", "deployed", false,
        )]));
        let gen2_json = serde_json::to_string(&gen2_msgs).unwrap();
        assert_eq!(
            store_a
                .commit_history_if_owned(
                    session,
                    &gen2_json,
                    1,
                    &[(cp.id.as_str(), "claim-a")],
                    |raw| write_session_history_raw(&history_path, raw),
                )
                .unwrap(),
            ouro_arc::FencedHistoryCommit::Committed { generation: 2 }
        );

        // Daemon B (separate lock map & SQLite connection) attempts proactive outbound record:
        // MUST defer atomically, keeping Gen 2 intact and retaining the pending record!
        let locks_b: SessionLocks = Arc::new(Mutex::new(HashMap::new()));
        let clock_b: Arc<dyn Clock> = Arc::new(ouro_core::ManualClock::new(200));
        let recorder_b = OutboundRecorder::new(root, locks_b, clock_b, "send_message")
            .with_store(Arc::clone(&store_b));
        assert_eq!(
            recorder_b.record(session, "proactive-1", "heads up", None),
            SessionRecord::Deferred
        );
        assert!(has_pending_records(root, session).unwrap());
        let still_gen2 = store_a
            .session_history_blob_with_generation(session)
            .unwrap()
            .unwrap();
        assert_eq!(still_gen2.generation, 2);
        assert_eq!(still_gen2.body, gen2_json);

        // Daemon A commits the genuine approval reply as Gen 3 and retires the checkpoint.
        let mut gen3_msgs = gen2_msgs.clone();
        gen3_msgs.push(Message::assistant_text("Deployment succeeded."));
        let gen3_json = serde_json::to_string(&gen3_msgs).unwrap();
        assert_eq!(
            store_a
                .commit_history_if_owned(
                    session,
                    &gen3_json,
                    2,
                    &[(cp.id.as_str(), "claim-a")],
                    |raw| write_session_history_raw(&history_path, raw),
                )
                .unwrap(),
            ouro_arc::FencedHistoryCommit::Committed { generation: 3 }
        );
        store_a
            .retire_approval_with_disposition(&cp.id, ApprovalDisposition::Executed)
            .unwrap();

        // Subsequent outbound drain NOW succeeds cleanly and commits as Gen 4!
        let drained = drain_pending_with_store(root, &store_b, session).unwrap();
        assert_eq!(drained, vec!["proactive-1".to_string()]);
        assert!(!has_pending_records(root, session).unwrap());
        let gen4 = store_a
            .session_history_blob_with_generation(session)
            .unwrap()
            .unwrap();
        assert_eq!(gen4.generation, 4);
        assert!(gen4.authoritative);
        let final_msgs: Vec<Message> = serde_json::from_str(&gen4.body).unwrap();
        assert_eq!(final_msgs.len(), 5);
        assert_eq!(final_msgs[3].text(), "Deployment succeeded.");
        assert!(!final_msgs[3].proactive_outbound);
        assert_eq!(
            final_msgs[4].text(),
            "[you sent this via send_message] heads up"
        );
        assert!(final_msgs[4].proactive_outbound);
    }
}
