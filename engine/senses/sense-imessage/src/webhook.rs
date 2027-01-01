//! Authenticated BlueBubbles webhook processor: verifies shared secret in constant time,
//! deduplicates deliveries, stages attachments safely to disk, and forwards `InboundParams`.

use crate::api::{BlueBubblesApi, ChatInfo, answered, verdict_of};
use crate::event::{AttachmentDescriptor, ParsedEvent, parse_webhook_event};
use crate::late_files::LateFiles;
use crate::outbound::lock;
use ouro_sense_sdk::media;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    AttachmentRef, ClientError, ContentBlock, InboundAck, InboundParams, RpcError, SenseClient,
    code, now_ms,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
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
    late: LateFiles,
}

impl Webhook {
    pub fn new(
        cfg: WebhookConfig,
        api: Arc<BlueBubblesApi>,
        sink: Arc<dyn InboundSink>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        let late = LateFiles::open(
            cfg.staging_dir.join("late-files.json"),
            Arc::clone(&telemetry),
        );
        Self {
            cfg,
            api,
            sink,
            telemetry,
            late,
            seen: Mutex::new(DedupeRing::new(4096)),
            chats: Mutex::default(),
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
        let mut late = Vec::new();
        // The files this message brings, or tells of as lost.
        let mut settled = Vec::new();
        if !pending_attachments.is_empty() {
            let mut staged = Vec::new();
            let mut errors = Vec::new();
            for (desc, slot) in pending_attachments.iter().zip(params.attachments.drain(..)) {
                match self.stage(desc, slot.clone()) {
                    Ok(file) => {
                        staged.push(file);
                        settled.push(desc.guid.as_str());
                    }
                    Err(e) => {
                        let follows = e.code == code::RETRYABLE;
                        errors.push(lost(desc, &e.message, follows));
                        if follows {
                            late.push((desc.clone(), slot));
                        } else {
                            settled.push(desc.guid.as_str());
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
                    .attr("count", errors.len())
                    .attr("asking_again", late.len()),
                );
                set_errors(&mut params, errors);
                if params.content_blocks.is_empty() && params.attachments.is_empty() {
                    let text = match late.is_empty() {
                        true => "[attachment could not be fetched]",
                        false => "[a file that is still on its way]",
                    };
                    params
                        .content_blocks
                        .push(ContentBlock::Text { text: text.into() });
                }
            }
        }
        // Booked before the message goes, so a crash in between loses no file. One the host may not
        // have got comes again, and its files wait for it.
        let booked =
            (!pending_attachments.is_empty()).then(|| self.late.book(&params, late, now_ms()));
        self.api.names.heard(&params.conversation_id);
        let outcome = self.sink.send_inbound(&params);
        if let (Some(booked), Ok(ack)) = (booked, &outcome) {
            let guids: Vec<&str> = pending_attachments
                .iter()
                .map(|d| d.guid.as_str())
                .collect();
            booked.settle(ack, &guids, &settled);
        }
        match outcome {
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
    /// Asks again for the late file due next by `now`, and says whether there was one. A file that
    /// came starts a turn of its own, or joins the one running. One that never will is told, so
    /// the person hears of it.
    pub fn fetch_late(&self, now: u64) -> bool {
        let Some(file) = self.late.next_due(now) else {
            return false;
        };
        let mut params = file.params.clone();
        let text = match self.stage(&file.desc, file.slot.clone()) {
            Ok(staged) => {
                params.attachments = vec![staged];
                "[the file from their earlier message, here now]"
            }
            // Only BlueBubbles can say a file is missing: one that can't be reached says nothing.
            Err(e) if e.code == code::RETRYABLE && !(answered(&e) && self.late.refused(&file)) => {
                return true;
            }
            Err(e) => {
                set_errors(&mut params, vec![lost(&file.desc, &e.message, false)]);
                "[the file from their earlier message never came; tell them, so they can send it again]"
            }
        };
        params.content_blocks = vec![ContentBlock::Text { text: text.into() }];
        self.late.send(&params.idempotency_key, || {
            self.sink.send_inbound(&params).is_ok()
        });
        true
    }

    /// Fetches one file into the staging folder. A `RETRYABLE` error may pass: BlueBubbles answers
    /// HTTP 500 for a file Messages is still downloading.
    fn stage(
        &self,
        desc: &AttachmentDescriptor,
        mut slot: AttachmentRef,
    ) -> Result<AttachmentRef, RpcError> {
        let failed = |what: &str, e: std::io::Error| {
            RpcError::new(code::TERMINAL, format!("{what} failed: {}", e.kind()))
        };
        std::fs::create_dir_all(&self.cfg.staging_dir).map_err(|e| failed("staging dir", e))?;
        let bytes = self
            .api
            .download_attachment(&desc.guid, self.cfg.max_attachment_bytes)?;
        let mime = resolve_mime(&desc.mime, desc.name.as_deref(), &bytes);
        let name = media::name_for_type(desc.name.as_deref().unwrap_or_default(), &mime);
        let path = self
            .cfg
            .staging_dir
            .join(sanitize_filename(&desc.guid, &name));
        // Renamed into place: the host may be reading an earlier copy.
        let part = path.with_extension(format!("{:?}", thread::current().id()));
        std::fs::write(&part, &bytes)
            .and_then(|()| std::fs::rename(&part, &path))
            .map_err(|e| failed("staging write", e))?;
        slot.mime = mime;
        slot.name = Some(name);
        slot.bytes = bytes.len() as u64;
        slot.path = Some(path.to_string_lossy().into_owned());
        Ok(slot)
    }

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
        let echo = (self.api.own_handles()).contains(&params.sender_external_id);
        if echo {
            self.telemetry.emit(
                TelemetryEvent::new("sense_imessage", "own_group_echo", Level::Warn, now_ms())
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
        let sender = &params.sender_external_id;
        let Some(mut info) = self.chat_info(&params.conversation_id, sender) else {
            return;
        };
        // Whoever writes is in the group, even if BlueBubbles lists another of their addresses.
        if !info.participants.contains(sender) {
            info.participants.push(sender.clone());
        }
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

    /// The chat's members and name, asked for again when `sender` isn't among those kept.
    fn chat_info(&self, chat_guid: &str, sender: &str) -> Option<ChatInfo> {
        let now = now_ms();
        let fresh = |at: u64| now.saturating_sub(at) < CHAT_INFO_TTL_MS;
        if let Some((at, info)) = lock(&self.chats).get(chat_guid)
            && fresh(*at)
            && info.participants.iter().any(|p| p == sender)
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
                let chats = lock(&self.chats);
                let kept = chats.get(chat_guid).filter(|(at, _)| fresh(*at));
                kept.map(|(_, info)| info.clone())
            }
        }
    }
}

/// How the host is told of a file that isn't here. `follows`: it is still being asked for, and
/// comes, or is given up, in a message of its own.
fn lost(desc: &AttachmentDescriptor, reason: &str, follows: bool) -> Value {
    json!({"guid": desc.guid, "name": desc.name, "reason": reason, "follows": follows})
}

fn set_errors(params: &mut InboundParams, errors: Vec<Value>) {
    if let Some(meta) = params.transport_meta.as_object_mut() {
        meta.insert("attachment_errors".into(), Value::Array(errors));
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
