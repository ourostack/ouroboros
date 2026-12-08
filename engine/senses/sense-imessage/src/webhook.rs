//! Authenticated BlueBubbles webhook processor: verifies shared secret in constant time,
//! deduplicates deliveries, stages attachments safely to disk, and forwards `InboundParams`.

use crate::api::BlueBubblesApi;
use crate::event::{ParsedEvent, parse_webhook_event};
use crate::outbound::{IMessageHandler, lock};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{ClientError, InboundAck, InboundParams, SenseClient, now_ms};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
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
        if !pending_attachments.is_empty() && std::fs::create_dir_all(&self.cfg.staging_dir).is_ok()
        {
            for (idx, desc) in pending_attachments.iter().enumerate() {
                if let Ok(bytes) = self
                    .api
                    .download_attachment(&desc.guid, self.cfg.max_attachment_bytes)
                {
                    let safe_name = sanitize_filename(&desc.guid, desc.name.as_deref());
                    let path = self.cfg.staging_dir.join(safe_name);
                    if std::fs::write(&path, &bytes).is_ok()
                        && let Some(slot) = params.attachments.get_mut(idx)
                    {
                        slot.bytes = bytes.len() as u64;
                        slot.path = Some(path.to_string_lossy().into_owned());
                    }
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

fn sanitize_filename(guid: &str, name: Option<&str>) -> String {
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
        format!("{hash}.bin")
    } else {
        format!("{hash}-{clean}")
    }
}
