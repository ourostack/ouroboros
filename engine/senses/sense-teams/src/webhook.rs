//! The `/api/messages` webhook: authenticate, parse, dedupe, hand to the host.

use crate::activity::{Activity, url_allowed};
use crate::hub::{Bounded, Hub, emit, lock};
use crate::inbound::{Stager, build_inbound, candidates, idempotency_key};
use crate::jwt::{AuthError, JwtValidator};
use crate::waiting::{Message, WaitingRoom};
use ouro_sense_sdk::telemetry::{Level, TelemetrySink};
use ouro_sense_sdk::{ClientError, InboundAck, InboundParams, code, now_ms};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MESSAGES_PATH: &str = "/api/messages";
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_ASYNC_WORKERS: usize = 16;
/// The longest wait before a message is tried again: with no host connection, where trying costs
/// nothing and people wait for it to come back, and with a host that answered.
const RETRY_AWAY_MS: u64 = 1_000;
const RETRY_BUSY_MS: u64 = 5_000;
/// Tries after which a message still waiting is reported once, about three minutes with a busy
/// host.
const TELL_AFTER: u32 = 40;

/// Where verified inbound events go: the Sense Protocol client in production.
pub trait InboundSink: Send + Sync + 'static {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError>;
}

impl InboundSink for ouro_sense_sdk::SenseClient {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        ouro_sense_sdk::SenseClient::send_inbound(self, params)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub body: Option<String>,
    pub retry_after_secs: Option<u64>,
    /// Why the request was turned away (invalid, unauthorized, or its token could not be
    /// checked); `GET /health` reports the last one. `None` for accepted requests and for
    /// back-pressure, where the host is only busy.
    pub reason: Option<String>,
}

impl Reply {
    fn status(status: u16) -> Self {
        Self {
            status,
            body: None,
            retry_after_secs: None,
            reason: None,
        }
    }

    fn retry(status: u16, secs: u64) -> Self {
        Self {
            status,
            body: None,
            retry_after_secs: Some(secs),
            reason: None,
        }
    }

    /// A refusal: the request is invalid or unauthorized and resending it will not help.
    pub fn refused(status: u16, reason: impl Into<String>) -> Self {
        Self {
            status,
            body: None,
            retry_after_secs: None,
            reason: Some(reason.into()),
        }
    }
}

pub struct WebhookConfig {
    pub allowed_tenants: Vec<String>,
    pub allow_loopback_http: bool,
}

pub struct Webhook {
    validator: JwtValidator,
    cfg: WebhookConfig,
    worker: Arc<Worker>,
}

impl Webhook {
    /// Also takes up the messages an earlier process answered 200 and didn't hand over.
    pub fn new(
        validator: JwtValidator,
        cfg: WebhookConfig,
        hub: Arc<Hub>,
        stager: Arc<Stager>,
        sink: Arc<dyn InboundSink>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        let (waiting, unread) = WaitingRoom::open(stager.waiting_dir());
        let mut seen = Bounded::new(8192);
        let left = waiting.keys();
        for key in &left {
            seen.insert(key, ());
        }
        let webhook = Self {
            validator,
            cfg,
            worker: Arc::new(Worker {
                hub,
                stager,
                sink,
                telemetry,
                seen: Mutex::new(seen),
                waiting,
            }),
        };
        for (path, e) in unread {
            let detail = format!("{}: {e}", path.display());
            webhook.emit(
                "waiting_not_read",
                Level::Error,
                &[("detail", detail.into())],
            );
        }
        if !left.is_empty() {
            let count = [("count", left.len().into())];
            webhook.emit("waiting_taken_up", Level::Info, &count);
            webhook.start_workers();
        }
        webhook
    }

    /// Ends the workers. What the host doesn't have yet stays on disk for the next start.
    pub fn stop(&self) {
        self.worker.waiting.stop();
    }

    fn start_workers(&self) {
        while self.worker.waiting.wants_worker(MAX_ASYNC_WORKERS) {
            let worker = Arc::clone(&self.worker);
            std::thread::spawn(move || worker.work());
        }
    }

    fn emit(&self, name: &str, level: Level, attrs: &[(&str, Value)]) {
        self.worker.emit(name, level, attrs);
    }

    /// Handles one POST body. Authentication and validation answer synchronously. A 200 means
    /// the host has the message, or that it is on disk and a worker hands it over: one with
    /// attachments always goes that way, any other when the host is away.
    pub fn handle(&self, auth: Option<&str>, body: &[u8]) -> Reply {
        if body.len() > MAX_BODY_BYTES {
            return Reply::refused(413, "payload too large");
        }
        let Ok(act) = serde_json::from_slice::<Activity>(body) else {
            return Reply::refused(400, "body is not a Bot Framework activity");
        };
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        match self
            .validator
            .verify_header(auth, &act.service_url, now_secs)
        {
            Ok(_) => {}
            Err(AuthError::KeysUnavailable(why)) => {
                let reason = format!("signing keys unavailable: {why}");
                self.emit("keys_unavailable", Level::Error, &[("reason", why.into())]);
                return Reply {
                    reason: Some(reason),
                    ..Reply::retry(503, 5)
                };
            }
            Err(e) => {
                self.emit(
                    "auth_rejected",
                    Level::Warn,
                    &[("reason", e.to_string().into())],
                );
                return Reply::refused(401, format!("unauthorized: {e}"));
            }
        }
        if !url_allowed(&act.service_url, self.cfg.allow_loopback_http) {
            self.emit("service_url_rejected", Level::Warn, &[]);
            return Reply::refused(403, "serviceUrl is not allowed");
        }
        if !self.cfg.allowed_tenants.is_empty()
            && !act.tenant_id().is_some_and(|t| {
                self.cfg
                    .allowed_tenants
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(t))
            })
        {
            self.emit("tenant_rejected", Level::Warn, &[]);
            return Reply::refused(403, "tenant is not allowed");
        }
        self.dispatch(act, body)
    }

    fn dispatch(&self, act: Activity, body: &[u8]) -> Reply {
        if act.kind == "message"
            && let Some(id) = act.id.as_deref().filter(|id| !id.is_empty())
        {
            self.worker.hub.heard(&act.conversation.id, id);
        }
        if !act.conversation.id.is_empty()
            && let Err(e) = self.worker.hub.remember_verified(
                &act.conversation.id,
                crate::connector::ConversationRef {
                    service_url: act.service_url.clone(),
                    bot: act.recipient.clone(),
                    user: act.from.clone(),
                },
                act.tenant_id(),
            )
        {
            self.emit(
                "conversations_persist_failed",
                Level::Warn,
                &[("error", e.to_string().into())],
            );
        }
        let invoke_reply = if act.kind == "invoke" {
            Reply {
                status: 200,
                body: Some(
                    json!({
                        "statusCode": 200,
                        "type": "application/vnd.microsoft.activity.message",
                        "value": "Answer received",
                    })
                    .to_string(),
                ),
                retry_after_secs: None,
                reason: None,
            }
        } else {
            Reply::status(200)
        };
        let key = idempotency_key(&act);
        if lock(&self.worker.seen).contains(&key) {
            return invoke_reply;
        }
        let message = |activity, ready| Message {
            key: key.clone(),
            chat: act.conversation.id.clone(),
            received_ms: now_ms(),
            activity,
            ready,
        };
        let wants_files = act.kind == "message" && !candidates(&act).is_empty();
        let kept = if wants_files {
            // It parsed as an activity, so it is JSON.
            message(serde_json::from_slice(body).unwrap_or_default(), None)
        } else {
            let params = build_inbound(&act, &self.worker.hub, now_ms(), vec![], vec![]);
            let Some(params) = params else {
                return invoke_reply;
            };
            if !self.worker.waiting.holds_up(&act.conversation.id) {
                match self.worker.sink.send_inbound(&params) {
                    Ok(_) => {
                        lock(&self.worker.seen).insert(&key, ());
                        return invoke_reply;
                    }
                    Err(ClientError::Backpressure) => return Reply::retry(429, 1),
                    Err(ClientError::Rejected(e)) if is_final(e.code) => {
                        self.emit("inbound_rejected", Level::Error, &[("code", e.code.into())]);
                        return Reply::status(500);
                    }
                    // Teams doesn't promise to send again what gets a 503, so it waits here.
                    Err(_) => {}
                }
            }
            message(Value::Null, Some(params))
        };
        if let Err(e) = self.worker.waiting.keep(kept) {
            let error = [("error", e.to_string().into())];
            self.emit("inbound_not_kept", Level::Error, &error);
            return Reply::retry(503, 2);
        }
        lock(&self.worker.seen).insert(&key, ());
        self.start_workers();
        invoke_reply
    }
}

impl Drop for Webhook {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Whether the host will never take a message it answers with `code`. A fault of its own, such
/// as a database it can't write, may pass.
fn is_final(code: i64) -> bool {
    matches!(
        code,
        code::INVALID_PARAMS | code::FORBIDDEN | code::UNSUPPORTED | code::TERMINAL
    )
}

struct Worker {
    hub: Arc<Hub>,
    stager: Arc<Stager>,
    sink: Arc<dyn InboundSink>,
    telemetry: Arc<dyn TelemetrySink>,
    seen: Mutex<Bounded<()>>,
    waiting: WaitingRoom,
}

impl Worker {
    fn emit(&self, name: &str, level: Level, attrs: &[(&str, Value)]) {
        emit(self.telemetry.as_ref(), name, level, attrs);
    }

    fn work(&self) {
        while let Some(mut message) = self.waiting.take(now_ms) {
            self.hand_over(&mut message);
        }
    }

    /// Tries once to give the host `message`, which goes back to wait unless the host has it or
    /// never will.
    fn hand_over(&self, message: &mut Message) {
        let key = [("idempotency_key", message.key.clone().into())];
        let Some(params) = self.ready(message) else {
            return self.forget(&message.key);
        };
        let limit_ms = match self.sink.send_inbound(&params) {
            Ok(_) => return self.forget(&message.key),
            Err(ClientError::Rejected(e)) if is_final(e.code) => {
                lock(&self.seen).remove(&message.key);
                self.emit("inbound_undelivered", Level::Error, &key);
                return self.forget(&message.key);
            }
            Err(ClientError::NotConnected | ClientError::Disconnected) => RETRY_AWAY_MS,
            Err(_) => RETRY_BUSY_MS,
        };
        if self.waiting.put_back(&message.key, now_ms(), limit_ms) == TELL_AFTER {
            self.emit("inbound_still_waiting", Level::Error, &key);
        }
    }

    /// `message` as the host takes it, its files fetched once. `None` when it says nothing.
    fn ready(&self, message: &mut Message) -> Option<InboundParams> {
        let is_here = |p: &InboundParams| {
            let mut paths = p.attachments.iter().filter_map(|a| a.path.as_deref());
            paths.all(|path| Path::new(path).is_file())
        };
        if let Some(params) = &message.ready
            && (message.activity.is_null() || is_here(params))
        {
            return message.ready.clone();
        }
        let act = serde_json::from_value::<Activity>(message.activity.clone()).ok()?;
        let (refs, errors) = self.stager.stage(&act);
        for e in &errors {
            self.emit("attachment_skipped", Level::Warn, &[("detail", e.clone())]);
        }
        let params = build_inbound(&act, &self.hub, message.received_ms, refs, errors)?;
        message.ready = Some(params.clone());
        if let Err(e) = self.waiting.ready(message) {
            // It still goes out; only a restart before then would fetch its files again.
            let error = [("error", e.to_string().into())];
            self.emit("waiting_not_updated", Level::Warn, &error);
        }
        Some(params)
    }

    fn forget(&self, key: &str) {
        if let Err(e) = self.waiting.done(key) {
            // The next start hands it over again, and the host knows its key.
            let error = [("error", e.to_string().into())];
            self.emit("waiting_not_removed", Level::Warn, &error);
        }
    }
}
