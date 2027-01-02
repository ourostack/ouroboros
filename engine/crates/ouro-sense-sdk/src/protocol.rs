//! Sense Protocol v1 wire types (RFC 0001 section 6).
//!
//! JSON-RPC 2.0, one UTF-8 frame per line. Plugins never declare a trust ceiling or a friend
//! identity: the handshake and inbound frames carry only evidence (a transport id and the
//! sender's external id) that the host maps through its own configuration.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const PROTOCOL_VERSION: &str = "1.0";

/// The A2A HTTP receiver's default per-source budget, shared with the host's retry pacer.
/// 60 a minute: set 12-08 with the first v2 A2A sense (586e70323), which gives no reason;
/// a guess, not measured.
pub const A2A_REQUESTS: u32 = 60;
pub const A2A_WINDOW_MS: u64 = 60_000;

pub mod method {
    pub const HANDSHAKE: &str = "sense.handshake";
    pub const HEALTH: &str = "sense.health";
    pub const SHUTDOWN: &str = "sense.shutdown";
    pub const INBOUND: &str = "sense.inbound";
    pub const OUTBOUND: &str = "sense.outbound";
    /// A verified retry, never an instruction to start a send with no local record.
    /// A distinct method keeps older plugins from treating it as a fresh message.
    pub const RECOVER_OUTBOUND: &str = "sense.outbound.recover";
    /// Check the original send only. Unlike recovery this must never post a missing part.
    pub const OUTBOUND_RECEIPT: &str = "sense.outbound.receipt";
    pub const A2A_INBOUND_STATUS: &str = "sense.a2a.inbound_status";
    pub const A2A_SENT_STATUS: &str = "sense.a2a.sent_status";
    pub const TYPING: &str = "sense.typing";
    pub const REACTION: &str = "sense.reaction";
    pub const MEDIA_UPLOAD: &str = "sense.media.upload";
    pub const MEDIA_DOWNLOAD: &str = "sense.media.download";
    pub const PAUSE: &str = "sense.pause";
    pub const ACTION_REQUEST: &str = "sense.action.request";
    pub const ACTION_RESULT: &str = "sense.action.result";
    pub const ACTION_CANCEL: &str = "sense.action.cancel";
    pub const ACTION_AUTHORIZE: &str = "sense.action.authorize";
    pub const BARGE_IN: &str = "sense.barge_in";
    /// Host asks the plugin to prove, live, that it can reach its service (`doctor --probe`).
    pub const PROBE: &str = "sense.probe";
    /// Host asks the plugin to put right its own wiring to its service, such as a webhook the
    /// service no longer calls (`doctor --fix`).
    pub const REPAIR: &str = "sense.repair";
    /// Host asks whether a chat shows a message from the agent itself after a time, whichever
    /// machine sent it.
    pub const ANSWERED: &str = "sense.answered";
    /// Host tells the plugin that it goes on with a chat the plugin on another machine was given.
    pub const TAKE_OVER: &str = "sense.take_over";
}

/// What a sense with no live test says to `sense.probe`. One that has a test but can't run it yet
/// says something else.
pub const NO_PROBE: &str = "no round trip to try";

/// JSON-RPC error codes used by the protocol.
pub mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    /// The plugin did not present a valid bearer token for its sense id.
    pub const UNAUTHENTICATED: i64 = -32001;
    /// The frame named a transport, sender scope or field the plugin may not use.
    pub const FORBIDDEN: i64 = -32002;
    /// Replay, wrong nonce or out-of-order sequence on a host frame.
    pub const REPLAY: i64 = -32003;
    /// The plugin did not declare the capability the request needs.
    pub const UNSUPPORTED: i64 = -32004;
    /// Delivery failed but may succeed on retry.
    pub const RETRYABLE: i64 = -32010;
    /// Delivery failed and a retry cannot help.
    pub const TERMINAL: i64 = -32011;
    /// The host has no credit left; retry after an ack frees one.
    pub const BACKPRESSURE: i64 = -32012;
    /// An earlier try may have been delivered and the sense cannot find out, so sending again
    /// could show the person the same message twice.
    pub const UNCONFIRMED: i64 = -32013;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Says that no try at this message has shown the person any of it, so new words can't tell
    /// them twice. Without it the host takes a failed send for one that may have arrived.
    pub fn nothing_sent(self) -> Self {
        self.with("nothing_sent", true)
    }

    /// Says that the person may have some of this message, from this try or an earlier one. A
    /// refusal of the rest otherwise reads as if nothing was sent.
    pub fn may_have_arrived(self) -> Self {
        self.with("may_have_arrived", true)
    }

    fn with(mut self, name: &str, value: bool) -> Self {
        let mut data = match self.data.take() {
            Some(Value::Object(data)) => data,
            _ => serde_json::Map::new(),
        };
        data.insert(name.into(), Value::Bool(value));
        self.data = Some(Value::Object(data));
        self
    }

    pub fn is_nothing_sent(&self) -> bool {
        (self.data.as_ref()).is_some_and(|data| data["nothing_sent"] == true)
    }

    pub fn is_retryable(&self) -> bool {
        self.code == code::RETRYABLE || self.code == code::BACKPRESSURE
    }

    /// The sense is paused, and nothing of this message ever left it.
    pub fn paused(message: impl Into<String>) -> Self {
        Self {
            code: code::RETRYABLE,
            message: message.into(),
            data: Some(json!({"reason": "paused"})),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.code == code::RETRYABLE
            && self
                .data
                .as_ref()
                .is_some_and(|data| data["reason"] == "paused")
    }

    /// A correlated A2A refusal of the entire message, not a retry hint or a transport error.
    pub fn is_whole_peer_busy(&self) -> bool {
        self.code == code::RETRYABLE
            && self.data.as_ref().is_some_and(|data| {
                data == &serde_json::json!({"verdict": "refused", "peer_code": code::BACKPRESSURE,
                "whole_message": true})
            })
    }

    /// The same key may go again: they were busy, this try certainly didn't deliver the message,
    /// or the sense says a repeat is safe. No word on it is not proof.
    pub fn may_go_again(&self) -> bool {
        self.is_whole_peer_busy()
            || (self.data.as_ref()).is_some_and(|data| {
                data["may_have_arrived"] == false || data[SAME_KEY_RETRY] == true
            })
    }

    pub fn is_arrival_possible(&self) -> bool {
        (self.data.as_ref()).is_some_and(|data| data["may_have_arrived"] == true)
    }

    /// Voice knows the call ended and no attempt at this reply was ever spoken.
    pub fn call_ended() -> Self {
        Self {
            code: code::TERMINAL,
            message: "The call ended before the reply could be spoken.".into(),
            data: Some(json!({"reason": "call_ended"})),
        }
    }

    pub fn is_call_ended(&self) -> bool {
        self.code == code::TERMINAL
            && self
                .data
                .as_ref()
                .is_some_and(|data| data["reason"] == "call_ended")
    }

    /// Said instead of starting a send so late that the host would call it failed while it goes.
    pub fn too_late() -> Self {
        let mut e = Self::new(
            code::RETRYABLE,
            "it waited too long behind an earlier message to this chat, so it wasn't sent",
        );
        e.data = Some(serde_json::json!({"nothing_sent": true, "too_late": true}));
        e
    }

    /// Whether this is [`Self::too_late`]: the sense never began the send, so it has no record of it.
    pub fn is_too_late(&self) -> bool {
        self.data.as_ref().is_some_and(|d| d["too_late"] == true)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// One JSON-RPC frame, classified.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Request {
        id: u64,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: u64,
        outcome: Result<Value, RpcError>,
    },
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum FrameError {
    #[error("frame is not valid JSON: {0}")]
    Json(String),
    #[error("frame is not a JSON-RPC 2.0 message: {0}")]
    Shape(&'static str),
}

impl Frame {
    pub fn request(id: u64, method: &str, params: &impl Serialize) -> Frame {
        Frame::Request {
            id,
            method: method.into(),
            params: to_value(params),
        }
    }

    pub fn notification(method: &str, params: &impl Serialize) -> Frame {
        Frame::Notification {
            method: method.into(),
            params: to_value(params),
        }
    }

    pub fn ok(id: u64, result: &impl Serialize) -> Frame {
        Frame::Response {
            id,
            outcome: Ok(to_value(result)),
        }
    }

    pub fn err(id: u64, error: RpcError) -> Frame {
        Frame::Response {
            id,
            outcome: Err(error),
        }
    }

    pub fn to_line(&self) -> String {
        let value = match self {
            Frame::Request { id, method, params } => {
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
            }
            Frame::Notification { method, params } => {
                json!({"jsonrpc": "2.0", "method": method, "params": params})
            }
            Frame::Response {
                id,
                outcome: Ok(result),
            } => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Frame::Response {
                id,
                outcome: Err(error),
            } => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        value.to_string()
    }

    pub fn parse(line: &str) -> Result<Frame, FrameError> {
        let value: Value =
            serde_json::from_str(line).map_err(|e| FrameError::Json(e.to_string()))?;
        let obj = value
            .as_object()
            .ok_or(FrameError::Shape("frame must be an object"))?;
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(FrameError::Shape("jsonrpc must be \"2.0\""));
        }
        let id = obj.get("id").and_then(Value::as_u64);
        let method = obj.get("method").and_then(Value::as_str);
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        match (id, method) {
            (Some(id), Some(method)) => Ok(Frame::Request {
                id,
                method: method.into(),
                params,
            }),
            (None, Some(method)) => Ok(Frame::Notification {
                method: method.into(),
                params,
            }),
            (Some(id), None) => {
                if let Some(error) = obj.get("error") {
                    let error: RpcError = serde_json::from_value(error.clone())
                        .map_err(|e| FrameError::Json(e.to_string()))?;
                    Ok(Frame::Response {
                        id,
                        outcome: Err(error),
                    })
                } else if let Some(result) = obj.get("result") {
                    Ok(Frame::Response {
                        id,
                        outcome: Ok(result.clone()),
                    })
                } else {
                    Err(FrameError::Shape("response needs result or error"))
                }
            }
            (None, None) => Err(FrameError::Shape("frame has neither id nor method")),
        }
    }
}

fn to_value(v: &impl Serialize) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// Capabilities a plugin declares; closed set, gates which host frames the plugin accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    #[serde(default)]
    pub threading: bool,
    #[serde(default)]
    pub typing: bool,
    #[serde(default)]
    pub reactions: bool,
    #[serde(default)]
    pub streaming_edits: bool,
    #[serde(default)]
    pub media_upload: bool,
    #[serde(default)]
    pub voice_realtime: bool,
    #[serde(default)]
    pub composed_ui: bool,
    /// Closed `action` names this plugin can execute (for example `channel.edit`).
    #[serde(default)]
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandshakeParams {
    pub sense_id: String,
    pub protocol_version: String,
    pub capabilities: Capabilities,
    pub max_inflight: u32,
    /// Per-plugin bearer credential issued by `ouro connect`; never a trust claim.
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub max_inflight: u32,
    pub max_frame_bytes: u32,
    pub max_media_bytes: u64,
    pub heartbeat_interval_ms: u64,
}

/// How many heartbeat intervals either end may send nothing before the other drops the link
/// (60 s at the default 15 s heartbeat).
pub const SILENT_BEATS: u32 = 4;

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_inflight: 16,
            max_frame_bytes: 1024 * 1024,
            max_media_bytes: 25 * 1024 * 1024,
            heartbeat_interval_ms: 15_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeResult {
    pub agent_id: String,
    pub session_nonce: String,
    pub limits: Limits,
    /// The non-LLM pause switch was already engaged when the plugin connected.
    #[serde(default)]
    pub paused: bool,
    /// The host separates recovery requests from first sends for this connection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outbound_recovery: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    NeedsConfig,
    Ready,
    Running,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthReport {
    pub status: HealthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub inflight: u32,
    #[serde(default)]
    pub counters: std::collections::BTreeMap<String, u64>,
    /// The actions it offers that macOS withholds from it now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cannot: Vec<String>,
    /// The addresses people reach its account at. Empty from a sense that can't tell.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
    /// How many live conversations a restart would end for good, such as phone calls.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub live: usize,
    /// The git commit the sense binary was built from; empty from a sense built before this.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub commit: String,
    /// Which source it was built from (`ouro_core::build::code`); empty when that isn't known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Set beside [`HostMeta`] on what starts a send: a send whose turn in its chat's line comes later
/// than this many ms after it arrived is refused, not started.
pub const START_WITHIN: &str = "start_within_ms";

/// Replay protection carried by every host-to-plugin frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostMeta {
    pub nonce: String,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    /// A reaction to an earlier message, reported as evidence.
    Reaction {
        target_external_id: String,
        name: String,
    },
    /// An answer to a digest-bound approval prompt rendered earlier.
    ApprovalAnswer {
        request_id: String,
        digest: String,
        decision: Decision,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Granted,
    Denied,
}

/// `attachment:<source>:<id>` handle plus metadata; bytes travel by path, never in a frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub handle: String,
    pub mime: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Local staged path the plugin wrote the original to (under the plugin's staging root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboundParams {
    pub idempotency_key: String,
    /// The configured transport this event arrived on (for example `teams`, `ahp`).
    pub transport: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// Evidence only; the host maps `(transport, sender_external_id)` to a friend.
    pub sender_external_id: String,
    pub sent_at: u64,
    pub content_blocks: Vec<ContentBlock>,
    #[serde(default)]
    pub attachments: Vec<AttachmentRef>,
    #[serde(default)]
    pub transport_meta: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundAck {
    /// False for a stranger's message: the host journaled it, and no turn will answer it.
    pub accepted: bool,
    pub duplicate: bool,
    /// Journal sequence for a fresh event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

/// Ouro Composed UI: one declaration the host renders natively or as mobile-safe text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComposedUi {
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub facts: Vec<UiFact>,
    #[serde(default)]
    pub actions: Vec<UiAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiFact {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiAction {
    pub id: String,
    pub label: String,
    pub style: UiStyle,
    /// Set on approval actions: the digest the answer must echo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_digest: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiStyle {
    Primary,
    Secondary,
    Destructive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundKind {
    /// A finalized message.
    Message,
    /// The first chunk of a streamed reply; the plugin returns the message id to edit.
    StreamStart,
    /// A throttled edit of the streamed reply, carrying the full text so far.
    StreamUpdate,
    /// The final text of the streamed reply; always sent, so a stream never strands.
    StreamFinal,
}

/// Whose ask a message to another agent passes on, as the agent that sends it says. The one that
/// gets it counts the message at that person's trust when it is below the sending agent's own.
/// Only a missing one leaves the sending agent's trust as it is: a `trust` that is missing or
/// names no level is a friend's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedBy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// How far the sending agent trusts them: a trust level's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<String>,
    /// The transport they asked on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
    /// The id of the message they asked in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The sending agent's own reference for who asked and where: random, and the same each time,
    /// so the asks of two people it doesn't name are still told apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub who: Option<String>,
}

impl AskedBy {
    /// Starts the reference the agent that gets a message makes for somebody the message gives
    /// neither a reference nor a name. It is that agent's own, and never sent.
    const UNSAID: &str = "unsaid:";

    /// This, with somebody it says nothing of told apart by the message that asked, `key`.
    pub fn known_by(mut self, key: &str) -> Self {
        if self.who.is_none() && self.name.is_none() {
            self.who = Some(format!("{}{key}", Self::UNSAID));
        }
        self
    }

    /// This, as the agent that passed it on said it.
    pub fn sendable(mut self) -> Self {
        self.who = self.who.filter(|who| !who.starts_with(Self::UNSAID));
        self
    }

    /// What `value`, which another agent sent, says. One that can't be read still says somebody
    /// asked.
    pub fn read(value: &serde_json::Value) -> Option<Self> {
        let said = |key: &str| {
            let said = value[key].as_str().map(str::trim);
            said.filter(|s| !s.is_empty()).map(String::from)
        };
        (!value.is_null()).then(|| Self {
            name: said("name"),
            trust: said("trust"),
            chat: said("chat"),
            message: said("message"),
            who: said("who"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboundParams {
    #[serde(flatten)]
    pub meta: HostMeta,
    pub idempotency_key: String,
    pub transport: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// The platform id of one message in this conversation to answer inline (an iMessage inline
    /// reply, a Telegram quoted reply, a Teams chat reply). `None` sends the message top-level;
    /// a sense without inline replies ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    pub kind: OutboundKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composed_ui: Option<ComposedUi>,
    #[serde(default)]
    pub attachments: Vec<AttachmentRef>,
    /// Whose ask it passes on, for a sense that reaches another agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<AskedBy>,
}

impl OutboundParams {
    /// Whether a pause holds this. A paused agent still answers whoever writes to it, so its
    /// turns' answers, notices and streamed text go out. What it starts itself waits for the
    /// resume (word to its owner of another chat's failure too, `owner-notice:`, and the turn
    /// that says it, `tell:`), and so does its answer to messages owed from before (`owed:`), which
    /// nobody is waiting at the keyboard for.
    pub fn waits_for_resume(&self) -> bool {
        !["out:", "notice:", "stream:"]
            .iter()
            .filter_map(|kind| self.idempotency_key.strip_prefix(kind))
            .any(|turn| !turn.starts_with("owed:") && !turn.starts_with("tell:"))
    }
}

/// Parameters of [`method::TAKE_OVER`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TakeOverParams {
    pub transport: String,
    pub conversation_id: String,
    /// Where the chat is reached, as the other machine's plugin gave it with the message.
    pub route: Value,
    /// The stream the host writes its first words in.
    pub stream_id: String,
    /// The message the other machine had begun to write, which that stream goes on with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReceipt {
    pub external_message_id: String,
    /// When it was delivered, or [`DELIVERY_UNCONFIRMED`].
    pub delivered_at: u64,
    /// The ids of its other files and parts, when it went out as several messages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_message_ids: Vec<String>,
}

/// The `delivered_at` of a message its service took but hasn't said it delivered. It went, so it
/// is never sent again.
pub const DELIVERY_UNCONFIRMED: u64 = 0;

/// A2A receipts name the route in the external id. Keep the text-only outcome there
/// too so a journal replay returns the same answer, even after the peer upgrades.
pub const A2A_TEXT_ONLY_PREFIX: &str = "a2a-text-only:";

/// In an a2a send's error data: the message may have arrived, but the peer turned this try away,
/// so sending it again under the same key is safe.
pub const SAME_KEY_RETRY: &str = "same_key_retry";

/// Which hop acknowledged an A2A send; neither hop reports that a turn finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum A2aSubmission {
    Receiver,
    Relay,
}

impl A2aSubmission {
    pub fn from_receipt(id: &str) -> Option<(Self, &str)> {
        let id = id.strip_prefix(A2A_TEXT_ONLY_PREFIX).unwrap_or(id);
        let (route, key) = id.split_once(':')?;
        if key.is_empty() {
            return None;
        }
        let submission = match route {
            "direct" => Self::Receiver,
            "relay" => Self::Relay,
            _ => return None,
        };
        Some((submission, key))
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Receiver => "receiver_accepted",
            Self::Relay => "relay_queued",
        }
    }
}

/// One verified sender and the binding id of one received message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A2aInboundStatusParams {
    pub sender_did: String,
    pub message_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum A2aMessageState {
    Waiting,
    Running,
    Completed,
    Abandoned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A2aMessageStatus {
    pub state: A2aMessageState,
    pub attempts: u32,
    /// Age at observation, by the receiving daemon's clock; not a time-to-completion.
    pub elapsed_since_received_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypingState {
    Start,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypingParams {
    #[serde(flatten)]
    pub meta: HostMeta,
    pub transport: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub state: TypingState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReactionParams {
    #[serde(flatten)]
    pub meta: HostMeta,
    pub idempotency_key: String,
    pub transport: String,
    pub conversation_id: String,
    pub target_external_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PauseParams {
    #[serde(flatten)]
    pub meta: HostMeta,
    pub paused: bool,
}

/// The host's answer to a sense's heartbeat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeartbeatAnswer {
    #[serde(flatten)]
    pub meta: HostMeta,
    /// The agent's model provider refuses its sign-in, so messages are taken in and go
    /// unanswered. A host too old to say leaves it out.
    #[serde(default)]
    pub model_login_rejected: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShutdownParams {
    #[serde(flatten)]
    pub meta: HostMeta,
    pub reason: String,
    pub grace_ms: u64,
}

/// Closed set of call-control and channel actions the host may request (RFC section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionName {
    #[serde(rename = "voice_pass")]
    VoicePass,
    #[serde(rename = "voice_send_dtmf")]
    VoiceSendDtmf,
    #[serde(rename = "voice_end_call")]
    VoiceEndCall,
    #[serde(rename = "voice_place_call")]
    VoicePlaceCall,
    /// Waits for news of a call the voice holds by itself: a question for the agent, or its end.
    #[serde(rename = "voice_follow")]
    VoiceFollow,
    #[serde(rename = "response.cancel")]
    ResponseCancel,
    #[serde(rename = "channel.react")]
    ChannelReact,
    #[serde(rename = "channel.edit")]
    ChannelEdit,
    #[serde(rename = "channel.delete")]
    ChannelDelete,
    #[serde(rename = "channel.pin")]
    ChannelPin,
    #[serde(rename = "person.locate")]
    PersonLocate,
    /// Whether `sender`, who wrote in `conversation_id`, belongs to who runs the channel:
    /// `{"known": bool}`. A sense that only knows who brought them into a group says that instead,
    /// as an address in `added_by`, and the host decides what it is worth.
    #[serde(rename = "person.vouch")]
    PersonVouch,
    /// Everybody in the chat `conversation_id`, as its app has it now:
    /// `{"people": [{"account": "...", "joined_at_ms": 0, "name": "...", "tenant_id": "..."}]}`,
    /// all but the account only if known. The agent's own accounts are left out when the sense
    /// knows them. A sense that can't name every one of the others answers with an error.
    #[serde(rename = "place.people")]
    PlacePeople,
    /// Lets a mail sender in or turns them away: `{"changed": bool}`.
    #[serde(rename = "mail.decide_sender")]
    MailDecideSender,
}

impl ActionName {
    pub fn as_str(self) -> &'static str {
        match self {
            ActionName::VoicePass => "voice_pass",
            ActionName::VoiceSendDtmf => "voice_send_dtmf",
            ActionName::VoiceEndCall => "voice_end_call",
            ActionName::VoicePlaceCall => "voice_place_call",
            ActionName::VoiceFollow => "voice_follow",
            ActionName::ResponseCancel => "response.cancel",
            ActionName::ChannelReact => "channel.react",
            ActionName::ChannelEdit => "channel.edit",
            ActionName::ChannelDelete => "channel.delete",
            ActionName::ChannelPin => "channel.pin",
            ActionName::PersonLocate => "person.locate",
            ActionName::PersonVouch => "person.vouch",
            ActionName::PlacePeople => "place.people",
            ActionName::MailDecideSender => "mail.decide_sender",
        }
    }

    /// Consequential actions only run after a matching `granted` authorization frame.
    pub fn needs_authorization(self) -> bool {
        matches!(
            self,
            ActionName::VoicePass | ActionName::VoiceEndCall | ActionName::ChannelDelete
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    #[serde(flatten)]
    pub meta: HostMeta,
    pub request_id: String,
    pub action: ActionName,
    #[serde(default)]
    pub args: Value,
    /// Absolute deadline in milliseconds since the Unix epoch.
    pub deadline: u64,
}

impl ActionRequest {
    /// Digest an approval must be bound to: action plus canonical args.
    pub fn digest(&self) -> String {
        action_digest(self.action, &self.args)
    }
}

pub fn action_digest(action: ActionName, args: &Value) -> String {
    let mut h = Sha256::new();
    h.update(action.as_str().as_bytes());
    h.update([0]);
    h.update(canonical_json(args).as_bytes());
    hex(&h.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Key-sorted JSON so a digest does not depend on field order.
pub fn canonical_json(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        Value::String(k.clone()),
                        canonical_json(&m[k.as_str()])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => {
            let parts: Vec<String> = a.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Ok,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    pub request_id: String,
    pub status: ActionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl ActionResult {
    pub fn ok(request_id: &str, result: Value) -> Self {
        Self {
            request_id: request_id.into(),
            status: ActionStatus::Ok,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(request_id: &str, error: RpcError) -> Self {
        Self {
            request_id: request_id.into(),
            status: ActionStatus::Error,
            result: None,
            error: Some(error),
        }
    }

    pub fn cancelled(request_id: &str) -> Self {
        Self {
            request_id: request_id.into(),
            status: ActionStatus::Cancelled,
            result: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionCancel {
    #[serde(flatten)]
    pub meta: HostMeta,
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionAuthorize {
    #[serde(flatten)]
    pub meta: HostMeta,
    pub request_id: String,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_digest: Option<String>,
    pub expires_at: u64,
}

/// Plugin-originated event the host decides on (answered with `response.cancel` or ignored).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BargeIn {
    pub transport: String,
    pub call_id: String,
    /// The idempotency key of the message whose turn the person stopped, when they stopped one by
    /// name. That turn is over even if it waits to be tried again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTransfer {
    #[serde(flatten)]
    pub meta: HostMeta,
    pub handle: String,
    pub mime: String,
    pub bytes: u64,
    /// Local file the bytes are read from (upload) or written to (download).
    pub path: String,
}
