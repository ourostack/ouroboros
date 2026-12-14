//! The `/api/messages` webhook: authenticate, parse, dedupe, hand to the host.

use crate::activity::{Activity, url_allowed};
use crate::hub::{Bounded, Hub, emit, lock};
use crate::inbound::{Stager, build_inbound, candidates, idempotency_key};
use crate::jwt::{AuthError, JwtValidator};
use ouro_sense_sdk::telemetry::{Level, TelemetrySink};
use ouro_sense_sdk::{ClientError, InboundAck, InboundParams, now_ms};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MESSAGES_PATH: &str = "/api/messages";
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_ASYNC_WORKERS: usize = 16;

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
    hub: Arc<Hub>,
    stager: Arc<Stager>,
    sink: Arc<dyn InboundSink>,
    telemetry: Arc<dyn TelemetrySink>,
    seen: Arc<Mutex<Bounded<()>>>,
    workers: Arc<AtomicUsize>,
}

impl Webhook {
    pub fn new(
        validator: JwtValidator,
        cfg: WebhookConfig,
        hub: Arc<Hub>,
        stager: Arc<Stager>,
        sink: Arc<dyn InboundSink>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            validator,
            cfg,
            hub,
            stager,
            sink,
            telemetry,
            seen: Arc::new(Mutex::new(Bounded::new(8192))),
            workers: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn emit(&self, name: &str, level: Level, attrs: &[(&str, Value)]) {
        emit(self.telemetry.as_ref(), name, level, attrs);
    }

    /// Handles one POST body. Authentication and validation answer synchronously; activities
    /// with attachments are acknowledged at once and finished on a worker.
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
        self.dispatch(act)
    }

    fn dispatch(&self, act: Activity) -> Reply {
        if !act.conversation.id.is_empty()
            && let Err(e) = self.hub.remember_verified(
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
        if lock(&self.seen).contains(&key) {
            return invoke_reply;
        }
        let wants_files = act.kind == "message" && !candidates(&act).is_empty();
        if !wants_files {
            let Some(params) = build_inbound(&act, &self.hub, now_ms(), vec![], vec![]) else {
                return invoke_reply;
            };
            return match self.deliver_once(&act, &params) {
                Ok(()) => invoke_reply,
                Err(reply) => reply,
            };
        }
        if self.workers.fetch_add(1, Ordering::SeqCst) >= MAX_ASYNC_WORKERS {
            self.workers.fetch_sub(1, Ordering::SeqCst);
            return Reply::retry(429, 2);
        }
        lock(&self.seen).insert(&key, ());
        let ctx = self.worker_ctx();
        std::thread::spawn(move || {
            ctx.finish_with_attachments(&act, &key);
            ctx.workers.fetch_sub(1, Ordering::SeqCst);
        });
        invoke_reply
    }

    fn worker_ctx(&self) -> Worker {
        Worker {
            hub: Arc::clone(&self.hub),
            stager: Arc::clone(&self.stager),
            sink: Arc::clone(&self.sink),
            telemetry: Arc::clone(&self.telemetry),
            seen: Arc::clone(&self.seen),
            workers: Arc::clone(&self.workers),
        }
    }

    fn deliver_once(&self, act: &Activity, params: &InboundParams) -> Result<(), Reply> {
        if act.kind == "message" {
            self.hub.observe_reply(
                &params.conversation_id,
                params.thread_id.as_deref(),
                &crate::inbound::activity_key(act),
            );
        }
        match self.sink.send_inbound(params) {
            Ok(_) => {
                lock(&self.seen).insert(&params.idempotency_key, ());
                Ok(())
            }
            Err(ClientError::Backpressure) => Err(Reply::retry(429, 1)),
            Err(ClientError::Rejected(e)) if !e.is_retryable() => {
                self.emit("inbound_rejected", Level::Error, &[("code", e.code.into())]);
                Err(Reply::status(500))
            }
            Err(_) => Err(Reply::retry(503, 2)),
        }
    }
}

struct Worker {
    hub: Arc<Hub>,
    stager: Arc<Stager>,
    sink: Arc<dyn InboundSink>,
    telemetry: Arc<dyn TelemetrySink>,
    seen: Arc<Mutex<Bounded<()>>>,
    workers: Arc<AtomicUsize>,
}

impl Worker {
    fn emit(&self, name: &str, level: Level, attrs: &[(&str, Value)]) {
        emit(self.telemetry.as_ref(), name, level, attrs);
    }

    fn finish_with_attachments(&self, act: &Activity, key: &str) {
        let (refs, errors) = self.stager.stage(act);
        for e in &errors {
            self.emit("attachment_skipped", Level::Warn, &[("detail", e.clone())]);
        }
        let Some(params) = build_inbound(act, &self.hub, now_ms(), refs, errors) else {
            return;
        };
        self.hub.observe_reply(
            &params.conversation_id,
            params.thread_id.as_deref(),
            &crate::inbound::activity_key(act),
        );
        // Teams already got its 200, so retry here until the host has room; a bounded wait
        // keeps a dead host from pinning a worker forever, and the loss is logged loudly.
        let mut wait = Duration::from_millis(250);
        for _ in 0..40 {
            match self.sink.send_inbound(&params) {
                Ok(_) => return,
                Err(ClientError::Rejected(e)) if !e.is_retryable() => break,
                Err(_) => {
                    std::thread::sleep(wait);
                    wait = (wait * 2).min(Duration::from_secs(5));
                }
            }
        }
        lock(&self.seen).remove(key);
        self.emit(
            "inbound_undelivered",
            Level::Error,
            &[("idempotency_key", params.idempotency_key.clone().into())],
        );
    }
}
