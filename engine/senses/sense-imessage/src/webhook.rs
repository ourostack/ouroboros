//! Authenticated BlueBubbles webhook processor: verifies shared secret in constant time,
//! deduplicates deliveries, stages attachments safely to disk, and forwards `InboundParams`.

use crate::api::{BlueBubblesApi, ChatInfo, verdict_of};
use crate::event::{AttachmentDescriptor, ParsedEvent, parse_webhook_event};
use crate::outbound::lock;
use ouro_sense_sdk::media;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{ClientError, InboundAck, InboundParams, SenseClient, now_ms};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use subtle::ConstantTimeEq;

pub trait InboundSink: Send + Sync {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError>;
}

impl InboundSink for SenseClient {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        SenseClient::send_inbound(self, params)
    }
}

/// How long a chat's looked-up members are reused, and how many chats are remembered.
const CHAT_INFO_TTL_MS: u64 = 5 * 60 * 1000;
const CHAT_INFO_CAP: usize = 256;

/// 2 s: Claude 12-24, other messages wait while BlueBubbles names the account; guess, not measured.
const OWN_HANDLES_LIMIT: Duration = Duration::from_secs(2);
/// 15 s: Claude 12-24, so a BlueBubbles still starting is soon asked again; guess, not measured.
const OWN_HANDLES_RETRY_MS: u64 = 15 * 1000;

/// The account's own addresses, and when to ask for them again.
#[derive(Default)]
struct OwnHandles {
    ask_at: u64,
    handles: Vec<String>,
}

impl OwnHandles {
    /// Asks when it is time. No answer, or one that names nobody, leaves the last ones in place.
    fn refresh(&mut self, now: u64, ask: impl FnOnce() -> Option<Vec<String>>) {
        if now < self.ask_at {
            return;
        }
        self.ask_at = now + OWN_HANDLES_RETRY_MS;
        if let Some(handles) = ask().filter(|handles| !handles.is_empty()) {
            self.ask_at = now + CHAT_INFO_TTL_MS;
            self.handles = handles;
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebhookConfig {
    pub secret: String,
    pub staging_dir: PathBuf,
    pub max_attachment_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub retry_after: Option<u64>,
    pub body: String,
}

impl Reply {
    fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            retry_after: None,
            body: body.into(),
        }
    }
}

/// A message on its way to the host, its files not fetched yet.
pub(crate) struct Message {
    params: InboundParams,
    pending_attachments: Vec<AttachmentDescriptor>,
}

impl Message {
    pub(crate) fn has_files(&self) -> bool {
        !self.pending_attachments.is_empty()
    }
}

struct DedupeRing {
    cap: usize,
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl DedupeRing {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::new(),
            set: HashSet::new(),
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.set.contains(key)
    }

    fn insert(&mut self, key: &str) -> bool {
        if !self.set.insert(key.to_string()) {
            return false;
        }
        self.order.push_back(key.to_string());
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

pub struct Webhook {
    pub(crate) cfg: WebhookConfig,
    pub(crate) api: Arc<BlueBubblesApi>,
    sink: Arc<dyn InboundSink>,
    pub(crate) telemetry: Arc<dyn TelemetrySink>,
    seen: Mutex<DedupeRing>,
    chats: Mutex<HashMap<String, (u64, ChatInfo)>>,
    own_handles: Mutex<OwnHandles>,
}

impl Webhook {
    pub fn new(
        cfg: WebhookConfig,
        api: Arc<BlueBubblesApi>,
        sink: Arc<dyn InboundSink>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            cfg,
            api,
            sink,
            telemetry,
            seen: Mutex::new(DedupeRing::new(4096)),
            chats: Mutex::default(),
            own_handles: Mutex::default(),
        }
    }

    pub fn verify_secret(&self, presented: Option<&str>) -> bool {
        let Some(got) = presented else {
            return false;
        };
        if self.cfg.secret.is_empty() {
            return false;
        }
        let a = Sha256::digest(self.cfg.secret.as_bytes());
        let b = Sha256::digest(got.as_bytes());
        bool::from(a.ct_eq(&b))
    }

    pub fn handle(&self, presented_secret: Option<&str>, raw_body: &[u8]) -> Reply {
        self.open(presented_secret, raw_body)
            .map_or_else(|reply| reply, |message| self.hand_over(message))
    }

    /// The message in a posted event, or the answer to one that brings the host nothing.
    pub(crate) fn open(&self, secret: Option<&str>, raw_body: &[u8]) -> Result<Message, Reply> {
        if !self.verify_secret(secret) {
            return Err(Reply::text(401, "unauthorized"));
        }
        let body = serde_json::from_slice(raw_body);
        self.read(body.map_err(|_| Reply::text(400, "invalid json"))?)
    }

    /// Hands the host one BlueBubbles event. 200: the host has it or nothing in it is for the
    /// agent; 400: it can't be read; 429 or 503: try again later.
    pub(crate) fn accept(&self, body: Value) -> Reply {
        self.read(body)
            .map_or_else(|reply| reply, |message| self.hand_over(message))
    }

    fn read(&self, mut body: Value) -> Result<Message, Reply> {
        self.note_own_text(&body);
        self.fetch_missing_parts(&mut body);
        let parsed = match parse_webhook_event(&body, now_ms()) {
            Ok(p) => p,
            Err(e) => {
                self.telemetry.emit(
                    TelemetryEvent::new(
                        "sense_imessage",
                        "inbound_unreadable",
                        Level::Error,
                        now_ms(),
                    )
                    .attr("guid", body["data"]["guid"].clone())
                    .attr("error", e.as_str()),
                );
                return Err(Reply::text(400, &e));
            }
        };
        let ParsedEvent::Inbound {
            mut params,
            pending_attachments,
        } = parsed
        else {
            return Err(Reply::text(200, "ignored"));
        };
        if lock(&self.seen).contains(&params.idempotency_key) {
            return Err(Reply::text(200, "duplicate"));
        }
        if self.is_own_group_echo(&params) {
            return Err(Reply::text(200, "ignored"));
        }
        self.hydrate_group(&mut params);
        Ok(Message {
            params: *params,
            pending_attachments,
        })
    }

    /// What became of a text this sense sent, when BlueBubbles posts it again.
    fn note_own_text(&self, body: &Value) {
        let data = &body["data"];
        if let (true, Some(guid), Some(verdict)) = (
            data["isFromMe"] == true,
            data["guid"].as_str(),
            verdict_of(data),
        ) {
            self.api.send_health().record_verdict(guid, &verdict);
        }
    }

    /// Fetches a message's files and hands it to the host.
    pub(crate) fn hand_over(&self, message: Message) -> Reply {
        let Message {
            mut params,
            pending_attachments,
        } = message;
        // The same message can arrive again while its files wait to be fetched.
        if lock(&self.seen).contains(&params.idempotency_key) {
            return Reply::text(200, "duplicate");
        }
        if !pending_attachments.is_empty() {
            let mut staged = Vec::new();
            let mut errors = Vec::new();
            if let Err(e) = std::fs::create_dir_all(&self.cfg.staging_dir) {
                errors.push(serde_json::json!({
                    "reason": format!("staging dir failed: {}", e.kind()),
                }));
            } else {
                for (desc, mut slot) in pending_attachments.iter().zip(params.attachments.drain(..))
                {
                    match self
                        .api
                        .download_attachment(&desc.guid, self.cfg.max_attachment_bytes)
                    {
                        Ok(bytes) => {
                            let mime = resolve_mime(&desc.mime, desc.name.as_deref(), &bytes);
                            let name = media::name_for_type(
                                desc.name.as_deref().unwrap_or_default(),
                                &mime,
                            );
                            let path = self
                                .cfg
                                .staging_dir
                                .join(sanitize_filename(&desc.guid, &name));
                            // Renamed into place: the host may be reading an earlier copy.
                            let part = path.with_extension(format!("{:?}", thread::current().id()));
                            let written = std::fs::write(&part, &bytes)
                                .and_then(|()| std::fs::rename(&part, &path));
                            match written {
                                Ok(()) => {
                                    slot.mime = mime;
                                    slot.name = Some(name);
                                    slot.bytes = bytes.len() as u64;
                                    slot.path = Some(path.to_string_lossy().into_owned());
                                    staged.push(slot);
                                }
                                Err(e) => {
                                    errors.push(serde_json::json!({
                                        "guid": desc.guid,
                                        "name": desc.name,
                                        "reason": format!("staging write failed: {}", e.kind()),
                                    }));
                                }
                            }
                        }
                        Err(e) => {
                            errors.push(serde_json::json!({
                                "guid": desc.guid,
                                "name": desc.name,
                                "reason": e.message,
                            }));
                        }
                    }
                }
            }
            params.attachments = staged;
            if !errors.is_empty() {
                self.telemetry.emit(
                    TelemetryEvent::new(
                        "sense_imessage",
                        "attachment_skipped",
                        Level::Warn,
                        now_ms(),
                    )
                    .attr("count", errors.len()),
                );
                if let Some(meta) = params.transport_meta.as_object_mut() {
                    meta.insert("attachment_errors".into(), Value::Array(errors));
                }
                if params.content_blocks.is_empty() && params.attachments.is_empty() {
                    params
                        .content_blocks
                        .push(ouro_sense_sdk::ContentBlock::Text {
                            text: "[attachment could not be fetched]".into(),
                        });
                }
            }
        }
        match self.sink.send_inbound(&params) {
            Ok(ack) => {
                lock(&self.seen).insert(&params.idempotency_key);
                self.api.send_health().record_received(params.sent_at);
                Reply::text(200, if ack.duplicate { "duplicate" } else { "ok" })
            }
            Err(ClientError::Backpressure) => Reply {
                status: 429,
                retry_after: Some(2),
                body: "host busy".into(),
            },
            Err(e) => {
                self.telemetry.emit(
                    TelemetryEvent::new("sense_imessage", "inbound_failed", Level::Warn, now_ms())
                        .attr("error", e.to_string()),
                );
                Reply::text(503, "host unavailable")
            }
        }
    }
}

impl Webhook {
    /// Fetches what BlueBubbles leaves out of a webhook: an app message's archive, and the chat
    /// of an `updated-message`, without which an edit has nowhere to go. Fails open: the agent
    /// is told the app message couldn't be read, and the edit is logged as unreadable.
    fn fetch_missing_parts(&self, body: &mut Value) {
        let data = &body["data"];
        let chatless = body["type"] == "updated-message"
            && data["isFromMe"] != true
            && data["chats"].as_array().is_none_or(Vec::is_empty)
            && data["chatGuid"].is_null();
        let fetched = if chatless {
            let guid = data["guid"].as_str().unwrap_or_default();
            self.api
                .fetch_message(guid, "chats,attachments,payloadData")
                .map(|message| body["data"] = message)
        } else if let Some(guid) = crate::balloon::needs_payload(body) {
            self.api
                .fetch_message(guid, "payloadData")
                .map(|mut message| body["data"]["payloadData"] = message["payloadData"].take())
        } else {
            return;
        };
        if let Err(e) = fetched {
            self.telemetry.emit(
                TelemetryEvent::new(
                    "sense_imessage",
                    "message_fetch_failed",
                    Level::Warn,
                    now_ms(),
                )
                .attr("error", e.message),
            );
        }
    }

    /// Whether a group message is the agent's own, posted back with `isFromMe` missing or false,
    /// as BlueBubbles sometimes does. Only in groups: someone may text the account from the same
    /// address, and that is a message to answer. Fails open.
    fn is_own_group_echo(&self, params: &InboundParams) -> bool {
        if params.transport_meta["is_group"] != true {
            return false;
        }
        let now = now_ms();
        let mut own = lock(&self.own_handles);
        own.refresh(now, || self.api.own_handles(OWN_HANDLES_LIMIT).ok());
        let echo = own.handles.contains(&params.sender_external_id);
        if echo {
            self.telemetry.emit(
                TelemetryEvent::new("sense_imessage", "own_group_echo", Level::Warn, now)
                    .attr("message_id", params.transport_meta["message_id"].clone()),
            );
        }
        echo
    }

    /// Fills in a group's members (and name) from BlueBubbles when the webhook left them out.
    /// Fails open: the message is delivered either way.
    fn hydrate_group(&self, params: &mut InboundParams) {
        let meta = &params.transport_meta;
        let known = meta
            .get("participants")
            .and_then(Value::as_array)
            .is_some_and(|p| !p.is_empty());
        if known || meta.get("is_group").and_then(Value::as_bool) != Some(true) {
            return;
        }
        let Some(info) = self.chat_info(&params.conversation_id) else {
            return;
        };
        if let Some(meta) = params.transport_meta.as_object_mut() {
            // The cached list can predate a new member. Use it for labels, never as
            // evidence of who could read this event, even if the counts happen to match.
            meta.remove("participant_count");
            meta.insert("participants".into(), json!(info.participants));
            if let Some(name) = info.name {
                meta.entry("chat_name").or_insert(json!(name));
            }
        }
    }

    fn chat_info(&self, chat_guid: &str) -> Option<ChatInfo> {
        let now = now_ms();
        let fresh = |at: u64| now.saturating_sub(at) < CHAT_INFO_TTL_MS;
        if let Some((at, info)) = lock(&self.chats).get(chat_guid)
            && fresh(*at)
        {
            return Some(info.clone());
        }
        match self.api.fetch_chat_info(chat_guid) {
            Ok(info) => {
                let mut chats = lock(&self.chats);
                chats.retain(|_, (at, _)| fresh(*at));
                if chats.len() >= CHAT_INFO_CAP
                    && let Some(oldest) = chats
                        .iter()
                        .min_by_key(|(_, v)| v.0)
                        .map(|(k, _)| k.clone())
                {
                    chats.remove(&oldest);
                }
                chats.insert(chat_guid.into(), (now, info.clone()));
                Some(info)
            }
            Err(e) => {
                self.telemetry.emit(
                    TelemetryEvent::new("sense_imessage", "chat_info_failed", Level::Warn, now)
                        .attr("error", e.message),
                );
                None
            }
        }
    }
}

/// The file's type: what its bytes show, else what BlueBubbles said, else its extension.
fn resolve_mime(declared: &str, name: Option<&str>, bytes: &[u8]) -> String {
    let norm = declared
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .replace("image/jpg", "image/jpeg");
    if let Some(sniffed) = media::sniff_mime(&bytes[..bytes.len().min(16)]) {
        // A generic MP4 brand says nothing of video; audio BlueBubbles calls audio stays audio.
        if sniffed == "video/mp4" && norm.starts_with("audio/") {
            return "audio/mp4".into();
        }
        return sniffed.to_string();
    }
    if !norm.is_empty() && norm != "application/octet-stream" {
        return norm;
    }
    name.and_then(|n| std::path::Path::new(n).extension())
        .and_then(|e| media::mime_for_extension(&e.to_string_lossy()))
        .unwrap_or("application/octet-stream")
        .to_string()
}

/// The staged file's name: a hash of the attachment guid, then its name as kept for the agent
/// with only safe characters.
fn sanitize_filename(guid: &str, name: &str) -> String {
    let safe: Vec<char> = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    // The end of a long name, so its extension survives.
    let clean: String = safe[safe.len().saturating_sub(64)..].iter().collect();
    let hash: String = Sha256::digest(guid.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{hash}-{clean}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_addresses_outlive_a_read_that_names_nobody_which_is_soon_tried_again() {
        let mut own = OwnHandles::default();
        let named = |name: &str| Some(vec![name.to_string()]);
        own.refresh(1, || None);
        own.refresh(2, || unreachable!("asked again at once"));
        let asked = 1 + OWN_HANDLES_RETRY_MS;
        own.refresh(asked, || named("ada"));
        own.refresh(asked + OWN_HANDLES_RETRY_MS, || unreachable!("still fresh"));
        let stale = asked + CHAT_INFO_TTL_MS;
        own.refresh(stale, || Some(Vec::new()));
        assert_eq!(own.handles, ["ada"]);
        own.refresh(stale + OWN_HANDLES_RETRY_MS, || named("eve"));
        assert_eq!(own.handles, ["eve"]);
    }
}
