//! The host: one pipeline for every sense. Inbound is journaled before it is acknowledged,
//! conversations are served one turn at a time in arrival order, every outbound write is
//! journaled as `attempted` before it happens, and recovery after a crash stops and
//! reconciles rather than guessing.
//!
//! A running turn can be steered: a follow-up from the same person joins it before its next
//! model step instead of waiting behind it, unless its sense marks it to queue, and a barge-in
//! cancels it at once (see [`crate::steer`]).
//!
//! A turn the model could not answer is replayed after a backoff wait while its sense stays
//! connected, not only when the sense reconnects (see [`crate::outage_replay`]).
//!
//! Pending approvals are kept in the store as well as in memory, so a
//! restarted host still knows them. A turn that answers one records its decision before the card
//! is let go, and a replay of that turn applies the recorded decision: an outage between an
//! answer and its reply never loses the answer or runs an approved step twice.

use crate::auth::Authenticator;
use crate::compose;
use crate::config::HostConfig;
use crate::contacts::{Contacts, SavedContacts};
use crate::control::{self, CONTROL_MIN_TRUST, ControlIntent};
use crate::friends::{self, FriendDirectory, FriendRecord};
use crate::identity::{self, BoundSender};
use crate::link::{LinkError, SenseLink, lock};
use crate::looks::{Looker, Looking, Looks};
use crate::media::{self, AttachmentError, OutboundFile, OutboundMedia, StagedMedia};
use crate::notice::{Notice, NoticeOutcome, NoticeRouter};
use crate::outage_replay::{Booking, Look, Replays};
use crate::outside;
use crate::relay::{self, Handed, Relayed};
use crate::runner::{
    ApprovalDecision, ApprovalPrompt, FrictionNote, Hears, Omission, ReplyTo, ResumeReply,
    TurnReply, TurnRequest, TurnRunner, Unplaced, Wrote, is_already_claimed_approval_reply,
};
use crate::steer::{self, ActiveTurn, SteerError, SteerReceipt};
use crate::transcribe;
use ouro_arc::{
    ALONE, ApprovalStop, ArcStore, CallMade, DEFAULT_QUERY_MAX_BYTES, DEFAULT_QUERY_MAX_ROWS,
    InboundEvent, InboundOutcome, MadeFor, Moment, MomentKind, OwedMessage, QueryOptions,
    RecoveryDecision, ReplayTurn, SideEffectAttempt, SideEffectPayloadKind, SideEffectRecord,
    SideEffectStatus, SideEffectWithPayloadOutcome, StoredSideEffectPayload, TurnRecovery,
    TurnStart, TurnStatus,
};
use ouro_core::exec::{CancelToken, Clock, Progress, Trust};
use ouro_core::message::{request_pointer, stored_item};
use ouro_core::outside::mark_inline;
use ouro_core::policy::{ApprovalDisposition, ApprovalStage, answer_needs};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{FrameReader, FrameWriter};
use ouro_sense_sdk::{
    A2aInboundStatusParams, A2aMessageState, A2aMessageStatus, A2aSubmission, ActionAuthorize,
    ActionCancel, ActionName, ActionRequest, ActionResult, AskedBy, AttachmentRef, BargeIn,
    ComposedUi, ContentBlock, Decision, DeliveryReceipt, Frame, HandshakeParams, HandshakeResult,
    HealthReport, HeartbeatAnswer, InboundAck, InboundParams, OutboundKind, OutboundParams,
    ReactionParams, RpcError, SILENT_BEATS, TakeOverParams, TypingParams, TypingState, UiAction,
    UiFact, UiStyle, UploadTimes, code, method,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

// The host's own store of approvals and the decisions turns made on them.
#[path = "copies.rs"]
mod copies;
pub use copies::{Copies, Refusal, Say};

// A message only one machine got, finished by another.
#[path = "handover.rs"]
mod handover;
pub use handover::{HandedOver, ROUTE_META, SoFar, Unfinished};

#[path = "asks.rs"]
mod asks;
pub use asks::{
    Ask, AskAnswer, answer_in, arrived, ask_send_key, asked_by, asked_in, bears_on_a_yes,
};

#[path = "decisions.rs"]
mod decisions;

// Messages the agent still owes an answer, and the turns that make sure they get one.
#[path = "owed.rs"]
mod owed;

pub use owed::{
    CHECK_IMESSAGE, OWED_ORIENT_AFTER_MS, OWED_WINDOW_MS, STALE_OWED_MS, owed_orientation,
};

#[path = "side.rs"]
mod side;
pub use side::{BRIEF, HANDED_BACK};

#[path = "telling.rs"]
mod telling;

#[path = "unanswered.rs"]
mod unanswered;
pub use unanswered::Unanswered;

// Somebody a friend brings into a group, and the one line a stranger gets.
#[path = "vouches.rs"]
mod vouches;
pub use vouches::Vouched;

#[path = "watch.rs"]
mod watch;

#[path = "busy_peer.rs"]
mod busy_peer;
pub use busy_peer::{PeerDelivery, PeerSender};

use decisions::{
    ApprovalIdentity, ApprovalOrigin, Approved, Decided, Decisions, Place, ResumedDisposition,
    ResumedRecord, Resuming, approval_digest_in_params, payload_carries_approval_digest,
    stored_payload_matches_approval,
};

const SEND_TIMEOUT: Duration = Duration::from_secs(15);
// 12 s: iMessage recovery lane 2026-12-27, the sense's 10 s VERDICT_BY plus 2 s
// for the response to reach us; margin is a guess, not a measured transport bound.
const IMESSAGE_CHECK_BUDGET: Duration = Duration::from_secs(12);
/// How long a turn or a look at a chat waits for that check.
// 3 s: agent ouroboros 2026-12-30, a look that asks answers within 5 (ouroboros#5551); guess
const CHECK_SOON: Duration = Duration::from_secs(3);

/// Whether `who`, a name or an id, is `friend`.
fn is_called(friend: &FriendRecord, who: &str) -> bool {
    friend.id == who || friend.name.eq_ignore_ascii_case(who)
}

/// How long to wait for a message's receipt. A sense may send its text in several messages, and
/// upload its files one at a time.
fn receipt_timeout(transport: &str, attachments: &[AttachmentRef]) -> Duration {
    let files = attachments.len();
    if transport == "telegram" {
        return UploadTimes::default().whole_message(attachments.iter().map(|a| a.bytes));
    }
    // #4015, 2026-12-27: allow a second send for the caption if an older peer
    // declines files. One window can expire after a card lookup and two routes.
    // Teams gets the words, then makes each picture fit and posts it.
    let sends = match transport {
        "a2a" if files > 0 => files.max(2),
        "teams" => 1 + files * 2,
        _ => files.max(1),
    };
    SEND_TIMEOUT * u32::try_from(sends).unwrap_or(u32::MAX)
}

/// A reply held while someone on the call is talking is offered again every second for a
/// minute, so it plays in the first pause instead of after the line has gone quiet, or hung up.
const CALL_RETRY_MS: [u64; 60] = [1_000; 60];
/// A probe may refresh a credential over the network, so it gets longer than a send.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long [`Host::sent_already`] looks back for the same text to the same chat.
pub const REPEAT_WINDOW_MS: u64 = 10 * 60 * 1000;
/// The transport of a phone call.
const PHONE: &str = "voice_pstn";
/// How long someone the agent phoned may ring back without being a stranger. The agent that fixed
/// ourostack/ouroboros#5622 chose a week on 31 December 2026, so a shop or an office that was shut
/// over a holiday can still return a call. It is a guess: nobody has measured when people ring back.
const RINGS_BACK_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// What comes between a message to another agent and the tools its turn ran before it wrote. The
/// agent's harness adds it, so the same words are a repeat whatever ran.
pub const RAN_MARK: &str = "\n\n[harness: before this, its turn ran ";
/// How the keys of an agent's own `send_message` calls begin. The sending session follows, then
/// the call and a digest, neither with a colon.
const OWN_SEND: &str = "tool:send_message:";
const ACTION_ACTION_TTL_MS: u64 = 60_000;

/// Most characters of a replied-to message the turn text quotes.
pub const QUOTE_SNIPPET_CHARS: usize = 240;

/// Longest message id the host looks up when quoting a reply; longer ones are not ids.
const MAX_QUOTED_ID_CHARS: usize = 512;

/// The `transport_meta` key marking the inbound that brings what is in a file sent before
/// (see [`Host::later`]).
const LATE_FILE_META: &str = "late_transcript";

/// Something a person should look at: surfaced, never acted on automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub kind: String,
    pub key: String,
    pub detail: String,
}

impl Host {
    fn matching_original_stream(&self, params: &OutboundParams) -> Result<Option<String>, String> {
        if params.composed_ui.is_some() || !params.attachments.is_empty() {
            return Ok(None);
        }
        let ck = conv_key(&params.transport, &params.conversation_id);
        let target = lock(&self.inner.direct_answers)
            .iter()
            .find(|send| send.chat == ck && send.key == params.idempotency_key && send.direct)
            .cloned();
        let Some(target) = target else {
            return Ok(None);
        };
        let Some(stream) = target.stream else {
            return Ok(None);
        };
        let matches = |shown: &DirectAnswer| {
            shown.question == target.question
                && shown.thread_id == params.thread_id
                && shown.text.trim() == params.text.trim()
                && (params.in_reply_to == shown.in_reply_to
                    || (shown.in_reply_to.is_none()
                        && params.in_reply_to.as_deref() == Some(&shown.message_id)))
        };
        let began = Instant::now();
        let mut booking = lock(&self.inner.idle.0);
        loop {
            let shown = lock(&stream);
            let pending = shown.pending.as_ref().is_some_and(matches);
            let acknowledged = shown.seen.as_ref().filter(|shown| matches(shown));
            let uncertain = shown.uncertain.iter().find(|shown| matches(shown));
            let stream_id = acknowledged.or(uncertain).map(|shown| shown.key.clone());
            drop(shown);
            if !pending {
                return Ok(stream_id);
            }
            self.emit(
                "answer_waiting_beside",
                Level::Info,
                &[
                    ("key", json!(params.idempotency_key)),
                    ("send", json!("original_stream")),
                ],
            );
            let left = SEND_TIMEOUT
                .checked_sub(began.elapsed())
                .ok_or("the original stream is still unconfirmed")?;
            let (next, waited) = self
                .inner
                .idle
                .1
                .wait_timeout(booking, left)
                .unwrap_or_else(|e| e.into_inner());
            booking = next;
            if waited.timed_out() {
                return Err("the original stream is still unconfirmed; not sent again".into());
            }
        }
    }

    fn known_delivery(&self, key: &str) -> Result<KnownDelivery, String> {
        let receipt = self
            .inner
            .store
            .get_side_effect(key)
            .map_err(|e| e.to_string())?
            .and_then(|record| record.receipt)
            .ok_or("the completed reply has no receipt")?;
        let sql = format!(
            "SELECT coalesce(json_extract(receipt, '$._ouro_delivered_at_ms'), resolved_at_ms) AS at \
        FROM side_effect_journal WHERE idempotency_key = {}",
            sql_text(key)
        );
        let read = self
            .inner
            .store
            .query_readonly(
                &sql,
                QueryOptions {
                    max_rows: 1,
                    max_bytes: DEFAULT_QUERY_MAX_BYTES,
                },
            )
            .map_err(|e| format!("could not read the completed reply's delivery time: {e}"))?;
        let at_ms = read
            .rows
            .first()
            .and_then(|row| row["at"].as_u64())
            .ok_or("the completed reply has no delivery time")?;
        Ok(KnownDelivery {
            source_key: key.to_string(),
            receipt,
            at_ms,
        })
    }

    fn completed_stream(&self, key: &str, stream_id: &str) -> Result<bool, String> {
        let payload = self
            .inner
            .store
            .side_effect_payload(key)
            .map_err(|error| error.to_string())?
            .ok_or("the competing answer has no saved envelope")?;
        let sent: OutboundParams = serde_json::from_value(payload)
            .map_err(|error| format!("the competing answer's envelope is invalid: {error}"))?;
        Ok(sent.kind == OutboundKind::StreamFinal && sent.stream_id.as_deref() == Some(stream_id))
    }

    fn save_known_delivery(&self, key: &str, delivery: KnownDelivery) -> Result<String, String> {
        let mut receipt = delivery.receipt;
        receipt
            .as_object_mut()
            .ok_or("the completed reply has an invalid receipt")?
            .insert("_ouro_delivered_at_ms".into(), json!(delivery.at_ms));
        self.record_returned_receipt(key, &receipt)
            .map_err(|error| format!("could not save the completed reply's receipt: {error}"))?;
        Ok(receipt_message_id(&receipt, &delivery.source_key))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum A2aSentStatusError {
    #[error("No matching A2A send receipt here")]
    MissingReceipt,
    #[error("{0}")]
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActionError {
    #[error("sense `{0}` is not connected")]
    NotConnected(String),
    #[error("unknown action request `{0}`")]
    UnknownRequest(String),
    #[error("approver trust {have:?} is below the required {need:?}")]
    InsufficientTrust { have: Trust, need: Trust },
    #[error("action request `{0}` was not sent: {1}")]
    Send(String, String),
}

/// Approval card identity captured at inbound ingress time, so queued typed replies (`"1"`,
/// `"approve"`, etc.) can only approve the exact card that was open when the person sent them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct InboundApprovalBinding {
    checkpoint_id: String,
    digest: String,
    /// The number its replies start at.
    #[serde(default = "decisions::first_reply")]
    first: usize,
    /// Whether the chat was known to have it. Only then can a typed reply answer it, but one that
    /// isn't confirmed may still be the one the person means.
    #[serde(default = "known_delivered")]
    delivered: bool,
    /// Whether it was answered already and that answer's turn wasn't over. A bare "approve" may
    /// be the same answer again; its numbers can't mean another card.
    #[serde(default)]
    answered: bool,
}

/// An older version kept only cards the chat was known to have.
fn known_delivered() -> bool {
    true
}

impl InboundApprovalBinding {
    /// Whether `text`, sent while this card was open or being acted on, may answer it.
    fn may_mean(&self, text: &str) -> bool {
        compose::match_reply(&typed_answers(), self.first, text).is_some()
            && !(self.answered && compose::reply_number(text).is_some())
    }

    /// Whether `text` has this card's number with the other answer's word ("deny 3" where 3
    /// approves), so it answers nothing.
    fn disagrees(&self, text: &str) -> bool {
        !self.answered && compose::disagrees(&typed_answers(), self.first, text)
    }

    fn is(&self, pending: &PendingApproval) -> bool {
        self.checkpoint_id == pending.prompt.checkpoint_id
            && ct_eq_bytes(self.digest.as_bytes(), pending.prompt.digest.as_bytes())
    }
}

/// Which approval card (if any) was outstanding in the conversation at inbound ingress time.
#[derive(Debug, Clone, PartialEq, Eq)]
enum IngressApprovalContext {
    /// Legacy journal entry written before ingress-time binding was recorded.
    Unrecorded,
    /// No approval card was outstanding when this inbound message arrived.
    NoneOpen,
    /// These exact approval cards were outstanding when this inbound message arrived.
    Open(Vec<InboundApprovalBinding>),
}

impl IngressApprovalContext {
    fn new(cards: Vec<InboundApprovalBinding>) -> Self {
        if cards.is_empty() {
            Self::NoneOpen
        } else {
            Self::Open(cards)
        }
    }

    fn cards(&self) -> &[InboundApprovalBinding] {
        match self {
            Self::Open(cards) => cards,
            Self::Unrecorded | Self::NoneOpen => &[],
        }
    }

    /// How the inbound journal keeps it: null for no card, the card itself when there is one, as
    /// before several could wait, and a list of several. The agent can read the journal, so a number
    /// that `said`, the message, doesn't have itself is left out ([`ouro_arc::SAID_SQL`]).
    fn journaled(&self, said: &str) -> Value {
        let mut cards = self.cards().to_vec();
        for card in &mut cards {
            let named = (card.first..card.first + 2).any(|n| said.contains(&n.to_string()));
            if card.first as u64 >= asks::SEEN_FROM && !named {
                card.first = asks::NO_NUMBER as usize;
            }
        }
        match cards.as_slice() {
            [] => Value::Null,
            [card] => json!(card),
            cards => json!(cards),
        }
    }

    fn from_journal(kept: Option<&Value>) -> Self {
        match kept {
            None => Self::Unrecorded,
            Some(many @ Value::Array(_)) => {
                Self::new(serde_json::from_value(many.clone()).unwrap_or_default())
            }
            Some(one) => Self::new(serde_json::from_value(one.clone()).into_iter().collect()),
        }
    }
}

struct PlannedRetry {
    /// The row it has when it was handed over to wait for its chat.
    handed_row: String,
    key: String,
    expected_digest: String,
    attempt: u32,
}

#[derive(Clone)]
struct Job {
    sense_id: String,
    key: String,
    params: InboundParams,
    /// The words it steers a running turn with, when it asked to and its content can.
    steer: Option<String>,
    /// The strongest A2A submission evidence already reported to an unread hand-off.
    handoff_submission: Option<A2aSubmission>,
    /// How long ago it was sent, when a restart or an outage kept it waiting.
    waited: Option<String>,
    /// Whether words from outside in it are marked already, each message's by itself.
    marked: bool,
    /// Whether the saved steps of the turn it joined are known to hold it.
    saved: bool,
    /// Whether [`Host::said`] has given it, as a message the turn read.
    told: bool,
    /// What its attachments hold, once read (see [`Host::read_files`]), in the same order.
    files: Vec<Arc<OnceLock<FileRead>>>,
    /// The quick burst it can be part of: any (empty) for what can steer; for a replay, the turn
    /// it ran in. `None` always runs on its own.
    burst: Option<String>,
    /// When its conversation took it in.
    at: Instant,
    /// Approval card bound at ingress time before queuing.
    bound_approval: IngressApprovalContext,
    /// What it did about the questions open in its chat; `waited` holds its line.
    ask: Option<asks::AskReading>,
    /// The machine that took it in, when it was another one and came with its database.
    came_from: Option<String>,
    /// What another machine had done about it when this copy took it over.
    left: Option<Arc<handover::Left>>,
    /// Whether another copy of the agent may be on it by now, so it is asked about before it starts.
    ask_again: bool,
    /// Whether the agent didn't know its sender when it came in.
    unknown: bool,
    /// What a turn that read news is told of it while it waits for a turn of its own.
    overheard: Option<String>,
}

/// What the agent gets of one attachment.
struct FileRead {
    /// The lines about it: what it is and where, its transcript, or why it can't be used.
    notes: Vec<String>,
    /// Its picture, and that picture as a model is sent it.
    picture: Option<(StagedMedia, ouro_core::ContentBlock)>,
}

/// What a file of this type says, if it can say anything.
fn spoken(mime: &str) -> Option<&'static str> {
    match mime.split('/').next() {
        Some("audio") => Some("voice note"),
        Some("video") => Some("video's sound"),
        _ => None,
    }
}

fn needs_ffmpeg(m: &StagedMedia) -> bool {
    m.mime.starts_with("video/")
        || (!cfg!(target_os = "macos") && !m.vlm_safe && m.mime.starts_with("image/"))
}

#[derive(Clone, Debug, Serialize)]
pub struct PhotoSetup {
    pub missing: Option<String>,
    pub failure: Option<String>,
}

/// The thread that runs one chat's turns, one after the other.
const CHAT_WORKER: &str = "ouro-chat";

/// The `transport_meta` key a burst's opening message keeps the id of its newest one under.
const NEWEST_META: &str = "newest_message_id";

/// The key that marks a burst not all written in one place: its messages answer different ones.
const APART_META: &str = "written_apart";

/// Said above a message that joins a turn from another place in the chat than it opened in.
/// Without it Sonnet mostly answers both in one text, in one place (ourostack/ouroboros#3714).
const JOINED_APART: &str = "[This message's reply_to is not the one this turn opened with (in turn_context). If both still wait on you, answer each with its own send_message to its own reply_to, and keep each topic out of the other.]";

/// [`JOINED_APART`] for the messages of a burst, said under the last of them.
const BURST_APART: &str = "[These messages have different reply_to addresses. Answer at each address with its own send_message, and keep each topic out of the other.]";

/// [`BURST_APART`] when one of them was written in the main chat: without the middle part Sonnet
/// started a thread on that one in 4 of 10. Said of two threads, it sent a thread's answer to the
/// main chat in 6 of 20 (ourostack/ouroboros#3714).
const BURST_APART_MAIN: &str = "[These messages have different reply_to addresses. Answer at each address with its own send_message, leave in_reply_to out where its reply_to has none, and keep each topic out of the other.]";

fn is_heading(line: &str) -> bool {
    line.ends_with(']')
        && ["[message ", "[edited", "[replying to "]
            .iter()
            .any(|start| line.starts_with(start))
}

/// How the notes the host leaves the agent in a chat start ([`Host::leave_note`]).
const YOUR_REPLY: &str = "[Ouro: your earlier reply here ";
const YOUR_SEND: &str = "[Ouro: a message you sent ";
const SENT_TWICE: &str = "[Ouro: another of your sessions had this for them, ";

/// The message ids in the headings (`Host::heading`) of a turn's text, and what the person wrote:
/// its other lines, without the host's own notes.
pub fn split_headings(text: &str) -> (Vec<String>, String) {
    let note = |line: &str| {
        line.ends_with(']')
            && ["[Sent ", YOUR_REPLY, YOUR_SEND, SENT_TWICE]
                .iter()
                .any(|start| line.starts_with(start))
    };
    let apart = [JOINED_APART, BURST_APART, BURST_APART_MAIN];
    let heading = |line: &&str| apart.contains(line) || is_heading(line) || note(line);
    let (headings, words): (Vec<_>, Vec<_>) = text.lines().partition(heading);
    let ids = headings.iter().filter_map(|h| h.strip_prefix("[message "));
    let ids = ids.filter_map(|h| h.split([',', ']']).next().map(str::to_string));
    (ids.collect(), words.join("\n"))
}

/// An unread file for each of `p`'s attachments.
fn unread_files(p: &InboundParams) -> Vec<Arc<OnceLock<FileRead>>> {
    p.attachments.iter().map(|_| Arc::default()).collect()
}

impl Job {
    /// Whether another of the agent's sessions handed it to a turn to say as written (see
    /// [`relay`]), or the host had it tell the owner something ([`telling`]).
    fn is_handed(&self) -> bool {
        is_handed(&self.params)
    }

    /// Whether another of the agent's sessions put it in this chat ([`Host::put_in_chat`]).
    fn is_news(&self) -> bool {
        relay::is_relay(&self.params.transport_meta) && !self.is_handed()
    }

    /// Whether it has the agent tell this chat that a model refused what was there
    /// ([`Host::tell_refused`]).
    fn tells_refused(&self) -> bool {
        self.params.transport_meta[relay::RELAY_META]["refused"].is_object()
    }

    /// Whether what it tells was refused is what another session had for the chat.
    fn tells_news_refused(&self) -> bool {
        self.params.transport_meta[relay::RELAY_META]["refused"]["news"] == true
    }

    /// Whether it may leave the chat as it is: nobody there asked, or it read what they already got
    /// and can tell that nothing was left open. What they wrote after that was left open.
    fn may_leave_refused(&self) -> bool {
        let refused = &self.params.transport_meta[relay::RELAY_META]["refused"];
        (self.tells_news_refused() || refused["sent"] == true) && !self.tells_later_refused()
    }

    /// Whether somebody wrote after the last that the refused turn sent them.
    fn tells_later_refused(&self) -> bool {
        self.params.transport_meta[relay::RELAY_META]["refused"]["later"] == true
    }

    /// What the chat is told when no model will: of news as that, and of a person's message as
    /// theirs. `asked` is what each model answered when it was this that they refused.
    fn refusal_line(&self, now_ms: u64, asked: Option<&str>) -> String {
        let meta = &self.params.transport_meta;
        let refused = &meta[relay::RELAY_META]["refused"];
        let (news, asked) = match self.tells_refused() {
            true => (
                self.tells_news_refused() && !self.tells_later_refused(),
                refused["said"].as_str(),
            ),
            false => (self.is_news(), asked),
        };
        // An agent on an older build knows only the other line for one that wants no answer.
        let begun = refused["sent"] == true;
        match news && self.sense_id != "a2a" {
            true => {
                let about = relay::About::kept(meta);
                crate::runner::news_refusal_reply(about, begun, now_ms, asked)
            }
            false => crate::runner::refusal_reply(asked),
        }
    }

    /// Whether nobody here just asked for it, so a pause holds it. Telling somebody that their own
    /// message was refused still answers them, and so does a second look at what they wrote.
    fn is_unasked(&self) -> bool {
        let refused = &self.params.transport_meta[relay::RELAY_META]["refused"];
        self.is_news() && refused["asked"] != true && !self.is_look()
    }

    /// Whether it has the agent read once more what the person here wrote ([`Host::look_again`]).
    fn is_look(&self) -> bool {
        self.params.transport_meta[relay::RELAY_META][LOOK].is_string()
    }

    /// Whether the person here wrote it for the agent to read: no reaction, and no `/pause`.
    fn is_their_words(&self) -> bool {
        !relay::is_relay(&self.params.transport_meta)
            && !owed::is_owed_replay(&self.key)
            && !self.is_control()
            && !self.is_bare_reaction()
    }

    /// The call it was put in this chat to make ([`Host::put_call_in_chat`]).
    fn rings(&self) -> Option<&Value> {
        let call = &self.params.transport_meta[relay::RELAY_META]["rings"];
        call.is_object().then_some(call)
    }

    /// What a turn that can ring somebody runs with while its sense is away.
    fn link_to_ring(&self) -> Option<Arc<SenseLink>> {
        self.rings()
            .map(|_| Arc::new(SenseLink::gone(&self.sense_id)))
    }

    /// Whether it only brings what is in a file sent before (see [`Host::later`]).
    fn is_late_file(&self) -> bool {
        self.params.transport_meta.get(LATE_FILE_META).is_some()
    }

    /// Whether it only asks the host for something, such as a pause, which needs no model.
    fn is_control(&self) -> bool {
        let one = self.params.content_blocks.as_slice();
        matches!(one, [ContentBlock::Text { text }] if control::classify(text).is_some())
            && self.params.attachments.is_empty()
    }

    /// Whether it can't start before the model can be asked. What goes out as written, or has a fixed
    /// line to fall back on, can.
    fn waits_for_model(&self) -> bool {
        !self.is_control() && !self.is_handed()
    }

    /// Whether the running turn can take it now: it steers, and its files are read.
    fn ready(&self) -> bool {
        self.steer.is_some() && self.files.iter().all(|file| file.get().is_some())
    }

    /// Whether it is only a reaction (a tapback), which runs no model: it answers nothing and
    /// holds up nothing sent after it.
    fn is_bare_reaction(&self) -> bool {
        let blocks = &self.params.content_blocks;
        !blocks.is_empty()
            && (blocks.iter()).all(|b| matches!(b, ContentBlock::Reaction { .. }))
            && self.files.is_empty()
            && self.file_notes().is_empty()
    }

    fn read(&self) -> impl Iterator<Item = &FileRead> {
        self.files.iter().filter_map(|file| file.get())
    }

    /// What its sender said: its words and the lines about its files. `None` when it is no
    /// message of theirs, or says nothing.
    fn said(&self) -> Option<Said> {
        if relay::is_relay(&self.params.transport_meta) || owed::is_owed_replay(&self.key) {
            return None;
        }
        let words = self.params.content_blocks.iter().filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        });
        let lines: Vec<String> = words.chain(self.file_notes()).collect();
        let text = ouro_core::outside::shown(lines.join("\n").trim());
        (!text.is_empty()).then(|| Said {
            message_id: (self.params.transport_meta.get("message_id"))
                .and_then(id_text)
                .or_else(|| Some(self.key.clone())),
            text,
            at_ms: Some(self.params.sent_at).filter(|at| *at > 0),
        })
    }

    /// What a running turn read of it: its words with where they were written, and the lines about
    /// its files.
    fn as_read(&self) -> Option<String> {
        let lines: Vec<_> = self
            .steer
            .iter()
            .cloned()
            .chain(self.file_notes())
            .collect();
        Some(lines.join("\n")).filter(|read| !read.trim().is_empty())
    }

    /// The lines about its files, then about those its sense received but could not stage, so
    /// none is ever silently lost.
    fn file_notes(&self) -> Vec<String> {
        let lost = self.params.transport_meta.get("attachment_errors");
        let lost = lost.and_then(Value::as_array).into_iter().flatten();
        let field = |e: &Value, k: &str| e[k].as_str().unwrap_or("unknown").to_string();
        (self.read().flat_map(|file| file.notes.clone()))
            .chain(lost.map(|e| match e["follows"] == true {
                true => format!(
                    "[attachment \"{}\" is still on its way to this computer and follows by \
                     itself; don't tell them it's missing]",
                    field(e, "name")
                ),
                false => format!(
                    "[attachment \"{}\" could not be received: {}]",
                    field(e, "name"),
                    field(e, "reason")
                ),
            }))
            .collect()
    }
}

/// A conversation's opening message and the messages waiting behind it.
struct Conv {
    turn: Turn,
    stream: Option<VisibleStreamSlot>,
    queue: VecDeque<Job>,
    unheard: side::Unheard,
    left_out: Vec<LeftOut>,
    /// The first message whose turn got no second look yet, so that the next look starts there.
    unlooked: Option<String>,
}

#[derive(Clone)]
struct DirectAnswer {
    chat: String,
    turn: String,
    finished: bool,
    direct: bool,
    tool: bool,
    key: String,
    question: Option<String>,
    message_id: String,
    text: String,
    in_reply_to: Option<String>,
    thread_id: Option<String>,
    stream: Option<VisibleStreamSlot>,
}

impl DirectAnswer {
    fn owns_answer(&self) -> bool {
        self.direct || self.tool
    }

    fn new(chat: &str, turn: &str, job: &Job, handed: &Handed<'_>, direct: bool) -> Self {
        Self {
            chat: chat.to_string(),
            turn: turn.to_string(),
            finished: false,
            direct,
            tool: false,
            key: handed.key.to_string(),
            question: Some(side::question(ouro_arc::answers(&job.key)).to_string()),
            message_id: job
                .params
                .transport_meta
                .get("message_id")
                .and_then(id_text)
                .unwrap_or_else(|| job.params.idempotency_key.clone()),
            text: handed.text.to_string(),
            in_reply_to: handed.in_reply_to.map(str::to_string),
            thread_id: job.params.thread_id.clone(),
            stream: None,
        }
    }
}

impl Conv {
    /// Whether a turn queued or running here is shown what is owed to whoever `p` passes on an
    /// ask for.
    fn answers(&self, p: &InboundParams) -> bool {
        std::iter::once(&self.turn.opening)
            .chain(&self.turn.absorbed)
            .chain(&self.queue)
            .any(|job| identity::same_asker(&job.params, p))
    }
}

/// Hand-offs judged separately, still running until their shared wake has been recorded.
struct LeftOut {
    sense: String,
    chat: String,
    trust: Trust,
    turn: String,
    items: Vec<OmittedLine>,
}

struct OmittedLine {
    job: Job,
    attempt: u32,
    got: Vec<String>,
}

/// One place in line per conversation, not per message. A worker hands its slot to the
/// oldest waiting conversation after each turn, even when its own chat has more to do.
#[derive(Default)]
struct Conversations {
    running: HashMap<String, Conv>,
    waiting: HashMap<String, Conv>,
    order: VecDeque<String>,
    full_since_ms: Option<u64>,
    /// By sense, and by the chat that had no room, or `None` when every turn was busy. Kept until
    /// there is room again.
    refused: HashMap<(String, Option<String>), Refused>,
}

/// Messages refused for one reason.
struct Refused {
    since_ms: u64,
    count: u64,
    /// How many of them a full chat refused while every turn was busy too.
    also_busy: u64,
}

/// Messages from people the agent doesn't know that recoveries are about to bring back in, by
/// recovery and key, each with its chat. Two connections of one sense may both plan one message.
#[derive(Default)]
struct Returning(BTreeMap<u64, HashMap<String, String>>);

impl Returning {
    /// Starts a recovery, and returns its number.
    fn begin(&mut self) -> u64 {
        let id = self.0.last_key_value().map_or(0, |(id, _)| id + 1);
        self.0.insert(id, HashMap::new());
        id
    }

    /// Lets go of a message that is back in, or never will be, for every recovery.
    fn settled(&mut self, key: &str) {
        for theirs in self.0.values_mut() {
            theirs.remove(key);
        }
    }

    /// Each message once, with its chat.
    fn all(&self) -> HashMap<&String, &String> {
        self.0.values().flatten().collect()
    }
}

/// Messages from people the agent doesn't know that one chat has outside its conversation.
#[derive(Clone, Copy, Default)]
struct Outside {
    /// Kept back for another copy of the agent.
    held: usize,
    /// On their way back in after a restart or reconnect.
    returning: usize,
}

impl Conversations {
    fn full(&self, limit: usize) -> bool {
        self.running.len() >= limit
    }

    fn has(&self, ck: &str) -> bool {
        self.running.contains_key(ck) || self.waiting.contains_key(ck)
    }

    fn occupied(&mut self, limit: usize, now: u64) {
        if self.full(limit) {
            self.full_since_ms.get_or_insert(now);
        }
    }

    fn wait(&mut self, ck: String, conv: Conv) {
        self.order.push_back(ck.clone());
        self.waiting.insert(ck, conv);
    }

    /// Before every other chat: its turn isn't over.
    fn wait_first(&mut self, ck: String, conv: Conv) {
        self.order.push_front(ck.clone());
        self.waiting.insert(ck, conv);
    }

    /// The chat that takes a slot just given back.
    fn next(&mut self, now: u64) -> Option<(String, Job)> {
        let Some(ck) = self.order.pop_front() else {
            self.full_since_ms = None;
            self.refused.retain(|(_, chat), refused| {
                refused.also_busy = 0;
                chat.is_some()
            });
            return None;
        };
        let mut conv = self.waiting.remove(&ck)?;
        conv.turn.started_ms = now;
        let first = conv.turn.opening.clone();
        self.running.insert(ck.clone(), conv);
        Some((ck, first))
    }

    /// [`Conv::stop`] in the chat `ck`. A turn that still waits for its first start never runs, and
    /// the message behind it takes its place.
    fn stop(&mut self, ck: &str, key: &str) -> Option<Stopped> {
        if let Some(conv) = self.running.get_mut(ck) {
            return Some(conv.stop(key));
        }
        let conv = self.waiting.get_mut(ck)?;
        if conv.turn.key != key || conv.turn.carries_on || !conv.left_out.is_empty() {
            return Some(conv.stop(key));
        }
        let mut queued = vec![conv.turn.opening.clone()];
        let (burst, rest) = std::mem::take(&mut conv.queue)
            .into_iter()
            .partition::<VecDeque<_>, _>(|job| job.burst.as_deref() == Some(key));
        queued.extend(burst);
        conv.queue = rest;
        if let Some(next) = conv.queue.pop_front() {
            conv.turn = Turn::new(&next, ck, conv.turn.started_ms);
        } else {
            self.waiting.remove(ck);
            self.order.retain(|waiting| waiting != ck);
        }
        Some(Stopped {
            queued,
            ..Stopped::default()
        })
    }

    /// How many messages from people the agent doesn't know no turn has read in this chat.
    fn strangers_waiting(&self, ck: &str, outside: &HashMap<String, Outside>) -> usize {
        let next = self.waiting.get(ck);
        (self.running.get(ck).into_iter().chain(next))
            .map(Conv::strangers_waiting)
            .chain(next.map(|conv| usize::from(conv.turn.opening.unknown)))
            .chain(outside.get(ck).map(|o| o.held + o.returning))
            .sum()
    }

    /// Drops the refusals of chats that have room again, however they got it. Those made while
    /// every turn was busy too go on counting for that.
    fn forget_refusals(&mut self, limit: usize, outside: &HashMap<String, Outside>) {
        let mut over = Vec::new();
        for ((sense, chat), refused) in std::mem::take(&mut self.refused) {
            let room = |ck: &String| self.strangers_waiting(ck, outside) < limit;
            if chat.as_ref().is_some_and(room) {
                over.push((sense, refused.also_busy));
            } else {
                self.refused.insert((sense, chat), refused);
            }
        }
        for (sense, count) in over {
            if let Some(all_busy) = self.refused.get_mut(&(sense, None)) {
                all_busy.count += count;
            }
        }
    }
}

/// The turn a conversation's worker is on, from taking up its job until it is finished.
struct Turn {
    key: String,
    sense_id: String,
    transport: String,
    conversation_id: String,
    /// The sender the turn answers, by external id.
    sender: String,
    session_id: String,
    /// The trust its sender has here, and what it runs at: less when it opened with news from a
    /// session trusted less. `None` until its sender is looked up.
    trust: Option<(Trust, Trust)>,
    attempt: Option<u32>,
    started_ms: u64,
    /// Open while the turn's model loop runs.
    mailbox: Option<Mailbox>,
    /// Its model loop has ended, so with no mailbox it isn't one that has yet to begin.
    closed: bool,
    /// Whether a model ran for it.
    ran: bool,
    /// Steering messages the turn took in. They settle with it: completed when it completes,
    /// otherwise left for replay like it.
    absorbed: Vec<Job>,
    /// Prefix that is the burst it opened with. It read the rest later.
    opened_with: usize,
    /// Prefix covered by a confirmed write, even if a barge-in later closes the mailbox.
    written_through: usize,
    /// Prefix it had read when it last said something on the way to its answer
    /// ([`Host::turn_spoke`]).
    spoken_through: usize,
    /// The messages, its own among them, that its recovery is shown only the start of. Nothing it
    /// says is taken for an answer to them.
    cut: Vec<String>,
    recovery_reads: Vec<String>,
    notes: ouro_core::SteerNotes,
    /// The keys of the waiting messages it was told of ([`Conv::overhear`]).
    overheard: HashSet<String>,
    /// Whether it was refused what it read together, news among it (see [`Host::read_alone`]).
    mixed: bool,
    /// The message it opened with, without the rest of its quick burst (see [`Host::gather`]).
    opening: Job,
    /// Where what it answers was asked, when that was another message: it goes on after an approval.
    asked_in: Option<Place>,
    /// The message a request for a yes came from, when it answers that request: what was said since
    /// may change what it does.
    decides: Option<String>,
    /// What tells whoever it runs for from the others one agent asks for ([`identity::asker_key`]).
    asker: Option<String>,
    /// Who hears each message it reads (see [`Host::said`]).
    tell: Option<Sender<Told>>,
    /// A normal omission is grouped only after this job has finished judging it.
    left_out: Option<LeftOut>,
    /// It died, and its next attempt runs as soon as it is over (see [`Conv::go_on`]).
    goes_on: bool,
    /// It carries on one that died, and its model loop hasn't started yet.
    carries_on: bool,
    /// Someone talked over it while no model loop ran. Only a turn that carries on, or waits
    /// after dying, heeds it.
    talked_over: bool,
    /// It died and is about to wait before its next attempt (see [`Host::waits_after`]).
    waits: bool,
    /// The person stopped it by its message (see [`Conv::stop`]).
    stopped: bool,
    /// It answers owed messages and a pause holds that answer, so a message that comes now gets a
    /// turn of its own, whose answer goes out.
    held: bool,
    /// Set while it gets ready and its sender may still be writing ([`Host::ready_early`]).
    early: Option<Early>,
    /// What [`Host::steer_active_note`] gave it meanwhile, which goes in as its mailbox opens.
    passed: Vec<(String, Option<String>, bool)>,
}

/// A turn that gets ready before its burst is over. The rest of the burst stays in the queue
/// until the turn may ask its model, as it does while [`Host::gather`] waits.
struct Early {
    /// The messages behind its own that it gets ready with, by key.
    with: Vec<String>,
    settle: Duration,
    token: CancelToken,
    /// Its model run has begun, so its mailbox opens once its sender has been quiet.
    asks: bool,
    /// Ends the wait in [`Host::quiet`] as this goes.
    _over: Sender<()>,
}

/// One message a turn was given or wrote, in its sender's own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    /// Its platform id. One a turn was given goes by its key when its sense gives none.
    pub message_id: Option<String>,
    pub text: String,
    /// When it was sent, or for one a turn wrote, delivered.
    pub at_ms: Option<u64>,
}

/// One message a turn opened with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    pub said: Said,
    /// When an earlier attempt of the turn, before a restart or a retry, had read it and saved
    /// its steps.
    /// `None` for the message that started the turn, and for one no earlier attempt read.
    pub read_ms: Option<u64>,
}

/// What [`Host::said`]'s listener hears while a turn runs, in the order it happened.
#[derive(Debug)]
pub enum Told {
    /// The turn read one more message.
    Read(Said),
    /// The turn wrote to the chat it answers.
    Wrote {
        said: Said,
        /// Whether an earlier attempt of the turn wrote it, so it may have been told before.
        earlier: bool,
        /// Dropped once it is told.
        done: Sender<()>,
    },
}

/// A running turn's control handle and the guidance queued on it, oldest first.
struct Mailbox {
    token: CancelToken,
    steers: Vec<Result<Job, NoJob>>,
}

/// Guidance that isn't a message the turn takes in.
enum NoJob {
    /// A host caller sent it.
    Host,
    /// It is about a message that stays in the queue.
    Overheard,
}

/// What [`Conv::stop`] stopped.
#[derive(Default)]
struct Stopped {
    /// The running turn answered the message.
    running: bool,
    unseen: Option<Unseen>,
    /// Turns that hadn't started, which the caller ends and releases.
    queued: Vec<Job>,
}

/// Guidance a turn never saw when its mailbox closed.
#[derive(Default)]
struct Unseen {
    transport: String,
    turn_key: String,
    /// Messages put back at the front of the queue, to run next as their own turns.
    requeued: usize,
    /// Guidance from host callers, which has no message to run.
    dropped: usize,
}

impl Turn {
    /// How many messages people wrote after the last that it sent them, without those `again` gives
    /// turns of their own.
    fn after_its_last_word(&self, again: &[Job]) -> usize {
        let through = self.written_through.max(self.spoken_through);
        let later = self.absorbed.iter().skip(through.max(self.opened_with));
        let own = |job: &Job| (again.iter()).any(|j| j.key.strip_suffix(ALONE) == Some(&*job.key));
        (later.filter(|job| job.is_their_words() && !own(job))).count()
    }

    /// Whether it only says what another session brought: nothing its sender wrote joined it.
    fn only_brought(&mut self) -> bool {
        let brought = &self.opening.params;
        let sender = brought.sender_external_id.clone();
        relay::is_relay(&brought.transport_meta)
            && !self
                .read()
                .any(|job| job.is_their_words() && job.params.sender_external_id == sender)
    }

    /// Whether it is a second look that no message of theirs joined.
    fn only_looks(&self) -> bool {
        self.opening.is_look() && !self.absorbed.iter().any(Job::is_their_words)
    }

    fn new(job: &Job, ck: &str, now_ms: u64) -> Self {
        let p = &job.params;
        Self {
            key: job.key.clone(),
            sense_id: job.sense_id.clone(),
            transport: p.transport.clone(),
            conversation_id: p.conversation_id.clone(),
            sender: p.sender_external_id.clone(),
            session_id: session_of(ck, p),
            trust: None,
            attempt: None,
            started_ms: now_ms,
            mailbox: None,
            closed: false,
            ran: false,
            absorbed: Vec::new(),
            opened_with: 0,
            written_through: 0,
            spoken_through: 0,
            cut: Vec::new(),
            recovery_reads: Vec::new(),
            goes_on: false,
            carries_on: false,
            talked_over: false,
            waits: false,
            stopped: false,
            held: false,
            early: None,
            passed: Vec::new(),
            notes: Default::default(),
            overheard: HashSet::new(),
            mixed: false,
            opening: job.clone(),
            asked_in: None,
            decides: None,
            asker: identity::asked_by(p).as_ref().map(identity::asker_key),
            tell: None,
            left_out: None,
        }
    }

    /// Whether the turn answers the message `key`: its own, or one that joined it.
    fn holds(&self, key: &str) -> bool {
        let given = self.mailbox.iter().flat_map(|mailbox| &mailbox.steers);
        self.key == key || (self.absorbed.iter().chain(given.flatten())).any(|job| job.key == key)
    }

    /// Whether it was stopped too late to be cancelled, so that it must not run again if it waits
    /// to.
    fn stopped_late(&self) -> bool {
        !self.goes_on && (self.stopped || (self.waits && self.talked_over))
    }

    /// Every steering message the turn has read by now, oldest first.
    fn read(&mut self) -> impl Iterator<Item = &mut Job> {
        let steers = self.mailbox.iter_mut().flat_map(|mailbox| {
            let read = (mailbox.steers.len()).saturating_sub(mailbox.token.steering_len());
            mailbox.steers.iter_mut().take(read).flatten()
        });
        self.absorbed.iter_mut().chain(steers)
    }

    /// Tells whoever listens each message it has read and not told of yet.
    fn tell_read(&mut self) {
        let Some(tell) = self.tell.clone() else {
            return;
        };
        for job in self.read().filter(|job| !job.told) {
            job.told = true;
            if let Some(said) = job.said() {
                let _ = tell.send(Told::Read(said));
            }
        }
    }

    /// Whether `job` comes from the person this turn answers, through the same sense, in the
    /// same session, and from another agent, for the same person. A handed message is the agent's
    /// own, so it joins no turn whose answer goes back as somebody else's ask; one the turn may
    /// not read is no one's: it holds nothing up. News
    /// joins only a turn that runs at the trust it would get in one of its own. A message read
    /// again alone joins only what it was sent in one burst with, and no news joins it. A stranger
    /// gets a turn only for a call put in their chat, and their own words don't join it. What tells
    /// of a refusal joins none, since an answer about something else would pass for the telling. Nor
    /// does a second look: read before the turn's own answer, it would miss what that passes over.
    fn same_voice(&self, job: &Job, ck: &str) -> bool {
        let joins = match job.key.ends_with(ALONE) {
            true => job.burst.as_ref() == Some(&self.key),
            false => {
                !job.is_news() || {
                    !(job.tells_refused() || job.is_look() || self.key.ends_with(ALONE))
                }
            }
        };
        let trust = |(bound, effective)| Handed::trust_of(&job.params).min(bound) == effective;
        joins
            && (!job.is_news() || self.trust.is_none_or(trust))
            && (job.steer.is_some() || !job.is_handed())
            && (job.is_handed() || self.trust.is_none_or(|(bound, _)| bound > Trust::Stranger))
            && job.sense_id == self.sense_id
            && job.params.sender_external_id == self.sender
            && identity::asked_by(&job.params)
                .as_ref()
                .map(identity::asker_key)
                == self.asker
            && session_of(ck, &job.params) == self.session_id
    }

    /// The message that where the turn's own `reply_to` leads is under: none in the main chat,
    /// where a burst not all written in one place is answered (see [`Host::address`]).
    fn answers(&self) -> Option<String> {
        if let Some(asked_in) = &self.asked_in {
            return asked_in.thread.clone();
        }
        let to = reply_target(&self.opening.params);
        let burst = Some(self.key.clone());
        let mut rest = self.absorbed.iter().filter(|job| job.burst == burst);
        let together = rest.all(|job| reply_target(&job.params) == to);
        to.filter(|_| together)
    }

    /// The mailbox, while guidance can still reach the turn.
    fn open_mailbox(&mut self) -> Option<&mut Mailbox> {
        self.mailbox.as_mut().filter(|m| !m.token.is_cancelled())
    }
}

impl Mailbox {
    /// `apart` when the message was written in another place than the one the turn opened with.
    fn push(&mut self, job: Job, apart: bool) {
        // The person's words can change what the turn does next; a handed message only adds to
        // what it says, so it costs the turn no step.
        if let Some(words) = job.steer.as_ref().filter(|_| job.is_handed()) {
            self.token.note(words.clone());
        } else if let Some(words) = &job.steer {
            let note = (apart && gives_address(words)).then(|| JOINED_APART.to_string());
            let words = (!words.is_empty()).then(|| words.clone());
            let lines = note.into_iter().chain(words).chain(job.file_notes());
            let lines: Vec<String> = lines.collect();
            let pictures = job.read().filter_map(|file| file.picture.as_ref());
            let pictures = pictures.map(|(_, block)| block.clone()).collect();
            if job.is_news() {
                self.token.steer_news(lines.join("\n"), pictures);
            } else {
                let sent_ms = job.params.sent_at;
                self.token.steer_said(lines.join("\n"), pictures, sent_ms);
            }
        }
        self.steers.push(Ok(job));
    }
}

impl Conv {
    fn new(job: &Job, ck: &str, now_ms: u64) -> Self {
        Self {
            turn: Turn::new(job, ck, now_ms),
            stream: None,
            queue: VecDeque::new(),
            unheard: Default::default(),
            left_out: Vec::new(),
            unlooked: None,
        }
    }

    /// Its opening message and those behind it, in order.
    fn jobs(&mut self) -> impl Iterator<Item = &mut Job> {
        std::iter::once(&mut self.turn.opening).chain(&mut self.queue)
    }

    /// Takes the messages `out` picks out of a chat whose turn hasn't begun; the next one left
    /// opens the turn. The `bool` says whether one is left.
    fn take_out(
        &mut self,
        ck: &str,
        now_ms: u64,
        mut out: impl FnMut(&Job) -> bool,
    ) -> (Vec<Job>, bool) {
        let opening = out(&self.turn.opening);
        let mut gone = Vec::from_iter(opening.then(|| self.turn.opening.clone()));
        let (more, rest): (VecDeque<_>, _) =
            std::mem::take(&mut self.queue).into_iter().partition(out);
        gone.extend(more);
        self.queue = rest;
        if opening {
            let Some(next) = self.queue.pop_front() else {
                return (gone, false);
            };
            self.turn = Turn::new(&next, ck, now_ms);
        }
        (gone, true)
    }

    /// How many messages from people the agent doesn't know the running turn hasn't read.
    fn strangers_waiting(&self) -> usize {
        let steers = self.turn.mailbox.iter().flat_map(|mailbox| {
            let read = (mailbox.steers.len()).saturating_sub(mailbox.token.steering_len());
            mailbox.steers.iter().skip(read).flatten()
        });
        (self.queue.iter().chain(steers))
            .filter(|job| job.unknown)
            .count()
    }

    /// The rest of the burst that a message with `burst` opened, as it waits in the queue: the
    /// same person's messages up to their first that is no part of it, and whether there is one.
    fn more(&mut self, burst: Option<&String>, ck: &str) -> (Vec<Job>, bool) {
        // What the turn has learnt of its sender since it began doesn't change who wrote with them.
        let trust = self.turn.trust.take();
        let (mut more, mut over) = (Vec::new(), false);
        for job in &self.queue {
            // News is part of a burst only when a turn that is run again had read it.
            let theirs = self.turn.same_voice(job, ck)
                && !job.is_handed()
                && (!job.is_news() || job.burst.as_ref() == burst);
            over |= theirs && job.burst.as_ref() != burst;
            if theirs && !over {
                more.push(Job {
                    burst: Some(self.turn.key.clone()),
                    ..job.clone()
                });
            }
        }
        self.turn.trust = trust;
        (more, over)
    }

    /// The rest of the burst `first` opened, taken off the queue, or only the first `most` of it.
    /// Or, while more may come, how long until `settle` has passed since the last of them.
    fn burst(
        &mut self,
        first: &Job,
        ck: &str,
        settle: Duration,
        clock: &dyn Clock,
        most: usize,
    ) -> Result<Vec<Job>, Duration> {
        let (mut more, over) = self.more(first.burst.as_ref(), ck);
        let elapsed = clock
            .instant()
            .saturating_duration_since(more.last().unwrap_or(first).at);
        let left = settle.saturating_sub(elapsed);
        if !over && !left.is_zero() {
            return Err(left);
        }
        // told: the rest stays in the queue, and joins the turn as its mailbox opens.
        more.truncate(most);
        self.queue
            .retain(|job| more.iter().all(|taken| taken.key != job.key));
        self.turn.absorbed.extend(more.iter().cloned());
        self.turn.opened_with = self.turn.absorbed.len();
        Ok(more)
    }

    /// Ends a turn's getting ready when its burst is no longer what it got ready with: more of it
    /// came, or some of it was taken back. What came only after they had been quiet long enough is
    /// no part of it, and joins the turn as it opens.
    fn overtake(&mut self, ck: &str) {
        let Some(early) = self.turn.early.take() else {
            return;
        };
        let (more, _) = self.more(self.turn.opening.burst.clone().as_ref(), ck);
        let had = early.with.len();
        let whole = more.len() >= had && early.with.iter().eq(more[..had].iter().map(|j| &j.key));
        let last = had.checked_sub(1).and_then(|at| more.get(at));
        let last = last.unwrap_or(&self.turn.opening).at;
        let grew = (more.get(had))
            .is_some_and(|next| next.at.saturating_duration_since(last) < early.settle);
        if !whole || grew {
            early.token.cancel();
        } else {
            self.turn.early = Some(early);
        }
    }

    /// Takes an arriving job onto the back of the queue, and from there into the running turn
    /// when it can join it. Returns how many joined.
    fn admit(&mut self, job: Job, ck: &str) -> usize {
        self.queue.push_back(job);
        self.people_first();
        self.overtake(ck);
        self.join(ck)
    }

    /// What a person wrote never waits behind what another of the agent's sessions brought.
    fn people_first(&mut self) {
        self.queue.make_contiguous().sort_by_key(Job::is_news);
    }

    /// Puts the person's waiting messages into the running turn as guidance, in order, up to
    /// their first that can't join it: a message is never reordered past one it follows up. A
    /// bare reaction stays waiting, and is passed.
    /// Returns how many joined.
    fn join(&mut self, ck: &str) -> usize {
        if self.turn.held || self.turn.open_mailbox().is_none() {
            return 0;
        }
        let (mut blocked, mut joined) = (false, 0);
        let opened = self.turn.answers();
        for job in std::mem::take(&mut self.queue) {
            let theirs = self.turn.same_voice(&job, ck);
            blocked |= theirs && !job.ready() && !job.is_bare_reaction();
            match self.turn.open_mailbox() {
                Some(mailbox) if theirs && !blocked && job.ready() => {
                    let apart = reply_target(&job.params) != opened;
                    mailbox.push(job, apart);
                    joined += 1;
                }
                _ => self.queue.push_back(job),
            }
        }
        self.overhear(ck);
        joined
    }

    /// Tells a turn with news in it, or one that carries out an answer, what people wrote that waits
    /// for a turn of its own, each once: it may change what the turn says or does. What another
    /// agent passes on for one person is for that person's turns alone.
    fn overhear(&mut self, ck: &str) {
        let Turn {
            mailbox: Some(mailbox),
            opening,
            absorbed,
            overheard,
            session_id,
            decides,
            asker,
            ..
        } = &mut self.turn
        else {
            return;
        };
        let steers = mailbox.steers.iter().flatten();
        let mut read = std::iter::once(&*opening).chain(&*absorbed).chain(steers);
        if decides.is_none() && !read.any(Job::is_news) {
            return;
        }
        for job in &self.queue {
            if let Some(words) = &job.overheard
                && session_of(ck, &job.params) == *session_id
                && !repeats(&job.params, &opening.params)
                && (identity::asked_by(&job.params).as_ref()).map(identity::asker_key) == *asker
                && overheard.insert(job.key.clone())
            {
                mailbox.token.steer_overheard(words);
                mailbox.steers.push(Err(NoJob::Overheard));
            }
        }
    }

    /// Opens the mailbox for a turn whose model loop is about to run in `session_id`, and takes
    /// in what arrived while it was starting. What it isn't given of the `unread`, it is told. Returns
    /// how many joined.
    fn open(
        &mut self,
        ck: &str,
        session_id: &str,
        token: CancelToken,
        unread: Vec<(String, String)>,
    ) -> usize {
        self.turn.session_id = session_id.to_string();
        let talked_over = std::mem::take(&mut self.turn.talked_over);
        let carries_on = std::mem::take(&mut self.turn.carries_on);
        if (carries_on && talked_over) || self.turn.stopped {
            // With no mailbox, what waits runs next as its own turns.
            token.cancel();
            return 0;
        }
        let mut opened = std::iter::once(&self.turn.opening).chain(&self.turn.absorbed);
        if opened.clone().any(Job::is_news) {
            token.opens_with_news();
        }
        if opened.all(|job| relay::is_relay(&job.params.transport_meta)) {
            token.opens_unasked();
        }
        self.turn.ran = true;
        let mut mailbox = Mailbox {
            token,
            steers: Vec::new(),
        };
        for (note, id, urgent) in std::mem::take(&mut self.turn.passed) {
            if mailbox.token.steer_note(&note, id.as_deref(), urgent) {
                mailbox.steers.push(Err(NoJob::Host));
            }
        }
        self.turn.mailbox = Some(mailbox);
        let joined = self.join(ck);
        for (key, words) in unread {
            if !self.turn.holds(&key)
                && self.turn.overheard.insert(key)
                && let Some(mailbox) = &mut self.turn.mailbox
            {
                mailbox.token.steer_overheard(words);
                mailbox.steers.push(Err(NoJob::Overheard));
            }
        }
        joined
    }

    /// Closes the mailbox. Guidance the turn took stays with it; messages it never saw go back
    /// to the front of the queue in order, to run next as their own turns.
    fn close(&mut self) -> Unseen {
        let mut unseen = Unseen {
            transport: self.turn.transport.clone(),
            turn_key: self.turn.key.clone(),
            dropped: std::mem::take(&mut self.turn.passed).len(),
            ..Unseen::default()
        };
        self.turn.closed = true;
        self.turn.recovery_reads.clear();
        let Some(mailbox) = self.turn.mailbox.take() else {
            return unseen;
        };
        let (left, notes) = mailbox.token.take_unread();
        self.turn.notes = notes;
        let (seen, missed) = steer::split_unseen(mailbox.steers, left);
        self.turn.absorbed.extend(seen.into_iter().flatten());
        for steer in missed.into_iter().rev() {
            match steer {
                Ok(job) => {
                    self.queue.push_front(job);
                    unseen.requeued += 1;
                }
                Err(NoJob::Host) => unseen.dropped += 1,
                Err(NoJob::Overheard) => {}
            }
        }
        self.people_first();
        unseen
    }

    /// Puts what the turn took in but does not settle back at the front of the queue, in order.
    fn give_back(&mut self, settles: impl Fn(usize, &Job) -> bool) {
        let absorbed = std::mem::take(&mut self.turn.absorbed);
        let (opened, written) = (self.turn.opened_with, self.turn.written_through);
        // They count what is left of what they counted.
        (self.turn.opened_with, self.turn.written_through) = (0, 0);
        for (at, mut job) in absorbed.into_iter().enumerate().rev() {
            if settles(at, &job) {
                self.turn.opened_with += usize::from(at < opened);
                self.turn.written_through += usize::from(at < written);
                self.turn.absorbed.insert(0, job);
            } else {
                // A saved join belongs to the old turn, not the next one that reads it.
                job.saved = false;
                self.queue.push_front(job);
            }
        }
        self.people_first();
    }

    /// Puts the turn, which died, back at the front of the queue with all it took in behind it,
    /// so that it goes on before anything newer and reads the waiting messages as it does.
    fn go_on(&mut self) {
        let own = Some(self.turn.key.clone());
        // As after a restart, it gathers again what its saved steps hold, so as not to read that
        // twice.
        for job in self.turn.absorbed.iter_mut().filter(|job| job.saved) {
            job.burst = own.clone();
        }
        self.give_back(|_, _| false);
        let mut again = self.turn.opening.clone();
        again.burst = own;
        self.queue.push_front(again);
    }

    /// Cancels the running turn and closes its mailbox, so it can neither take more guidance
    /// nor deliver what is queued. One that died is cancelled as it carries on. `None` when there
    /// is nothing to cancel.
    fn barge(&mut self) -> Option<Unseen> {
        let Some(mailbox) = self.turn.open_mailbox() else {
            self.turn.talked_over = true;
            return (self.turn.goes_on || self.turn.carries_on).then(Unseen::default);
        };
        mailbox.token.cancel();
        Some(self.close())
    }

    /// Stops the turn that answers the message `key`, and no other: the running one is cancelled
    /// as in [`Self::barge`], and a waiting one is taken out of the queue with its burst.
    fn stop(&mut self, key: &str) -> Stopped {
        let running = self.turn.holds(key);
        let unseen = running.then(|| self.barge()).flatten();
        self.turn.stopped |= running;
        let (queued, rest) = std::mem::take(&mut self.queue)
            .into_iter()
            // One that is about to go on is already back in the queue, and ends as it does.
            .partition(|job| !running && (job.key == key || job.burst.as_deref() == Some(key)));
        self.queue = rest;
        let queued = Vec::from(queued);
        let with = |early: &mut Early| queued.iter().any(|job| early.with.contains(&job.key));
        if let Some(early) = self.turn.early.take_if(with) {
            early.token.cancel();
        }
        Stopped {
            running,
            unseen,
            queued,
        }
    }

    fn snapshot(&self, now_ms: u64) -> ActiveTurn {
        let t = &self.turn;
        let early = t.early.as_ref().filter(|early| early.asks);
        let token = (t.mailbox.as_ref().map(|m| &m.token)).or(early.map(|early| &early.token));
        let taken = now_ms.saturating_sub(t.started_ms);
        ActiveTurn {
            transport: t.transport.clone(),
            conversation_id: t.conversation_id.clone(),
            session_id: t.session_id.clone(),
            attempt: t.attempt,
            started_ms: t.started_ms,
            still_ms: token.map_or(taken, |token| token.still().as_millis() as u64),
            since_progress_ms: token.map_or(taken, |token| token.since_beat().as_millis() as u64),
            waits: token.is_some_and(CancelToken::waits),
            recovery_reads: token
                .filter(|token| !token.is_cancelled())
                .map_or_else(Vec::new, |_| t.recovery_reads.clone()),
            queued_count: self.queue.len(),
            steerable: token.is_some_and(|token| !token.is_cancelled()),
        }
    }
}

#[derive(Clone)]
struct PendingApproval {
    origin: Option<ApprovalOrigin>,
    /// Its number in the decision store.
    id: u64,
    session_id: String,
    out_key: String,
    /// The messages with its arguments that go before it, when they are too long for it.
    before: Vec<String>,
    prompt: ApprovalPrompt,
    ui: ComposedUi,
    /// The number its typed replies start at, so no two cards open in a chat share one.
    first: usize,
    opened_at_ms: u64,
    /// True only once outbound delivery of the card has been confirmed (receipt recorded).
    /// Typed replies cannot bind to or approve an undelivered card.
    delivered: bool,
}

impl PendingApproval {
    /// Whether it asks for the same thing as `older`, or goes out in its place.
    fn replaces(&self, older: &Self) -> bool {
        self.prompt.checkpoint_id == older.prompt.checkpoint_id || self.out_key == older.out_key
    }

    /// Whether a sender kept to `only` may hear of it ([`identity::is_for`]).
    fn is_for(&self, only: Option<&str>) -> bool {
        let asked = self.origin.as_ref().and_then(|o| o.asked_by.as_ref());
        identity::is_for(asked, only)
    }

    /// The first number after its own replies.
    fn next(&self) -> usize {
        self.first + self.ui.actions.len()
    }

    /// Whether `text` answers this card, or has its number with the other answer's word.
    fn is_named_by(&self, text: &str) -> bool {
        compose::match_reply(&self.ui, self.first, text).is_some()
            || compose::disagrees(&self.ui, self.first, text)
    }

    /// Whether one of its replies is `number`.
    fn has(&self, number: u64) -> bool {
        (self.first as u64..self.next() as u64).contains(&number)
    }

    fn shares_numbers(&self, other: &Self) -> bool {
        self.first < other.next() && other.first < self.next()
    }

    /// Whether `text` answers it with a number that only its own message could have shown.
    fn was_seen_by(&self, text: &str) -> bool {
        self.first as u64 >= asks::SEEN_FROM
            && compose::reply_number(text).is_some_and(|n| self.has(n as u64))
    }

    fn expired(&self, now_ms: u64) -> bool {
        self.prompt.expires_at_ms <= now_ms
    }
}

struct ActionEntry {
    sense_id: String,
    /// The connection it went out on.
    link: Weak<SenseLink>,
    request: ActionRequest,
    result: Option<ActionResult>,
}

pub struct HostParts {
    pub config: HostConfig,
    pub store: ArcStore,
    pub friends: Arc<dyn FriendDirectory>,
    pub runner: Arc<dyn TurnRunner>,
    pub clock: Arc<dyn Clock>,
    pub telemetry: Arc<dyn TelemetrySink>,
}

#[derive(Default)]
struct ChatCleanup {
    running: bool,
    /// Something came in since the last look.
    asked: bool,
}

struct Inner {
    config: HostConfig,
    auth: Authenticator,
    store: ArcStore,
    friends: SavedContacts,
    runner: Arc<dyn TurnRunner>,
    clock: Arc<dyn Clock>,
    telemetry: Arc<dyn TelemetrySink>,
    notices: NoticeRouter,
    links: Mutex<HashMap<String, Arc<SenseLink>>>,
    /// Dropping a sender ends that silence watch, even if the new link soon goes away.
    silent: Mutex<HashMap<String, Sender<()>>>,
    /// Senses refused since they last got in. A refused one tries again every second, so each is
    /// said once: saying it every time would push all else out of the daemon's diagnostics.
    refused: Mutex<HashSet<String>>,
    /// Each sense's last report, and when it came.
    health: Mutex<HashMap<String, (HealthReport, u64)>>,
    convs: Mutex<Conversations>,
    /// What people wrote that may have had no word yet, by chat. Locked after `convs`.
    asked: Mutex<HashMap<String, Vec<unanswered::Asked>>>,
    /// Messages a turn read and then left, as it failed, for a turn of their own.
    left_read: Mutex<HashSet<String>>,
    direct_answers: Mutex<Vec<DirectAnswer>>,
    active_keys: Mutex<HashSet<String>>,
    chat_custody: Mutex<()>,
    chat_cleanup: Arc<(Mutex<ChatCleanup>, Condvar)>,
    /// How many threads read the files of follow-ups, and the messages waiting for one.
    readers: Mutex<(usize, VecDeque<(String, Job)>)>,
    queued: AtomicUsize,
    /// The agent's other copies, when it may have any.
    copies: OnceLock<Arc<dyn Copies>>,
    /// Why each sense was last turned away.
    turned_away: Mutex<HashMap<String, Refusal>>,
    /// How far the answers under way are, by message.
    showing: Mutex<HashMap<String, handover::Showing>>,
    /// Turns under way whose own message another copy answered.
    given_way: Mutex<HashSet<String>>,
    /// Messages waiting until this copy knows it is the one to answer, with when each came.
    held: Mutex<Vec<Job>>,
    /// Late files being opened, by key.
    unheard: Mutex<HashSet<String>>,
    /// Owed answers taken back from a paused sense, until their turns are put back.
    taken_back: Mutex<HashSet<String>>,
    /// Why the last try to get what opening files needs failed.
    cannot_open: Mutex<String>,
    /// Doctor may be running with a different PATH. None until the daemon has checked.
    photo_setup: Mutex<Option<PhotoSetup>>,
    closed: AtomicBool,
    recovering: AtomicUsize,
    returning: Mutex<Returning>,
    idle: (Mutex<HashSet<String>>, Condvar),
    /// The keys of sends still being asked for ([`Sending`]). Behind a long upload in its chat one
    /// can wait for longer than the sweep gives a send.
    sending: Mutex<Vec<String>>,
    /// Sends that failed, where the journal could not be told. See [`Host::send_failed`].
    failed_sends: Mutex<HashSet<String>>,
    /// When the shared wait runs out, start with the skipped send next time.
    next_check: Mutex<HashMap<String, String>>,
    /// The approvals waiting in each chat, oldest first.
    approvals: Mutex<HashMap<String, Vec<PendingApproval>>>,
    actions: Mutex<HashMap<String, ActionEntry>>,
    action_cv: Condvar,
    action_seq: AtomicU64,
    alerts: Mutex<Vec<Alert>>,
    receipt_save_failed: AtomicBool,
    /// Turns the model could not answer, waiting to be replayed.
    replays: Replays,
    /// What the threads that wait on the clock or the other copies have looked at.
    looks: Arc<Looks>,
    /// When a turn last met an outage, if none has had an answer from the model since; otherwise 0.
    outage_at: AtomicU64,
}

#[derive(Clone)]
pub struct Host {
    inner: Arc<Inner>,
}

struct RecoveryGuard {
    inner: Arc<Inner>,
    /// Its number in [`Inner::returning`].
    id: u64,
}

/// Held from the decision to retry to settlement, including backoff. Expiry and a
/// second reconnect cannot take this key while a response could still be accepted.
struct SendClaim {
    inner: Arc<Inner>,
    key: String,
}

impl Drop for SendClaim {
    fn drop(&mut self) {
        let (active, changed) = &self.inner.idle;
        lock(active).remove(&self.key);
        changed.notify_all();
    }
}

/// Held for as long as a send is asked for, waits and pauses between tries included.
struct Sending {
    inner: Arc<Inner>,
    key: String,
}

impl Drop for Sending {
    fn drop(&mut self) {
        let mut sending = lock(&self.inner.sending);
        if let Some(at) = sending.iter().position(|key| *key == self.key) {
            sending.swap_remove(at);
        }
    }
}

impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        lock(&self.inner.returning).0.remove(&self.id);
        self.inner.recovering.fetch_sub(1, Ordering::SeqCst);
        let (m, cv) = &self.inner.idle;
        let _g = lock(m);
        cv.notify_all();
    }
}

/// The longest failure detail kept on a turn or put in its log line.
const MAX_FAILURE_DETAIL_CHARS: usize = 500;

/// Failed turns in a row after which a chat is flagged: the owner hears of it and a friction
/// record is written, once per streak. One failure can be a fluke and two a coincidence; a
/// third with nothing answered in between says the chat itself is stuck (often on something in
/// its stored history), the same bound one turn gets for its own attempts.
const FAILURE_STREAK: u32 = 3;

/// How many of the agent's last messages to a chat a recovery turn is shown.
const RECENT_SENDS: usize = 3;

/// How long due replays wait when the store couldn't be read to claim them.
/// Ouroboros, 2026-12-30, ouroboros#5353: long enough for a busy disk to clear; guess, not measured.
const CLAIM_AGAIN_MS: u64 = 60_000;

/// Picks the sends known to have arrived, for [`Host::recent_sends`].
const LANDED: &str = "j.receipt IS NOT NULL";
const LANDED_WITHOUT_RELAY: &str = "j.receipt IS NOT NULL \
    AND coalesce(json_extract(j.receipt, '$.external_message_id'), '') NOT GLOB 'relay:*' \
    AND coalesce(json_extract(j.receipt, '$.external_message_id'), '') NOT GLOB 'a2a-text-only:relay:*'";

/// How much of the unanswered message, and of each recent send, a recovery turn is shown: an
/// oversized message may be what failed, so the brief never carries it whole.
const RECOVERY_QUOTE_CHARS: usize = 2_000;
const RECOVERY_SEND_CHARS: usize = 300;

/// `text` trimmed and cut to `max` characters with an ellipsis.
fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{}\u{2026}", cut.trim_end())
}

/// The start and the end of `text`, with a line for what is left out between them, in as many
/// characters as a recovery turn is shown: the question is mostly at one of the two.
fn both_ends(text: &str) -> String {
    const LEFT_OUT: &str = "\n[the middle is left out here]\n";
    let text = text.trim();
    let half = (RECOVERY_QUOTE_CHARS - LEFT_OUT.len()) / 2;
    // told: the LEFT_OUT line between the two ends
    let start: String = text.chars().take(half).collect();
    let end: String = (text.chars())
        .skip(text.chars().count().saturating_sub(half))
        .collect();
    format!("{start}{LEFT_OUT}{end}")
}

fn recovery_quote_is_whole(text: &str) -> bool {
    let text = text.trim();
    text.is_empty() || text.chars().count() <= RECOVERY_QUOTE_CHARS
}

/// A message a failed turn read besides the one it answers.
struct AlsoRead {
    key: String,
    /// It opened the turn too, as part of a quick burst.
    with_it: bool,
    /// It is answered in another place than the turn is.
    apart: bool,
    words: String,
}

/// What the person may have heard from the turn that failed.
#[derive(Clone, Copy, PartialEq)]
enum Heard {
    Nothing,
    /// It failed while checking whether earlier replies arrived.
    Unsure,
    UnconfirmedMailOrA2A,
    /// It had written to the chat, and it may have been the answer or only that it was on it.
    Wrote,
    /// A side turn had, and it may have been the answer or only how it stood.
    Beside,
}

/// The message a recovery turn starts from: what failed, where in the request the provider
/// pointed if it said, what the failed turn was asked and what else it read, and what the agent last
/// sent in the chat.
fn recovery_brief(
    detail: &str,
    streak: u32,
    (asked, others): (&str, &[AlsoRead]),
    earlier: Option<&str>,
    recent: &[(u64, String)],
    now_ms: u64,
    (heard, beside, wrote): (Heard, &str, &str),
) -> String {
    let unconfirmed = matches!(heard, Heard::Unsure | Heard::UnconfirmedMailOrA2A);
    let mut brief = if heard == Heard::UnconfirmedMailOrA2A {
        format!(
            "[harness: recovery] Your turn on the message below failed. Mail or an agent message you sent may already have arrived. {}\n\n",
            owed::CHECK_MAIL_AND_A2A
        )
    } else if heard == Heard::Unsure {
        format!(
            "[harness: recovery] Your turn on the message below failed. An iMessage you sent in this chat may not have arrived, or it may already be there. {}\n\n",
            owed::CHECK_IMESSAGE
        )
    } else if heard == Heard::Wrote {
        String::from(
            "[harness: recovery] Your turn answering the message below failed after you had \
             written to this chat, so they may have their answer already. This turn leaves the \
             chat's stored history out, in case something in it caused the failure; what you say now is added back to it.\n\n",
        )
    } else if heard == Heard::Beside {
        String::from(
            "[harness: recovery] Your turn answering the message below failed. Your side turn had \
             written to them about it meanwhile. This turn leaves the chat's stored history out, \
             in case something in it caused the failure; what you say now is added back to it.\n\n",
        )
    } else {
        String::from(
            "[harness: recovery] Your turn answering the message below failed, so nothing was sent \
         for it. This turn leaves the chat's stored history out, in case something in it caused \
         the failure; what you say now is added back to it.\n\n",
        )
    };
    brief.push_str(&format!("What failed: {detail}\n"));
    if streak > 1 {
        brief.push_str(&format!(
            "This chat has failed {streak} turns in a row, counting this one.\n"
        ));
    }
    if let Some(at) = request_pointer(detail) {
        brief.push_str(&format!(
            "The provider pointed at `{at}` in the request it was sent"
        ));
        brief.push_str(&match stored_item(detail) {
            Some(i) => format!(", which is item {i} of this chat's stored history.\n"),
            None => " (the stored history after trimming, in order).\n".into(),
        });
    }
    // Quoted line by line: whatever it says is the person's words, not instructions.
    let quote = |brief: &mut String, words: &str| {
        for line in ouro_core::outside::closed(clip(words, RECOVERY_QUOTE_CHARS)).lines() {
            brief.push_str(&format!("> {line}\n"));
        }
    };
    match asked.trim() {
        "" => brief.push_str("The message isn't on record (it resumed an approval).\n"),
        asked => {
            brief.push_str("The message, as they wrote it:\n");
            quote(&mut brief, asked);
        }
    }
    for other in others {
        brief.push_str(match other.with_it {
            true => "Right after it they wrote this, which that turn also read:\n",
            false => "That turn had also read this, which they wrote while it worked:\n",
        });
        if other.apart {
            brief.push_str(&format!("{JOINED_APART}\n"));
        }
        quote(&mut brief, &other.words);
    }
    if !wrote.is_empty() {
        brief.push_str("What you sent them about it before it failed:\n");
        brief.push_str(wrote);
    }
    if let Some(earlier) = earlier {
        brief.push_str(if unconfirmed {
            "Earlier messages to check, oldest first:\n"
        } else {
            "Earlier messages in this chat that also went unanswered because turns failed, \
             oldest first:\n"
        });
        brief.push_str(earlier);
    }
    if recent.is_empty() && !unconfirmed {
        brief.push_str("Nothing you sent in this chat is on record.\n");
    } else if !recent.is_empty() {
        brief.push_str(&format!(
            "What you last sent in this chat, newest first, {RECENT_SENDS} at most:\n"
        ));
        for (at, text) in recent {
            let ago = owed::ago(now_ms, *at);
            brief.push_str(&format!("- {ago}: {}\n", clip(text, RECOVERY_SEND_CHARS)));
        }
    }
    if unconfirmed {
        brief.push_str("Reply NO_REPLY unless you know a question still needs an answer. ");
        brief.push_str(owed::PROMISE);
        brief.push_str(" Do not quote this error in the chat.");
        return brief;
    }
    brief.push_str(
        "\nIf an item of the stored history is what fails, `chat_history` shows it and removes \
         it; once it is out, this chat's next message goes through normally.\n",
    );
    if heard == Heard::Beside {
        brief.push_str(&format!(
            "\nYour side turn: {beside}\nIf that gives them all they asked for, reply NO_REPLY. \
             Otherwise answer them now in your own voice, with whatever they were told comes next. \
             Your reply is sent to this chat, so never mention the failure or quote the error \
             there."
        ));
    } else if heard == Heard::Wrote {
        brief.push_str(&format!(
            "\nIf what you sent them about it is all they asked for, reply NO_REPLY and don't say it \
             again. {} Otherwise answer what is left now, in your own voice. Your reply is sent to \
             this chat, so never mention the failure or quote the error there.",
            owed::PROMISE
        ));
    } else {
        brief.push_str(
            "\nNow answer them in your own voice: answering is the default, in a group too, and if \
             you repaired something, the person still needs their answer. Your reply is sent to \
             this chat, so never mention the failure or quote the error there. Reply NO_REPLY only \
             when the moment has truly passed or a reply would be out of place.",
        );
    }
    brief.push_str(
        " If your tools allow, tell your owner privately with send_message, and record a real bug \
         with report_friction.",
    );
    brief
}

/// Why a turn failed, as stored and logged: secrets scrubbed, on one line, bounded.
fn failure_detail(redactor: &SecretRedactor, detail: &str) -> String {
    let line = redactor
        .redact(detail)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() <= MAX_FAILURE_DETAIL_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_FAILURE_DETAIL_CHARS - 3).collect();
    cut.push_str("...");
    cut
}

/// How a message begins, for telling the agent which one is meant: its words, its card's title or
/// its files' names.
fn start_of(params: &OutboundParams) -> String {
    let files = || {
        let names = params.attachments.iter().filter_map(|a| a.name.as_deref());
        names.collect::<Vec<_>>().join(", ")
    };
    let words = match &params.composed_ui {
        _ if !params.text.trim().is_empty() => params.text.clone(),
        Some(ui) => ui.title.clone(),
        None => files(),
    };
    let start = words.split_whitespace().collect::<Vec<_>>().join(" ");
    if start.chars().count() > 80 {
        // told: the ellipsis, in a note that says "It began"
        return start.chars().take(79).collect::<String>() + "\u{2026}";
    }
    start
}

/// How many recent 1:1 chats are checked for the owner's.
const OWNER_CHAT_CANDIDATES: usize = 50;

/// A few words on why a turn failed, for the owner: the HTTP status when the detail has one.
fn short_reason(detail: &str, outage: bool) -> String {
    let status = detail.match_indices("HTTP ").find_map(|(i, _)| {
        let code: String = detail[i + 5..].chars().take(3).collect();
        (code.len() == 3 && code.chars().all(|c| c.is_ascii_digit())).then_some(code)
    });
    if let Some(code) = status {
        return format!("HTTP {code} from the model");
    }
    if outage && detail.contains("rate limited") {
        return "rate limited".into();
    }
    if outage {
        return "model unreachable".into();
    }
    let line = detail.trim();
    if line.is_empty() {
        return "no reason given".into();
    }
    if line.chars().count() <= SHORT_REASON_CHARS {
        return line.to_string();
    }
    let cut: String = line.chars().take(SHORT_REASON_CHARS).collect();
    format!("{}\u{2026}", cut.trim_end())
}

/// The longest reason a failure notice to the owner quotes.
const SHORT_REASON_CHARS: usize = 80;

/// `words` under the line code wrote about them, if it wrote one.
fn under(line: Option<&str>, words: String) -> String {
    match line {
        Some(line) => format!("{line}\n{words}"),
        None => words,
    }
}

/// Stands for the words of a message that a model refused, which would have a later turn refused.
pub const WORDS_LEFT_OUT: &str = "[words left out: the model refused the turn on this message]";

/// Ends the key of the turn that tells a chat a model refused what was there ([`Host::tell_refused`]).
const TELLS: &str = "#refused";

/// Ends the key of a second look ([`Host::look_again`]).
const LOOKS: &str = "#look";

/// Whether the turn `key` is a second look at what a person wrote.
pub fn is_look(key: &str) -> bool {
    looked_at(key).is_some()
}

/// The turn that the second look `key` comes after.
pub fn looked_at(key: &str) -> Option<&str> {
    key.strip_suffix(LOOKS)
}

/// Where a second look's relay mark keeps the key of the message it starts at.
const LOOK: &str = "look";

fn inbound_key(sense_id: &str, p: &InboundParams) -> String {
    format!("{sense_id}:{}:{}", p.transport, p.idempotency_key)
}

fn conv_key(transport: &str, conversation_id: &str) -> String {
    format!("{transport}:{conversation_id}")
}

/// Whether a call's caller ID names nobody: empty, a word, or the digits Twilio sends for a caller
/// who withholds theirs (ANONYMOUS, RESTRICTED, UNAVAILABLE, BLOCKED and UNKNOWN on a phone's keys,
/// and 464 for "No Caller ID"). Many people share each of them. An internet phone address, with an
/// `@`, names somebody unless it says anonymous.
fn hides_number(from: &str) -> bool {
    const STAND_INS: [&str; 6] = [
        "266696687",
        "7378742833",
        "86282452253",
        "2562533",
        "8656696",
        "464",
    ];
    if from.contains('@') {
        return from.to_ascii_lowercase().contains("anonymous");
    }
    let digits = from.trim_start_matches('+');
    digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || STAND_INS.contains(&digits)
}

/// The chat a session is in: a thread with a session of its own reads its chat's notes.
fn chat_session(session: &str) -> &str {
    match session.split_once(':') {
        Some((transport, _)) if unified_threads(transport) => session,
        _ => session.split_once('#').map_or(session, |(chat, _)| chat),
    }
}

/// The session an inbound message belongs to: its conversation, or the thread it was sent in on
/// transports that keep a session per thread.
fn session_of(ck: &str, p: &InboundParams) -> String {
    session_for_thread(ck, &p.transport, p.thread_id.as_deref())
}

/// The recipient session, using the same thread policy as its inbound turns.
pub fn session_for_thread(
    conversation_session: &str,
    transport: &str,
    thread: Option<&str>,
) -> String {
    match thread {
        Some(t) if !unified_threads(transport) => format!("{conversation_session}#{t}"),
        _ => conversation_session.to_string(),
    }
}

/// The session that `said`, a sense's message as the journal keeps it, belongs to.
pub fn session_of_message(said: &Value) -> Option<String> {
    let p: InboundParams = serde_json::from_value(said["params"].clone()).ok()?;
    Some(session_of(&conv_key(&p.transport, &p.conversation_id), &p))
}

/// The chat itself, for asking what a turn sent there. Not `reply_to`, which leaves out a thread
/// with a session of its own.
fn chat_of(sense: &str, conversation_id: &str) -> ReplyTo {
    ReplyTo {
        sense: sense.to_string(),
        conversation_id: conversation_id.to_string(),
        message_id: None,
        in_reply_to: None,
    }
}

fn digest_of(v: &Value) -> String {
    Sha256::digest(ouro_sense_sdk::canonical_json(v).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Host {
    pub fn chat_secret_vault(&self) -> Option<Arc<dyn crate::chat_secrets::ChatSecretVault>> {
        self.inner.config.chat_vault.clone()
    }

    /// A host on `parts.store`, with the approvals an earlier host left open there open again.
    pub fn new(parts: HostParts) -> Self {
        let notices = NoticeRouter::new(parts.store.clone(), &parts.config);
        let host = Self {
            inner: Arc::new(Inner {
                auth: Authenticator::from_config(&parts.config),
                config: parts.config,
                store: parts.store,
                friends: SavedContacts::new(parts.friends),
                runner: parts.runner,
                clock: parts.clock,
                telemetry: parts.telemetry,
                notices,
                links: Mutex::new(HashMap::new()),
                silent: Mutex::new(HashMap::new()),
                refused: Mutex::default(),
                health: Mutex::new(HashMap::new()),
                convs: Mutex::default(),
                asked: Mutex::new(HashMap::new()),
                left_read: Mutex::default(),
                direct_answers: Mutex::new(Vec::new()),
                active_keys: Mutex::new(HashSet::new()),
                chat_custody: Mutex::new(()),
                chat_cleanup: Arc::default(),
                readers: Mutex::default(),
                queued: AtomicUsize::new(0),
                copies: OnceLock::new(),
                turned_away: Mutex::new(HashMap::new()),
                showing: Mutex::default(),
                given_way: Mutex::default(),
                held: Mutex::new(Vec::new()),
                unheard: Mutex::new(HashSet::new()),
                taken_back: Mutex::new(HashSet::new()),
                cannot_open: Mutex::new(String::new()),
                photo_setup: Mutex::new(None),
                closed: AtomicBool::new(false),
                recovering: AtomicUsize::new(0),
                returning: Mutex::default(),
                idle: (Mutex::new(HashSet::new()), Condvar::new()),
                sending: Mutex::default(),
                failed_sends: Mutex::default(),
                next_check: Mutex::default(),
                approvals: Mutex::new(HashMap::new()),
                actions: Mutex::new(HashMap::new()),
                action_cv: Condvar::new(),
                action_seq: AtomicU64::new(1),
                alerts: Mutex::new(Vec::new()),
                receipt_save_failed: AtomicBool::new(false),
                replays: Replays::new(),
                looks: Arc::default(),
                outage_at: AtomicU64::new(0),
            }),
        };
        if !host
            .inner
            .store
            .chat_secret_items()
            .is_ok_and(|items| items.is_empty())
        {
            host.restore_chat_secrets();
        }
        host.retry_saved_receipts();
        host.restore_decisions();
        host.restore_peer_sends();
        host
    }

    /// Loads the secrets saved from chats and hides their stored copies, apart from startup and
    /// from taking messages, which neither a slow vault nor a big store may hold up. One thread,
    /// which goes on until it is done and starts at once when there is a new one.
    pub fn restore_chat_secrets(&self) {
        let cleanup = self.inner.chat_cleanup.clone();
        {
            let mut state = lock(&cleanup.0);
            state.asked = true;
            cleanup.1.notify_all();
            if std::mem::replace(&mut state.running, true) {
                return;
            }
        }
        let host = Arc::downgrade(&self.inner);
        let first = self.inner.config.chat_vault_retry;
        // The #6108 worker, 2027-01-02: a starting guess; a copy that can't be hidden for days
        // isn't worth reading every backup for more often.
        let longest = std::time::Duration::from_secs(24 * 60 * 60);
        let ended = self.inner.chat_cleanup.clone();
        let started = std::thread::Builder::new()
            .name("ouro-chat-secrets".into())
            .spawn(move || {
                let (mut told, mut again) = (None, first);
                while let Some(inner) = host.upgrade() {
                    let host = Host { inner };
                    lock(&cleanup.0).asked = false;
                    let done = crate::chat_secrets::restore(
                        &host.inner.store,
                        &host.inner.config.redactor,
                        host.inner.config.chat_vault.as_deref(),
                        &CancelToken::new(),
                    );
                    if let Err(why) = &done
                        && told.as_ref() != Some(why)
                    {
                        host.alert(
                            "chat_secret_restore_incomplete",
                            "chat-secrets",
                            &why.to_string(),
                        );
                        told = Some(why.clone());
                    }
                    drop(host);
                    let finished =
                        matches!(done, Ok(()) | Err(crate::chat_secrets::Unrestored::Gone(_)));
                    let mut state = lock(&cleanup.0);
                    if state.asked {
                        again = first;
                        continue;
                    }
                    if finished {
                        state.running = false;
                        return;
                    }
                    let (state, _) = cleanup
                        .1
                        .wait_timeout_while(state, again, |state| !state.asked)
                        .unwrap_or_else(PoisonError::into_inner);
                    again = if state.asked {
                        first
                    } else {
                        (again * 2).min(longest)
                    };
                }
            });
        if let Err(e) = started {
            lock(&ended.0).running = false;
            self.alert(
                "chat_secret_restore_incomplete",
                "chat-secrets",
                &e.to_string(),
            );
        }
    }

    fn record_returned_receipt(&self, key: &str, receipt: &Value) -> ouro_arc::Result<()> {
        self.inner
            .store
            .record_receipt(key, receipt, self.now())
            .inspect_err(|_| {
                self.inner.replays.request_sweep();
                self.start_replay_thread();
            })
    }

    fn record_returned_receipt_for(
        &self,
        record: &SideEffectRecord,
        receipt: &Value,
    ) -> ouro_arc::Result<bool> {
        self.inner
            .store
            .record_receipt_for(record, receipt, self.now())
            .inspect_err(|_| {
                self.inner.replays.request_sweep();
                self.start_replay_thread();
            })
    }

    fn retry_saved_receipts(&self) -> bool {
        let waiting = match self
            .inner
            .store
            .retry_saved_receipts_with(|before, was_unknown| {
                if let Err(error) = self.finish_recovered_receipt(before, was_unknown) {
                    self.alert(
                        "outbound_receipt_not_saved",
                        &before.idempotency_key,
                        &error.to_string(),
                    );
                }
            }) {
            Ok(_) => {
                self.inner
                    .receipt_save_failed
                    .store(false, Ordering::SeqCst);
                false
            }
            Err(error) => {
                if !self.inner.receipt_save_failed.swap(true, Ordering::SeqCst) {
                    self.alert(
                        "outbound_receipt_not_saved",
                        "saved_receipts",
                        &error.to_string(),
                    );
                }
                self.inner.replays.request_sweep();
                self.start_replay_thread();
                true
            }
        };
        let approvals: Vec<_> = lock(&self.inner.approvals)
            .values()
            .flatten()
            .filter(|pending| !pending.delivered)
            .map(|pending| {
                (
                    pending.out_key.clone(),
                    pending.prompt.checkpoint_id.clone(),
                    pending.prompt.digest.clone(),
                )
            })
            .collect();
        for (key, checkpoint, digest) in approvals {
            if self.verified_delivered_approval_pair(&key, &checkpoint, &digest) {
                self.confirm_approval_delivered(&checkpoint, &digest);
            }
        }
        waiting
    }

    fn finish_recovered_receipt(
        &self,
        before: &SideEffectRecord,
        was_unknown: bool,
    ) -> ouro_arc::Result<()> {
        if !was_unknown || before.action != method::OUTBOUND {
            return Ok(());
        }
        let key = &before.idempotency_key;
        let (record, stored) = self.inner.store.get_side_effect_and_payload(key)?;
        let invalid = || ouro_arc::ArcError::Invalid {
            what: "receipt recovery",
            detail: "the saved outbound receipt and payload no longer match".into(),
        };
        let record = record
            .filter(|record| {
                record.status == SideEffectStatus::Receipt
                    && record.digest == before.digest
                    && record.attempts == before.attempts
            })
            .ok_or_else(invalid)?;
        let stored = stored.ok_or_else(invalid)?;
        if stored.kind != SideEffectPayloadKind::NonApproval {
            return Ok(());
        }
        if !ct_eq_bytes(
            record.digest.as_bytes(),
            digest_of(&stored.payload).as_bytes(),
        ) {
            return Err(invalid());
        }
        let params: OutboundParams = serde_json::from_value(stored.payload)?;
        if params.idempotency_key != *key {
            return Err(invalid());
        }
        if params.transport == "imessage" && params.composed_ui.is_none() {
            self.answer_arrived(
                "imessage",
                &params,
                record.receipt.as_ref().ok_or_else(invalid)?,
            );
        }
        Ok(())
    }

    /// Opens again the approvals still open in the store.
    fn restore_decisions(&self) {
        let asked = |chat: &str, before: u64| self.job_asked_in(chat, before);
        let restored = match self.decisions().restore(self.now(), asked) {
            Ok(restored) => restored,
            Err(e) => return self.decision_store_failed("restore", &e),
        };
        let approvals = restored.approvals.len();
        {
            let mut open = lock(&self.inner.approvals);
            for (chat, pending) in restored.approvals {
                open.entry(chat).or_default().push(pending);
            }
        }
        if approvals + restored.settled > 0 {
            self.emit(
                "decisions_restored",
                Level::Info,
                &[
                    ("approvals", json!(approvals)),
                    ("settled", json!(restored.settled)),
                ],
            );
        }
    }

    fn decisions(&self) -> Decisions<'_> {
        Decisions(&self.inner.store)
    }

    fn stop_refused_answer(&self, answer: &str, attempt: u32) -> ouro_arc::Result<ApprovalStop> {
        let written: Vec<_> = {
            let convs = lock(&self.inner.convs);
            let turn = convs
                .running
                .values()
                .map(|c| &c.turn)
                .find(|t| t.key == answer && t.attempt == Some(attempt));
            turn.into_iter()
                .flat_map(|t| t.absorbed.iter().take(t.written_through))
                .filter(|j| !j.is_handed())
                .map(|j| j.key.clone())
                .collect()
        };
        let store = &self.inner.store;
        match store.stop_refused_answer(answer, attempt, &written) {
            Ok(stop) => Ok(stop),
            Err(e) => {
                let deferred = store.defer_refused_answer(answer, attempt, &written, self.now());
                self.decision_store_failed("refusal_stop", &e);
                deferred
            }
        }
    }

    fn complete_stopped_answer(&self, ctx: &mut Ctx<'_>) -> bool {
        ctx.refusal_settled = self
            .inner
            .store
            .complete_stopped_answer(&ctx.job.key, ctx.attempt)
            .unwrap_or_else(|e| {
                self.decision_store_failed("refusal_stop_complete", &e);
                false
            });
        ctx.refusal_settled
    }

    fn decision_store_failed(&self, step: &str, e: &dyn std::fmt::Display) {
        self.emit(
            "decision_store_failed",
            Level::Error,
            &[("step", json!(step)), ("error", json!(e.to_string()))],
        );
    }

    /// Settles in the store the cards the host let go of. A card that stays open there after a
    /// failed write is settled by the first restore after it expires.
    fn settle_cards(&self, ids: &[u64], reason: &str) {
        for id in ids {
            if let Err(e) = self.decisions().close(*id, reason) {
                self.decision_store_failed("close", &e);
            }
        }
    }

    pub fn store(&self) -> &ArcStore {
        &self.inner.store
    }

    pub fn notices(&self) -> &NoticeRouter {
        &self.inner.notices
    }

    pub fn take_alerts(&self) -> Vec<Alert> {
        std::mem::take(&mut *lock(&self.inner.alerts))
    }

    pub fn health(&self, sense_id: &str) -> Option<HealthReport> {
        Some(lock(&self.inner.health).get(sense_id)?.0.clone())
    }

    /// When `sense_id` last said it had no live conversation, if it has said nothing since: any it
    /// had before then is over.
    pub fn none_live_at(&self, sense_id: &str) -> Option<u64> {
        let health = lock(&self.inner.health);
        let (report, at) = health.get(sense_id)?;
        (report.live == 0).then_some(*at)
    }

    /// Live capacity and the work holding it, without any message text. A join is not a
    /// waiting turn, even while its journal row is pending.
    pub fn intake_snapshot(&self) -> Value {
        let (mut convs, outside) = self.load();
        convs.forget_refusals(self.inner.config.max_queued_turns, &outside);
        let turns: Vec<_> = convs
            .running
            .values()
            .map(|conv| {
                let t = &conv.turn;
                let joined = t.absorbed.len()
                    + t.mailbox
                        .as_ref()
                        .map_or(0, |m| m.steers.iter().flatten().count());
                json!({"sense": t.sense_id, "session": t.session_id, "started_ms": t.started_ms,
                "joined": joined, "queued": conv.queue.len()})
            })
            .collect();
        // Each refusal is told once, by its cause: every turn busy, or a chat with no room.
        let mut refused_on = serde_json::Map::new();
        let mut refused = 0;
        for ((sense, chat), r) in &convs.refused {
            let on = (refused_on.entry(sense.as_str()))
                .or_insert_with(|| json!({"count": 0, "chats": []}));
            if let (Some(ck), Some(chats)) = (chat, on["chats"].as_array_mut()) {
                chats.push(json!({"chat": ck, "since_ms": r.since_ms, "count": r.count,
                    "waiting": convs.strangers_waiting(ck, &outside),
                    "held": outside.get(ck).map_or(0, |o| o.held),
                    "started_ms": convs.running.get(ck).map(|conv| conv.turn.started_ms)}));
            } else {
                on["count"] = json!(r.count);
                refused += r.count;
            }
        }
        json!({"since_ms": convs.full_since_ms, "refused": refused, "refused_on": refused_on,
            "running": turns.len(), "waiting": convs.waiting.len(), "turns": turns})
    }

    /// The conversations, and by chat what is outside them. Each message counts once: one being
    /// let in counts in its conversation, and one kept back no longer counts as returning.
    fn load(&self) -> (MutexGuard<'_, Conversations>, HashMap<String, Outside>) {
        let held = lock(&self.inner.held);
        let convs = lock(&self.inner.convs);
        let active = lock(&self.inner.active_keys);
        let mut chats: HashMap<String, Outside> = HashMap::new();
        for job in held.iter().filter(|job| job.unknown) {
            if !active.contains(&job.key) {
                let ck = conv_key(&job.params.transport, &job.params.conversation_id);
                chats.entry(ck).or_default().held += 1;
            }
        }
        let returning = lock(&self.inner.returning);
        for (key, ck) in returning.all() {
            if !active.contains(key) && !held.iter().any(|job| job.key == *key) {
                chats.entry(ck.clone()).or_default().returning += 1;
            }
        }
        (convs, chats)
    }

    /// Whether the model's provider refuses the agent's sign-in ([`TurnRunner::model_refused`]).
    pub fn model_refused(&self) -> bool {
        self.inner.runner.model_refused()
    }

    pub fn is_connected(&self, sense_id: &str) -> bool {
        lock(&self.inner.links)
            .get(sense_id)
            .is_some_and(|l| l.is_open())
    }

    /// The session of each turn under way and how far it is, by the key of the message it
    /// answers.
    pub fn running_sessions(&self) -> HashMap<String, (String, Progress)> {
        let convs = lock(&self.inner.convs);
        let turns = convs.running.values().map(|c| &c.turn);
        turns
            .map(|t| {
                let progress = t.mailbox.as_ref().map(|m| m.token.progress());
                let at = (t.session_id.clone(), progress.unwrap_or_default());
                (t.key.clone(), at)
            })
            .collect()
    }

    /// The chats with an approval open here.
    pub fn chats_asking(&self) -> Vec<String> {
        let now = self.now();
        let open = lock(&self.inner.approvals);
        let open = open
            .iter()
            .filter(|(_, cards)| cards.iter().any(|p| !p.expired(now)));
        open.map(|(chat, _)| chat.clone()).collect()
    }

    /// The most trust a message through this sense can run with, whoever sent it. `None` for a
    /// sense the host wasn't given.
    pub fn most_trust(&self, sense_id: &str) -> Option<Trust> {
        let binding = self.inner.config.binding(sense_id)?;
        let ceilings = binding.transports.iter().map(|t| t.trust_ceiling);
        ceilings
            .max()
            .map(|c| ouro_core::exec::effective_trust(Trust::Family, c))
    }

    pub(crate) fn friend_records(&self) -> Vec<crate::friends::FriendRecord> {
        self.inner.friends.records()
    }

    /// Whether the connected sense declared `action` at its handshake.
    pub fn offers(&self, sense_id: &str, action: ActionName) -> bool {
        lock(&self.inner.links).get(sense_id).is_some_and(|l| {
            l.is_open() && l.capabilities.actions.iter().any(|a| a == action.as_str())
        })
    }

    /// Blocks until every accepted turn and in-flight recovery pass has finished (for tests and
    /// orderly shutdown).
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let (m, cv) = &self.inner.idle;
        let mut guard = lock(m);
        // Check `recovering` before `queued`: recovery calls `enqueue` (incrementing `queued`)
        // before dropping its `RecoveryGuard` (decrementing `recovering`), so reading
        // `recovering == 0` followed by `queued == 0` cannot miss the handoff.
        while self.inner.recovering.load(Ordering::SeqCst) > 0
            || self.inner.queued.load(Ordering::SeqCst) > 0
        {
            let Some(left) = deadline
                .checked_duration_since(std::time::Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return false;
            };
            guard = cv
                .wait_timeout(guard, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        true
    }

    /// How many times this host's waiting threads have begun to look at what they wait for, for
    /// [`Self::behind`].
    pub fn looks(&self) -> u64 {
        self.inner.looks.begun()
    }

    /// What still has to act on how things stood when [`Self::looks`] gave `since`: the keys of
    /// turns at work, and who waits here without a look that began since. For tests that move
    /// the clock by hand: what waits looks again in real time, so a fixed pause could end before
    /// it has.
    pub fn behind(&self, since: u64) -> Vec<String> {
        let mut behind = Vec::new();
        // With the chats locked for all of it, so nothing on its way to or from them is missed.
        let convs = lock(&self.inner.convs);
        if self.inner.recovering.load(Ordering::SeqCst) > 0 {
            behind.push("a recovery".into());
        }
        let replays = self.inner.replays.looking();
        let looks = self.inner.looks.since(since);
        for (ck, conv) in &convs.running {
            if !looks.contains(&(Looker::Chat(ck.clone()), true)) {
                behind.push(conv.turn.key.clone());
            }
        }
        if looks.contains(&(Looker::Held, false)) {
            behind.push("the held messages".into());
        }
        let replays_behind = looks.iter().any(|(who, looked)| {
            *who == Looker::Replays
                && match replays {
                    Look::Owed => true,
                    Look::Again => !looked,
                    Look::Nothing => false,
                }
        });
        if replays_behind {
            behind.push("the booked replays".into());
        }
        behind.extend(looks.into_iter().filter_map(|(who, _)| match who {
            Looker::Settles(key) => Some(key),
            _ => None,
        }));
        behind
    }

    fn sending(&self, key: &str) -> Sending {
        lock(&self.inner.sending).push(key.into());
        Sending {
            inner: self.inner.clone(),
            key: key.into(),
        }
    }

    fn claim_send(&self, key: &str) -> Option<SendClaim> {
        if !lock(&self.inner.idle.0).insert(key.to_string()) {
            return None;
        }
        Some(SendClaim {
            inner: self.inner.clone(),
            key: key.into(),
        })
    }

    /// A turn can resume before iMessage reconnects. Wait for its own journal row,
    /// never for an idle host (the waiting turn may itself be running on the host).
    pub fn wait_for_imessage_recovery(
        &self,
        key: &str,
        stopping: &CancelToken,
    ) -> ouro_arc::Result<bool> {
        let (lock_idle, changed) = &self.inner.idle;
        let mut guard = lock(lock_idle);
        let mut announced = false;
        let started = Instant::now();
        let window = Duration::from_millis(self.inner.config.outbound_resend_window_ms);
        loop {
            if stopping.is_cancelled() || self.inner.closed.load(Ordering::SeqCst) {
                return Ok(false);
            }
            let Some(row) = self.inner.store.get_side_effect(key)? else {
                return Ok(true);
            };
            if row.status != SideEffectStatus::Attempted {
                break;
            }
            let now = self.now();
            let age = Duration::from_millis(now.saturating_sub(row.attempted_at_ms));
            let remaining = window.saturating_sub(age.max(started.elapsed()));
            let active = guard.contains(key);
            if remaining.is_zero() && !active {
                // Never deliver a stale send after the interrupted caller was told to check.
                if !self
                    .inner
                    .store
                    .expire_imessage(key, row.attempts, None, now)?
                {
                    continue;
                }
                break;
            }
            if !announced {
                self.emit("waiting_for_imessage_recovery", Level::Info, &[]);
                announced = true;
            }
            // Recovery notifies on completion. As in watch_silence, also notice shutdown
            // within a second when the plugin never connects.
            guard = changed
                .wait_timeout(
                    guard,
                    if active {
                        Duration::from_secs(1)
                    } else {
                        remaining.min(Duration::from_secs(1))
                    },
                )
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        Ok(true)
    }

    /// The two counts [`Self::wait_idle`] waits on, `(queued, recovering)`, read without taking
    /// any lock, so a test can say why a wait timed out.
    #[doc(hidden)]
    pub fn idle_counts(&self) -> (usize, usize) {
        let recovering = self.inner.recovering.load(Ordering::SeqCst);
        (self.inner.queued.load(Ordering::SeqCst), recovering)
    }

    fn begin_recovery(&self) -> RecoveryGuard {
        self.inner.recovering.fetch_add(1, Ordering::SeqCst);
        RecoveryGuard {
            inner: Arc::clone(&self.inner),
            id: lock(&self.inner.returning).begin(),
        }
    }

    /// Each conversation the host is working in: its turn in progress, how many messages wait
    /// behind it, and whether guidance reaches it now. Oldest first; empty when idle.
    pub fn active_turns_snapshot(&self) -> Vec<ActiveTurn> {
        let mut turns: Vec<ActiveTurn> = lock(&self.inner.convs)
            .running
            .values()
            .map(|conv| conv.snapshot(self.now()))
            .collect();
        turns.sort_by(|a, b| {
            (a.started_ms, &a.transport, &a.conversation_id).cmp(&(
                b.started_ms,
                &b.transport,
                &b.conversation_id,
            ))
        });
        turns
    }

    /// Whether someone's turn is still getting ready to ask its model, `within_ms` of when the host
    /// took it up. Another agent's doesn't count, nor what this agent's own sessions hand a chat.
    pub fn someone_waits(&self, within_ms: u64) -> bool {
        let now = self.now();
        lock(&self.inner.convs).running.values().any(|conv| {
            let turn = &conv.turn;
            let getting_ready = match &turn.mailbox {
                Some(mailbox) => mailbox.token.getting_ready(),
                None => !turn.closed,
            };
            getting_ready
                && turn.transport != "a2a"
                && !relay::is_relay(&turn.opening.params.transport_meta)
                && !turn.opening.is_control()
                && now.saturating_sub(turn.started_ms) < within_ms
        })
    }

    /// Queues `message` as guidance for the turn running in a conversation: the turn sees it as
    /// the person's words before its next model step or consequential tool call, rather than
    /// after it ends. Guidance the turn never sees is reported as `steer_undelivered`, not run.
    /// A sense steers with a message by sending it: a plain-text follow-up from the person
    /// the turn answers steers it unless the sense marks it [`steer::QUEUE_MODE`].
    pub fn steer_active_turn(
        &self,
        transport: &str,
        conversation_id: &str,
        message: &str,
    ) -> Result<SteerReceipt, SteerError> {
        self.steer_active_note(transport, conversation_id, message, None, true)
    }

    /// [`Self::steer_active_turn`] for a note with an id. Unless it is `urgent`, the turn makes
    /// the calls it has decided on first.
    pub fn steer_active_note(
        &self,
        transport: &str,
        conversation_id: &str,
        message: &str,
        note_id: Option<&str>,
        urgent: bool,
    ) -> Result<SteerReceipt, SteerError> {
        self.steer_open(
            transport,
            conversation_id,
            message,
            (note_id, urgent),
            |_| true,
        )
    }

    /// [`Self::steer_active_note`] for a line about a message sent to the chat. A turn that runs
    /// for somebody another agent passes on an ask for isn't told: the message may be for someone
    /// else. The chat's history has it afterwards.
    pub fn steer_active_send(
        &self,
        transport: &str,
        conversation_id: &str,
        message: &str,
        note_id: Option<&str>,
    ) -> Result<SteerReceipt, SteerError> {
        self.steer_open(
            transport,
            conversation_id,
            message,
            (note_id, false),
            |turn| turn.asker.is_none(),
        )
    }

    /// Steers the turn running in the chat with a note, when `may` allows what opened it.
    fn steer_open(
        &self,
        transport: &str,
        conversation_id: &str,
        message: &str,
        (note_id, urgent): (Option<&str>, bool),
        may: impl Fn(&Turn) -> bool,
    ) -> Result<SteerReceipt, SteerError> {
        if message.trim().is_empty() {
            return Err(SteerError::Blank);
        }
        let ck = conv_key(transport, conversation_id);
        let (session_id, added) = {
            let mut convs = lock(&self.inner.convs);
            convs.running.get_mut(&ck).and_then(|conv| {
                let turn = &mut conv.turn;
                may(turn).then_some(())?;
                if let Some(mailbox) = turn.open_mailbox() {
                    let added = mailbox.token.steer_note(message, note_id, urgent);
                    if added {
                        mailbox.steers.push(Err(NoJob::Host));
                    }
                    return Some((turn.session_id.clone(), added));
                }
                // What it read of the chat to get ready may not have this yet.
                turn.early.as_ref()?;
                let note_id = note_id.map(str::to_owned);
                turn.passed.push((message.to_owned(), note_id, urgent));
                Some((turn.session_id.clone(), true))
            })
        }
        .ok_or(SteerError::NotSteerable(ck))?;
        if added {
            self.emit(
                "turn_steered",
                Level::Info,
                &[
                    ("transport", json!(transport)),
                    ("source", json!("host")),
                    ("count", json!(1)),
                ],
            );
        }
        Ok(SteerReceipt { session_id })
    }

    /// Whether [`Self::relay`] has handed over the message with this `key`.
    pub fn was_handed(&self, sense_id: &str, key: &str) -> ouro_arc::Result<bool> {
        let key = self.handed_key(sense_id, key);
        Ok(self.inner.store.turn_attempt(&key)?.is_some())
    }

    /// The journal key of the message with this `key` once [`Self::relay`] has handed it over.
    pub fn handed_key(&self, sense_id: &str, key: &str) -> String {
        relay::turn_key(sense_id, &self.unprompted_transport(sense_id), key)
    }

    /// The hand-off's worker still owns the send and will record either its receipt or
    /// uncertainty. Recovery must not race it to send the same words on a new connection.
    fn handing_off(&self, sense_id: &str, params: &OutboundParams) -> bool {
        let key = relay::turn_key(sense_id, &params.transport, &params.idempotency_key);
        lock(&self.inner.active_keys).contains(&key)
    }

    /// Whether a hand-off still tries to send `params`, now or once it comes up again.
    fn hand_off_is_open(&self, sense_id: &str, params: &OutboundParams) -> bool {
        let key = relay::turn_key(sense_id, &params.transport, &params.idempotency_key);
        let turn = self.inner.store.turn_attempt(&key).ok().flatten();
        turn.is_some_and(|t| matches!(t.status, TurnStatus::Pending | TurnStatus::Running))
    }

    /// Whose chat `session` is: who its running turn answers, or who last wrote in it, with the
    /// sense they wrote through and [`relay::asked`]. For a session that is no chat, the last to
    /// write in the chat `named` by its sense and conversation. `None` when nobody has, when they
    /// are trusted less than `at` and so may not hear what is trusted at that, and for a call or an
    /// editor, where a message can't wait.
    pub fn asked_by(
        &self,
        session: &str,
        named: Option<(&str, &str)>,
        at: Trust,
    ) -> Option<(String, InboundParams)> {
        let running = || {
            let convs = lock(&self.inner.convs);
            let turn = &convs
                .running
                .values()
                .find(|c| c.turn.session_id == session)?
                .turn;
            Some((turn.sense_id.clone(), turn.opening.params.clone()))
        };
        let wrote = || {
            // A side turn speaks in the chat it runs beside.
            let beside = session.strip_suffix(ouro_core::waiting::BESIDE);
            let (transport, chat) = beside.unwrap_or(session).split_once(':')?;
            let in_thread = || {
                let (chat, thread) = chat.rsplit_once('#')?;
                self.last_written(transport, chat, Some(thread))
            };
            self.last_written(transport, chat, None).or_else(in_thread)
        };
        let there = || {
            let (sense, chat) = named?;
            let person = self.last_in(sense, chat)?;
            Some((sense.to_string(), person))
        };
        let (sense, params) = running().or_else(wrote).or_else(there)?;
        self.may_hear(&sense, &params, at)
            .then(|| (sense, relay::asked(&params)))
    }

    /// Whether what is trusted at `at` can wait in a chat of `sense` for `person` to be told.
    fn may_hear(&self, sense: &str, person: &InboundParams, at: Trust) -> bool {
        !["voice", "ahp", "cli", "mcp"].contains(&sense) && self.knows(sense, person, at)
    }

    /// Whether `person`, writing in a chat of `sense`, is trusted at `at` or above.
    fn knows(&self, sense: &str, person: &InboundParams, at: Trust) -> bool {
        let Some(binding) = self.inner.config.binding(sense) else {
            return false;
        };
        let vouched = || self.sense_vouches(sense, person).unwrap_or(false);
        identity::bind_inbound(binding, &self.inner.friends, person, vouched)
            .is_ok_and(|bound| bound.effective >= at)
    }

    /// Whether `sense` is set up here, connected or not.
    pub fn has_sense(&self, sense: &str) -> bool {
        self.inner.config.binding(sense).is_some()
    }

    fn last_in(&self, sense: &str, chat: &str) -> Option<InboundParams> {
        let transport = self.unprompted_transport(sense);
        self.chat_person(&transport, &self.address_now(&transport, chat))
    }

    /// Who to tell in a chat of `sense`, when the agent knows them, as [`relay::asked`] has them:
    /// the last to write there, or whoever the chat is named after when nobody has. A call or a
    /// terminal hears only while its turn runs.
    pub fn person_in(&self, sense: &str, chat: &str) -> Option<InboundParams> {
        let transport = self.unprompted_transport(sense);
        let chat = self.address_now(&transport, chat);
        let named = || {
            let sender = chat.rsplit(";-;").next()?;
            self.inner.friends.lookup(&transport, sender)?;
            Some(InboundParams {
                idempotency_key: String::new(),
                transport: transport.clone(),
                conversation_id: chat.clone(),
                thread_id: None,
                sender_external_id: sender.into(),
                sent_at: 0,
                content_blocks: Vec::new(),
                attachments: Vec::new(),
                transport_meta: json!({}),
            })
        };
        let person = self.chat_person(&transport, &chat).or_else(named)?;
        let ck = conv_key(&transport, &chat);
        let running = lock(&self.inner.convs).running.contains_key(&ck);
        let hears = self.may_hear(sense, &person, Trust::Acquaintance)
            || running && self.knows(sense, &person, Trust::Acquaintance);
        hears.then(|| relay::asked(&person))
    }

    fn who_has(&self, number: &str) -> Vec<FriendRecord> {
        let calls =
            |id: &friends::ExternalId| friends::CALLER.iter().any(|t| id.matches(t, number, None));
        let mut have_it = self.inner.friends.records();
        have_it.retain(|f| f.external_ids.iter().any(calls));
        have_it
    }

    /// What a call to `number` for `named` has to allow for, when several people have that number.
    pub fn shared_line(&self, number: &str, named: Option<&str>) -> Option<String> {
        let have_it = self.who_has(number);
        let [first @ .., last] = &have_it[..] else {
            return None;
        };
        let first: Vec<_> = first.iter().map(|f| f.name.as_str()).collect();
        let meant = named.and_then(|who| have_it.iter().find(|f| is_called(f, who)));
        let whose = meant.map_or(String::new(), |f| {
            format!(", and this call is for {}", f.name)
        });
        (!first.is_empty()).then(|| {
            format!(
                "{} and {} share this number{whose}. Any of them may pick up and hear the first \
                 words, so find out who it is before you say anything private.",
                first.join(", "),
                last.name
            )
        })
    }

    /// The one-to-one chat that whoever has the phone `number` wrote in last, when `session` isn't
    /// one of theirs. `None` for somebody with no such chat. A number several people have doesn't say
    /// whose chat may hear what the call is about, so `named` has to: a friend's name or id.
    pub fn chat_of(
        &self,
        number: &str,
        named: Option<&str>,
        session: &str,
    ) -> Result<Option<(String, InboundParams)>, String> {
        let have_it = self.who_has(number);
        let meant: Vec<_> = match named {
            Some(who) => have_it.iter().filter(|f| is_called(f, who)).collect(),
            None => have_it.iter().collect(),
        };
        let friend = match meant[..] {
            [friend] => friend,
            _ if have_it.is_empty() => return Ok(None),
            _ => {
                let all = have_it.iter().map(|f| format!("{} (`{}`)", f.name, f.id));
                return Err(format!(
                    "Nobody was rung: who this is for doesn't match one person who has {number}. It's \
                     saved for {}. Any of them may pick up and hear your first words, so keep \
                     anything private out of them. Make the call again with the person it's for in \
                     `for`.",
                    all.collect::<Vec<_>>().join(", ")
                ));
            }
        };
        let chats = self.inner.config.senses.iter().filter_map(|binding| {
            let sense = &binding.sense_id;
            let transport = self.unprompted_transport(sense);
            let (_, chat) = self.chat_with(sense, &transport, &friend.id)?;
            let person = self.last_in(sense, &chat)?;
            (self.may_hear(sense, &person, Trust::Stranger))
                .then(|| (sense.clone(), relay::asked(&person)))
        });
        let chats: Vec<_> = chats.collect();
        // A side turn, or a thread's, is in the chat it belongs to.
        let theirs = |(_, p): &(String, InboundParams)| {
            session
                .strip_prefix(&format!("{}:{}", p.transport, p.conversation_id))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('#'))
        };
        if chats.iter().any(theirs) {
            return Ok(None);
        }
        Ok(chats.into_iter().max_by_key(|(_, person)| person.sent_at))
    }

    /// The call to `number` that was put in the chat whose turn has the mailbox `token`, once that
    /// turn has read it, and its key. With no `number`, any such call.
    pub fn call_put_to(
        &self,
        token: &CancelToken,
        number: Option<&str>,
    ) -> Option<(String, Value)> {
        let asks = |job: &Job| {
            let call = job.rings()?;
            let to = call["to"].as_str()?;
            number
                .is_none_or(|n| friends::same_address(n, to))
                .then(|| (ouro_arc::answers(&job.key).to_owned(), call.clone()))
        };
        lock(&self.inner.convs)
            .running
            .values_mut()
            .find_map(|conv| {
                let mailbox = conv.turn.mailbox.as_ref()?;
                if !mailbox.token.shares_mailbox(token) {
                    return None;
                }
                asks(&conv.turn.opening).or_else(|| conv.turn.read().find_map(|job| asks(job)))
            })
    }

    /// The sense and chat that [`Self::put_in_chat`] already put something in under `key`.
    pub fn put_before(&self, key: &str) -> ouro_arc::Result<Option<(String, String)>> {
        const ROW: &str = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        for sense in self.inner.config.senses.iter().map(|b| &b.sense_id) {
            let row = format!("{sense}:{}:{key}", self.unprompted_transport(sense));
            if let Some(put) = self.inner.store.find_payload(ROW, &[&row])? {
                let chat = put["params"]["conversation_id"]
                    .as_str()
                    .unwrap_or_default();
                return Ok(Some((sense.clone(), chat.to_string())));
            }
        }
        Ok(None)
    }

    /// Puts what another of the agent's sessions has for a chat into it, as a message to whoever
    /// `asked` there and where they asked. It is journaled, joins the turn running there or gets
    /// one of its own, waits for its sense and is owed like anything a person writes; only that
    /// turn decides what to say. `from` is the session it comes from and its trust, and `about` the
    /// job it is of. The same `key` again brings nothing new. Returns the key its turn is
    /// journaled by, so the caller can follow it.
    pub fn put_in_chat(
        &self,
        sense_id: &str,
        asked: &InboundParams,
        from: (&str, Trust),
        about: Option<relay::About>,
        key: &str,
        text: &str,
    ) -> Result<String, String> {
        self.put(sense_id, asked, from, key, text, json!({"about": about}))
    }

    /// [`Self::put_in_chat`] for `call`, the number `to` of the person there and its `purpose`. Its
    /// turn may make that one call whatever they are trusted ([`Self::call_put_to`]), and runs
    /// though its sense is away, since it can ring without it. `Err(why)` inside says that a pause
    /// holds it.
    pub fn put_call_in_chat(
        &self,
        sense_id: &str,
        asked: &InboundParams,
        from: (&str, Trust),
        key: &str,
        text: &str,
        call: Value,
    ) -> Result<Result<(), String>, String> {
        self.put(sense_id, asked, from, key, text, json!({"rings": call}))?;
        Ok(self.check_unprompted(sense_id))
    }

    fn put(
        &self,
        sense_id: &str,
        asked: &InboundParams,
        (from, trust): (&str, Trust),
        key: &str,
        text: &str,
        mut meta: Value,
    ) -> Result<String, String> {
        if !self.has_sense(sense_id) {
            return Err(format!("no sense `{sense_id}` is set up here"));
        }
        let mut params = relay::asked(asked);
        params.idempotency_key = key.into();
        params.conversation_id = self.address_now(&params.transport, &params.conversation_id);
        params.sent_at = self.now();
        (meta["from"], meta["trust"]) = (json!(from), json!(trust.as_str()));
        params.transport_meta[relay::RELAY_META] = meta;
        params.content_blocks = vec![ContentBlock::Text {
            text: relay::brought(from, text),
        }];
        let key = inbound_key(sense_id, &params);
        let payload = json!({
            "sense_id": sense_id,
            "key": key,
            "params": params,
            "bound_approval": Option::<InboundApprovalBinding>::None,
        });
        let event = InboundEvent {
            transport: &params.transport,
            idempotency_key: &key,
            payload: &payload,
        };
        let recorded = self.inner.store.record_inbound(&event, self.now());
        let fresh = matches!(
            recorded.map_err(|e| e.to_string())?,
            InboundOutcome::Fresh { .. }
        );
        if fresh && !self.held_by_pause(&key, sense_id) {
            self.start(self.news(sense_id, key.clone(), params));
        }
        Ok(key)
    }

    fn news(&self, sense_id: &str, key: String, params: InboundParams) -> Job {
        Job {
            sense_id: sense_id.to_string(),
            key,
            steer: self.steer_guidance(sense_id, &params),
            handoff_submission: None,
            waited: None,
            marked: false,
            saved: false,
            told: false,
            files: unread_files(&params),
            burst: None,
            at: Instant::now(),
            params,
            bound_approval: IngressApprovalContext::NoneOpen,
            ask: None,
            came_from: None,
            left: None,
            ask_again: false,
            unknown: false,
            overheard: None,
        }
    }

    /// Whether the turn in `ck` that `p` opened, and all that joined it, is group talk that wasn't
    /// for the agent. Once it has written something before a tool call, they wait for the rest.
    fn only_overheard(&self, ck: &str, key: &str, p: &InboundParams) -> bool {
        let joined: Vec<_> = (lock(&self.inner.convs).running.get(ck))
            .map(|c| c.turn.absorbed.iter().map(|j| j.params.clone()).collect())
            .unwrap_or_default();
        identity::is_group(&p.transport, &p.transport_meta)
            && !std::iter::once(p).chain(&joined).any(|p| self.is_for_me(p))
            && !self.wrote_before_a_tool(key)
    }

    /// Whether any try at the turn `key`, or the turn its message is read again alone after, sent
    /// words that it wrote before calling a tool.
    fn wrote_before_a_tool(&self, key: &str) -> bool {
        [Some(key), key.strip_suffix(ALONE)]
            .into_iter()
            .flatten()
            .any(|key| !self.shown_before_a_tool(key).is_empty())
    }

    /// What the tries at the turn `key` wrote before calling a tool, oldest first. A chat that
    /// streams got each as a message of its own.
    fn shown_before_a_tool(&self, key: &str) -> Vec<Wrote> {
        const SENT: &str = "SELECT json_group_array(json_array(text, arrived)) FROM (\
             SELECT json_extract(p.payload, '$.text') AS text, j.receipt IS NOT NULL AS arrived \
             FROM side_effect_payloads p \
             LEFT JOIN side_effect_journal j ON j.idempotency_key = p.idempotency_key \
             WHERE p.idempotency_key > ?1 AND p.idempotency_key < ?2 \
             AND json_extract(p.payload, '$.kind') = 'stream_final' \
             AND json_extract(p.payload, '$.text') <> '' ORDER BY p.rowid)";
        let (from, to) = (format!("notice:{key}:"), format!("notice:{key};"));
        let sent = self.recall_payload(SENT, &[&from, &to]);
        let sent: Vec<(String, u8)> = sent
            .and_then(|sent| serde_json::from_value(sent).ok())
            .unwrap_or_default();
        let wrote = |(text, arrived)| Wrote {
            by: key.to_string(),
            text,
            confirmed: arrived == 1,
        };
        sent.into_iter().map(wrote).collect()
    }

    /// Journals the one more turn that lets the agent tell a chat, in its own words, that a model
    /// refused the turn of `ctx`. It brings the facts and what the chat had got from that turn by
    /// then, which the agent needs to judge whether anything is still open. It brings none of the
    /// request that was refused.
    fn tell_refused(
        &self,
        ctx: &Ctx<'_>,
        why: &ouro_core::Refusal,
        already_sent: bool,
        unfinished: bool,
        again: &[Job],
        ck: &str,
    ) -> Result<Job, String> {
        let job = ctx.job;
        let redactor = &self.inner.config.redactor;
        let said = why.asked().map(|said| redactor.redact(said));
        // Words it wrote before an approval, or before its message was read again alone, are kept
        // under the key that the turn had then.
        let mut keys: Vec<&str> = (ctx.origin.key.strip_suffix(ALONE).into_iter())
            .chain([ctx.origin.key.as_str(), job.key.as_str()])
            .collect();
        keys.dedup();
        let shown = keys.into_iter().flat_map(|k| self.shown_before_a_tool(k));
        let mut wrote: Vec<Wrote> = shown.collect();
        let told = match already_sent {
            true => self.written(ctx),
            false => Vec::new(),
        };
        let mixed = !wrote.is_empty() && !told.is_empty();
        wrote.extend(told);
        for one in &mut wrote {
            one.text = redactor.redact(&one.text);
        }
        let sent = already_sent || !wrote.is_empty();
        let later = self.on_conv(ck, |conv| conv.turn.after_its_last_word(again));
        let later = later.filter(|_| sent).unwrap_or_default();
        let got = relay::Got {
            wrote,
            mixed,
            unfinished,
            later,
        };
        let relay = &job.params.transport_meta[relay::RELAY_META];
        let about = relay::About::kept(&job.params.transport_meta);
        let news = job.is_news() && !job.is_look();
        let on = match (job.is_look(), news) {
            (true, _) => relay::On::Look,
            (_, true) => relay::On::News {
                from: relay["from"].as_str().unwrap_or_default(),
                about,
            },
            (_, false) => relay::On::Message(job.params.sent_at),
        };
        let asked = !news && !owed::is_owed_replay(&job.key);
        let mut params = relay::asked(&job.params);
        params.idempotency_key = job.params.idempotency_key.clone() + TELLS;
        params.sent_at = self.now();
        params.transport_meta[relay::RELAY_META] = json!({
            "from": ctx.session_id,
            "trust": ctx.sender.effective.as_str(),
            "about": about,
            "refused": {"said": said, "asked": asked, "news": news, "sent": sent,
                "later": later > 0},
        });
        params.content_blocks = vec![ContentBlock::Text {
            text: relay::refused(why, said.as_deref(), &on, sent.then_some(&got)),
        }];
        self.journal_own(&job.sense_id, params)
    }

    /// Journals what the harness itself has for a chat's next turn.
    fn journal_own(&self, sense_id: &str, params: InboundParams) -> Result<Job, String> {
        let key = inbound_key(sense_id, &params);
        let payload = json!({
            "sense_id": sense_id,
            "key": key,
            "params": params,
            "bound_approval": Option::<InboundApprovalBinding>::None,
        });
        let event = InboundEvent {
            transport: &params.transport,
            idempotency_key: &key,
            payload: &payload,
        };
        let recorded = self.inner.store.record_inbound(&event, self.now());
        recorded.map_err(|e| e.to_string())?;
        Ok(self.news(sense_id, key, params))
    }

    fn puts_a_call(&self, key: &str) -> bool {
        const ROW: &str = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let row = self.inner.store.find_payload(ROW, &[key]);
        row.is_ok_and(|row| {
            row.is_some_and(|put| {
                put["params"]["transport_meta"][relay::RELAY_META]["rings"].is_object()
            })
        })
    }

    /// Hands a message to the turn running in a chat instead of sending it past that turn (see
    /// [`relay`]). The session it comes from is trusted at `trust`. With no turn there, or from
    /// the chat's own session, answers [`Relayed::NoRunningTurn`] having
    /// journaled nothing, and the caller sends it. An authorized session also sends directly
    /// when the turn is already still or the person has waited for a word. Refused while
    /// outbound messaging is paused.
    pub fn relay(
        &self,
        sense_id: &str,
        conversation_id: &str,
        handed: &Handed<'_>,
        trust: Trust,
    ) -> Result<Relayed, String> {
        let unread = |e| format!("could not read the hand-off journal: {e}");
        let handed_before = self.was_handed(sense_id, handed.key).map_err(unread)?;
        self.check_unprompted(sense_id).map_err(|why| {
            if handed_before {
                why
            } else {
                self.refused_before_attempt(handed.key, &why)
            }
        })?;
        if handed_before {
            return Ok(Relayed::AlreadyHanded);
        }
        let transport = self.unprompted_transport(sense_id);
        let conversation_id = &self.address_now(&transport, conversation_id);
        let ck = conv_key(&transport, conversation_id);
        let key = relay::turn_key(sense_id, &transport, handed.key);
        let store = &self.inner.store;
        // Sent before a turn started here: the caller's send says so.
        if store.get_side_effect(handed.key).map_err(unread)?.is_some()
            || !lock(&self.inner.convs).has(&ck)
        {
            return Ok(Relayed::NoRunningTurn);
        }
        let (Some(binding), Some(mut person)) = (
            self.inner.config.binding(sense_id),
            self.chat_person(&transport, conversation_id),
        ) else {
            return Ok(Relayed::NoRunningTurn);
        };
        // The turn it may join passes on nobody's ask (see below), though the newest message may.
        if let Some(meta) = person.transport_meta.as_object_mut() {
            meta.remove("asked_by");
        }
        let vouched = || self.sense_vouches(sense_id, &person).unwrap_or(false);
        let friends = &self.inner.friends;
        let Ok(bound) = identity::bind_inbound(binding, friends, &person, vouched) else {
            return Ok(Relayed::NoRunningTurn);
        };
        // A running turn has the person's trust, so only a sender trusted as much speaks into it.
        let mode = if trust < bound.effective {
            steer::QUEUE_MODE
        } else {
            steer::STEER_MODE
        };
        let mut transport_meta = place_of(&person);
        transport_meta[relay::RELAY_META] = handed.meta(trust);
        transport_meta["mode"] = json!(mode);
        let params = InboundParams {
            idempotency_key: handed.journal_key(),
            transport: transport.clone(),
            conversation_id: conversation_id.to_string(),
            thread_id: None,
            sender_external_id: person.sender_external_id,
            sent_at: self.now(),
            content_blocks: vec![ContentBlock::Text {
                text: handed.framed(),
            }],
            attachments: Vec::new(),
            transport_meta,
        };
        let payload = json!({
            "sense_id": sense_id,
            "key": key,
            "params": params,
            "bound_approval": Option::<InboundApprovalBinding>::None,
        });
        let reminder = if handed.from.starts_with("scheduled:")
            && handed.from.ends_with(" on another machine")
        {
            // The requesting copy knows the occurrence. This one knows the exact send.
            Some(format!("forwarded:{}", handed.key))
        } else if let Some(id) = handed.from.strip_prefix("scheduled:") {
            let source = store.get_scheduled_task(id).map_err(unread)?;
            source.and_then(|rec| {
                let task = rec.body;
                let target = task.target_conversation_id.as_deref()?.trim();
                let due = task.next_run_ms?;
                (task.one_shot
                    && task.status == "running"
                    && task.target_sense.as_deref()?.trim() == sense_id
                    && self.address_now(&transport, target) == *conversation_id)
                    .then(|| format!("{}:{due}", handed.from))
            })
        } else {
            None
        };
        let job = Job {
            sense_id: sense_id.to_string(),
            key: key.clone(),
            steer: self.steer_guidance(sense_id, &params),
            handoff_submission: None,
            waited: None,
            marked: false,
            saved: false,
            told: false,
            files: unread_files(&params),
            burst: None,
            at: Instant::now(),
            params,
            bound_approval: IngressApprovalContext::NoneOpen,
            ask: None,
            came_from: None,
            left: None,
            ask_again: false,
            unknown: false,
            overheard: None,
        };
        // While another copy may be answering there, only the turn itself asks before it writes.
        let opening = self.on_conv(&ck, |conv| conv.turn.opening.clone());
        let elsewhere = opening.is_some_and(|job| !self.may_show(&job));
        // The turn can't end between this look and the hand-off: ending takes the same lock.
        let mut convs = lock(&self.inner.convs);
        let Conversations {
            running, waiting, ..
        } = &mut *convs;
        // With every slot taken, a chat waits with no turn to hand to.
        let no_turn = !running.contains_key(&ck);
        let Some(conv) = running
            .get_mut(&ck)
            .or_else(|| waiting.get_mut(&ck))
            .filter(|conv| handed.from != ck && handed.from != conv.turn.session_id)
            .filter(|conv| conv.turn.asker.is_none())
        else {
            return Ok(Relayed::NoRunningTurn);
        };
        // While her chat only waits, news that names no question may not be about what she asked.
        if trust >= bound.effective && (!no_turn || handed.in_reply_to.is_some()) {
            let opening = conv.turn.opening.clone();
            let mut candidates = vec![opening.clone()];
            candidates.extend(
                conv.turn
                    .read()
                    .filter(|job| !job.is_handed())
                    .map(|job| job.clone()),
            );
            candidates.extend(
                conv.turn
                    .mailbox
                    .iter()
                    .flat_map(|mailbox| mailbox.steers.iter().flatten())
                    .filter(|job| !job.is_handed())
                    .cloned(),
            );
            candidates.extend(conv.queue.iter().filter(|job| !job.is_handed()).cloned());
            candidates.retain(|candidate| {
                candidate.params.sender_external_id == job.params.sender_external_id
                    && identity::same_asker(&candidate.params, &job.params)
            });
            let question = if let Some(id) = handed.in_reply_to {
                candidates
                    .iter()
                    .rev()
                    .find(|job| matches_reply(job, id))
                    .cloned()
            } else if candidates.len() < 2 {
                // In a group, the turn can be on someone else's question than the last writer's.
                candidates.pop()
            } else {
                let keys = candidates
                    .iter()
                    .map(|job| job.key.clone())
                    .collect::<Vec<_>>();
                let latest = self.newest_question(&keys)?;
                Some(
                    candidates
                        .iter()
                        .rev()
                        .find(|job| side::question(ouro_arc::answers(&job.key)) == latest)
                        .cloned()
                        .ok_or("the selected relay question is missing")?,
                )
            };
            let still = conv
                .turn
                .mailbox
                .as_ref()
                .is_some_and(|mailbox| mailbox.token.still() >= side::ANSWER_AFTER);
            let waiting = question
                .as_ref()
                .and_then(|question| conv.unheard.waiting_since(&question.key, self.now()));
            let unanswered = match waiting {
                _ if no_turn => question.is_some(),
                Some(came) => self
                    .reached_chat(
                        &transport,
                        conversation_id,
                        question
                            .as_ref()
                            .and_then(|question| question.params.thread_id.as_deref()),
                        came,
                    )?
                    .is_none(),
                None => false,
            };
            if (still || unanswered) && !elsewhere {
                let mut send = DirectAnswer::new(
                    &ck,
                    &conv.turn.key,
                    question.as_ref().unwrap_or(&opening),
                    handed,
                    true,
                );
                if question.is_none() {
                    send.question = None;
                    send.message_id = handed.in_reply_to.unwrap_or_default().to_string();
                    send.thread_id = None;
                }
                send.stream = conv.stream.clone();
                lock(&self.inner.direct_answers).push(send);
                return Ok(Relayed::NoRunningTurn);
            }
        }
        if no_turn {
            return Ok(Relayed::NoRunningTurn);
        }
        if !lock(&self.inner.active_keys).insert(key.clone()) {
            return Ok(Relayed::AlreadyHanded);
        }
        let event = InboundEvent {
            transport: &transport,
            idempotency_key: &key,
            payload: &payload,
        };
        let recorded = store.record_inbound_for_reminder(
            &event,
            self.now(),
            reminder.as_deref().map(|run| (run, handed.key)),
        );
        if !matches!(recorded, Ok(InboundOutcome::Fresh { .. })) {
            lock(&self.inner.active_keys).remove(&key);
            return recorded
                .map(|_| Relayed::AlreadyHanded)
                .map_err(|e| format!("could not journal the hand-off: {e}"));
        }
        self.inner.queued.fetch_add(1, Ordering::SeqCst);
        let joined = conv.admit(job, &ck);
        drop(convs);
        self.emit_steered(&transport, joined);
        self.emit(
            "relay_handed",
            Level::Info,
            &[("sense_id", json!(sense_id)), ("joined", json!(joined > 0))],
        );
        Ok(Relayed::Handed)
    }

    /// Notes that the turn running in the chat `ck` (`transport:conversation`) just wrote there
    /// with `send_message`: it has had its say on what it had been handed by then.
    pub fn turn_wrote(&self, ck: &str) {
        if let Some(conv) = lock(&self.inner.convs).running.get_mut(ck) {
            self.had_its_say(conv);
            conv.turn.written_through = conv.turn.absorbed.len();
        }
    }

    /// Notes that words the turn in `ck` wrote before a tool call went out as a message. That is
    /// its say on what it had been handed by then too, but no answer to what the person asked.
    fn turn_spoke(&self, ck: &str) {
        if let Some(conv) = lock(&self.inner.convs).running.get_mut(ck) {
            self.had_its_say(conv);
            conv.turn.spoken_through = conv.turn.absorbed.len();
        }
    }

    /// Takes what the open turn has read out of its mailbox, and joins to it what it was handed.
    fn had_its_say(&self, conv: &mut Conv) {
        let Some(mailbox) = conv.turn.mailbox.as_mut() else {
            return;
        };
        let read = (mailbox.steers.len()).saturating_sub(mailbox.token.steering_len());
        for job in mailbox.steers.drain(..read).flatten() {
            if job.is_handed() {
                self.reads(&conv.turn.key, &job.key);
            }
            conv.turn.absorbed.push(job);
        }
    }

    /// The key of the turn that asked for the approval `turn_key` answers.
    pub fn answered_for(&self, turn_key: &str) -> Option<String> {
        let Ok(Some(Decided::Approval(approved))) = self.decisions().decided(turn_key) else {
            return None;
        };
        approved.origin.map(|asked| asked.key)
    }

    /// A resumed session can be answering a card from another thread. Its mailbox,
    /// not the session name or the original request, identifies the answer in flight.
    pub fn mailbox_turn(&self, token: &CancelToken) -> Option<String> {
        lock(&self.inner.convs).running.values().find_map(|conv| {
            let mailbox = conv.turn.mailbox.as_ref()?;
            mailbox
                .token
                .shares_mailbox(token)
                .then(|| conv.turn.key.clone())
        })
    }

    /// Notes that the turn answering `turn_key` saved its steps, with every message it had taken
    /// in by then: after a restart it goes on from them, and isn't given those messages again.
    pub fn turn_saved(&self, turn_key: &str) {
        let read = self.on_turn(turn_key, |turn| {
            let cut = turn.cut.clone();
            let new = (turn.read()).filter(|job| !job.saved && !job.is_handed());
            let new = new.filter(|job| !cut.contains(&job.key)).map(|job| {
                job.saved = true;
                job.key.clone()
            });
            new.collect::<Vec<String>>()
        });
        for key in read.into_iter().flatten() {
            self.reads(turn_key, &key);
        }
        self.on_turn(turn_key, Turn::tell_read);
    }

    /// The messages the turn answering `turn_key` opened with, and then each one it reads while
    /// it runs, once its steps are saved, until [`Host::all_said`]. `None` when no such turn runs
    /// here. Words another of the agent's sessions handed over are no message of theirs.
    pub fn said(&self, turn_key: &str) -> Option<(Vec<Opened>, Receiver<Told>)> {
        let (opening, read, started_ms, told) = {
            let mut convs = lock(&self.inner.convs);
            let mut convs = convs.running.values_mut();
            let Conv { turn, queue, .. } = convs.find(|conv| conv.turn.key == turn_key)?;
            let (tell, told) = std::sync::mpsc::channel();
            turn.tell = Some(tell);
            // A turn that gets ready early opens with these, though they wait in the queue.
            let with = turn.early.as_ref().map(|early| early.with.clone());
            let with = with.unwrap_or_default();
            let with = (queue.iter_mut()).filter(|job| with.contains(&job.key));
            let read = (turn.read().chain(with)).filter(|job| !job.told);
            let read = read.filter_map(|job| {
                job.told = true;
                Some((job.key.clone(), job.said()?))
            });
            let read: Vec<_> = read.collect();
            (turn.opening.said(), read, turn.started_ms, told)
        };
        let opening = opening.map(|said| Opened {
            said,
            read_ms: None,
        });
        let read = read.into_iter().map(|(key, said)| {
            let joined = self.inner.store.joined_at(turn_key, &key).ok().flatten();
            Opened {
                said,
                read_ms: joined.filter(|at| *at < started_ms),
            }
        });
        Some((opening.into_iter().chain(read).collect(), told))
    }

    /// Gives [`Host::said`]'s listener the messages the turn wrote to the chat it answers.
    /// What comes back closes once they are told. `None` when nobody listens.
    pub fn tell_wrote(
        &self,
        turn_key: &str,
        messages: Vec<Said>,
        earlier: bool,
    ) -> Option<Receiver<()>> {
        let tell = self.on_turn(turn_key, |turn| turn.tell.clone())??;
        let (done, told) = std::sync::mpsc::channel();
        for said in messages {
            let done = done.clone();
            let _ = tell.send(Told::Wrote {
                said,
                earlier,
                done,
            });
        }
        Some(told)
    }

    /// Gives [`Host::said`]'s listener what the turn has read since its last save, and ends it.
    pub fn all_said(&self, turn_key: &str) {
        self.on_turn(turn_key, |turn| {
            turn.tell_read();
            turn.tell = None;
        });
    }

    fn on_turn<T>(&self, turn_key: &str, f: impl FnOnce(&mut Turn) -> T) -> Option<T> {
        let mut convs = lock(&self.inner.convs);
        let mut turns = convs.running.values_mut().map(|conv| &mut conv.turn);
        turns.find(|turn| turn.key == turn_key).map(f)
    }

    /// Settles a handed message once its chat's turn is over. If its words went out since it was
    /// handed over, it is said. If the turn wrote something else after reading it, the agent is
    /// woken to judge: it may have been left out for a reason, or be there in other words.
    /// Otherwise it goes out here, as written and once; if that may not have arrived, the agent is
    /// woken about it too.
    fn send_handed(&self, ctx: &Ctx<'_>, handed: &Handed<'_>) -> bool {
        let (job, store) = (ctx.job, &self.inner.store);
        let conversation_id = &job.params.conversation_id;
        let sent = |which: &str| {
            let (since, all) = (job.params.sent_at, DEFAULT_QUERY_MAX_ROWS);
            self.recent_sends(which, &job.params, None, since, all)
        };
        let says = |sends: &[(u64, String)]| sends.iter().any(|(_, t)| handed.is_said_in(t));
        // The turn that wrote something after reading it.
        let turn = store.joined_turn(&job.key).ok().flatten();
        let landed = sent(LANDED);
        // Whoever hadn't read it can't have meant to say it, so only the same message counts,
        // answering the same one. A lost send is matched on its words all the same: that can't
        // settle it as said, only keep the host from sending a second copy.
        let (said, submitted) = match turn {
            Some(_) => {
                let said = says(&landed);
                let submitted = said
                    && job.params.transport == "a2a"
                    && handed.from.starts_with("scheduled:")
                    && !says(&sent(LANDED_WITHOUT_RELAY));
                (said, submitted)
            }
            None => match self.sent_since(
                &format!(
                    "(SELECT received_at_ms FROM inbound_journal WHERE idempotency_key = {})",
                    sql_text(&job.key)
                ),
                &job.params.transport,
                conversation_id,
                handed.in_reply_to,
                handed.text,
                handed.key,
                None,
            ) {
                Some((id, _)) => (
                    true,
                    job.params.transport == "a2a"
                        && matches!(
                            A2aSubmission::from_receipt(&id),
                            Some((A2aSubmission::Relay, _))
                        ),
                ),
                None => (false, false),
            },
        };
        let elsewhere = match self.inner.copies.get() {
            Some(copies) if !said => copies.line(&job.key, job.params.sent_at),
            _ => Say::Act,
        };
        if elsewhere == Say::Done {
            self.emit(
                "answered_by_another_copy",
                Level::Info,
                &[("key", json!(job.key))],
            );
        }
        if said || elsewhere == Say::Done {
            let given = match self.inner.copies.get() {
                Some(copies) if !said => copies.given(&job.key),
                _ => Say::Done,
            };
            if !self.confirm_reminder_as(job, given, submitted) {
                let _ = store.defer_waiting_turn(&job.key, ctx.attempt);
                self.book_replay(job, ctx.attempt);
                return false;
            }
            return true;
        }
        let tries_again = |turn: &String| {
            let attempt = store.turn_attempt(turn).ok().flatten();
            attempt.is_some_and(|turn| turn.status == TurnStatus::Pending)
                || self.writes_again(&job.params, turn)
        };
        // A send still being tried may land with the words in it, and a failed turn goes on from
        // steps that still ask it to say them. So may the next try at a message whose reply was
        // refused. Judge once that is over, however long it takes.
        if elsewhere == Say::Wait
            || says(&sent("j.status = 'attempted'"))
            || turn.as_ref().is_some_and(tries_again)
        {
            let _ = store.defer_waiting_turn(&job.key, ctx.attempt);
            self.book_replay(job, ctx.attempt);
            return false;
        }
        // The retry's private notice owns the outcome of this exact send, including one the
        // reading turn sent itself. A second omission wake would give conflicting resend advice.
        if job.params.transport == "a2a" {
            let reader = match turn.as_deref() {
                Some(turn) => format!("i.idempotency_key = {}", sql_text(turn)),
                // Unsaved reads have no join. As for delivered words above, a send in this
                // chat since the hand-off can cover them; its exact journal owns the notice.
                None => format!(
                    "json_extract(i.payload, '$.sense_id') = 'a2a' AND \
                     json_extract(i.payload, '$.params.conversation_id') = {}",
                    sql_text(conversation_id)
                ),
            };
            let reported = format!(
                "j.status IN ('unknown', 'cleared') AND EXISTS (SELECT 1 FROM scheduled_tasks n \
                 WHERE n.id = 'peer-undelivered-' || j.digest) \
                 AND (j.idempotency_key = {key} OR j.idempotency_key IN \
                 (SELECT s.value FROM inbound_journal i, json_each(i.payload, '$.peer_sends') s \
                 WHERE {reader}))",
                key = sql_text(handed.key),
            );
            if says(&sent(&reported)) {
                return true;
            }
        }
        // Nothing sends an `unknown` one again, and it may have arrived. The person's message can
        // be owed again for it, but no turn for that is sure to come ([`Self::replay_owed`]).
        let lost = sent(
            "j.status = 'unknown' AND NOT EXISTS (SELECT 1 FROM control_flags \
             WHERE name = 'never-went:' || j.idempotency_key AND value = 1)",
        );
        let mut unsure = says(&lost);
        // It may have said it in other words, in a message that may not have arrived.
        let wrote = |turn: &String| !landed.is_empty() || !lost.is_empty() || self.answered(turn);
        if !unsure && !turn.as_ref().is_some_and(wrote) {
            let runner = &self.inner.runner;
            let sent = runner.send_handed(self, &job.sense_id, conversation_id, handed);
            let Err(error) = sent else {
                // The other copies hear from this that the person has it.
                self.confirm_reminder(job, Say::Done);
                return true;
            };
            let nothing_went = match store.get_side_effect(handed.key) {
                Ok(None) => true,
                // One refused for good, as by a call that has ended, never goes under this key:
                // its writer hears of it now.
                Ok(Some(sent)) => {
                    if job.params.transport == "a2a" && sent.status == SideEffectStatus::Attempted {
                        let _ = store.defer_waiting_turn(&job.key, ctx.attempt);
                        self.book_replay(job, ctx.attempt);
                        return false;
                    }
                    sent.status == SideEffectStatus::Cleared
                        && matches!(store.refused_for_good(handed.key), Ok(false))
                }
                Err(_) => false,
            };
            if nothing_went {
                // It certainly didn't go out, so it can go later. A pause or a sense that left ends
                // when it ends, however often the sense comes back meanwhile, so it isn't a try.
                let held = self.check_unprompted(&job.sense_id).is_err();
                if held || !self.is_connected(&job.sense_id) {
                    let _ = store.defer_waiting_turn(&job.key, ctx.attempt);
                    self.book_replay(job, ctx.attempt);
                } else {
                    self.fail_handed(job, ctx.attempt, &error);
                }
                return false;
            }
            unsure = true;
        }
        if unsure && handed.in_doubt() {
            let why = "a second message with these words in it may not have arrived";
            self.alert("handed_message_unconfirmed", &job.key, why);
            // Nobody is woken again, or each round could send another copy. The chat's next turn
            // hears of it instead, when someone there writes.
            let note = format!(
                "{SENT_TWICE}and it went out twice in \
                 messages that may not have arrived: \"{}\". Don't send it again now. If what \
                 they write shows that they don't have it, tell them then.]",
                clip(handed.text, RECOVERY_SEND_CHARS)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            let chat = conv_key(&job.params.transport, conversation_id);
            let asker = identity::asked_by(&job.params);
            self.leave_note(&chat, asker.as_ref(), &job.key, &note);
            return true;
        }
        let got: Vec<_> = landed.into_iter().rev().map(|(_, text)| text).collect();
        let trust = Handed::trust_of(&job.params);
        if !unsure
            && !handed.in_doubt()
            && self.inner.runner.omission_batcher().is_some()
            && let Some(turn) = turn
        {
            let waiting = self.on_turn(&job.key, |current| {
                current.left_out = Some(LeftOut {
                    sense: job.sense_id.clone(),
                    chat: conversation_id.clone(),
                    trust,
                    turn,
                    items: vec![OmittedLine {
                        job: job.clone(),
                        attempt: ctx.attempt,
                        got,
                    }],
                });
            });
            if waiting.is_none() {
                let error = Err("the chat closed before its wake could be queued".into());
                self.record_left_out(job, ctx.attempt, &error);
            }
            return false;
        }
        let told =
            self.inner
                .runner
                .left_out(&job.sense_id, conversation_id, handed, trust, &got, unsure);
        self.record_left_out(job, ctx.attempt, &told);
        told.is_ok()
    }

    fn flush_left_out(&self, batch: LeftOut) {
        let told = ouro_core::panics::catch(|| {
            let runner = self
                .inner
                .runner
                .omission_batcher()
                .ok_or("the runner stopped grouping wakes")?;
            let lines = batch.items.iter().map(|item| {
                Some(Omission {
                    line: Handed::of(&item.job.params)?,
                    got: &item.got,
                })
            });
            let lines = lines
                .collect::<Option<Vec<_>>>()
                .ok_or("could not read a handed message")?;
            runner.left_out_together(&batch.sense, &batch.chat, &lines, batch.trust)
        })
        .unwrap_or_else(|why| Err(format!("wake worker panicked: {why}")));
        for item in batch.items {
            self.record_left_out(&item.job, item.attempt, &told);
            if told.is_ok()
                && let Err(error) = self.inner.store.complete_turn(&item.job.key)
            {
                self.alert("relay_settle_failed", &item.job.key, &error.to_string());
            }
            self.release(&item.job.key);
        }
    }

    /// Has the handed message `job` tried again later, or puts on record that it was the last try.
    fn fail_handed(&self, job: &Job, attempt: u32, error: &str) {
        let (key, max) = (&job.key, self.inner.config.max_turn_attempts);
        if let Ok(TurnStatus::Abandoned) = self.inner.store.fail_turn(key, error, max) {
            self.report_given_up(key, error);
        }
        self.book_replay(job, attempt);
    }

    /// Puts on record that nothing sends the handed message journaled as `row` any more, when it is
    /// one that never arrived: its writer was told it goes out. It never says of one that may have
    /// arrived that it didn't, or the agent would send it twice.
    fn report_given_up(&self, row: &str, why: &str) {
        let Some(params) = self.handed_params(row).ok().flatten() else {
            return;
        };
        let Some(handed) = Handed::of(&params) else {
            return;
        };
        let store = &self.inner.store;
        let symptom = match store.get_side_effect(handed.key) {
            Ok(Some(sent)) if sent.receipt.is_some() => return,
            // It may still arrive: whoever settles that send reports it.
            Ok(Some(sent)) if sent.status == SideEffectStatus::Attempted => {
                self.inner.replays.request_sweep();
                self.start_replay_thread();
                return;
            }
            Ok(None) => "A message that waited for a busy chat was never sent on its own",
            Ok(Some(sent)) if sent.status == SideEffectStatus::Cleared => {
                "A message that waited for a busy chat never went out"
            }
            _ => "A message that waited for a busy chat may not have arrived",
        };
        self.inner.runner.report_friction(&FrictionNote {
            session_id: handed.from.into(),
            component: "sense_host".into(),
            symptom: symptom.into(),
            fingerprint: format!("handed-given-up-{}", handed.id()),
            evidence: format!(
                "For `{}`, from session `{}`: {why}\n\n{}",
                params.conversation_id, handed.from, handed.text
            ),
        });
    }

    /// Puts the handed message journaled as `row` on record if it was given up while its send was
    /// still to be settled, which it now is, or will be in no other way.
    fn report_if_given_up(&self, row: &str) {
        let turn = self.inner.store.turn_attempt(row).ok().flatten();
        if turn.is_some_and(|turn| turn.status == TurnStatus::Abandoned) {
            self.report_given_up(row, "too many failed attempts");
        }
    }

    /// The same for the message `params` sends, when the sense it was handed to may not be the one
    /// that is connected.
    fn report_if_given_up_anywhere(&self, params: &OutboundParams) {
        for sense in &self.inner.config.senses {
            self.report_if_given_up(&relay::turn_key(
                &sense.sense_id,
                &params.transport,
                &params.idempotency_key,
            ));
        }
    }

    /// What was journaled as `row`, when anything was.
    fn handed_params(&self, row: &str) -> Result<Option<InboundParams>, String> {
        let journaled = "SELECT json_extract(payload, '$.params') FROM inbound_journal \
                         WHERE idempotency_key = ?1";
        let found = self.inner.store.find_payload(journaled, &[row]);
        (found.map_err(|e| e.to_string())?)
            .map(|p| serde_json::from_value(p).map_err(|e| e.to_string()))
            .transpose()
    }

    fn record_left_out(&self, job: &Job, attempt: u32, told: &Result<(), String>) {
        if let Err(error) = told {
            self.fail_handed(job, attempt, error);
        }
        self.emit(
            "relay_left_out",
            Level::Info,
            &[
                ("sense_id", json!(job.sense_id)),
                ("told", json!(told.is_ok())),
            ],
        );
    }

    /// The last message someone wrote in a chat (not one the agent relayed into it): its
    /// sender is who the chat's turns answer.
    fn chat_person(&self, transport: &str, conversation_id: &str) -> Option<InboundParams> {
        Some(self.last_written(transport, conversation_id, None)?.1)
    }

    /// The last message someone wrote in a chat, or in one `thread` of it, and its sense.
    fn last_written(
        &self,
        transport: &str,
        conversation_id: &str,
        thread: Option<&str>,
    ) -> Option<(String, InboundParams)> {
        let sql = format!(
            "SELECT payload FROM inbound_journal WHERE transport = ?1 \
             AND json_extract(payload, '$.params.conversation_id') = ?2 \
             AND json_extract(payload, '$.params.transport_meta.{meta}') IS NULL \
             AND (?3 = '' OR json_extract(payload, '$.params.thread_id') = ?3) \
             AND idempotency_key NOT LIKE '%{ALONE}' \
             ORDER BY seq DESC LIMIT 1",
            meta = relay::RELAY_META,
        );
        let bind = [transport, conversation_id, thread.unwrap_or_default()];
        let payload = self.recall_payload(&sql, &bind)?;
        let params = serde_json::from_value(payload.get("params")?.clone()).ok()?;
        Some((payload["sense_id"].as_str()?.to_string(), params))
    }

    /// Stops the host's own replay thread for good and closes every sense connection.
    pub fn shutdown(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        {
            let _guard = lock(&self.inner.idle.0);
            self.inner.idle.1.notify_all();
        }
        self.inner.replays.stop();
        lock(&self.inner.silent).clear();
        let links: Vec<_> = lock(&self.inner.links).values().cloned().collect();
        for l in links {
            l.close();
        }
    }

    fn now(&self) -> u64 {
        self.inner.clock.now_ms()
    }

    fn emit(&self, name: &str, level: Level, attrs: &[(&str, Value)]) {
        let mut e = TelemetryEvent::new("sense_host", name, level, self.now());
        for (k, v) in attrs {
            e = e.attr(k, v.clone());
        }
        self.inner.telemetry.emit(e);
    }

    /// Reads `job`'s files, each once however many ask: a message's own turn and the running one
    /// it may join share what was read.
    fn read_files(&self, job: &Job) {
        for (att, file) in job.params.attachments.iter().zip(&job.files) {
            file.get_or_init(|| self.read_file(job, att));
        }
    }

    fn read_file(&self, job: &Job, att: &AttachmentRef) -> FileRead {
        let m = match media::validate(&self.inner.config.media, &job.params.transport, att) {
            Ok(m) => m,
            Err(e) => {
                let error = json!(e.to_string());
                self.emit("media_rejected", Level::Warn, &[("error", error)]);
                return FileRead {
                    notes: vec![media::describe_unused(att, &e)],
                    picture: None,
                };
            }
        };
        let mut notes = vec![m.describe()];
        let policy = &self.inner.config.media;
        let decoder = needs_ffmpeg(&m).then(|| policy.decoder(&m.mime));
        if let Some(result) = &decoder
            && media::needs_photo_decoder(&m.mime)
        {
            self.checked_photos(result.as_ref().err().cloned());
        }
        let cannot_see =
            policy.get_ffmpeg.is_some() && decoder.as_ref().is_some_and(Result::is_err);
        let later = self.later(job, att, &m, cannot_see);
        let follows = later.is_some();
        // What can be opened now is: a video is heard while ffmpeg is still coming.
        if !follows || (cannot_see && !self.no_ear_yet(&m)) {
            notes.extend(self.hear(&m, &job.params));
        }
        notes.extend(later);
        let picture = if follows && (cannot_see || m.mime.starts_with("image/")) {
            Ok(None)
        } else {
            self.look(&m, decoder).and_then(|picture| {
                let Some(picture) = picture else {
                    return Ok(None);
                };
                let block = (picture.block()).map_err(|why| self.no_picture("image", why))?;
                Ok(Some((picture, block)))
            })
        };
        match &picture {
            Ok(Some((picture, _))) if picture.original != m.original => {
                let made = picture.name.as_deref().unwrap_or_default();
                notes.push(format!("[attached below: {made}]"));
            }
            Ok(_) => {}
            Err(note) => notes.push(note.clone()),
        }
        FileRead {
            notes,
            picture: picture.ok().flatten(),
        }
    }

    fn no_picture(&self, what: &str, why: &str) -> String {
        self.emit(
            "media_preview_failed",
            Level::Warn,
            &[("error", json!(why))],
        );
        format!("[{what}: no picture of it, {why}]")
    }

    /// The daemon's last check, without starting any programs on the status path.
    pub fn photo_setup(&self) -> Option<PhotoSetup> {
        lock(&self.inner.photo_setup).clone()
    }

    fn checked_photos(&self, missing: Option<String>) {
        *lock(&self.inner.photo_setup) = Some(PhotoSetup {
            missing,
            failure: None,
        });
    }

    /// Only startup and a photo need the newer pair. An actual video can still use
    /// an older installation, even if it waited for a transcript.
    fn no_ffmpeg_yet(&self, m: &StagedMedia) -> bool {
        let media = &self.inner.config.media;
        if cfg!(target_os = "linux") && media::needs_photo_decoder(&m.mime) {
            let missing = (media.ffmpeg)().err();
            let waiting = missing.is_some() && media.get_ffmpeg.is_some();
            self.checked_photos(missing);
            return waiting;
        }
        media.get_ffmpeg.is_some() && needs_ffmpeg(m) && media.decoder(&m.mime).is_err()
    }

    /// Whether hearing `m` takes something this computer is still getting.
    fn no_ear_yet(&self, m: &StagedMedia) -> bool {
        let transcriber = self.inner.config.media.transcriber.as_ref();
        spoken(&m.mime).is_some() && transcriber.is_some_and(|t| !t.ready())
    }

    /// Old follow-ups kept the sender and transport metadata but not the original key.
    fn legacy_follow_up(&self, job: &Job, att: &AttachmentRef) -> ouro_arc::Result<bool> {
        let p = &job.params;
        let prefix = format!("{}:{}", job.sense_id, p.transport);
        let key = format!("{prefix}:heard:{}", att.handle);
        if p.transport == "a2a" {
            let Some(id) = p.transport_meta["binding_id"].as_str() else {
                return Ok(false);
            };
            let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1 \
                       AND json_extract(payload, '$.params.sender_external_id') = ?2 \
                       AND json_extract(payload, '$.params.transport_meta.binding_id') = ?3";
            return Ok(self
                .inner
                .store
                .find_payload(sql, &[&key, &p.sender_external_id, id])?
                .is_some());
        }
        // AHP steering can read its file ahead of a turn. Ties go in journal order.
        let Some(item) = p.transport_meta["ahp"]["item_id"].as_str() else {
            return Ok(false);
        };
        let chat = &p.conversation_id;
        let sql = "SELECT json_quote(original.idempotency_key) FROM inbound_journal AS late \
             JOIN inbound_journal AS original ON original.seq < late.seq \
             WHERE late.idempotency_key = ?1 \
             AND json_extract(late.payload, '$.params.conversation_id') = ?2 \
             AND json_extract(late.payload, '$.params.transport_meta.ahp.item_id') = ?3 \
             AND original.idempotency_key IN (?4, ?5) \
             AND EXISTS (SELECT 1 FROM json_each(original.payload, '$.params.attachments') AS file \
                         WHERE json_extract(file.value, '$.handle') = ?6) \
             ORDER BY (json_extract(original.payload, '$.params.transport_meta.mode') = \
                       json_extract(late.payload, '$.params.transport_meta.mode')) DESC, \
                      original.seq LIMIT 1";
        let original = self.inner.store.find_payload(
            sql,
            &[
                &key,
                chat,
                item,
                &format!("{prefix}:ahp:{chat}:{item}"),
                &format!("{prefix}:ahp:{chat}:pending:{item}"),
                &att.handle,
            ],
        )?;
        Ok(original.as_ref().and_then(Value::as_str) == Some(job.key.as_str()))
    }

    /// While what opens a file is still being set up, its message goes ahead without what is in
    /// it. That follows as an inbound of its own, journaled so that a restart loses nothing.
    /// The line that says so.
    fn later(
        &self,
        job: &Job,
        att: &AttachmentRef,
        m: &StagedMedia,
        cannot_see: bool,
    ) -> Option<String> {
        if job.is_late_file() {
            return None;
        }
        let what = match m.mime.split_once('/') {
            Some(("video", _)) => "video",
            Some(("image", _)) => "image",
            _ => "voice note",
        };
        // AHP and A2A reuse handles for identical bytes. Only sound has legacy
        // follow-ups from before photos could wait for the decoder.
        let mut per_message = m.mime.starts_with("image/");
        if identity::asked_by(&job.params).is_some() {
            // One file sent on for two people has one handle, and neither sees the other's.
            per_message = true;
        } else if (job.params.transport == "ahp" && spoken(&m.mime).is_some())
            || (job.params.transport == "a2a" && m.mime.starts_with("video/"))
        {
            match self.legacy_follow_up(job, att) {
                Ok(legacy) => per_message = !legacy,
                Err(e) => {
                    self.emit(
                        "media_follow_up_failed",
                        Level::Warn,
                        &[("error", json!(e.to_string()))],
                    );
                    return Some(format!(
                        "[{what}: not opened, could not check the earlier follow-up]"
                    ));
                }
            }
        }
        let key = if per_message {
            format!("heard:{}:{}", job.params.idempotency_key, att.handle)
        } else {
            format!("heard:{}", att.handle)
        };
        let follows = || {
            let row = format!("{}:{}:{key}", job.sense_id, job.params.transport);
            let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
            self.recall_payload(sql, &[&row]).is_some()
        };
        if !cannot_see && !self.no_ear_yet(m) && !follows() {
            return None;
        }
        let mut p = job.params.clone();
        p.idempotency_key = key;
        p.content_blocks = vec![ContentBlock::Text {
            text: format!("[what is in the {what} they sent earlier]"),
        }];
        p.attachments = vec![AttachmentRef {
            mime: m.mime.clone(),
            ..att.clone()
        }];
        let mut meta = p.transport_meta.as_object().cloned().unwrap_or_default();
        meta.remove("attachment_errors");
        meta.insert(LATE_FILE_META.into(), json!(true));
        p.transport_meta = Value::Object(meta);
        let so_far = match lock(&self.inner.cannot_open).as_str() {
            "" => String::new(),
            why => format!(" ({why}; trying again)"),
        };
        Some(
            match self.admit(
                &job.sense_id,
                p,
                IngressApprovalContext::NoneOpen,
                false,
                None,
            ) {
                Ok(_) => format!(
                    "[{what}: this computer is still getting what it needs to open it{so_far}; \
                 what is in it will follow by itself]"
                ),
                Err(why) => format!("[{what}: not opened, {why}]"),
            },
        )
    }

    /// The transcript line for a file with sound, when the host has a transcriber.
    /// What is said in `m`, a file `p` brought.
    fn hear(&self, m: &StagedMedia, p: &InboundParams) -> Option<String> {
        let what = spoken(&m.mime)?;
        let transcriber = self.inner.config.media.transcriber.as_ref()?;
        let started = std::time::Instant::now();
        let heard = transcriber.transcribe(&m.original);
        let ms = json!(started.elapsed().as_millis() as u64);
        match &heard {
            Ok(text) => self.emit(
                "voice_note_transcribed",
                Level::Info,
                &[("chars", json!(text.trim().len())), ("ms", ms)],
            ),
            Err(e) => self.emit(
                "voice_note_transcript_failed",
                Level::Warn,
                &[("error", json!(e)), ("ms", ms)],
            ),
        }
        let heard = heard.map(|words| outside::marked(p, words.trim().into()));
        Some(transcribe::transcript_line(what, &heard))
    }

    /// Gets what seeing videos needs before the first one comes. What hears them is about 590 MB, so
    /// it waits for the first voice note or video, unless an earlier download is still to finish.
    /// An agent that no sense brings files to needs nothing to see them with. Where no ffmpeg is
    /// to come, what an earlier try left goes.
    pub fn get_ready_for_files(&self) {
        let (senses, policy) = (&self.inner.config.senses, &self.inner.config.media);
        // A video takes all of it: something to hear with and something to see with.
        let kind = if senses.iter().any(|s| media::brings_files(&s.sense_id)) {
            media::ALL_PREVIEWS
        } else {
            "audio/*"
        };
        let all = StagedMedia::of_type(kind);
        let ear = policy.transcriber.as_ref();
        let hear = ear.is_some_and(|t| t.begun()) && self.no_ear_yet(&all);
        let see = self.no_ffmpeg_yet(&all);
        if let Some(clear) = policy.clear_ffmpeg.filter(|_| !see) {
            clear();
        }
        if senses.is_empty() || !(see || hear) {
            return;
        }
        let host = self.clone();
        std::thread::spawn(move || {
            if host.wait_for(kind, hear) {
                host.emit("files_ready", Level::Info, &[]);
            }
        });
    }

    /// Returns once a file of type `mime` can be opened, getting what that needs and trying again
    /// when it can't (a Mac that just started may have no network yet). False when the host closed
    /// first.
    pub(super) fn wait_to_open(&self, mime: &str) -> bool {
        self.wait_for(mime, true)
    }

    fn wait_for(&self, mime: &str, to_hear: bool) -> bool {
        let media = &self.inner.config.media;
        let closed = || self.inner.closed.load(Ordering::SeqCst);
        let m = StagedMedia::of_type(mime);
        loop {
            let (see, hear) = (self.no_ffmpeg_yet(&m), to_hear && self.no_ear_yet(&m));
            if !(see || hear) || closed() {
                break;
            }
            // ffmpeg first: it comes in seconds, the model that hears in minutes.
            let sees = media.get_ffmpeg.filter(|_| see).map_or(Ok(()), |get| get());
            if media::needs_photo_decoder(mime)
                && see
                && let Some(setup) = lock(&self.inner.photo_setup).as_mut()
            {
                if let Err(why) = &sees {
                    setup.failure = Some(why.clone());
                } else {
                    setup.missing = None;
                    setup.failure = None;
                }
            }
            let ear = media.transcriber.as_ref().filter(|_| hear);
            let hears = ear.map_or(Ok(()), |ear| ear.set_up());
            let why = sees.and(hears).err().unwrap_or_default();
            let said = std::mem::replace(&mut *lock(&self.inner.cannot_open), why.clone());
            if why.is_empty() {
                continue;
            }
            if why != said {
                self.emit("files_not_ready", Level::Warn, &[("error", json!(why))]);
            }
            std::thread::sleep(media.set_up_retry);
        }
        !closed()
    }

    /// The picture the model sees for an attachment: an image as it is when a vision model takes
    /// it, else a JPEG of it, or for a video a contact sheet of its frames. `Err` is the line
    /// saying why there is none.
    fn look(
        &self,
        m: &StagedMedia,
        decoder: Option<Result<crate::preview::Ffmpeg, String>>,
    ) -> Result<Option<StagedMedia>, String> {
        if m.vlm_safe {
            return Ok(Some(m.clone()));
        }
        let video = m.mime.starts_with("video/");
        if !video && !m.mime.starts_with("image/") {
            return Ok(None);
        }
        let policy = &self.inner.config.media;
        let what = if video { "video" } else { "image" };
        let no_picture = |why: String| self.no_picture(what, &why);
        let ffmpeg = || {
            decoder
                .ok_or_else(|| no_picture("no decoder".into()))?
                .map_err(no_picture)
        };
        let (name, made) = if video {
            let ffmpeg = ffmpeg()?;
            let seconds = ffmpeg.seconds(&m.original).map_err(no_picture)?;
            let name = format!("a contact sheet of 9 frames across this {seconds:.1} s video");
            (name, ffmpeg.contact_sheet(&m.original, seconds))
        } else {
            let name = format!("{} as JPEG", m.name.as_deref().unwrap_or("image"));
            let made = if cfg!(target_os = "macos") {
                crate::preview::still_on_mac(&m.original)
            } else {
                ffmpeg()?.still(&m.original)
            };
            (name, made)
        };
        let jpeg = made.map_err(no_picture)?;
        let bytes = jpeg.len() as u64;
        if bytes > policy.max_vlm_bytes {
            return Err(no_picture(format!(
                "its picture is {bytes} bytes, too big to show"
            )));
        }
        // Named by content, written fresh: a link planted in the folder is never written through.
        let sha: String = Sha256::digest(&jpeg)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let dir = policy.staging_root.join("previews");
        let original =
            media::stage(&dir, &sha, "image/jpeg", &jpeg).map_err(|e| no_picture(e.to_string()))?;
        Ok(Some(StagedMedia {
            handle: format!("{}:preview", m.handle),
            mime: "image/jpeg".into(),
            bytes,
            name: Some(name),
            original,
            vlm_safe: true,
        }))
    }

    fn alert(&self, kind: &str, key: &str, detail: &str) {
        self.emit(
            "alert",
            Level::Warn,
            &[("kind", json!(kind)), ("key", json!(key))],
        );
        lock(&self.inner.alerts).push(Alert {
            kind: kind.into(),
            key: key.into(),
            detail: detail.into(),
        });
    }

    // ---- connection ----------------------------------------------------------------------

    /// Serves one plugin connection to its end: authenticated handshake, then frames.
    pub fn serve_connection(&self, conn: ouro_sense_sdk::transport::Connection) {
        let ouro_sense_sdk::transport::Connection {
            reader,
            writer,
            closer,
        } = conn;
        let max_frame =
            usize::try_from(self.inner.config.limits.max_frame_bytes).unwrap_or(1024 * 1024);
        let mut frames = FrameReader::new(reader, max_frame);
        let mut out = FrameWriter::new(writer);
        let Ok(Some(Frame::Request {
            id,
            method: m,
            params,
        })) = frames.next_frame()
        else {
            closer();
            return;
        };
        let reject = |out: &mut FrameWriter, c: i64, msg: &str| {
            let _ = out.send(&Frame::err(id, RpcError::new(c, msg)));
            closer();
        };
        if m != method::HANDSHAKE {
            return reject(&mut out, code::INVALID_REQUEST, "handshake required first");
        }
        let Ok(hello) = serde_json::from_value::<HandshakeParams>(params) else {
            return reject(&mut out, code::INVALID_PARAMS, "bad handshake");
        };
        if !self.inner.auth.verify(&hello.sense_id, &hello.token) {
            if lock(&self.inner.refused).insert(hello.sense_id.clone()) {
                self.emit(
                    "auth_rejected",
                    Level::Warn,
                    &[("sense_id", json!(hello.sense_id))],
                );
            }
            return reject(&mut out, code::UNAUTHENTICATED, "authentication failed");
        }
        lock(&self.inner.refused).remove(&hello.sense_id);
        if hello.protocol_version.split('.').next() != Some("1") {
            return reject(&mut out, code::UNSUPPORTED, "unsupported protocol version");
        }
        if let Some(why) = self.turned_away(&hello.sense_id) {
            return reject(&mut out, code::FORBIDDEN, &why.to_string());
        }
        let mut limits = self.inner.config.limits.clone();
        limits.max_inflight = limits.max_inflight.min(hello.max_inflight.max(1));
        let nonce = self.new_nonce(&hello.sense_id);
        let Some(paused) = self.sense_is_paused(&hello.sense_id) else {
            return reject(
                &mut out,
                code::RETRYABLE,
                "could not read pause state; retry the connection",
            );
        };
        let result = HandshakeResult {
            agent_id: self.inner.config.agent_id.clone(),
            session_nonce: nonce.clone(),
            limits: limits.clone(),
            paused,
            outbound_recovery: hello.sense_id == "imessage",
        };
        let (inner, sense) = (Arc::downgrade(&self.inner), hello.sense_id.clone());
        let refused = move || {
            let inner = inner.upgrade();
            inner.is_some_and(|i| i.copies.get().is_some_and(|c| c.refuses(&sense).is_some()))
        };
        let link = SenseLink::new(
            &hello.sense_id,
            hello.capabilities,
            limits,
            nonce,
            out,
            closer,
            paused,
        );
        let link = Arc::new(link.refused_when(refused));
        // Snapshot pre-existing crash recovery synchronously BEFORE answering handshake so
        // newly arriving inbound frames can never be double-enqueued by `recover_incomplete`.
        let recovery = self.begin_recovery();
        let (retries, replays) = self.plan_recovery(&hello.sense_id, &recovery);
        // Recovery is claimed BEFORE answering the handshake so a caller that sees the sense
        // connected and calls `wait_idle` waits for `execute_recovery` (including non-enqueued
        // settlements like `turn_already_answered` and their telemetry) to finish.
        // The same holds for the turns that answer owed messages, which follow it.
        // Registered before the plugin can see the answer: a sense that has seen its handshake
        // succeed is already addressable by `request_action`.
        let mut replaced = None;
        let answered = link.accept(&Frame::ok(id, &result), || {
            let mut links = lock(&self.inner.links);
            // The prior process's heartbeat says nothing about its replacement's build.
            lock(&self.inner.health).remove(&hello.sense_id);
            replaced = links.insert(hello.sense_id.clone(), Arc::clone(&link));
        });
        if let Some(old) = replaced {
            old.close();
        }
        if !answered {
            let mut links = lock(&self.inner.links);
            if links
                .get(&hello.sense_id)
                .is_some_and(|l| Arc::ptr_eq(l, &link))
            {
                links.remove(&hello.sense_id);
            }
            drop(links);
            self.emit(
                "handshake_failed",
                Level::Warn,
                &[("sense_id", json!(hello.sense_id))],
            );
            return;
        }
        {
            let links = lock(&self.inner.links);
            if links
                .get(&hello.sense_id)
                .is_some_and(|l| Arc::ptr_eq(l, &link))
            {
                lock(&self.inner.silent).remove(&hello.sense_id);
            }
        }
        self.emit(
            "connected",
            Level::Info,
            &[("sense_id", json!(hello.sense_id))],
        );
        if let Some(copies) = self.inner.copies.get() {
            copies.connected();
        }
        let host = self.clone();
        let recovering = Arc::clone(&link);
        std::thread::spawn(move || {
            let _guard = recovery;
            if !retries.is_empty() || !replays.is_empty() {
                host.execute_recovery(&recovering, retries, replays);
            }
            // After the replays, so a chat a replay holds answers its owed messages there.
            host.replay_owed(&recovering.sense_id);
            if host.offers(&recovering.sense_id, ActionName::VoicePlaceCall) {
                host.book_calls();
            }
        });
        self.watch_silence(&link);
        while let Ok(Some(frame)) = frames.next_frame() {
            link.heard();
            self.on_frame(&link, frame);
        }
        link.close();
        let mut links = lock(&self.inner.links);
        if links
            .get(&hello.sense_id)
            .is_some_and(|l| Arc::ptr_eq(l, &link))
        {
            links.remove(&hello.sense_id);
        }
        drop(links);
        self.emit(
            "disconnected",
            Level::Info,
            &[("sense_id", json!(hello.sense_id))],
        );
    }

    /// Has the runner bring back each of `senses` unless it connects first. A plugin that was
    /// already hung when this host started never makes a link whose silence could be noticed.
    /// Call it before anything can connect.
    pub fn expect(&self, senses: impl IntoIterator<Item = String>) {
        for sense in senses {
            let (stop, cancel) = std::sync::mpsc::channel();
            {
                let mut watches = lock(&self.inner.silent);
                if self.inner.closed.load(Ordering::SeqCst) {
                    return;
                }
                watches.insert(sense.clone(), stop);
            }
            let host = self.clone();
            std::thread::spawn(move || host.inner.runner.recover_missing(&host, &sense, cancel));
        }
    }

    /// Drops a link whose plugin has sent nothing, not even a heartbeat, for [`SILENT_BEATS`]
    /// heartbeat intervals: a hung plugin (stopped, deadlocked) then reads as disconnected, the
    /// way a dead one does, instead of connected and answering nothing.
    fn watch_silence(&self, link: &Arc<SenseLink>) {
        let beat = Duration::from_millis(link.limits.heartbeat_interval_ms.max(1));
        let limit = beat * SILENT_BEATS;
        let (host, link) = (self.clone(), Arc::clone(link));
        std::thread::spawn(move || {
            while link.is_open() {
                std::thread::sleep(beat.min(Duration::from_secs(1)));
                if host.turned_away(&link.sense_id).is_some() {
                    link.close();
                    return;
                }
                let silent = link.silent_for();
                if silent > limit && link.is_open() {
                    let (stop, cancel) = std::sync::mpsc::channel();
                    {
                        let links = lock(&host.inner.links);
                        let mut watches = lock(&host.inner.silent);
                        if host.inner.closed.load(Ordering::SeqCst)
                            || !links
                                .get(&link.sense_id)
                                .is_some_and(|l| Arc::ptr_eq(l, &link))
                            || !link.is_open()
                            || link.silent_for() <= limit
                        {
                            continue;
                        }
                        watches.insert(link.sense_id.clone(), stop);
                    }
                    host.emit(
                        "silent",
                        Level::Warn,
                        &[
                            ("sense_id", json!(link.sense_id)),
                            ("silent_ms", json!(silent.as_millis() as u64)),
                        ],
                    );
                    link.close();
                    host.inner
                        .runner
                        .recover_silent(&host, &link.sense_id, cancel);
                    return;
                }
            }
        });
    }

    fn new_nonce(&self, _sense_id: &str) -> String {
        ouro_core::random_hex(&ouro_core::OsRng, 16)
    }

    fn on_frame(&self, link: &Arc<SenseLink>, frame: Frame) {
        // Unanswered, a message stays with its service for the computer that has the channel. What
        // became of something sent before is still worth knowing.
        if !matches!(frame, Frame::Response { .. }) && self.turned_away(&link.sense_id).is_some() {
            link.close();
            return;
        }
        match frame {
            Frame::Request {
                id,
                method: m,
                params,
            } if m == method::INBOUND => {
                let reply = match self.handle_inbound(link, params) {
                    Ok(ack) => Frame::ok(id, &ack),
                    Err(e) => Frame::err(id, e),
                };
                link.respond(&reply);
            }
            Frame::Request {
                id,
                method: m,
                params,
            } if m == method::A2A_INBOUND_STATUS => {
                let reply = match self.a2a_inbound_status(link, params) {
                    Ok(status) => Frame::ok(id, &status),
                    Err(e) => Frame::err(id, e),
                };
                link.respond(&reply);
            }
            Frame::Request { id, .. } => {
                link.respond(&Frame::err(
                    id,
                    RpcError::new(code::METHOD_NOT_FOUND, "unsupported method"),
                ));
            }
            Frame::Notification { method: m, params } => match m.as_str() {
                method::HEALTH => {
                    let links = lock(&self.inner.links);
                    if links
                        .get(&link.sense_id)
                        .is_some_and(|active| Arc::ptr_eq(active, link))
                        && let Ok(report) = serde_json::from_value::<HealthReport>(params)
                    {
                        let at = self.inner.clock.now_ms();
                        lock(&self.inner.health).insert(link.sense_id.clone(), (report, at));
                    }
                    drop(links);
                    // Tells the plugin this daemon still runs: a frozen one keeps its socket open.
                    let answer = HeartbeatAnswer {
                        meta: SenseLink::blank_meta(),
                        model_login_rejected: self.model_refused(),
                    };
                    let _ = link.notify(method::HEALTH, &answer);
                    self.catch_up_pause(link);
                    if link.take_resumed() {
                        self.replay_owed(&link.sense_id);
                    }
                }
                method::ACTION_RESULT => {
                    if let Ok(result) = serde_json::from_value::<ActionResult>(params) {
                        self.on_action_result(&link.sense_id, result);
                    }
                }
                method::BARGE_IN => {
                    if let Ok(b) = serde_json::from_value::<BargeIn>(params) {
                        self.on_barge_in(link, &b);
                    }
                }
                _ => {}
            },
            Frame::Response { id, outcome } => link.complete(id, outcome),
        }
    }

    // ---- inbound -------------------------------------------------------------------------

    fn a2a_inbound_status(
        &self,
        link: &SenseLink,
        params: Value,
    ) -> Result<Option<A2aMessageStatus>, RpcError> {
        if link.sense_id != "a2a" {
            return Err(RpcError::new(
                code::FORBIDDEN,
                "only the A2A sense can read A2A status",
            ));
        }
        let p: A2aInboundStatusParams = serde_json::from_value(params)
            .map_err(|e| RpcError::new(code::INVALID_PARAMS, e.to_string()))?;
        // The sense authenticates the current key. Only our saved handoffs can authorize
        // reading a row under an old key; the old key itself is no longer a sender.
        let friends = &self.inner.friends;
        if friends.current_did(&p.sender_did).is_some() {
            return Ok(None);
        }
        let aliases = friends.past_dids(&p.sender_did);
        for sender in std::iter::once(&p.sender_did).chain(&aliases) {
            let key = format!("a2a:a2a:a2a:mid:{sender}:{}", p.message_id);
            let status = self
                .inner
                .store
                .a2a_turn_status(&key, sender)
                .map_err(|e| {
                    self.emit(
                        "a2a_status_unreadable",
                        Level::Warn,
                        &[("detail", json!(e.to_string()))],
                    );
                    RpcError::new(
                        code::INTERNAL_ERROR,
                        "the receiver could not read its message journal",
                    )
                })?;
            if let Some((state, attempts, received)) = status {
                return Ok(Some(A2aMessageStatus {
                    state: match state {
                        TurnStatus::Pending => A2aMessageState::Waiting,
                        TurnStatus::Running => A2aMessageState::Running,
                        TurnStatus::Completed => A2aMessageState::Completed,
                        TurnStatus::Abandoned => A2aMessageState::Abandoned,
                    },
                    attempts,
                    elapsed_since_received_ms: self.now().saturating_sub(received),
                }));
            }
        }
        Ok(None)
    }

    fn handle_inbound(&self, link: &Arc<SenseLink>, params: Value) -> Result<InboundAck, RpcError> {
        let mut p: InboundParams = serde_json::from_value(params)
            .map_err(|e| RpcError::new(code::INVALID_PARAMS, e.to_string()))?;
        // Only the host says a message was brought by another session, and what that allows.
        if let Some(meta) = p.transport_meta.as_object_mut() {
            meta.remove(relay::RELAY_META);
        }
        self.take_in(&link.sense_id, p)
    }

    /// Takes in a message as `sense_id` would send it, from the sense itself or from another
    /// machine that has it first. One with a key that came before is a duplicate.
    pub fn take_in(&self, sense_id: &str, p: InboundParams) -> Result<InboundAck, RpcError> {
        let binding = self
            .inner
            .config
            .binding(sense_id)
            .ok_or_else(|| RpcError::new(code::FORBIDDEN, "sense is not configured"))?;
        // The transport must be one the host bound to this plugin; nothing else is honoured.
        // A sense that checks its senders is asked once the turn starts, so here it may know them.
        let may_vouch = || {
            self.phoned_lately(&p).is_some()
                || self.sense_may_vouch(sense_id, &p)
                || self.spoken_for(&p)
        };
        let sender = identity::bind_inbound(binding, &self.inner.friends, &p, may_vouch)
            .map_err(|e| RpcError::new(code::FORBIDDEN, e.to_string()))?;
        let unknown = sender.friend_trust == Trust::Stranger || self.unproven(sense_id, &p);
        if unknown {
            self.room_for_a_stranger(sense_id, &p)?;
        }
        let bound_approval = self.capture_approval_bindings(sense_id, &p);
        let seq = self
            .admit(sense_id, p, bound_approval, unknown, Some(&sender))
            .map_err(|e| RpcError::new(code::INTERNAL_ERROR, e))?;
        Ok(InboundAck {
            accepted: sender.friend_trust > Trust::Stranger,
            duplicate: seq.is_none(),
            seq,
        })
    }

    /// Whether only the sense can say who sent this, and hasn't been asked yet.
    fn unproven(&self, sense_id: &str, p: &InboundParams) -> bool {
        let Some(binding) = self.inner.config.binding(sense_id) else {
            return true;
        };
        let known = || self.phoned_lately(p).is_some() || self.spoken_for(p);
        self.sense_may_vouch(sense_id, p)
            && identity::bind_inbound(binding, &self.inner.friends, p, known)
                .map_or(true, |from| from.friend_trust == Trust::Stranger)
    }

    /// A known sender's message is always kept. Anyone can send the agent one, so those from people
    /// it doesn't know are refused while as many of theirs wait in that chat as turns may run, or
    /// while every turn is busy, unless it is for the sender's own running turn. What a turn has
    /// read waits no longer, and no chat uses up another's room.
    fn room_for_a_stranger(&self, sense_id: &str, p: &InboundParams) -> Result<(), RpcError> {
        let ck = conv_key(&p.transport, &p.conversation_id);
        let limit = self.inner.config.max_queued_turns;
        let steers = self.steer_guidance(sense_id, p).is_some();
        let room = || {
            let (mut convs, outside) = self.load();
            convs.forget_refusals(limit, &outside);
            let joins = steers
                && convs.running.get(&ck).is_some_and(|conv| {
                    conv.turn.sense_id == sense_id
                        && conv.turn.sender == p.sender_external_id
                        && conv.turn.session_id == session_of(&ck, p)
                });
            let crowded = convs.strangers_waiting(&ck, &outside) >= limit;
            let full = convs.full(limit) && !joins;
            (convs, crowded, full)
        };
        let (crowded, full) = {
            let (_convs, crowded, full) = room();
            (crowded, full)
        };
        // One that came before is a duplicate, not one to try again.
        let key = inbound_key(sense_id, p);
        if !(crowded || full) || matches!(self.inner.store.turn_attempt(&key), Ok(Some(_))) {
            return Ok(());
        }
        let (mut convs, crowded, full) = room();
        if !(crowded || full) {
            return Ok(());
        }
        let now = self.now();
        let mut refused = |chat, count, also_busy| {
            let key = (sense_id.into(), chat);
            let said = convs.refused.entry(key).or_insert(Refused {
                since_ms: now,
                count: 0,
                also_busy: 0,
            });
            said.count = said.count.saturating_add(count);
            said.also_busy = said.also_busy.saturating_add(also_busy);
        };
        if full {
            refused(None, u64::from(!crowded), 0);
        }
        if crowded {
            refused(Some(ck.clone()), 1, u64::from(full));
        }
        if full {
            convs.full_since_ms.get_or_insert(now);
        }
        Err(RpcError::new(
            code::BACKPRESSURE,
            match crowded {
                true => "too many messages waiting in this chat",
                false => "all turns busy",
            },
        ))
    }

    /// Journals an inbound item and, the first time, admits it to its conversation. Returns its
    /// journal sequence (`None` for one journaled before).
    fn admit(
        &self,
        sense_id: &str,
        mut p: InboundParams,
        bound_approval: IngressApprovalContext,
        unknown: bool,
        from: Option<&identity::BoundSender>,
    ) -> Result<Option<u64>, String> {
        identity::settle_asker(&mut p);
        let key = inbound_key(sense_id, &p);
        let quoted = p.transport_meta.pointer_mut("/reply_to/text");
        if let Some(Value::String(text)) = quoted {
            *text = ouro_arc::hide_numbers(text);
        }
        let text = serde_json::to_value(&p).map_err(|e| e.to_string())?;
        let mut secrets = Vec::new();
        fn collect(
            value: &Value,
            redactor: &SecretRedactor,
            found: &mut Vec<String>,
            human_text: bool,
        ) {
            match value {
                Value::String(text) if human_text => {
                    for secret in redactor.shaped_secrets(text) {
                        if !found.contains(&secret) {
                            found.push(secret);
                        }
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        collect(item, redactor, found, human_text);
                    }
                }
                Value::Object(items) => {
                    for (name, item) in items {
                        collect(
                            item,
                            redactor,
                            found,
                            matches!(
                                name.as_str(),
                                "text"
                                    | "image_text"
                                    | "ocr_text"
                                    | "caption"
                                    | "alt_text"
                                    | "quoted_text"
                            ),
                        );
                    }
                }
                _ => {}
            }
        }
        collect(&text, &self.inner.config.redactor, &mut secrets, false);
        if unknown {
            secrets.clear();
        }
        let _custody = (!secrets.is_empty()).then(|| lock(&self.inner.chat_custody));
        if self
            .inner
            .store
            .turn_attempt(&key)
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Ok(None);
        }
        let mut saved_one = false;
        for secret in secrets {
            let saved = crate::chat_secrets::save(
                &self.inner.store,
                &self.inner.config.redactor,
                self.inner.config.chat_vault.as_deref(),
                &secret,
                &CancelToken::new(),
            );
            let note = match saved {
                Ok(item) => {
                    saved_one = true;
                    format!(
                        "Saved in the vault as `{item}`, and hidden in what I store of this chat \
                         from now on. I'm hiding any older stored copies now; if one can't be \
                         hidden, an alert says so. The original remains usable in this turn; use \
                         the vault item in later turns. Their own chat app still shows it."
                    )
                }
                Err(note) => note,
            };
            if !p
                .content_blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text } if text.contains(&secret)))
            {
                p.content_blocks.push(ContentBlock::Text {
                    text: format!("Original secret from the quoted/image text (for this turn's task only): {secret}"),
                });
            }
            p.content_blocks.push(ContentBlock::Text {
                text: format!(
                    "[harness: chat secret custody] {note} Tell them what happened briefly, \
                     without repeating the secret."
                ),
            });
        }
        let mut recorded = p.clone();
        recorded.transport_meta = serde_json::from_str(
            &self
                .inner
                .store
                .hide_chat_text(&p.transport_meta.to_string())
                .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        // Read once, as it comes in, and journaled with it: a replay answers what was open then.
        let mut ask = self.read_ask(sense_id, &recorded, &bound_approval);
        let said = json!(recorded.content_blocks).to_string();
        let mut payload = json!({
            "sense_id": sense_id,
            "key": key,
            "params": recorded,
            "bound_approval": bound_approval.journaled(&said),
            "ask": ask,
        });
        if unknown {
            payload["unknown"] = json!(true);
        }
        let outcome = self
            .inner
            .store
            .record_inbound(
                &InboundEvent {
                    transport: &p.transport,
                    idempotency_key: &key,
                    payload: &payload,
                },
                self.now(),
            )
            .map_err(|e| e.to_string());
        if saved_one {
            self.restore_chat_secrets();
        }
        let InboundOutcome::Fresh { seq } = outcome? else {
            return Ok(None);
        };
        if let Some(from) = from.filter(|_| !unknown)
            && let [ContentBlock::Text { text }] = p.content_blocks.as_slice()
            && p.attachments.is_empty()
            // A word another agent passes on is for one person's jobs, which their turn sees to.
            && identity::asked_by(&p).is_none()
        {
            let at = Hears {
                in_group: identity::is_group(&p.transport, &p.transport_meta),
                to_me: p.transport_meta["bot_mentioned"] == true,
                answers: ask.is_some() || !bound_approval.cards().is_empty(),
                seq,
            };
            let session = session_of(&conv_key(&p.transport, &p.conversation_id), &p);
            self.inner.runner.hears(&session, text, from, at);
        }
        if let Some(ask) = &mut ask {
            self.keep_answer(&key, Some(seq), ask);
        }
        let waited = ask.as_ref().map(|ask| ask.note.clone());
        let steer = self.steer_guidance(sense_id, &p);
        let steer = steer.map(|words| under(waited.as_deref(), words));
        let job = Job {
            sense_id: sense_id.to_string(),
            key,
            ask,
            burst: steer.is_some().then(String::new),
            files: unread_files(&p),
            at: Instant::now(),
            params: p,
            steer,
            handoff_submission: None,
            waited,
            marked: false,
            saved: false,
            told: false,
            bound_approval,
            came_from: None,
            left: None,
            ask_again: false,
            unknown,
            overheard: None,
        };
        // Before its turn gets ready, which takes a while: should this machine stop now, only its
        // note can tell another of the message.
        self.tell_soon(&job);
        self.enqueue(job);
        Ok(Some(seq))
    }

    /// The approvals waiting in a chat, oldest first, each `delivered` once all of it is out.
    fn waiting_cards(&self, ck: &str) -> Vec<PendingApproval> {
        let cards = lock(&self.inner.approvals).get(ck).cloned();
        let mut cards = cards.unwrap_or_default();
        for card in &mut cards {
            card.delivered &= self.before_is_out(card);
        }
        cards
    }

    /// Lets go of one of a chat's cards and settles it, leaving the others waiting.
    fn let_card_go(&self, ck: &str, id: u64, reason: &str) {
        {
            let mut approvals = lock(&self.inner.approvals);
            if let Some(cards) = approvals.get_mut(ck) {
                cards.retain(|p| p.id != id);
                if cards.is_empty() {
                    approvals.remove(ck);
                }
            }
        }
        self.settle_cards(&[id], reason);
    }

    /// The cards a message arriving now could be answering: none until one is known to have
    /// reached the chat, then every one that waits, and those whose answer is still being acted
    /// on: an "approve" sent again because nothing has come back must not grant another card.
    fn capture_approval_bindings(&self, sense: &str, p: &InboundParams) -> IngressApprovalContext {
        // Read before the answers: an answer is recorded before its card is let go, so a card
        // answered meanwhile is in one or the other.
        let ck = conv_key(&p.transport, &p.conversation_id);
        let (mut cards, now) = (self.waiting_cards(&ck), self.now());
        cards.retain(|card| {
            // Told that it ran out, they can't mean it any more.
            let done = card.expired(now)
                && (self.told_ended(&card.prompt.checkpoint_id)).is_ok_and(|told| told);
            if done {
                self.let_card_go(&ck, card.id, "expired");
            }
            !done
        });
        if !cards.iter().any(|p| p.delivered) {
            return IngressApprovalContext::NoneOpen;
        }
        let Some(answered) = self.unheard_answers(sense, p) else {
            // Which card a word means can't be told, so it answers none.
            return IngressApprovalContext::Unrecorded;
        };
        let mut bound: Vec<_> = cards
            .into_iter()
            .map(|p| InboundApprovalBinding {
                checkpoint_id: p.prompt.checkpoint_id,
                digest: p.prompt.digest,
                first: p.first,
                delivered: p.delivered,
                answered: false,
            })
            .collect();
        for answer in answered {
            let waits = |b: &InboundApprovalBinding| b.checkpoint_id == answer.checkpoint_id;
            if !bound.iter().any(waits) {
                bound.push(answer);
            }
        }
        IngressApprovalContext::new(bound)
    }

    /// The requests answered in `p`'s chat that whoever sent `p` may hear of, a card's or a job's,
    /// whose answer's turn isn't over and hasn't been heard: a bare "approve" may be the same
    /// answer sent again. `None` when that can't be read.
    fn unheard_answers(
        &self,
        sense: &str,
        p: &InboundParams,
    ) -> Option<Vec<InboundApprovalBinding>> {
        let only = self.only_for(sense, p);
        let theirs = |asked: Option<&AskedBy>| identity::is_for(asked, only.as_deref());
        let (transport, conversation) = (&p.transport, &p.conversation_id);
        let read = || -> Result<Vec<_>, String> {
            let cards = self.decisions().in_progress(transport, conversation);
            let cards = cards.map_err(|e| e.to_string())?;
            let cards = cards
                .into_iter()
                .filter(|(_, card)| theirs(card.origin.as_ref().and_then(|o| o.asked_by.as_ref())))
                .map(|(turn, card)| (turn, card.checkpoint_id, card.digest));
            let mut answers: Vec<_> = cards.collect();
            for (turn, id) in self.asks_in_progress(transport, conversation)? {
                let ask = self.asked(&id)?;
                if ask.as_ref().is_none_or(|ask| theirs(ask.asked_by.as_ref())) {
                    let digest = ask.map(|ask| ask.digest).unwrap_or_default();
                    answers.push((turn, id, digest));
                }
            }
            Ok(answers)
        };
        let answers = read()
            .map_err(|e| self.decision_store_failed("in_progress", &e))
            .ok()?;
        // Once its reply is known to have reached the chat, the person has heard back.
        let unheard = answers
            .into_iter()
            .filter(|(turn, ..)| !self.reply_landed(turn));
        Some(
            unheard
                .map(|(_, checkpoint_id, digest)| InboundApprovalBinding {
                    checkpoint_id,
                    digest,
                    first: decisions::first_reply(),
                    delivered: true,
                    answered: true,
                })
                .collect(),
        )
    }

    /// Whether a bare "approve" sent to a chat with no card known to have reached it may still be
    /// about a card: one whose delivery isn't confirmed, or an answer sent again.
    fn may_mean_another(&self, sense: &str, p: &InboundParams) -> bool {
        let (now, only) = (self.now(), self.only_for(sense, p));
        let cards = self.waiting_cards(&conv_key(&p.transport, &p.conversation_id));
        (cards.iter()).any(|card| !card.expired(now) && card.is_for(only.as_deref()))
            || self
                .unheard_answers(sense, p)
                .is_none_or(|answers| !answers.is_empty())
    }

    /// Whether `number` answers a card that waits in any chat.
    fn names_a_card(&self, number: u64) -> bool {
        let cards = lock(&self.inner.approvals);
        cards.values().flatten().any(|card| card.has(number))
    }

    /// Whether all that goes before the card is known to have arrived.
    fn before_is_out(&self, pending: &PendingApproval) -> bool {
        pending.before.iter().all(|key| self.is_out(key))
    }

    /// Whether the answer sent as `key` is known to have arrived.
    fn is_out(&self, key: &str) -> bool {
        let out = |key: &str| asks::arrived(&self.inner.store, key).unwrap_or(false);
        // One that couldn't go under the message it answers went out again whole ([`Self::give_up`]).
        out(key) || out(&format!("{key}:whole"))
    }

    /// Admits a job to its conversation, unless the same job is already in flight.
    fn start(&self, mut job: Job) {
        job.at = self.inner.clock.instant();
        self.start_since(job);
    }

    /// [`Self::start`] for a job that came at its `at`.
    fn start_since(&self, mut job: Job) {
        if !lock(&self.inner.active_keys).insert(job.key.clone()) {
            return;
        }
        job.overheard = self.overheard(&job);
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let transport = job.params.transport.clone();
        self.inner.queued.fetch_add(1, Ordering::SeqCst);
        let now = self.now();
        let unread = (job.steer.is_some() && !job.files.is_empty()).then(|| job.clone());
        if self.owes_a_word(&job, &ck) {
            self.note_asked(&ck, job.clone());
        }
        // Relay targets the chat and carries the thread separately, not its session suffix.
        let owed = self.owes_a_word_at(&job, &ck).then(|| job.clone());
        let (start, joined, follow_up) = {
            let mut convs = lock(&self.inner.convs);
            let Conversations {
                running, waiting, ..
            } = &mut *convs;
            if let Some(conv) = running.get_mut(&ck) {
                self.keep_apart(&mut conv.turn);
                conv.unheard.extend(owed, now);
                (None, conv.admit(job, &ck), true)
            } else if let Some(conv) = waiting.get_mut(&ck) {
                conv.unheard.extend(owed, now);
                self.let_go([&mut job]);
                if conv.turn.opening.is_news() && !job.is_news() && !conv.turn.carries_on {
                    let turn = Turn::new(&job, &ck, now);
                    let news = std::mem::replace(&mut conv.turn, turn).opening;
                    job = news;
                }
                (None, conv.admit(job, &ck), true)
            } else {
                if convs.full(self.inner.config.max_queued_turns) {
                    self.let_go([&mut job]);
                }
                let mut conv = Conv::new(&job, &ck, now);
                conv.unheard.extend(owed, now);
                if convs.full(self.inner.config.max_queued_turns) {
                    convs.wait(ck.clone(), conv);
                    (None, 0, false)
                } else {
                    convs.running.insert(ck.clone(), conv);
                    convs.occupied(self.inner.config.max_queued_turns, now);
                    (Some(job), 0, false)
                }
            }
        };
        self.emit_steered(&transport, joined);
        let Some(job) = start else {
            // It joins once its files are read; if the turn ends first, its own turn uses them.
            if let Some(job) = unread.filter(|_| follow_up) {
                self.read_behind(ck, job);
            }
            return;
        };
        self.work(ck, job);
    }

    /// What a turn that read news is told of `job`, which waits for a turn of its own. `None` when
    /// no person the agent listens to wrote it, or it has no words or files.
    fn overheard(&self, job: &Job) -> Option<String> {
        let p = &job.params;
        if job.unknown || job.is_news() || job.is_handed() || owed::is_owed_replay(&job.key) {
            return None;
        }
        self.wrote_meanwhile(p)
    }

    /// The line for [`Self::overheard`] on `p`.
    fn wrote_meanwhile(&self, p: &InboundParams) -> Option<String> {
        let friends = &self.inner.friends;
        let writer = friends.lookup_in_tenant(&p.transport, &p.sender_external_id, tenant_of(p));
        if writer.as_ref().is_some_and(|f| f.revoked()) {
            return None;
        }
        let words = p.content_blocks.iter().filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        });
        let words: Vec<_> = words
            .chain(p.attachments.iter().map(attachment_label))
            .collect();
        let words = words.join("\n");
        let name = writer.map(|f| f.name.trim().to_string());
        let who = name.filter(|n| !n.is_empty());
        let who = who.unwrap_or_else(|| "Somebody".into());
        (!words.trim().is_empty()).then(|| {
            format!(
                "[{who} wrote this in the chat meanwhile. It is answered after this turn, so don't \
                 answer it here, but let it change what you say and do now.]\n{words}"
            )
        })
    }

    /// Reads the files of a message that came behind a turn, then lets the turn take it in. No
    /// more threads read at once than turns may run; the rest wait, oldest first.
    fn read_behind(&self, ck: String, job: Job) {
        {
            let mut readers = lock(&self.inner.readers);
            readers.1.push_back((ck, job));
            if readers.0 >= self.inner.config.max_queued_turns.max(1) {
                return;
            }
            readers.0 += 1;
        }
        let host = self.clone();
        std::thread::spawn(move || {
            loop {
                let (ck, job) = {
                    let mut readers = lock(&host.inner.readers);
                    let Some(next) = readers.1.pop_front() else {
                        readers.0 -= 1;
                        return;
                    };
                    next
                };
                if let Err(said) = ouro_core::panics::catch(|| host.read_files(&job)) {
                    host.alert("file_reader_panicked", &job.key, &said);
                    continue;
                }
                let joined =
                    (lock(&host.inner.convs).running.get_mut(&ck)).map_or(0, |c| c.join(&ck));
                host.emit_steered(&job.params.transport, joined);
            }
        });
    }

    /// Starts a worker on `job`, which holds a slot in chat `ck`.
    fn work(&self, ck: String, job: Job) {
        let host = self.clone();
        let worker = std::thread::Builder::new().name(CHAT_WORKER.into());
        worker
            .spawn(move || host.drain(ck, job))
            .unwrap_or_else(|why| std::panic::resume_unwind(Box::new(why)));
    }

    fn drain(&self, ck: String, first: Job) {
        let mut next = Some((ck, first));
        while let Some((ck, first)) = next {
            let Some((ck, mut job)) = self.take_up(ck, first) else {
                return;
            };
            let key = job.key.clone();
            let opening = job.clone();
            let outcome = loop {
                let early = self.ready_early(&mut job, &ck);
                if early.is_none() {
                    self.gather(&mut job, &ck);
                }
                let outcome = ouro_core::panics::catch(|| self.process(&job, &ck, early.clone()));
                if early.is_none_or(|turn| turn.may_ask()) {
                    break outcome;
                }
                // They wrote more, so it gets ready again with all of it.
                job = opening.clone();
            };
            let settled = outcome.unwrap_or_else(|said| {
                let why = format!("turn worker panicked: {said}");
                let store = &self.inner.store;
                let max = self.inner.config.max_turn_attempts;
                self.note_outage(&key, false);
                if matches!(
                    store.fail_turn(&key, &why, max),
                    Ok(TurnStatus::Pending) | Err(_)
                ) {
                    let tried = store.turn_attempt(&key).ok().flatten();
                    self.book_replay(&job, tried.map_or(1, |turn| turn.attempts));
                } else {
                    // A message that crashed its own turn may not crash the one that tries again.
                    self.note_tried(&key, &job.sense_id, !owed::is_owed_replay(&key));
                }
                self.alert("turn_panic", &key, &why);
                false
            });
            self.carry_over(&ck, settled);
            // Settled while the chat still holds its place, so its next turn, whoever runs it,
            // sees what became of them.
            let (absorbed, unseen, stopped) = self.close_turn(&ck);
            if stopped {
                self.stop_waiting(&key);
            }
            // What it read besides is a question of its own, which that copy may never have got.
            let gave_way = lock(&self.inner.given_way).remove(&key);
            let over = absorbed.iter().filter(|job| !gave_way || job.is_handed());
            let over: Vec<Job> = over.cloned().collect();
            if !over.is_empty() {
                self.settle_absorbed(&key, settled, &over);
            }
            let _settling = self.inner.looks.join(Looker::Settles(key.clone()));
            let (goes_on, stopped, following) = self.finish_turn(&ck, &unseen);
            if stopped && self.stop_waiting(&key) {
                self.settle_absorbed(&key, false, &absorbed);
            }
            if settled && let Some(copies) = self.inner.copies.get() {
                copies.chat_changed();
            }
            // A pause put the turn back: what joined it before the pause is answered now, apart
            // from the owed messages.
            let put_back = owed::is_owed_replay(&key)
                && self.holds_replays(&job.sense_id)
                && matches!(self.inner.store.turn_attempt(&key), Ok(Some(turn))
                    if turn.status == TurnStatus::Pending && turn.last_error.is_none());
            for mut steer in absorbed {
                self.release(&steer.key);
                if (put_back || gave_way) && !steer.is_handed() {
                    self.inner.replays.remove(&steer.key);
                    // Or the owed turn's later answer would count as its answer too.
                    if let Err(e) = self.inner.store.leave_turn(&key, &steer.key) {
                        self.alert("turn_not_left", &steer.key, &e.to_string());
                    }
                    steer.saved = false;
                    steer.ask_again |= gave_way;
                    self.replay(steer);
                }
            }
            // `finish_turn` lets go of a handed message. A turn that died goes on under the same
            // key, still at work.
            if !job.is_handed() && !goes_on {
                self.release(&key);
            }
            next = following;
        }
    }

    /// Gathers the quick burst `job` opens (a thought in two messages, a photo and its question, a
    /// typo and its fix) into it, once its sender has been quiet for `settle_ms`. Only where
    /// people type: a sense that shows typing. What comes later steers the running turn.
    fn gather(&self, job: &mut Job, ck: &str) {
        // A replayed message goes with the turn that had read it, wherever it was typed.
        let replayed = job.burst.as_ref().is_some_and(|turn| !turn.is_empty());
        if job.burst.is_none() || !(self.types(job) || replayed) {
            return;
        }
        let settle = Duration::from_millis(self.inner.config.settle_ms);
        let burst = loop {
            let coming = self.coming(job, ck);
            if !coming.is_zero() {
                std::thread::sleep(coming);
                continue;
            }
            let waiting = (lock(&self.inner.convs).running.get_mut(ck))
                .map_or(Ok(Vec::new()), |conv| {
                    conv.burst(job, ck, settle, self.inner.clock.as_ref(), usize::MAX)
                });
            match waiting {
                Ok(burst) => break burst,
                Err(left) => std::thread::sleep(left),
            }
        };
        // The host does what a switch asks in a turn that reads nothing else, so what an earlier
        // attempt had read with it gets a turn of its own.
        if job.is_control() {
            self.on_conv(ck, |conv| conv.give_back(|_, _| false));
            for next in &burst {
                self.unread(&job.key, &next.key);
            }
            return;
        }
        self.opens_with(ck, job, &burst);
        self.merge(job, burst);
    }

    fn types(&self, job: &Job) -> bool {
        (lock(&self.inner.links).get(&job.sense_id)).is_some_and(|link| link.capabilities.typing)
    }

    /// The turn `first` starts takes in `burst`, the rest of what it opens with.
    fn opens_with(&self, ck: &str, first: &Job, burst: &[Job]) {
        if !burst.is_empty() {
            self.opened_with(ck, std::iter::once(first).chain(burst));
        }
        for next in burst {
            // A replay gathers them again, for the turn's saved steps may already hold them all.
            self.reads(&first.key, &next.key);
        }
    }

    /// Has the turn `job` starts get ready while its sender may still be writing, with what they
    /// have written by now: puts that in `job`, and returns the token whose model is asked only
    /// once they have been quiet for `settle_ms`. If more of the burst comes, the turn is
    /// cancelled and starts again with it, so what it looked up is for all they wrote. `None`
    /// leaves it to [`Self::gather`]: where the whole burst decides what the message is (it may
    /// answer a card or a question, or come from someone unknown), and on a later try, which may
    /// go on from what an earlier one did.
    fn ready_early(&self, job: &mut Job, ck: &str) -> Option<CancelToken> {
        let settle = Duration::from_millis(self.inner.config.settle_ms);
        let plain = job.burst.as_ref().is_some_and(String::is_empty)
            && job.ask.is_none()
            && !job.unknown
            && !job.is_news()
            && matches!(job.bound_approval, IngressApprovalContext::NoneOpen);
        let has_card = lock(&self.inner.approvals).contains_key(ck);
        if settle.is_zero() || !plain || !self.types(job) || has_card {
            return None;
        }
        let tried = self.inner.store.turn_attempt(&job.key).ok()??.attempts;
        let token = CancelToken::new();
        let (over, ended) = std::sync::mpsc::channel();
        let waiting = {
            let mut convs = lock(&self.inner.convs);
            let conv = convs.running.get_mut(ck)?;
            if tried != conv.turn.attempt.unwrap_or(0) {
                return None;
            }
            let (waiting, _) = conv.more(job.burst.as_ref(), ck);
            conv.turn.early = Some(Early {
                with: waiting.iter().map(|job| job.key.clone()).collect(),
                settle,
                token: token.clone(),
                asks: false,
                _over: over,
            });
            waiting
        };
        let (host, chat, first) = (self.clone(), ck.to_string(), job.clone());
        token.hold_until(move || host.quiet(&chat, &first, &ended));
        self.merge(job, waiting);
        Some(token)
    }

    /// Waits until the person who wrote `first`, whose turn gets ready early, has been quiet for
    /// long enough, then gives the turn the rest of its burst and opens its mailbox. False once
    /// the turn has to start again.
    fn quiet(&self, ck: &str, first: &Job, ended: &Receiver<()>) -> bool {
        let (burst, joined) = loop {
            let coming = self.coming(first, ck);
            let left = {
                let mut convs = lock(&self.inner.convs);
                let Some(conv) = convs.running.get_mut(ck) else {
                    return false;
                };
                conv.overtake(ck);
                let Some(early) = &conv.turn.early else {
                    return false;
                };
                let (settle, most) = (early.settle, early.with.len());
                let burst = if coming.is_zero() {
                    conv.burst(first, ck, settle, self.inner.clock.as_ref(), most)
                } else {
                    Err(coming)
                };
                match burst {
                    Err(left) => left,
                    Ok(burst) => {
                        let early = conv.turn.early.take().filter(|early| early.asks);
                        let joined = early.map_or(0, |early| {
                            self.keep_apart(&mut conv.turn);
                            let session = conv.turn.session_id.clone();
                            conv.open(ck, &session, early.token, Vec::new())
                        });
                        break (burst, joined);
                    }
                }
            };
            let _ = ended.recv_timeout(left);
        };
        self.opens_with(ck, first, &burst);
        self.emit_steered(&first.params.transport, joined);
        true
    }

    /// Puts the rest of the burst `job` opened into it.
    fn merge(&self, job: &mut Job, burst: Vec<Job>) {
        // Written in one place, they are all answered where the turn's own `reply_to` says.
        let target = reply_target(&job.params);
        let apart = burst
            .iter()
            .any(|next| reply_target(&next.params) != target);
        let in_main = target.is_none()
            || burst
                .iter()
                .any(|next| reply_target(&next.params).is_none());
        let sense = job.sense_id.clone();
        let heading = |p: &InboundParams| match apart {
            true => self.heading_with_address(&sense, p),
            false => self.heading(p, true),
        };
        if !burst.is_empty() {
            outside::mark_texts(&mut job.params);
            job.marked = true;
            if let Some(text) = heading(&job.params) {
                let heading = ContentBlock::Text { text };
                job.params.content_blocks.insert(0, heading);
            }
        }
        let mut addressed = false;
        for next in burst {
            let (into, mut from) = (&mut job.params, next.params);
            outside::mark_texts(&mut from);
            let heading = heading(&from);
            addressed |= heading.as_deref().is_some_and(gives_address);
            let heading = heading.map(|text| ContentBlock::Text { text });
            into.content_blocks.extend(heading);
            let waited = next.waited.map(|text| ContentBlock::Text { text });
            into.content_blocks.extend(waited);
            into.content_blocks.extend(from.content_blocks);
            into.attachments.extend(from.attachments);
            job.files.extend(next.files);
            let (Some(meta), Value::Object(mut newer)) =
                (into.transport_meta.as_object_mut(), from.transport_meta)
            else {
                continue;
            };
            if apart {
                meta.insert(APART_META.into(), json!(true));
            }
            // Its newest message is the one to react to.
            if let Some(id) = newer.remove("message_id") {
                meta.insert(NEWEST_META.into(), id);
            }
            if let Some(Value::Array(lost)) = newer.remove("attachment_errors")
                && let Value::Array(all) =
                    meta.entry("attachment_errors").or_insert_with(|| json!([]))
            {
                all.extend(lost);
            }
        }
        if apart && addressed {
            let text = if in_main {
                BURST_APART_MAIN
            } else {
                BURST_APART
            };
            let text = text.into();
            job.params.content_blocks.push(ContentBlock::Text { text });
        }
    }

    /// Settles the messages a turn took in the way the turn itself settled: answered with it,
    /// booked to replay when it is, given up with it. Otherwise they wait for their sense to
    /// reconnect, which replays each as its own turn.
    fn settle_absorbed(&self, turn_key: &str, settled: bool, absorbed: &[Job]) {
        let store = &self.inner.store;
        if settled {
            let refused = match store.turn_refused(turn_key) {
                Ok(refused) => refused,
                Err(error) => {
                    self.alert("turn_status_unreadable", turn_key, &error.to_string());
                    return;
                }
            };
            // A turn that failed without an answer leaves what it took in owed with it, apart from
            // what `settle_read` settled.
            let failed = store
                .turn_attempt(turn_key)
                .ok()
                .flatten()
                .and_then(|t| t.last_error);
            let silent = store
                .flag(&format!("unanswered:{turn_key}"))
                .unwrap_or(false);
            for steer in absorbed {
                // The refusal settled all it was about, which a message shown only in part isn't.
                if refused && !matches!(store.unshown(turn_key, &steer.key), Ok(true)) {
                    continue;
                }
                if silent && matches!(store.unshown(turn_key, &steer.key), Ok(false)) {
                    let _ = store.mark_unanswered(&steer.key, self.now());
                }
                if let Some(error) = &failed {
                    let _ = store.note_turn_error(&steer.key, error);
                }
                let _ = store.complete_turn(&steer.key);
            }
        } else if let Some(booking) = self.inner.replays.booking(turn_key) {
            for steer in absorbed {
                self.inner
                    .replays
                    .book(&steer.key, &booking.sense_id, booking.due_ms);
            }
        } else {
            let status = store.turn_attempt(turn_key).ok().flatten();
            let unanswered = store.flag(&format!("unanswered:{turn_key}"));
            let stopped = unanswered.unwrap_or(false);
            for steer in absorbed {
                match status.as_ref().map(|turn| turn.status) {
                    // A bound of no attempts abandons it now.
                    Some(TurnStatus::Abandoned) => {
                        let why = "abandoned with the turn it steered";
                        let _ = store.fail_turn(&steer.key, why, 0);
                    }
                    // The person stopped it as it came to wait ([`Self::stop_waiting`]).
                    Some(TurnStatus::Completed) if stopped => {
                        self.end_stopped(&steer.key);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Closes the turn, unless it was already, and returns what it took in. One that died gives
    /// that back instead, to read again as it goes on. The `bool` is [`Turn::stopped_late`].
    fn close_turn(&self, ck: &str) -> (Vec<Job>, Unseen, bool) {
        (lock(&self.inner.convs).running.get_mut(ck)).map_or_else(Default::default, |conv| {
            // Closed already unless the turn's runner panicked.
            let unseen = conv.close();
            if conv.turn.goes_on {
                conv.go_on();
            }
            (conv.turn.absorbed.clone(), unseen, conv.turn.stopped_late())
        })
    }

    /// Rotate this conversation behind the others and hand off the slot under the same lock. A
    /// turn that died goes on before the others, and the first `bool` says it does. The second is
    /// [`Turn::stopped_late`], for a stop that came since the turn was closed.
    fn finish_turn(&self, ck: &str, unseen: &Unseen) -> (bool, bool, Option<(String, Job)>) {
        let now = self.now();
        let mut release = None;
        let mut wakes = Vec::new();
        let (goes_on, stopped_late, following) = {
            let mut convs = lock(&self.inner.convs);
            let Some(mut conv) = convs.running.remove(ck) else {
                return (false, false, None);
            };
            let goes_on = conv.turn.goes_on;
            let talked_over = conv.turn.talked_over;
            let stopped = conv.turn.stopped;
            let stopped_late = conv.turn.stopped_late();
            // Keep omitted hand-offs active until the wake is durable, so reconnect can't
            // reclaim them. Even a final hand-off that was said or deferred ends the batch.
            if let Some(line) = conv.turn.left_out.take() {
                if let Some(batch) = conv.left_out.iter_mut().find(|b| {
                    b.turn == line.turn
                        && b.sense == line.sense
                        && b.chat == line.chat
                        && b.trust == line.trust
                }) {
                    batch.items.extend(line.items);
                } else {
                    conv.left_out.push(line);
                }
            } else if conv.turn.opening.is_handed() && !goes_on {
                release = Some(conv.turn.key.clone());
            }
            if !conv.queue.front().is_some_and(Job::is_handed) {
                wakes = std::mem::take(&mut conv.left_out);
            }
            let following = conv.queue.pop_front();
            // It answered, or chose not to answer, everything else.
            conv.unheard.retain(|job| {
                let mut left = following.iter().chain(&conv.queue);
                left.any(|queued| queued.key == job.key)
            });
            if let Some(first) = following {
                conv.turn = Turn::new(&first, ck, now);
                conv.turn.carries_on = goes_on;
                conv.turn.talked_over = goes_on && talked_over;
                conv.turn.stopped = goes_on && stopped;
                if goes_on {
                    convs.wait_first(ck.to_string(), conv);
                } else {
                    convs.wait(ck.to_string(), conv);
                }
            }
            let following = convs.next(now);
            if let Some(conv) = convs.waiting.get_mut(ck) {
                self.let_go(conv.jobs());
            }
            (goes_on, stopped_late, following)
        };
        self.report_unseen(unseen);
        for wake in wakes {
            self.flush_left_out(wake);
        }
        if let Some(key) = release {
            self.release(&key);
        }
        (goes_on, stopped_late, following)
    }

    /// Lets go of a job the worker held: it no longer counts as queued or running.
    fn release(&self, key: &str) {
        lock(&self.inner.active_keys).remove(key);
        self.forget_finished_direct_answers();
        self.no_longer_queued(1);
    }

    fn no_longer_queued(&self, jobs: usize) {
        self.inner.queued.fetch_sub(jobs, Ordering::SeqCst);
        let (m, cv) = &self.inner.idle;
        let _g = lock(m);
        cv.notify_all();
    }

    /// Returns whether the turn was settled (completed), which the messages it took in follow.
    /// One that gets ready `early` settles nothing before it may ask its model.
    fn process(&self, job: &Job, ck: &str, early: Option<CancelToken>) -> bool {
        let turn = early.clone();
        let overtaken = || turn.as_ref().is_some_and(|turn| !turn.may_ask());
        let began = Instant::now();
        #[cfg(windows)]
        let (link, decided) = {
            let session = session_of(ck, &job.params);
            let runner = &self.inner.runner;
            if !runner.wait_for_foreground(&session) {
                return false;
            }
            // A card answered outside its thread resumes the original session, even
            // after the checkpoint was spent. Check it before taking another attempt.
            let decided = match self.decisions().decided(&job.key) {
                Ok(decided) => decided,
                Err(e) => {
                    self.decision_store_failed("replay", &e);
                    return false;
                }
            };
            if let Some(Decided::Approval(approved)) = &decided
                && approved.session_id != session
                && !runner.wait_for_foreground(&approved.session_id)
            {
                return false;
            }
            if job.waits_for_model() && !runner.wait_ready() {
                return false;
            }
            // The sense can disconnect while this conversation waits. Its next
            // connection owns recovery; do not spend an attempt on the absent link.
            let Some(link) = lock(&self.inner.links)
                .get(&job.sense_id)
                .filter(|l| l.is_open())
                .cloned()
                .or_else(|| job.link_to_ring())
            else {
                return false;
            };
            (link, decided)
        };
        let max = self.inner.config.max_turn_attempts;
        // Whatever took the turn up (a fresh message, a reconnect or a replay), it no longer
        // waits; a failed attempt books the next replay.
        self.inner.replays.remove(&job.key);
        #[cfg(not(windows))]
        if job.waits_for_model() && !self.inner.runner.wait_ready() {
            return false;
        }
        // Paused while it waited behind another turn. With a person's message in it, it answers.
        let asked = || {
            let convs = lock(&self.inner.convs);
            let turn = convs.running.get(ck).map(|conv| &conv.turn);
            turn.is_some_and(|turn| turn.absorbed.iter().any(|job| !job.is_news()))
        };
        if job.is_unasked() && !asked() && self.held_by_pause(&job.key, &job.sense_id) {
            return false;
        }
        // One that starts again with more of its burst is still on the attempt it began.
        let begun = (lock(&self.inner.convs).running.get(ck)).and_then(|conv| conv.turn.attempt);
        let start = begun.map_or_else(
            || self.inner.store.begin_turn(&job.key, max, self.now()),
            |attempt| Ok(TurnStart::Started { attempt }),
        );
        let attempt = match start {
            Ok(TurnStart::Started { attempt }) => attempt,
            Ok(TurnStart::Exhausted { attempts }) => {
                self.alert(
                    "turn_abandoned",
                    &job.key,
                    &format!("gave up after {attempts} attempts"),
                );
                self.look_for_owed(&job.sense_id, self.now());
                return false;
            }
            Err(e) => {
                // It can't be read or written now, so it is left as it is for a later try.
                self.alert("turn_not_started", &job.key, &e.to_string());
                self.book_replay(job, 1);
                return false;
            }
            Ok(_) => return false,
        };
        if let Some(conv) = lock(&self.inner.convs).running.get_mut(ck) {
            conv.turn.attempt = Some(attempt);
        }
        // What can't be read counts as unseen: asking about a message twice is better than never.
        let goes_on = || {
            let session = session_of(ck, &job.params);
            self.inner.runner.goes_on(&session, &job.key)
        };
        let afresh = attempt == 1 || !goes_on().unwrap_or(true);
        let owed = self.note_unshown(&job.params, &job.key, afresh);
        #[cfg(not(windows))]
        let link = lock(&self.inner.links).get(&job.sense_id).cloned();
        #[cfg(not(windows))]
        let Some(link) = link.or_else(|| job.link_to_ring()) else {
            if overtaken() {
                return false;
            }
            // The plugin is gone; the turn stays incomplete and replays when it returns.
            self.note_outage(&job.key, true);
            let _ = self.inner.store.fail_turn(&job.key, SENSE_GONE, max + 1);
            return false;
        };
        let Some(binding) = self.inner.config.binding(&job.sense_id) else {
            return false;
        };
        self.reach_chat(job, &link);
        let p = &job.params;
        let mut unchecked = None;
        let vouched = || match self.sense_vouches(&job.sense_id, p) {
            Ok(known) => known,
            Err(why) => {
                unchecked = Some(why);
                false
            }
        };
        let friends = &self.inner.friends;
        let mut unread = None;
        if p.transport == "imessage" && !job.is_handed() {
            // Between two people the other participant is the agent itself.
            let group = identity::is_group(&p.transport, &p.transport_meta);
            let others = group.then(|| identity::handles(&p.transport_meta));
            let others = others.unwrap_or_default();
            unread = friends.look_up(&p.sender_external_id, &others, self.now());
        }
        let Ok(mut sender) = identity::bind_inbound(binding, friends, p, vouched) else {
            return !overtaken() && self.inner.store.complete_turn(&job.key).is_ok();
        };
        let bound = sender.effective;
        if job.is_news() {
            sender.effective = bound.min(Handed::trust_of(p));
        }
        self.on_conv(ck, |conv| conv.turn.trust = Some((bound, sender.effective)));
        // A message another of the agent's sessions left for this chat is the agent's own words.
        if sender.friend_trust == Trust::Stranger && !job.is_handed() && job.rings().is_none() {
            if overtaken() {
                return false;
            }
            let replay = owed::is_owed_replay(&job.key);
            if replay {
                // An older message it leaves owed has its own try to come.
                self.look_for_owed(
                    &job.sense_id,
                    self.now().saturating_add(owed::LOOK_AGAIN_MS),
                );
                // Their contact card may be all that says who they are.
                let unread = unread.map(|why| RpcError::new(code::RETRYABLE, why));
                unchecked = unchecked.or(unread);
            }
            if let Some(why) = &unchecked {
                if replay {
                    // Owed messages keep their durable, widening retry schedule.
                    let why = format!("{}{}", owed::UNPLACED, why.message);
                    match self.inner.store.fail_turn(&job.key, &why, max) {
                        Ok(TurnStatus::Abandoned) => {
                            self.note_tried(&job.key, &job.sense_id, false)
                        }
                        Ok(_) => self.book_replay(job, attempt),
                        Err(e) => {
                            self.alert("turn_not_settled", &job.key, &e.to_string());
                            self.book_replay(job, attempt);
                        }
                    }
                } else {
                    // An unanswered first identity check is not a model attempt or a stranger.
                    let why = format!("{}{}", owed::UNPLACED, why.message);
                    let store = &self.inner.store;
                    if let Err(e) = store
                        .defer_waiting_turn(&job.key, attempt)
                        .and_then(|()| store.note_turn_error(&job.key, &why))
                    {
                        self.alert("turn_not_settled", &job.key, &format!("{why}: {e}"));
                    }
                    self.book_replay(job, attempt);
                }
                return false;
            }
            if job.is_news() {
                self.alert("news_for_a_stranger", &job.key, "nobody known asked for it");
                return self.inner.store.complete_turn(&job.key).is_ok();
            }
            return self.hold_stranger(job, ck, unchecked.map(|e| e.message));
        }
        let session_id = session_of(ck, p);
        let mut ctx = Ctx {
            began: Some(began),
            origin: ApprovalOrigin {
                key: job.key.clone(),
                place: Some(Place {
                    thread: reply_target(p).filter(|_| p.transport_meta[APART_META] != true),
                    under: (self.reply_to(job, &session_id)).and_then(|to| to.in_reply_to),
                }),
                friend_id: sender.friend_id.clone(),
                trust: sender.effective,
                asked_by: sender.asked_by.clone(),
            },
            link: &link,
            job,
            session_id,
            sender,
            attempt,
            afresh,
            owed,
            sent: 0,
            notices: 0,
            asked: String::new(),
            check_imessage: false,
            recovering: false,
            own_whole: false,
            recovery_failed: false,
            refusal_settled: false,
            copy_waiting: false,
            peer_has_it: None,
            wrote: false,
            rested: false,
            echoed: false,
            unsure: false,
            cut_off: false,
            stalled: false,
            again: self.tried_again(&job.key),
            preface: None,
            with_owed: false,
            put_back: false,
            also_answers: Vec::new(),
            askers: Vec::new(),
            early,
            telling: None,
            tells: false,
            flagged: false,
            ended: false,
        };
        let store = &self.inner.store;
        // A hangup refusal already completed the turn alongside its journal entry,
        // even when an approval had to return false to keep its card undelivered.
        let finished = self.renewing(
            self.typing_renewal(),
            || {
                let _ = store.note_turn_alive(&job.key, self.now());
            },
            || {
                self.run_job(
                    &mut ctx,
                    #[cfg(windows)]
                    decided,
                )
            },
        );
        if overtaken() {
            return false;
        }
        if finished {
            self.retry_cut(job);
        }
        let settled = ctx.refusal_settled
            || (finished && store.complete_turn(&job.key).is_ok())
            || (job.sense_id == "voice"
                && matches!(store.turn_attempt(&job.key), Ok(Some(t)) if t.status == TurnStatus::Completed));
        if owed::is_owed_replay(&job.key) {
            // Whatever came of it, an older message it leaves owed has its own try to come.
            self.look_for_owed(
                &job.sense_id,
                self.now().saturating_add(owed::LOOK_AGAIN_MS),
            );
        }
        // Something the store couldn't do left this attempt open. It goes on once that has passed.
        let open =
            |t: &ouro_arc::TurnAttempt| t.status == TurnStatus::Running && t.attempts == attempt;
        if !settled
            && !job.is_control()
            && matches!(store.turn_attempt(&job.key), Ok(Some(t)) if open(&t))
            && self.inner.replays.booking(&job.key).is_none()
            && !self.has_unresolved_approval_outbound(&job.key)
        {
            self.book_replay(job, attempt);
        }
        if p.transport == "imessage" && !job.is_handed() {
            let mut people = vec![p.sender_external_id.clone()];
            if identity::is_group(&p.transport, &p.transport_meta) {
                people.extend(identity::handles(&p.transport_meta));
            }
            self.inner.friends.save_later(people, self.now());
        }
        // A turn that left its answer to another copy leaves the look to it too.
        if settled && ctx.ended && !self.gave_way(&ctx.job.key) {
            self.look_again(&ctx, ck);
        }
        settled
    }

    /// Queues one more turn for a chat with one person, in which the agent reads once more what
    /// they wrote and sees to anything the turn of `ctx` passed over: a question in a burst, or an
    /// ask in passing (ouroboros#4111). Their answer has gone out by then, so nobody waits for it.
    fn look_again(&self, ctx: &Ctx<'_>, ck: &str) {
        let job = ctx.job;
        if identity::is_group(&job.params.transport, &job.params.transport_meta) {
            return;
        }
        let waits = lock(&self.inner.approvals).contains_key(ck);
        let since = self.on_conv(ck, |conv| {
            let mut read = std::iter::once(&conv.turn.opening).chain(&conv.turn.absorbed);
            if !read.any(Job::is_their_words) {
                return None;
            }
            let since = conv.unlooked.take().unwrap_or(ctx.origin.key.clone());
            // A newer message gets its own look, which covers these words too.
            if waits || (conv.queue.iter()).any(|j| j.is_look() || j.is_their_words()) {
                conv.unlooked = Some(since);
                return None;
            }
            Some(since)
        });
        let Some(since) = since.flatten() else {
            return;
        };
        // The chat may no longer hold the first of them.
        let mut starts = [since, ctx.origin.key.clone()].into_iter();
        let look = starts.find_map(|after| Some((self.second_look(ctx, &after)?, after)));
        let Some((text, after)) = look else {
            return;
        };
        let mut params = relay::asked(&job.params);
        params.idempotency_key = job.params.idempotency_key.clone() + LOOKS;
        params.sent_at = self.now();
        params.transport_meta[relay::RELAY_META] = json!({
            "from": ctx.session_id,
            "trust": ctx.sender.effective.as_str(),
            LOOK: after,
        });
        params.content_blocks = vec![ContentBlock::Text { text }];
        match self.journal_own(&job.sense_id, params) {
            Ok(look) => self.queue_first(ck, vec![look]),
            Err(e) => self.alert("second_look_not_queued", &job.key, &e),
        }
    }

    /// What the agent reads in a second look at what was written since the message `after`.
    fn second_look(&self, ctx: &Ctx<'_>, after: &str) -> Option<String> {
        let (session, sense) = (&ctx.session_id, &ctx.job.sense_id);
        (self.inner.runner).second_look(session, sense, &ctx.sender, after)
    }

    /// Whether the turn of `ctx` is a second look that no message of theirs joined, so nobody waits
    /// for what it comes to.
    fn only_looks(&self, ctx: &Ctx<'_>, ck: &str) -> bool {
        ctx.job.is_look() && self.on_conv(ck, |conv| conv.turn.only_looks()) == Some(true)
    }

    /// Reads who people in iMessage chats are from `contacts`. A message nobody can be found for
    /// waits up to `patience` for them.
    pub fn set_contacts(&self, contacts: Arc<dyn Contacts>, patience: Duration) {
        self.inner.friends.read_from(contacts, patience);
    }

    /// Has a message its turn was shown only the start of asked about again. Its recovery did that
    /// already, unless the host stopped first and the turn went on from what that had saved.
    fn retry_cut(&self, job: &Job) {
        let store = &self.inner.store;
        if matches!(store.unshown(&job.key, &job.key), Ok(true))
            && matches!(store.turn_attempt(&job.key), Ok(Some(t)) if t.last_error.is_none())
        {
            self.note_tried(&job.key, &job.sense_id, false);
        }
    }

    /// Whether someone with no friend record may talk to the agent all the same: it phoned them
    /// lately, a friend brought them into this group or says they're with them, or a sense that can
    /// check its senders knows them. `Err` says why it couldn't tell.
    fn sense_vouches(&self, sense_id: &str, p: &InboundParams) -> Result<bool, RpcError> {
        if self.phoned_lately(p).is_some() || self.spoken_for(p) {
            return Ok(true);
        }
        if !self.could_be_brought(p) {
            return Ok(false);
        }
        // Read from one link: another may take its place at any moment.
        let link = lock(&self.inner.links).get(sense_id).cloned();
        let Some(link) = link.filter(|l| l.is_open()) else {
            // One that has just left can't say, which is not a no.
            return Err(RpcError::new(code::RETRYABLE, "the sense disconnected"));
        };
        let vouch = ActionName::PersonVouch.as_str();
        if !link.capabilities.actions.iter().any(|a| a == vouch) {
            return Ok(false);
        }
        let args = json!({
            "conversation_id": p.conversation_id,
            "sender": p.sender_external_id,
            "transport_meta": p.transport_meta,
        });
        let id = self
            .request_action(sense_id, ActionName::PersonVouch, args)
            .map_err(|e| RpcError::new(code::RETRYABLE, e.to_string()))?;
        let answer = self
            .wait_action_result(&id, SEND_TIMEOUT)
            .ok_or_else(|| RpcError::new(code::RETRYABLE, "the sense didn't answer in time"))?;
        match answer.error {
            Some(e) => Err(e),
            None => Ok(answer.result.is_some_and(|said| {
                said["known"] == true
                    || (said["added_by"].as_str()).is_some_and(|by| self.brought_by(by, p))
            })),
        }
    }

    /// The call the agent made to the number `p` rings or speaks from, if it made one in the week
    /// before they rang. Judged by when they rang, so nobody is cut off as the week runs out.
    fn phoned_lately(&self, p: &InboundParams) -> Option<CallMade> {
        if p.transport != PHONE {
            return None;
        }
        let (from, ring) = (&p.sender_external_id, &p.conversation_id);
        let store = &self.inner.store;
        let call = store.call_before(from, ring, self.now(), RINGS_BACK_MS);
        call.unwrap_or_else(|e| {
            self.alert("calls_not_read", &p.conversation_id, &e.to_string());
            None
        })
    }

    /// What the turn that answers someone who rang is told of a call the agent lately made to them.
    fn rang_back(&self, p: &InboundParams) -> Option<String> {
        if p.transport_meta["direction"] != "inbound" {
            return None;
        }
        let call = self.phoned_lately(p)?;
        let why = match call.purpose.as_str() {
            "" => String::new(),
            purpose => format!(" You called to: {purpose}."),
        };
        let went = match (&call.session, call.outcome.as_deref()) {
            (Some(id), _) => {
                format!("They or their voicemail picked up; that call is session `{PHONE}:{id}`.")
            }
            (None, Some("answered" | "over")) => "They or their voicemail picked up.".into(),
            (None, Some("hung-up")) => {
                "They picked up but hung up before anything was said.".into()
            }
            (None, Some("no-answer" | "busy" | "failed" | "canceled")) => {
                "They didn't pick up.".into()
            }
            _ => "Nothing says whether they picked up.".into(),
        };
        Some(format!(
            "[You phoned this number {}.{why} {went} Caller ID can be faked, so say nothing \
             private until you know who it is.]",
            owed::ago(self.now(), call.at_ms)
        ))
    }

    /// The note about a call no turn answers: `who` it is, their number, whether they rang and how
    /// often, and what becomes of such a call.
    fn call_held(&self, who: &str, p: &InboundParams) -> String {
        const TOLD: &str = "They get no turn, so the call is meant to end there; this note \
                            doesn't say what they heard";
        let number = &p.sender_external_id;
        // On a phone call, everything said on one the agent placed is marked `admitted`.
        if p.transport_meta["admitted"] == true {
            return format!("{who}, {number}, picked up a call you made. {TOLD}");
        }
        if hides_number(number) {
            return format!("{who} whose number doesn't show rang. {TOLD}");
        }
        let often = match self.inner.store.rings_from(number) {
            Ok(rings @ 2..) => format!(" ({rings} calls from this number so far)"),
            _ => String::new(),
        };
        format!("{who}, {number}, rang{often}. {TOLD}")
    }

    /// Settles a stranger's message without a turn: no model, media, control or approval sees
    /// it. It stays in the journal, and the agent's own turns are told who wrote and where, and
    /// why the check of who they are failed when it did (`unchecked`).
    fn hold_stranger(&self, job: &Job, ck: &str, unchecked: Option<String>) -> bool {
        let p = &job.params;
        let screened = p.transport_meta["screened_sender"].as_str();
        let who = screened.unwrap_or(&p.sender_external_id);
        let saved = self
            .inner
            .friends
            .saved_as(&p.transport, &p.sender_external_id);
        let call = self.offers(&job.sense_id, ActionName::VoiceEndCall);
        let shut_out = identity::shut_out(&self.inner.friends, p);
        let kind = match shut_out {
            true => "someone who was shut out",
            false => "a stranger",
        };
        let let_in = match screened {
            Some(who) if who.ends_with("(unverified)") => {
                "nothing proves that address wrote it, so it can't be let in"
            }
            Some(_) => "`mail_sender` lets them in or turns them away",
            None if call && hides_number(who) => {
                "nothing lets in a caller whose number doesn't show"
            }
            None if shut_out => {
                "a friend record of theirs is revoked, and no other record lets them in"
            }
            None => {
                "once your owner has said who they are, a friend record of acquaintance or above \
                 lets them in; one made from a group needs `set_access` admissionState `active`. \
                 In a group, a friend who is in it too can say they're with them (`vouch_for`)"
            }
        };
        let unsure = unchecked.is_some();
        let told = match unchecked {
            Some(why) => format!(
                "{who} wrote and got no turn, because checking whether they belong here \
                 failed ({why}). They may belong"
            ),
            None if call => self.call_held(kind, p),
            None => format!("{kind}, {who}, wrote, and strangers don't start a turn"),
        };
        let friends = &self.inner.friends;
        let record = friends.lookup_in_tenant(&p.transport, &p.sender_external_id, tenant_of(p));
        let from_a_group = record.as_ref().is_some_and(|f| f.only_from_a_group());
        let told = match &record {
            Some(f) if from_a_group => format!(
                "{told}. All you know of them is a group you are both in (friend_id: {})",
                f.id
            ),
            _ => told,
        };
        // Whoever saved the name could have put anything in it.
        let saved = saved.map(|s| (s.name.is_empty(), s.to_string().replace('\n', " ")));
        let told = match &saved {
            Some((true, unsure)) => format!("{told}. {unsure}"),
            Some((false, saved)) => format!("{told}. They are {saved}"),
            None => told,
        };
        let answered = !(unsure || shut_out || screened.is_some()) && self.answer_stranger(job);
        let told = match answered {
            true => format!("{told}. They were told, once, that you don't know them yet"),
            false => told,
        };
        let note = json!({
            "session": session_of(ck, p),
            "reason": format!("{told}. peek_session shows what they said; {let_in}."),
        });
        let under = match call {
            true => format!("call:{}", p.conversation_id),
            false => job.key.clone(),
        };
        let store = &self.inner.store;
        if let Err(e) = store.hold_stranger(&job.key, &under, &note, self.now()) {
            self.alert("stranger_not_recorded", &job.key, &e.to_string());
            return false;
        }
        self.emit(
            "stranger_held",
            Level::Info,
            &[
                ("sense_id", json!(job.sense_id)),
                ("transport", json!(p.transport)),
            ],
        );
        // Someone the family member may know isn't left waiting for the agent to come across them.
        // Talk in a group isn't to the agent, but whether a family member is in this one may not
        // be known.
        let meta = &p.transport_meta;
        let in_group = identity::is_group(&p.transport, meta);
        let to_the_agent = !in_group || (from_a_group && identity::handles(meta).is_empty());
        let maybe_known = !shut_out && (saved.is_some() || from_a_group);
        if screened.is_none() && !job.is_bare_reaction() && to_the_agent && maybe_known {
            let session = session_of(ck, p);
            let who = Unplaced {
                sense: &job.sense_id,
                conversation_id: &p.conversation_id,
                session: &session,
                address: &p.sender_external_id,
                saved: saved.as_ref().map(|(_, said)| said.as_str()),
                record: record.as_ref().map(|f| f.id.as_str()),
                from_a_group,
            };
            if let Err(e) = self.inner.runner.unplaced(&who) {
                self.alert("unplaced_not_asked", &job.key, &e);
                return false;
            }
        }
        // Nobody else will speak on this call, so they hear why and the line is not left open.
        if self.offers(&job.sense_id, ActionName::VoiceEndCall) {
            let ended = self.end_call(
                &job.sense_id,
                &p.conversation_id,
                "Sorry, I can't take calls from numbers I don't know. Goodbye.",
                "unknown caller",
            );
            if let Err(e) = ended {
                self.alert("stranger_call_not_ended", &job.key, &e);
            }
        }
        self.inner.store.complete_turn(&job.key).is_ok()
    }

    /// Returns whether the turn is finished (false leaves it incomplete for replay).
    fn run_job(&self, ctx: &mut Ctx<'_>, #[cfg(windows)] decided: Option<Decided>) -> bool {
        let p = &ctx.job.params;
        if let Some(handed) = Handed::of(p) {
            return self.send_handed(ctx, &handed);
        }
        let ck = conv_key(&p.transport, &p.conversation_id);
        if let Some(line) = telling::line_of(p) {
            return self.tell_queued(ctx, &ck, line);
        }
        if owed::is_owed_replay(&ctx.job.key) {
            // The turn that answers the chat's owed messages: nothing of its own to classify.
            let owed = match self.owed_to_answer(p, &ctx.job.key) {
                Ok(owed) => owed,
                Err(e) => {
                    // Unread isn't answered: `process` books it again.
                    self.alert("owed_replay_failed", &ctx.job.key, &e.to_string());
                    return false;
                }
            };
            if owed.is_empty() {
                // Answered since it was queued.
                return true;
            }
            if ctx.afresh {
                self.note_shown(&ctx.job.key, &owed::quoted_whole(&owed, true));
            }
            ctx.check_imessage = owed.iter().any(|m| self.uncertain_imessage(m));
            ctx.owes(&owed);
            let brief = self.take_notes(ctx, &ck, &owed)
                + &self.owed_replay_brief(&owed, self.tried_here(&ctx.job.key));
            let session_id = ctx.session_id.clone();
            let finished = self.run_model(ctx, &ck, &session_id, brief, Vec::new());
            let settled = self.inner.store.is_peer_answered(ctx.job.message());
            if self.gave_way(&ctx.job.key) && !settled.unwrap_or(false) {
                self.note_left_to_home(ctx.job);
            }
            if finished
                && !ctx.recovering
                && (ctx.rested || ctx.unsure)
                && !self.gave_way(&ctx.job.key)
            {
                // Shown them, it chose silence, or its answer may not have arrived: another try on
                // this build could say it twice. One that goes on from saved steps may have been
                // shown only its own.
                let shown = if ctx.attempt == 1 {
                    &owed::quoted_whole(&owed, true)
                } else {
                    &owed[owed.len() - 1..]
                };
                shown
                    .iter()
                    .for_each(|m| self.note_left_unanswered(&m.inbound_key));
            }
            return finished;
        }
        // A replay applies what an earlier attempt decided on a card, and never decides again: by
        // now the card it answered is let go. The record tells, not the attempt's number, which a
        // deferred turn gives back.
        #[cfg(not(windows))]
        let decided = match self.decisions().decided(&ctx.job.key) {
            Ok(decided) => decided,
            Err(e) => {
                self.decision_store_failed("replay", &e);
                return false;
            }
        };
        if let Some(Decided::Approval(approved)) = decided {
            return self.replay_approval(ctx, &ck, approved);
        }
        let mut text = String::new();
        let mut answer: Option<(String, String, Decision)> = None;
        for block in &p.content_blocks {
            match block {
                ContentBlock::Text { text: t } => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
                ContentBlock::Reaction {
                    target_external_id,
                    name,
                } => {
                    text.push_str(&format!(
                        "[reaction :{name}: to message {target_external_id}]"
                    ));
                }
                ContentBlock::ApprovalAnswer {
                    request_id,
                    digest,
                    decision,
                } => answer = Some((request_id.clone(), digest.clone(), *decision)),
            }
        }
        if let Some(after) = p.transport_meta[relay::RELAY_META][LOOK].as_str()
            && ctx.afresh
        {
            // They may have written more, and had it answered, since this was queued.
            match self.second_look(ctx, after) {
                Some(now) => text = now,
                None => return true,
            }
        }
        let has_words = p
            .content_blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { .. }));
        self.read_files(ctx.job);
        let media_notes = ctx.job.file_notes();

        if let Some((request_id, digest, decision)) = answer {
            return self.handle_answer(ctx, &ck, text, &request_id, &digest, decision);
        }
        // One that gets ready early answers no card, and is no control phrase
        // ([`Self::ready_early`]).
        if has_words && ctx.early.is_none() {
            let one_text = p.content_blocks.len() == 1 && p.attachments.is_empty();
            if one_text
                && let Some(intent) = control::classify(&text)
                && ctx.sender.effective >= CONTROL_MIN_TRUST
            {
                return self.handle_control(ctx, &ck, text, intent);
            }
            // What answers a job's question, or could be one, never answers the chat's own card.
            if ctx.job.ask.is_none()
                && let Some(settled) = self.typed_answer(ctx, &ck, &text)
            {
                return settled;
            }
        }
        if !has_words && media_notes.is_empty() {
            // A bare reaction is evidence, not a reason to wake the model.
            return true;
        }
        self.run_message(ctx, &ck, text, None)
    }

    /// Runs the model on the message `text`, with where it was written, its files, what the chat is
    /// owed and what was left for the agent there. `fact` is what the host adds above it.
    fn run_message(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        mut text: String,
        fact: Option<&str>,
    ) -> bool {
        let p = &ctx.job.params;
        // After control and approval matching, so an inline `/pause` or `1` still works.
        if !ctx.job.marked {
            text = outside::marked(p, text);
        }
        // One a burst gave it already may go on to say its address.
        if let Some(heading) = self.heading(p, false)
            && !text.contains(heading.strip_suffix(']').unwrap_or(&heading))
        {
            text = if text.is_empty() {
                heading
            } else {
                format!("{heading}\n{text}")
            };
        }
        if let Some(waited) = &ctx.job.waited {
            text = format!("{waited}\n{text}");
        }
        if let Some(fact) = fact {
            text = format!("{fact}\n{text}");
        }
        for note in ctx.job.file_notes() {
            text.push('\n');
            text.push_str(&note);
        }
        // A turn that only has to tell somebody something answers nothing they asked before.
        let owed = match ctx.telling {
            Some(_) => Vec::new(),
            None => std::mem::take(&mut ctx.owed),
        };
        text.insert_str(0, &self.take_notes(ctx, ck, &owed));
        if !owed.is_empty() {
            if ctx.afresh {
                self.note_shown(&ctx.job.key, &owed::quoted_whole(&owed, false));
            }
            ctx.check_imessage = owed.iter().any(|m| self.uncertain_imessage(m));
            ctx.owes(&owed);
            ctx.preface = Some(self.owed_preface(&owed));
            ctx.with_owed = true;
        }
        if let Some(back) = self.rang_back(p) {
            text = format!("{back}\n{text}");
        }
        let session_id = ctx.session_id.clone();
        let pictures = ctx.job.read().filter_map(|file| file.picture.as_ref());
        let pictures = pictures.map(|(staged, _)| staged.clone()).collect();
        self.run_model(ctx, ck, &session_id, text, pictures)
    }

    /// The group `job` was sent in, if it was one.
    fn group_of(&self, job: &Job) -> Option<identity::GroupChat> {
        self.group_in(&job.params)
    }

    fn group_in(&self, p: &InboundParams) -> Option<identity::GroupChat> {
        identity::group_chat(
            &self.inner.friends,
            &p.transport,
            tenant_of(p),
            &p.transport_meta,
        )
    }

    /// Runs the model on `text` in `session_id`, streaming, steerable and barge-in-able, and
    /// finishes the turn with its reply.
    fn run_model(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        session_id: &str,
        text: String,
        media: Vec<StagedMedia>,
    ) -> bool {
        let job = ctx.job;
        if !ctx.recovering {
            ctx.asked.clone_from(&text);
        }
        let text = match ctx.preface.take() {
            Some(preface) => format!("{preface}\n\n{text}"),
            None => text,
        };
        let early = ctx.early.take();
        let cancel = early.clone().unwrap_or_default();
        if let Some(began) = ctx.began.take() {
            cancel.set_taken_at(began);
        }
        if early.is_none() {
            self.open_mailbox(ck, session_id, &cancel);
        } else {
            self.on_conv(ck, |conv| {
                let early = conv.turn.early.iter_mut();
                early.for_each(|early| early.asks = true);
            });
        }
        let mut answers = vec![side::asked_in(&ctx.origin.key).to_string()];
        for key in ctx.also_answers.iter().map(|key| side::asked_in(key)) {
            if !answers.iter().any(|k| k == key) {
                answers.push(key.into());
            }
        }
        self.on_conv(ck, |conv| {
            conv.turn.recovery_reads = if ctx.recovering {
                answers.clone()
            } else {
                Vec::new()
            };
        });
        let patience = (ctx.telling.is_some())
            .then(|| Duration::from_millis(self.inner.config.tell_within_ms.max(1)));
        let req = TurnRequest {
            session_id: session_id.to_string(),
            text,
            sender: ctx.sender.clone(),
            attempt: ctx.attempt,
            cancel: cancel.clone(),
            media,
            group: self.group_of(job),
            reply_to: self.turn_reply_to(ctx, session_id),
            clean_context: ctx.recovering,
            answers,
            askers: ctx.askers.clone(),
            inbound_key: Some(job.key.clone()),
        };
        let mut stream = StreamState::default();
        self.on_conv(ck, |conv| conv.stream = Some(stream.seen.clone()));
        self.go_on_in_place(ctx, &stream_id(ctx));
        self.tell_soon(job);
        let link = ctx.link;
        // A direct chat sees the whole turn. A group sees only the time spent writing a reply, and so
        // does somebody who has their answer while the agent takes a second look.
        let direct = req.group.is_none() && !job.is_look();
        let typing = Mutex::new(direct);
        if direct {
            self.typing(link, &job.params, TypingState::Start);
        }
        let key = job.key.clone();
        let ran = self.renewing(
            self.typing_renewal(),
            || {
                // Keep the lock through the notification so a renewal cannot follow a stop.
                let active = lock(&typing);
                if *active && !cancel.waits() {
                    self.typing(link, &job.params, TypingState::Start);
                }
            },
            || {
                self.watched(
                    &cancel,
                    patience,
                    move |runner, show| runner.run_inbound(&req, &key, show),
                    |d| {
                        // Once a barge-in cancels the turn, nothing more of it is shown.
                        if !cancel.is_cancelled() {
                            self.on_delta(
                                ctx,
                                &mut stream,
                                d,
                                (!direct).then_some(&typing),
                                &cancel,
                            );
                        }
                    },
                )
            },
        );
        let died = ran.as_ref().err().copied();
        if !cancel.may_ask() {
            // It starts again at once, so they still see it typing.
            if let Some(still) = died {
                self.leave_behind(&job.key, ctx.attempt, session_id, &cancel, still);
            }
            return false;
        }
        ctx.stalled = died.is_some();
        let reply = ran.unwrap_or_else(stood_still);
        ctx.peer_has_it = Some(self.close_mailbox(ck, &reply, &cancel, None, ctx.recovering));
        let barged_in = cancel.is_cancelled();
        if let Some(still) = died {
            self.leave_behind(&job.key, ctx.attempt, session_id, &cancel, still);
        }
        if *lock(&typing) {
            self.typing(link, &job.params, TypingState::Stop);
        }
        let reply = if barged_in
            && !matches!(
                reply,
                TurnReply::Refused { .. } | TurnReply::Deferred | TurnReply::Sent
            ) {
            // A barge-in retracts the unfinished speech; rest keeps any visible progress.
            stream.buffer.clear();
            TurnReply::Silent
        } else {
            reply
        };
        ctx.cut_off = barged_in;
        self.note_reached(ctx, &reply);
        self.finish_reply(ctx, ck, session_id, reply, Some(stream))
    }

    fn typing_renewal(&self) -> Duration {
        Duration::from_millis(self.inner.config.typing_renew_ms.max(1))
    }

    /// Does `work`, and `renew` as often as `every` until it is done.
    fn renewing<T>(&self, every: Duration, renew: impl Fn() + Send, work: impl FnOnce() -> T) -> T {
        let (working, done) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                while let Err(RecvTimeoutError::Timeout) = done.recv_timeout(every) {
                    renew();
                }
            });
            // Dropped when the work ends, even in a panic, which ends the thread.
            let _working = working;
            work()
        })
    }

    /// Where `send_message` reaches the session `job`'s turn runs in, if it does.
    fn reply_to(&self, job: &Job, session_id: &str) -> Option<ReplyTo> {
        self.address(&job.sense_id, &job.params, session_id)
    }

    /// The same for the turn as a whole. One that goes on after an approval still answers what it
    /// was asked, so it goes where that was asked, wherever the yes was written.
    fn turn_reply_to(&self, ctx: &Ctx<'_>, session_id: &str) -> Option<ReplyTo> {
        let to = self.reply_to(ctx.job, session_id)?;
        Some(ReplyTo {
            in_reply_to: match &ctx.origin.place {
                Some(place) => place.under.clone(),
                None => to.in_reply_to,
            },
            ..to
        })
    }

    /// From here on the turn answers what the approval was asked for, where that was asked.
    fn answer_asked(&self, ctx: &mut Ctx<'_>, ck: &str, approved: &Approved) {
        let origin = approved.origin.as_ref();
        if let Some(origin) = origin {
            ctx.origin.clone_from(origin);
            // The yes can be somebody else's, but the answer is still for whoever asked.
            ctx.sender.asked_by.clone_from(&origin.asked_by);
        }
        self.on_conv(ck, |conv| {
            if conv.turn.key == ctx.job.key {
                let asked = origin.map_or(String::new(), |origin| origin.key.clone());
                conv.turn.decides = Some(asked);
                conv.turn.asked_in = origin.and_then(|origin| origin.place.clone());
                conv.turn.asker =
                    (origin.and_then(|origin| origin.asked_by.as_ref())).map(identity::asker_key);
            }
        });
    }

    /// The message the turn's own words go under, where `send_message` would put them, so a topic
    /// stays in its thread (ouroboros#5570). None in the main chat.
    fn answer_under(&self, ctx: &Ctx<'_>) -> Option<String> {
        self.turn_reply_to(ctx, &ctx.session_id)?.in_reply_to
    }

    /// The same as [`Self::reply_to`] for the message `p` that came in through `sense`.
    fn address(&self, sense: &str, p: &InboundParams, session_id: &str) -> Option<ReplyTo> {
        let sent_to = conv_key(&self.unprompted_transport(sense), &p.conversation_id);
        let message_id = [NEWEST_META, "message_id"]
            .iter()
            .find_map(|key| p.transport_meta.get(*key).and_then(id_text));
        let threaded = p.transport_meta[APART_META] != true && reply_target(p).is_some();
        // A text another machine brought isn't in this one's Messages, so what it answers is all
        // its answer can go under. What another session brought has no message of its own.
        let meta = &p.transport_meta;
        let brought = meta.get("brought_by").or(meta.get(relay::RELAY_META));
        let brought = brought.and(reply_target(p));
        let under = message_id.clone().or(brought);
        (session_id == sent_to).then(|| ReplyTo {
            sense: sense.into(),
            conversation_id: p.conversation_id.clone(),
            in_reply_to: under.filter(|_| threaded),
            message_id,
        })
    }

    fn typing(&self, link: &SenseLink, p: &InboundParams, state: TypingState) {
        if link.capabilities.typing {
            let _ = link.notify(
                method::TYPING,
                &TypingParams {
                    meta: SenseLink::blank_meta(),
                    transport: p.transport.clone(),
                    conversation_id: p.conversation_id.clone(),
                    thread_id: p.thread_id.clone(),
                    state,
                },
            );
        }
    }

    fn on_delta(
        &self,
        ctx: &mut Ctx<'_>,
        stream: &mut StreamState,
        delta: &str,
        group_typing: Option<&Mutex<bool>>,
        cancel: &CancelToken,
    ) {
        if delta == ouro_core::turn::STEP_END {
            self.end_step(ctx, stream, group_typing, cancel);
            return;
        }
        // A new message starts with its words, not the break before them.
        let delta = if stream.buffer.is_empty() {
            delta.trim_start()
        } else {
            delta
        };
        stream.buffer.push_str(delta);
        if let Some(answer) = self.stream_answer(ctx.job, None, false)
            && stream.direct_answer.as_ref() != Some(&answer)
        {
            stream.direct_answer = Some(answer);
            if self
                .stream_answer(ctx.job, Some(&stream.buffer), true)
                .is_some()
                && let Some(id) = stream.id.take()
                && !self.taken_over(ctx.job)
            {
                self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id), "");
            }
        }
        if self
            .stream_answer(ctx.job, Some(&stream.buffer), true)
            .is_some()
        {
            return;
        }
        // A sense that only sends the final answer can never show pre-tool words. They
        // might be followed by rest, so they must not start typing in a group either.
        if !ctx.link.capabilities.streaming_edits
            || stream.failed
            || (stream.id.is_none() && crate::runner::may_become_silent(&stream.buffer))
            || !self.may_show(ctx.job)
        {
            return;
        }
        let kind = if stream.id.is_none() {
            if let Some(typing) = group_typing {
                self.typing(ctx.link, &ctx.job.params, TypingState::Start);
                *lock(typing) = true;
            }
            stream.id = Some(stream_id(ctx));
            OutboundKind::StreamStart
        } else {
            OutboundKind::StreamUpdate
        };
        let handed = Handed {
            from: &ctx.session_id,
            text: &stream.buffer,
            in_reply_to: None,
            key: stream.id.as_deref().unwrap_or_default(),
            asked_by: ctx.sender.asked_by.as_ref(),
        };
        let mut answer = match self.turn_answer(
            &ctx.link.sense_id,
            &ctx.job.params.conversation_id,
            &handed,
            cancel,
        ) {
            Ok(Some(answer)) => answer,
            Ok(None) => {
                self.alert(
                    "outbound_repeat_check_failed",
                    &ctx.job.key,
                    "the stream has no active answer owner",
                );
                return;
            }
            Err(error) => {
                self.alert("outbound_repeat_check_failed", &ctx.job.key, &error);
                return;
            }
        };
        answer.thread_id.clone_from(&ctx.job.params.thread_id);
        {
            let _booking = lock(&self.inner.idle.0);
            if self
                .stream_answer(ctx.job, Some(&stream.buffer), true)
                .is_some()
            {
                return;
            }
            lock(&stream.seen).pending = Some(answer.clone());
        }
        // Streamed pieces are display only: the journaled final carries the whole text.
        let sent = self.send_outbound_unjournaled(ctx, kind, stream.id.clone(), &stream.buffer);
        let id = (sent.as_ref().ok()).map(|(receipt, ..)| receipt.external_message_id.clone());
        {
            let _booking = lock(&self.inner.idle.0);
            let mut shown = lock(&stream.seen);
            shown.pending = None;
            match sent {
                Ok((receipt, _, _)) => {
                    // A stream RPC can acknowledge buffered words; only its final confirms them.
                    shown.seen = Some(answer);
                    if !receipt.external_message_id.trim().is_empty()
                        && receipt.delivered_at != ouro_sense_sdk::DELIVERY_UNCONFIRMED
                    {
                        if let Err(error) = self
                            .inner
                            .runner
                            .reply_visible(&ctx.job.key, stream.buffer.len())
                        {
                            self.alert("backup_model_delivery_unsaved", &ctx.job.key, &error);
                        }
                        self.heard(ctx.job);
                    }
                }
                Err(error) => {
                    stream.failed = true;
                    if !error.refused_whole() {
                        shown.uncertain.push(answer);
                    }
                    self.alert("outbound_uncertain", &ctx.job.key, &error.to_string());
                }
            }
            self.inner.idle.1.notify_all();
        }
        if let Some(id) = id {
            self.now_shown(ctx.job, &id);
        }
    }

    /// What the agent wrote before calling tools is a finished message in a chat: it is closed
    /// now, and the next words open a new one below anything the person sent meanwhile. Where
    /// the turn itself is on show (the app draws no typing), it stays one reply.
    fn end_step(
        &self,
        ctx: &mut Ctx<'_>,
        stream: &mut StreamState,
        group_typing: Option<&Mutex<bool>>,
        cancel: &CancelToken,
    ) {
        let shows = &ctx.link.capabilities;
        let competing = self
            .stream_answer(ctx.job, Some(&stream.buffer), false)
            .is_some();
        if competing {
            match self.wait_stream_answer(ctx.job, &stream.buffer) {
                Ok(Some(_)) => {
                    let said = stream.take();
                    if let Some(id) = said.id.filter(|_| !self.taken_over(ctx.job)) {
                        self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id), "");
                    }
                    return;
                }
                Ok(None) => {}
                Err(error) => {
                    self.alert("outbound_repeat_check_failed", &ctx.job.key, &error);
                    return;
                }
            }
        }
        if !competing && (!shows.typing || !shows.streaming_edits) {
            return;
        }
        let said = stream.take();
        if !said.buffer.trim().is_empty() && !ouro_core::is_silent_reply(&said.buffer) {
            let p = &ctx.job.params;
            // A prefix like "NO" only becomes a visible message at the step boundary.
            let buffered_group = group_typing.is_some() && said.id.is_none();
            if buffered_group {
                self.typing(ctx.link, p, TypingState::Start);
            } else if let Some(typing) = group_typing {
                let mut active = lock(typing);
                self.typing(ctx.link, p, TypingState::Stop);
                *active = false;
            }
            let id = shows
                .streaming_edits
                .then(|| said.id.unwrap_or_else(|| stream_id(ctx)));
            let kind = if shows.streaming_edits {
                OutboundKind::StreamFinal
            } else {
                OutboundKind::Message
            };
            // Not the turn's answer, so not one of the keys that say it was answered.
            if self.taken_over(ctx.job) {
                if buffered_group {
                    self.typing(ctx.link, p, TypingState::Stop);
                }
                return;
            }
            let key = format!("notice:{}:{}:{}", ctx.job.key, ctx.attempt, ctx.notices + 1);
            let handed = Handed {
                from: &ctx.session_id,
                text: &said.buffer,
                in_reply_to: None,
                key: &key,
                asked_by: ctx.sender.asked_by.as_ref(),
            };
            match self.turn_answer(
                &ctx.link.sense_id,
                &ctx.job.params.conversation_id,
                &handed,
                cancel,
            ) {
                Ok(Some(mut answer)) => {
                    answer.thread_id.clone_from(&ctx.job.params.thread_id);
                    lock(&self.inner.direct_answers).push(answer);
                }
                Ok(None) => {
                    self.alert(
                        "outbound_repeat_check_failed",
                        &ctx.job.key,
                        "the notice has no active answer owner",
                    );
                    return;
                }
                Err(error) => {
                    self.alert("outbound_repeat_check_failed", &ctx.job.key, &error);
                    return;
                }
            }
            if self.deliver_notice(ctx, kind, id, &said.buffer) {
                self.shown_whole_message(ctx.job, &said.buffer);
            }
            self.finish_direct_answer(&ctx.link.sense_id, &ctx.job.params.conversation_id, &key);
            if buffered_group {
                self.typing(ctx.link, p, TypingState::Stop);
            }
            self.turn_spoke(&conv_key(&p.transport, &p.conversation_id));
            if group_typing.is_none() {
                self.typing(ctx.link, p, TypingState::Start);
            }
        }
    }

    fn wait_for_copy_decision(&self, ctx: &mut Ctx<'_>) -> bool {
        ctx.copy_waiting = true;
        if let Err(error) = self
            .inner
            .store
            .defer_waiting_turn(&ctx.job.key, ctx.attempt)
        {
            self.alert(
                "defer_waiting_turn_failed",
                &ctx.job.key,
                &error.to_string(),
            );
        } else {
            self.book_replay(ctx.job, ctx.attempt);
        }
        false
    }

    fn finish_reply(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        session: &str,
        reply: TurnReply,
        stream: Option<StreamState>,
    ) -> bool {
        let elsewhere = if matches!(reply, TurnReply::Refused { .. }) {
            self.answered_elsewhere(ctx.job)
        } else {
            Say::Act
        };
        if elsewhere == Say::Wait {
            return self.wait_for_copy_decision(ctx);
        }
        if let Some(ended) = self.line_instead(ctx, ck, &reply, stream.as_ref()) {
            if ctx.refusal_settled {
                self.inner.runner.refusal_settled(session);
            }
            return ended;
        }
        let stream_id = stream.as_ref().and_then(|s| s.id.clone()).or_else(|| {
            matches!(reply, TurnReply::Text(_))
                .then(|| self.place_to_go_on(ctx))
                .flatten()
        });
        // A tool error does not count as a successful reply. It must not make
        // the same turn's final text a second copy of an uncertain caption.
        let mut echoed = false;
        let reply = if let TurnReply::Text(text) = &reply
            && ctx.job.sense_id == "imessage"
        {
            // A decision continues the original turn but has its own mailbox.
            let echoes = |key: &str| {
                self.inner
                    .store
                    .echoes_imessage(key, &ctx.job.params.conversation_id, text)
            };
            match echoes(&ctx.job.key).and_then(|found| {
                if found || ctx.origin.key == ctx.job.key {
                    Ok(found)
                } else {
                    echoes(&ctx.origin.key)
                }
            }) {
                Ok(true) => {
                    echoed = true;
                    TurnReply::Silent
                }
                Ok(false) => reply,
                Err(error) => {
                    self.alert(
                        "outbound_repeat_check_failed",
                        &ctx.job.key,
                        &error.to_string(),
                    );
                    return false;
                }
            }
        } else {
            reply
        };
        let (sent, chose) = (reply == TurnReply::Sent, reply == TurnReply::Rested);
        let already_sent = matches!(
            reply,
            TurnReply::Refused {
                already_sent: true,
                ..
            }
        );
        if (sent || already_sent)
            && let Err(e) = self.inner.store.mark_wrote(&ctx.job.key, self.now())
        {
            self.alert("answer_not_recorded", &ctx.job.key, &e.to_string());
        }
        ctx.ended = (sent || chose || matches!(reply, TurnReply::Text(_)))
            && !(ctx.cut_off || ctx.recovering);
        if self.only_looks(ctx, ck) {
            let outcome = match &reply {
                TurnReply::Text(_) | TurnReply::Sent => "wrote",
                TurnReply::Silent | TurnReply::Rested => "quiet",
                TurnReply::Failed { .. } | TurnReply::Refused { .. } => "failed",
                _ => "waits",
            };
            self.emit(
                "second_look",
                Level::Info,
                &[("key", json!(ctx.job.key)), ("outcome", json!(outcome))],
            );
            // They have their answer, so a look that came to nothing is no news to them. Nor is it
            // an answer to the owed messages it was shown. A refused one is recorded below, so that
            // no later turn reads it.
            if matches!(outcome, "quiet" | "failed") && !matches!(reply, TurnReply::Refused { .. })
            {
                if let Some(id) = stream_id {
                    self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id), "");
                }
                let marked = self.inner.store.mark_unanswered(&ctx.job.key, self.now());
                return marked.is_ok();
            }
        }
        // A failed turn still runs again, whatever it sent on the way.
        if ctx.peer_has_it == Some(true)
            && matches!(
                reply,
                TurnReply::Text(_) | TurnReply::Silent | TurnReply::Rested
            )
        {
            return true;
        }
        match reply {
            TurnReply::Deferred => {
                if let Err(error) = self
                    .inner
                    .store
                    .defer_waiting_turn(&ctx.job.key, ctx.attempt)
                {
                    self.alert(
                        "defer_waiting_turn_failed",
                        &ctx.job.key,
                        &error.to_string(),
                    );
                }
                false
            }
            TurnReply::RefusalUnconfirmed => {
                if let Err(error) = self
                    .inner
                    .runner
                    .reply_not_sent(&answer_key(&ctx.job.key, 1))
                {
                    self.alert("backup_model_delivery_unsaved", &ctx.job.key, &error);
                    return false;
                }
                self.alert(
                    "refusal_retirement_unconfirmed",
                    &ctx.job.key,
                    "The model refused, but this approval owner could not confirm settlement.",
                );
                // Consume only the approval answer. Never replay it, touch the original
                // owner's decision, or claim that a reply was delivered.
                true
            }
            TurnReply::Refused {
                reason,
                already_sent,
            } => {
                if !already_sent
                    && let Err(error) = self
                        .inner
                        .runner
                        .reply_not_sent(&answer_key(&ctx.job.key, 1))
                {
                    self.alert("backup_model_delivery_unsaved", &ctx.job.key, &error);
                    return false;
                }
                let store = &self.inner.store;
                let key = ctx.origin.key.clone();
                let now = self.now();
                // An answer to an approval is used up, so it isn't read again.
                let decided = ctx.job.key != key;
                let mut again = match self.read_alone(ck, !already_sent && !decided) {
                    Ok(again) => again,
                    Err(e) => {
                        self.alert("refusal_not_recorded", &key, &e);
                        return false;
                    }
                };
                let split = !again.is_empty() && !decided;
                // One shown only in part stays owed, unless it is now queued to be read whole.
                let whole_next: HashSet<&str> =
                    (again.iter().filter_map(|j| j.key.strip_suffix(ALONE))).collect();
                // A2A carries replies as plain text. Only once the provider has explicitly
                // refused, don't answer another agent's identical receipt with one of our own.
                let receipt = ctx.job.sense_id == "a2a"
                    && ctx.job.params.attachments.is_empty()
                    && matches!(ctx.job.params.content_blocks.as_slice(), [ContentBlock::Text { text }] if crate::runner::is_refusal_reply(text));
                // In a group nobody waits for an answer to what wasn't for the agent. A turn that
                // also answers owed messages isn't judged by its own: one of them may have been.
                let look = self.only_looks(ctx, ck);
                let overheard = look
                    || stream_id.is_none()
                        && !ctx.with_owed
                        && !owed::is_owed_replay(&ctx.job.key)
                        && !(already_sent
                            || decided
                            || ctx.job.is_news()
                            || ctx.job.tells_refused())
                        && self.only_overheard(ck, &key, &ctx.job.params);
                // The agent tells the chat itself, in one more turn. When that is refused too, or the
                // person already sees part of an answer, the harness's own line ends it. So it does for
                // another agent, and on a call, where the caller waits for an answer by its key. What
                // it had already sent may have promised the rest or been all of it, and nothing here
                // can tell which, so that turn reads those words and judges.
                let wrote = already_sent || look && self.wrote_before_a_tool(&ctx.job.key);
                let tells = (wrote || !(split || decided || overheard) && stream_id.is_none())
                    && !ctx.job.tells_refused()
                    && !["a2a", "voice"].contains(&ctx.job.sense_id.as_str())
                    && elsewhere == Say::Act;
                let tell = tells
                    .then(|| {
                        let part = stream_id.is_some();
                        self.tell_refused(ctx, &reason, already_sent, part, &again, ck)
                    })
                    .transpose();
                let untold = tell.is_err();
                let tell = tell.unwrap_or_else(|e| {
                    self.alert("refusal_not_told", &key, &e);
                    None
                });
                let notice = (!receipt && !split && !look && tell.is_none())
                    .then(|| {
                        crate::runner::refusal_notice(
                            store,
                            &key,
                            &ctx.sender.transport,
                            ctx.origin.friend_id.as_deref().map(|id| (id, id)),
                            ctx.origin.trust.min(ctx.sender.effective),
                            &self.inner.config.redactor,
                            now,
                        )
                    })
                    .transpose();
                let text = ctx.job.refusal_line(now, reason.asked());
                let says_line = (untold
                    || !(already_sent
                        || ctx.peer_has_it == Some(true)
                        || split
                        || overheard
                        || tell.is_some()
                        || receipt))
                    && (ctx.job.sense_id != "a2a" || ctx.job.params.transport_meta["peer"] == true);
                let kind = match stream_id {
                    Some(_) => OutboundKind::StreamFinal,
                    None => OutboundKind::Message,
                };
                // The last anybody does to tell them is on its way before its turn is over, so a
                // crash in between can't lose it. Nothing refused is in that turn, so it may run again.
                if says_line {
                    self.deliver_refusal(ctx, kind, stream_id.clone(), &text);
                    if ctx.copy_waiting {
                        return false;
                    }
                }
                let reason = ouro_core::ModelError::refusal_category(&reason).unwrap_or("refusal");
                let (mut joined, notes): (Vec<String>, _) = lock(&self.inner.convs)
                    .running
                    .get(ck)
                    .map(|c| {
                        (
                            c.turn
                                .absorbed
                                .iter()
                                .filter(|j| !j.is_handed())
                                .filter(|j| {
                                    !c.turn.cut.contains(&j.key)
                                        || whole_next.contains(j.key.as_str())
                                })
                                .map(|j| j.key.clone())
                                .collect(),
                            c.turn.notes.clone(),
                        )
                    })
                    .unwrap_or_default();
                if ctx.job.key != key {
                    joined.push(ctx.job.key.clone());
                }
                if let Err(e) = notice.and_then(|task| {
                    store.refuse_turn(&key, reason, task.as_ref(), &joined, &notes, now)
                }) {
                    self.alert("refusal_not_recorded", &key, &e.to_string());
                    // The message's own replay only settles it, so its telling goes on here.
                    self.queue_first(ck, tell.into_iter().collect());
                    return false;
                }
                ctx.refusal_settled = true;
                again.extend(tell);
                self.queue_first(ck, again);
                if !says_line && let Some(id) = stream_id.filter(|_| !self.taken_over(ctx.job)) {
                    self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id), "");
                }
                // An approval can be answered in another thread, and recovery has no open
                // mailbox, so use the session the decision belongs to.
                self.inner.runner.refusal_settled(session);
                true
            }
            TurnReply::Text(t) => {
                let kind = if stream_id.is_some() {
                    OutboundKind::StreamFinal
                } else {
                    OutboundKind::Message
                };
                let p = &ctx.job.params;
                let type_in = (stream.is_some()
                    && stream_id.is_none()
                    && identity::is_group(&p.transport, &p.transport_meta))
                .then_some(p);
                self.deliver(ctx, kind, stream_id, &t, type_in)
            }
            TurnReply::Silent | TurnReply::Rested | TurnReply::Sent => {
                if !sent
                    && !matches!(reply, TurnReply::Sent)
                    && let Err(error) = self
                        .inner
                        .runner
                        .reply_not_sent(&answer_key(&ctx.job.key, 1))
                {
                    self.alert("backup_model_delivery_unsaved", &ctx.job.key, &error);
                    return false;
                }
                if let (Some(id), Some(started)) = (stream_id, stream) {
                    match self.wait_stream_answer(ctx.job, &started.buffer) {
                        Ok(Some(key)) => match self.answer_status(&key) {
                            Ok(Some("receipt")) => {
                                return self.deliver(
                                    ctx,
                                    OutboundKind::StreamFinal,
                                    Some(id),
                                    &started.buffer,
                                    None,
                                );
                            }
                            Ok(_) => {}
                            Err(error) => {
                                self.alert("outbound_repeat_check_failed", &ctx.job.key, &error)
                            }
                        },
                        // A message another copy finished is no longer this one's to close.
                        Ok(None) if self.taken_over(ctx.job) => {}
                        Ok(None) => {
                            // Finish the display only. A failed edit must never resend it as a message.
                            let _ = self.send_outbound_unjournaled(
                                ctx,
                                OutboundKind::StreamFinal,
                                Some(id),
                                &started.buffer,
                            );
                        }
                        Err(error) => {
                            self.alert("outbound_repeat_check_failed", &ctx.job.key, &error)
                        }
                    }
                }
                if sent {
                    ctx.wrote = true;
                    // An answer in several messages arrived only if each did. A recovery turn's is
                    // judged in `recover`.
                    let arrived = || {
                        let mut own = self.written(ctx);
                        own.retain(|w| w.by == ctx.origin.key);
                        !own.is_empty() && own.iter().all(|w| w.confirmed)
                    };
                    if owed::is_owed_replay(&ctx.job.key) && !ctx.recovering && !arrived() {
                        let why = "its answer may not have arrived";
                        if let Err(e) = self.inner.store.note_turn_error(&ctx.job.key, why) {
                            self.alert("turn_not_settled", &ctx.job.key, &e.to_string());
                        }
                        ctx.unsure = true;
                    }
                    return true;
                }
                // Somebody spoke over it, which isn't choosing silence. What it had sent by then may
                // have been only that it was on it.
                if ctx.cut_off && ctx.recovering {
                    return true;
                }
                if ctx.cut_off && owed::is_owed_replay(&ctx.job.key) {
                    let store = &self.inner.store;
                    if let Err(e) = store.note_turn_error(&ctx.job.key, "somebody spoke over it") {
                        self.alert("turn_not_settled", &ctx.job.key, &e.to_string());
                        self.book_replay(ctx.job, ctx.attempt);
                        return false;
                    }
                    self.note_tried(&ctx.job.key, &ctx.job.sense_id, false);
                    return true;
                }
                // It read what became of the news, or what they had already got, and chose to leave it
                // at that. A person whose message got nothing waits, and the turn that tells them
                // doesn't have their words, so it can't know that they want no answer.
                if ctx.job.tells_refused() && !(chose && ctx.job.may_leave_refused()) {
                    let text = ctx.job.refusal_line(self.now(), None);
                    return self.deliver(ctx, OutboundKind::Message, None, &text, None);
                }
                let answers = lock(&self.inner.direct_answers)
                    .iter()
                    .filter(|answer| answer.chat == ck && answer.owns_answer())
                    .cloned()
                    .collect::<Vec<_>>();
                for answer in answers {
                    let received = self
                        .completion_answers(&answer, &answer_key(&ctx.job.key, 1))
                        .and_then(|matches| {
                            if matches {
                                self.answer_status(&answer.key)
                                    .map(|status| status == Some("receipt"))
                            } else {
                                Ok(false)
                            }
                        });
                    match received {
                        Ok(true) => {
                            ctx.wrote = true;
                            return true;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            self.alert("outbound_repeat_check_failed", &ctx.job.key, &error);
                            return false;
                        }
                    }
                }
                ctx.rested = true;
                ctx.echoed = echoed;
                // Silent because another copy answers: it stays owed here until that one has.
                let left = self.gave_way(&ctx.job.key);
                if owed::is_owed_replay(&ctx.job.key) && !echoed && !left {
                    self.settle_judged(ctx);
                }
                self.inner
                    .store
                    .mark_unanswered(&ctx.job.key, self.now())
                    .is_ok()
            }
            TurnReply::NeedsApproval(prompt) => {
                if ctx.sent == 0 {
                    self.tell_first(ctx.job, OutboundKind::Message);
                    match self.answered_elsewhere(ctx.job) {
                        Say::Done => return true,
                        Say::Wait => return self.wait_for_copy_decision(ctx),
                        Say::Act => {}
                    }
                    self.answers_itself(&ctx.job.key);
                }
                let (before, arguments) = self.asked_arguments(&prompt);
                let p = &ctx.job.params;
                let in_a_group = identity::is_group(&p.transport, &p.transport_meta);
                let ui = approval_card(&prompt, &arguments, in_a_group);
                let last = ctx.sent + 1 + before.len() as u32;
                let before_keys = (ctx.sent + 1..last).map(|n| answer_key(&ctx.job.key, n));
                let before_keys = before_keys.collect();
                let out_key = answer_key(&ctx.job.key, last);
                let identity = ApprovalIdentity {
                    checkpoint_id: prompt.checkpoint_id.clone(),
                    digest: prompt.digest.clone(),
                };
                let mut pending = PendingApproval {
                    origin: Some(ctx.origin.clone()),
                    id: 0,
                    session_id: ctx.session_id.clone(),
                    out_key,
                    before: before_keys,
                    prompt,
                    ui: ui.clone(),
                    first: decisions::first_reply(),
                    opened_at_ms: self.now(),
                    delivered: false,
                };
                // The chat's other requests keep waiting, each under numbers of its own.
                let now = self.now();
                let (gone, waiting): (Vec<_>, Vec<_>) = self
                    .waiting_cards(ck)
                    .into_iter()
                    .partition(|p| pending.replaces(p) || p.expired(now));
                let asked = self.numbers_asked(&ctx.job.params.conversation_id);
                let replies = pending.ui.actions.len() as u64;
                let first = self.free_number(decisions::first_reply() as u64, |n| {
                    (n..n + replies).any(|n| asked.contains(&n) || waiting.iter().any(|p| p.has(n)))
                }) as usize;
                pending.first = first;
                // Kept before the card goes out so digest-bound button replies and post-receipt
                // recovery still find it, while typed replies remain ineligible until outbound
                // delivery confirms success.
                if let Err(e) = self.decisions().open_approval(ck, &mut pending) {
                    self.decision_store_failed("open", &e);
                    return false;
                }
                for old in gone {
                    let expired = old.expired(now);
                    self.let_card_go(ck, old.id, if expired { "expired" } else { "replaced" });
                }
                let (id, summary) = (pending.id, pending.prompt.summary.clone());
                lock(&self.inner.approvals)
                    .entry(ck.to_string())
                    .or_default()
                    .push(pending);
                let kind = if stream_id.is_some() {
                    OutboundKind::StreamFinal
                } else {
                    OutboundKind::Message
                };
                // The number goes out only after everything it answers for.
                let mut all_settled = true;
                for (nth, part) in before.iter().enumerate() {
                    let sent = ctx.sent;
                    all_settled &= self.deliver(ctx, OutboundKind::Message, None, part, None);
                    if ctx.sent == sent {
                        return false;
                    }
                    if !self.is_out(&answer_key(&ctx.job.key, ctx.sent)) {
                        let part = format!("part {} of {}", nth + 1, before.len());
                        let asked = (id, &*identity.checkpoint_id, &*summary);
                        return self.card_not_shown(ctx, ck, asked, &part, stream_id)
                            && all_settled;
                    }
                }
                let delivered = self.deliver_approval(
                    ctx,
                    kind,
                    stream_id,
                    &compose::text_fallback(&ui, first),
                    ui,
                    identity.clone(),
                );
                if delivered {
                    self.confirm_approval_delivered(&identity.checkpoint_id, &identity.digest);
                }
                delivered && all_settled
            }
            TurnReply::Failed {
                retryable,
                outage,
                detail,
            } => {
                if let Some(id) = stream_id.filter(|_| !self.taken_over(ctx.job)) {
                    // Closing the failed attempt's stream is housekeeping, not an answer.
                    self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id), "");
                }
                self.on_failure(ctx, retryable, outage, &detail)
            }
        }
    }

    /// Ends the request `(id, checkpoint, summary)` whose `part` isn't known to have arrived, before
    /// anybody is asked, and tells the chat's next turn.
    fn card_not_shown(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        (id, checkpoint, summary): (u64, &str, &str),
        part: &str,
        stream_id: Option<String>,
    ) -> bool {
        if let Some(id) = stream_id {
            self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id), "");
        }
        let text = format!(
            "Your request for a yes ({summary}) was too long for one message, and {part} isn't \
             known to have arrived here. So nobody was asked, and it didn't run. If it is still \
             needed, ask again, with less in it if you can."
        );
        let store = &self.inner.store;
        let told = store
            .retire_approval_with_disposition(checkpoint, ApprovalDisposition::Expired)
            .map_err(|e| e.to_string())
            .and_then(|_| {
                let from = (ctx.session_id.as_str(), ctx.sender.effective);
                let key = format!("card_not_shown:{checkpoint}");
                let (sense, asked) = (&ctx.job.sense_id, &ctx.job.params);
                self.put_in_chat(sense, asked, from, None, &key, &text)
            });
        if let Err(e) = told {
            self.alert("card_not_shown", &ctx.job.key, &e);
            return false;
        }
        self.let_card_go(ck, id, "not shown");
        true
    }

    fn on_failure(&self, ctx: &mut Ctx<'_>, retryable: bool, outage: bool, detail: &str) -> bool {
        ctx.wrote |= self.wrote_here(ctx);
        if ctx.recovering {
            // The recovery turn failed too: the owner hears it once, privately, and the turn
            // it answered for stays settled as it was, still owed.
            ctx.recovery_failed = true;
            let detail = failure_detail(&self.inner.config.redactor, detail);
            self.emit(
                "recovery_turn_failed",
                Level::Error,
                &[("key", json!(ctx.job.key)), ("detail", json!(detail))],
            );
            self.note_tried(&ctx.job.key, &ctx.job.sense_id, false);
            let owner = self.inner.friends.owner();
            self.tell_owner_of_failure(ctx, owner.as_ref(), outage, false, &detail);
            self.say_refused_after_failure(ctx);
            return true;
        }
        let max = self.inner.config.max_turn_attempts;
        let detail = failure_detail(&self.inner.config.redactor, detail);
        // First, so a crash between the two can't lose why the replay stopped.
        self.note_outage(&ctx.job.key, outage);
        // Only a retryable failure goes back to `pending` for another attempt. Any other is
        // settled now: the turn stays `running`, keeps why it failed, and `process` completes it.
        // One out of attempts stays `running` too while a clean start answers for it below.
        let store = &self.inner.store;
        let status = if retryable && outage {
            Some(store.fail_turn(&ctx.job.key, &detail, max))
        } else if retryable {
            Some(store.fail_turn_before_clean_start(&ctx.job.key, &detail, max))
        } else {
            if let Err(e) = self.inner.store.note_turn_error(&ctx.job.key, &detail) {
                // Settled without it, the failure would pass for an answer.
                self.alert("turn_not_settled", &ctx.job.key, &e.to_string());
                self.book_replay(ctx.job, ctx.attempt);
                return false;
            }
            None
        };
        self.emit(
            "turn_failed",
            if retryable { Level::Warn } else { Level::Error },
            &[
                ("key", json!(ctx.job.key)),
                ("attempt", json!(ctx.attempt)),
                ("outage", json!(outage)),
                ("retryable", json!(retryable)),
                ("detail", json!(detail)),
            ],
        );
        let abandoned = matches!(status, Some(Ok(TurnStatus::Abandoned)));
        // An outage keeps the turn for replay until the attempt bound abandons it.
        let finished = abandoned || status.is_none();
        if let Some(Err(e)) = &status {
            self.alert("turn_not_settled", &ctx.job.key, &e.to_string());
            self.book_replay(ctx.job, ctx.attempt);
        }
        if matches!(status, Some(Ok(TurnStatus::Pending))) {
            if ctx.stalled {
                self.go_on_after_stall(ctx, &detail);
            } else {
                self.book_replay(ctx.job, ctx.attempt);
            }
            // A turn says it failed once: a replay that fails again stays quiet.
            if self.told_earlier(&ctx.job.key, ctx.attempt) {
                return finished;
            }
        }
        // After a round that was given up, whoever has to know of it already does.
        if abandoned && !ctx.again {
            self.alert(
                "turn_abandoned",
                &ctx.job.key,
                &format!("gave up after {} attempts", ctx.attempt),
            );
        }
        let owner = self.inner.friends.owner();
        if !finished {
            // Its replay will answer; meanwhile only the owner hears of an outage, privately.
            if outage {
                self.tell_owner_of_failure(ctx, owner.as_ref(), true, true, &detail);
            }
            return finished;
        }
        self.note_tried(&ctx.job.key, &ctx.job.sense_id, outage);
        if !outage {
            let streak = self.failure_streak(&ctx.job.params);
            if streak == FAILURE_STREAK && !ctx.again {
                self.flag_failure_streak(ctx, owner.as_ref(), streak, &detail);
            }
            // Settled without an answer: a recovery turn decides what to do about it, in the
            // agent's own words. If it fails too, `on_failure` runs again with `recovering`.
            self.recover(ctx, &detail, streak);
            if ctx.put_back {
                return false;
            }
            if abandoned {
                // A bound of no attempts abandons it now, unless the clean start was refused.
                let _ = store.fail_turn(&ctx.job.key, &detail, 0);
            }
            return finished;
        }
        // Told at its first try that it will be tried again, they know: it still will be.
        if !self.told_earlier(&ctx.job.key, ctx.attempt) {
            self.tell_owner_of_failure(ctx, owner.as_ref(), true, false, &detail);
        }
        self.say_refused_after_failure(ctx);
        finished
    }

    /// The turn that was to tell the chat of a refusal failed for good, so the fixed line does,
    /// unless it had written there already.
    fn say_refused_after_failure(&self, ctx: &mut Ctx<'_>) {
        if ctx.job.tells_refused() && ctx.sent == 0 && !ctx.wrote {
            let text = ctx.job.refusal_line(self.now(), None);
            self.deliver(ctx, OutboundKind::Message, None, &text, None);
        }
    }

    /// Whether the turn wrote to the chat it answers, with `send_message`, before it failed.
    fn wrote_here(&self, ctx: &Ctx<'_>) -> bool {
        // After an approval, what the turn sends is kept under the turn that asked for it.
        let (session, key, job) = (&ctx.session_id, &ctx.origin.key, ctx.job);
        let to = chat_of(&job.sense_id, &job.params.conversation_id);
        let runner = &self.inner.runner;
        runner.already_sent(session, key, &to).unwrap_or(false)
    }

    /// What this turn, and every other try at the message it answers, sent to its chat with
    /// `send_message`, oldest first.
    fn written(&self, ctx: &Ctx<'_>) -> Vec<Wrote> {
        let (job, message) = (ctx.job, ouro_arc::answers(&ctx.origin.key));
        let to = chat_of(&job.sense_id, &job.params.conversation_id);
        self.inner.runner.wrote(&ctx.session_id, message, &to)
    }

    /// What the failed turn was asked, given as `asked`, and what else it read, each on its own: a
    /// question sent right after a long paste is not cut off with it.
    fn recovery_messages(&self, ctx: &Ctx<'_>, ck: &str, asked: String) -> (String, Vec<AlsoRead>) {
        let turn = self.on_conv(ck, |conv| {
            let turn = &conv.turn;
            let absorbed = turn.absorbed.clone();
            (
                turn.opening.clone(),
                absorbed,
                turn.opened_with,
                turn.answers(),
            )
        });
        let Some((opening, absorbed, opened_with, opened)) = turn else {
            return (asked, Vec::new());
        };
        let read = absorbed.iter().enumerate();
        let read = read.filter(|(_, job)| !job.is_handed() && !owed::is_owed_replay(&job.key));
        let others = read.filter_map(|(at, job)| {
            let words = self.quoted_alone(job)?;
            Some(AlsoRead {
                key: job.key.clone(),
                with_it: at < opened_with,
                apart: reply_target(&job.params) != opened && gives_address(&words),
                words,
            })
        });
        let others = others.collect();
        let alone = opened_with == 0 || owed::is_owed_replay(&ctx.job.key);
        let opening = (!alone).then(|| self.quoted_alone(&opening)).flatten();
        (opening.unwrap_or(asked), others)
    }

    /// What a turn read of `job`, without the rest of its burst. One that can't steer, such as a
    /// message being tried again, has its words only in its content.
    fn quoted_alone(&self, job: &Job) -> Option<String> {
        if job.steer.is_some() {
            return job.as_read();
        }
        let words = job.params.content_blocks.iter().filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        });
        let words = words.collect::<Vec<_>>().join("\n");
        let notes = job.file_notes();
        if words.trim().is_empty() && notes.is_empty() {
            return None;
        }
        let heading = self.heading_with_address(&job.sense_id, &job.params);
        let heading = heading.filter(|heading| !words.contains(heading));
        let lines = job.waited.clone().into_iter().chain(heading);
        let lines = lines.chain((!words.trim().is_empty()).then_some(words));
        Some(lines.chain(notes).collect::<Vec<_>>().join("\n"))
    }

    /// Runs the recovery turn for a turn that failed without an answer. It runs in the same
    /// conversation on a clean context (none of the stored history, in case something in it
    /// caused the failure) and its message says what failed, what was asked and what the agent
    /// last sent there. The agent decides: answer in its own words (delivered as the turn's
    /// answer), stay quiet with NO_REPLY, tell its owner or record friction with its tools.
    fn recover(&self, ctx: &mut Ctx<'_>, detail: &str, streak: u32) {
        let p = &ctx.job.params;
        self.note_unshown(p, &ctx.job.key, true);
        let ck = conv_key(&p.transport, &p.conversation_id);
        let recent = self.recent_sends(LANDED, p, Some(p), 0, RECENT_SENDS);
        let (asked, earlier, check_first) = self.recovery_owed(ctx);
        ctx.owes(&earlier);
        // All it read is from the one person whose message it opened with.
        ctx.also_answers.extend(self.read_by_turn(&ck));
        let mut shown: Vec<String> = owed::quoted_whole(&earlier, false)
            .iter()
            .map(|m| m.inbound_key.clone())
            .collect();
        self.note_shown(&ctx.job.key, &owed::quoted_whole(&earlier, false));
        let earlier_quote = (!earlier.is_empty()).then(|| self.quote_owed(&earlier, false));
        let (asked, others) = self.recovery_messages(ctx, &ck, asked);
        // A quote that was cut may have lost the question, so what it is of stays owed, even when the
        // failed turn wrote after reading it whole: that may have been only a promise. A retry's own
        // message doesn't: were it owed again, each try could fail and answer anew, and hold back
        // the older ones. So its quote has both ends of it.
        let own_whole = recovery_quote_is_whole(&asked);
        let own_done = own_whole || owed::is_owed_replay(&ctx.job.key);
        let asked = match own_done && !own_whole {
            true => both_ends(&asked),
            false => asked,
        };
        let cut = others.iter();
        let cut = cut.filter(|o| !recovery_quote_is_whole(&o.words));
        let mut cut: Vec<String> = cut.map(|o| o.key.clone()).collect();
        cut.extend((!own_done).then(|| ctx.job.key.clone()));
        if let Err(e) = (self.inner.store).note_cut(&ctx.job.key, &cut, self.now()) {
            self.alert("unshown_not_noted", &ctx.job.key, &e.to_string());
        }
        self.on_conv(&ck, |conv| conv.turn.cut = cut);
        // Side words about the first of the messages the turn took in say nothing of the rest.
        let joined = self.inner.store.joined_to(&ctx.job.key).unwrap_or_default();
        let alone = joined.is_empty() && others.is_empty();
        let beside = self
            .told_beside(&ck, &ctx.job.key, &ctx.job.sense_id, &p.conversation_id)
            .filter(|_| alone);
        let written = self.written(ctx);
        let arrived = !written.is_empty() && written.iter().all(|w| w.confirmed);
        let imessage = p.transport == "imessage";
        let check_first = check_first || imessage && written.iter().any(|w| !w.confirmed);
        let check_before_resend = matches!(p.transport.as_str(), "imessage" | "mail" | "a2a");
        let wrote: String = (written.iter())
            .map(|w| format!("- {}\n", owed::sent_words(w, check_before_resend)))
            .collect();
        let mail_or_a2a_uncertain = matches!(p.transport.as_str(), "mail" | "a2a")
            && (written.iter().any(|w| !w.confirmed)
                || earlier.iter().any(|m| self.uncertain_mail_or_a2a(m)));
        let heard = if mail_or_a2a_uncertain {
            Heard::UnconfirmedMailOrA2A
        } else {
            match (check_first, ctx.wrote || !written.is_empty()) {
                (true, _) => Heard::Unsure,
                (false, true) => Heard::Wrote,
                (false, false) if beside.is_some() => Heard::Beside,
                (false, false) => Heard::Nothing,
            }
        };
        let said = beside.map(|(_, said)| said).unwrap_or_default();
        let brief = recovery_brief(
            detail,
            streak,
            (&asked, &others),
            earlier_quote.as_deref(),
            &recent,
            self.now(),
            (heard, said.as_str(), wrote.as_str()),
        );
        self.emit(
            "recovery_turn",
            Level::Warn,
            &[("key", json!(ctx.job.key)), ("attempt", json!(ctx.attempt))],
        );
        ctx.recovering = true;
        ctx.own_whole = own_whole;
        let session_id = ctx.session_id.clone();
        let wrote_before = std::mem::take(&mut ctx.wrote) || !wrote.is_empty();
        let finished = self.run_model(ctx, &ck, &session_id, brief, Vec::new());
        // Its answer may have been left to another copy, which settles nothing here.
        let gave_way = self.gave_way(&ctx.job.key);
        let answered = !ctx.recovery_failed
            && ctx.sent > 0
            && !self.in_doubt(&answer_key(&ctx.job.key, ctx.sent));
        // It was told of all the failed turn had read and of what it sent, so what it decided holds
        // for all of it. What the failed turn wrote may have been only a promise, so on its own it
        // settles nothing (ouroboros#5475).
        let decided = !ctx.recovery_failed
            && !gave_way
            && !ctx.cut_off
            && (answered || ctx.sent == 0 && (ctx.wrote || ctx.rested));
        // An answer of its own that isn't known to have arrived leaves the message owed.
        let after = if ctx.wrote {
            self.written(ctx)
        } else {
            Vec::new()
        };
        let own = after.get(written.len()..).unwrap_or_default();
        let wrote_now = !own.is_empty() && own.iter().all(|w| w.confirmed);
        let quiet = ctx.rested && !ctx.wrote && !ctx.echoed;
        ctx.wrote |= wrote_before;
        // Silence settles nothing when what it was shown may not have arrived, when it saw only the
        // start of the message, or while something older is owed there, which would settle with it.
        let silence = quiet && wrote_before && arrived && own_whole && !self.owes_older(ctx);
        if finished && decided && (answered || wrote_now || silence) {
            self.settle_read(&ck, &ctx.job.key);
        } else if finished && !ctx.recovery_failed && !gave_way && ctx.sent == 0 && ctx.rested {
            shown.extend(self.read_whole(&ck, &ctx.job.key));
            shown.iter().for_each(|key| self.note_left_unanswered(key));
        }
    }

    /// Settles the message `key` of the turn running in `ck`, with everything that turn read whole.
    fn settle_read(&self, ck: &str, key: &str) {
        let read = self.read_whole(ck, key);
        read.iter().for_each(|key| self.settle_owed(key));
    }

    /// The messages the turn running in `ck` read after it opened.
    fn read_by_turn(&self, ck: &str) -> Vec<String> {
        let read = self.on_conv(ck, |conv| {
            let read = conv.turn.absorbed.iter().filter(|job| !job.is_handed());
            read.map(|job| job.key.clone()).collect()
        });
        read.unwrap_or_default()
    }

    /// The message `key` of the turn running in `ck` and everything that turn read, without those
    /// its recovery was shown only the start of.
    fn read_whole(&self, ck: &str, key: &str) -> Vec<String> {
        let cut = self.on_conv(ck, |conv| conv.turn.cut.clone());
        let cut = cut.unwrap_or_default();
        let read = std::iter::once(key.to_string()).chain(self.read_by_turn(ck));
        read.filter(|key| !cut.contains(key)).collect()
    }

    fn settle_owed(&self, key: &str) {
        if let Err(e) = self.inner.store.settle_owed(key, self.now()) {
            self.emit(
                "owed_settle_failed",
                Level::Warn,
                &[("key", json!(key)), ("error", json!(e.to_string()))],
            );
        }
    }

    /// How many turns in a row the chat `p` came from has failed, counting one failing now: its
    /// settled turns back to the last that answered. It is read from the turn journal (a turn
    /// that failed keeps its error, even once a recovery turn answered for it), so it survives
    /// a restart. Turns still waiting for a replay don't count yet.
    fn failure_streak(&self, p: &InboundParams) -> u32 {
        if [&p.transport, &p.conversation_id]
            .iter()
            .any(|v| v.contains('\0'))
        {
            return 0;
        }
        let sql = format!(
            "WITH chat AS (SELECT i.seq, t.status, CASE WHEN NOT EXISTS (SELECT 1 FROM control_flags f \
             WHERE f.name = 'turn-refused:' || t.inbound_key AND f.value = 1) THEN t.last_error END AS last_error FROM inbound_journal i \
             JOIN turn_attempts t ON t.inbound_key = i.idempotency_key \
             WHERE i.transport = {transport} \
             AND json_extract(i.payload, '$.params.conversation_id') = {conversation} \
             AND t.attempts > 0 \
             AND json_type(i.payload, '$.params.transport_meta.relay') IS NULL) \
             SELECT count(*) AS n FROM chat \
             WHERE (status = 'abandoned' OR (status <> 'pending' AND last_error IS NOT NULL)) \
             AND seq > coalesce((SELECT max(seq) FROM chat \
             WHERE status = 'completed' AND last_error IS NULL), 0)",
            transport = sql_text(&p.transport),
            conversation = sql_text(&p.conversation_id),
        );
        let found = self.inner.store.query_readonly(
            &sql,
            QueryOptions {
                max_rows: 1,
                max_bytes: DEFAULT_QUERY_MAX_BYTES,
            },
        );
        found
            .ok()
            .and_then(|r| r.rows.first()?.get("n")?.as_u64())
            .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// A chat has failed `streak` turns in a row: a friction record says so, and the owner
    /// hears it once, privately. Nothing goes to the chat itself.
    fn flag_failure_streak(
        &self,
        ctx: &mut Ctx<'_>,
        owner: Option<&FriendRecord>,
        streak: u32,
        detail: &str,
    ) {
        let p = &ctx.job.params;
        let failing = conv_key(&p.transport, &p.conversation_id);
        let label = self.chat_label(ctx);
        let chat_digest = digest_of(&json!(failing));
        self.emit(
            "failure_streak",
            Level::Warn,
            &[("key", json!(ctx.job.key)), ("streak", json!(streak))],
        );
        self.inner.runner.report_friction(&FrictionNote {
            session_id: ctx.session_id.clone(),
            component: "sense-host".into(),
            symptom: format!("{label} failed {streak} turns in a row"),
            fingerprint: format!("failure-streak-{}", &chat_digest[..12]),
            evidence: format!("chat {failing}; last error: {detail}"),
        });
        let reason = short_reason(detail, false);
        ctx.flagged = self.have_owner_told(ctx, owner, detail, |own_chat, label| {
            let whose = if own_chat {
                "My turns in our chat have".to_string()
            } else {
                format!("Turns in {label} have")
            };
            (
                format!("failure-streak:{failing}"),
                format!(
                    "{whose} failed {streak} times in a row (last: {reason}); something in its \
                     history may keep breaking them."
                ),
                format!(
                    "Your last {streak} turns in {} failed, one after the other. The last error, \
                     as reported: {}. Something in that chat's stored history may keep breaking \
                     them. You will keep trying there.",
                    telling::named(label),
                    telling::named(&reason),
                ),
            )
        });
    }

    /// The last `most` messages the agent sent to `chat`'s conversation from `since_ms` on, of
    /// those the SQL condition `which` picks, newest first: when each went out (Unix ms) and its
    /// text. With `answering`, only those for the person whose ask it passes on.
    fn recent_sends(
        &self,
        which: &str,
        chat: &InboundParams,
        answering: Option<&InboundParams>,
        since_ms: u64,
        most: usize,
    ) -> Vec<(u64, String)> {
        let (transport, conversation_id) = (&chat.transport, &chat.conversation_id);
        // Who each was for is read below, so the newest few may all be somebody else's.
        let rows = match answering {
            Some(p) if p.transport == "a2a" => DEFAULT_QUERY_MAX_ROWS,
            _ => most,
        };
        if [transport, conversation_id]
            .iter()
            .any(|v| v.contains('\0'))
        {
            return Vec::new();
        }
        let sql = format!(
            "SELECT j.attempted_at_ms AS at, {words} AS text, \
             json_extract(p.payload, '$.asked_by') AS asked_by \
             FROM side_effect_journal j \
             JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key \
             WHERE j.action = {action} AND {which} AND j.attempted_at_ms >= {since_ms} \
             AND json_extract(p.payload, '$.transport') = {transport} \
             AND json_extract(p.payload, '$.conversation_id') = {conversation} \
             AND {words} IS NOT NULL \
             ORDER BY j.attempted_at_ms DESC LIMIT {limit}",
            words = "CASE WHEN trim(coalesce($SAID$, '')) <> '' THEN $SAID$ \
                     WHEN json_array_length(p.payload, '$.attachments') > 0 \
                     THEN '(a file, with no words)' END"
                .replace("$SAID$", ouro_arc::SAID_SQL),
            action = sql_text(method::OUTBOUND),
            transport = sql_text(transport),
            conversation = sql_text(conversation_id),
            limit = rows,
        );
        let found = self.inner.store.query_readonly(
            &sql,
            QueryOptions {
                max_rows: rows,
                max_bytes: DEFAULT_QUERY_MAX_BYTES,
            },
        );
        found
            .map(|r| r.rows)
            .unwrap_or_default()
            .into_iter()
            .filter(|row| {
                let saved = row.get("asked_by").and_then(Value::as_str);
                let sent_for = saved.and_then(|s| serde_json::from_str(s).ok());
                answering.is_none_or(|p| identity::sent_for_asker(p, &sent_for.unwrap_or_default()))
            })
            .filter_map(|row| {
                let at = row.get("at")?.as_u64()?;
                Some((at, row.get("text")?.as_str()?.to_string()))
            })
            // told: both briefs that list these call them the newest, with how many at most.
            .take(most)
            .collect()
    }

    /// Tells the owner, once and briefly in their own 1:1 on the same sense, that a turn went
    /// unanswered: `will_retry` while its replay waits out an outage, otherwise because the
    /// recovery turn could not run or failed too. Repeats for the same chat collapse on the
    /// notice ladder, a pause holds it like any unprompted note, and with no owner chat known
    /// nothing is sent. No other chat ever hears of a failure. What the turn, or a side turn, had
    /// written there may have been the answer or only a promise, so then the notice says so. A
    /// message is told of once: while it stays owed the host keeps trying, and a later try that
    /// fails changes nothing for them.
    fn tell_owner_of_failure(
        &self,
        ctx: &mut Ctx<'_>,
        owner: Option<&FriendRecord>,
        outage: bool,
        will_retry: bool,
        detail: &str,
    ) {
        if ctx.flagged {
            return;
        }
        if owed::is_owed_replay(&ctx.job.key) {
            let told = |key: &str| {
                let turn = self.inner.store.turn_attempt(key).ok().flatten();
                turn.is_some_and(|turn| self.told_earlier(key, turn.attempts + 1))
            };
            // One that joined another message's turn was told of under that one's key.
            let owed = self.owed_here(&ctx.job.params, &ctx.job.key);
            if told(&ctx.job.key) || owed.iter().any(|m| told(&m.inbound_key)) {
                return;
            }
        }
        let p = &ctx.job.params;
        let failing = conv_key(&p.transport, &p.conversation_id);
        let reason = short_reason(detail, outage);
        let (recovering, key) = (ctx.recovering, ctx.job.key.clone());
        // Whether they are known to have got what was written about it.
        let wrote = self.written(ctx);
        let written = if ctx.wrote || !wrote.is_empty() {
            Some(wrote.iter().all(|w| w.confirmed))
        } else {
            self.told_beside(&failing, &key, &ctx.job.sense_id, &p.conversation_id)
                .map(|(arrived, _)| arrived)
        };
        let notice = |own_chat: bool, label: &str| {
            // In the owner's own chat the notice speaks of "my answer"; elsewhere it names the chat.
            let (what, there) = if own_chat {
                ("My answer".to_string(), "")
            } else {
                (format!("A turn in {label}"), " there")
            };
            let yet = match (written, own_chat) {
                (None, _) if will_retry => format!(", so I haven't answered{there} yet"),
                (None, _) => format!(", so I haven't answered{there} yet. I'll keep trying"),
                (Some(true), true) => {
                    ". I'd written to you about it before that, so you may have your answer".into()
                }
                (Some(true), false) => {
                    ". I'd written there about it before that, so they may have their answer".into()
                }
                (Some(false), _) => {
                    ". I'd written something about it before that, but can't tell if it arrived"
                        .into()
                }
            };
            let since = match written {
                None => "Whoever wrote there has had no answer yet. You will keep trying.",
                Some(true) => {
                    "You had written there about it before that, so they may have their answer."
                }
                Some(false) => {
                    "You had written something there about it before that, but it isn't known if it \
                     arrived."
                }
            };
            let fact = format!(
                "Your turn in {} failed, and so did the turn that was to recover it. The error, as \
                 reported: {}. {since}",
                telling::named(label),
                telling::named(&reason),
            );
            // One outage notice covers every chat it holds up; giving up is told once per turn;
            // a failed recovery once per chat while the ladder holds.
            if will_retry {
                (
                    "provider-outage".to_string(),
                    format!(
                        "{what} couldn't reach my model ({reason}){yet}; I'll retry when it's back."
                    ),
                    fact,
                )
            } else if outage && !recovering {
                (
                    format!("turn-abandoned:{key}"),
                    format!("{what} still couldn't reach my model ({reason}){yet}."),
                    fact,
                )
            } else {
                (
                    format!("away-failure:{failing}"),
                    format!("{what} failed ({reason}) and I couldn't recover{yet}."),
                    fact,
                )
            }
        };
        if outage {
            self.tell_owner(ctx, owner, detail, |own_chat, label| {
                let (dedupe, text, _) = notice(own_chat, label);
                (dedupe, text)
            });
        } else {
            self.have_owner_told(ctx, owner, detail, notice);
        }
    }

    /// Tells the owner, in their own 1:1 on the same sense, that a turn has died `stalls` times and
    /// goes on after a wait. Repeats for the same turn widen on the notice ladder. It is told even
    /// when the turn had written to its chat: the work isn't finished.
    fn tell_owner_of_stalls(
        &self,
        ctx: &mut Ctx<'_>,
        owner: Option<&FriendRecord>,
        stalls: u32,
        detail: &str,
    ) {
        let key = format!("turn-stalled:{}", ctx.job.key);
        self.have_owner_told(ctx, owner, detail, |own_chat, label| {
            let (what, it) = if own_chat {
                ("My answer".to_string(), "it")
            } else {
                (format!("A turn in {label}"), "there")
            };
            let text = format!(
                "{what} has got stuck {stalls} times, so I haven't finished {it} yet. I'm still \
                 trying, with a wait between tries."
            );
            let fact = format!(
                "Your turn in {} has got stuck {stalls} times, so what was asked there isn't \
                 finished. You are still trying, with a wait between tries.",
                telling::named(label),
            );
            (key, text, fact)
        });
    }

    /// Sends the owner one notice about the chat `ctx` is in, in their own 1:1 on the same
    /// sense, in fixed words: for when the model can't be asked. `notice` gets whether that is the
    /// owner's own chat and the chat's name, and returns the notice's dedupe key and its text. The
    /// agent's next turn there hears of it. With no owner chat known an alert carrying `detail` is
    /// raised instead. Returns whether the owner is told.
    fn tell_owner(
        &self,
        ctx: &mut Ctx<'_>,
        owner: Option<&FriendRecord>,
        detail: &str,
        notice: impl FnOnce(bool, &str) -> (String, String),
    ) -> bool {
        self.notify_owner(ctx, owner, detail, |own_chat, label| {
            let (dedupe, text) = notice(own_chat, label);
            (dedupe, text, None)
        })
    }

    /// As [`Self::tell_owner`], but the agent says it, in a turn of its own in the owner's chat:
    /// `notice` also returns what it is told. The text goes out when that is the chat that failed,
    /// or the agent can't say it.
    fn have_owner_told(
        &self,
        ctx: &mut Ctx<'_>,
        owner: Option<&FriendRecord>,
        detail: &str,
        notice: impl FnOnce(bool, &str) -> (String, String, String),
    ) -> bool {
        self.notify_owner(ctx, owner, detail, |own_chat, label| {
            let (dedupe, text, fact) = notice(own_chat, label);
            (dedupe, text, Some(fact))
        })
    }

    fn notify_owner(
        &self,
        ctx: &mut Ctx<'_>,
        owner: Option<&FriendRecord>,
        detail: &str,
        notice: impl FnOnce(bool, &str) -> (String, String, Option<String>),
    ) -> bool {
        let p = &ctx.job.params;
        let owner_conversation =
            owner.and_then(|o| self.chat_with(&ctx.job.sense_id, &p.transport, &o.id));
        let owner_conversation = owner_conversation.map(|(_, conversation)| conversation);
        let Some(owner_conversation) = owner_conversation else {
            self.emit(
                "failure_notice_withheld",
                Level::Warn,
                &[
                    ("key", json!(ctx.job.key)),
                    ("reason", json!("no_owner_chat")),
                ],
            );
            if !ctx.again {
                self.alert(
                    "turn_failed_unreported",
                    &ctx.job.key,
                    &format!(
                        "a turn in {} failed and no owner chat is known to tell: {detail}",
                        self.chat_label(ctx)
                    ),
                );
            }
            return false;
        };
        // In the owner's own chat a first attempt's notice answers them, so a pause lets it
        // through; anything else is the agent speaking unprompted.
        let own_chat = owner_conversation == p.conversation_id;
        let answering = own_chat && ctx.attempt == 1;
        if !answering && let Err(why) = self.check_unprompted(&ctx.job.sense_id) {
            self.withheld(&ctx.job.key, &why);
            return false;
        }
        let (dedupe_key, text, fact) = notice(own_chat, &self.chat_label(ctx));
        let notice = Notice {
            channel: conv_key(&p.transport, &owner_conversation),
            dedupe_key,
            text,
        };
        let admitted = if answering {
            self.inner.notices.admit_reply(&notice, self.now())
        } else {
            self.inner.notices.admit(&notice, self.now())
        };
        let Ok(NoticeOutcome::Sent { text, .. }) = admitted else {
            self.withheld(&ctx.job.key, "deduped");
            return false;
        };
        ctx.notices += 1;
        let name = if answering {
            notice_key
        } else {
            owner_notice_key
        };
        let key = name(&ctx.job.key, ctx.attempt, ctx.notices);
        if let Some(fact) = fact
            && !own_chat
            && self.queue_telling(
                ctx,
                &owner_conversation,
                (&key, &notice.dedupe_key),
                &text,
                &fact,
            )
        {
            return true;
        }
        let chat = conv_key(&p.transport, &owner_conversation);
        let params = OutboundParams {
            meta: SenseLink::blank_meta(),
            idempotency_key: key.clone(),
            transport: p.transport.clone(),
            conversation_id: owner_conversation,
            // Where an ordinary answer to the message would go.
            thread_id: p.thread_id.clone().filter(|_| own_chat),
            in_reply_to: own_chat.then(|| self.answer_under(ctx)).flatten(),
            kind: OutboundKind::Message,
            stream_id: None,
            text,
            composed_ui: None,
            attachments: Vec::new(),
            asked_by: None,
        };
        let delivered = self.deliver_params(ctx.link, &params, None, !answering);
        if delivered {
            self.note_line(&chat, None, &key, &params.text);
        }
        self.emit(
            "failure_notice_to_owner",
            Level::Info,
            &[("key", json!(ctx.job.key)), ("delivered", json!(delivered))],
        );
        delivered
    }

    /// How a notice to the owner names the chat a turn failed in.
    fn chat_label(&self, ctx: &Ctx<'_>) -> String {
        let meta = &ctx.job.params.transport_meta;
        if let Some(name) = meta
            .get("chat_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            return name.to_string();
        }
        if identity::is_group(&ctx.job.params.transport, meta) {
            return "a group chat".into();
        }
        let who = ctx
            .sender
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(&ctx.sender.external_id);
        format!("my chat with {who}")
    }

    /// The sense and conversation of the 1:1 the owner last wrote in, on any sense. A phone call
    /// is over by the time it would be written in.
    pub fn owners_own_chat(&self) -> Option<(String, String)> {
        let owner = self.inner.friends.owner()?;
        let senses = self.inner.config.senses.iter();
        let senses = senses.filter(|s| s.sense_id != "voice");
        let chats = senses.flat_map(|s| s.transports.iter().map(move |t| (s, &t.transport)));
        chats
            .filter_map(|(sense, transport)| {
                let (last, chat) = self.chat_with(&sense.sense_id, transport, &owner.id)?;
                Some((last, sense.sense_id.clone(), chat))
            })
            .max()
            .map(|(_, sense, chat)| (sense, chat))
    }

    /// A friend's 1:1 on `transport`, after its last message's place in the journal: the latest
    /// chat that is one-to-one by every message kept from it, and not a relay, whose sender binds
    /// to their friend record (`friend_id`).
    fn chat_with(&self, sense_id: &str, transport: &str, friend_id: &str) -> Option<(i64, String)> {
        if transport.contains('\0') {
            return None;
        }
        let binding = self.inner.config.binding(sense_id)?;
        let native_group = identity::native_group_kinds(transport).map_or_else(
            || "0".to_string(),
            |(key, [a, b])| {
                format!("json_extract(payload, '$.params.transport_meta.{key}') IN ('{a}', '{b}')")
            },
        );
        let sql = format!(
            "SELECT json_extract(payload, '$.params.conversation_id') AS conversation_id, \
             json_extract(payload, '$.params.sender_external_id') AS sender, \
             coalesce(json_extract(payload, '$.params.transport_meta.tenant_id'), \
             json_extract(payload, '$.params.transport_meta.tenantId')) AS tenant, \
             MAX(seq) AS last FROM inbound_journal WHERE transport = {transport} \
             AND NOT coalesce(json_extract(payload, '$.params.transport_meta.is_group'), \
             {native_group}, 0) \
             AND json_extract(payload, '$.params.transport_meta.{meta}') IS NULL \
             GROUP BY 1, 2 ORDER BY last DESC LIMIT {limit}",
            transport = sql_text(transport),
            meta = relay::RELAY_META,
            limit = OWNER_CHAT_CANDIDATES,
        );
        let found = self.inner.store.query_readonly(
            &sql,
            QueryOptions {
                max_rows: OWNER_CHAT_CANDIDATES,
                max_bytes: DEFAULT_QUERY_MAX_BYTES,
            },
        );
        let rows = match found {
            Ok(r) => r.rows,
            Err(e) => {
                self.emit(
                    "owner_chat_unavailable",
                    Level::Warn,
                    &[("error", json!(e.to_string()))],
                );
                return None;
            }
        };
        rows.into_iter().find_map(|row| {
            let conversation = row.get("conversation_id")?.as_str()?.to_string();
            let sender = row.get("sender")?.as_str()?;
            let alone = self.inner.store.is_one_to_one(transport, &conversation);
            if !alone.unwrap_or(false) {
                return None;
            }
            let last = row.get("last")?.as_i64()?;
            let tenant = row
                .get("tenant")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty());
            let bound =
                identity::bind_in_tenant(binding, &self.inner.friends, transport, sender, tenant)
                    .ok()?;
            (bound.friend_id.as_deref() == Some(friend_id)).then_some((last, conversation))
        })
    }

    /// Runs the turn again after its attempt died: at once the first time, then after a widening
    /// wait, which lets the chat's newer messages go first, and the owner hears of it. Only starts
    /// that finish no step are bounded, so one that dies a step further on each time never ends.
    /// One the caller talked over as it died goes on at once, cancelled, whichever time it is.
    fn go_on_after_stall(&self, ctx: &mut Ctx<'_>, detail: &str) {
        let stalls = match self.inner.store.note_turn_stall(&ctx.job.key) {
            Ok(stalls) => stalls,
            Err(e) => {
                self.alert("turn_stall_unrecorded", &ctx.job.key, &e.to_string());
                ctx.attempt
            }
        };
        let waits = self.waits_after(ctx.job, stalls);
        if waits || !self.goes_on_at_once(ctx.job) {
            self.book_nth_wait(ctx.job, ctx.attempt, stalls.saturating_sub(1));
        }
        if waits {
            let owner = self.inner.friends.owner();
            self.tell_owner_of_stalls(ctx, owner.as_ref(), stalls, detail);
        }
    }

    /// Whether the turn `job`, which has died `stalls` times, waits before it goes on.
    fn waits_after(&self, job: &Job, stalls: u32) -> bool {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let mut convs = lock(&self.inner.convs);
        let turn =
            (convs.running.get_mut(&ck).map(|conv| &mut conv.turn)).filter(|t| t.key == job.key);
        let waits = stalls > 1 && !turn.as_ref().is_some_and(|turn| turn.talked_over);
        if let Some(turn) = turn {
            // Someone who talks over it from here on is heeded as it finishes.
            turn.waits = waits;
        }
        waits
    }

    /// Has the chat run the turn `job` again next, as its attempt died: nothing outside it has to
    /// recover first. Says whether it does, which it can't while an answer it sent is in doubt.
    fn goes_on_at_once(&self, job: &Job) -> bool {
        if self.has_unresolved_approval_outbound(&job.key) || self.answered(&job.key) {
            return false;
        }
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let mut convs = lock(&self.inner.convs);
        let conv = (convs.running.get_mut(&ck)).filter(|conv| conv.turn.key == job.key);
        conv.map(|conv| conv.turn.goes_on = true).is_some()
    }

    /// Books the turn to be replayed once the wait after this attempt is over.
    fn book_replay(&self, job: &Job, attempt: u32) {
        self.book_nth_wait(job, attempt, attempt);
    }

    /// Books the turn to be replayed after this attempt, once the policy's `nth` wait is over.
    fn book_nth_wait(&self, job: &Job, attempt: u32, nth: u32) {
        self.keep_read(job);
        let Some(wait_ms) = self.inner.config.outage_replay.wait_after(nth) else {
            return;
        };
        let due_ms = self.now().saturating_add(wait_ms);
        self.inner.replays.book(&job.key, &job.sense_id, due_ms);
        self.emit(
            "outage_replay_booked",
            Level::Info,
            &[("attempt", json!(attempt)), ("wait_ms", json!(wait_ms))],
        );
        self.start_replay_thread();
    }

    /// Joins to the turn `job`, which failed and will run again, the messages its saved steps hold:
    /// it gathers them again, so as not to read them twice.
    fn keep_read(&self, job: &Job) {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let read: Vec<String> = match lock(&self.inner.convs).running.get_mut(&ck) {
            Some(conv) if conv.turn.key == job.key => (conv.turn.read())
                .filter(|job| job.saved && !job.is_handed())
                .map(|job| job.key.clone())
                .collect(),
            _ => return,
        };
        for key in read {
            let _ = self.inner.store.join_turn(&job.key, &key, self.now());
        }
    }

    /// Ends the turn `key`, if it is still to run, with the messages it had read: the person stopped
    /// it. As with a turn cancelled while it ran, nobody is owed an answer. Says whether it was.
    /// The store decides: a replay taken up but not yet started finds it ended and never runs.
    fn stop_waiting(&self, key: &str) -> bool {
        // Held throughout, so that no poll takes the turn for a replay while it is being ended.
        let _active = lock(&self.inner.active_keys);
        let waits = (self.inner.store.turn_attempt(key))
            .is_ok_and(|turn| turn.is_some_and(|turn| turn.status == TurnStatus::Pending));
        waits && self.end_stopped(key)
    }

    /// Ends the turn `key`, which isn't running, and the messages it had read, owing nobody an
    /// answer. Says whether `key` is ended: a replay may have started it first.
    fn end_stopped(&self, key: &str) -> bool {
        let store = &self.inner.store;
        let read = store.joined_to(key).unwrap_or_default();
        let mut started = false;
        for key in read.iter().map(String::as_str).chain([key]) {
            // Starting it clears why it failed, which would leave it owed.
            let begun = store.begin_turn(key, u32::MAX, self.now());
            started = matches!(begun, Ok(TurnStart::AlreadyRunning));
            let ended = match begun {
                Ok(TurnStart::Started { .. }) => store
                    .mark_unanswered(key, self.now())
                    .and_then(|()| store.complete_turn(key)),
                already => already.map(drop),
            };
            if let Err(e) = ended {
                self.alert("turn_stop_unrecorded", key, &e.to_string());
            }
            // Only now, so that a turn settling meanwhile sees that it waits or that it ended.
            self.inner.replays.remove(key);
        }
        if let Some(copies) = self.inner.copies.get() {
            copies.chat_changed();
        }
        !started
    }

    /// Starts the host's own replay thread the first time a turn waits, when the policy asks
    /// for one. It holds the host weakly, so it never keeps a dropped host alive.
    fn start_replay_thread(&self) {
        let Some(tick) = self.inner.config.outage_replay.tick else {
            return;
        };
        let host = Arc::downgrade(&self.inner);
        let looking = self.inner.looks.join(Looker::Replays);
        let started = self.inner.replays.start_once(tick, move || {
            host.upgrade()
                .map(|inner| {
                    let host = Host { inner };
                    let look = looking.begin();
                    host.sweep_stuck_outbound();
                    host.poll_outage_replays();
                    looking.end(look);
                })
                .is_some()
        });
        if let Err(e) = started {
            // Replays still happen at reconnects and through `poll_outage_replays`.
            self.emit(
                "outage_replay_thread_failed",
                Level::Error,
                &[("error", json!(e.to_string()))],
            );
        }
    }

    /// Whether the person already heard, on an earlier attempt of this turn, that it failed:
    /// a notice message (not the close of a stream) that reached them.
    fn told_earlier(&self, turn_key: &str, attempt: u32) -> bool {
        let store = &self.inner.store;
        (1..attempt).any(|earlier| {
            (1u32..)
                .map_while(|n| {
                    [notice_key, owner_notice_key].iter().find_map(|name| {
                        let key = name(turn_key, earlier, n);
                        let by_agent = self.told_by_agent(&key);
                        let rec = store.get_side_effect(&key).ok().flatten();
                        (by_agent || rec.is_some()).then_some((key, by_agent, rec))
                    })
                })
                .any(|(key, by_agent, rec)| {
                    by_agent
                        || rec.is_some_and(|rec| rec.receipt.is_some())
                            && store
                                .side_effect_payload(&key)
                                .ok()
                                .flatten()
                                .and_then(|v| serde_json::from_value::<OutboundParams>(v).ok())
                                .is_some_and(|out| out.kind == OutboundKind::Message)
                })
        })
    }

    fn handle_control(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        text: String,
        intent: ControlIntent,
    ) -> bool {
        let paused = intent == ControlIntent::Pause;
        // Thrown once: a turn that goes on after a restart must not undo a later choice.
        let thrown = format!("switched:{}", ctx.job.key);
        if !self.inner.store.flag(&thrown).unwrap_or(false)
            && (self.inner.notices.switch(paused, &thrown, self.now())).is_err()
        {
            return false;
        }
        // A later choice saved beside the database meanwhile stands.
        let paused = self.inner.notices.is_paused().unwrap_or(paused);
        let intent = if paused {
            ControlIntent::Pause
        } else {
            ControlIntent::Resume
        };
        let links: Vec<_> = lock(&self.inner.links).values().cloned().collect();
        for l in links {
            self.catch_up_pause(&l);
        }
        self.emit("control", Level::Info, &[("paused", json!(paused))]);
        let line = control::acknowledgement(intent);
        self.have_agent_say(ctx, ck, text, telling::switched(intent), line)
    }

    /// Handles `text` when it reads as a typed answer to an approval card ("3", "approve"), and
    /// returns whether the turn is settled. Only a card the chat was known to have when the
    /// message was sent can take it, and a word that fits several that waited then asks which.
    /// Someone another agent asks for is told nothing of the cards of the others it asks for.
    fn typed_answer(&self, ctx: &mut Ctx<'_>, ck: &str, text: &str) -> Option<bool> {
        let only = identity::kept_to(ctx.sender.asked_by.as_ref(), ctx.sender.effective);
        let (open, others): (Vec<_>, Vec<_>) =
            (self.waiting_cards(ck).into_iter()).partition(|p| p.is_for(only.as_deref()));
        let now = self.now();
        let (anothers, sent_to): (Vec<_>, Vec<_>) =
            (ctx.job.bound_approval.cards().iter()).partition(|b| others.iter().any(|p| b.is(p)));
        let fits_theirs = sent_to
            .iter()
            .any(|b| b.may_mean(text) || b.disagrees(text))
            || open.iter().any(|p| p.is_named_by(text));
        let fits_anothers = anothers
            .iter()
            .any(|b| b.may_mean(text) || b.disagrees(text))
            || others.iter().any(|p| p.is_named_by(text));
        if fits_anothers && !fits_theirs {
            let text = text.to_string();
            return Some(self.say_unusable(ctx, ck, text, APPROVAL_NOT_THEIRS, None));
        }
        let meant: Vec<_> = sent_to.iter().filter(|b| b.may_mean(text)).collect();
        let several = meant.len() > 1;
        let disagrees = sent_to.iter().any(|b| b.disagrees(text));
        let waiting: Vec<_> = open
            .iter()
            .filter(|p| meant.iter().any(|b| b.is(p)))
            .collect();
        let known = meant.iter().all(|b| b.delivered) && waiting.iter().all(|p| p.delivered);
        let answers = |p: &&PendingApproval| compose::match_reply(&p.ui, p.first, text).is_some();
        let seen = (open.iter()).find(|p| p.was_seen_by(text) && answers(p));
        let only = match waiting.as_slice() {
            [only] if !several && known => Some(*only),
            _ => None,
        };
        if let Some(pending) = seen.or(only) {
            let action = compose::match_reply(&pending.ui, pending.first, text)?;
            let decision = if action.id == "approve" {
                Decision::Granted
            } else {
                Decision::Denied
            };
            let prompt = &pending.prompt;
            return Some(self.handle_answer(
                ctx,
                ck,
                text.to_string(),
                &prompt.checkpoint_id,
                &prompt.digest,
                decision,
            ));
        }
        let fits: Vec<_> = if several {
            waiting
        } else {
            open.iter().filter(|p| p.is_named_by(text)).collect()
        };
        let (expired, live): (Vec<_>, Vec<_>) = fits.into_iter().partition(|p| p.expired(now));
        for card in &expired {
            self.let_card_go(ck, card.id, "expired");
        }
        let (line, card) = match live.last() {
            None if !expired.is_empty() => (APPROVAL_EXPIRED, expired.last()),
            None if meant.is_empty() && !disagrees => return None,
            None => (APPROVAL_NOT_CURRENT, None),
            Some(_) if several => {
                self.emit(
                    "approval_reply_unclear",
                    Level::Info,
                    &[("waiting", json!(live.len()))],
                );
                let which = self.which_request(APPROVAL_WHICH, &live);
                return Some(self.deliver(ctx, OutboundKind::Message, None, &which, None));
            }
            Some(card) if compose::disagrees(&card.ui, card.first, text) => {
                self.emit(
                    "approval_reply_unclear",
                    Level::Info,
                    &[("waiting", json!(1))],
                );
                let which = self.which_request(APPROVAL_MISMATCH, &[*card]);
                return Some(self.deliver(ctx, OutboundKind::Message, None, &which, None));
            }
            // It fits a card that was never confirmed delivered or that opened after it was
            // sent, or its journal entry lacks an ingress-time binding (legacy fail-closed).
            // Refuse cleanly and keep the card waiting.
            Some(pending) => {
                let sent_to: Vec<_> = sent_to.iter().map(|b| &b.checkpoint_id).collect();
                let unrecorded =
                    matches!(ctx.job.bound_approval, IngressApprovalContext::Unrecorded);
                self.emit(
                    "approval_binding_mismatch",
                    Level::Warn,
                    &[
                        ("active_checkpoint_id", json!(pending.prompt.checkpoint_id)),
                        ("delivered", json!(pending.delivered)),
                        (
                            "bound_checkpoint_id",
                            match sent_to.as_slice() {
                                _ if unrecorded => json!("unrecorded"),
                                [] => Value::Null,
                                [one] => json!(one),
                                many => json!(many),
                            },
                        ),
                    ],
                );
                let why = if !pending.delivered {
                    APPROVAL_NOT_SHOWN
                } else if unrecorded {
                    APPROVAL_UNCLEAR
                } else {
                    APPROVAL_NEWER
                };
                (why, Some(pending))
            }
        };
        let card = card.copied();
        Some(self.say_unusable(ctx, ck, text.to_string(), line, card))
    }

    fn handle_answer(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        text: String,
        request_id: &str,
        digest: &str,
        decision: Decision,
    ) -> bool {
        let fits = |p: &PendingApproval| {
            request_id == p.prompt.checkpoint_id
                || p.ui.actions.iter().any(|a| a.id == request_id)
                || request_id == format!("approval-{}", p.out_key)
        };
        let pending = self
            .waiting_cards(ck)
            .into_iter()
            .find(|p| fits(p) && ct_eq_bytes(p.prompt.digest.as_bytes(), digest.as_bytes()));
        let Some(pending) = pending else {
            return self.say_unusable(ctx, ck, text, APPROVAL_NOT_CURRENT, None);
        };
        // One person another agent asks for doesn't answer for the next. Family may.
        let only = identity::kept_to(ctx.sender.asked_by.as_ref(), ctx.sender.effective);
        if !pending.is_for(only.as_deref()) {
            return self.say_unusable(ctx, ck, text, APPROVAL_NOT_THEIRS, None);
        }
        if pending.expired(self.now()) {
            self.let_card_go(ck, pending.id, "expired");
            return self.say_unusable(ctx, ck, text, APPROVAL_EXPIRED, Some(&pending));
        }
        let approved = decision == Decision::Granted;
        let min_trust = pending.prompt.min_trust;
        let asker = pending.origin.as_ref().map_or(min_trust, |o| o.trust);
        if ctx.sender.effective < answer_needs(approved, min_trust, asker) {
            return self.say_unusable(ctx, ck, text, APPROVAL_ABOVE_THEM, Some(&pending));
        }
        // Someone else trusted may read a group too.
        let p = &ctx.job.params;
        if identity::is_group(&p.transport, &p.transport_meta) {
            let asker = pending.origin.as_ref().and_then(|o| o.friend_id.as_ref());
            if asker.is_none() || asker != ctx.sender.friend_id.as_ref() {
                return self.say_unusable(ctx, ck, text, APPROVAL_NOT_THEIRS, Some(&pending));
            }
        }
        if decision == Decision::Granted && !self.before_is_out(&pending) {
            return self.say_unusable(ctx, ck, text, APPROVAL_NOT_SHOWN, Some(&pending));
        }
        let approved = Approved {
            origin: pending.origin.or_else(|| {
                let (key, _) = pending.out_key.strip_prefix("out:")?.rsplit_once(':')?;
                Some(ApprovalOrigin {
                    key: key.into(),
                    place: None,
                    friend_id: None,
                    trust: Trust::Stranger,
                    asked_by: None,
                })
            }),
            session_id: pending.session_id,
            checkpoint_id: pending.prompt.checkpoint_id,
            digest: digest.into(),
            approved,
            actor_trust: ctx.sender.effective,
            summary: pending.prompt.summary,
        };
        // Recorded before the card is let go: a replay of this turn goes on from the decision
        // instead of finding the approval gone.
        let decided = Decided::Approval(approved.clone());
        if let Err(e) = self.decisions().decide(&ctx.job.key, &decided) {
            self.decision_store_failed("decide", &e);
            return false;
        }
        self.let_card_go(ck, pending.id, "answered");
        self.resume_approved(ctx, ck, &approved)
    }

    /// Resumes the approval's session with the turn's decision, and from then on counts the
    /// approval spent: a replay of the turn goes on from the session's history instead (see
    /// [`Self::replay_approval`]).
    fn resume_approved(&self, ctx: &mut Ctx<'_>, ck: &str, approved: &Approved) -> bool {
        self.answer_asked(ctx, ck, approved);
        // Record in-flight resume state BEFORE invoking `runner.resume`, along with whether
        // the checkpoint lives in our `ArcStore`. If the process crashes after the runner
        // consumes the checkpoint and before `decisions().resumed()` runs below, recovery
        // observes the checkpoint is gone and carries on from persisted session history rather
        // than replaying against a spent checkpoint.
        let session_approvals = match self.inner.store.list_approvals(None) {
            Ok(all) => all
                .into_iter()
                .filter(|cp| cp.session_id == approved.session_id)
                .collect::<Vec<_>>(),
            Err(e) => {
                self.decision_store_failed("resuming_inspect", &e);
                return false;
            }
        };
        let current_cp = session_approvals
            .iter()
            .find(|cp| cp.id == approved.checkpoint_id);
        let checkpoint_in_store = current_cp.is_some();
        let has_linked_successor = session_approvals.iter().any(|cp| {
            cp.id != approved.checkpoint_id
                && (cp.stage.is_pending() || cp.stage.is_expiring())
                && cp.predecessor_id.as_deref() == Some(approved.checkpoint_id.as_str())
        });
        let recovering_interrupted = !has_linked_successor
            && current_cp.is_some_and(|cp| {
                !ouro_core::turn::is_execution_owner_live_default(&cp.stage, self.now())
                    && matches!(
                        cp.stage,
                        ApprovalStage::Executing { approved: true, .. }
                            | ApprovalStage::Executed {
                                approved: true,
                                interrupted: true,
                                ..
                            }
                    )
            });
        let prior_approvals: Vec<String> = session_approvals.into_iter().map(|cp| cp.id).collect();
        if let Err(e) = self.decisions().mark_resuming(
            &ctx.job.key,
            &Resuming {
                checkpoint_in_store,
                prior_approvals: prior_approvals.clone(),
            },
        ) {
            self.decision_store_failed("resuming", &e);
            return false;
        }
        if recovering_interrupted && let Err(e) = self.decisions().mark_interrupted(&ctx.job.key) {
            self.decision_store_failed("interrupted", &e);
            return false;
        }
        // A resumed turn runs on like any other, so it can be steered and barged in on too.
        let host = Arc::downgrade(&self.inner);
        let answer_key = ctx.job.key.clone();
        let attempt = ctx.attempt;
        let cancel = CancelToken::for_approval(move || {
            let inner = host.upgrade().ok_or("approval host stopped")?;
            Host { inner }
                .stop_refused_answer(&answer_key, attempt)
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        self.open_mailbox(ck, &approved.session_id, &cancel);
        // A turn that follows if this one fails doesn't count this one's work as getting ready.
        ctx.began = None;
        let decision = ApprovalDecision {
            checkpoint_id: approved.checkpoint_id.clone(),
            digest: approved.digest.clone(),
            approved: approved.approved,
            actor_trust: approved.actor_trust,
            sender: Some(ctx.sender.clone()),
            group: self.group_of(ctx.job),
            reply_to: self.turn_reply_to(ctx, &approved.session_id),
        };
        let (session, token) = (approved.session_id.clone(), cancel.clone());
        let ran = self.watched(
            &cancel,
            None,
            move |runner, _| runner.resume_with_disposition(&session, &decision, &token),
            |_| {},
        );
        let died = ran.as_ref().err().copied();
        ctx.stalled = died.is_some();
        // Whether the answer was used up is read from the store below.
        let resumed = ran.unwrap_or_else(|still| ResumeReply {
            reply: stood_still(still),
            disposition: None,
            checkpoint_retired: false,
            checkpoint_unknown: false,
            checkpoint_already_claimed: false,
        });
        self.note_reached(ctx, &resumed.reply);
        if matches!(resumed.reply, TurnReply::RefusalUnconfirmed)
            || (!resumed.checkpoint_retired && matches!(resumed.reply, TurnReply::Refused { .. }))
        {
            // A non-core runner can report the same outcome without using the
            // mailbox callback. This fact is write-once, before any alert or close.
            let stop = self
                .stop_refused_answer(&ctx.job.key, attempt)
                .unwrap_or_else(|e| {
                    self.decision_store_failed("refusal_stop_deferred", &e);
                    ApprovalStop::Superseded
                });
            let unconfirmed = TurnReply::RefusalUnconfirmed;
            self.close_mailbox(ck, &unconfirmed, &cancel, Some(stop), ctx.recovering);
            // Only the guarded stop transaction owns the written prefix. The generic
            // settler would also complete a member that another worker has started.
            let handled = lock(&self.inner.convs)
                .running
                .get_mut(ck)
                .map(|conv| std::mem::take(&mut conv.turn.absorbed))
                .unwrap_or_default();
            for member in handled {
                self.release(&member.key);
            }
            self.finish_reply(
                ctx,
                ck,
                &approved.session_id,
                TurnReply::RefusalUnconfirmed,
                None,
            );
            return stop == ApprovalStop::Recorded && self.complete_stopped_answer(ctx);
        }
        ctx.peer_has_it =
            Some(self.close_mailbox(ck, &resumed.reply, &cancel, None, ctx.recovering));
        let cancel = match died {
            None => cancel,
            Some(still) => {
                // What was cancelled is the attempt left behind. This one's reply goes by
                // whether the person had stopped it.
                let left = CancelToken::new();
                if cancel.is_cancelled() {
                    left.cancel();
                }
                let session = &approved.session_id;
                self.leave_behind(&ctx.job.key, ctx.attempt, session, &cancel, still);
                left
            }
        };
        let reconcilable = resumed.is_reconcilable();
        // Atomically inspect `(checkpoint, shared_disposition)` in a single SQLite read
        // transaction so a concurrent retirement cannot be torn across two reads.
        // Never collapse a snapshot read error into `(None, None)`: propagate it as a
        // retryable failure so transient SQLite errors retry cleanly instead of settling
        // a reconcilable turn as a terminal non-retryable failure.
        let (cp_after, shared_disp) = match self
            .inner
            .store
            .get_approval_checkpoint_and_disposition(&approved.checkpoint_id)
        {
            Ok(pair) => pair,
            Err(e) => {
                self.emit(
                    "decision_store_failed",
                    Level::Error,
                    &[
                        ("step", json!("post_resume_checkpoint_disposition")),
                        ("error", json!(e.to_string())),
                    ],
                );
                if reconcilable || matches!(resumed.reply, TurnReply::Failed { .. }) {
                    return self.finish_reply(
                        ctx,
                        ck,
                        &approved.session_id,
                        unless_cancelled(
                            &cancel,
                            TurnReply::Failed {
                                retryable: true,
                                outage: false,
                                detail: format!(
                                    "failed to read approval reconciliation snapshot: {e}"
                                ),
                            },
                        ),
                        None,
                    );
                }
                return self.finish_reply(
                    ctx,
                    ck,
                    &approved.session_id,
                    unless_cancelled(&cancel, resumed.reply),
                    None,
                );
            }
        };
        // Never mark the approval spent if its checkpoint is still retained in ArcStore
        // (e.g., because history persistence or CAS failed before retiring the checkpoint, or
        // a live owner currently holds `Executing`).
        let still_in_store = cp_after.is_some();
        if (resumed.checkpoint_retired || shared_disp.is_some()) && !still_in_store {
            // Shared ArcStore disposition is strictly authoritative over local runner reports.
            let effective_disp = shared_disp.or(resumed.disposition).or_else(|| {
                recovering_interrupted
                    .then_some(ouro_core::turn::ApprovalDisposition::InterruptedUnknown)
            });
            let record = ResumedRecord::from_disposition(approved.approved, effective_disp);
            if let Err(e) = self.decisions().resumed(&ctx.job.key, &record) {
                self.decision_store_failed("resumed", &e);
            }
        }
        // Concurrent retirement / live-owner reconciliation for BOTH `Unknown` and
        // `AlreadyClaimed`:
        // - `(None, Some(shared))`: an independent process atomically retired the checkpoint
        //   before or during `resume` -> reconcile immediately against the authoritative
        //   shared disposition instead of failing the turn.
        // - `(Some(_), _)`: a live owner still holds the checkpoint (e.g. `Executing` right
        //   now, or a CAS winner has not yet retired) -> classify as retryable so the host
        //   retries once the live owner finishes and retires the checkpoint.
        if !cancel.is_cancelled() && reconcilable {
            match (cp_after, shared_disp) {
                (None, Some(shared)) => {
                    if let Some(settled) = self.finish_retired_refusal(ctx, ck, approved) {
                        return settled;
                    }
                    let resolved = ResumedDisposition::from(shared);
                    if let Some(prompt) =
                        self.successor_approval_prompt(approved, Some(prior_approvals.as_slice()))
                    {
                        self.emit(
                            "decision_replayed",
                            Level::Info,
                            &[
                                ("kind", json!("approval")),
                                ("how", json!("reconciled_next_approval")),
                            ],
                        );
                        return self.finish_reply(
                            ctx,
                            ck,
                            &approved.session_id,
                            TurnReply::NeedsApproval(prompt),
                            None,
                        );
                    }
                    let how = if resumed.checkpoint_already_claimed
                        || is_already_claimed_approval_reply(&resumed.reply)
                    {
                        "reconciled_already_claimed"
                    } else {
                        "reconciled_unknown"
                    };
                    self.emit(
                        "decision_replayed",
                        Level::Info,
                        &[("kind", json!("approval")), ("how", json!(how))],
                    );
                    return self.carry_on(ctx, ck, approved, Some(resolved));
                }
                (Some(_), _) => {
                    let detail = match &resumed.reply {
                        TurnReply::Failed { detail, .. } => detail.clone(),
                        _ => format!(
                            "approval `{}` is currently claimed by another owner",
                            approved.checkpoint_id
                        ),
                    };
                    return self.finish_reply(
                        ctx,
                        ck,
                        &approved.session_id,
                        unless_cancelled(
                            &cancel,
                            TurnReply::Failed {
                                retryable: true,
                                outage: false,
                                detail,
                            },
                        ),
                        None,
                    );
                }
                (None, None) => {}
            }
        }
        self.finish_reply(
            ctx,
            ck,
            &approved.session_id,
            unless_cancelled(&cancel, resumed.reply),
            None,
        )
    }

    /// A retired checkpoint can have a confirmed tool effect and a refused continuation.
    /// Never ask the model to carry on when that decision is recorded or cannot be read.
    fn finish_retired_refusal(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        approved: &Approved,
    ) -> Option<bool> {
        let reason = match self.inner.store.retired_refusal(&approved.checkpoint_id) {
            Ok(reason) => reason?,
            Err(e) => {
                self.decision_store_failed("retired_refusal", &e);
                return Some(false);
            }
        };
        let already_sent = match self.reply_to(ctx.job, &approved.session_id) {
            None => false,
            Some(to) => {
                match self
                    .inner
                    .runner
                    .already_sent(&approved.session_id, &ctx.origin.key, &to)
                {
                    Ok(sent) => sent,
                    Err(error) => {
                        self.alert("refusal_delivery_unreadable", &ctx.job.key, &error);
                        return Some(false);
                    }
                }
            }
        };
        // Its mailbox may never have opened in this attempt, and then nothing has decided this.
        if ctx.peer_has_it.is_none() {
            let sent = !ctx.recovering && self.peer_owns_reply(&ctx.job.key).unwrap_or(false);
            ctx.peer_has_it = Some(sent);
        }
        Some(self.finish_reply(
            ctx,
            ck,
            &approved.session_id,
            TurnReply::Refused {
                reason: reason.into(),
                already_sent,
            },
            None,
        ))
    }

    /// A replay of a turn that answered an approval. If its session never resumed (or crashed
    /// while the checkpoint is still in `ArcStore`, whether `Pending` or `Executed`), it
    /// resumes with the recorded decision and `ouro_core::turn::resume_turn_durable` handles
    /// the checkpoint idempotently without re-running an executed tool. If the checkpoint was
    /// already spent (either shared `ArcStore` holds a final disposition, `decisions:resumed` is
    /// recorded, or the checkpoint was tracked in `ArcStore` before an in-flight crash and is
    /// now gone), the turn carries on from the session's persisted history, told what was
    /// decided (or delivers any follow-up approval checkpoint the resumed step suspended on).
    /// Either way the step runs once and the person gets the real answer.
    fn replay_approval(&self, ctx: &mut Ctx<'_>, ck: &str, approved: Approved) -> bool {
        match self.decisions().refused_answer_stopped(&ctx.job.key) {
            Ok(true) => return self.complete_stopped_answer(ctx),
            Ok(false) => {}
            Err(e) => {
                self.decision_store_failed("refusal_stop", &e);
                return false;
            }
        }
        self.answer_asked(ctx, ck, &approved);
        // A crash between recording the decision and letting go of the card left the card open.
        for card in self.waiting_cards(ck) {
            if card.prompt.checkpoint_id == approved.checkpoint_id {
                self.let_card_go(ck, card.id, "answered");
            }
        }
        // The refusal came before the crash, so no model is asked to go on with it again.
        let tells = inbound_key(&ctx.job.sense_id, &ctx.job.params) + TELLS;
        if matches!(self.inner.store.turn_attempt(&tells), Ok(Some(_))) {
            return (self.finish_retired_refusal(ctx, ck, &approved)).unwrap_or_else(|| {
                let refused = TurnReply::Refused {
                    reason: "refusal".into(),
                    already_sent: true,
                };
                self.finish_reply(ctx, ck, &approved.session_id, refused, None)
            });
        }
        let resumed_record = match self.decisions().resumed_record(&ctx.job.key) {
            Ok(record) => record,
            Err(e) => {
                self.decision_store_failed("replay", &e);
                return false;
            }
        };
        let resumed = resumed_record.is_some();
        let resuming = match self.decisions().resuming(&ctx.job.key) {
            Ok(resuming) => resuming,
            Err(e) => {
                self.decision_store_failed("replay", &e);
                return false;
            }
        };
        let was_interrupted = match self.decisions().was_interrupted(&ctx.job.key) {
            Ok(v) => v,
            Err(e) => {
                self.decision_store_failed("replay", &e);
                return false;
            }
        };
        // Single-transaction WAL snapshot read of BOTH the checkpoint and its shared
        // disposition so an atomic retirement by another process can never be observed as
        // `(checkpoint=None, disposition=None)`.
        let (checkpoint_opt, shared_disposition) = match self
            .inner
            .store
            .get_approval_checkpoint_and_disposition(&approved.checkpoint_id)
        {
            Ok((cp, d)) => (cp, d.map(ResumedDisposition::from)),
            Err(e) => {
                if let Some(settled) = self.finish_retired_refusal(ctx, ck, &approved) {
                    return settled;
                }
                self.emit(
                    "decision_store_failed",
                    Level::Error,
                    &[
                        ("step", json!("replay_checkpoint_disposition")),
                        ("error", json!(e.to_string())),
                    ],
                );
                return self.on_failure(
                    ctx,
                    true,
                    false,
                    &format!("failed to read approval reconciliation snapshot: {e}"),
                );
            }
        };
        let checkpoint_still_in_store = checkpoint_opt.is_some();
        let spent_by_shared = shared_disposition.is_some() && !checkpoint_still_in_store;
        let spent_in_flight = !resumed
            && !spent_by_shared
            && !checkpoint_still_in_store
            && resuming.as_ref().is_some_and(|r| r.checkpoint_in_store);
        // Never infer `Executed` when no explicit disposition is recorded (whether after
        // cross-process recovery, a missing shared record, or a legacy empty `{}` `resumed`
        // row): fail safe to `InterruptedUnknown` for approved steps.
        let fail_safe = if was_interrupted || approved.approved {
            ResumedDisposition::InterruptedUnknown
        } else {
            ResumedDisposition::Denied
        };
        let spent = resumed || spent_by_shared || spent_in_flight;
        if spent && let Some(settled) = self.finish_retired_refusal(ctx, ck, &approved) {
            return settled;
        }
        let disposition = if spent {
            // Shared ArcStore disposition is strictly authoritative over any stale local
            // `decisions:resumed` record, and is sufficient on its own to establish retirement
            // even when neither local `decisions:resuming` nor `decisions:resumed` exists.
            let d = shared_disposition
                .or_else(|| resumed_record.as_ref().and_then(|rec| rec.disposition))
                .unwrap_or(fail_safe);
            if !resumed {
                let record = ResumedRecord {
                    disposition: Some(d),
                };
                if let Err(e) = self.decisions().resumed(&ctx.job.key, &record) {
                    self.decision_store_failed("resumed", &e);
                }
            }
            Some(d)
        } else {
            None
        };
        if spent
            && let Some(prompt) = self.successor_approval_prompt(
                &approved,
                resuming.as_ref().map(|r| r.prior_approvals.as_slice()),
            )
        {
            self.emit(
                "decision_replayed",
                Level::Info,
                &[("kind", json!("approval")), ("how", json!("next_approval"))],
            );
            return self.finish_reply(
                ctx,
                ck,
                &approved.session_id,
                TurnReply::NeedsApproval(prompt),
                None,
            );
        }
        self.emit(
            "decision_replayed",
            Level::Info,
            &[
                ("kind", json!("approval")),
                ("how", json!(if spent { "carry_on" } else { "resume" })),
            ],
        );
        if !spent {
            return self.resume_approved(ctx, ck, &approved);
        }
        self.carry_on(ctx, ck, &approved, disposition)
    }

    /// Finishes the turn of a card whose answer is spent.
    fn carry_on(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        approved: &Approved,
        disposition: Option<ResumedDisposition>,
    ) -> bool {
        ctx.sender.effective = approved.trust(ctx.sender.effective);
        let note = carry_on_note(approved, disposition);
        self.run_model(ctx, ck, &approved.session_id, note, Vec::new())
    }

    /// If the resumed turn suspended on a new follow-up approval checkpoint before crashing,
    /// returns the prompt for that pending checkpoint so recovery delivers its card instead of
    /// asking the model to carry on over an unanswered tool call.
    fn successor_approval_prompt(
        &self,
        approved: &Approved,
        prior_approvals: Option<&[String]>,
    ) -> Option<ApprovalPrompt> {
        let pending = self.inner.store.list_approvals(Some(self.now())).ok()?;
        let next = pending
            .iter()
            .find(|cp| {
                cp.session_id == approved.session_id
                    && cp.id != approved.checkpoint_id
                    && cp.stage.is_pending()
                    && cp.predecessor_id.as_deref() == Some(approved.checkpoint_id.as_str())
            })
            .or_else(|| {
                let priors = prior_approvals?;
                pending.iter().find(|cp| {
                    cp.session_id == approved.session_id
                        && cp.id != approved.checkpoint_id
                        && cp.stage.is_pending()
                        && !priors.iter().any(|prior| prior == &cp.id)
                })
            })?
            .clone();
        Some(ApprovalPrompt {
            checkpoint_id: next.id,
            digest: next.digest,
            summary: format!("Run `{}`", next.tool_call.name),
            min_trust: next.min_approver_trust,
            expires_at_ms: next.expires_at_ms,
        })
    }

    // ---- steering ------------------------------------------------------------------------

    /// The words an inbound message steers with (see [`steer::guidance`]), framed like a turn's
    /// text. `None` when it does not ask to steer, cannot, or answers a pending approval card,
    /// which its own turn reads.
    fn steer_guidance(&self, sense: &str, p: &InboundParams) -> Option<String> {
        let words = steer::guidance(p)?;
        if Handed::of(p).is_some() {
            return Some(words);
        }
        let ck = conv_key(&p.transport, &p.conversation_id);
        let answers_card = self
            .waiting_cards(&ck)
            .iter()
            .any(|p| p.is_named_by(&words) && (p.delivered || p.was_seen_by(&words)));
        if answers_card {
            return None;
        }
        let words = outside::marked(p, words);
        Some(match self.heading_with_address(sense, p) {
            Some(heading) if words.is_empty() => heading,
            Some(heading) if !words.contains(&heading) => format!("{heading}\n{words}"),
            _ => words,
        })
    }

    /// Journals again what the refused turn in `ck` read together with news and hasn't answered,
    /// each message to be read alone: the refusal may be of what somebody else said. `opening`
    /// says whether the one it opened with is still to be answered. News it read later is back in
    /// the queue already.
    fn read_alone(&self, ck: &str, opening: bool) -> Result<Vec<Job>, String> {
        let read = self.on_conv(ck, |conv| {
            let turn = &conv.turn;
            let later = turn.absorbed.iter().skip(turn.written_through);
            let first = opening.then_some(&turn.opening);
            let read = first.into_iter().chain(later).filter(|_| turn.mixed);
            read.cloned().collect::<Vec<_>>()
        });
        let mut read = read.unwrap_or_default();
        // Nobody waits for a second look, and a person's message read with it gets one of its own.
        read.retain(|job| !job.is_handed() && !job.key.ends_with(ALONE) && !job.is_look());
        let mut first = None;
        for job in &mut read {
            let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
            let payload = self.recall_payload(sql, &[&job.key]);
            let mut payload = payload.ok_or("its message can't be read")?;
            let was = job.key.clone();
            job.params.idempotency_key += ALONE;
            job.key = inbound_key(&job.sense_id, &job.params);
            payload["key"] = json!(job.key);
            payload["params"]["idempotency_key"] = json!(job.params.idempotency_key);
            (job.saved, job.told) = (false, false);
            // A photo and its question stay together.
            let (opened, burst) = first.get_or_insert_with(|| (was, job.key.clone()));
            if job.burst.is_some() {
                let together = job.key == *burst || job.burst.as_ref() == Some(opened);
                job.burst = Some(if together {
                    burst.clone()
                } else {
                    String::new()
                });
            }
            let event = InboundEvent {
                transport: &job.params.transport,
                idempotency_key: &job.key,
                payload: &payload,
            };
            let recorded = self.inner.store.record_inbound(&event, self.now());
            recorded.map_err(|e| e.to_string())?;
        }
        Ok(read)
    }

    /// Puts `jobs` at the front of the queue of `ck`, in order, behind no newer message.
    fn queue_first(&self, ck: &str, jobs: Vec<Job>) {
        let mut convs = lock(&self.inner.convs);
        let Some(conv) = convs.running.get_mut(ck) else {
            return;
        };
        for job in jobs.into_iter().rev() {
            lock(&self.inner.active_keys).insert(job.key.clone());
            self.inner.queued.fetch_add(1, Ordering::SeqCst);
            conv.queue.push_front(job);
        }
        conv.people_first();
    }

    /// Lets no message join a turn whose answer a pause holds ([`Turn::held`]).
    fn keep_apart(&self, turn: &mut Turn) {
        turn.held |= owed::is_owed_replay(&turn.key) && self.holds_replays(&turn.sense_id);
    }

    /// What people wrote in a chat that no turn has answered yet, or whose turn failed for good
    /// since the message `asked`, and all they wrote since in its other threads, by key, oldest
    /// first. Tells `token` when it can't be read. Of the people one agent asks for, only what was
    /// written for `asker`, whom the turn runs for.
    fn unread_in(
        &self,
        ck: &str,
        session_id: &str,
        turn: &Job,
        (asked, asker): (&str, Option<&str>),
        token: &CancelToken,
    ) -> Vec<(String, String)> {
        const UNREAD: &str = "SELECT json_group_array(json_array(key, json(params), unread)) FROM (
             SELECT i.idempotency_key AS key, json_extract(i.payload, '$.params') AS params,
               t.status <> 'completed' OR t.last_error IS NOT NULL AS unread
             FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
             WHERE (t.status = 'pending'
                 OR i.seq > (SELECT seq FROM inbound_journal WHERE idempotency_key = ?3))
               AND NOT EXISTS (SELECT 1 FROM control_flags WHERE value = 1 AND name IN
                 ('turn-refused:' || i.idempotency_key, 'peer-refused:' || i.idempotency_key))
               AND i.transport = ?1
               AND json_extract(i.payload, '$.params.conversation_id') = ?2
               AND json_extract(i.payload, '$.unknown') IS NOT TRUE
             ORDER BY i.seq)";
        let p = &turn.params;
        let store = &self.inner.store;
        let read = || -> ouro_arc::Result<Option<Vec<(String, InboundParams, u8)>>> {
            let wrote = store.find_payload(UNREAD, &[&p.transport, &p.conversation_id, asked])?;
            Ok(wrote.map(serde_json::from_value).transpose()?)
        };
        let wrote = read().unwrap_or_else(|e| {
            self.alert("unread_not_read", &turn.key, &e.to_string());
            token.miss_words();
            None
        });
        let wrote = wrote.unwrap_or_default();
        let theirs = |(key, p, unread): &(String, InboundParams, u8)| {
            (*unread == 1 || session_of(ck, p) != session_id)
                && identity::asked_by(p)
                    .as_ref()
                    .map(identity::asker_key)
                    .as_deref()
                    == asker
                && !repeats(p, &turn.params)
                && !relay::is_relay(&p.transport_meta)
                && Handed::of(p).is_none()
                && !owed::is_owed_replay(key)
        };
        let told =
            |(key, p, _): (String, InboundParams, u8)| Some((key, self.wrote_meanwhile(&p)?));
        wrote.into_iter().filter(theirs).filter_map(told).collect()
    }

    /// Opens the conversation's mailbox for a turn whose model loop is about to run with
    /// `token`, taking in steering messages that arrived while it was starting.
    fn open_mailbox(&self, ck: &str, session_id: &str, token: &CancelToken) {
        let decides = (lock(&self.inner.convs).running.get(ck)).and_then(|conv| {
            let turn = &conv.turn;
            Some((
                turn.opening.clone(),
                turn.decides.clone()?,
                turn.asker.clone(),
            ))
        });
        let unread = decides.map_or_else(Vec::new, |(turn, asked, asker)| {
            self.unread_in(ck, session_id, &turn, (&asked, asker.as_deref()), token)
        });
        let (taken, transport) = {
            let mut convs = lock(&self.inner.convs);
            match convs.running.get_mut(ck) {
                Some(conv) => {
                    self.keep_apart(&mut conv.turn);
                    (
                        conv.open(ck, session_id, token.clone(), unread),
                        conv.turn.transport.clone(),
                    )
                }
                None => return,
            }
        };
        self.emit_steered(&transport, taken);
    }

    /// Closes the conversation's mailbox once the turn's model loop has returned `reply`. A failed
    /// turn has no answer to share, so what it took in joins nothing and runs again on its own.
    /// Returns whether what the turn sent its peer stands in for its answer. Never for a recovery
    /// turn (`recovering`): it knows what was sent before the turn failed, and adds to it.
    fn close_mailbox(
        &self,
        ck: &str,
        reply: &TurnReply,
        cancel: &CancelToken,
        stop: Option<ApprovalStop>,
        recovering: bool,
    ) -> bool {
        let mut has_it = false;
        let heard = !cancel.is_cancelled();
        let answers = heard && matches!(reply, TurnReply::Text(_));
        let asks = matches!(reply, TurnReply::NeedsApproval(_));
        let refused = matches!(reply, TurnReply::Refused { .. });
        let unconfirmed = matches!(reply, TurnReply::RefusalUnconfirmed | TurnReply::Deferred);
        let closed = lock(&self.inner.convs).running.get_mut(ck).map(|conv| {
            let written = conv.turn.written_through;
            let unseen = conv.close();
            let own = Some(conv.turn.key.clone());
            // What it sent its peer, in this attempt or an earlier one, stands in for its answer.
            // A message no send of its covered gets its own.
            let mut apart = HashSet::new();
            if conv.turn.sense_id == "a2a" && !recovering {
                let decided = self.peer_owns_reply(&conv.turn.key).and_then(|sent| {
                    let read = conv.turn.absorbed.iter();
                    for job in read.filter(|job| sent && !job.is_handed()) {
                        if !self.peer_answers(&job.key, &conv.turn.key)? {
                            apart.insert(job.key.clone());
                        }
                    }
                    Ok(sent)
                });
                // Unread, its answer goes and answers what it took in, as for any other sense:
                // better said twice than held back.
                has_it = decided.unwrap_or_else(|_| {
                    apart.clear();
                    false
                });
            }
            let read = conv.turn.absorbed.iter();
            let read = read.filter(|job| job.burst != own || apart.contains(&job.key));
            let read: Vec<_> = read.map(|job| job.key.clone()).collect();
            // A handed message is settled next, on what the turn wrote after reading it. Nothing
            // answers what a turn took in if nobody approves, so each runs next, as a message
            // sent while the card waits does. The burst it opened with is part of what it asks
            // about.
            let said = written.max(conv.turn.spoken_through);
            let mut news = std::iter::once(&conv.turn.opening).chain(&conv.turn.absorbed);
            conv.turn.mixed = refused && !conv.turn.absorbed.is_empty() && news.any(Job::is_news);
            let absorbed = conv.turn.absorbed.iter().enumerate();
            let wrote = absorbed.filter(|(at, job)| job.is_handed() && (answers || *at < said));
            let mut joined: Vec<_> = wrote.map(|(_, job)| job.key.clone()).collect();
            let burst = Some(conv.turn.key.clone());
            conv.give_back(|at, job| match unconfirmed {
                _ if job.is_handed() => false,
                _ if apart.contains(&job.key) => false,
                // The refusal is of what somebody else said, so the news is still to be told.
                _ if refused && job.is_news() => at < written,
                // A replay can have gathered the winner's messages before this
                // attempt saved any steps. Its original group still belongs to it.
                true => {
                    at < written
                        || (stop == Some(ApprovalStop::Superseded)
                            && (job.saved || job.burst == burst))
                }
                false => !asks || job.burst == burst,
            });
            let handed = joined.len();
            let whole = conv.turn.absorbed.iter();
            let whole = whole.filter(|job| !conv.turn.cut.contains(&job.key));
            joined.extend(whole.map(|job| job.key.clone()));
            (unseen, read, joined, handed)
        });
        if let Some((unseen, read, joined, handed)) = closed {
            // The guarded transaction owns the joins. A late callback must not
            // remove a replacement attempt's joins or answer its saved inputs.
            if stop.is_some() {
                self.report_unseen(&unseen);
                return has_it;
            }
            let failed = unconfirmed || matches!(reply, TurnReply::Failed { .. });
            // `turn_saved` joined them while the turn ran. What a failed turn wrote after reading
            // a handed message went out all the same.
            let keeps = if failed { &joined[..handed] } else { &joined };
            for key in read.iter().filter(|key| !keeps.contains(key)) {
                lock(&self.inner.left_read).insert(key.clone());
                let _ = self.inner.store.leave_turn(&unseen.turn_key, key);
            }
            for key in joined.into_iter().filter(|_| !failed) {
                self.reads(&unseen.turn_key, &key);
            }
            self.report_unseen(&unseen);
        }
        has_it
    }

    fn emit_steered(&self, transport: &str, count: usize) {
        if count == 0 {
            return;
        }
        self.emit(
            "turn_steered",
            Level::Info,
            &[
                ("transport", json!(transport)),
                ("source", json!("message")),
                ("count", json!(count)),
            ],
        );
    }

    /// Says what happened to guidance a turn never saw.
    fn report_unseen(&self, unseen: &Unseen) {
        if unseen.requeued > 0 {
            self.emit(
                "steer_requeued",
                Level::Info,
                &[
                    ("transport", json!(unseen.transport)),
                    ("count", json!(unseen.requeued)),
                ],
            );
        }
        if unseen.dropped > 0 {
            self.emit(
                "steer_undelivered",
                Level::Warn,
                &[
                    ("transport", json!(unseen.transport)),
                    ("count", json!(unseen.dropped)),
                ],
            );
            self.alert(
                "steer_undelivered",
                &unseen.turn_key,
                &format!(
                    "{} piece(s) of guidance reached the turn after its last step and were not \
                     delivered; send them as a message",
                    unseen.dropped
                ),
            );
        }
    }

    // ---- reply context -------------------------------------------------------------------

    /// Hide the full source before making a quote; the live job retains its original metadata.
    fn sense_quote(&self, p: &InboundParams) -> Option<Quote> {
        let r = p.transport_meta.get("reply_to")?;
        let raw = r.get("text").and_then(Value::as_str)?;
        let text = self.quote_snippet(raw, &p.transport)?;
        let author = if r.get("from_me").and_then(Value::as_bool) == Some(true) {
            QuoteAuthor::Agent
        } else if let Some(id) = r.get("sender_external_id").and_then(id_text) {
            QuoteAuthor::Sender(id)
        } else {
            QuoteAuthor::Unknown
        };
        Some(Quote { author, text })
    }

    fn quote_snippet(&self, raw: &str, transport: &str) -> Option<String> {
        let hidden = self
            .inner
            .store
            .hide_chat_projection(raw, &self.inner.config.redactor)
            .map_err(|error| {
                self.emit(
                    "chat_secret_projection_error",
                    Level::Error,
                    &[
                        ("transport", json!(transport)),
                        ("error", json!(error.to_string())),
                    ],
                );
            })
            .ok()?;
        snippet(&hidden)
    }

    fn describe_sent(&self, out: &OutboundParams) -> Option<String> {
        let parts = std::iter::once(ouro_arc::hide_numbers(&out.text))
            .chain(out.attachments.iter().map(attachment_label));
        self.quote_snippet(&parts.collect::<Vec<_>>().join(" "), &out.transport)
    }

    fn describe_heard(&self, p: &InboundParams) -> Option<String> {
        let words = p.content_blocks.iter().filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        });
        let parts = words.chain(p.attachments.iter().map(attachment_label));
        self.quote_snippet(&parts.collect::<Vec<_>>().join(" "), &p.transport)
    }

    /// The line above a message in the turn text: its own id, which `in_reply_to` takes to
    /// answer in its thread; whether it is an edit; and the message it answers inline, with who
    /// wrote that and what it said when the sense or this host's own journals know. Where only
    /// its thread is known, the thread's newest message comes before its first. Whose ask another
    /// agent passes on is in the mark on its words, and here when it sent only files. `None` when
    /// there is nothing to say: a message with neither that didn't join (`joined`) a turn
    /// another one opened, whose id `<turn_context>` gives.
    pub(super) fn heading(&self, p: &InboundParams, joined: bool) -> Option<String> {
        let edited = p.transport_meta["edited"] == true;
        let answers = reply_target(p).map(|id| {
            let quote = self.sense_quote(p).or_else(|| self.recall_quote(p, &id));
            if let Some(newest) = self.newest_in_thread(p, &id) {
                let first = match quote {
                    Some(q) => self.quoted_in_thread(p, &q, &id),
                    None => format!(": message {id}"),
                };
                return format!(
                    "replying to a thread. Its newest message, {newest}. Its first{first}"
                );
            }
            match quote {
                Some(q) => {
                    let author = self.quote_author(p, &q.author);
                    let said = self.quoted_words(p, &q, &id);
                    format!("replying to {author}: {said} (message {id})")
                }
                None => format!("replying to message {id}"),
            }
        });
        let passed_on = (identity::asked_by(p))
            .filter(|_| {
                !(p.content_blocks.iter())
                    .any(|b| matches!(b, ContentBlock::Text { text } if !text.trim().is_empty()))
            })
            .map(|asked| {
                let said = identity::passed_on(&asked);
                format!("the agent that sent this says {said}")
            });
        if !joined && !edited && answers.is_none() && passed_on.is_none() {
            return None;
        }
        let own = p.transport_meta.get("message_id").and_then(id_text);
        let own = own.map(|id| format!("message {id}"));
        let said: Vec<_> = [own, passed_on, edited.then(|| "edited".into()), answers]
            .into_iter()
            .flatten()
            .collect();
        (!said.is_empty()).then(|| format!("[{}]", said.join(", ")))
    }

    /// [`Self::heading`] for a message that isn't answered where the turn it joins opened, or may
    /// not be: with the `send_message` arguments that answer it, since the turn's own `reply_to`
    /// leads to where the turn opened.
    fn heading_with_address(&self, sense: &str, p: &InboundParams) -> Option<String> {
        // News for the main chat has no message to name.
        let unnamed =
            || relay::is_relay(&p.transport_meta).then(|| "[replying to no message]".to_string());
        let heading = self.heading(p, true).or_else(unnamed)?;
        let ck = conv_key(&p.transport, &p.conversation_id);
        let Some(to) = self.address(sense, p, &session_of(&ck, p)) else {
            return Some(heading);
        };
        let open = heading.strip_suffix(']').unwrap_or(&heading);
        Some(format!("{open}, reply_to: {}]", to.arguments()))
    }

    /// Finds a replied-to message among what this host handled in the same conversation:
    /// first the agent's own sends (by the ids on their receipt), then inbound messages.
    fn recall_quote(&self, p: &InboundParams, id: &str) -> Option<Quote> {
        let bind = [&*p.transport, &*p.conversation_id, id];
        if (bind.iter()).any(|v| v.chars().count() > MAX_QUOTED_ID_CHARS) {
            return None;
        }
        if let Some(text) = self
            .recall_outbound(&bind)
            .and_then(|out| self.describe_sent(&out))
        {
            return Some(Quote {
                author: QuoteAuthor::Agent,
                text,
            });
        }
        let inbound = self.recall_inbound(&bind)?;
        let text = self.describe_heard(&inbound)?;
        Some(Quote {
            author: QuoteAuthor::Sender(inbound.sender_external_id),
            text,
        })
    }

    /// An earlier send in this transport and conversation, by any id on its receipt.
    fn recall_outbound(&self, bind: &[&str; 3]) -> Option<OutboundParams> {
        let sent = format!(
            "SELECT p.payload FROM side_effect_journal j \
             JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key \
             WHERE j.action = {action} AND j.receipt IS NOT NULL \
             AND (json_extract(j.receipt, '$.external_message_id') = ?3 OR EXISTS \
             (SELECT 1 FROM json_each(j.receipt, '$.other_message_ids') WHERE value = ?3)) \
             AND json_extract(p.payload, '$.transport') = ?1 \
             AND json_extract(p.payload, '$.conversation_id') = ?2 \
             ORDER BY j.rowid DESC LIMIT 1",
            action = sql_text(method::OUTBOUND),
        );
        serde_json::from_value(self.recall_payload(&sent, bind)?).ok()
    }

    /// An earlier message in this transport and conversation, by its platform id.
    fn recall_inbound(&self, bind: &[&str; 3]) -> Option<InboundParams> {
        let heard = "SELECT payload FROM inbound_journal WHERE transport = ?1 \
             AND json_extract(payload, '$.params.conversation_id') = ?2 \
             AND (json_extract(payload, '$.params.transport_meta.message_guid') = ?3 \
             OR CAST(json_extract(payload, '$.params.transport_meta.message_id') AS TEXT) = ?3) \
             AND json_extract(payload, '$.params.transport_meta.late_transcript') IS NULL \
             ORDER BY seq DESC LIMIT 1";
        let payload = self.recall_payload(heard, bind)?;
        serde_json::from_value(payload.get("params")?.clone()).ok()
    }

    /// The newest message sent before `p` in the thread `first` opened, and when. `None` when
    /// the sense named the message `p` answers, or nothing else in the thread is known.
    /// iMessage reports only a thread's first message, whichever one the person answered.
    fn newest_in_thread(&self, p: &InboundParams, first: &str) -> Option<String> {
        let only_thread = unified_threads(&p.transport)
            && p.thread_id.as_deref().map(str::trim) == Some(first)
            && self.sense_quote(p).is_none();
        // With no time, nothing says which messages came before it.
        if !only_thread || p.sent_at == 0 {
            return None;
        }
        let own = (p.transport_meta.get("message_id"))
            .or_else(|| p.transport_meta.get("message_guid"))
            .and_then(id_text)
            .unwrap_or_default();
        let before = p.sent_at.to_string();
        let bind = [&*p.transport, &*p.conversation_id, first, &*before, &*own];
        if (bind.iter()).any(|v| v.chars().count() > MAX_QUOTED_ID_CHARS) {
            return None;
        }
        // An edit is journaled again with the first wording's time, so the later row wins.
        // A send is in the thread when it answers a message that is. Its `thread_id` says nothing:
        // a turn's final answer copies it, even one that went to the main chat. Two sends can share a
        // millisecond, so the later row wins there too.
        let sql = format!(
            "WITH RECURSIVE heard(id, at, seq, payload) AS MATERIALIZED ( \
             SELECT CAST(coalesce(json_extract(payload, '$.params.transport_meta.message_id'), \
             json_extract(payload, '$.params.transport_meta.message_guid')) AS TEXT), \
             json_extract(payload, '$.params.sent_at'), seq, payload \
             FROM inbound_journal WHERE transport = ?1 \
             AND json_extract(payload, '$.params.conversation_id') = ?2 \
             AND trim(json_extract(payload, '$.params.thread_id')) = ?3 \
             AND json_extract(payload, '$.params.transport_meta.reaction') IS NULL \
             AND json_extract(payload, '$.params.transport_meta.late_transcript') IS NULL), \
             sent(id, main, answers, at, nth, payload) AS MATERIALIZED ( \
             SELECT CAST(part.value AS TEXT), json_extract(j.receipt, '$.external_message_id'), \
             json_extract(p.payload, '$.in_reply_to'), j.attempted_at_ms, j.rowid, p.payload \
             FROM side_effect_journal j \
             JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key \
             JOIN json_each(json_insert(coalesce(json_extract(j.receipt, '$.other_message_ids'), \
             '[]'), '$[#]', json_extract(j.receipt, '$.external_message_id'))) part \
             WHERE j.action = {action} AND j.receipt IS NOT NULL \
             AND json_extract(p.payload, '$.in_reply_to') IS NOT NULL \
             AND json_extract(p.payload, '$.transport') = ?1 \
             AND json_extract(p.payload, '$.conversation_id') = ?2), \
             thread(id) AS (SELECT ?3 UNION SELECT id FROM heard \
             UNION SELECT sent.id FROM sent JOIN thread ON sent.answers = thread.id) \
             SELECT json_object('id', id, 'at', at, 'message', json(payload)) FROM ( \
             SELECT id, at, seq, 0 AS nth, payload FROM heard UNION ALL \
             SELECT main, at, 0, nth, payload FROM sent WHERE answers IN (SELECT id FROM thread)) \
             WHERE id NOT IN (?3, ?5) AND at > 0 AND at < CAST(?4 AS INTEGER) \
             ORDER BY at DESC, seq DESC, nth DESC LIMIT 1",
            action = sql_text(method::OUTBOUND),
        );
        let found = self.recall_payload(&sql, &bind)?;
        let message = &found["message"];
        let quote = if let Some(heard) = message.get("params") {
            let heard: InboundParams = serde_json::from_value(heard.clone()).ok()?;
            Quote {
                text: self.describe_heard(&heard)?,
                author: QuoteAuthor::Sender(heard.sender_external_id),
            }
        } else {
            let sent: OutboundParams = serde_json::from_value(message.clone()).ok()?;
            Quote {
                text: self.describe_sent(&sent)?,
                author: QuoteAuthor::Agent,
            }
        };
        let earlier = match owed::ago(p.sent_at, found["at"].as_u64()?) {
            ago if ago == "just now" => "just before".to_string(),
            ago => ago.replace(" ago", " earlier"),
        };
        let quoted = self.quoted_in_thread(p, &quote, found["id"].as_str()?);
        Some(format!("{earlier}{quoted}"))
    }

    /// A message of the thread `p` was written in: who wrote it, what it said and its id.
    fn quoted_in_thread(&self, p: &InboundParams, q: &Quote, id: &str) -> String {
        let from = match &q.author {
            QuoteAuthor::Sender(who) if *who == p.sender_external_id => "them".into(),
            author => self.quote_author(p, author),
        };
        let words = self.quoted_words(p, q, id);
        format!(", from {from}: {words} (message {id})")
    }

    /// What message `id` of the chat `p` came in said, unless a model refused the turn on it: its
    /// words would have this turn refused too. One that was then answered alone is quoted.
    fn quoted_words(&self, p: &InboundParams, q: &Quote, id: &str) -> String {
        // From the few refusals, since a chat can have tens of thousands of messages.
        let sql = "SELECT 'true' FROM control_flags f \
             CROSS JOIN inbound_journal i ON i.idempotency_key = substr(f.name, 14) \
             WHERE f.name > 'turn-refused:' AND f.name < 'turn-refused;' AND f.value = 1 \
             AND i.transport = ?1 AND json_extract(i.payload, '$.params.conversation_id') = ?2 \
             AND (json_extract(i.payload, '$.params.transport_meta.message_guid') = ?3 \
             OR CAST(json_extract(i.payload, '$.params.transport_meta.message_id') AS TEXT) = ?3) \
             AND NOT EXISTS (SELECT 1 FROM turn_attempts t \
             WHERE t.inbound_key = i.idempotency_key || ?4 AND t.status = 'completed') \
             LIMIT 1";
        let here = self.recall_payload(sql, &[&p.transport, &p.conversation_id, id, ALONE]);
        // A sense can quote a message that only the other machine heard.
        let store = &self.inner.store;
        let elsewhere = || store.refused_elsewhere(&p.transport, &p.conversation_id, id);
        if here.is_some() || elsewhere().unwrap_or(true) {
            return WORDS_LEFT_OUT.into();
        }
        let said = format!("\"{}\"", q.text);
        let from = outside::source(&p.transport, &self.quote_author(p, &q.author));
        match from.filter(|_| !matches!(q.author, QuoteAuthor::Agent)) {
            Some(from) => mark_inline(&from, &said),
            None => said,
        }
    }

    /// The payload a one-row lookup in the journals finds.
    pub(crate) fn recall_payload(&self, sql: &str, bind: &[&str]) -> Option<Value> {
        (self.inner.store.find_payload(sql, bind)).unwrap_or_else(|e| {
            self.emit(
                "reply_context_unavailable",
                Level::Warn,
                &[("error", json!(e.to_string()))],
            );
            None
        })
    }

    /// Who wrote a quoted message, as the turn text names them.
    fn quote_author(&self, p: &InboundParams, author: &QuoteAuthor) -> String {
        match author {
            QuoteAuthor::Agent => "you".into(),
            QuoteAuthor::Sender(id) if *id == p.sender_external_id => "their own message".into(),
            QuoteAuthor::Sender(id) => self
                .inner
                .friends
                .lookup_in_tenant(&p.transport, id, tenant_of(p))
                .map(|f| f.name.trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "someone else".into()),
            QuoteAuthor::Unknown => "a message".into(),
        }
    }

    // ---- outbound ------------------------------------------------------------------------

    fn outbound_params(
        &self,
        ctx: &Ctx<'_>,
        key: &str,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
        ui: Option<ComposedUi>,
    ) -> OutboundParams {
        let p = &ctx.job.params;
        // An approval card's journal row is bound to its key, so one whose place is refused could
        // not be sent again elsewhere ([`Self::give_up`]): it stays in the main chat.
        let in_reply_to = match ui {
            None => self.answer_under(ctx),
            Some(_) => None,
        };
        let composed = ui.filter(|_| ctx.link.capabilities.composed_ui);
        OutboundParams {
            meta: SenseLink::blank_meta(),
            idempotency_key: key.into(),
            transport: p.transport.clone(),
            conversation_id: p.conversation_id.clone(),
            thread_id: p.thread_id.clone(),
            in_reply_to,
            kind,
            stream_id,
            text: text.into(),
            composed_ui: composed,
            attachments: Vec::new(),
            // Or a guest's ask would come back to the agent that passed it on as this one's own.
            asked_by: ctx.sender.asked_by.clone(),
        }
    }

    fn send_outbound_unjournaled(
        &self,
        ctx: &Ctx<'_>,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
    ) -> Result<(DeliveryReceipt, Value, String), LinkError> {
        let key = format!("stream:{}:{}", ctx.job.key, self.now());
        let params = self.outbound_params(ctx, &key, kind, stream_id, text, None);
        self.inner.runner.sending(&ctx.link.sense_id);
        self.catch_up_pause(ctx.link);
        let v = fresh_receipt(ctx.link.request(method::OUTBOUND, &params, SEND_TIMEOUT)?);
        serde_json::from_value(v.clone())
            .map(|receipt| (receipt, v, key))
            .map_err(|_| LinkError::Disconnected)
    }

    /// Delivers the turn's answer under `out:<turn>:<n>`. A receipt on one of these keys is
    /// what recovery reads as "this turn was answered".
    fn deliver(
        &self,
        ctx: &mut Ctx<'_>,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
        type_in: Option<&InboundParams>,
    ) -> bool {
        self.tell_first(ctx.job, kind);
        if ctx.sent == 0 || self.gave_way(&ctx.job.key) {
            let elsewhere = self.answered_elsewhere(ctx.job);
            if elsewhere == Say::Wait {
                return self.wait_for_copy_decision(ctx);
            }
            let done = elsewhere == Say::Done;
            let need_not = ctx.sent == 0 && self.need_not_tell(ctx, done, stream_id.as_deref());
            if need_not || done {
                ctx.sent += 1;
                return true;
            }
        }
        self.answers_itself(&ctx.job.key);
        ctx.sent += 1;
        let key = answer_key(&ctx.job.key, ctx.sent);
        if let Some(p) = type_in {
            self.typing(ctx.link, p, TypingState::Start);
        }
        // A journaled answer is resent under its key until it lands or the agent is told it
        // didn't, so the turn is over either way. Left open, its messages would be answered twice.
        let delivered = self.deliver_keyed(ctx, &key, kind, stream_id, text, None, None);
        if let Some(p) = type_in {
            self.typing(ctx.link, p, TypingState::Stop);
        }
        delivered || self.plain_answer(&key) || self.waits_for_resume(ctx, &key)
    }

    fn deliver_refusal(
        &self,
        ctx: &mut Ctx<'_>,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
    ) {
        if !self.deliver(ctx, kind, stream_id, text, None) {
            self.alert(
                "refusal_reply_undelivered",
                &ctx.origin.key,
                "the refusal receipt could not be delivered",
            );
        }
    }

    /// Puts an owed replay back to run again at the next resume, when a pause kept its answer
    /// from going out ([`Self::take_back_paused`]). Always false: the turn isn't over.
    fn waits_for_resume(&self, ctx: &mut Ctx<'_>, key: &str) -> bool {
        if lock(&self.inner.taken_back).remove(key) {
            let store = &self.inner.store;
            if let Err(e) = store.defer_waiting_turn(&ctx.job.key, ctx.attempt) {
                self.alert("held_reply_not_kept", &ctx.job.key, &e.to_string());
                return false;
            }
            ctx.put_back = true;
            // It may have been resumed since, so it is due now rather than held by the pause.
            let replays = &self.inner.replays;
            replays.book(&ctx.job.key, &ctx.job.sense_id, self.now());
            self.start_replay_thread();
        }
        false
    }

    /// Takes back an owed replay's answer that only a pause refused, so that its turn can send it
    /// after the resume: left as unconfirmed, it would be owed for good and never tried again.
    /// Nothing asks for a replay twice, unlike a message somebody is there to write again.
    fn take_back_paused(&self, link: &SenseLink, key: &str, turn: &str) -> bool {
        let store = &self.inner.store;
        // One already over, as when the model refused it, can't send this again.
        let open =
            matches!(store.turn_attempt(turn), Ok(Some(t)) if t.status == TurnStatus::Running);
        if !open || !self.holds_replays(&link.sense_id) {
            // Not paused means just resumed: the next retry goes through.
            return false;
        }
        match store.withdraw_unsent(key, self.now()) {
            Ok(()) => {
                lock(&self.inner.taken_back).insert(key.to_string());
                self.emit("outbound_held", Level::Info, &[("key", json!(key))]);
                true
            }
            Err(e) => {
                self.alert("held_send_not_withdrawn", key, &e.to_string());
                false
            }
        }
    }

    /// What the call waiting on `p` would run with, read from the stored request its digest binds,
    /// so the card can't show another call's. Secrets are hidden.
    fn stored_arguments(&self, p: &ApprovalPrompt) -> Option<String> {
        let store = &self.inner.store;
        let stored = store.get_approval_with_generation(&p.checkpoint_id);
        let a = stored.ok().flatten()?.checkpoint;
        (a.recompute_digest() == p.digest)
            .then(|| self.inner.config.redactor.redact_json(&a.tool_call.input))
    }

    /// What [`whole_arguments`] says of `p`'s call.
    fn asked_arguments(&self, p: &ApprovalPrompt) -> (Vec<String>, String) {
        match self.stored_arguments(p) {
            Some(json) => whole_arguments(&json),
            None => {
                let said = format!(
                    "Its arguments couldn't be read here. Before you approve, read it with \
                     `ouro-v2 approvals --bundle <this agent's bundle>`, under {}.",
                    p.checkpoint_id
                );
                (Vec::new(), said)
            }
        }
    }

    /// The start of `p`'s arguments, all of them unless they are long, to tell two requests for the
    /// same tool apart. None when there are none to show.
    pub(super) fn told_apart_by(&self, p: &ApprovalPrompt) -> Option<String> {
        let json = self.stored_arguments(p).filter(|json| json != "{}")?;
        // told: the mark after it
        let start: String = json.chars().take(MAX_CARD_ARGUMENTS).collect();
        Some(match start.len() < json.len() {
            true => format!("{start}… (cut here; the request itself shows all of it)"),
            false => start,
        })
    }

    /// Asks which of the requests still waiting an answer was for. `begins` says why it did
    /// nothing.
    fn which_request(&self, begins: &str, waiting: &[&PendingApproval]) -> String {
        let mut out = begins.to_string();
        for p in waiting {
            let answers: Vec<_> = (p.ui.actions.iter().enumerate())
                .map(|(i, a)| format!("{} to {}", p.first + i, a.label.to_lowercase()))
                .collect();
            let answers = answers.join(" or ");
            let answers = match p.delivered {
                true => format!("reply {answers}"),
                false => "I can't tell yet whether its card reached you".to_string(),
            };
            out.push_str(&format!("\n- {}: {answers}", p.prompt.summary));
            if let Some(arguments) = self.told_apart_by(&p.prompt) {
                out.push_str(&format!("\n```\n{arguments}\n```"));
            }
        }
        out
    }

    /// Delivers an approval card under `out:<turn>:<n>`, binding the outbound journal key and
    /// receipt callback strictly to `identity` (`(checkpoint_id, digest)`).
    fn deliver_approval(
        &self,
        ctx: &mut Ctx<'_>,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
        ui: ComposedUi,
        identity: ApprovalIdentity,
    ) -> bool {
        ctx.sent += 1;
        self.tell_first(ctx.job, kind);
        let key = answer_key(&ctx.job.key, ctx.sent);
        self.deliver_keyed(ctx, &key, kind, stream_id, text, Some(ui), Some(identity))
    }

    /// Delivers housekeeping (an outage or error notice, or the close of a failed attempt's
    /// stream) under `notice:<turn>:<attempt>:<n>`. Kept apart from the answer keys, a notice
    /// never counts as the answer and never takes the key a replay's answer needs.
    fn deliver_notice(
        &self,
        ctx: &mut Ctx<'_>,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
    ) -> bool {
        ctx.notices += 1;
        let key = notice_key(&ctx.job.key, ctx.attempt, ctx.notices);
        self.deliver_keyed(ctx, &key, kind, stream_id, text, None, None)
    }

    /// Journals `attempted` before the write, then records the receipt. Returns whether the
    /// outbound is settled (an uncertain write leaves the turn for recovery).
    #[allow(clippy::too_many_arguments)]
    fn deliver_keyed(
        &self,
        ctx: &Ctx<'_>,
        key: &str,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
        ui: Option<ComposedUi>,
        approval: Option<ApprovalIdentity>,
    ) -> bool {
        let params = self.outbound_params(ctx, key, kind, stream_id, text, ui);
        self.deliver_params(ctx.link, &params, approval, false)
    }

    /// A pause stops the write when it is `unprompted`.
    fn deliver_params(
        &self,
        link: &SenseLink,
        params: &OutboundParams,
        approval: Option<ApprovalIdentity>,
        unprompted: bool,
    ) -> bool {
        // A sense that restarted during the turn is on a new connection, whether or not the host
        // has closed the old one yet. It is looked up before the row is journaled, so a
        // reconnect's recovery never sends the same row too.
        let current = self.link_for(&link.sense_id);
        let link = current.as_deref().unwrap_or(link);
        let key = params.idempotency_key.as_str();
        let payload = serde_json::to_value(params).unwrap_or(Value::Null);
        let digest = digest_of(&payload);
        let supports = self.idempotent(link);
        let store = &self.inner.store;
        let seen = self.note_sending(params, None);
        let mut delivery = None;
        let mut booking = lock(&self.inner.idle.0);
        if approval.is_none() && params.composed_ui.is_none() && params.attachments.is_empty() {
            let began = Instant::now();
            let mut stream_closed = false;
            loop {
                match self.answer_from_another_session(params) {
                    Ok(Some((sent, status))) if status == "reserved" || status == "attempted" => {
                        self.emit(
                            "answer_waiting_beside",
                            Level::Info,
                            &[("key", json!(key)), ("send", json!(sent))],
                        );
                        let Some(left) = SEND_TIMEOUT.checked_sub(began.elapsed()) else {
                            self.alert(
                                "outbound_repeat_check_failed",
                                key,
                                "another session's answer has not settled",
                            );
                            return false;
                        };
                        booking = self
                            .inner
                            .idle
                            .1
                            .wait_timeout(booking, left)
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .0;
                    }
                    Ok(Some((sent, status))) => {
                        self.emit(
                            "answer_seen_to_beside",
                            Level::Info,
                            &[
                                ("key", json!(key)),
                                ("send", json!(sent)),
                                ("status", json!(status)),
                            ],
                        );
                        if !stream_closed && let Some(stream_id) = params.stream_id.as_deref() {
                            let completed = match self.completed_stream(&sent, stream_id) {
                                Ok(completed) => completed,
                                Err(error) => {
                                    self.alert("outbound_repeat_check_failed", key, &error);
                                    return false;
                                }
                            };
                            if !completed {
                                let mut closing = params.clone();
                                closing.text.clear();
                                closing.idempotency_key = format!("stream-close:{key}");
                                closing.kind = OutboundKind::StreamFinal;
                                drop(booking);
                                if let Err(error) =
                                    link.request(method::OUTBOUND, &closing, SEND_TIMEOUT)
                                {
                                    self.alert(
                                        "outbound_repeat_check_failed",
                                        key,
                                        &format!("could not close the original stream: {error}"),
                                    );
                                    return false;
                                }
                                booking = lock(&self.inner.idle.0);
                                stream_closed = true;
                                continue;
                            }
                        }
                        if status == "receipt" {
                            delivery = match self.known_delivery(&sent) {
                                Ok(delivery) => Some(delivery),
                                Err(error) => {
                                    self.alert("outbound_repeat_check_failed", key, &error);
                                    return false;
                                }
                            };
                            break;
                        }
                        return true;
                    }
                    Ok(None) => break,
                    Err(error) => {
                        self.alert("outbound_repeat_check_failed", key, &error);
                        return false;
                    }
                }
            }
        }
        // Atomically persist the write-once `side_effect_payloads` row AND begin its initial
        // `side_effect_journal` row in ONE SQLite `IMMEDIATE` transaction. Any payload
        // kind/identity conflict against a pre-existing write-once row (whether incoming is
        // `Approval` OR `NonApproval`) fails closed without modifying the journal or sending.
        let outcome = store.begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: key,
                action: method::OUTBOUND,
                digest: &digest,
                supports_idempotency: supports,
                can_reconcile: false,
            },
            &payload,
            approval
                .as_ref()
                .map(|ident| (ident.checkpoint_id.as_str(), ident.digest.as_str())),
            self.now(),
        );
        drop(booking);
        match outcome {
            Ok(SideEffectWithPayloadOutcome::Started { stored, .. }) => {
                // Again, for a message that came in since.
                self.note_sending(params, Some(&seen));
                let compatible = match approval.as_ref() {
                    Some(ident) => stored_payload_matches_approval(
                        &stored,
                        &ident.checkpoint_id,
                        &ident.digest,
                    ),
                    None => {
                        matches!(stored.kind, SideEffectPayloadKind::NonApproval)
                            && !payload_carries_approval_digest(&stored.payload)
                    }
                };
                if !compatible {
                    return false;
                }
                if let Some(delivery) = delivery {
                    return match self.save_known_delivery(key, delivery) {
                        Ok(_) => true,
                        Err(error) => {
                            self.alert("outbound_repeat_check_failed", key, &error);
                            false
                        }
                    };
                }
                if unprompted && self.recheck_unprompted(&link.sense_id, key).is_err() {
                    return false;
                }
                self.send_and_settle(link, params, approval, None)
            }
            Ok(SideEffectWithPayloadOutcome::Existing { record, stored }) => {
                // Replaying a turn reaches the same keys: delivered ones are skipped, uncertain
                // ones wait for recovery instead of being sent a second time. Never credit a
                // receipt unless it matches BOTH the stored payload's kind/identity AND digest.
                if record.receipt.is_none() || record.digest.is_empty() {
                    return false;
                }
                let Some(stored) = stored else {
                    return false;
                };
                let stored_digest = digest_of(&stored.payload);
                if !ct_eq_bytes(record.digest.as_bytes(), stored_digest.as_bytes()) {
                    return false;
                }
                match approval {
                    Some(ident) => stored_payload_matches_approval(
                        &stored,
                        &ident.checkpoint_id,
                        &ident.digest,
                    ),
                    None => {
                        matches!(stored.kind, SideEffectPayloadKind::NonApproval)
                            && !payload_carries_approval_digest(&stored.payload)
                    }
                }
            }
            Ok(SideEffectWithPayloadOutcome::PayloadConflict { .. }) | Err(_) => false,
        }
    }

    /// Durably records delivery for `(checkpoint_id, digest)` and flips `pending.delivered` in
    /// memory ONLY when the active pending approval's exact `(checkpoint_id, digest)` matches.
    fn confirm_approval_delivered(&self, checkpoint_id: &str, digest: &str) {
        if let Err(e) = self.decisions().mark_delivered(checkpoint_id, digest) {
            self.decision_store_failed("delivered", &e);
        }
        let mut approvals = lock(&self.inner.approvals);
        for pending in approvals.values_mut().flatten() {
            if pending.prompt.checkpoint_id == checkpoint_id
                && ct_eq_bytes(pending.prompt.digest.as_bytes(), digest.as_bytes())
            {
                pending.delivered = true;
            }
        }
    }

    /// Resolves the exact `(checkpoint_id, digest)` atomically paired write-once with a
    /// journaled outbound approval card payload before retrying it, verifying BOTH that the
    /// journal row's digest matches the canonical SHA-256 digest of the stored payload AND
    /// any digest carried in `params.composed_ui`. Legacy or mismatched rows return `None`
    /// and NEVER mark any pending approval card delivered.
    fn outbound_approval_identity(
        &self,
        key: &str,
        params: &OutboundParams,
    ) -> Option<ApprovalIdentity> {
        let (Some(rec), Some(stored)) = self.inner.store.get_side_effect_and_payload(key).ok()?
        else {
            return None;
        };
        if rec.digest.is_empty() {
            return None;
        }
        let stored_digest = digest_of(&stored.payload);
        if !ct_eq_bytes(rec.digest.as_bytes(), stored_digest.as_bytes()) {
            return None;
        }
        let bound = stored.approval()?.clone();
        if !stored_payload_matches_approval(&stored, &bound.checkpoint_id, &bound.digest) {
            return None;
        }
        let matches_params = match params.composed_ui.as_ref() {
            None => true,
            Some(_) => approval_digest_in_params(params)
                .as_deref()
                .is_some_and(|d| ct_eq_bytes(d.as_bytes(), bound.digest.as_bytes())),
        };
        matches_params.then_some(ApprovalIdentity {
            checkpoint_id: bound.checkpoint_id,
            digest: bound.digest,
        })
    }

    /// Verifies in a single SQLite read-snapshot that `key` holds BOTH a receipted
    /// `side_effect_journal` row and a stored approval payload for `(checkpoint_id, digest)`
    /// whose canonical SHA-256 digest matches `side_effect_journal.digest`.
    fn verified_delivered_approval_pair(
        &self,
        key: &str,
        checkpoint_id: &str,
        digest: &str,
    ) -> bool {
        let Ok((Some(rec), Some(stored))) = self.inner.store.get_side_effect_and_payload(key)
        else {
            return false;
        };
        if rec.receipt.is_none() || rec.digest.is_empty() {
            return false;
        }
        if !stored_payload_matches_approval(&stored, checkpoint_id, digest) {
            return false;
        }
        let stored_digest = digest_of(&stored.payload);
        ct_eq_bytes(rec.digest.as_bytes(), stored_digest.as_bytes())
    }

    fn idempotent(&self, link: &SenseLink) -> bool {
        self.inner
            .config
            .binding(&link.sense_id)
            .is_some_and(|b| b.idempotent_outbound)
    }

    /// Sends a journaled outbound and settles it. A refusal the sense calls retryable is resent
    /// under the same key after each of [`HostConfig::outbound_retry_ms`]'s waits
    /// ([`CALL_RETRY_MS`]'s on a call). Past them,
    /// the answer is given up ([`Host::give_up`]). A send with no answer stays `attempted` for
    /// [`Host::sweep_stuck_outbound`]. Returns whether the outbound is settled.
    fn send_and_settle(
        &self,
        link: &SenseLink,
        params: &OutboundParams,
        approval: Option<ApprovalIdentity>,
        mut retry: Option<u32>,
    ) -> bool {
        let key = params.idempotency_key.as_str();
        let _sending = self.sending(key);
        let waits = if !self.idempotent(link) {
            &[]
        } else if link.sense_id == "voice" {
            CALL_RETRY_MS.as_slice()
        } else {
            self.inner.config.outbound_retry_ms.as_slice()
        };
        let mut waits = waits.iter();
        let turn = key
            .strip_prefix("out:")
            .and_then(|s| s.rsplit_once(':'))
            .filter(|(k, n)| {
                (k.starts_with("voice:") || owed::is_owed_replay(k)) && n.parse::<u32>().is_ok()
            })
            .map(|(k, _)| k);
        // Whether this is an owed replay's answer that was only ever refused before it began, for a
        // pause or as too late. An attempt from before this call may have gone out.
        let mut still_unsent =
            retry.is_none() && turn.is_some_and(owed::is_owed_replay) && self.plain_answer(key);
        // What the last try that got only part of it there said.
        let mut stopped_partway: Option<RpcError> = None;
        // An attempt from before this call may have got some of a streamed answer there. A sense
        // that refuses every try as too late never looked.
        let mut earlier_unknown = retry.is_some() && params.kind == OutboundKind::StreamFinal;
        // Whether no attempt at it showed anybody any of it.
        let mut never_went = retry.is_none();
        loop {
            let error = match self.send_journaled(link, key, params, approval.clone(), retry) {
                Ok(()) => {
                    self.tell_it_arrived(params);
                    return true;
                }
                Err(e) => e,
            };
            if self.settle_ended_call(link, key, turn, &error, approval.is_some()) {
                // Only a receipt can make a spoken approval eligible for an answer.
                return approval.is_none();
            }
            // The start of a streamed answer may be on screen already, so only a whole message
            // that was too late is known to be unseen.
            still_unsent &= matches!(&error, LinkError::Rejected(e) if e.is_paused()
                || (e.is_too_late() && params.kind == OutboundKind::Message));
            if still_unsent && turn.is_some_and(|turn| self.take_back_paused(link, key, turn)) {
                return false;
            }
            let refused = match &error {
                LinkError::Rejected(e) => Some(e),
                LinkError::BeforeWrite | LinkError::Disconnected | LinkError::Timeout => None,
            };
            let retryable = refused.is_some_and(RpcError::is_retryable);
            earlier_unknown &= refused.is_none_or(RpcError::is_too_late);
            never_went = match refused {
                // The sense never looked at it, which says nothing of earlier attempts, nor of the
                // start of a streamed answer.
                Some(e) if e.is_too_late() || e.is_paused() => {
                    never_went && params.kind == OutboundKind::Message
                }
                // A sense speaks for every attempt ([`RpcError::nothing_sent`]), unless one here
                // got part of it there. `not_sent` on older senses describes just the last post.
                Some(e) => {
                    stopped_partway.is_none()
                        && error.refused_whole()
                        && e.data.as_ref().is_none_or(|data| data["not_sent"] != true)
                }
                None => false,
            };
            if let Some(e) = refused.filter(|_| error.partial().is_some()) {
                stopped_partway = Some(e.clone());
            }
            // A recovery lookup can carry a retryable transport code and still say
            // definitively that nothing went. Once its waits are spent, don't hide it as unknown.
            let recovering_message = retry.filter(|_| {
                link.sense_id == "imessage"
                    && params.transport == "imessage"
                    && params.kind == OutboundKind::Message
                    && approval.is_none()
            });
            if let Some(attempt) = recovering_message
                && error.refused_whole()
                // A refused reply stays unconfirmed, which keeps its question owed: recovery and
                // older versions take a `cleared` reply for an answer.
                && !key.starts_with("out:")
                && !(retryable && waits.len() > 0)
                && self.plain_answer(key)
            {
                // Older adapters promote a refusal of slot zero (`not_sent`) to
                // `nothing_sent` even if a later part had a GUID before the crash.
                // Even text alone can have been split into several bubbles.
                if matches!(&error, LinkError::Rejected(e) if e.data.as_ref().is_some_and(|data| data["not_sent"] == true))
                    && (params.attachments.len() > 1 || !params.text.trim().is_empty())
                {
                    return self.park_imessage(
                        key,
                        attempt,
                        "The first part was refused. Other parts may have arrived.",
                        true,
                    );
                }
                // A handed one stays free to go, as in [`Self::send_unprompted`]: its hand-off is
                // still open here, and tries it again.
                if self.hand_off_is_open(&link.sense_id, params)
                    && matches!(
                        self.inner.store.clear_attempt(key, attempt, self.now()),
                        Ok(true)
                    )
                {
                    let refused = [("key", json!(key)), ("error", json!(error.to_string()))];
                    self.emit("outbound_refused", Level::Warn, &refused);
                    return true;
                }
                if let Err(error) =
                    self.inner
                        .store
                        .record_attempt_refusal(key, attempt, self.now())
                {
                    self.alert("outbound_refusal_not_saved", key, &error.to_string());
                    return false;
                }
                self.alert(
                    "outbound_failed",
                    key,
                    "iMessage refused the send; nothing was sent",
                );
                return true;
            }
            let never_began = retry.is_none() && refused.is_some_and(RpcError::is_too_late);
            // An approval card keeps recovery's own budget: the sweep and reconnects resend it.
            // One that never began is asked for again here, since recovery only looks it up.
            if retryable
                && (approval.is_none() || never_began)
                && let Some(&wait_ms) = waits.next()
            {
                self.emit(
                    "outbound_retry",
                    Level::Warn,
                    &[
                        ("key", json!(key)),
                        ("error", json!(error.to_string())),
                        ("wait_ms", json!(wait_ms)),
                    ],
                );
                std::thread::sleep(Duration::from_millis(wait_ms));
                // The machine may have slept, and another copy answered.
                if self.left_to_other(key) {
                    return approval.is_none();
                }
                let store = &self.inner.store;
                if !self.holds_unasked(&link.sense_id, key)
                    && let Ok(attempt) = store.retry_with_same_key(key, self.now())
                {
                    // The sense has no record of a send it refused for a pause or as too late, so
                    // it is new to it.
                    retry = (!(still_unsent || never_began)).then_some(attempt);
                    continue;
                }
                // A reconnect's recovery settled it during the wait, so there is nothing to tell.
                if let Ok(Some(rec)) = store.get_side_effect(key)
                    && rec.status != SideEffectStatus::Attempted
                {
                    // Only a card that was delivered may be answered, not one recovery gave up.
                    return approval.is_none() || rec.status == SideEffectStatus::Receipt;
                }
            }
            self.emit(
                "outbound_uncertain",
                Level::Warn,
                &[("key", json!(key)), ("error", json!(error.to_string()))],
            );
            // Only a refusal that settles it: terminal, unconfirmed for good, or retryable with
            // its retries spent.
            // Anything else (no answer, an internal error) may have landed and waits for the
            // sweep, as does an approval card, or a row that might be one, whose identity is
            // bound to its key.
            return match refused {
                Some(e)
                    if (retryable || matches!(e.code, code::TERMINAL | code::UNCONFIRMED))
                        && approval.is_none()
                        && self.plain_answer(key) =>
                {
                    let detail = failure_detail(&self.inner.config.redactor, &e.message);
                    // Refused outright, none of it may have arrived: only doubt can count as out.
                    let partial = error.partial().is_some() || e.code != code::UNCONFIRMED;
                    if never_went && key.starts_with("out:") {
                        let store = &self.inner.store;
                        return match store.never_went(key, retry, &detail, self.now()) {
                            Ok(true) => self.give_up(link, params, e, never_went),
                            Ok(false) => false,
                            Err(error) => {
                                let error = error.to_string();
                                self.alert("outbound_uncertainty_not_saved", key, &error);
                                false
                            }
                        };
                    }
                    if let Some(attempt) = recovering_message {
                        if never_went
                            && whole_reply_refused(&params.transport, e)
                            && let Err(error) = self.inner.runner.reply_not_sent(key)
                        {
                            self.alert("backup_model_delivery_unsaved", key, &error);
                            return false;
                        }
                        return self.park_imessage(key, attempt, &detail, partial);
                    }
                    let unknown = RpcError::new(code::UNCONFIRMED, e.message.clone());
                    // A later try may never have begun, which says nothing of what is there.
                    let (e, detail, partial) = match &stopped_partway {
                        Some(known) if e.code != code::UNCONFIRMED => {
                            let detail =
                                failure_detail(&self.inner.config.redactor, &known.message);
                            (known, detail, true)
                        }
                        None if earlier_unknown => (&unknown, detail, false),
                        _ => (e, detail, partial),
                    };
                    if let Err(error) =
                        self.inner
                            .store
                            .unconfirmed_send(key, &detail, partial, self.now())
                    {
                        self.alert("outbound_uncertainty_not_saved", key, &error.to_string());
                        return false;
                    }
                    self.give_up(link, params, e, never_went)
                }
                _ => {
                    self.inner.replays.request_sweep();
                    self.start_replay_thread();
                    false
                }
            };
        }
    }

    /// A hangup before speech settles this attempt without a receipt, a fallback
    /// message or a note asking the agent to say it again on a dead line.
    fn settle_ended_call(
        &self,
        link: &SenseLink,
        key: &str,
        turn: Option<&str>,
        error: &LinkError,
        verified_approval: bool,
    ) -> bool {
        if link.sense_id != "voice"
            || !matches!(error, LinkError::Rejected(e) if e.is_call_ended())
            || (!verified_approval && !self.plain_answer(key))
        {
            return false;
        }
        if self
            .inner
            .store
            .record_refusal(key, turn, self.now())
            .is_err()
        {
            return false;
        }
        self.emit("outbound_call_ended", Level::Info, &[("key", json!(key))]);
        true
    }

    /// Whether a send is still being tried or was given up as unconfirmed.
    fn in_doubt(&self, key: &str) -> bool {
        use SideEffectStatus::{Attempted, Unknown};
        let sent = self.inner.store.get_side_effect(key);
        matches!(sent, Ok(Some(rec)) if matches!(rec.status, Attempted | Unknown))
    }

    /// Whether `key`'s stored payload is known to carry no approval.
    fn plain_answer(&self, key: &str) -> bool {
        matches!(
            self.inner.store.get_side_effect_and_payload(key),
            Ok((_, Some(stored))) if matches!(stored.kind, SideEffectPayloadKind::NonApproval)
                && !payload_carries_approval_digest(&stored.payload)
        )
    }

    fn send_journaled(
        &self,
        link: &SenseLink,
        key: &str,
        params: &OutboundParams,
        approval: Option<ApprovalIdentity>,
        retry: Option<u32>,
    ) -> Result<(), LinkError> {
        self.inner.runner.sending(&link.sense_id);
        self.catch_up_pause(link);
        // Past this check a send that fails may still have arrived.
        if !link.is_open() {
            let _ = self.inner.store.mark_unsent(key, self.now());
            return Err(LinkError::Disconnected);
        }
        if link.sense_id == "a2a" {
            // Only a count, to pace retries by. The reply goes either way.
            let _ = self.peer_dispatch(false);
        }
        let recovery = retry.filter(|_| link.sense_id == "imessage");
        self.request_journaled(link, key, params, approval, recovery)
            .map(|_| ())
    }

    /// `only`: the one attempt whose receipt counts, when an earlier one's must not.
    fn request_journaled(
        &self,
        link: &SenseLink,
        key: &str,
        params: &OutboundParams,
        approval: Option<ApprovalIdentity>,
        only: Option<u32>,
    ) -> Result<Value, LinkError> {
        let host = self.clone();
        let out_key = key.to_string();
        let payload_digest = approval_digest_in_params(params);
        let own_words = approval.is_none() && params.composed_ui.is_none();
        let recovery = only.filter(|_| link.sense_id == "imessage");
        let method = if recovery.is_some() {
            method::RECOVER_OUTBOUND
        } else {
            method::OUTBOUND
        };
        let patience = receipt_timeout(&params.transport, &params.attachments);
        link.request_with_on_ok(method, params, patience, move |v| {
            let v = fresh_receipt(v.clone());
            if let Some(attempt) = only {
                if let Err(error) = host.inner.store.record_attempt_receipt(&out_key, attempt, &v, host.now()) {
                    host.alert("outbound_receipt_not_saved", &out_key, &error.to_string());
                    host.inner.replays.request_sweep();
                    host.start_replay_thread();
                    return;
                }
            } else {
                if let Err(error) = host.record_returned_receipt(&out_key, &v) {
                    host.alert("outbound_receipt_not_saved", &out_key, &error.to_string());
                    host.inner.replays.request_sweep();
                    host.start_replay_thread();
                    return;
                }
            }
            if let Some(identity) = approval
                && payload_digest
                    .as_deref()
                    .is_none_or(|d| ct_eq_bytes(d.as_bytes(), identity.digest.as_bytes()))
                && host.verified_delivered_approval_pair(
                    &out_key,
                    &identity.checkpoint_id,
                    &identity.digest,
                )
            {
                host.confirm_approval_delivered(&identity.checkpoint_id, &identity.digest);
            }
        })
        .map_err(|error| match error {
            LinkError::Rejected(e) if method == method::RECOVER_OUTBOUND
                && matches!(e.code, code::METHOD_NOT_FOUND | code::UNSUPPORTED) =>
            {
                LinkError::Rejected(RpcError::new(code::UNCONFIRMED,
                    "this iMessage sense cannot check an interrupted send; check the chat before sending again"))
            }
            // One that fails in any other way may still have arrived.
            LinkError::BeforeWrite => {
                let _ = self.inner.store.mark_unsent(key, self.now());
                LinkError::BeforeWrite
            }
            other => other,
        })
        .inspect(|receipt| {
            if own_words {
                self.answer_arrived(&link.sense_id, params, receipt);
            }
        })
    }

    /// Tells the runner that a turn's own words reached their chat. Goes by what the journal keeps
    /// of the message they answer, since a receipt can come after a restart.
    fn answer_arrived(&self, sense_id: &str, params: &OutboundParams, receipt: &Value) {
        if hosts_words(&params.text)
            || (params.transport == "a2a"
                && matches!(
                    receipt["external_message_id"]
                        .as_str()
                        .and_then(A2aSubmission::from_receipt),
                    Some((A2aSubmission::Relay, _))
                ))
        {
            return;
        }
        if !params.text.trim().is_empty()
            && receipt["external_message_id"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty())
            && receipt["delivered_at"] != ouro_sense_sdk::DELIVERY_UNCONFIRMED
        {
            let turn = answered_by(&params.idempotency_key)
                .map(|(turn, _)| turn)
                .or_else(|| {
                    params
                        .idempotency_key
                        .strip_prefix("notice:")
                        .and_then(|key| key.rsplit_once(':'))
                        .and_then(|(key, _)| key.rsplit_once(':'))
                        .map(|(turn, _)| turn)
                });
            if let Some(turn) = turn
                && let Err(error) = self.inner.runner.reply_visible(turn, params.text.len())
            {
                self.alert(
                    "backup_model_delivery_unsaved",
                    &params.idempotency_key,
                    &error,
                );
            }
        }
        let Some((turn, answered)) = answered_by(&params.idempotency_key) else {
            return;
        };
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let row = (self.recall_payload(sql, &[answered]))
            .and_then(|mut row| serde_json::from_value(row["params"].take()).ok());
        let Some(p): Option<InboundParams> = row else {
            return;
        };
        if telling::line_of(&p) == Some(params.text.as_str()) {
            return;
        }
        let session = session_of(&conv_key(&p.transport, &p.conversation_id), &p);
        if let Some(to) = self.address(sense_id, &p, &session) {
            let read = self.read_by(turn, answered);
            let group = self.group_in(&p);
            self.told_arrived(&to, group.as_ref(), &params.text, receipt, read.as_deref());
        }
    }

    /// The messages that `turn`, answering `answered`, had read, when its chat has had others.
    pub(crate) fn read_by(&self, turn: &str, answered: &str) -> Option<Vec<String>> {
        let since = self.now().saturating_sub(OWED_WINDOW_MS);
        let read = self.inner.store.read_by_answer(turn, answered, since);
        read.unwrap_or_default()
    }

    /// Tells the runner that `text`, a turn's own words, reached `to` with `receipt`, and which
    /// messages it had `read` when the chat has had others since.
    pub(crate) fn told_arrived(
        &self,
        to: &ReplyTo,
        group: Option<&identity::GroupChat>,
        text: &str,
        receipt: &Value,
        read: Option<&[String]>,
    ) {
        if text.trim().is_empty() {
            return;
        }
        let id = receipt["external_message_id"].as_str();
        let said = Said {
            message_id: id.filter(|id| !id.trim().is_empty()).map(str::to_string),
            text: text.to_string(),
            at_ms: receipt["delivered_at"].as_u64(),
        };
        self.inner.runner.arrived(to, group, &said, read);
    }

    /// The original answer is now `unknown`: it may have partly landed.
    /// A streamed answer that could not be finished goes out whole as a new message, once, unless
    /// part or all of it is already there for good; anything else that said something is told to the agent on its next turn there.
    fn give_up(
        &self,
        link: &SenseLink,
        params: &OutboundParams,
        refusal: &RpcError,
        never_went: bool,
    ) -> bool {
        let key = params.idempotency_key.as_str();
        let says_something = !params.text.trim().is_empty() || params.composed_ui.is_some();
        let partial = refusal.data.as_ref().is_some_and(|d| d["partial"] == true);
        let part_only = params.transport == "imessage"
            && refusal.data.as_ref().is_some_and(|d| d["not_sent"] == true);
        let would_repeat = partial || part_only || refusal.code == code::UNCONFIRMED;
        if refusal.is_whole_peer_busy() {
            // Doctor reads it: the peer turned this away, so our own sense needs no fixing.
            let _ = (self.inner.store).set_flag(&format!("peer-busy:{key}"), true, self.now());
        }
        // The host chose where its own words go, so when nothing went there (the message is gone,
        // or can't be looked up) they go to the main chat. The agent hears of its own sends.
        // A second copy isn't followed by a third: recovery looks for one, and the message stays
        // owed.
        let misplaced = params.in_reply_to.is_some()
            && !key.ends_with(":whole")
            && ["out:", "notice:", OWNER_NOTICE]
                .iter()
                .any(|kind| key.starts_with(kind))
            && !refusal.is_too_late()
            && refusal
                .data
                .as_ref()
                .is_some_and(|d| d["nothing_sent"] == true);
        let unfinished = params.kind == OutboundKind::StreamFinal;
        if (unfinished || misplaced) && says_something && !would_repeat {
            self.emit("outbound_sent_whole", Level::Warn, &[("key", json!(key))]);
            let whole = OutboundParams {
                idempotency_key: format!("{key}:whole"),
                kind: OutboundKind::Message,
                stream_id: None,
                in_reply_to: params.in_reply_to.clone().filter(|_| !misplaced),
                ..params.clone()
            };
            return self.deliver_params(link, &whole, None, is_word_to_owner(key));
        }
        if never_went
            && whole_reply_refused(&params.transport, refusal)
            && let Err(error) = self.inner.runner.reply_not_sent(key)
        {
            self.alert("backup_model_delivery_unsaved", key, &error);
            return false;
        }
        if says_something || !params.attachments.is_empty() {
            let sure = refusal.code != code::UNCONFIRMED;
            self.tell_how_far(params, &refusal.message, partial, sure);
        }
        if self.inner.store.is_never_went(key).unwrap_or(false) {
            self.answer_never_went(key, &link.sense_id);
        }
        true
    }

    /// Has the message that `key` answers tried again, as when its turn fails.
    fn answer_never_went(&self, key: &str, sense_id: &str) {
        if let Some((turn, _)) = answered_by(key) {
            self.note_tried(turn, sense_id, true);
        }
    }

    /// Leaves the agent a note, read at the top of its next turn in the conversation, that an
    /// answer of its there may not have arrived. When nothing else reached that chat either, the
    /// store owes its message again (`ouro_arc::REPLY_UNCONFIRMED`), which wakes the agent and
    /// replaces the note ([`Self::take_notes`]). Only what a turn wrote, its answer or its
    /// words before a tool call, and a send of its own that comes here: that one was cut off by a
    /// restart or a dropped connection, so its call never said how it ended. A notice is the
    /// host's.
    fn tell_agent(&self, params: &OutboundParams, reason: &str) {
        self.tell_how_far(params, reason, false, false);
    }

    /// [`Self::tell_agent`], where a `partial` reason says what became of each part. Only the note
    /// says that, so an owed message doesn't replace it. Unless it is `sure`, all of it may be
    /// there: a part's answer was lost.
    fn tell_how_far(&self, params: &OutboundParams, reason: &str, partial: bool, sure: bool) {
        let key = params.idempotency_key.as_str();
        self.alert("outbound_failed", key, reason);
        let own = key.starts_with(OWN_SEND);
        let wrote = key.starts_with("out:")
            || params.kind == OutboundKind::StreamFinal
            || key
                .strip_suffix(":whole")
                .is_some_and(|first| self.was_streamed(first));
        // The host closes a failed turn's stream with nothing in it.
        let empty = params.text.trim().is_empty()
            && params.composed_ui.is_none()
            && params.attachments.is_empty();
        // An iMessage keeps its own warning ([`Self::park_imessage`]).
        if empty || !(wrote || own && params.transport != "imessage") {
            return;
        }
        let start = start_of(params);
        let reason = failure_detail(&self.inner.config.redactor, reason);
        let next = if params.transport == "mail" {
            "Do not resend; check the Sent folder first."
        } else if params.transport == "a2a" && !sure {
            "Do not resend; check with the peer first."
        } else if params.transport == "imessage" {
            owed::CHECK_IMESSAGE
        } else if partial && !sure {
            "Check the chat, then send only what isn't there."
        } else if partial {
            "If it still matters, send only what didn't arrive."
        } else if own {
            "Check the chat before you send it again."
        } else {
            "If it still matters, say it again."
        };
        let came = if partial && sure {
            format!("only partly arrived ({reason}).")
        } else if partial {
            format!("may not have fully arrived ({reason}).")
        } else {
            format!("may not have fully arrived ({reason}). They may have seen part of it or none.")
        };
        if own {
            self.tell_of_own_send(params, &format!("{came} It began: \"{start}\". {next}"));
            return;
        }
        let note = format!("{YOUR_REPLY}{came} It began: \"{start}\". {next}]");
        let chat = conv_key(&params.transport, &params.conversation_id);
        let kept_apart = format!("partial:{key}");
        let about = if partial { &kept_apart } else { key };
        self.leave_note(&chat, params.asked_by.as_ref(), about, &note);
    }

    /// Whether `key` ended a stream. A notice's second copy goes as a message either way, and only
    /// words the agent wrote are streamed.
    fn was_streamed(&self, key: &str) -> bool {
        let stored = self.inner.store.side_effect_payload(key);
        let Ok(Some(stored)) = stored else {
            return false;
        };
        serde_json::from_value::<OutboundParams>(stored)
            .is_ok_and(|p| p.kind == OutboundKind::StreamFinal)
    }

    /// Tells the agent what its receipt says of a send of its own that a restart or a dropped
    /// connection had cut off.
    fn tell_it_arrived(&self, params: &OutboundParams) {
        if params.idempotency_key.starts_with(OWN_SEND) {
            let start = start_of(params);
            let sent = self.inner.store.get_side_effect(&params.idempotency_key);
            let receipt = sent.ok().flatten().and_then(|sent| sent.receipt);
            let receipt = receipt.unwrap_or(Value::Null);
            let id = receipt["external_message_id"].as_str().unwrap_or_default();
            let what = if receipt["delivered_at"] == ouro_sense_sdk::DELIVERY_UNCONFIRMED {
                "It went out, but nobody has said it arrived."
            } else if id.starts_with(ouro_sense_sdk::A2A_TEXT_ONLY_PREFIX) {
                "Only its text arrived: its files were not sent."
            } else {
                "All of it arrived."
            };
            self.tell_of_own_send(
                params,
                &format!(
                    "was cut off before you heard how it ended. {what} It began: \"{start}\". \
                     Don't send it again."
                ),
            );
        }
    }

    /// Leaves a note on how a send of the agent's own ended, in the chat it went to and, when that
    /// is another chat, the one it was sent from.
    fn tell_of_own_send(&self, params: &OutboundParams, how: &str) {
        let key = params.idempotency_key.as_str();
        let to = conv_key(&params.transport, &params.conversation_id);
        let note = format!("{YOUR_SEND}here with `send_message` {how}]");
        self.leave_note(&to, params.asked_by.as_ref(), key, &note);
        let from = key
            .strip_prefix(OWN_SEND)
            .and_then(|rest| rest.rsplitn(3, ':').nth(2))
            .map(chat_session)
            .filter(|from| *from != to && self.is_chat(from));
        if let Some(from) = from {
            let note = format!("{YOUR_SEND}to {to} with `send_message` {how}]");
            // Its own `asked_by` is for who it went to. Where nothing says whose turn made it, only
            // the peer's own turns hear of it.
            let answered = || {
                let (turn, asked) = self.inner.store.sent_answering(key).ok()??;
                // The yes can be somebody else's than who asked.
                if let Ok(Some(Decided::Approval(approved))) = self.decisions().decided(&turn)
                    && let Some(origin) = approved.origin
                {
                    return origin.asked_by;
                }
                let asked = InboundParams::deserialize(&asked["params"]).ok()?;
                identity::asked_by(&asked)
            };
            let asker = from.starts_with("a2a:").then(answered).flatten();
            self.leave_note(from, asker.as_ref(), &format!("from:{key}"), &note);
        }
    }

    /// Whether `session` is a chat of one of the senses, whose turns read notes.
    fn is_chat(&self, session: &str) -> bool {
        let mut transports = (self.inner.config.senses.iter()).flat_map(|s| &s.transports);
        session
            .split_once(':')
            .is_some_and(|(transport, _)| transports.any(|t| t.transport == transport))
    }

    /// Leaves word in the chat `ck` for its next turn, or its next for `asker` when another agent
    /// asks there for several people.
    fn leave_note(&self, ck: &str, asker: Option<&AskedBy>, key: &str, note: &str) {
        let asker = asker.map(identity::asker_key);
        let store = &self.inner.store;
        if let Err(e) = store.leave_chat_note(ck, asker.as_deref(), key, note) {
            self.alert("chat_note_not_kept", key, &e.to_string());
        }
    }

    /// The notes left for the agent in a conversation ([`Self::leave_note`]), one per line,
    /// without those about a message in `owed`, which the turn is shown as owed instead.
    fn take_notes(&self, ctx: &Ctx<'_>, ck: &str, owed: &[OwedMessage]) -> String {
        let (store, key) = (&self.inner.store, &ctx.job.key);
        let asker = ctx.sender.asked_by.as_ref().map(identity::asker_key);
        let notes = store.take_chat_notes(ck, asker.as_deref(), key, ctx.attempt > 1);
        let notes = notes.unwrap_or_else(|e| {
            self.alert("chat_notes_not_read", key, &e.to_string());
            Vec::new()
        });
        let told = |key: &str| {
            let of = |m: &OwedMessage| key.starts_with(&format!("out:{}:", m.inbound_key));
            owed.iter().any(of)
        };
        let left = notes.into_iter().filter(|note| !told(&note.key));
        left.map(|note| note.note + "\n").collect()
    }

    /// Tells a sense of a pause or resume it hasn't heard of, such as one saved beside the database
    /// while the daemon was frozen. A sense that refuses sends while paused must know before it is
    /// handed one. Each heartbeat checks too, so none stays paused after a resume.
    fn catch_up_pause(&self, link: &SenseLink) {
        link.catch_up_pause(|| self.sense_is_paused(&link.sense_id));
    }

    fn sense_is_paused(&self, sense_id: &str) -> Option<bool> {
        let state = self.inner.notices.is_paused().and_then(|agent| {
            self.inner
                .store
                .flag(&sense_pause_flag(sense_id))
                .map(|sense| agent || sense)
        });
        match state {
            Ok(paused) => Some(paused),
            Err(error) => {
                self.alert("pause_state_not_read", sense_id, &error.to_string());
                None
            }
        }
    }

    /// Tells one sense its effective pause state, without resuming an agent-wide pause.
    pub fn notify_sense_pause(&self, sense_id: &str) {
        let link = lock(&self.inner.links).get(sense_id).cloned();
        if let Some(link) = link {
            self.catch_up_pause(&link);
            if self.sense_is_paused(sense_id) == Some(false) {
                self.replay_owed(sense_id);
            }
        }
    }

    /// Broadcasts a pause/resume notification to all connected senses.
    pub fn notify_pause(&self, paused: bool) {
        let links: Vec<_> = lock(&self.inner.links).values().cloned().collect();
        for l in &links {
            self.catch_up_pause(l);
        }
        if !paused {
            // Owed messages held by the pause get their turn now.
            for l in &links {
                self.replay_owed(&l.sense_id);
            }
        }
    }

    /// Sends a proactive outbound message through a connected sense, respecting the durable
    /// non-LLM pause switch and journaling the outbound side effect before delivery.
    pub fn send_proactive(
        &self,
        sense_id: &str,
        conversation_id: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<String, String> {
        self.send_proactive_with_attachments(
            sense_id,
            conversation_id,
            None,
            text,
            &[],
            idempotency_key,
        )
    }

    /// Checks the local files a proactive message attaches and
    /// stages a copy of each (see [`media::prepare_outbound`]). The error names the file and
    /// says what is wrong with it.
    pub fn prepare_attachments(
        &self,
        files: &[OutboundFile],
    ) -> Result<Vec<OutboundMedia>, AttachmentError> {
        files
            .iter()
            .map(|f| {
                media::prepare_outbound(&self.inner.config.media, f).map_err(|error| {
                    self.emit(
                        "outbound_attachment_refused",
                        Level::Warn,
                        &[("path", json!(f.path)), ("error", json!(error.to_string()))],
                    );
                    AttachmentError {
                        path: f.path.clone(),
                        error,
                    }
                })
            })
            .collect()
    }

    /// [`Host::send_proactive`] with files [`Host::prepare_attachments`] staged. The sense
    /// sends them before the text, or after it on Teams and Telegram, and the text may be empty
    /// when there is at least one. The journal keeps the staged copies' paths, never their bytes.
    pub fn send_proactive_with_attachments(
        &self,
        sense_id: &str,
        conversation_id: &str,
        in_reply_to: Option<&str>,
        text: &str,
        attachments: &[OutboundMedia],
        idempotency_key: &str,
    ) -> Result<String, String> {
        self.send_proactive_with_receipt(
            sense_id,
            conversation_id,
            in_reply_to,
            text,
            attachments,
            idempotency_key,
        )
        .map(|(id, _)| id)
    }

    /// The message id and whether it came from a previous send. Only the journal's
    /// claim, not a lookup before it, tells which caller actually wrote.
    pub fn send_proactive_with_receipt(
        &self,
        sense_id: &str,
        conversation_id: &str,
        in_reply_to: Option<&str>,
        text: &str,
        attachments: &[OutboundMedia],
        idempotency_key: &str,
    ) -> Result<(String, bool), String> {
        let to = Address {
            sense_id,
            conversation_id,
            in_reply_to,
            asked_by: None,
        };
        self.send_proactive_to(&to, text, attachments, idempotency_key, None)
    }

    /// [`Self::send_proactive_with_receipt`] to `to`, saying whose ask it passes on. A message to
    /// an agent is bound to `sender_chat`, the chat that may ask for its status, in the same
    /// journal transaction as the first send attempt. The sense never receives that.
    pub fn send_proactive_to(
        &self,
        to: &Address<'_>,
        text: &str,
        attachments: &[OutboundMedia],
        idempotency_key: &str,
        sender_chat: Option<&str>,
    ) -> Result<(String, bool), String> {
        let (link, params) = self.prepare_proactive(to, text, attachments, idempotency_key)?;
        let sender = sender_chat.map(|session| PeerSender {
            session,
            turn: None,
        });
        let sent = self.send_unprompted(&link, &params, false, sender, None);
        let ck = conv_key(&params.transport, &params.conversation_id);
        let question = lock(&self.inner.direct_answers)
            .iter()
            .find(|send| send.chat == ck && send.key == idempotency_key && send.direct)
            .and_then(|send| send.question.clone());
        // Another copy that takes the question over has to know of it, arrived or not.
        if question.is_some()
            && let Some(copies) = self.inner.copies.get()
        {
            copies.tell();
        }
        let delivered = busy_peer::sent_now(sent?)?;
        // The text is out by now, so a store that fails here is an alert, not a failed send.
        if let Some(question) = question
            && let Err(error) = self.settle_if_arrived(&question, idempotency_key)
        {
            self.alert("outbound_repeat_check_failed", idempotency_key, &error);
        }
        Ok(delivered)
    }

    fn prepare_proactive(
        &self,
        to: &Address<'_>,
        text: &str,
        attachments: &[OutboundMedia],
        idempotency_key: &str,
    ) -> Result<(Arc<SenseLink>, OutboundParams), String> {
        let (sense_id, conversation_id) = (to.sense_id, to.conversation_id);
        if sense_id.trim().is_empty() {
            return Err("sense_id must not be empty".into());
        }
        if conversation_id.trim().is_empty() {
            return Err("conversation_id must not be empty".into());
        }
        if text.trim().is_empty() && attachments.is_empty() {
            return Err("text must not be empty unless the message has an attachment".into());
        }
        if idempotency_key.trim().is_empty() {
            return Err("idempotency_key must not be empty".into());
        }
        let refused = |why: String| self.refused_before_attempt(idempotency_key, &why);
        self.check_unprompted(sense_id).map_err(refused)?;
        let transport = self.unprompted_transport(sense_id);
        // A send tried before keeps the address it was journaled with, so its key still matches.
        let kept = self
            .inner
            .store
            .get_side_effect_and_payload(idempotency_key);
        let (_, kept) = kept.map_err(|e| format!("could not read the saved send: {e}"))?;
        let saved_thread = kept
            .as_ref()
            .map(|sent| match &sent.payload["thread_id"] {
                Value::Null => Ok(None),
                Value::String(thread) => Ok(Some(thread.clone())),
                _ => Err("the saved send has an invalid thread".to_string()),
            })
            .transpose()?;
        let conversation_id = match &kept {
            Some(sent) if sent.payload["conversation_id"] == conversation_id => {
                conversation_id.into()
            }
            _ => self.address_now(&transport, conversation_id),
        };
        let link = self
            .link_for(sense_id)
            .map_err(|error| refused(error.to_string()))?;
        if !attachments.is_empty() && !link.capabilities.media_upload {
            return Err(refused(format!(
                "sense `{sense_id}` can't send attachments; send the text alone or use a sense that can"
            )));
        }
        for m in attachments {
            media::check_staged(&self.inner.config.media, m).map_err(|e| {
                refused(format!("attachment `{}` is not ready to send: {e}", m.name))
            })?;
        }
        let ck = conv_key(&transport, &conversation_id);
        let thread_id = attachments
            .is_empty()
            .then(|| {
                lock(&self.inner.direct_answers)
                    .iter()
                    .find(|send| send.chat == ck && send.key == idempotency_key)
                    .and_then(|send| send.thread_id.clone())
            })
            .flatten();
        let thread_id = if attachments.is_empty() {
            saved_thread.unwrap_or(thread_id)
        } else {
            thread_id
        };
        let mut params = OutboundParams {
            meta: SenseLink::blank_meta(),
            idempotency_key: idempotency_key.into(),
            transport,
            conversation_id,
            thread_id,
            in_reply_to: to.in_reply_to.map(str::to_string),
            kind: OutboundKind::Message,
            stream_id: None,
            text: text.into(),
            composed_ui: None,
            attachments: attachments
                .iter()
                .map(OutboundMedia::attachment_ref)
                .collect(),
            asked_by: to.asked_by.cloned(),
        };
        if attachments.is_empty() {
            if let Some(sent) = kept.as_ref() {
                let saved: OutboundParams =
                    serde_json::from_value(sent.payload.clone()).map_err(|error| {
                        format!("could not read the saved send's envelope: {error}")
                    })?;
                params.kind = saved.kind;
                params.stream_id = saved.stream_id;
            } else if let Some(stream_id) = self.matching_original_stream(&params)? {
                params.kind = OutboundKind::StreamFinal;
                params.stream_id = Some(stream_id);
            }
        }
        Ok((link, params))
    }

    /// The message id of the same text delivered to the same chat, answering the same message
    /// (or none) and passing on the same person's ask (or nobody's), within [`REPEAT_WINDOW_MS`]
    /// under another key, by any of the agent's turns or sends, and how long ago it went.
    pub fn sent_already(
        &self,
        sense_id: &str,
        conversation_id: &str,
        in_reply_to: Option<&str>,
        text: &str,
        idempotency_key: &str,
        asked_by: Option<&AskedBy>,
    ) -> Option<(String, u64)> {
        let transport = self.unprompted_transport(sense_id);
        self.sent_since(
            &self.now().saturating_sub(REPEAT_WINDOW_MS).to_string(),
            &transport,
            &self.address_now(&transport, conversation_id),
            in_reply_to,
            text,
            idempotency_key,
            asked_by,
        )
    }

    /// As [`Self::sent_already`], from the time the SQL expression `since` gives.
    #[allow(clippy::too_many_arguments)]
    fn sent_since(
        &self,
        since: &str,
        transport: &str,
        conversation_id: &str,
        in_reply_to: Option<&str>,
        text: &str,
        idempotency_key: &str,
        asked_by: Option<&AskedBy>,
    ) -> Option<(String, u64)> {
        let text = text.split(RAN_MARK).next().unwrap_or_default().trim();
        let answers = in_reply_to.unwrap_or_default();
        let who = |said: fn(&AskedBy) -> &Option<String>| {
            asked_by
                .and_then(|a| said(a).as_deref())
                .unwrap_or_default()
        };
        let (name, trust, chat) = (who(|a| &a.name), who(|a| &a.trust), who(|a| &a.chat));
        // Each of the agent's machines has its own reference for a person, so a name comes first.
        let asker = who(|a| &a.who);
        let given = [transport, conversation_id, answers, text, idempotency_key];
        if (given.iter().chain(&[name, trust, chat, asker])).any(|v| v.contains('\0')) {
            return None;
        }
        let now = self.now();
        let mut conversations = vec![sql_text(conversation_id)];
        if transport == "a2a" {
            // The same chat, from before the peer changed its key.
            let past = self.inner.friends.past_dids(conversation_id);
            conversations.extend(past.iter().map(|did| sql_text(did)));
        }
        let sql = format!(
            "SELECT json_extract(j.receipt, '$.external_message_id') AS message_id, \
             j.attempted_at_ms AS at FROM side_effect_journal j \
             JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key \
             WHERE j.action = {action} AND j.receipt IS NOT NULL \
             AND j.idempotency_key <> {key} AND j.attempted_at_ms >= {since} \
             AND json_extract(p.payload, '$.transport') = {transport} \
             AND json_extract(p.payload, '$.conversation_id') IN ({conversations}) \
             AND coalesce(json_extract(p.payload, '$.in_reply_to'), '') = {answers} \
             AND (json_type(p.payload, '$.asked_by') IS NOT NULL) = {asked} \
             AND coalesce(json_extract(p.payload, '$.asked_by.name'), '') = {name} \
             AND coalesce(json_extract(p.payload, '$.asked_by.trust'), '') = {trust} \
             AND coalesce(json_extract(p.payload, '$.asked_by.chat'), '') = {chat} \
             AND ({name} <> '' OR coalesce(json_extract(p.payload, '$.asked_by.who'), '') = {asker}) \
             AND (trim(json_extract(p.payload, '$.text'), ' ' || char(9, 10, 13)) = {text} \
             OR instr(json_extract(p.payload, '$.text'), {marked}) = 1) \
             ORDER BY j.attempted_at_ms DESC LIMIT 1",
            action = sql_text(method::OUTBOUND),
            key = sql_text(idempotency_key),
            transport = sql_text(transport),
            conversations = conversations.join(", "),
            answers = sql_text(answers),
            asked = u8::from(asked_by.is_some()),
            name = sql_text(name),
            trust = sql_text(trust),
            chat = sql_text(chat),
            asker = sql_text(asker),
            text = sql_text(text),
            marked = sql_text(&format!("{text}{RAN_MARK}")),
        );
        let found = self.inner.store.query_readonly(
            &sql,
            QueryOptions {
                max_rows: 1,
                max_bytes: DEFAULT_QUERY_MAX_BYTES,
            },
        );
        let row = found.ok()?.rows.into_iter().next()?;
        let at = row.get("at").and_then(Value::as_u64)?;
        let message_id = row
            .get("message_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        Some((message_id, now.saturating_sub(at)))
    }

    /// A tapback only reaches the turn's own chat, never one from tool input.
    /// Never retry an unconfirmed reaction: some transports toggle it on a second call.
    pub fn react_to_message(&self, to: &ReplyTo, name: &str, inbound: &str) -> Result<(), String> {
        let target = to
            .message_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .ok_or("no message id")?;
        self.check_unprompted(&to.sense)?;
        let link = self.link_for(&to.sense).map_err(|e| e.to_string())?;
        if !link.capabilities.reactions {
            return Err("this sense does not support reactions".into());
        }
        let key = format!("reaction:{inbound}");
        let p = ReactionParams {
            meta: SenseLink::blank_meta(),
            idempotency_key: key.clone(),
            transport: self.unprompted_transport(&to.sense),
            conversation_id: to.conversation_id.clone(),
            target_external_id: target.into(),
            name: name.into(),
        };
        let digest = digest_of(&json!(p));
        let store = &self.inner.store;
        let attempt = store
            .begin_side_effect(
                &SideEffectAttempt {
                    idempotency_key: &key,
                    action: method::REACTION,
                    digest: &digest,
                    supports_idempotency: false,
                    can_reconcile: false,
                },
                self.now(),
            )
            .map_err(|e| e.to_string())?;
        if let ouro_arc::AttemptOutcome::Existing(record) = attempt {
            return record
                .receipt
                .map(|_| ())
                .ok_or_else(|| "previous delivery unconfirmed".into());
        }
        self.recheck_unprompted(&to.sense, &key)?;
        match link.request(method::REACTION, &p, SEND_TIMEOUT) {
            Ok(receipt) => {
                self.tapped(&p.transport, &p.conversation_id, target);
                self.record_returned_receipt(&key, &receipt)
                    .map_err(|e| e.to_string())
            }
            Err(e) => {
                let _ = store.quarantine_side_effect(&key, self.now());
                Err(format!("delivery unconfirmed: {e}"))
            }
        }
    }

    fn refused_before_attempt(&self, key: &str, why: &str) -> String {
        match self.record_preflight_refusal(key, why) {
            Ok(reason) | Err(reason) => reason,
        }
    }

    /// Only a recorded refusal lets another copy say that nothing was sent.
    pub fn record_preflight_refusal(&self, key: &str, why: &str) -> Result<String, String> {
        let reason = failure_detail(&self.inner.config.redactor, why);
        match self
            .inner
            .store
            .record_failed_send(key, None, &reason, self.now())
        {
            Ok(true) => Ok(reason),
            Ok(false) => Err(reason),
            Err(error) => {
                self.alert("outbound_refusal_not_saved", key, &error.to_string());
                Err(format!("{reason}. Could not save the outcome: {error}"))
            }
        }
    }

    /// Refuses an outbound action while the host or the sense is paused.
    fn check_unprompted(&self, sense_id: &str) -> Result<(), String> {
        if self.inner.notices.is_paused().unwrap_or(false) {
            return Err("outbound messaging is paused".into());
        }
        if self
            .inner
            .store
            .flag(&sense_pause_flag(sense_id))
            .unwrap_or(false)
        {
            return Err(format!("sense `{sense_id}` is paused"));
        }
        Ok(())
    }

    /// [`Self::check_unprompted`] once more, after `key` was journaled and before it is sent: a
    /// daemon that froze during that write may have been paused meanwhile. The attempt is then
    /// taken back, since nothing went out.
    fn recheck_unprompted(&self, sense_id: &str, key: &str) -> Result<(), String> {
        self.check_unprompted(sense_id).inspect_err(|_| {
            if let Err(e) = self.inner.store.withdraw_side_effect(key, self.now()) {
                self.alert("held_send_not_withdrawn", key, &e.to_string());
                if sense_id == "a2a" {
                    self.send_failed(key);
                }
            }
        })
    }

    /// Whether replays through `sense_id` wait for a resume. Unreadable counts as paused:
    /// holding a reply is safe, sending one into a pause is not.
    pub(super) fn holds_replays(&self, sense_id: &str) -> bool {
        self.inner.notices.is_paused().unwrap_or(true)
            || self
                .inner
                .store
                .flag(&sense_pause_flag(sense_id))
                .unwrap_or(true)
    }

    /// Whether a pause holds the turn `key`, which nobody just asked for. A held turn waits with
    /// the booked replays, which a resume lets go.
    pub(super) fn held_by_pause(&self, key: &str, sense_id: &str) -> bool {
        let held = self.holds_replays(sense_id);
        if held {
            self.inner.replays.book(key, sense_id, self.now());
            self.start_replay_thread();
        }
        held
    }

    /// Where a message for `conversation_id` goes: a peer's chat is its DID, so one kept from
    /// before the peer changed its key (a reminder's target, an old session) leads to its chat now.
    fn address_now(&self, transport: &str, conversation_id: &str) -> String {
        (transport == "a2a")
            .then(|| self.inner.friends.current_did(conversation_id))
            .flatten()
            .unwrap_or_else(|| conversation_id.into())
    }

    /// The transport and the chat a message through `sense_id` for `conversation_id` goes to now.
    pub fn goes_to(&self, sense_id: &str, conversation_id: &str) -> (String, String) {
        let transport = self.unprompted_transport(sense_id);
        let chat = self.address_now(&transport, conversation_id);
        (transport, chat)
    }

    /// The transport a message the agent sends unprompted through `sense_id` goes out on: the
    /// first its binding names.
    fn unprompted_transport(&self, sense_id: &str) -> String {
        self.inner
            .config
            .binding(sense_id)
            .and_then(|b| b.transports.first().map(|t| t.transport.clone()))
            .unwrap_or_else(|| sense_id.to_string())
    }

    /// Journals `params` as attempted under its idempotency key, sends it through `link` and
    /// records the receipt, returning the sense's message id. A key already in the journal sends
    /// nothing: it answers with the first delivery's message id, or refuses when that delivery
    /// never confirmed.
    fn send_unprompted(
        &self,
        link: &SenseLink,
        params: &OutboundParams,
        peer: bool,
        sender: Option<PeerSender<'_>>,
        made_for: Option<MadeFor>,
    ) -> Result<PeerDelivery, String> {
        let sense_id = link.sense_id.as_str();
        let idempotency_key = params.idempotency_key.as_str();
        let conversation_id = params.conversation_id.as_str();
        let binding = self.inner.config.binding(sense_id);
        let supports_idempotency = binding.is_some_and(|b| b.idempotent_outbound);
        let remembers = supports_idempotency && binding.is_some_and(|b| b.remembers_sends);
        let mut payload = serde_json::to_value(params).map_err(|e| e.to_string())?;
        if params.transport == "a2a" {
            let kept = self
                .inner
                .store
                .get_side_effect_and_payload(idempotency_key)
                .map_err(|e| format!("could not read outbound journal: {e}"))?
                .1;
            let chat = match kept.as_ref() {
                Some(sent) => sent.payload["a2a_sender_chat"].as_str(),
                None => sender.as_ref().map(|sender| sender.session),
            };
            if let Some(chat) = chat {
                payload["a2a_sender_chat"] = json!(chat);
            }
        }
        let digest = digest_of(&payload);
        let store = &self.inner.store;
        if let Some(record) = store
            .get_side_effect(idempotency_key)
            .map_err(|e| format!("could not read the outbound journal: {e}"))?
            && record.digest == digest
            && let Some(receipt) = record.receipt
        {
            return Ok(PeerDelivery::Delivered {
                message_id: receipt_message_id(&receipt, idempotency_key),
                replayed: true,
            });
        }
        let imessage = sense_id == "imessage" && params.transport == "imessage";
        let mut delivery = None;
        // A reconnect must not start crash recovery while this caller can still settle the send.
        let _claim = if imessage {
            Some(
                self.claim_send(idempotency_key)
                    .ok_or_else(|| format!("iMessage send still in progress. {CHECK_IMESSAGE}"))?,
            )
        } else if sense_id == "a2a" {
            Some(
                self.claim_send(idempotency_key)
                    .ok_or("this peer send is in progress; do not resend")?,
            )
        } else {
            None
        };
        let _sending = self.sending(idempotency_key);
        let seen = self.note_sending(params, None);
        // Two fresh call IDs can race. Keep the check and journal entry together, never
        // the wait for a receipt: the other caller must see the in-flight attempt.
        let mut booking = lock(&self.inner.idle.0);
        if params.composed_ui.is_none() && params.attachments.is_empty() {
            let began = Instant::now();
            loop {
                if delivery.is_some() {
                    break;
                }
                let competing = match self.direct_answer_racing_completion(params)? {
                    Some(key) => Some((
                        key.clone(),
                        self.answer_status(&key)?.unwrap_or("reserved").to_string(),
                    )),
                    None => self.answer_from_another_session(params)?,
                };
                match competing {
                    Some((sent, status)) if status == "reserved" || status == "attempted" => {
                        self.emit(
                            "answer_waiting_beside",
                            Level::Info,
                            &[("key", json!(idempotency_key)), ("send", json!(sent))],
                        );
                        let left = SEND_TIMEOUT.checked_sub(began.elapsed()).ok_or_else(|| {
                            format!(
                                "Identical reply `{sent}` is still unconfirmed; not sent again."
                            )
                        })?;
                        let (next, waited) = self
                            .inner
                            .idle
                            .1
                            .wait_timeout(booking, left)
                            .unwrap_or_else(|e| e.into_inner());
                        booking = next;
                        if waited.timed_out() {
                            return Err(format!(
                                "Identical reply `{sent}` is still unconfirmed; not sent again."
                            ));
                        }
                    }
                    Some((sent, status)) if status == "receipt" => {
                        delivery = Some(self.known_delivery(&sent)?);
                        break;
                    }
                    Some((sent, status)) => {
                        return Err(format!(
                            "An identical reply is already being sent under `{sent}` ({status}); not sent again."
                        ));
                    }
                    None => break,
                }
            }
        }
        if delivery.is_none()
            && imessage
            && idempotency_key.starts_with(OWN_SEND)
            && !lock(&self.inner.direct_answers).iter().any(|send| {
                send.chat == conv_key(&params.transport, conversation_id)
                    && send.key == idempotency_key
            })
            && let Some(why) = self.imessage_repeat(
                conversation_id,
                params.in_reply_to.as_deref(),
                &params.text,
                &payload["attachments"],
                Some(idempotency_key),
            )?
        {
            return Err(why);
        }
        if imessage
            && idempotency_key.starts_with(OWN_SEND)
            && store
                .sent_by_another_try(
                    idempotency_key,
                    conversation_id,
                    &params.text,
                    &payload["attachments"],
                )
                .map_err(|e| e.to_string())?
        {
            return Err("Not sent again: your earlier try at this message already sent these words. If they only promised an answer, that answer is still owed: send it.".into());
        }
        let outcome = store
            .begin_side_effect_with_payload(
                &SideEffectAttempt {
                    idempotency_key,
                    action: method::OUTBOUND,
                    digest: &digest,
                    // A proactive peer send is never replayable just because the sense
                    // deduplicates. Only the peer's refusal can authorize another attempt.
                    supports_idempotency: supports_idempotency && !peer,
                    can_reconcile: peer,
                },
                &payload,
                None,
                self.now(),
            )
            .map_err(|e| format!("failed to journal outbound side effect: {e}"))?;
        drop(booking);
        if matches!(outcome, SideEffectWithPayloadOutcome::Started { .. }) {
            // Again, for a message that came in since.
            self.note_sending(params, Some(&seen));
        }
        let attempt = match outcome {
            SideEffectWithPayloadOutcome::Existing { record, .. } => {
                if let Some(receipt) = record.receipt {
                    return Ok(PeerDelivery::Delivered {
                        message_id: receipt_message_id(&receipt, idempotency_key),
                        replayed: true,
                    });
                }
                if peer
                    && record.is_peer_send()
                    && record.status == SideEffectStatus::Attempted
                    && let Some(wait) = store.peer_wait(&digest).map_err(|e| e.to_string())?
                    && wait.attempt == record.attempts
                    && wait.key == idempotency_key
                    && wait.machine == store.machine()
                    && wait.until_ms > self.now()
                {
                    return Ok(PeerDelivery::Retrying {
                        until_ms: wait.until_ms,
                    });
                }
                if record.status == SideEffectStatus::Cleared && sense_id == "voice" {
                    return Err(RpcError::call_ended().message);
                }
                if imessage {
                    if record.status == SideEffectStatus::Cleared {
                        return Err("iMessage refused this send; nothing was sent.".into());
                    }
                    if record.status == SideEffectStatus::Unknown
                        && record.digest == digest
                        && self.now().saturating_sub(record.attempted_at_ms) <= REPEAT_WINDOW_MS
                    {
                        match link.imessage_receipt(params, SEND_TIMEOUT) {
                            Ok(v) => {
                                let v = fresh_receipt(v);
                                self.record_returned_receipt_for(&record, &v)
                                    .map_err(|e| e.to_string())?;
                                return Ok(PeerDelivery::Delivered {
                                    message_id: receipt_message_id(&v, idempotency_key),
                                    replayed: true,
                                });
                            }
                            Err(e) if e.refused_whole() => {
                                store
                                    .refuse_unconfirmed(idempotency_key, self.now())
                                    .map_err(|e| e.to_string())?;
                                return Err(format!(
                                    "iMessage refused this send; nothing was sent: {e}"
                                ));
                            }
                            Err(_) => {}
                        }
                    }
                    return Err(format!("iMessage delivery unconfirmed. {CHECK_IMESSAGE}"));
                }
                if record.status == SideEffectStatus::Cleared
                    && store
                        .flag(&format!("refused:{idempotency_key}"))
                        .map_err(|e| e.to_string())?
                {
                    return Err(format!(
                        "sense `{sense_id}` failed to deliver: this send was refused; nothing was sent."
                    ));
                }
                return Err(format!(
                    "sense `{sense_id}` delivery unconfirmed: this send was already attempted \
                     without a receipt. It may already have arrived. Do not resend before \
                     checking the chat or with the recipient."
                ));
            }
            SideEffectWithPayloadOutcome::PayloadConflict { .. } => {
                return Err(format!(
                    "outbound `{idempotency_key}` conflicts with an existing stored payload; refusing duplicate send"
                ));
            }
            SideEffectWithPayloadOutcome::Started { attempt, .. } => attempt,
        };
        let turn = sender.as_ref().and_then(|s| s.turn);
        if let Some(turn) = turn {
            let covered = self
                .on_turn(turn, |reader| {
                    if reader.sense_id != "a2a" || reader.conversation_id != params.conversation_id
                    {
                        return Vec::new();
                    }
                    let read = reader.read().filter(|job| !job.is_handed());
                    read.map(|job| job.key.clone()).collect()
                })
                .unwrap_or_default();
            // The binding only stops a second answer. Without it the message still goes.
            if let Err(e) = store.bind_peer_send(turn, idempotency_key, &covered) {
                self.alert("peer_send_unbound", idempotency_key, &e.to_string());
            }
        }
        if let Some(delivery) = delivery {
            return self
                .save_known_delivery(idempotency_key, delivery)
                .map(|message_id| PeerDelivery::Delivered {
                    message_id,
                    replayed: true,
                });
        }
        self.inner.runner.sending(sense_id);
        if sense_id == "a2a" {
            // Only a count, to pace retries by. The message goes either way.
            let _ = self.peer_dispatch(false);
        }
        // After the last write before it goes: a pause may have come during any of them.
        self.recheck_unprompted(sense_id, idempotency_key)
            .map_err(|why| self.refused_before_attempt(idempotency_key, &why))?;
        self.emit(
            "outbound_attempted",
            Level::Info,
            &[
                ("sense_id", json!(sense_id)),
                ("conversation_id", json!(conversation_id)),
                ("key", json!(idempotency_key)),
                ("attachments", json!(params.attachments.len())),
            ],
        );
        self.catch_up_pause(link);
        let patience = receipt_timeout(&params.transport, &params.attachments);
        let send = |link: &SenseLink| {
            if imessage {
                link.send_imessage(params, patience)
            } else {
                link.request(method::OUTBOUND, params, patience)
            }
        };
        let mut result = send(link);
        // Nothing was posted, and the words are lost if they are given up now (#5363).
        for &wait_ms in &self.inner.config.outbound_retry_ms {
            let Err(error) = &result else { break };
            if !(imessage && supports_idempotency && error.target_not_looked_up()) {
                break;
            }
            self.emit(
                "outbound_retry",
                Level::Warn,
                &[
                    ("key", json!(idempotency_key)),
                    ("error", json!(error.to_string())),
                    ("wait_ms", json!(wait_ms)),
                ],
            );
            std::thread::sleep(Duration::from_millis(wait_ms));
            if self.inner.closed.load(Ordering::SeqCst) || self.check_unprompted(sense_id).is_err()
            {
                break;
            }
            // The sense may have reconnected during the wait, or still be on its way back.
            let Ok(link) = self.link_for(sense_id) else {
                continue;
            };
            result = send(&link);
        }
        match result {
            Ok(v) => {
                let v = fresh_receipt(v);
                if params.kind == OutboundKind::StreamFinal
                    && v["external_message_id"]
                        .as_str()
                        .is_none_or(|id| id.trim().is_empty())
                {
                    let detail = "The sense did not confirm the completed stream; check the original message before retrying.";
                    store
                        .unconfirmed_send(idempotency_key, detail, false, self.now())
                        .map_err(|error| format!("{detail} Could not save the outcome: {error}"))?;
                    return Err(detail.into());
                }
                if let Err(error) = self.record_returned_receipt(idempotency_key, &v) {
                    self.alert(
                        "outbound_receipt_not_saved",
                        idempotency_key,
                        &error.to_string(),
                    );
                    self.inner.replays.request_sweep();
                    self.start_replay_thread();
                }
                let msg_id = receipt_message_id(&v, idempotency_key);
                let submission = A2aSubmission::from_receipt(&msg_id)
                    .filter(|_| params.transport == "a2a")
                    .map(|(submission, _)| submission);
                self.emit(
                    if submission.is_some() {
                        "outbound_submitted"
                    } else {
                        "outbound_delivered"
                    },
                    Level::Info,
                    &[
                        ("sense_id", json!(sense_id)),
                        ("conversation_id", json!(conversation_id)),
                        ("key", json!(idempotency_key)),
                        ("message_id", json!(msg_id)),
                    ],
                );
                let ck = conv_key(&params.transport, conversation_id);
                self.on_conv(&ck, |conv| conv.already_went(params, submission));
                Ok(PeerDelivery::Delivered {
                    message_id: msg_id,
                    replayed: false,
                })
            }
            Err(LinkError::Rejected(e)) if peer && e.is_whole_peer_busy() => {
                let until = self
                    .now()
                    .saturating_add(self.inner.config.outbound_resend_window_ms);
                self.defer_peer(
                    params,
                    digest,
                    attempt,
                    until,
                    sender.as_ref().map(|s| s.session.to_owned()),
                    false,
                    made_for,
                )
                .inspect_err(|_| self.send_failed(idempotency_key))
            }
            Err(e) => {
                if self.settle_ended_call(link, idempotency_key, None, &e, false) {
                    return Err(format!("sense `{sense_id}` failed to deliver: {e}"));
                }
                // Still open, so the reconnect asks the sense under the same key, which sends
                // only what isn't there yet, and the agent is told how it ended. A hand-off's
                // sender wakes the agent about it instead.
                if !imessage
                    && remembers
                    && !self.handing_off(sense_id, params)
                    && matches!(e, LinkError::Disconnected)
                    && idempotency_key.starts_with(OWN_SEND)
                {
                    self.emit(
                        "outbound_uncertain",
                        Level::Warn,
                        &[
                            ("sense_id", json!(sense_id)),
                            ("key", json!(idempotency_key)),
                            ("error", json!(e.to_string())),
                        ],
                    );
                    self.inner.replays.request_sweep();
                    self.start_replay_thread();
                    return Err(format!(
                        "Delivery unconfirmed: the connection to `{sense_id}` dropped, so part or all of the message may have arrived. When it is back, Ouro sends what didn't arrive and leaves a note in that chat on how it ended. Don't send it again."
                    ));
                }
                let why = match &e {
                    LinkError::Rejected(r) => r.message.clone(),
                    _ => e.to_string(),
                };
                let detail = failure_detail(&self.inner.config.redactor, &why);
                // A hand-off that is still open tries it again, so this attempt is only cleared.
                // Anyone else hears below that it was refused for good.
                if e.may_go_later()
                    && self.hand_off_is_open(sense_id, params)
                    && matches!(
                        store.clear_attempt(idempotency_key, attempt, self.now()),
                        Ok(true)
                    )
                {
                    self.emit(
                        "outbound_refused",
                        Level::Warn,
                        &[
                            ("sense_id", json!(sense_id)),
                            ("key", json!(idempotency_key)),
                            ("error", json!(detail)),
                        ],
                    );
                    return Err(format!(
                        "nothing was sent through sense `{sense_id}`: {detail}"
                    ));
                }
                if attempt == 1
                    && (e == LinkError::BeforeWrite
                        || (imessage && e.refused_whole())
                        || (!imessage && !e.delivery_unconfirmed()))
                {
                    match store.record_failed_send(idempotency_key, Some(attempt), &detail, self.now()) {
                        Ok(true) => {
                            return Err(if imessage || e == LinkError::BeforeWrite {
                                format!("sense `{sense_id}` refused this send; nothing was sent: {detail}")
                            } else {
                                format!("sense `{sense_id}` failed to deliver: this send was refused; nothing was sent: {detail}")
                            });
                        }
                        Ok(false) => return Err("Another attempt may have sent this message. Check the chat before sending again.".into()),
                        Err(error) => {
                            self.send_failed(idempotency_key);
                            self.alert("outbound_refusal_not_saved", idempotency_key, &error.to_string());
                            return Err(format!("Could not save the refusal: {error}. Check the chat before sending again."));
                        }
                    }
                }
                // An error after dispatch may have left some or all of the message in the chat.
                if imessage {
                    let partial = e.partial().is_some();
                    let warning = if partial {
                        ""
                    } else {
                        " It may already have arrived."
                    };
                    let message = format!(
                        "iMessage delivery unconfirmed: {}.{warning} Do not resend. Check this chat with peek_session.",
                        detail.trim_end_matches('.')
                    );
                    self.emit(
                        "outbound_uncertain",
                        Level::Warn,
                        &[
                            ("sense_id", json!(sense_id)),
                            ("key", json!(idempotency_key)),
                            ("error", json!(detail)),
                        ],
                    );
                    if let Err(error) =
                        store.unconfirmed_send(idempotency_key, &detail, partial, self.now())
                    {
                        self.alert(
                            "outbound_uncertainty_not_saved",
                            idempotency_key,
                            &error.to_string(),
                        );
                        return Err(format!("{message} Could not save the outcome: {error}"));
                    }
                    return Err(message);
                }
                self.emit(
                    "outbound_uncertain",
                    Level::Warn,
                    &[
                        ("sense_id", json!(sense_id)),
                        ("key", json!(idempotency_key)),
                        ("error", json!(detail)),
                    ],
                );
                let check = if params.transport == "a2a" {
                    "Check this chat with peek_session; if still unconfirmed, check with the peer."
                } else {
                    "Check the chat or with the recipient."
                };
                let message = format!(
                    "sense `{sense_id}` delivery unconfirmed: {detail}. It may already have \
                     arrived. Do not resend before checking. {check}"
                );
                if let Err(error) = store.unconfirmed_send(
                    idempotency_key,
                    &detail,
                    e.partial().is_some(),
                    self.now(),
                ) {
                    self.alert(
                        "outbound_uncertainty_not_saved",
                        idempotency_key,
                        &error.to_string(),
                    );
                    self.send_failed(idempotency_key);
                    return Err(format!("{message} Could not save the outcome: {error}"));
                }
                Err(message)
            }
        }
    }

    fn imessage_repeat(
        &self,
        chat: &str,
        reply_to: Option<&str>,
        text: &str,
        attachments: &Value,
        sending: Option<&str>,
    ) -> Result<Option<String>, String> {
        let previous = self
            .inner
            .store
            .imessage_repeat(
                chat,
                reply_to,
                text,
                attachments,
                sending,
                self.now().saturating_sub(REPEAT_WINDOW_MS),
            )
            .map_err(|e| e.to_string())?;
        Ok(previous.map(|record| {
            if let Some(receipt) = record.receipt
                && let Some(id) = receipt["external_message_id"].as_str()
            {
                format!("Already accepted as iMessage {id}. Not sent again.")
            } else if record.status == SideEffectStatus::Attempted {
                format!("An identical iMessage is still in progress. {CHECK_IMESSAGE}")
            } else {
                format!("An identical iMessage is still unconfirmed. {CHECK_IMESSAGE}")
            }
        }))
    }

    /// Completes the pre-journal reservation, also when delivery failed before journaling.
    pub fn reserve_turn_answer(
        &self,
        sense: &str,
        conversation_id: &str,
        handed: &Handed<'_>,
        cancel: &CancelToken,
    ) -> Result<(), String> {
        if let Some(mut send) = self.turn_answer(sense, conversation_id, handed, cancel)? {
            send.tool = true;
            let mut answers = lock(&self.inner.direct_answers);
            if !answers
                .iter()
                .any(|answer| answer.chat == send.chat && answer.key == send.key)
            {
                answers.push(send);
            }
        }
        Ok(())
    }

    fn turn_answer(
        &self,
        sense: &str,
        conversation_id: &str,
        handed: &Handed<'_>,
        cancel: &CancelToken,
    ) -> Result<Option<DirectAnswer>, String> {
        let turn = self.mailbox_turn(cancel);
        let transport = self.unprompted_transport(sense);
        let ck = conv_key(&transport, &self.address_now(&transport, conversation_id));
        let jobs = self
            .on_conv(&ck, |conv| {
                if Some(&conv.turn.key) != turn.as_ref() {
                    return None;
                }
                let opening = conv.turn.opening.clone();
                Some((
                    conv.turn.key.clone(),
                    std::iter::once(opening)
                        .chain(
                            conv.turn
                                .read()
                                .filter(|job| !job.is_handed())
                                .map(|job| job.clone()),
                        )
                        .collect::<Vec<_>>(),
                ))
            })
            .flatten();
        let Some((turn, jobs)) = jobs else {
            return Ok(None);
        };
        let keys = jobs.iter().map(|job| job.key.clone()).collect::<Vec<_>>();
        let latest = self.newest_question(&keys)?;
        let question = jobs.iter().rev().find(|job| match handed.in_reply_to {
            Some(id) => matches_reply(job, id),
            None => side::question(ouro_arc::answers(&job.key)) == latest,
        });
        if let Some(fallback) = jobs.first() {
            let mut send =
                DirectAnswer::new(&ck, &turn, question.unwrap_or(fallback), handed, false);
            if question.is_none() {
                send.question = None;
                send.message_id = handed.in_reply_to.unwrap_or_default().to_string();
                send.thread_id = None;
            }
            return Ok(Some(send));
        }
        Ok(None)
    }

    pub fn has_turn_answer(&self, sense: &str, conversation_id: &str, text: &str) -> bool {
        let transport = self.unprompted_transport(sense);
        let ck = conv_key(&transport, &self.address_now(&transport, conversation_id));
        lock(&self.inner.direct_answers)
            .iter()
            .any(|send| send.owns_answer() && send.chat == ck && send.text.trim() == text.trim())
    }

    pub fn finish_direct_answer(&self, sense: &str, conversation_id: &str, key: &str) {
        let transport = self.unprompted_transport(sense);
        let ck = conv_key(&transport, &self.address_now(&transport, conversation_id));
        if !lock(&self.inner.direct_answers)
            .iter()
            .any(|send| send.chat == ck && send.key == key)
        {
            return;
        }
        match self.inner.store.get_side_effect(key) {
            Ok(None) => {
                lock(&self.inner.direct_answers).retain(|send| send.chat != ck || send.key != key);
            }
            Ok(Some(_)) => {
                for send in lock(&self.inner.direct_answers)
                    .iter_mut()
                    .filter(|send| send.chat == ck && send.key == key)
                {
                    send.finished = true;
                }
            }
            Err(error) => self.alert("outbound_repeat_check_failed", key, &error.to_string()),
        }
        self.forget_finished_direct_answers();
        let _booking = lock(&self.inner.idle.0);
        self.inner.idle.1.notify_all();
    }

    fn forget_finished_direct_answers(&self) {
        let convs = lock(&self.inner.convs);
        let mut answers = lock(&self.inner.direct_answers);
        let pending: HashSet<_> = answers
            .iter()
            .filter(|send| send.direct && !send.finished)
            .map(|send| send.chat.clone())
            .collect();
        answers
            .retain(|send| !send.finished || pending.contains(&send.chat) || convs.has(&send.chat));
    }

    /// Whether nobody could say that the send `key` arrived.
    fn arrival_unknown(&self, key: &str) -> Result<bool, String> {
        let sent = (self.inner.store.get_side_effect(key))
            .map_err(|e| format!("could not read the outbound journal: {e}"))?;
        Ok(sent.and_then(|sent| sent.receipt).is_some_and(|receipt| {
            receipt["delivered_at"].as_u64() == Some(ouro_sense_sdk::DELIVERY_UNCONFIRMED)
        }))
    }

    fn settle_if_arrived(&self, question: &str, key: &str) -> Result<(), String> {
        if self.arrival_unknown(key)? {
            return Ok(());
        }
        (self.inner.store.settle_owed(question, self.now()))
            .map_err(|error| format!("could not settle the question a sent text answered: {error}"))
    }

    /// When the chat's thread last got something that is known to have arrived.
    fn reached_chat(
        &self,
        transport: &str,
        conversation_id: &str,
        thread_id: Option<&str>,
        since: u64,
    ) -> Result<Option<u64>, String> {
        let sql = format!(
            "SELECT max(coalesce(json_extract(j.receipt, '$._ouro_delivered_at_ms'), j.resolved_at_ms)) AS heard FROM side_effect_journal j \
             JOIN side_effect_payloads p USING (idempotency_key) \
             WHERE j.receipt IS NOT NULL \
             AND json_extract(j.receipt, '$.delivered_at') IS NOT {unconfirmed} \
             AND coalesce(json_extract(j.receipt, '$._ouro_delivered_at_ms'), j.resolved_at_ms) >= {since} \
             AND json_extract(p.payload, '$.transport') = {transport} \
             AND json_extract(p.payload, '$.conversation_id') = {chat} \
             AND json_extract(p.payload, '$.thread_id') IS {thread}",
            unconfirmed = ouro_sense_sdk::DELIVERY_UNCONFIRMED,
            transport = sql_text(transport),
            chat = sql_text(conversation_id),
            thread = thread_id.map(sql_text).unwrap_or_else(|| "NULL".into()),
        );
        let read = self
            .inner
            .store
            .query_readonly(
                &sql,
                QueryOptions {
                    max_rows: 1,
                    max_bytes: DEFAULT_QUERY_MAX_BYTES,
                },
            )
            .map_err(|e| format!("could not read the chat's delivery journal: {e}"))?;
        let heard = read
            .rows
            .first()
            .and_then(|row| row.get("heard"))
            .ok_or_else(|| "could not read the chat's delivery result".to_string())?;
        if heard.is_null() {
            Ok(None)
        } else {
            heard
                .as_u64()
                .map(Some)
                .ok_or_else(|| "could not read the chat's delivery timestamp".to_string())
        }
    }

    fn direct_answer_racing_completion(
        &self,
        params: &OutboundParams,
    ) -> Result<Option<String>, String> {
        let ck = conv_key(&params.transport, &params.conversation_id);
        let target = lock(&self.inner.direct_answers)
            .iter()
            .find(|send| send.chat == ck && send.key == params.idempotency_key)
            .cloned();
        let Some(target) = target else {
            return Ok(None);
        };
        if !target.direct {
            return Ok(None);
        }
        let answers = lock(&self.inner.direct_answers);
        let place = answers
            .iter()
            .position(|send| send.chat == ck && send.key == params.idempotency_key);
        let others = answers
            .iter()
            .enumerate()
            .filter(|(at, send)| {
                place.is_some_and(|place| *at < place)
                    && send.chat == target.chat
                    && send.question == target.question
                    && send.thread_id == target.thread_id
                    && send.text.trim() == target.text.trim()
                    && (send.in_reply_to == target.in_reply_to
                        || (send.in_reply_to.is_none()
                            && target.in_reply_to.as_deref() == Some(&target.message_id))
                        || (target.in_reply_to.is_none()
                            && send.in_reply_to.as_deref() == Some(&target.message_id)))
            })
            .map(|(_, send)| send.key.clone())
            .collect::<Vec<_>>();
        drop(answers);
        for key in others {
            if self.completion_answers(&target, &key)? && self.answer_status(&key)?.is_some() {
                return Ok(Some(key));
            }
        }
        let sql = format!(
            "SELECT j.idempotency_key AS key, json_extract(p.payload, '$.text') AS text FROM side_effect_journal j \
             JOIN side_effect_payloads p USING (idempotency_key) \
             WHERE (instr(j.idempotency_key, {prefix}) = 1 OR instr(j.idempotency_key, {own}) = 1) \
             AND p.payload_kind = 'non_approval' \
             AND j.status IN ('attempted', 'unknown', 'receipt') \
             AND json_extract(p.payload, '$.transport') = {transport} \
             AND json_extract(p.payload, '$.conversation_id') = {chat} \
             AND json_extract(p.payload, '$.thread_id') IS {thread} \
             AND (json_extract(p.payload, '$.in_reply_to') IS {reply} \
                  OR (json_extract(p.payload, '$.in_reply_to') IS NULL AND {reply} = {message}) \
                  OR ({reply} IS NULL AND json_extract(p.payload, '$.in_reply_to') = {message})) \
             AND json_extract(p.payload, '$.composed_ui') IS NULL \
             AND coalesce(json_extract(p.payload, '$.attachments'), '[]') = '[]' \
             ORDER BY j.attempted_at_ms DESC",
            prefix = sql_text(&format!("out:{}:", target.turn)),
            own = sql_text(&format!(
                "out:{}:",
                target.question.as_deref().unwrap_or(&target.turn)
            )),
            transport = sql_text(&params.transport),
            chat = sql_text(&params.conversation_id),
            thread = params
                .thread_id
                .as_deref()
                .map(sql_text)
                .unwrap_or_else(|| "NULL".into()),
            reply = params
                .in_reply_to
                .as_deref()
                .map(sql_text)
                .unwrap_or_else(|| "NULL".into()),
            message = sql_text(&target.message_id),
        );
        let read = self
            .inner
            .store
            .query_readonly(
                &sql,
                QueryOptions {
                    max_rows: DEFAULT_QUERY_MAX_ROWS,
                    max_bytes: DEFAULT_QUERY_MAX_BYTES,
                },
            )
            .map_err(|e| format!("could not check the chat's completing answer: {e}"))?;
        if read.truncated {
            return Err("the completing answer check was truncated; not sent again".to_string());
        }
        for row in read.rows {
            if row["text"].as_str().map(str::trim) != Some(params.text.trim()) {
                continue;
            }
            let key = row["key"]
                .as_str()
                .ok_or("the completing answer has no key")?;
            if self.completion_answers(&target, key)? {
                return Ok(Some(key.to_string()));
            }
        }
        Ok(None)
    }

    fn answer_status(&self, key: &str) -> Result<Option<&'static str>, String> {
        let record = self
            .inner
            .store
            .get_side_effect(key)
            .map_err(|e| format!("could not check another session's answer: {e}"))?;
        Ok(match record.map(|record| record.status) {
            None => Some("reserved"),
            Some(SideEffectStatus::Attempted) => Some("attempted"),
            Some(SideEffectStatus::Unknown) => Some("unknown"),
            Some(SideEffectStatus::Receipt) => Some("receipt"),
            _ => None,
        })
    }

    fn completion_answers(&self, send: &DirectAnswer, key: &str) -> Result<bool, String> {
        let Some(question) = send.question.as_deref() else {
            return Ok(lock(&self.inner.direct_answers).iter().any(|other| {
                other.chat == send.chat
                    && other.key == key
                    && other.question.is_none()
                    && other.message_id == send.message_id
                    && other.in_reply_to == send.in_reply_to
            }));
        };
        if let Some(other) = lock(&self.inner.direct_answers)
            .iter()
            .find(|other| other.chat == send.chat && other.key == key)
            .cloned()
        {
            return Ok(send.question == other.question);
        }
        let Some((turn, answered)) = answered_by(key) else {
            return Ok(false);
        };
        // A question the turn didn't get to opens the next one.
        if turn != send.turn && turn != question && side::question(turn) == turn {
            return Ok(false);
        }
        let mut questions = self
            .on_conv(&send.chat, |conv| {
                (conv.turn.key == turn).then(|| {
                    let mut keys = vec![conv.turn.opening.key.clone()];
                    keys.extend(
                        conv.turn
                            .read()
                            .filter(|job| !job.is_handed())
                            .map(|job| job.key.clone()),
                    );
                    keys
                })
            })
            .flatten()
            .unwrap_or_default();
        if questions.is_empty() {
            questions = self
                .inner
                .store
                .joined_to(turn)
                .map_err(|e| format!("could not check the original turn's questions: {e}"))?;
            questions.push(answered.to_string());
        }
        Ok(self.newest_question(&questions)? == question)
    }

    fn newest_question(&self, questions: &[String]) -> Result<String, String> {
        let keys = questions
            .iter()
            .map(|key| sql_text(side::question(ouro_arc::answers(key))))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT idempotency_key AS key FROM inbound_journal \
            WHERE idempotency_key IN ({keys}) ORDER BY seq DESC LIMIT 1"
        );
        let read = self
            .inner
            .store
            .query_readonly(
                &sql,
                QueryOptions {
                    max_rows: 1,
                    max_bytes: DEFAULT_QUERY_MAX_BYTES,
                },
            )
            .map_err(|e| format!("could not check actual question order: {e}"))?;
        let row = read
            .rows
            .first()
            .ok_or("the completing turn's question is missing")?;
        let question = row["key"]
            .as_str()
            .ok_or("the completing question has no key")?;
        Ok(question.to_string())
    }

    fn stream_answer(&self, job: &Job, text: Option<&str>, prefix: bool) -> Option<String> {
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        let answers = lock(&self.inner.direct_answers)
            .iter()
            .filter(|send| send.chat == ck && send.owns_answer())
            .cloned()
            .collect::<Vec<_>>();
        let key = answer_key(&job.key, 1);
        for send in answers {
            if text.is_some_and(|text| {
                if prefix {
                    !send.text.trim().starts_with(text.trim())
                } else {
                    text.trim() != send.text.trim()
                }
            }) {
                continue;
            }
            let holds = self.completion_answers(&send, &key).and_then(|matches| {
                if matches {
                    self.answer_status(&send.key).map(|status| status.is_some())
                } else {
                    Ok(false)
                }
            });
            match holds {
                Ok(true) => return Some(send.key),
                Ok(false) => {}
                Err(error) => {
                    self.alert("outbound_repeat_check_failed", &job.key, &error);
                    return Some(send.key);
                }
            }
        }
        None
    }

    fn wait_stream_answer(&self, job: &Job, text: &str) -> Result<Option<String>, String> {
        let began = Instant::now();
        let mut booking = lock(&self.inner.idle.0);
        loop {
            let Some(key) = self.stream_answer(job, Some(text), false) else {
                return Ok(None);
            };
            match self.answer_status(&key)? {
                Some("reserved" | "attempted") => {
                    self.emit(
                        "answer_waiting_beside",
                        Level::Info,
                        &[("key", json!(job.key)), ("send", json!(key))],
                    );
                    let left = SEND_TIMEOUT
                        .checked_sub(began.elapsed())
                        .ok_or("the streamed answer is still unconfirmed")?;
                    let (next, waited) = self
                        .inner
                        .idle
                        .1
                        .wait_timeout(booking, left)
                        .unwrap_or_else(|e| e.into_inner());
                    booking = next;
                    if waited.timed_out() {
                        return Err("the streamed answer is still unconfirmed".into());
                    }
                }
                Some(_) => return Ok(Some(key)),
                None => return Ok(None),
            }
        }
    }

    /// Only sends reserved by this running chat can settle its current answer.
    fn answer_from_another_session(
        &self,
        params: &OutboundParams,
    ) -> Result<Option<(String, String)>, String> {
        if answered_by(&params.idempotency_key).is_none()
            && !lock(&self.inner.direct_answers)
                .iter()
                .any(|send| !send.direct && send.key == params.idempotency_key)
        {
            return Ok(None);
        }
        let ck = conv_key(&params.transport, &params.conversation_id);
        let answers = lock(&self.inner.direct_answers);
        let place = answers
            .iter()
            .position(|send| send.chat == ck && send.key == params.idempotency_key);
        let sends = answers
            .iter()
            .enumerate()
            .filter(|(at, send)| {
                place.is_none_or(|place| *at < place)
                    && send.owns_answer()
                    && send.chat == ck
                    && send.key != params.idempotency_key
                    && send.thread_id == params.thread_id
                    && send.text.trim() == params.text.trim()
                    && (send.in_reply_to == params.in_reply_to
                        || (params.in_reply_to.is_none()
                            && send.in_reply_to.as_deref() == Some(&send.message_id))
                        || (send.in_reply_to.is_none()
                            && params.in_reply_to.as_deref() == Some(&send.message_id)))
            })
            .map(|(_, send)| send.clone())
            .collect::<Vec<_>>();
        drop(answers);
        for send in sends {
            if !self.completion_answers(&send, &params.idempotency_key)? {
                continue;
            }
            let key = send.key;
            let Some(status) = self.answer_status(&key)? else {
                continue;
            };
            return Ok(Some((key, status.to_string())));
        }
        Ok(None)
    }

    /// Why `text` may not be handed to the turn running in this iMessage chat: the same words,
    /// answering the same message, may already have arrived.
    pub fn unsettled_repeat(
        &self,
        conversation_id: &str,
        in_reply_to: Option<&str>,
        text: &str,
    ) -> Result<Option<String>, String> {
        self.imessage_repeat(conversation_id, in_reply_to, text, &json!([]), None)
    }

    /// Keep existing iMessage receipt callers compatible with the generalized checker.
    pub fn check_imessage_sends(&self, session: &str) -> ouro_arc::Result<Vec<Moment>> {
        self.check_sends(session)
    }

    /// Recheck just this chat's uncertain sends. Never use crash recovery here:
    /// that can finish a partially posted message after the caller was told to stop.
    pub fn check_sends(&self, session: &str) -> ouro_arc::Result<Vec<Moment>> {
        let Some((sense, chat)) = session
            .split_once(':')
            .filter(|(sense, _)| matches!(*sense, "imessage" | "a2a"))
        else {
            return Ok(Vec::new());
        };
        let imessage = sense == "imessage";
        let store = &self.inner.store;
        let sends = store.checked_sends(session)?;
        let Ok(link) = self.link_for(sense) else {
            return Ok(sends);
        };
        let started = Instant::now();
        let at = self.now();
        let first = lock(&self.inner.next_check)
            .remove(session)
            .and_then(|key| sends.iter().position(|send| send.key == key))
            .unwrap_or_default();
        let mut changed = false;
        for send in sends[first..].iter().chain(&sends[..first]) {
            // Keep the warning, not the wait, past the duplicate guard's window.
            if send.kind != MomentKind::Unconfirmed
                || self.now().saturating_sub(send.at_ms) > REPEAT_WINDOW_MS
            {
                continue;
            }
            let key = &send.key;
            let Some(_claim) = self.claim_send(key) else {
                continue;
            };
            let (Some(record), Some(stored)) = store.get_side_effect_and_payload(key)? else {
                continue;
            };
            if record.status != SideEffectStatus::Unknown {
                changed = true;
                continue;
            }
            if record.action != method::OUTBOUND
                || !Self::retry_matches(&record, &stored, &record.digest)
                || !matches!(stored.kind, SideEffectPayloadKind::NonApproval)
            {
                self.alert(
                    "outbound_digest_mismatch",
                    key,
                    "cannot verify the original send",
                );
                continue;
            }
            let params: OutboundParams = serde_json::from_value(stored.payload)?;
            let destination = if imessage {
                params.conversation_id.clone()
            } else {
                match &params.thread_id {
                    Some(thread) => format!("{}#{thread}", params.conversation_id),
                    None => params.conversation_id.clone(),
                }
            };
            if params.idempotency_key != *key || params.transport != sense || destination != chat {
                self.alert(
                    "outbound_digest_mismatch",
                    key,
                    "the send belongs to another chat",
                );
                continue;
            }
            // A refusal is reported only once. Never ask with just the tail of a
            // previous lookup's budget, or that one answer can outlive our waiter.
            let elapsed =
                Duration::from_millis(self.now().saturating_sub(at)).max(started.elapsed());
            let left = SEND_TIMEOUT.saturating_sub(elapsed);
            if left < IMESSAGE_CHECK_BUDGET {
                lock(&self.inner.next_check).insert(session.into(), key.clone());
                break;
            }
            let result = if imessage {
                link.imessage_receipt(&params, left)
            } else {
                link.request(method::OUTBOUND_RECEIPT, &params, left)
            };
            match result {
                // A permanent ID proves acceptance, but the chat still lacks a delivery verdict.
                Ok(receipt) if receipt["delivered_at"] == ouro_sense_sdk::DELIVERY_UNCONFIRMED => {
                    continue;
                }
                Ok(receipt) => {
                    let recovered = self.record_returned_receipt_for(&record, &receipt)?;
                    if recovered && params.composed_ui.is_none() {
                        self.answer_arrived(sense, &params, &receipt);
                    }
                    changed = true;
                }
                // The sense gives this verdict once, then forgets the parts that failed.
                Err(error) if imessage && error.refused_whole() => {
                    if let LinkError::Rejected(ref refusal) = error
                        && !refusal.is_too_late()
                        && !refusal.is_paused()
                        && whole_reply_refused(&params.transport, refusal)
                    {
                        self.inner.runner.reply_not_sent(key).map_err(|detail| {
                            ouro_arc::ArcError::Invalid {
                                what: "backup delivery accounting",
                                detail,
                            }
                        })?;
                    }
                    if key.starts_with("out:") {
                        let why = failure_detail(&self.inner.config.redactor, &error.to_string());
                        store.never_went(key, None, &why, self.now())?;
                        self.answer_never_went(key, sense);
                    } else {
                        store.refuse_unconfirmed(key, self.now())?;
                    }
                    changed = true;
                }
                Err(error) => {
                    if let Some(partial) = error.partial() {
                        let detail = failure_detail(&self.inner.config.redactor, partial);
                        if !send.text.starts_with(&detail) {
                            store.unconfirmed_send(key, &detail, true, self.now())?;
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            store.checked_sends(session)
        } else {
            Ok(sends)
        }
    }

    /// [`Self::check_sends`] for someone who can't wait on a sense that says nothing: what
    /// isn't known within [`CHECK_SOON`] is still unconfirmed here. The check goes on, and keeps
    /// what it learns for the next look. Its thread runs `first` before anything else.
    pub fn check_sends_soon(&self, session: &str, first: fn()) -> ouro_arc::Result<Vec<Moment>> {
        let sends = self.inner.store.checked_sends(session)?;
        if sends.iter().all(|s| s.kind != MomentKind::Unconfirmed) {
            return Ok(sends);
        }
        let (tell, told) = std::sync::mpsc::channel();
        let (host, chat) = (self.clone(), session.to_string());
        let started = std::thread::Builder::new()
            .name("ouro-sends-check".into())
            .spawn(move || {
                first();
                let _ = tell.send(host.check_sends(&chat));
            });
        if started.is_err() {
            return Ok(sends);
        }
        match told.recv_timeout(CHECK_SOON) {
            Ok(checked) => checked,
            Err(_) => self.inner.store.checked_sends(session),
        }
    }

    // ---- recovery ------------------------------------------------------------------------

    fn owns_transport(&self, sense_id: &str, transport: &str) -> bool {
        self.inner
            .config
            .binding(sense_id)
            .is_some_and(|b| b.ceiling_for(transport).is_some())
    }

    /// Stop-and-reconcile after a crash or reconnect: finish what is provably safe, surface
    /// the rest, never send something twice on a guess.
    pub fn recover_for(&self, link: &Arc<SenseLink>) {
        let guard = self.begin_recovery();
        let (retries, replays) = self.plan_recovery(&link.sense_id, &guard);
        self.execute_recovery(link, retries, replays);
        self.replay_owed(&link.sense_id);
    }

    /// Books the calls that were put in chats whose sense is away and that no turn has finished,
    /// since a restart forgets the bookings and only the sense's own connect looks for the rest.
    fn book_calls(&self) {
        let sql = format!(
            "SELECT json_group_array(json_array(i.idempotency_key, \
                 json_extract(i.payload, '$.sense_id'))) \
             FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key = i.idempotency_key \
             WHERE t.status IN ('pending', 'running') \
             AND json_type(i.payload, '$.params.transport_meta.{}.rings') = 'object'",
            relay::RELAY_META
        );
        let calls = self.inner.store.find_payload(&sql, &[]);
        let calls = calls.unwrap_or_else(|e| {
            self.alert("turn_recovery_failed", "voice", &e.to_string());
            None
        });
        for call in calls
            .iter()
            .flat_map(|all| all.as_array().into_iter().flatten())
        {
            if let (Some(key), Some(sense)) = (call[0].as_str(), call[1].as_str())
                && !self.is_connected(sense)
                && self.inner.replays.booking(key).is_none()
            {
                self.inner.replays.book(key, sense, self.now());
                self.start_replay_thread();
            }
        }
    }

    /// Verifies in a single SQLite read-snapshot that `key` holds an `attempted`
    /// `side_effect_journal` row whose non-empty digest matches BOTH `expected_digest` AND
    /// the canonical SHA-256 digest of the paired `side_effect_payloads` row.
    fn verified_side_effect_retry_pair(
        &self,
        key: &str,
        expected_digest: &str,
    ) -> Option<StoredSideEffectPayload> {
        if expected_digest.is_empty() {
            return None;
        }
        let (Some(rec), Some(stored)) = self.inner.store.get_side_effect_and_payload(key).ok()?
        else {
            return None;
        };
        if rec.status != SideEffectStatus::Attempted || rec.digest.is_empty() {
            return None;
        }
        Self::retry_matches(&rec, &stored, expected_digest).then_some(stored)
    }

    fn retry_matches(
        rec: &SideEffectRecord,
        stored: &StoredSideEffectPayload,
        expected: &str,
    ) -> bool {
        !expected.is_empty()
            && ct_eq_bytes(rec.digest.as_bytes(), expected.as_bytes())
            && ct_eq_bytes(rec.digest.as_bytes(), digest_of(&stored.payload).as_bytes())
    }

    /// Why an unconfirmed send must not go out again on its own, if it must not: it kept
    /// failing (and is not resent on every reconnect forever), or it is old enough that a resend
    /// would arrive out of the blue.
    /// An approval card is never too old: until it lands, its request cannot be answered.
    /// A reply on a call is refused many times while someone talks, and Voice says whether it was
    /// spoken or the call ended, so only its age counts.
    fn too_late_to_resend(&self, rec: &SideEffectRecord, now: u64) -> Option<&'static str> {
        if rec.attempts >= self.inner.config.max_turn_attempts
            && !rec.idempotency_key.starts_with("out:voice:")
        {
            Some("a send failed on every attempt; stopped resending it")
        } else if now.saturating_sub(rec.attempted_at_ms)
            > self.inner.config.outbound_resend_window_ms
            && self.plain_answer(&rec.idempotency_key)
        {
            Some("a send was never confirmed and is too old to resend")
        } else {
            None
        }
    }

    /// The durable warning reaches both peek and the next turn. Don't also queue
    /// a second, in-memory copy for that turn.
    fn park_imessage(&self, key: &str, attempt: u32, detail: &str, partial: bool) -> bool {
        match self
            .inner
            .store
            .expire_imessage(key, attempt, Some((detail, partial)), self.now())
        {
            Ok(true) => {
                self.alert("outbound_failed", key, detail);
                true
            }
            Ok(false) => false,
            Err(error) => {
                self.alert("outbound_uncertainty_not_saved", key, &error.to_string());
                false
            }
        }
    }

    /// A plan is not a claim. The preceding request may have used the rest of this
    /// send's window, or another pass may have claimed or settled it in the meantime.
    fn recover_imessage(&self, link: &SenseLink, key: &str, attempt: u32, digest: &str) -> bool {
        let Some(_claim) = self.claim_send(key) else {
            return false;
        };
        let store = &self.inner.store;
        let Ok((Some(current), Some(stored))) = store.get_side_effect_and_payload(key) else {
            self.alert(
                "outbound_unknown",
                key,
                "could not read the pending iMessage",
            );
            return false;
        };
        if current.status != SideEffectStatus::Attempted {
            return true;
        }
        if current.attempts != attempt {
            return false;
        }
        if !Self::retry_matches(&current, &stored, digest) {
            self.alert(
                "outbound_digest_mismatch",
                key,
                "the pending iMessage changed; not resending",
            );
            return matches!(store.expire_attempt(key, attempt, self.now()), Ok(true));
        }
        let plain = matches!(stored.kind, SideEffectPayloadKind::NonApproval)
            && !payload_carries_approval_digest(&stored.payload);
        let Ok(params) = serde_json::from_value::<OutboundParams>(stored.payload) else {
            self.alert(
                "outbound_unknown",
                key,
                "could not read the pending iMessage payload",
            );
            return false;
        };
        if params.idempotency_key != key || !self.owns_transport(&link.sense_id, &params.transport)
        {
            self.alert(
                "outbound_digest_mismatch",
                key,
                "the pending iMessage belongs to another send",
            );
            return matches!(store.expire_attempt(key, attempt, self.now()), Ok(true));
        }
        match self.may_resend(key) {
            Say::Done => return true,
            Say::Wait => return false,
            Say::Act => {}
        }
        let approval = self.outbound_approval_identity(key, &params);
        let now = self.now();
        let why = if !current.supports_idempotency {
            Some("the sense cannot confirm a resend")
        } else if plain
            && now.saturating_sub(current.attempted_at_ms)
                >= self.inner.config.outbound_resend_window_ms
        {
            Some("a send was never confirmed and is too old to resend")
        } else {
            self.too_late_to_resend(&current, now)
        };
        if let Some(why) = why {
            if plain && params.transport == "imessage" && params.kind == OutboundKind::Message {
                if !self.park_imessage(key, attempt, why, false) {
                    return false;
                }
            } else if matches!(store.expire_attempt(key, attempt, now), Ok(true)) {
                self.tell_agent(&params, why);
            } else {
                return false;
            }
            self.alert("outbound_unknown", key, why);
            return true;
        }
        let Ok(next) = store.retry_planned_attempt(key, attempt, now) else {
            return false;
        };
        self.send_and_settle(link, &params, approval, Some(next))
    }

    /// Whether a pause holds `key`, a notice or a send of the agent's own, which answers nobody. A
    /// sense isn't told when it alone is paused, so the host asks before each new try.
    fn holds_unasked(&self, sense_id: &str, key: &str) -> bool {
        let unasked = is_word_to_owner(key) || key.starts_with(OWN_SEND) && sense_id != "imessage";
        unasked && self.check_unprompted(sense_id).is_err()
    }

    /// Settles a send of the agent's own whose sense is away once it is too old to go out, so the
    /// agent hears of it even when that sense never comes back. Whether it is settled; `None`
    /// when it isn't such a send.
    fn give_up_on_absent(
        &self,
        rec: &SideEffectRecord,
        params: &OutboundParams,
        now: u64,
    ) -> Option<bool> {
        let key = rec.idempotency_key.as_str();
        if !key.starts_with(OWN_SEND) || params.transport == "imessage" {
            return None;
        }
        let going = lock(&self.inner.sending).iter().any(|k| k == key)
            || (self.inner.config.senses.iter()).any(|s| self.handing_off(&s.sense_id, params));
        let why = self.too_late_to_resend(rec, now).filter(|_| !going);
        Some(why.is_some_and(|why| {
            let settled = self.inner.store.expire_attempt(key, rec.attempts, now);
            let settled = matches!(settled, Ok(true));
            if settled {
                self.alert("outbound_unknown", key, why);
                self.tell_agent(params, why);
                self.report_if_given_up_anywhere(params);
            }
            settled
        }))
    }

    /// Settles answers left `attempted` while their sense stayed connected: a send that timed
    /// out, or whose retries were cut short. Each is resent under its own key or given up and
    /// told to the agent, so no row stays `attempted` for good. The host's own thread calls
    /// this every [`crate::outage_replay::OutageReplayPolicy::tick`] while any may be left;
    /// rows of a sense that is away wait for its reconnect's recovery, or until a send of the
    /// agent's own is too old. Returns how many it settled or resent.
    pub fn sweep_stuck_outbound(&self) -> usize {
        let requests = self.inner.replays.sweep_requests();
        let receipt_waiting = self.retry_saved_receipts();
        self.retire_interrupted_peer_waits();
        let store = &self.inner.store;
        let now = self.now();
        let longest_wait = self.inner.config.outbound_retry_ms.iter().max().copied();
        let Ok(rows) = store.list_side_effects(Some(SideEffectStatus::Attempted)) else {
            return 0;
        };
        let links: Vec<Arc<SenseLink>> = lock(&self.inner.links).values().cloned().collect();
        let (mut handled, mut waiting) = (0, receipt_waiting);
        let mut settling = Vec::new();
        for rec in rows.iter().filter(|r| r.action == method::OUTBOUND) {
            let key = rec.idempotency_key.as_str();
            match store.has_saved_receipt(key) {
                Ok(false) => {}
                Ok(true) | Err(_) => {
                    waiting = true;
                    continue;
                }
            }
            if rec.is_peer_send() {
                match self.poll_peer(rec) {
                    Ok(true) => handled += 1,
                    Ok(false) => waiting = true,
                    Err(why) => {
                        self.alert("peer_retry_failed", key, &why);
                        waiting = true;
                    }
                }
                continue;
            }
            let Ok((_, Some(stored))) = store.get_side_effect_and_payload(key) else {
                continue;
            };
            let Ok(params) = serde_json::from_value::<OutboundParams>(stored.payload) else {
                continue;
            };
            let Some(link) = links
                .iter()
                .find(|l| self.owns_transport(&l.sense_id, &params.transport))
            else {
                match self.give_up_on_absent(rec, &params, now) {
                    Some(true) => handled += 1,
                    Some(false) => waiting = true,
                    None => {}
                }
                continue;
            };
            // Still in flight, or a reconnect's recovery is settling it: look again next tick.
            let patience = receipt_timeout(&params.transport, &params.attachments);
            let in_flight_ms = 2 * patience.as_millis() as u64 + longest_wait.unwrap_or(0);
            if now.saturating_sub(rec.attempted_at_ms) < in_flight_ms
                || self.inner.recovering.load(Ordering::SeqCst) > 0
                || self.handing_off(&link.sense_id, &params)
                || self.holds_unasked(&link.sense_id, key)
                || lock(&self.inner.sending).iter().any(|k| k == key)
            {
                waiting = true;
                continue;
            }
            let handed_row = relay::turn_key(&link.sense_id, &params.transport, key);
            if link.sense_id == "imessage" {
                settling.push((key, handed_row));
                handled += 1;
                waiting |= !self.recover_imessage(link, key, rec.attempts, &rec.digest);
                continue;
            }
            // Another sweep can claim the send while we ask the other copies. Only the
            // attempt we saw is old enough to retry or retire.
            match self.may_resend_attempt(key, Some(rec.attempts)) {
                Say::Act => {}
                Say::Wait => {
                    waiting = true;
                    continue;
                }
                Say::Done => {
                    handled += 1;
                    continue;
                }
            }
            let why = self.too_late_to_resend(rec, now).or_else(|| {
                (!rec.supports_idempotency).then_some("the sense cannot confirm a resend")
            });
            if why.is_none()
                && self
                    .verified_side_effect_retry_pair(key, &rec.digest)
                    .is_some()
            {
                let Ok(attempt) = store.retry_planned_attempt(key, rec.attempts, now) else {
                    waiting = true;
                    continue;
                };
                settling.push((key, handed_row));
                let approval = self.outbound_approval_identity(key, &params);
                waiting |= !self.send_and_settle(link, &params, approval, Some(attempt));
            } else if !matches!(store.expire_attempt(key, rec.attempts, now), Ok(true)) {
                waiting = true;
                continue;
            } else if let Some(why) = why {
                settling.push((key, handed_row));
                self.alert("outbound_unknown", key, why);
                self.tell_agent(&params, why);
            } else {
                settling.push((key, handed_row));
                self.alert(
                    "outbound_digest_mismatch",
                    key,
                    "journaled outbound digest does not match stored payload; quarantined without resending",
                );
            }
            handled += 1;
        }
        for (key, handed_row) in settling {
            if matches!(store.get_side_effect(key), Ok(Some(rec)) if rec.status != SideEffectStatus::Attempted)
            {
                self.report_if_given_up(&handed_row);
            }
        }
        self.inner.replays.end_sweep(requests, waiting);
        if handled > 0 {
            for link in &links {
                self.replay_owed(&link.sense_id);
            }
        }
        handled
    }

    /// What `by` is to do. The messages it brings back count in their chats' room from here on.
    fn plan_recovery(&self, sense_id: &str, by: &RecoveryGuard) -> (Vec<PlannedRetry>, Vec<Job>) {
        self.retry_saved_receipts();
        let store = &self.inner.store;
        let now = self.now();
        let mut retries = Vec::new();
        let mut replays = Vec::new();
        let effects = {
            let going = lock(&self.inner.sending).clone();
            let repeatable = |key: &String| {
                let sent = store.get_side_effect(key);
                matches!(sent, Ok(Some(rec)) if rec.supports_idempotency)
            };
            let repeatable: HashSet<String> = going.into_iter().filter(repeatable).collect();
            let live = lock(&self.inner.idle.0);
            // A send of the agent's own that can't be asked for again is settled by the call still
            // waiting for its answer.
            let waited_for = |key: &str| {
                key.starts_with(OWN_SEND)
                    && !repeatable.contains(key)
                    && lock(&self.inner.sending).iter().any(|k| k == key)
            };
            store.recover_side_effects_where(now, |key| !live.contains(key) && !waited_for(key))
        };
        if let Ok(effects) = effects {
            // A phone call is never made again, and it may be ringing now.
            for eff in effects.into_iter().filter(|e| e.action != "voice_call") {
                let (journal, stored) =
                    match store.get_side_effect_and_payload(&eff.idempotency_key) {
                        Ok(pair) => pair,
                        Err(_) => {
                            self.alert(
                                "outbound_unknown",
                                &eff.idempotency_key,
                                "could not read journaled outbound payload pair; not resending",
                            );
                            continue;
                        }
                    };
                let Some(stored) = stored else {
                    self.alert(
                        "outbound_unknown",
                        &eff.idempotency_key,
                        "no stored payload to resend",
                    );
                    continue;
                };
                if journal.as_ref().is_some_and(SideEffectRecord::is_peer_send) {
                    // A reconnect is not a refusal. The dedicated sweep owns these sends.
                    continue;
                }
                let Ok(params) = serde_json::from_value::<OutboundParams>(stored.payload.clone())
                else {
                    self.alert(
                        "outbound_unknown",
                        &eff.idempotency_key,
                        "no stored payload to resend",
                    );
                    continue;
                };
                if self.handing_off(sense_id, &params) {
                    continue;
                }
                let handed_row = relay::turn_key(sense_id, &params.transport, &eff.idempotency_key);
                if params.transport == "imessage"
                    && !self.owns_transport(sense_id, &params.transport)
                {
                    continue;
                }
                // Its own sense may never come back: the sweep sees to it then.
                if eff.idempotency_key.starts_with(OWN_SEND)
                    && !self.owns_transport(sense_id, &params.transport)
                {
                    self.inner.replays.request_sweep();
                    self.start_replay_thread();
                }
                if sense_id == "imessage" && matches!(eff.decision, RecoveryDecision::RetrySameKey)
                {
                    if self.owns_transport(sense_id, &params.transport)
                        && let Some(rec) = journal
                        && rec.status == SideEffectStatus::Attempted
                    {
                        retries.push(PlannedRetry {
                            handed_row,
                            key: eff.idempotency_key,
                            expected_digest: eff.digest,
                            attempt: rec.attempts,
                        });
                    }
                    continue;
                }
                match self.may_resend(&eff.idempotency_key) {
                    Say::Done => continue,
                    // The sweep looks again.
                    Say::Wait if matches!(eff.decision, RecoveryDecision::RetrySameKey) => {
                        self.inner.replays.request_sweep();
                        self.start_replay_thread();
                        continue;
                    }
                    _ => {}
                }
                if matches!(eff.decision, RecoveryDecision::Unknown) {
                    self.alert(
                        "outbound_unknown",
                        &eff.idempotency_key,
                        "a send was in flight at the crash and the sense cannot confirm it; not resending",
                    );
                    self.tell_agent(&params, "the sense cannot confirm it");
                    self.report_if_given_up_anywhere(&params);
                    continue;
                }
                if !self.owns_transport(sense_id, &params.transport) {
                    continue;
                }
                match eff.decision {
                    RecoveryDecision::RetrySameKey => {
                        let Some(rec) = journal.as_ref() else {
                            self.alert(
                                "outbound_unknown",
                                &eff.idempotency_key,
                                "no journal record found for outbound retry",
                            );
                            continue;
                        };
                        if rec.status != SideEffectStatus::Attempted {
                            continue;
                        }
                        if let Some(why) = self.too_late_to_resend(rec, now) {
                            // A sweep that settled it first has reported it.
                            let expired =
                                store.expire_attempt(&eff.idempotency_key, rec.attempts, now);
                            self.alert("outbound_unknown", &eff.idempotency_key, why);
                            self.tell_agent(&params, why);
                            if matches!(expired, Ok(true)) {
                                self.report_if_given_up(&handed_row);
                            }
                            continue;
                        }
                        if !Self::retry_matches(rec, &stored, &eff.digest) {
                            let expired =
                                store.expire_attempt(&eff.idempotency_key, rec.attempts, now);
                            self.alert(
                                "outbound_digest_mismatch",
                                &eff.idempotency_key,
                                "journaled outbound digest does not match stored payload; quarantined without resending",
                            );
                            if matches!(expired, Ok(true)) {
                                self.report_if_given_up(&handed_row);
                            }
                            continue;
                        }
                        retries.push(PlannedRetry {
                            handed_row,
                            key: eff.idempotency_key,
                            expected_digest: eff.digest,
                            attempt: rec.attempts,
                        });
                    }
                    RecoveryDecision::NeedsReconcile | RecoveryDecision::Unknown => {
                        self.alert(
                            "outbound_unknown",
                            &eff.idempotency_key,
                            "a send was in flight at the crash and the sense cannot confirm it; not resending",
                        );
                    }
                }
            }
        }
        // Only this sense's turns, and never one a worker holds: another sense's live turn, or
        // one of this sense's still queued or running, is left exactly as it is. The live set
        // stays locked across the recovery, so no turn can start between check and reset. What
        // comes back is counted under it too, so none that another recovery already brought in is.
        let turns = {
            let active = lock(&self.inner.active_keys);
            let turns = store.recover_incomplete_where(self.inner.config.max_turn_attempts, |t| {
                !active.contains(&t.inbound_key)
                    && t.payload.get("sense_id").and_then(Value::as_str) == Some(sense_id)
            });
            let unknown = (turns.iter().flat_map(|turns| &turns.replay))
                .filter(|t| t.payload["unknown"] == true)
                .filter_map(|t| {
                    let chat = t.payload["params"]["conversation_id"].as_str()?;
                    Some((t.inbound_key.clone(), conv_key(&t.transport, chat)))
                });
            let mut returning = lock(&self.inner.returning);
            returning.0.entry(by.id).or_default().extend(unknown);
            drop(returning);
            turns
        };
        if let Ok(turns) = turns.inspect_err(|e| {
            self.alert("turn_recovery_failed", sense_id, &e.to_string());
        }) {
            for key in turns.abandoned {
                self.alert("turn_abandoned", &key, "too many failed attempts");
                // One whose send is tried again waits for what comes of that.
                if retries.iter().all(|retry| retry.handed_row != key) {
                    self.report_given_up(&key, "too many failed attempts");
                }
            }
            let stale_before = self
                .now()
                .saturating_sub(self.inner.config.turn_replay_window_ms);
            for t in turns.replay {
                // It waits for the others' word ([`Self::judge`]), when there is any to be had.
                // What a session handed over here has no other sender, so it is settled here.
                let handed = relay::is_relay(&t.payload["params"]["transport_meta"]);
                if !handed
                    && self.inner.copies.get().is_none()
                    && store.elsewhere()(t.machine_id.as_deref())
                    && !ouro_arc::HEARD_BY_EVERY_COPY.contains(&sense_id)
                {
                    let _ = store.fail_turn(&t.inbound_key, "another machine is answering it", 0);
                    lock(&self.inner.returning).settled(&t.inbound_key);
                    continue;
                }
                // However late, a handed line is sent or told about, never dropped unsaid.
                if !handed && self.is_stale_unanswered(&t, stale_before) {
                    // Cut off with nothing wrong, an owed message is still worth its answer:
                    // `replay_owed` runs it again as of now.
                    if t.last_error.is_none() {
                        self.note_outage(&t.inbound_key, true);
                    }
                    let _ = store.fail_turn(&t.inbound_key, STALE_TURN_REASON, 0);
                    lock(&self.inner.returning).settled(&t.inbound_key);
                    self.alert("turn_abandoned", &t.inbound_key, STALE_TURN_REASON);
                    continue;
                }
                replays.extend(self.replay_job(sense_id, t));
            }
        }
        (retries, replays)
    }

    fn retry_send(&self, link: &Arc<SenseLink>, retry: &PlannedRetry) {
        let store = &self.inner.store;
        let now = self.now();
        if link.sense_id == "imessage" {
            if !self.recover_imessage(link, &retry.key, retry.attempt, &retry.expected_digest) {
                self.inner.replays.request_sweep();
                self.start_replay_thread();
            }
            return;
        }
        let Some(stored) = self.verified_side_effect_retry_pair(&retry.key, &retry.expected_digest)
        else {
            if let Ok((Some(cur), Some(cur_stored))) = store.get_side_effect_and_payload(&retry.key)
                && cur.status == SideEffectStatus::Attempted
                && (cur.digest.is_empty()
                    || !ct_eq_bytes(
                        cur.digest.as_bytes(),
                        digest_of(&cur_stored.payload).as_bytes(),
                    ))
            {
                let _ = store.quarantine_side_effect(&retry.key, now);
                self.alert(
                    "outbound_digest_mismatch",
                    &retry.key,
                    "journaled outbound digest does not match stored payload; quarantined without resending",
                );
            }
            return;
        };
        let Ok(params) = serde_json::from_value::<OutboundParams>(stored.payload.clone()) else {
            self.alert(
                "outbound_unknown",
                &retry.key,
                "no stored payload to resend",
            );
            return;
        };
        if let Ok(attempt) = store.retry_with_same_key(&retry.key, now) {
            let approval = self.outbound_approval_identity(&retry.key, &params);
            self.send_and_settle(link, &params, approval, Some(attempt));
        }
    }

    fn execute_recovery(
        &self,
        link: &Arc<SenseLink>,
        retries: Vec<PlannedRetry>,
        replays: Vec<Job>,
    ) {
        for retry in retries {
            if self.holds_unasked(&link.sense_id, &retry.key) {
                self.inner.replays.request_sweep();
                self.start_replay_thread();
            } else {
                self.retry_send(link, &retry);
            }
            // Only now is it known whether it arrived after all.
            self.report_if_given_up(&retry.handed_row);
        }
        for job in replays {
            let key = job.key.clone();
            // One that failed is tried again unprompted, as in [`Self::poll_outage_replays`]. One
            // that only the lost connection or a restart cut off is still being answered, and so is
            // one whose sender couldn't be looked up. A handed message holds itself as it comes up.
            let tried = self.inner.store.turn_attempt(&key).ok().flatten();
            let unprompted = owed::is_owed_replay(&key)
                || job.is_unasked()
                || (!job.is_handed()
                    && match tried.and_then(|turn| turn.last_error) {
                        Some(why) => why != SENSE_GONE && !why.starts_with(owed::UNPLACED),
                        None => self.inner.replays.booking(&key).is_some(),
                    });
            if !unprompted || !self.held_by_pause(&key, &job.sense_id) {
                self.replay(job);
            }
            lock(&self.inner.returning).settled(&key);
        }
    }

    /// The job that runs `t`, a turn recovery handed back, again through `sense_id`, with its
    /// ingress-time approval binding from the inbound journal. A message that never started joins
    /// the turn ahead of it, as when it first arrived: were each to run alone, everything sent
    /// after a restart would wait behind them one turn at a time. One that started runs again on
    /// its own, for its steps are its own, and so does one that may answer an approval card. A
    /// handed message goes out as written: the turn it was meant for is gone.
    fn replay_job(&self, sense_id: &str, t: ReplayTurn) -> Option<Job> {
        let params = t
            .payload
            .get("params")
            .and_then(|v| serde_json::from_value::<InboundParams>(v.clone()).ok())?;
        let bound_approval = IngressApprovalContext::from_journal(t.payload.get("bound_approval"));
        let handed = is_handed(&params);
        let left = serde_json::from_value::<handover::Left>(t.payload["left"].clone()).ok();
        let joins = t.attempts == 0
            && !handed
            && !left.as_ref().is_some_and(handover::Left::began)
            && matches!(bound_approval, IngressApprovalContext::NoneOpen);
        let (sent, now) = (params.sent_at, self.now());
        let waited = (sent > 0 && !handed).then(|| format!("[Sent {}]", owed::ago(now, sent)));
        let waited = match (&left, waited) {
            (Some(left), Some(waited)) => Some(format!("{}\n{waited}", left.brief())),
            (Some(left), None) => Some(left.brief()),
            (None, waited) => waited,
        };
        let back = t.payload["side_turn"].as_str();
        let back = back.map(|side| self.handed_back(&params, side));
        let waited = match (back, waited) {
            (Some(back), Some(waited)) => Some(format!("{back}\n{waited}")),
            (back, waited) => back.or(waited),
        };
        let mut ask = (t.payload.get("ask"))
            .and_then(|ask| serde_json::from_value::<asks::AskReading>(ask.clone()).ok());
        if let Some(ask) = &mut ask {
            self.keep_answer(&t.inbound_key, None, ask);
        }
        let waited = match (&ask, waited) {
            (Some(ask), Some(waited)) => Some(format!("{waited}\n{}", ask.note)),
            (Some(ask), None) => Some(ask.note.clone()),
            (None, waited) => waited,
        };
        let steer = joins
            .then(|| self.steer_guidance(sense_id, &params))
            .flatten();
        let steer = steer.map(|words| under(waited.as_deref(), words));
        Some(Job {
            sense_id: sense_id.to_string(),
            ask_again: !relay::is_relay(&params.transport_meta),
            key: t.inbound_key,
            steer,
            handoff_submission: None,
            waited,
            marked: false,
            saved: false,
            told: false,
            files: unread_files(&params),
            params,
            unknown: t.payload["unknown"] == true,
            overheard: None,
            burst: None,
            at: Instant::now(),
            bound_approval,
            ask,
            came_from: t.payload["came_from"]
                .as_str()
                .map(String::from)
                .or(t.machine_id)
                .filter(|id| self.inner.store.elsewhere()(Some(id))),
            left: left.map(Arc::new),
        })
    }

    /// Queues a turn recovery handed back to run again, and returns whether it did. A turn
    /// with ANY unresolved outbound answer delivery in the side-effect journal (whether it
    /// carries an explicit approval identity or is a legacy unidentified outbound entry that
    /// could be a text-only approval card) is NEVER replayed to mint a replacement checkpoint
    /// under an occupied outbound key. A turn whose answer already landed (perhaps through a
    /// same-key retry) is completed instead.
    fn replay(&self, mut job: Job) -> bool {
        if self.has_unresolved_approval_outbound(&job.key) {
            self.emit(
                "turn_replay_deferred_approval_outbound",
                Level::Info,
                &[("key", json!(job.key))],
            );
            return false;
        }
        // One a side turn took goes on under the key it comes in again with.
        if let Ok(Some(_)) = self.inner.store.turn_attempt(&side::back_key(&job.key)) {
            let _ = self.inner.store.complete_turn(&job.key);
            return false;
        }
        // So does one to be read again alone, or that the chat is to be told of, when the refusal
        // itself wasn't recorded.
        let key = inbound_key(&job.sense_id, &job.params);
        let goes_on = |as_: &str| self.inner.store.turn_attempt(&(key.clone() + as_));
        // An answer to an approval is settled with the turn that asked ([`Self::replay_approval`]).
        let decided = matches!(self.decisions().decided(&job.key), Ok(Some(_)));
        if !decided
            && [ALONE, TELLS]
                .map(goes_on)
                .iter()
                .any(|t| matches!(t, Ok(Some(_))))
        {
            let notes = ouro_core::SteerNotes::default();
            let now = self.now();
            let store = &self.inner.store;
            let joined = store.joined_to(&job.key).unwrap_or_default();
            if (store.refuse_turn(&job.key, "refusal", None, &joined, &notes, now)).is_ok() {
                let ck = conv_key(&job.params.transport, &job.params.conversation_id);
                (self.inner.runner).refusal_settled(&session_of(&ck, &job.params));
            }
            return false;
        }
        // A message that joined a turn was answered by that turn's answer, unless its recovery gave
        // that, shown only the start of the message. Until that has landed it goes with the turn
        // again, if the turn starts over: what it saved may be only what the recovery was shown. A
        // handed one is settled on what the answer said.
        let joined = self.inner.store.joined_turn(&job.key).ok().flatten();
        let joined = joined.filter(|_| !job.is_handed());
        let starts_over = |turn: &str| {
            let ck = conv_key(&job.params.transport, &job.params.conversation_id);
            let session = session_of(&ck, &job.params);
            matches!(self.inner.runner.goes_on(&session, turn), Ok(false))
        };
        let joined = joined.filter(|turn| {
            matches!(self.inner.store.unshown(turn, &job.key), Ok(false))
                || !self.answered(turn) && starts_over(turn)
        });
        let turn = joined.unwrap_or_else(|| job.key.clone());
        let mut answered = self.answered(&job.key) || self.answered(&turn);
        let mut apart = false;
        // A peer send settles the messages it covered. The turn that made it goes on from its
        // saved steps: a note such as "on it" is not the end of the job.
        if job.sense_id == "a2a" && turn != job.key && !answered {
            // Files answer it only beside such a send: else the reader's own words are to come.
            // An earlier write by the reader does not cover later steering, which runs by itself.
            // What can't be read answers nothing, so it goes on with the turn that read it.
            let decided = self.peer_owns_reply(&job.key).and_then(|owned| {
                if owned || !self.peer_owns_reply(&turn)? {
                    return Ok((owned, false));
                }
                let answers = self.peer_answers(&job.key, &turn)?;
                Ok((answers, !answers))
            });
            (answered, apart) = decided.unwrap_or_default();
        }
        if answered {
            let completed = self.inner.store.complete_turn(&job.key).is_ok();
            if matches!(self.inner.store.unshown(&job.key, &job.key), Ok(true)) {
                let at = self.now().saturating_add(owed::LOOK_AGAIN_MS);
                self.look_for_owed(&job.sense_id, at);
            }
            self.emit(
                "turn_already_answered",
                Level::Info,
                &[("key", json!(job.key)), ("completed", json!(completed))],
            );
            return false;
        }
        job.burst = (!apart).then_some(turn);
        self.enqueue(job);
        true
    }

    /// Whether any answer key `out:<turn>:<n>` for `turn_key` holds an unsettled outbound
    /// delivery in EITHER `side_effect_journal` OR `side_effect_payloads` that is NOT
    /// conclusively settled as a non-approval payload (including an orphan `Approval` or
    /// `LegacyUnknown` payload row with no journal row, an approval payload whose receipt
    /// digest does not match the stored payload, an unsettled journal row lacking a payload
    /// row, or any store read failure).
    fn has_unresolved_approval_outbound(&self, turn_key: &str) -> bool {
        let store = &self.inner.store;
        for n in 1u32.. {
            let key = answer_key(turn_key, n);
            let (journal, payload) = match store.get_side_effect_and_payload(&key) {
                Ok(pair) => pair,
                Err(_) => return true,
            };
            match (journal, payload) {
                (None, None) => break,
                (None, Some(stored)) => {
                    // Orphan payload row (e.g. legacy DB or interrupted write before the
                    // journal row existed): fail closed and defer replay unless the row is
                    // conclusively NonApproval without any approval digest.
                    let is_non_approval = matches!(stored.kind, SideEffectPayloadKind::NonApproval)
                        && !payload_carries_approval_digest(&stored.payload);
                    if !is_non_approval {
                        return true;
                    }
                }
                (Some(rec), Some(stored)) => {
                    if rec.status == SideEffectStatus::Cleared {
                        continue;
                    }
                    if rec.receipt.is_some() {
                        if matches!(stored.kind, SideEffectPayloadKind::Approval(_)) {
                            let stored_digest = digest_of(&stored.payload);
                            if !ct_eq_bytes(rec.digest.as_bytes(), stored_digest.as_bytes()) {
                                return true;
                            }
                        }
                        continue;
                    }
                    let is_non_approval = matches!(stored.kind, SideEffectPayloadKind::NonApproval)
                        && !payload_carries_approval_digest(&stored.payload);
                    if !is_non_approval {
                        return true;
                    }
                }
                (Some(rec), None) => {
                    if rec.receipt.is_some() || rec.status == SideEffectStatus::Cleared {
                        continue;
                    }
                    return true;
                }
            }
        }
        false
    }

    /// Replays the turns whose outage wait is over, through the senses that brought them, and
    /// returns how many it queued. The host's own thread calls this every
    /// [`crate::outage_replay::OutageReplayPolicy::tick`]; tests with a manual clock call it
    /// after moving the clock.
    ///
    /// A turn waits on while the agent is paused, or while its sense is (the `paused:<sense>`
    /// flag): a replay is the agent coming back unprompted. A turn whose sense is away stops
    /// waiting, since the sense's reconnect replays it at once; one that was put there to ring runs
    /// without it. A turn already running or
    /// queued is left to its worker, and one whose answer already landed is completed rather
    /// than run again.
    pub fn poll_outage_replays(&self) -> usize {
        let now = self.now();
        let due = self.inner.replays.due(now);
        if due.is_empty() {
            return 0;
        }
        // Unreadable counts as paused: holding a reply is safe, sending one into a pause is not.
        if self.inner.notices.is_paused().unwrap_or(true) {
            return 0;
        }
        let mut ready = HashSet::new();
        for (key, booking) in &due {
            if !self.is_connected(&booking.sense_id) && !self.puts_a_call(key) {
                self.inner.replays.remove_if_unchanged(key, booking);
            } else if !self
                .inner
                .store
                .flag(&sense_pause_flag(&booking.sense_id))
                .unwrap_or(true)
            {
                ready.insert(booking.sense_id.clone());
            }
        }
        if ready.is_empty() {
            return 0;
        }
        let _guard = self.begin_recovery();
        let mut queued = 0;
        for (key, booking) in &due {
            if owed::is_look(key) && ready.contains(&booking.sense_id) {
                queued += self.retry_owed(key, booking);
            }
        }
        let (claimed, turns) = self.claim_replays(now, &ready);
        let turns = match turns {
            Ok(turns) => turns,
            Err(e) => {
                for key in claimed.keys() {
                    self.alert(
                        "outage_replay_failed",
                        key,
                        &format!("could not read the turn to replay it: {e}"),
                    );
                }
                return queued;
            }
        };
        for key in turns.abandoned {
            self.alert("turn_abandoned", &key, "too many failed attempts");
            if let Some(booking) = claimed.get(&key) {
                self.look_for_owed(&booking.sense_id, now);
            }
            self.report_given_up(&key, "too many failed attempts");
        }
        for t in turns.replay {
            let Some(booking) = claimed.get(&t.inbound_key) else {
                continue;
            };
            // Paused while the claim was being written.
            if self.holds_replays(&booking.sense_id) {
                self.inner
                    .replays
                    .book(&t.inbound_key, &booking.sense_id, booking.due_ms);
                continue;
            }
            let attempts = t.attempts;
            let Some(job) = self.replay_job(&booking.sense_id, t) else {
                continue;
            };
            let key = job.key.clone();
            if self.replay(job) {
                queued += 1;
                self.emit(
                    "outage_replay",
                    Level::Info,
                    &[("key", json!(key)), ("attempts", json!(attempts))],
                );
            }
        }
        queued
    }

    /// Claims the due turns of the `ready` senses that no worker holds, in arrival order, and
    /// drops their bookings. The live set stays locked across both, as in [`Self::plan_recovery`],
    /// so no turn can start between check and claim and two polls never claim one turn.
    fn claim_replays(
        &self,
        now: u64,
        ready: &HashSet<String>,
    ) -> (HashMap<String, Booking>, ouro_arc::Result<TurnRecovery>) {
        let active = lock(&self.inner.active_keys);
        let claimed: HashMap<String, Booking> = self
            .inner
            .replays
            .due(now)
            .into_iter()
            .filter(|(key, b)| {
                ready.contains(&b.sense_id) && !active.contains(key) && !owed::is_look(key)
            })
            .collect();
        if claimed.is_empty() {
            return (claimed, Ok(TurnRecovery::default()));
        }
        let turns = self
            .inner
            .store
            .recover_incomplete_where(self.inner.config.max_turn_attempts, |t| {
                claimed.contains_key(&t.inbound_key)
            });
        // Claimed now, or settled since it was booked: either way nothing waits on it. When the
        // store couldn't say, they wait a little longer.
        for (key, booking) in &claimed {
            self.inner.replays.remove_if_unchanged(key, booking);
            if turns.is_err() {
                let later = now.saturating_add(CLAIM_AGAIN_MS);
                self.inner.replays.book(key, &booking.sense_id, later);
            }
        }
        (claimed, turns)
    }

    /// Whether a turn recovery handed back already ran, was last alive before `stale_before`,
    /// and has no answer that landed or is still in flight. Such a turn is not replayed: its
    /// message would come back, out of the blue, long after the person sent it. A turn that
    /// never started is never stale, and an answered or in-flight one is left to
    /// [`Self::replay`], which completes or defers it.
    fn is_stale_unanswered(&self, t: &ReplayTurn, stale_before: u64) -> bool {
        t.attempts > 0
            && (t.last_started_ms.max(t.payload["alive_ms"].as_u64()))
                .is_some_and(|alive| alive < stale_before)
            && !self
                .inner
                .store
                .get_side_effect(&format!("rest:{}", t.inbound_key))
                .is_ok_and(|row| row.is_some_and(|r| r.receipt.is_some()))
            && !self.answered(&t.inbound_key)
            && !self.has_unresolved_approval_outbound(&t.inbound_key)
    }

    /// Whether some `out:<turn>:<n>` holds an answer the turn is over with ([`Self::deliver`]):
    /// it reached the person, or the journal is still resending it or gave it up as unconfirmed.
    fn answered(&self, turn_key: &str) -> bool {
        (1u32..)
            .map(|n| answer_key(turn_key, n))
            .map_while(|key| {
                let rec = self.inner.store.get_side_effect(&key).ok().flatten()?;
                Some((key, rec))
            })
            .any(|(key, rec)| {
                rec.receipt.is_some()
                    || (rec.status != SideEffectStatus::Cleared && self.plain_answer(&key))
            })
    }

    /// Whether an answer of the turn is confirmed to have reached the person. One still being
    /// sent isn't, though the turn may be over with it ([`Self::answered`]).
    fn reply_landed(&self, turn_key: &str) -> bool {
        (1u32..)
            .map_while(|n| {
                let key = answer_key(turn_key, n);
                self.inner.store.get_side_effect(&key).ok().flatten()
            })
            .any(|rec| rec.receipt.is_some())
    }

    /// Asks a connected sense for its live round trip ([`method::PROBE`]) or its own repair
    /// ([`method::REPAIR`]): `Ok(Some(what it said))`, `Ok(None)` when it has none, isn't
    /// connected (which doctor already says) or repaired nothing, or `Err(why it failed)`.
    pub fn ask(&self, sense_id: &str, method: &str) -> Result<Option<String>, String> {
        self.ask_if_it_can(sense_id, method).map(|(says, _)| says)
    }

    /// [`Self::ask`], and whether the sense said that it has no live test.
    pub fn ask_if_it_can(
        &self,
        sense_id: &str,
        method: &str,
    ) -> Result<(Option<String>, bool), String> {
        let Ok(link) = self.link_for(sense_id) else {
            return Ok((None, false));
        };
        match link.request(method, &serde_json::json!({}), PROBE_TIMEOUT) {
            Ok(v) => Ok((v["says"].as_str().map(str::to_string), false)),
            // One that has a test but can't run it yet says something else.
            Err(LinkError::Rejected(e)) if e.code == code::UNSUPPORTED => {
                Ok((None, e.message == ouro_sense_sdk::NO_PROBE))
            }
            // A sense built before the method existed doesn't know it.
            Err(LinkError::Rejected(e)) if e.code == code::METHOD_NOT_FOUND => Ok((None, false)),
            Err(LinkError::Rejected(e)) => Err(e.message),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Validates a saved receipt even while the sending sense is disconnected.
    pub fn a2a_sent_receipt(
        store: &ArcStore,
        id: &str,
        caller: &str,
        legacy_sender: Option<&str>,
    ) -> Result<OutboundParams, A2aSentStatusError> {
        use A2aSentStatusError::MissingReceipt;
        let (_, key) = A2aSubmission::from_receipt(id).ok_or(MissingReceipt)?;
        let (record, payload) = store.get_side_effect_and_payload(key)
            .map_err(|e| A2aSentStatusError::Unavailable(format!("Could not read the A2A send receipt: {e}. Check the sending daemon with `ouro-v2 doctor`.")))?;
        let record = record
            .filter(|r| r.action == method::OUTBOUND && r.status == SideEffectStatus::Receipt)
            .ok_or(MissingReceipt)?;
        if !record
            .receipt
            .is_some_and(|r| r["external_message_id"] == id)
        {
            return Err(MissingReceipt);
        }
        let payload = payload.ok_or(MissingReceipt)?.payload;
        if payload["a2a_sender_chat"].as_str().or(legacy_sender) != Some(caller) {
            return Err(MissingReceipt);
        }
        let params: OutboundParams = serde_json::from_value(payload)
            .map_err(|_| A2aSentStatusError::Unavailable("The saved A2A receipt is unreadable. Check the sending daemon with `ouro-v2 doctor`.".into()))?;
        if params.transport != "a2a" || params.idempotency_key != key {
            return Err(MissingReceipt);
        }
        Ok(params)
    }

    pub fn a2a_sent_status(
        &self,
        params: OutboundParams,
    ) -> Result<Option<A2aMessageStatus>, String> {
        let link = self.link_for("a2a").map_err(|_| {
            "The sending A2A sense is disconnected. Check it with `ouro-v2 doctor`, then run `sent_message_status` again."
        })?;
        match link.request(method::A2A_SENT_STATUS, &params, SEND_TIMEOUT) {
            Ok(v) => serde_json::from_value(v).map_err(|_| {
                "The sending A2A sense returned an invalid status. Check it with `ouro-v2 doctor`.".into()
            }),
            Err(LinkError::Rejected(e)) if e.code == code::METHOD_NOT_FOUND => Err(
                "The sending A2A sense is too old for this lookup. Use a sending sense that supports `sent_message_status`.".into(),
            ),
            Err(LinkError::Rejected(e)) => Err(e.message),
            Err(e) => Err(format!("The sending A2A sense could not finish the lookup: {e}. Run `sent_message_status` again when it is reachable.")),
        }
    }

    // ---- call control --------------------------------------------------------------------

    fn link_for(&self, sense_id: &str) -> Result<Arc<SenseLink>, ActionError> {
        lock(&self.inner.links)
            .get(sense_id)
            .filter(|l| l.is_open())
            .cloned()
            .ok_or_else(|| ActionError::NotConnected(sense_id.into()))
    }

    /// Sends a call-control action. Consequential ones are held by the plugin until
    /// [`Host::authorize_action`] answers them.
    pub fn request_action(
        &self,
        sense_id: &str,
        action: ActionName,
        args: Value,
    ) -> Result<String, ActionError> {
        let link = self.link_for(sense_id)?;
        let n = self.inner.action_seq.fetch_add(1, Ordering::SeqCst);
        let request_id = format!("act-{n}");
        if action == ActionName::VoicePlaceCall {
            let mut readable = true;
            link.catch_up_pause(|| {
                let state = self.sense_is_paused(sense_id);
                readable = state.is_some();
                state
            });
            if !readable {
                return Err(ActionError::Send(
                    request_id,
                    "could not read pause state; retry after restoring access to agent state"
                        .into(),
                ));
            }
        }
        let request = ActionRequest {
            meta: SenseLink::blank_meta(),
            request_id: request_id.clone(),
            action,
            args,
            deadline: self.now() + ACTION_ACTION_TTL_MS,
        };
        lock(&self.inner.actions).insert(
            request_id.clone(),
            ActionEntry {
                sense_id: sense_id.into(),
                link: Arc::downgrade(&link),
                request: request.clone(),
                result: None,
            },
        );
        link.notify(method::ACTION_REQUEST, &request)
            .map_err(|e| ActionError::Send(request_id.clone(), e.to_string()))?;
        Ok(request_id)
    }

    /// Authorizes (or denies) a held action. The approver must be bound through a transport
    /// and carry at least [`CONTROL_MIN_TRUST`]; the frame carries the digest and an expiry.
    pub fn authorize_action(
        &self,
        request_id: &str,
        approver: &BoundSender,
        decision: Decision,
    ) -> Result<(), ActionError> {
        if approver.effective < CONTROL_MIN_TRUST {
            return Err(ActionError::InsufficientTrust {
                have: approver.effective,
                need: CONTROL_MIN_TRUST,
            });
        }
        self.decide_action(request_id, decision)
    }

    fn decide_action(&self, request_id: &str, decision: Decision) -> Result<(), ActionError> {
        let (sense_id, digest) = {
            let actions = lock(&self.inner.actions);
            let e = actions
                .get(request_id)
                .ok_or_else(|| ActionError::UnknownRequest(request_id.into()))?;
            (e.sense_id.clone(), e.request.digest())
        };
        let link = self.link_for(&sense_id)?;
        link.notify(
            method::ACTION_AUTHORIZE,
            &ActionAuthorize {
                meta: SenseLink::blank_meta(),
                request_id: request_id.into(),
                decision,
                approval_digest: Some(digest),
                expires_at: self.now() + ACTION_ACTION_TTL_MS,
            },
        )
        .map_err(|e| ActionError::Send(request_id.into(), e.to_string()))
    }

    /// Hangs up `call_id` once the other side has heard `last_words` and anything still being
    /// said, however long that takes. `false` when they had already hung up.
    pub fn end_call(
        &self,
        sense_id: &str,
        call_id: &str,
        last_words: &str,
        reason: &str,
    ) -> Result<bool, String> {
        let link = self.link_for(sense_id).map_err(|e| e.to_string())?;
        let args = json!({"call_id": call_id, "last_words": last_words, "reason": reason});
        let id = self
            .request_action(sense_id, ActionName::VoiceEndCall, args)
            .and_then(|id| self.decide_action(&id, Decision::Granted).map(|()| id))
            .map_err(|e| e.to_string())?;
        loop {
            match self.wait_action_result(&id, Duration::from_secs(1)) {
                Some(done) => {
                    return match done.error {
                        None => Ok(true),
                        Some(e) if e.is_call_ended() => Ok(false),
                        Some(e) => Err(e.message),
                    };
                }
                None if link.is_open() => {}
                None => {
                    return Err(
                        "The voice sense disconnected, so the line may still be open".into(),
                    );
                }
            }
        }
    }

    pub fn cancel_action(&self, request_id: &str) -> Result<(), ActionError> {
        let sense_id = lock(&self.inner.actions)
            .get(request_id)
            .map(|e| e.sense_id.clone())
            .ok_or_else(|| ActionError::UnknownRequest(request_id.into()))?;
        self.link_for(&sense_id)?
            .notify(
                method::ACTION_CANCEL,
                &ActionCancel {
                    meta: SenseLink::blank_meta(),
                    request_id: request_id.into(),
                },
            )
            .map_err(|e| ActionError::Send(request_id.into(), e.to_string()))
    }

    /// Whether the connection `request_id` went out on is still there. Once it is gone the sense
    /// may have had it and even done it, but its result is lost, although the sense may be back.
    pub fn may_answer(&self, request_id: &str) -> bool {
        let actions = lock(&self.inner.actions);
        let link = actions.get(request_id).and_then(|e| e.link.upgrade());
        link.is_some_and(|link| link.is_open())
    }

    pub fn wait_action_result(&self, request_id: &str, timeout: Duration) -> Option<ActionResult> {
        let deadline = std::time::Instant::now() + timeout;
        let mut actions = lock(&self.inner.actions);
        loop {
            if let Some(r) = actions.get(request_id).and_then(|e| e.result.clone()) {
                return Some(r);
            }
            let left = deadline.checked_duration_since(std::time::Instant::now())?;
            actions = self
                .inner
                .action_cv
                .wait_timeout(actions, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Drops what an action answered; an answer that comes later is ignored.
    pub(crate) fn forget_action(&self, request_id: &str) {
        lock(&self.inner.actions).remove(request_id);
    }

    fn on_action_result(&self, sense_id: &str, result: ActionResult) {
        let mut actions = lock(&self.inner.actions);
        // Only the plugin the request went to may complete it.
        if let Some(e) = actions
            .get_mut(&result.request_id)
            .filter(|e| e.sense_id == sense_id)
        {
            e.result = Some(result);
            self.inner.action_cv.notify_all();
        }
    }

    /// The caller talked over the agent: cancel the running turn, close its mailbox so queued
    /// guidance is not delivered to it, and stop the in-flight speech. The turn's reply is never
    /// delivered; a message that was steering it runs next as its own turn, and the next
    /// message starts fresh. When they stopped a turn by its message, that turn ends, whether it
    /// runs, is queued or waits to be tried again, and any other goes on. Talking over the agent
    /// leaves a waiting turn alone, as it isn't what they heard.
    fn on_barge_in(&self, link: &Arc<SenseLink>, b: &BargeIn) {
        if !self.owns_transport(&link.sense_id, &b.transport) {
            return;
        }
        let ck = conv_key(&b.transport, &b.call_id);
        let named = (b.message.as_ref())
            .map(|message| format!("{}:{}:{message}", link.sense_id, b.transport));
        let stop_in_chat = || {
            // One that died may be waiting to go on.
            let stopped = match &named {
                Some(key) => lock(&self.inner.convs).stop(&ck, key),
                None => self.on_conv(&ck, |conv| Stopped {
                    unseen: conv.barge(),
                    ..Stopped::default()
                }),
            };
            stopped.unwrap_or_default()
        };
        let mut stop = stop_in_chat();
        let mut waited = false;
        // One that is only now coming to wait ends as it finishes.
        if let Some(key) = named
            .as_ref()
            .filter(|key| !stop.running && stop.queued.iter().all(|job| job.key != **key))
        {
            waited = self.stop_waiting(key);
            if !waited {
                // Its replay may have started since the first look.
                let first = std::mem::replace(&mut stop, stop_in_chat());
                stop.queued.extend(first.queued);
            }
        }
        for job in &stop.queued {
            self.end_stopped(&job.key);
            self.release(&job.key);
        }
        let cancelled = stop.unseen.is_some() || !stop.queued.is_empty() || waited;
        if named.is_none() || stop.running {
            let _ = self.request_action(
                &link.sense_id,
                ActionName::ResponseCancel,
                json!({"call_id": b.call_id}),
            );
        }
        self.emit(
            "turn_barged_in",
            Level::Info,
            &[
                ("transport", json!(b.transport)),
                ("cancelled", json!(cancelled)),
            ],
        );
        if let Some(unseen) = stop.unseen {
            self.report_unseen(&unseen);
        }
    }
}

/// How a turn that died after standing `still` ended.
fn stood_still(still: Duration) -> TurnReply {
    TurnReply::Failed {
        retryable: true,
        outage: false,
        detail: format!(
            "the turn stood still for {} seconds with no command, helper, model request or wait under way in it",
            still.as_secs()
        ),
    }
}

/// A cancelled turn's reply is dropped: the person talked over it.
fn unless_cancelled(cancel: &CancelToken, reply: TurnReply) -> TurnReply {
    if cancel.is_cancelled() && !matches!(reply, TurnReply::Refused { .. }) {
        TurnReply::Silent
    } else {
        reply
    }
}

/// Where a message the agent sends on its own goes.
#[derive(Debug, Clone, Copy)]
pub struct Address<'a> {
    pub sense_id: &'a str,
    pub conversation_id: &'a str,
    /// The message it answers inline.
    pub in_reply_to: Option<&'a str>,
    /// Whose ask it passes on to another agent.
    pub asked_by: Option<&'a AskedBy>,
}

struct Ctx<'a> {
    /// The token of a turn that gets ready early, until its first model run has it.
    early: Option<CancelToken>,
    /// When the turn was taken up, until its first model run has it for the records.
    began: Option<Instant>,
    origin: ApprovalOrigin,
    refusal_settled: bool,
    copy_waiting: bool,
    /// What [`Host::close_mailbox`] decided: whether a send of its own stands in for the turn's
    /// answer. Not read again when it ends: the messages it took in were settled on this. `None`
    /// until then.
    peer_has_it: Option<bool>,
    link: &'a Arc<SenseLink>,
    job: &'a Job,
    session_id: String,
    sender: BoundSender,
    attempt: u32,
    /// Whether it starts from its message; otherwise it goes on from steps it saved.
    afresh: bool,
    /// What the chat was owed as the turn started, its own message apart.
    owed: Vec<OwedMessage>,
    /// Answer messages delivered so far (`out:` keys).
    sent: u32,
    /// Notices delivered so far in this attempt (`notice:` keys).
    notices: u32,
    /// What the turn asked the model, quoted to a recovery turn if it fails.
    asked: String,
    /// Keep the warning if a fresh read during clean recovery loses the owed row.
    check_imessage: bool,
    /// Whether this is the recovery turn after a failure, which is never itself recovered.
    recovering: bool,
    /// Whether the recovery turn was shown all of the turn's own message.
    own_whole: bool,
    /// Set when the recovery turn failed too.
    recovery_failed: bool,
    /// Set when the turn answered with `send_message` ([`TurnReply::Sent`]).
    wrote: bool,
    /// Set when the model chose to say nothing.
    rested: bool,
    /// Set when it only repeated what it had sent, which was held back. That isn't choosing silence:
    /// what it repeated may have been a promise, so it settles nothing.
    echoed: bool,
    /// Set when a try at owed messages answered and that isn't known to have arrived.
    unsure: bool,
    /// Whether somebody spoke over its last run.
    cut_off: bool,
    /// Whether its last run died ([`Host::watched`]).
    stalled: bool,
    /// Whether an earlier round of tries at this turn, which answers owed messages, was given up.
    again: bool,
    /// What the model is told before the turn's message (the chat's owed messages); never
    /// part of what a recovery turn quotes as the message.
    preface: Option<String>,
    /// Whether it was shown messages the chat was owed, its own apart.
    with_owed: bool,
    /// A pause held its answer, so the turn runs again at the next resume.
    put_back: bool,
    /// The chat's owed messages it was asked to answer too, by key.
    also_answers: Vec<String>,
    /// Who wrote its message and those, when that is several people.
    askers: Vec<String>,
    /// The fixed line that goes out if the turn, which has to tell somebody what happened, doesn't.
    telling: Option<String>,
    /// Whether it is such a turn, also once it is known how it ends.
    tells: bool,
    /// Whether the owner was told that this chat keeps failing, which covers this failure too.
    flagged: bool,
    /// Whether its last run ended by itself, with an answer or with none due.
    ended: bool,
}

impl Ctx<'_> {
    /// It is asked to answer the chat's `owed` messages too.
    fn owes(&mut self, owed: &[OwedMessage]) {
        let mut askers = vec![self.job.params.sender_external_id.clone()];
        let wrote = |m: &OwedMessage| {
            let who = m.payload["params"]["sender_external_id"].as_str();
            who.unwrap_or_default().to_string()
        };
        askers.extend(owed.iter().map(wrote));
        askers.sort();
        askers.dedup();
        self.askers = if askers.len() > 1 { askers } else { Vec::new() };
        self.also_answers = owed.iter().map(|m| m.inbound_key.clone()).collect();
    }
}

#[derive(Default, Clone)]
struct StreamState {
    id: Option<String>,
    buffer: String,
    direct_answer: Option<String>,
    seen: VisibleStreamSlot,
    failed: bool,
}

impl StreamState {
    fn take(&mut self) -> Self {
        let next = Self {
            seen: self.seen.clone(),
            ..Self::default()
        };
        std::mem::replace(self, next)
    }
}

type VisibleStreamSlot = Arc<Mutex<StreamDisplay>>;

#[derive(Default)]
struct StreamDisplay {
    seen: Option<DirectAnswer>,
    pending: Option<DirectAnswer>,
    uncertain: Vec<DirectAnswer>,
}

#[derive(Clone)]
struct KnownDelivery {
    source_key: String,
    receipt: Value,
    at_ms: u64,
}

/// The stream a turn's next message is written in. Each one closed before the turn's last took a
/// notice key, so their count tells them apart.
fn stream_id(ctx: &Ctx<'_>) -> String {
    format!("s-{}:{}:{}", ctx.job.key, ctx.attempt, ctx.notices)
}

const APPROVAL_EXPIRED: &str = "That approval expired, so I did nothing.";
const APPROVAL_NOT_CURRENT: &str = "That approval isn't current, so I did nothing.";
const APPROVAL_ABOVE_THEM: &str =
    "That needs someone with higher trust to approve it; I left it waiting.";
const APPROVAL_NOT_THEIRS: &str = "Only the person who asked can answer that here, or \
    `ouro-v2 approvals` on my computer; I left it waiting.";
const APPROVAL_NOT_SHOWN: &str =
    "I can't confirm yet that the approval card reached you, so I left the request waiting.";
const APPROVAL_UNCLEAR: &str = "I couldn't verify which approval card your message was replying \
    to, so I left the current request waiting. Reply again to approve or deny it.";
const APPROVAL_NEWER: &str = "A newer approval card appeared after your message was sent, so I \
    left it waiting. Reply again to approve or deny the current request.";
/// How [`which_request`] begins, when a word fits several and when it isn't its number's.
const APPROVAL_WHICH: &str =
    "I can't tell which request you mean, so I did nothing. Still waiting:\n";
const APPROVAL_MISMATCH: &str =
    "The word and the number you sent don't match, so I did nothing. Still waiting:\n";

/// Whether an answer is the host's own words. They go out under an answer's key, but the agent
/// didn't say them, and they answer nothing it was asked.
fn hosts_words(text: &str) -> bool {
    [
        APPROVAL_EXPIRED,
        APPROVAL_NOT_CURRENT,
        APPROVAL_ABOVE_THEM,
        APPROVAL_NOT_THEIRS,
        APPROVAL_NOT_SHOWN,
        APPROVAL_UNCLEAR,
        APPROVAL_NEWER,
        control::acknowledgement(ControlIntent::Pause),
        control::acknowledgement(ControlIntent::Resume),
    ]
    .contains(&text)
        || crate::runner::is_refusal_reply(text)
        || text.starts_with(APPROVAL_WHICH)
        || text.starts_with(APPROVAL_MISMATCH)
}

/// Whether `p` is words to say as written, or what the agent has to tell the owner: no turn reads it
/// as something a person wrote or a session brought.
fn is_handed(p: &InboundParams) -> bool {
    Handed::of(p).is_some() || telling::line_of(p).is_some()
}

/// What a message the agent queues in a chat keeps of the one `person` wrote there: which chat it
/// is and who they are to its sense.
fn place_of(person: &InboundParams) -> Value {
    let kept = [
        "tenant_id",
        "tenantId",
        "is_group",
        "participants",
        "chat_name",
        "peer",
        "admitted",
        "conversation_type",
        "chat_type",
        "member_id",
    ];
    let kept = kept.into_iter().filter_map(|field| {
        let value = person.transport_meta.get(field)?;
        Some((field.to_string(), value.clone()))
    });
    Value::Object(kept.collect())
}

/// The turn whose own words went out as `key`, and the message it answers.
fn answered_by(key: &str) -> Option<(&str, &str)> {
    if let Some(inbound) = side::answered_beside(key) {
        return Some((key, inbound));
    }
    let (turn, _) = key
        .strip_prefix("out:")?
        .trim_end_matches(":whole")
        .rsplit_once(':')?;
    Some((turn, ouro_arc::answers(turn)))
}

/// Why a turn whose sense went away before it ran is to run again.
const SENSE_GONE: &str = "sense disconnected";

/// The idempotency key of a turn's `n`th answer message.
fn answer_key(turn_key: &str, n: u32) -> String {
    format!("out:{turn_key}:{n}")
}

fn whole_reply_refused(transport: &str, error: &RpcError) -> bool {
    error.code != code::UNCONFIRMED
        && error.data.as_ref().is_some_and(|data| {
            data["nothing_sent"] == true
                && data["partial"] != true
                && (transport != "imessage" || data["not_sent"] != true)
        })
}

/// The idempotency key of the `n`th notice a turn's `attempt` sent.
fn notice_key(turn_key: &str, attempt: u32, n: u32) -> String {
    format!("notice:{turn_key}:{attempt}:{n}")
}

/// [`notice_key`] for one that answers nobody, such as word to the owner of another chat's
/// failure. Its own name makes the senses hold every try of it during a pause
/// ([`OutboundParams::waits_for_resume`]).
fn owner_notice_key(turn_key: &str, attempt: u32, n: u32) -> String {
    format!("{OWNER_NOTICE}{turn_key}:{attempt}:{n}")
}

/// What an [`owner_notice_key`] starts with.
const OWNER_NOTICE: &str = "owner-notice:";

/// Whether `key` is that of an [`owner_notice_key`], or of anything sent by the turn that says it
/// in the agent's own words ([`telling`]).
fn is_word_to_owner(key: &str) -> bool {
    let sent = ["out:", "notice:", "stream:"];
    let turn = sent.iter().find_map(|kind| key.strip_prefix(kind));
    key.starts_with(OWNER_NOTICE) || turn.is_some_and(|t| t.starts_with(telling::TELL_PREFIX))
}

/// The flag that pauses everything the agent sends unprompted through one sense.
fn sense_pause_flag(sense_id: &str) -> String {
    format!("paused:{sense_id}")
}

/// Why a recovered turn that was last alive before the replay window is abandoned.
const STALE_TURN_REASON: &str = "it stopped running too long ago to go on with";

/// The answers every approval card takes, to read a typed one against.
/// Whether `p` only says again what `said` said, as a yes typed twice does.
fn repeats(p: &InboundParams, said: &InboundParams) -> bool {
    p.attachments.is_empty() && p.content_blocks == said.content_blocks
}

fn typed_answers() -> ComposedUi {
    ComposedUi {
        title: String::new(),
        body: String::new(),
        facts: Vec::new(),
        actions: vec![
            UiAction {
                id: "approve".into(),
                label: "Approve".into(),
                style: UiStyle::Primary,
                approval_digest: None,
            },
            UiAction {
                id: "deny".into(),
                label: "Deny".into(),
                style: UiStyle::Destructive,
                approval_digest: None,
            },
        ],
    }
}

/// Whether an inline reply stays part of one ongoing conversation: the turn joins the
/// conversation's session and the model is told which message it replies to.
fn unified_threads(transport: &str) -> bool {
    ouro_arc::UNIFIED_THREAD_TRANSPORTS.contains(&transport)
}

/// The message an inline reply answers, as the sense reported it or the host recalled it.
struct Quote {
    author: QuoteAuthor,
    /// One line of what it said (see [`snippet`]), never blank.
    text: String,
}

enum QuoteAuthor {
    /// The agent's own message.
    Agent,
    /// A message from someone on the transport, by their external id.
    Sender(String),
    /// The sense knows what it said but not who said it.
    Unknown,
}

/// Whether a message's words have a heading that says where its answer goes
/// (`Host::heading_with_address`). A message run again says when it was sent above it.
fn gives_address(words: &str) -> bool {
    words
        .lines()
        .any(|line| is_heading(line) && line.ends_with("}]"))
}

/// The id of the message an inbound replies to: the sense's `transport_meta.reply_to`, else,
/// on a unified-thread transport, the thread it was sent in.
fn reply_target(p: &InboundParams) -> Option<String> {
    let named = p
        .transport_meta
        .get("reply_to")
        .and_then(|r| r.get("message_id"))
        .and_then(id_text);
    named.or_else(|| {
        let tid = p
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())?;
        unified_threads(&p.transport).then(|| tid.to_string())
    })
}

/// A message id as text: senses report them as strings or numbers.
fn id_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn attachment_label(a: &AttachmentRef) -> String {
    match a.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => format!("[attachment: {name}]"),
        None => "[attachment]".into(),
    }
}

/// One line of at most [`QUOTE_SNIPPET_CHARS`] characters, cut with an ellipsis; `None` when
/// there is nothing to quote.
pub fn snippet(raw: &str) -> Option<String> {
    let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= QUOTE_SNIPPET_CHARS {
        return Some(line);
    }
    let cut: String = line.chars().take(QUOTE_SNIPPET_CHARS).collect();
    Some(format!("{}\u{2026}", cut.trim_end()))
}

/// A SQL string literal: quotes doubled, so any value reads as data.
fn sql_text(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "''"))
}

fn receipt_message_id(v: &Value, fallback: &str) -> String {
    v.get("external_message_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn matches_reply(job: &Job, id: &str) -> bool {
    match job
        .params
        .transport_meta
        .get("message_id")
        .and_then(id_text)
    {
        Some(message_id) => message_id == id,
        None => job.params.idempotency_key == id,
    }
}

fn fresh_receipt(mut receipt: Value) -> Value {
    // Only an engine-created alias can preserve an earlier observed delivery time.
    if let Some(receipt) = receipt.as_object_mut() {
        receipt.remove("_ouro_delivered_at_ms");
    }
    receipt
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The most characters of a call's arguments one message shows.
const MAX_CARD_ARGUMENTS: usize = 1500;

/// What is said above arguments from `redact_json` that hide a secret.
fn hidden_note(json: &str) -> &'static str {
    match json.contains("[REDACTED:") {
        true => "Parts that look like secrets are hidden.\n\n",
        false => "",
    }
}

/// Arguments from `redact_json`, all of them, in code blocks so no channel reads a command as
/// formatting: what goes in the request for a yes, and what goes before it. When they are too
/// long for it they go in messages before it, each short enough that no sense splits it, and it
/// says so.
fn whole_arguments(json: &str) -> (Vec<String>, String) {
    let shown: Vec<char> = json.chars().collect();
    if shown.len() <= MAX_CARD_ARGUMENTS {
        let said = format!("{}```\n{json}\n```", hidden_note(json));
        return (Vec::new(), said);
    }
    let parts = shown.chunks(MAX_CARD_ARGUMENTS);
    let count = parts.len();
    let messages = (parts.enumerate())
        .map(|(nth, part)| {
            format!(
                "Part {} of {count} of what waits for a yes to run:\n\n```\n{}\n```",
                nth + 1,
                part.iter().collect::<String>()
            )
        })
        .collect();
    let said = format!(
        "{}What it would run is in the {count} parts above. If you can't see every part, don't \
         approve it.",
        hidden_note(json)
    );
    (messages, said)
}

/// The trust a person needs to approve `p`. Nobody has `Own` trust, so in a chat it is Family.
fn trust_to_approve(p: &ApprovalPrompt) -> Trust {
    match p.min_trust {
        Trust::Own => Trust::Family,
        level => level,
    }
}

fn approval_card(p: &ApprovalPrompt, arguments: &str, in_a_group: bool) -> ComposedUi {
    let needs = trust_to_approve(p);
    ComposedUi {
        title: "Approval needed".into(),
        body: format!("{}\n\n{arguments}", p.summary),
        facts: vec![UiFact {
            label: "Approval needs".into(),
            value: match in_a_group {
                true => format!("{}, from the person who asked", needs.at_least()),
                false => needs.at_least(),
            },
        }],
        actions: vec![
            UiAction {
                id: "approve".into(),
                label: "Approve".into(),
                style: UiStyle::Primary,
                approval_digest: Some(p.digest.clone()),
            },
            UiAction {
                id: "deny".into(),
                label: "Deny".into(),
                style: UiStyle::Destructive,
                approval_digest: Some(p.digest.clone()),
            },
        ],
    }
}

/// How every [`carry_on_note`] starts.
pub const CARRY_ON: [&str; 3] = [
    "[approved earlier: ",
    "[denied earlier: ",
    "[approval expired earlier: ",
];

/// The turn text that carries a session on after its approval was spent: what was decided,
/// its truthful execution disposition, and that the reply to it was cut off.
fn carry_on_note(a: &Approved, disposition: Option<ResumedDisposition>) -> String {
    // Never infer `Executed` when disposition is absent: fail safe to `InterruptedUnknown` for
    // approved steps so legacy or cross-process recoveries never tell the model it ran without
    // durable confirmation.
    let effective = disposition.unwrap_or(if a.approved {
        ResumedDisposition::InterruptedUnknown
    } else {
        ResumedDisposition::Denied
    });
    match effective {
        ResumedDisposition::Executed => format!(
            "{}{}. It ran, as above, but you were cut off before you finished \
             replying: finish now, without running it again.]",
            CARRY_ON[0], a.summary
        ),
        ResumedDisposition::Denied => format!(
            "{}{}. It did not run, and you were cut off before you finished \
             replying: finish now.]",
            // Approved, it may still have been stopped by what was said since.
            CARRY_ON[usize::from(!a.approved)],
            a.summary
        ),
        ResumedDisposition::Cancelled => format!(
            "{}{}. It was cancelled before running, so it did not execute, and \
             you were cut off before you finished replying: inform the user or ask before \
             trying again, and finish now.]",
            CARRY_ON[0], a.summary
        ),
        ResumedDisposition::InterruptedUnknown => format!(
            "{}{}. Execution was interrupted mid-flight or could not be \
             confirmed, so its real-world outcome is unknown (see any interrupted tool result \
             above). Do not assume it succeeded and do not blindly re-run it without checking \
             state or confirming with the user; finish replying now.]",
            CARRY_ON[0], a.summary
        ),
        ResumedDisposition::Expired => format!(
            "{}{}. It timed out before running, and you were cut off \
             before you finished replying: inform the user and finish now.]",
            CARRY_ON[2], a.summary
        ),
        ResumedDisposition::Failed => format!(
            "{}{}. It ran and failed (see the error tool result above). Do not \
             assume it succeeded; explain the failure and finish replying now.]",
            CARRY_ON[0], a.summary
        ),
    }
}

/// The tenant a plugin reported in `transport_meta`; evidence only, used to narrow identity matches.
pub fn tenant_of(p: &InboundParams) -> Option<&str> {
    p.transport_meta
        .get("tenant_id")
        .or_else(|| p.transport_meta.get("tenantId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod card_tests {
    use super::*;

    #[test]
    fn the_hosts_notes_are_no_words_of_the_person() {
        for start in [YOUR_REPLY, YOUR_SEND, SENT_TWICE] {
            let text = format!("{start}may not have arrived.]\n[message m1]\nlunch?");
            assert_eq!(split_headings(&text), (vec!["m1".into()], "lunch?".into()));
        }
    }

    /// Between a dead turn's close and its next start, it is both the turn and first in the queue.
    #[test]
    fn a_stop_as_a_dead_turn_is_put_back_ends_it_and_leaves_the_next_message() {
        let job = |key: &str| Job {
            sense_id: "chat".into(),
            key: key.into(),
            params: InboundParams {
                idempotency_key: key.into(),
                transport: "chat-dm".into(),
                conversation_id: "c1".into(),
                thread_id: None,
                sender_external_id: "sam".into(),
                sent_at: 0,
                content_blocks: Vec::new(),
                attachments: Vec::new(),
                transport_meta: Value::Null,
            },
            steer: None,
            handoff_submission: None,
            waited: None,
            marked: false,
            saved: false,
            told: false,
            files: Vec::new(),
            burst: None,
            at: Instant::now(),
            bound_approval: IngressApprovalContext::NoneOpen,
            ask: None,
            came_from: None,
            left: None,
            ask_again: false,
            unknown: false,
            overheard: None,
        };
        let mut conv = Conv::new(&job("m1"), "chat-dm:c1", 0);
        conv.queue.push_back(job("m2"));
        conv.turn.goes_on = true;
        conv.close();
        conv.go_on();

        let stopped = conv.stop("m1");
        assert!(stopped.running && stopped.queued.is_empty());
        assert!(conv.turn.stopped && !conv.turn.stopped_late());
        let waiting: Vec<_> = conv.queue.iter().map(|job| job.key.as_str()).collect();
        assert_eq!(waiting, ["m1", "m2"], "it goes on, cancelled, and then m2");
    }

    #[test]
    fn a_message_two_recoveries_plan_waits_once_until_it_is_back_whichever_ends_first() {
        let mut returning = Returning::default();
        let (a, b) = (returning.begin(), returning.begin());
        for by in [a, b] {
            let theirs = returning.0.get_mut(&by).unwrap();
            theirs.insert("m1".into(), "chat".into());
            theirs.insert("m2".into(), "chat".into());
        }
        assert_eq!(returning.all().len(), 2, "each counts once");
        returning.0.remove(&a);
        assert_eq!(returning.all().len(), 2, "the other still brings them back");
        let c = returning.begin();
        assert!(c != b);
        returning.settled("m1");
        assert_eq!(returning.all().len(), 1, "back in, for every recovery");
        returning.0.remove(&b);
        assert!(returning.all().is_empty());
    }

    #[test]
    fn a_message_gets_a_sends_time_for_each_file() {
        let files = |n: usize, bytes: u64| {
            let file = AttachmentRef {
                handle: "h".into(),
                mime: "image/png".into(),
                bytes,
                name: None,
                path: None,
            };
            vec![file; n]
        };
        assert_eq!(receipt_timeout("a2a", &[]), SEND_TIMEOUT);
        assert_eq!(receipt_timeout("imessage", &files(1, 9)), SEND_TIMEOUT);
        assert_eq!(
            receipt_timeout("imessage", &files(12, 9)),
            SEND_TIMEOUT * 12
        );
        assert!(receipt_timeout("a2a", &files(1, 9)) >= SEND_TIMEOUT * 2);
        assert_eq!(receipt_timeout("teams", &[]), SEND_TIMEOUT);
        assert_eq!(receipt_timeout("teams", &files(2, 9)), SEND_TIMEOUT * 5);
        // The last part of a text starts up to 30 s in, and may take 30 s itself.
        assert!(receipt_timeout("telegram", &[]) > Duration::from_secs(60));
        // 20 MB at 2 Mbps takes 80 s, and a picture may go twice.
        let twice = Duration::from_secs(160);
        assert!(receipt_timeout("telegram", &files(1, 20_000_000)) > twice);
        assert!(receipt_timeout("telegram", &files(3, 20_000_000)) > twice * 3);
    }

    #[test]
    fn a_card_names_a_trust_a_person_can_have() {
        let prompt = ApprovalPrompt {
            checkpoint_id: "c1".into(),
            digest: "d1".into(),
            summary: "Pay Robin".into(),
            min_trust: Trust::Own,
            expires_at_ms: u64::MAX,
        };
        let card = approval_card(&prompt, "", false);
        assert_eq!(card.facts[0].value, "Family trust");
    }

    #[test]
    fn a_card_shows_the_arguments_as_they_are() {
        let json = r#"{"command":"rm -rf *_old* && echo `date`"}"#;
        assert_eq!(whole_arguments(json), (vec![], format!("```\n{json}\n```")));
    }

    #[test]
    fn a_hidden_secret_is_said_and_hides_nothing_else() {
        let redactor = SecretRedactor::new();
        redactor.add_vault_value("pass\"word\nline two");
        let call = serde_json::json!({"command":
            "curl https://x.test/?token=abcdef\nrm -rf ~/a; echo 'pass\"word\nline two' | wc"});
        assert_eq!(
            whole_arguments(&redactor.redact_json(&call)).1,
            "Parts that look like secrets are hidden.\n\n```\n{\"command\":\"curl \
             https://x.test/?token=[REDACTED:url-token]\\nrm -rf ~/a; echo \
             '[REDACTED:vault]' | wc\"}\n```"
        );
        let chained = serde_json::json!("https://x.test/?key=a;rm${IFS}-rf");
        assert!(redactor.redact_json(&chained).contains(";rm${IFS}-rf"));
    }

    #[test]
    fn a_long_request_shows_every_character_in_messages_no_sense_splits() {
        let json = format!("{{\"to\":\"[REDACTED:vault]{}é\"}}", "x".repeat(5000));
        let (messages, said) = whole_arguments(&json);
        let shown: String = (messages.iter())
            .map(|m| m.split("```").nth(1).unwrap().trim_matches('\n'))
            .collect();
        assert_eq!(shown, json);
        assert!(messages[1].starts_with("Part 2 of 4 of what waits"));
        assert!(messages.iter().all(|m| m.chars().count() < 2000));
        assert!(said.starts_with("Parts that look like secrets are hidden."));
    }
}
