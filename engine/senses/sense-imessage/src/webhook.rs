//! Authenticated BlueBubbles webhook processor: verifies shared secret in constant time,
//! deduplicates deliveries, stages attachments safely to disk, and forwards `InboundParams`.

use crate::api::{BlueBubblesApi, ChatInfo};
use crate::event::{ParsedEvent, parse_webhook_event};
use crate::outbound::{IMessageHandler, lock};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{ClientError, InboundAck, InboundParams, SenseClient, now_ms};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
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
    cfg: WebhookConfig,
    api: Arc<BlueBubblesApi>,
    handler: Arc<IMessageHandler>,
    sink: Arc<dyn InboundSink>,
    telemetry: Arc<dyn TelemetrySink>,
    seen: Mutex<DedupeRing>,
    chats: Mutex<HashMap<String, (u64, ChatInfo)>>,
}

impl Webhook {
    pub fn new(
        cfg: WebhookConfig,
        api: Arc<BlueBubblesApi>,
        handler: Arc<IMessageHandler>,
        sink: Arc<dyn InboundSink>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            cfg,
            api,
            handler,
            sink,
            telemetry,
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
        if !self.verify_secret(presented_secret) {
            return Reply::text(401, "unauthorized");
        }
        let Ok(body) = serde_json::from_slice::<Value>(raw_body) else {
            return Reply::text(400, "invalid json");
        };
        let parsed = match parse_webhook_event(&body, now_ms()) {
            Ok(p) => p,
            Err(e) => return Reply::text(400, &e),
        };
        let ParsedEvent::Inbound {
            mut params,
            pending_attachments,
        } = parsed
        else {
            return Reply::text(200, "ignored");
        };
        if lock(&self.seen).contains(&params.idempotency_key) {
            return Reply::text(200, "duplicate");
        }
        self.hydrate_group(&mut params);
        if let Some(msg_guid) = params
            .transport_meta
            .get("message_guid")
            .and_then(Value::as_str)
        {
            self.handler.observe_inbound(
                &params.conversation_id,
                params.thread_id.as_deref(),
                msg_guid,
            );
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
                            let safe_name =
                                sanitize_filename(&desc.guid, desc.name.as_deref(), &mime);
                            let path = self.cfg.staging_dir.join(safe_name);
                            match std::fs::write(&path, &bytes) {
                                Ok(()) => {
                                    slot.mime = mime;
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
            Ok(_) => {
                lock(&self.seen).insert(&params.idempotency_key);
                Reply::text(200, "ok")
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

fn resolve_mime(declared: &str, name: Option<&str>, bytes: &[u8]) -> String {
    if let Some(sniffed) = detect_mime_from_bytes(bytes) {
        return sniffed.to_string();
    }
    let norm = declared
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let norm = if norm == "image/jpg" {
        "image/jpeg".to_string()
    } else {
        norm
    };
    if !norm.is_empty() && norm != "application/octet-stream" {
        return norm;
    }
    if let Some(ext) = name
        .and_then(|n| std::path::Path::new(n).extension())
        .and_then(|e| e.to_str())
    {
        return mime_for_extension(ext).to_string();
    }
    "application/octet-stream".to_string()
}

fn detect_mime_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        Some("image/heic")
    } else if bytes.starts_with(b"%PDF") {
        Some("application/pdf")
    } else {
        None
    }
}

fn mime_for_extension(ext: &str) -> &'static str {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" | "heif" => "image/heic",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "application/pdf" => "pdf",
        _ => "bin",
    }
}

fn sanitize_filename(guid: &str, name: Option<&str>, mime: &str) -> String {
    let raw = name.unwrap_or(guid);
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect();
    let hash: String = Sha256::digest(guid.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        format!("{hash}.{}", extension_for_mime(mime))
    } else {
        format!("{hash}-{clean}")
    }
}
