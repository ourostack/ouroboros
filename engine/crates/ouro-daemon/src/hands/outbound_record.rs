//! Records a proactive send in the conversation it went to.
//!
//! `send_message` and the Control API's `POST /v1/senses/{id}/send` deliver
//! through the sense host outside any turn in the conversation they reach. Unless the send is
//! written into that conversation's history, the next turn there has no idea the agent said
//! anything, and a reply to the agent's own message arrives with no context. So a delivered send is
//! appended to the `{transport}:{conversation_id}` session, the one the sense host runs that
//! conversation's inbound turns in, as the agent's message
//! `[you sent this to this chat via <how> from <session> at <time>] <text>`. The sender is left
//! out when there is no sending session. A send with files names each one first,
//! `[sent attachment: <name>]`; the record never holds a file's bytes.
//!
//! Each record is first written to `state/outbound-records/<session>/`, then appended by
//! [`drain_pending_with_store`] under that session's lock, oldest first, so history keeps the order
//! things were sent and each delivery is appended once. A send reports how it was recorded:
//!
//! - `recorded`: appended now.
//! - `deferred`: a turn holds that conversation, or its history ends in a tool call waiting for
//!   approval. The turn boundary appends it: when the running turn (or the approval) ends, and
//!   again before the next turn starts. A turn running there now gets that same line as live
//!   guidance so it knows what the person has already seen before it answers; the receipt says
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
use ouro_core::{CancelToken, Clock, ContentBlock, Message, OsRng, Role, Trust, deed, random_hex};
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::host::Host;
use ouro_sense_host::media::OutboundMedia;
use ouro_sense_host::relay;
use ouro_sense_host::runner::ReplyTo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashSet;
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
    /// False when its service took it but hasn't said it was delivered.
    pub confirmed: bool,
}

/// Has `result`, of a message that went, say its service hasn't confirmed it arrived.
/// `delivered` stays true: the daemon, and an older copy of the agent on another machine, read
/// it to know that a message went and must not go again.
pub(crate) fn say_unconfirmed(result: &mut Value) {
    result["confirmed"] = json!(false);
    result["delivered_at"] = Value::Null;
    result["note"] = json!(
        "It went to the messaging service, which hasn't said it arrived. It may still be waiting to leave this machine, or their device may be off. Don't send it again."
    );
}

/// Whether the journaled `receipt` leaves open that the message arrived.
pub(crate) fn is_unconfirmed(receipt: &Value) -> bool {
    receipt["delivered_at"] == ouro_sense_sdk::DELIVERY_UNCONFIRMED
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
        if !self.confirmed {
            say_unconfirmed(&mut out);
        }
        out
    }
}

/// A message the sense host delivered: the id the sense gave it, and what it said, as its
/// conversation's history records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub message_id: String,
    pub replayed: bool,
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
    /// The same words for live guidance and for history, fixed at delivery, not at drain time.
    #[serde(default)]
    guidance: Option<String>,
    /// `text` is a note from another of the agent's sessions, not something the chat was sent.
    #[serde(default)]
    note: bool,
    /// Older writers gave the file a delivery ID but checkpointed only its words.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    tracks_note_id: bool,
}

/// How a note from another of the agent's sessions starts.
pub(crate) const NOTE_PREFIX: &str = "[from your own session ";

/// How the private line about a send starts, in the chat's history and in a turn running there.
pub(crate) const SENT_PREFIX: &str = "[you sent this to this chat via ";

/// How the note for a turn whose history could not be saved starts.
pub(crate) const UNSAVED_PREFIX: &str = "[an earlier turn here ended at ";

/// Whose words the note `id` holds, `None` when `id` is no note's. A note another session left was
/// written for this chat, so any turn here may read it. One about an unsaved turn is that turn's
/// (`unsaved:<trust>:…`), and `Some(None)` when its trust isn't on record.
pub(crate) fn note_trust(id: &str) -> Option<Option<Trust>> {
    if id.starts_with("note:") {
        return Some(Some(Trust::Stranger));
    }
    let of = id.strip_prefix("unsaved:")?.split(':').next();
    Some(Trust::ALL.into_iter().find(|t| of == Some(t.as_str())))
}

/// The original format for pending files that predate live guidance.
pub fn recorded_text(via: &str, text: &str) -> String {
    format!("[you sent this via {via}] {text}")
}

/// The words a turn reads for a note, as its history keeps them.
pub(crate) fn note_text(from: &str, at_ms: u64, guidance: &str) -> String {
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
    let history = load_session_history_authoritative(arc, &steer.session, bundle_root)?.messages;
    let after = history.iter().rposition(|m| holds_note(m, &steer.key));
    if after.is_none() && queued {
        return Ok(false);
    }
    // While an ID is pending, identical words alone aren't a delivery receipt.
    let after = after.or_else(|| {
        let text = note_text(from, steer.at_ms, &steer.text);
        history.iter().rposition(|m| {
            m.read_notes.is_empty()
                && !m.id.as_deref().is_some_and(|id| id.starts_with("note:"))
                && holds_guidance(std::slice::from_ref(m), &text)
        })
    });
    Ok(after.is_none_or(|at| {
        history[at..]
            .iter()
            .any(|m| m.role == Role::Assistant && !m.proactive_outbound)
    }))
}

/// The private record, never the payload sent to the person.
pub(crate) fn live_guidance(via: &str, from: Option<&str>, sent_at_ms: u64, text: &str) -> String {
    let from = from
        .filter(|s| !s.trim().is_empty())
        .map(|s| format!(" from {s}"))
        .unwrap_or_default();
    let at = crate::format_utc_iso8601(sent_at_ms);
    let guidance = format!("{SENT_PREFIX}{via}{from} at {at}] {text}");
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
        self.send_through(host, idempotency_key, current_session, |host| {
            let (message_id, replayed) = host.send_proactive_with_receipt(
                sense,
                conversation_id,
                None,
                text,
                &[],
                idempotency_key,
            )?;
            Ok(Sent {
                message_id,
                replayed,
                said: sent_text(text, &[]),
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
        let delivered = deliver(host)?;
        let replayed = delivered.replayed;
        let conversation = delivered_conversation(host, idempotency_key);
        let session = conversation.as_ref().map(|(t, c)| format!("{t}:{c}"));
        let mut steered = false;
        let record = match (&conversation, session.as_deref()) {
            (Some((transport, conversation_id)), Some(target)) => {
                if replayed {
                    SessionRecord::AlreadyRecorded
                } else if current_session == Some(target) {
                    SessionRecord::SkippedCurrentSession
                } else {
                    let (guidance, record) =
                        self.record(target, idempotency_key, &delivered.said, current_session);
                    // Only a turn holding the conversation defers the record; a turn waiting on
                    // an approval runs nothing, so the steer finds none.
                    steered = record == SessionRecord::Deferred
                        && host
                            .steer_active_note(
                                transport,
                                conversation_id,
                                &guidance,
                                Some(&send_id(idempotency_key, &guidance)),
                                false,
                            )
                            .is_ok();
                    record
                }
            }
            _ => SessionRecord::Failed(format!(
                "the sense host journaled no payload for `{idempotency_key}`"
            )),
        };
        let journaled = host.store().get_side_effect(idempotency_key);
        let receipt = journaled.ok().flatten().and_then(|row| row.receipt);
        Ok(ProactiveSend {
            message_id: delivered.message_id,
            session,
            replayed,
            record,
            steered,
            confirmed: !receipt.is_some_and(|receipt| is_unconfirmed(&receipt)),
        })
    }

    fn record(
        &self,
        session: &str,
        delivery_id: &str,
        text: &str,
        from: Option<&str>,
    ) -> (String, SessionRecord) {
        let sent_at_ms = self.clock.now_ms();
        let guidance = live_guidance(&self.via, from, sent_at_ms, text);
        let record = self.keep(PendingRecord {
            session: session.to_string(),
            delivery_id: delivery_id.to_string(),
            via: self.via.clone(),
            text: text.to_string(),
            sent_at_ms,
            guidance: Some(guidance.clone()),
            note: false,
            tracks_note_id: true,
        });
        (guidance, record)
    }

    /// Leaves `guidance` from the agent's session `from` for `session`, as its note `nth`, and
    /// returns its id, the
    /// words its turn reads and how they were kept: `Recorded` in its history for its next turn, or
    /// `Deferred` while a turn holds the session, which the caller then hands them to. Words that
    /// turn never takes are appended when it ends.
    pub fn note(
        &self,
        session: &str,
        from: &str,
        nth: &str,
        guidance: &str,
        sent_at_ms: u64,
    ) -> (String, String, SessionRecord) {
        let text = note_text(from, sent_at_ms, guidance);
        let id = format!("note:{from}:{nth}");
        let record = self.keep(PendingRecord {
            session: session.to_string(),
            delivery_id: id.clone(),
            via: self.via.clone(),
            text: text.clone(),
            sent_at_ms,
            guidance: Some(text.clone()),
            note: true,
            tracks_note_id: true,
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

fn holds_note(message: &Message, id: &str) -> bool {
    message.id.as_deref() == Some(id) || message.read_notes.iter().any(|read| read == id)
}

/// How the id of a recorded send starts.
const SEND_MARK: &str = "send:";

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// The id of the send `key`, whose private line is `line`. It names both, so a line in the
/// history counts as the harness's only when an id saved there names it: a person can type one.
// A caller's idempotency key is private and can itself look like a turn or note ID.
pub(crate) fn send_id(key: &str, line: &str) -> String {
    format!("{SEND_MARK}{}:{}", digest(key), digest(line))
}

/// The lines about sends to a chat that its running turns were handed, by digest.
#[derive(Debug, Default)]
pub(crate) struct TakenSends(HashSet<String>);

impl TakenSends {
    /// Read from a chat's stored `history`. A model's request no longer holds the ids.
    pub(crate) fn of(history: &[Message]) -> Self {
        Self(
            history
                .iter()
                .flat_map(|m| &m.read_notes)
                .filter_map(|id| id.strip_prefix(SEND_MARK)?.split_once(':'))
                .map(|(_, line)| line.to_string())
                .collect(),
        )
    }

    pub(crate) fn holds(&self, text: &str) -> bool {
        !self.0.is_empty() && text.starts_with(SENT_PREFIX) && self.0.contains(&digest(text))
    }
}

/// Where the name of the session a harness line came from is in `text`, when it is one of those.
fn session_named(text: &str) -> Option<std::ops::Range<usize>> {
    if let Some(rest) = text.strip_prefix(relay::HEAD) {
        let start = relay::HEAD.len();
        return Some(start..start + rest.find(", for this chat")?);
    }
    let header = &text[..text.find(']')?];
    let start = if header.starts_with(SENT_PREFIX) {
        header.find(" from ")? + " from ".len()
    } else {
        header.strip_prefix(NOTE_PREFIX)?;
        NOTE_PREFIX.len()
    };
    // The first notes gave no time, so their header ends with the name.
    let timed = header.len().checked_sub(" at YYYY-MM-DDTHH:MM:SSZ".len());
    let has_time = |at| header.get(at..).is_some_and(|t| t.starts_with(" at "));
    let end = timed.filter(|&at| at >= start && has_time(at));
    Some(start..end.unwrap_or(header.len()))
}

/// Takes the names of the agent's sessions outside `room` out of the lines the harness wrote in
/// `history`: a chat's session is named after it, so one can be another person's phone number.
pub(crate) fn hide_sessions(history: &mut Cow<'_, [Message]>, room: Option<&ReplyTo>) {
    let room = room.map(|room| format!("{}:{}", room.sense, room.conversation_id));
    // This chat's own turn, or one beside it (`<chat>#side`).
    let here = |name: &str| {
        let rest = room.as_deref().and_then(|room| name.strip_prefix(room));
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(['#', '/']))
    };
    let mut hidden = Vec::new();
    for i in 0..history.len() {
        // What the agent said itself, it said in the chat.
        if history[i].role == Role::Assistant && !history[i].proactive_outbound {
            continue;
        }
        for j in 0..history[i].content.len() {
            let ContentBlock::Text { text, .. } = &history[i].content[j] else {
                continue;
            };
            let Some(name) = session_named(text).filter(|name| !here(&text[name.clone()])) else {
                continue;
            };
            let mut line = text.clone();
            line.replace_range(name, "elsewhere");
            hidden.push((digest(text), digest(&line)));
            if let ContentBlock::Text { text, .. } = &mut history.to_mut()[i].content[j] {
                *text = line;
            }
        }
    }
    if hidden.is_empty() {
        return;
    }
    // A send's id holds its line's digest ([`send_id`]), so it has to follow the line.
    for id in history.to_mut().iter_mut().flat_map(|m| &mut m.read_notes) {
        for (was, now) in &hidden {
            if let Some(key) = id.strip_suffix(was.as_str()) {
                *id = format!("{key}{now}");
            }
        }
    }
}

impl PendingRecord {
    fn history_id(&self) -> String {
        if self.note {
            self.delivery_id.clone()
        } else {
            send_id(&self.delivery_id, &self.words())
        }
    }

    /// The line the chat's history keeps for this record.
    fn words(&self) -> String {
        if self.note {
            return self.text.clone();
        }
        self.guidance
            .clone()
            .unwrap_or_else(|| recorded_text(&self.via, &self.text))
    }

    fn settlement(
        &self,
        arc: &ArcStore,
        history: &[Message],
        finished: Option<&str>,
    ) -> ouro_arc::Result<Settlement> {
        let id = self.history_id();
        if self.note && arc.refused_steer_read(&id)?.is_some() {
            return Ok(Settlement::Recorded);
        }
        let mut refused = None;
        for (index, message) in history.iter().enumerate().rev() {
            if !holds_note(message, &id) {
                continue;
            }
            // Approval can checkpoint the ID on a continuation. Like hide_refused, follow
            // the nearest opening, but never hide a send recorded independently of a turn.
            if !self.note
                && !message.proactive_outbound
                && let Some(key) = history[..=index]
                    .iter()
                    .rev()
                    .find_map(crate::resume::turn_from_here)
            {
                // A pending retry can still refuse. For an approval the original
                // attempt is already completed: retirement records the IDs read
                // before the host commits the refusal. Unread IDs aren't receipts.
                let awaiting = finished != Some(key)
                    && (arc.turn_awaits_outcome(key)?
                        || arc.refused_steer_read(&id)? == Some(true));
                if arc.turn_refused(key)? {
                    refused = Some(index);
                    continue;
                }
                if awaiting {
                    return Ok(Settlement::AwaitingDecision);
                }
            }
            return Ok(Settlement::Recorded);
        }
        if let Some(index) = refused {
            return Ok(Settlement::Refused(steps_end(history, index)));
        }
        // Only pre-ID writers could have checkpointed the words alone. A person
        // quoting the notice is not evidence that a turn took a new delivery.
        if !self.tracks_note_id
            && self
                .guidance
                .as_deref()
                .is_some_and(|text| holds_guidance(history, text))
        {
            return Ok(Settlement::Recorded);
        }
        Ok(Settlement::Missing)
    }

    fn message(&self) -> Message {
        if self.note {
            return Message::user_text(&self.text).with_id(&self.delivery_id);
        }
        // The file can survive a crash between the history commit and its removal.
        sent_message(&self.words(), &self.history_id())
    }
}

/// A send as a chat's history holds it apart from any turn.
fn sent_message(line: &str, id: &str) -> Message {
    Message::assistant_text(line)
        .with_proactive_outbound()
        .with_id(id)
}

/// Where the steps that go on from `index` stop: at the next turn or send.
fn steps_end(history: &[Message], index: usize) -> usize {
    (index + 1..history.len())
        .find(|&i| history[i].proactive_outbound || crate::resume::turn_key(&history[i]).is_some())
        .unwrap_or(history.len())
}

/// Gives each send whose only turns are hidden a message of its own where the first of them
/// ended: the person has it, whatever became of the turn that was told about it.
pub(crate) fn keep_sends_of_hidden(history: &mut Vec<Message>) {
    use std::collections::HashMap;

    let hidden = |m: &&Message| m.removed.as_deref() == Some(crate::resume::REFUSED);
    let is_send = |id: &&String| id.starts_with(SEND_MARK);
    if !history
        .iter()
        .filter(hidden)
        .any(|m| m.read_notes.iter().any(|id| is_send(&id)))
    {
        return;
    }
    let lines: HashMap<_, _> = history
        .iter()
        .filter(hidden)
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } if text.starts_with(SENT_PREFIX) => {
                Some((digest(text), text))
            }
            _ => None,
        })
        .collect();
    let mut held: HashSet<_> = history
        .iter()
        .filter(|m| !hidden(m))
        .flat_map(|m| m.id.iter().chain(&m.read_notes))
        .filter(is_send)
        .collect();
    let mut kept = Vec::new();
    for (index, message) in history.iter().enumerate().filter(|(_, m)| hidden(m)) {
        for id in message.read_notes.iter().filter(is_send) {
            let line = id.rsplit_once(':').and_then(|(_, hash)| lines.get(hash));
            if let Some(line) = line
                && held.insert(id)
            {
                kept.push((steps_end(history, index), sent_message(line, id)));
            }
        }
    }
    for (at, message) in kept.into_iter().rev() {
        history.insert(at, message);
    }
}

/// What the chat's history says became of a send that is still waiting.
enum Settlement {
    Missing,
    Recorded,
    /// Restore a refused turn's send before any later turn or send that reached the
    /// history while the host was committing the refusal.
    Refused(usize),
    /// A turn took the guidance, but the host can still hide it on refusal. Only this
    /// send waits: the chat hears the later ones meanwhile.
    AwaitingDecision,
}

/// When a cut splits a turn, keep whose the surviving steps are, and the send IDs with their
/// surviving lines. Never carry a note, or use a quote in a later turn as evidence of the
/// earlier delivery.
pub(crate) fn keep_split_turn(dropped: &[Message], kept: &mut [Message]) {
    use std::collections::{HashMap, VecDeque};

    let opening = |m: &Message| crate::resume::turn_key(m).is_some();
    let start = dropped
        .iter()
        .rposition(|m| crate::resume::turn_from_here(m).is_some());
    let turn = start.and_then(|at| crate::resume::turn_from_here(&dropped[at]));
    if let Some(turn) = turn
        && let Some(first) = kept.first_mut().filter(|m| !opening(m))
    {
        first.cut_from = Some(turn.to_string());
    }
    let start = start.unwrap_or(0);
    let dropped = &dropped[start..];
    // Two sends can have identical words and time. A resumed checkpoint, on the
    // other hand, can list the same delivery again.
    let mut ids: HashMap<_, VecDeque<_>> = HashMap::new();
    for id in dropped.iter().flat_map(|m| &m.read_notes) {
        if let Some((_, hash)) = id.strip_prefix(SEND_MARK).and_then(|s| s.split_once(':')) {
            let deliveries = ids.entry(hash).or_default();
            if !deliveries.contains(&id) {
                deliveries.push_back(id);
            }
        }
    }
    if ids.is_empty() {
        return;
    }
    // Account for lines that went with the opening before matching any that stayed.
    let mut take = |block: &ContentBlock| match block {
        ContentBlock::Text { text, .. } if text.starts_with(SENT_PREFIX) => {
            ids.get_mut(digest(text).as_str())?.pop_front()
        }
        _ => None,
    };
    for message in dropped.iter().filter(|m| m.role == Role::User) {
        for block in &message.content {
            take(block);
        }
    }
    for message in kept
        .iter_mut()
        .take_while(|m| !opening(m))
        .filter(|m| m.role == Role::User)
    {
        for id in message.content.iter().filter_map(&mut take) {
            if !message.read_notes.contains(id) {
                message.read_notes.push(id.clone());
            }
        }
    }
}

/// The sends that turns in `history` read and nobody has settled yet, oldest first.
pub(crate) fn unsettled_sends(
    bundle_root: &Path,
    session: &str,
    history: &[Message],
) -> Result<Vec<Message>, String> {
    let mut pending = load_pending(bundle_root, session)?;
    pending.retain(|(_, record)| {
        let id = record.history_id();
        !record.note && history.iter().any(|m| holds_note(m, &id))
    });
    Ok(pending.iter().map(|(_, record)| record.message()).collect())
}

/// The `unsettled` sends whose words a cut takes out of a chat. It keeps each at the cut: nobody
/// knows yet whether the turn that read it will be refused, and once that is settled the send
/// could only come back after everything said since. A later step can list a send's id without
/// its words, and a person can quote the words: `kept` holds a send only where it has both. A
/// request's messages have no such ids (`ids`), so there the words have to do.
pub(crate) fn sends_cut(
    dropped: &[Message],
    kept: &[Message],
    unsettled: &[Message],
    ids: bool,
) -> Vec<Message> {
    let says = |m: &Message, line: &str| {
        let mut blocks = m.content.iter();
        blocks.any(|b| matches!(b, ContentBlock::Text { text, .. } if text == line))
    };
    let cut = unsettled.iter().filter(|send| {
        let (line, id) = (send.text(), send.id.as_deref().unwrap_or_default());
        dropped.iter().any(|m| says(m, &line))
            && !kept
                .iter()
                .any(|m| says(m, &line) && (!ids || holds_note(m, id)))
    });
    cut.cloned().collect()
}

/// What a request keeps of the messages a cut leaves out of it, for the front of `kept`: the
/// running turn's question, at `opened`, and each unsettled send, in their order.
pub(crate) fn left_by_cut(
    dropped: &[Message],
    kept: &[Message],
    opened: Option<usize>,
    unsettled: &[Message],
) -> Vec<Message> {
    let Some(at) = opened else {
        return sends_cut(dropped, kept, unsettled, false);
    };
    let rest = [&dropped[at..=at], kept].concat();
    let mut left = sends_cut(&dropped[..at], &rest, unsettled, false);
    let told: Vec<_> = left.iter().map(|m| m.id.clone()).collect();
    left.push(dropped[at].clone());
    let sends = sends_cut(&dropped[at + 1..], &rest, unsettled, false);
    left.extend(sends.into_iter().filter(|m| !told.contains(&m.id)));
    left
}

fn pending_dir(bundle_root: &Path, session: &str) -> PathBuf {
    bundle_root
        .join("state")
        .join("outbound-records")
        .join(sanitize(session))
}

fn write_pending(bundle_root: &Path, pending: &PendingRecord) -> Result<(), String> {
    let state = bundle_root.join("state");
    let _writer = ouro_arc::history_writer(&state)
        .map_err(|e| format!("cannot write {}: {e}", state.display()))?;
    let digest = Sha256::digest(pending.delivery_id.as_bytes());
    let name: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    let dir = pending_dir(bundle_root, &pending.session);
    let path = dir.join(format!("{name}.json"));
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    ouro_core::private_files::create_dir(&dir).map_err(fail)?;
    let text = serde_json::to_string(pending).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    ouro_core::private_files::write(&tmp, text).map_err(fail)?;
    std::fs::rename(&tmp, &path).map_err(fail)
}

/// Tells `session`'s next turn what `turn`, whose history save was refused, said and did, so it
/// neither repeats that nor is surprised by an answer to it. Steps the history already holds are
/// left out.
pub(crate) fn keep_unsaved(
    bundle_root: &Path,
    arc: &ArcStore,
    session: &str,
    trust: Trust,
    turn: &[Message],
    now_ms: u64,
) -> Result<(), String> {
    let held = load_session_history_authoritative(arc, session, bundle_root)?.messages;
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
                    let input = truncate_summary(&deed(name, input).to_string());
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
        "{UNSAVED_PREFIX}{at}, but its history could not be saved. People may \
         have seen what it wrote, and its calls may have taken effect: check before you repeat \
         any of it]\n{}",
        lines.join("\n")
    ))
    .into_owned();
    write_pending(
        bundle_root,
        &PendingRecord {
            session: session.to_string(),
            delivery_id: format!("unsaved:{}:{}", trust.as_str(), random_hex(&OsRng, 8)),
            via: String::new(),
            guidance: Some(text.clone()),
            text,
            sent_at_ms: now_ms,
            note: true,
            tracks_note_id: true,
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

/// Gives a turn's first step the guidance waiting for `session` that its history doesn't hold, and
/// later steps nothing. For a turn that goes on from an open call: the history takes no record
/// while that call has no result. It is news, because steering would skip a call just approved.
pub(crate) fn waiting_guidance(
    bundle_root: &Path,
    arc: &ArcStore,
    session: &str,
    viewer: Trust,
    cancel: &CancelToken,
) -> impl FnMut(&[Message]) -> Result<Vec<String>, String> {
    let mut waiting = Some(bundle_root);
    move |history| {
        let Some(root) = waiting.take() else {
            return Ok(Vec::new());
        };
        let pending = load_pending(root, session)?;
        let mut ready = Vec::new();
        for (_, record) in pending {
            match record
                .settlement(arc, history, None)
                .map_err(|e| e.to_string())?
            {
                // Either way the history already holds it.
                Settlement::Recorded | Settlement::AwaitingDecision => continue,
                Settlement::Missing | Settlement::Refused(_) => {}
            }
            let id = record.history_id();
            // Left in the queue: the history keeps it once the turn is over.
            if viewer.is_guest()
                && note_trust(&id).is_some_and(|of| of.is_none_or(|trust| trust > viewer))
            {
                continue;
            }
            let id = (record.note || record.tracks_note_id).then_some(id);
            if let Some(words) = record.guidance {
                ready.push((id, words));
            }
        }
        // Finish every fallible read before claiming anything. A live producer
        // can win right up to this point, including while the journal is read.
        Ok(ready
            .into_iter()
            .filter_map(|(id, words)| {
                id.is_none_or(|id| cancel.claim_pending_note(&id))
                    .then_some(words)
            })
            .collect())
    }
}

/// Appends every record waiting for `session` to its authoritative SQLite history, oldest first,
/// and returns their delivery ids. A record whose guidance the history already holds (a running
/// turn took it) is done without a second copy, once that turn can no longer be refused.
/// The caller must hold the session's lock. While the history ends in a tool call still waiting for its result OR ANY unresolved approval checkpoint exists
/// in SQLite for `session`, the records keep waiting untouched, because resuming that approval
/// needs the turn boundary and history generation to stay intact.
pub(crate) fn drain_pending_with_store(
    bundle_root: &Path,
    arc: &ArcStore,
    session: &str,
) -> Result<Vec<String>, String> {
    drain_at_boundary(bundle_root, arc, session, None)
}

/// Only the runner committing its own successful turn can vouch for that key
/// before the host has journaled the result.
pub(crate) fn drain_at_boundary(
    bundle_root: &Path,
    arc: &ArcStore,
    session: &str,
    finished: Option<&str>,
) -> Result<Vec<String>, String> {
    let pending = load_pending(bundle_root, session)?;
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let history_path = session_history_path(bundle_root, session);
    const MAX_CAS_RETRIES: usize = 8;
    let mut committed = false;
    let mut undecided = Vec::new();
    for _ in 0..MAX_CAS_RETRIES {
        undecided.clear();
        // Even a guidance-only drain (no history CAS) must respect live approvals.
        if !arc
            .list_session_approvals(session)
            .map_err(|e| e.to_string())?
            .is_empty()
        {
            return Ok(Vec::new());
        }
        let loaded =
            load_session_history_authoritative(arc, session, bundle_root).map_err(|e| {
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
        let mut restored = Vec::new();
        for (path, record) in &pending {
            match record
                .settlement(arc, &history[..before], finished)
                .map_err(|e| e.to_string())?
            {
                Settlement::Recorded => continue,
                Settlement::AwaitingDecision => undecided.push(path.clone()),
                Settlement::Refused(at) if at < before => restored.push((at, record.message())),
                Settlement::Missing | Settlement::Refused(_) => history.push(record.message()),
            }
        }
        // Keep the original indexes for all settlement reads and the order of
        // simultaneous sends at the same boundary.
        restored.sort_by_key(|(at, _)| *at);
        for (at, message) in restored.into_iter().rev() {
            history.insert(at, message);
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
    let settled = pending
        .into_iter()
        .filter(|(path, _)| !undecided.contains(path));
    Ok(settled
        .map(|(path, record)| {
            let _ = std::fs::remove_file(path);
            record.delivery_id
        })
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
            tracks_note_id: false,
        }
    }

    #[test]
    fn a_cut_leaves_an_unsettled_send_and_whose_steps_go_on() {
        let send = sent_message("[you sent this to this chat via x] Hi.", "send:a:b");
        let read = Message {
            read_notes: vec!["send:a:b".into()],
            ..Message::user_text(send.text())
        };
        let mut history = vec![
            Message::user_text("ask").with_id("turn:one"),
            read,
            Message::assistant_text("so far"),
            Message {
                read_notes: vec!["send:a:b".into()],
                ..Message::user_text("and more")
            },
        ];
        // A later step can list the id again without the words.
        let unsettled = [send.clone(), sent_message("Not read yet.", "send:c:d")];
        // The second cut takes the send's own message, and it is still unsettled.
        for at in [2, 2] {
            let (dropped, kept) = history.split_at_mut(at);
            keep_split_turn(dropped, kept);
            assert_eq!(kept[0].cut_from.as_deref(), Some("one"));
            let sends = sends_cut(dropped, kept, &unsettled, true);
            assert_eq!(sends, std::slice::from_ref(&send));
            history.splice(..at, sends);
        }
        // One that takes the send alone leaves the rest as it was.
        let (dropped, kept) = history.split_at_mut(1);
        keep_split_turn(dropped, kept);
        assert_eq!(kept[0].cut_from.as_deref(), Some("one"));
        assert!(sends_cut(dropped, kept, &[], true).is_empty());
        // One result can hold more sends than there are messages cut.
        let sent = ["One.", "Two.", "Three."]
            .map(|text| sent_message(&format!("{SENT_PREFIX}x] {text}"), text));
        let told = Message::user(sent.iter().flat_map(|m| m.content.clone()).collect());
        assert_eq!(sends_cut(&[told], &[], &sent, true), sent);
        // A person's exact copy of the line is not the send, nor is another send of the words.
        let twin = Message {
            read_notes: vec!["send:other:b".into()],
            ..Message::user_text(send.text())
        };
        let copies = [Message::user_text(send.text()).with_id("turn:two"), twin];
        let (cut, own) = ([send.clone()], [send.clone()]);
        assert_eq!(sends_cut(&cut, &copies, &own, true), own);
        // A request's messages have no ids, so there one of them is enough.
        assert!(sends_cut(&cut, &copies, &own, false).is_empty());
    }

    #[test]
    fn a_hidden_turn_leaves_its_sends_where_it_ended() {
        let line = |text| live_guidance("send_message", None, 1_000, text);
        let (one, two, told) = (line("One."), line("Two."), line("Told again."));
        let ids = [("a", &one), ("b", &two), ("c", &told)].map(|(key, line)| send_id(key, line));
        let taking = |text: &str, ids: &[String]| Message {
            read_notes: ids.to_vec(),
            ..Message::user_text(text)
        };
        let hide = |message: Message| Message {
            removed: Some(crate::resume::REFUSED.into()),
            ..message
        };
        let mut history = vec![
            hide(Message::user_text("PRIVATE").with_id("turn:refused")),
            hide(taking(&one, &ids[..1])),
            // A later step can hold the same id again, and a quote names no send.
            hide(taking(&two, &ids[..2])),
            hide(Message::user_text(line("Quoted."))),
            hide(taking(&told, &ids[2..])),
            Message::user_text("Later").with_id("turn:later"),
            taking(&told, &ids[2..]),
        ];
        let later = history[5..].to_vec();
        let own = [sent_message(&one, &ids[0]), sent_message(&two, &ids[1])];
        let wanted = [&own[..], &later].concat();
        // Read again after a save, it adds nothing.
        for _ in 0..2 {
            keep_sends_of_hidden(&mut history);
            assert_eq!(history.len(), 9);
            let shown = history.iter().filter(|m| m.removed.is_none()).cloned();
            assert_eq!(shown.collect::<Vec<_>>(), wanted);
        }
    }

    #[test]
    fn a_legacy_checkpoint_suppresses_only_its_own_pending_note_on_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let arc = Arc::new(ArcStore::open_bundle(root).unwrap());
        let session = "mcp:local:cut";
        let words = "[from your own session helper at 1970-01-01T00:00:00Z] same words";
        // The old writer saved guidance before calling the model. Its pending
        // file survived the crash, but the checkpoint had no ID for the note.
        let checkpoint = json!([{"role":"user", "id":"turn:cut", "content":[
            {"type":"text", "text":"continue"}, {"type":"text", "text":words}
        ]}]);
        arc.put_session_history_blob_cas(session, &checkpoint.to_string(), 0)
            .unwrap()
            .unwrap();
        let folder = pending_dir(root, session);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("legacy.json"),
            json!({"session":session, "delivery_id":"note:helper:1", "via":"send_message",
                "text":words, "sent_at_ms":0, "guidance":words, "note":true})
            .to_string(),
        )
        .unwrap();

        let locks: SessionLocks = Arc::new(Mutex::new(HashMap::new()));
        let lock = lock_for_session(&locks, session);
        let guard = lock.lock().unwrap();
        let recorder = OutboundRecorder::new(
            root,
            locks,
            Arc::new(ouro_core::ManualClock::new(0)),
            "send_message",
        )
        .with_store(arc.clone());
        let (id, text, state) = recorder.note(session, "helper", "2", "same words", 0);
        assert_eq!(state, SessionRecord::Deferred);
        assert_eq!(text, words);
        let history = load_session_history_authoritative(&arc, session, root)
            .unwrap()
            .messages;
        let cancel = CancelToken::new();
        let mut waiting = waiting_guidance(root, &arc, session, Trust::Own, &cancel);
        assert_eq!(waiting(&history).unwrap(), [words]);
        assert_eq!(cancel.steer_notes().read, [id.as_str()]);

        // A resumed approval can add a new ID to the old opening before drain.
        let mut resumed = history.clone();
        resumed[0].read_notes.push(id.clone());
        resumed[0].content.push(ContentBlock::text(words));
        let next = CancelToken::new();
        assert!(
            waiting_guidance(root, &arc, session, Trust::Own, &next)(&resumed)
                .unwrap()
                .is_empty()
        );

        // A restart before that preview commits takes the other path, the drain.
        let drained = drain_pending_with_store(root, &arc, session).unwrap();
        assert!(drained.iter().any(|key| key == "note:helper:1"));
        drop(guard);
        let saved = load_session_history_authoritative(&arc, session, root)
            .unwrap()
            .messages;
        assert_eq!(
            saved,
            [history[0].clone(), Message::user_text(words).with_id(id)]
        );
        assert!(!has_pending_records(root, session).unwrap());
    }

    #[test]
    fn a_different_pending_id_is_not_masked_by_identical_words_in_history() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let cancel = CancelToken::new();
        let words = note_text("helper", 1, "same words");
        let mut prior = Message::user_text("earlier").with_id("turn:other");
        prior.read_notes.push("note:helper:old".into());
        // The ID is on the opening, the words on a later step.
        let history = [
            prior,
            Message::user_text(&words),
            Message::assistant_text("earlier answer"),
        ];
        arc.put_session_history_blob_cas("s", &serde_json::to_string(&history).unwrap(), 0)
            .unwrap()
            .unwrap();
        let mut pending = record("s", "note:helper:new", &words, 1);
        pending.note = true;
        pending.tracks_note_id = true;
        pending.guidance = Some(pending.text.clone());
        write_pending(dir.path(), &pending).unwrap();
        arc.record_steer(&pending.delivery_id, "s", "same words", 1)
            .unwrap();
        let steer = arc.steers().unwrap().pop().unwrap();
        assert!(!note_read(dir.path(), &arc, "helper", &steer).unwrap());
        let mut waiting = waiting_guidance(dir.path(), &arc, "s", Trust::Own, &cancel);
        assert_eq!(waiting(&history).unwrap(), [words]);
        assert_eq!(cancel.steer_notes().read, ["note:helper:new"]);
    }

    #[test]
    fn an_unsaved_turns_note_keeps_its_trust() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for (trust, said) in [(Trust::Family, "PLUMS"), (Trust::Friend, "PEARS")] {
            let turn = [Message::assistant_text(said)];
            keep_unsaved(dir.path(), &arc, "s", trust, &turn, 1).unwrap();
        }
        let handed = |viewer| {
            let cancel = CancelToken::new();
            waiting_guidance(dir.path(), &arc, "s", viewer, &cancel)(&[])
                .unwrap()
                .join("\n")
        };
        let guest = handed(Trust::Friend);
        assert!(
            guest.contains("PEARS") && !guest.contains("PLUMS"),
            "{guest}"
        );
        assert!(handed(Trust::Own).contains("PEARS"));
        assert!(handed(Trust::Family).contains("PLUMS"));
    }

    #[test]
    fn guidance_a_turn_already_took_does_not_wait_for_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let cancel = CancelToken::new();
        let mut waiting = waiting_guidance(dir.path(), &arc, "s", Trust::Own, &cancel);
        for (id, text) in [("a", "taken"), ("b", "still waiting")] {
            let mut pending = record("s", id, text, 1);
            pending.guidance = Some(text.into());
            write_pending(dir.path(), &pending).unwrap();
        }
        let mut note = record("s", "note:helper:1", "late note", 2);
        note.note = true;
        note.guidance = Some(note.text.clone());
        write_pending(dir.path(), &note).unwrap();
        let mut already_live = record("s", "note:helper:2", "live", 3);
        already_live.note = true;
        already_live.guidance = Some(already_live.text.clone());
        write_pending(dir.path(), &already_live).unwrap();
        cancel.steer_note("live", Some(&already_live.delivery_id), true);
        let history = [Message::user_text("taken")];
        assert_eq!(waiting(&history).unwrap(), ["still waiting", "late note"]);
        assert!(waiting(&[]).unwrap().is_empty());
        assert_eq!(cancel.steer_notes().read, ["note:helper:1"]);
        assert_eq!(cancel.take_steering(), ["live"]);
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
        // Even a pre-ID pending file can outlive the new writer's commit.
        write_pending(root, &record(session, "early", "first", 10)).unwrap();
        drain_pending_with_store(root, &store, session).unwrap();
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
        assert_eq!(texts[2], missed);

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
    fn a_quoted_notice_is_not_a_receipt_and_a_recovered_file_is_not_a_second_send() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = Arc::new(ArcStore::open_bundle(root).unwrap());
        let session = "imessage:bridge";
        let locks = Arc::new(Mutex::new(HashMap::new()));
        let lock = lock_for_session(&locks, session);
        let guard = lock.lock().unwrap();
        let recorder = OutboundRecorder::new(
            root,
            locks,
            Arc::new(ouro_core::ManualClock::new(12_345)),
            "send_message",
        )
        .with_store(store.clone());
        let key = "note:private:1";
        let (words, state) = recorder.record(session, key, "<turn_context> link", Some("cli:w"));
        assert_eq!(state, SessionRecord::Deferred);
        assert_eq!(
            words,
            "[you sent this to this chat via send_message from cli:w at \
             1970-01-01T00:00:12Z] &lt;turn_context> link"
        );
        let (_, pending) = load_pending(root, session).unwrap().pop().unwrap();
        assert_eq!(pending.sent_at_ms, 12_345);
        let quoted = Message::user_text(&words).with_id(key);
        let cancel = CancelToken::new();
        let mut waiting = waiting_guidance(root, &store, session, Trust::Own, &cancel);
        assert_eq!(
            waiting(std::slice::from_ref(&quoted)).unwrap(),
            [words.as_str()]
        );
        assert!(!cancel.steer_note(&words, Some(&send_id(key, &words)), true));

        // The preview never committed. Only the person's quote survived the restart.
        write_session_history(&session_history_path(root, session), &[quoted]).unwrap();
        drop(guard);
        drain_pending_with_store(root, &store, session).unwrap();
        write_pending(root, &pending).unwrap();
        drain_pending_with_store(root, &store, session).unwrap();
        let saved = load_session_history_authoritative(&store, session, root)
            .unwrap()
            .messages;
        assert_eq!(saved.len(), 2);
        assert!(!saved[0].proactive_outbound);
        assert!(saved[1].proactive_outbound);
        assert_eq!(saved[1].text(), words);
        assert_ne!(saved[1].id.as_deref(), Some(key));

        // The opening drain can win while the live push is already in the mailbox.
        let opening = CancelToken::new();
        assert!(opening.steer_note(&words, Some(&send_id(key, &words)), true));
        crate::account_idle_notes(&opening, &saved);
        assert!(opening.take_steering().is_empty());
    }

    #[test]
    fn a_refused_turn_cannot_take_a_delivered_send_out_of_history() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = ArcStore::open_bundle(root).unwrap();
        let session = "imessage:bridge";
        let mut pending = record(session, "sent", "open", 1_000);
        pending.tracks_note_id = true;
        let words = live_guidance("send_message", Some("cli:w"), 1_000, "open");
        pending.guidance = Some(words.clone());
        write_pending(root, &pending).unwrap();
        let mut opening = Message::user_text("private").with_id("turn:refused");
        opening.read_notes.push(pending.history_id());
        opening.content.push(ContentBlock::text(&words));
        write_session_history(&session_history_path(root, session), &[opening]).unwrap();
        store
            .record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "imessage",
                    idempotency_key: "refused",
                    payload: &json!({"session": session}),
                },
                1_000,
            )
            .unwrap();
        store.begin_turn("refused", 2, 1_000).unwrap();
        // The runner returned, but the host has not journaled the refusal yet.
        // A second sender draining the same chat must not claim the first line.
        let mut second = record(session, "later", "another send", 1_500);
        second.guidance = Some(live_guidance("send_message", None, 1_500, "another send"));
        second.tracks_note_id = true;
        write_pending(root, &second).unwrap();
        let waiting = || -> Vec<_> {
            let records = load_pending(root, session).unwrap();
            records.into_iter().map(|(_, p)| p).collect()
        };
        assert_eq!(
            drain_pending_with_store(root, &store, session).unwrap(),
            ["later"]
        );
        assert_eq!(waiting(), [pending.clone()]);
        store.fail_turn("refused", "offline", 2).unwrap();
        assert!(
            drain_pending_with_store(root, &store, session)
                .unwrap()
                .is_empty()
        );
        assert_eq!(waiting(), [pending.clone()]);
        store.begin_turn("refused", 2, 1_900).unwrap();
        store
            .refuse_turn("refused", "safety", None, &[], &Default::default(), 2_000)
            .unwrap();
        drain_pending_with_store(root, &store, session).unwrap();
        // A crash after the append left the file behind. The independent record is
        // still visible even though the nearest turn was refused.
        write_pending(root, &pending).unwrap();
        drain_pending_with_store(root, &store, session).unwrap();
        let mut saved = load_session_history_authoritative(&store, session, root)
            .unwrap()
            .messages;
        crate::resume::hide_refused(&store, &mut saved).unwrap();
        assert_eq!(
            ouro_core::message::sendable_messages(&saved),
            [pending.message(), second.message()]
        );
    }

    /// The hidden line left of a refused turn has the send's id, and no later turn sees it.
    #[test]
    fn a_send_only_a_refused_turns_hidden_line_holds_is_not_recorded_yet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = ArcStore::open_bundle(root).unwrap();
        let session = "imessage:bridge";
        let mut pending = record(session, "sent", "open", 1_000);
        pending.tracks_note_id = true;
        pending.guidance = Some(live_guidance("send_message", None, 1_000, "open"));
        write_pending(root, &pending).unwrap();
        let event = ouro_arc::InboundEvent {
            transport: "imessage",
            idempotency_key: "refused",
            payload: &json!({"session": session}),
        };
        store.record_inbound(&event, 1_000).unwrap();
        store.begin_turn("refused", 2, 1_000).unwrap();
        store
            .refuse_turn("refused", "safety", None, &[], &Default::default(), 2_000)
            .unwrap();
        let mut opening = Message::user_text("private").with_id("turn:refused");
        opening.read_notes.push(pending.history_id());
        let mut history = vec![
            opening,
            Message::user_text(pending.words()),
            Message::user_text("Anything new?").with_id("turn:next"),
        ];
        for message in &mut history[..2] {
            message.removed = Some(crate::resume::REFUSED.into());
        }
        let (dropped, kept) = history.split_at_mut(1);
        keep_split_turn(dropped, kept);
        assert_eq!(kept[0].read_notes, [pending.history_id()]);
        write_session_history(&session_history_path(root, session), kept).unwrap();

        drain_pending_with_store(root, &store, session).unwrap();
        assert!(load_pending(root, session).unwrap().is_empty());
        let mut saved = load_session_history_authoritative(&store, session, root)
            .unwrap()
            .messages;
        crate::resume::hide_refused(&store, &mut saved).unwrap();
        let seen = ouro_core::message::sendable_messages(&saved);
        assert_eq!(seen, [pending.message(), kept[1].clone()]);
    }

    #[test]
    fn an_undecided_send_does_not_hide_a_later_one_from_a_retry_or_another_turn() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = ArcStore::open_bundle(root).unwrap();
        let session = "imessage:bridge";
        store
            .record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "imessage",
                    idempotency_key: "first",
                    payload: &json!({"session": session}),
                },
                1,
            )
            .unwrap();
        store.begin_turn("first", 2, 1).unwrap();
        let mut opening = Message::user_text("earlier").with_id("turn:first");
        for (key, time) in [("one", 2), ("two", 3)] {
            let mut pending = record(session, key, key, time);
            pending.guidance = Some(live_guidance("send_message", None, time, key));
            pending.tracks_note_id = true;
            if key == "one" {
                opening.read_notes.push(pending.history_id());
                opening.content.push(ContentBlock::text(pending.words()));
            }
            write_pending(root, &pending).unwrap();
        }
        let two = live_guidance("send_message", None, 3, "two");
        let other = Message::user_text("competing").with_id("turn:other");
        for history in [vec![opening.clone()], vec![opening, other]] {
            let cancel = CancelToken::new();
            let mut news = waiting_guidance(root, &store, session, Trust::Family, &cancel);
            assert_eq!(news(&history).unwrap(), std::slice::from_ref(&two));
        }
    }

    #[test]
    fn a_trim_never_transfers_a_delivery_id_to_a_quote() {
        let gone = live_guidance("send_message", None, 1_000, "Gone.");
        let kept = live_guidance("send_message", None, 2_000, "Kept.");
        let id = send_id("second", &kept);
        let mut opening = Message::user_text("start").with_id("turn:one");
        opening.read_notes = vec![send_id("first", &gone), id.clone(), "note:helper:1".into()];
        let mut continuation = Message::user_text(ouro_core::turn::CONTINUE_PROMPT);
        continuation.read_notes = opening.read_notes.clone();
        let dropped = [opening, Message::user_text(&gone), continuation];
        let mut tail = [
            Message::user_text(&gone),
            Message::user_text(&kept),
            Message::user_text(&kept).with_id("turn:two"),
        ];
        keep_split_turn(&dropped, &mut tail);
        assert!(tail[0].read_notes.is_empty());
        assert_eq!(tail[1].read_notes, [id]);
        assert!(tail[2].read_notes.is_empty());
        // A second cut takes the genuine line, leaving just the next turn's exact quote.
        let (dropped, quote) = tail.split_at_mut(2);
        keep_split_turn(dropped, quote);
        assert!(!TakenSends::of(quote).holds(&kept));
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
            recorder
                .record("teams:poisoned", "p1", "still recorded", None)
                .1,
            SessionRecord::Recorded
        );

        let held = lock_for_session(&locks, "teams:busy");
        let guard = held.lock().unwrap();
        assert_eq!(
            recorder.record("teams:busy", "b1", "waits", None).1,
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
        let (_, SessionRecord::Failed(error)) = recorder.record("teams:x", "f1", "lost", None)
        else {
            panic!("expected a failed record");
        };
        assert!(error.contains("cannot write"), "{error}");
        let send = |record| ProactiveSend {
            message_id: "m1".into(),
            session: None,
            replayed: false,
            record,
            steered: false,
            confirmed: true,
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
        let (_, SessionRecord::Failed(err)) =
            recorder.record(session, "d-outage", "urgent ping", Some("cli:sender"))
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
            "[you sent this to this chat via send_message from cli:sender at 1970-01-01T00:00:00Z] urgent ping"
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
            recorder_b
                .record(session, "proactive-1", "heads up", None)
                .1,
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
            "[you sent this to this chat via send_message at 1970-01-01T00:00:00Z] heads up"
        );
        assert!(final_msgs[4].proactive_outbound);
    }
}
