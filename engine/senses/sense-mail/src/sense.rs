//! `MailSense` & `MailHandler`: polls configured mail adapters, applies auth-failure quarantine
//! ordering before body decryption/parsing, sends body-safe Screener notices vs Imbox inbound
//! turns over Sense Protocol v1, and enforces outbound policy gates.
//!
//! A Screener notice is owner-private: it arrives in [`OWNER_PRIVATE_SCREENER`] from
//! [`SCREENER_SENDER_ID`], never in a conversation with the unscreened sender, and a reply to
//! it is acknowledged but never emailed. Imbox mail arrives in the sender's conversation, in
//! the thread its headers name, and a reply carries the subject and threading headers of the
//! message it answers (see [`crate::threads`]).
//!
//! Every send the mail adapter attempts, and every mailbox read, is counted for `GET /health`
//! ([`crate::health`]). A send the autonomy gate holds back is a decision, not a failure, so it
//! is not counted.

use crate::adapters::{MailAdapter, MailOutboundRequest, MailPoll, MailPollItem};
use crate::contract::{
    InboundMailInput, InboundMailOutcome, MailAutonomyPolicy, MailConfigError,
    MailSenderPolicyAction, MailSenderPolicyRecord, ResolvedMailAddress,
    classify_resolved_mail_placement, evaluate_autonomy_policy, evaluate_inbound_mail,
    normalize_mail_address, reject_embedded_smtp,
};
use crate::health::{HealthServer, MailHealth, MailHealthReport};
use crate::threads::{ReplyContext, ThreadBook, thread_root};
use crate::{SENSE_ID, TRANSPORT};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, Capabilities, ClientConfig, ContentBlock,
    DeliveryReceipt, InboundParams, OutboundKind, OutboundParams, RpcError, SenseClient,
    SenseHandler, code, now_ms,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Conversations that belong to the mailbox owner, never to a mail correspondent. Nothing
/// sent into one is emailed.
pub const OWNER_PRIVATE_PREFIX: &str = "owner-private:";
/// Where Screener notices arrive: one private conversation for every unscreened sender.
pub const OWNER_PRIVATE_SCREENER: &str = "owner-private:mail-screener";
/// Who a Screener notice comes from: the mail sense itself, not the unscreened sender.
pub const SCREENER_SENDER_ID: &str = "mailroom";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn event(name: &'static str, level: Level) -> TelemetryEvent {
    TelemetryEvent::new("sense_mail", name, level, now_ms())
}

pub fn capabilities() -> Capabilities {
    Capabilities {
        threading: true,
        typing: false,
        reactions: false,
        streaming_edits: false,
        media_upload: false,
        voice_realtime: false,
        composed_ui: false,
        actions: vec![ActionName::MailDecideSender.as_str().into()],
    }
}

#[derive(Default)]
pub struct ShutdownSignal {
    done: Mutex<bool>,
    cv: Condvar,
}

impl ShutdownSignal {
    pub fn trigger(&self) {
        *lock(&self.done) = true;
        self.cv.notify_all();
    }

    pub fn wait(&self, timeout: Duration) -> bool {
        let g = lock(&self.done);
        match self.cv.wait_timeout_while(g, timeout, |d| !*d) {
            Ok((guard, _)) => *guard,
            Err(e) => *e.into_inner().0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MailSenseConfig {
    pub resolved_mailbox: ResolvedMailAddress,
    pub private_keys: BTreeMap<String, String>,
    pub autonomy_policy: Option<MailAutonomyPolicy>,
    pub poll_interval: Duration,
    /// Must always remain `false`; any `true` fails closed with `EmbeddedSmtpRemoved`.
    pub embedded_smtp_enabled: bool,
    /// Where reply contexts are kept across restarts; `None` keeps them in memory only.
    pub threads_file: Option<PathBuf>,
}

impl MailSenseConfig {
    pub fn validate(&self) -> Result<(), MailConfigError> {
        reject_embedded_smtp(self.embedded_smtp_enabled)
    }
}

pub struct MailHandler {
    adapter: Arc<dyn MailAdapter>,
    mailbox_address: String,
    agent_id: String,
    autonomy_policy: Option<MailAutonomyPolicy>,
    threads: Arc<ThreadBook>,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
    paused: AtomicBool,
    receipts: Mutex<HashMap<String, DeliveryReceipt>>,
    recent_sends: Mutex<VecDeque<u64>>,
    health: Arc<MailHealth>,
}

impl MailHandler {
    pub fn new(
        adapter: Arc<dyn MailAdapter>,
        cfg: &MailSenseConfig,
        threads: Arc<ThreadBook>,
        shutdown: Arc<ShutdownSignal>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            adapter,
            mailbox_address: cfg.resolved_mailbox.address.clone(),
            agent_id: cfg.resolved_mailbox.agent_id.clone(),
            autonomy_policy: cfg.autonomy_policy.clone(),
            threads,
            telemetry,
            shutdown,
            paused: AtomicBool::new(false),
            receipts: Mutex::new(HashMap::new()),
            recent_sends: Mutex::new(VecDeque::new()),
            health: Arc::new(MailHealth::new()),
        }
    }

    /// The handler counting its sends into `health`, shared with the poller and `/health`.
    #[must_use]
    pub fn with_health(mut self, health: Arc<MailHealth>) -> Self {
        self.health = health;
        self
    }

    /// The counters this handler's sends go into.
    pub fn health(&self) -> &Arc<MailHealth> {
        &self.health
    }
}

impl SenseHandler for MailHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if let Some(r) = lock(&self.receipts).get(&p.idempotency_key).cloned() {
            return Ok(r);
        }
        if p.conversation_id.starts_with(OWNER_PRIVATE_PREFIX) {
            // Acknowledged, so the turn completes, but never emailed: a Screener notice is
            // about an unscreened sender, and nothing said in it may reach them.
            self.telemetry.emit(
                event("owner_private_reply_withheld", Level::Info)
                    .attr("conversation_id", p.conversation_id.as_str()),
            );
            return Ok(DeliveryReceipt {
                external_message_id: format!("withheld:owner-private:{}", p.idempotency_key),
                delivered_at: now_ms(),
                other_message_ids: vec![],
            });
        }
        if self.paused.load(Ordering::SeqCst) {
            return Err(RpcError::new(code::RETRYABLE, "mail sense is paused"));
        }
        if !matches!(p.kind, OutboundKind::Message | OutboundKind::StreamFinal) {
            return Ok(DeliveryReceipt {
                external_message_id: format!("mail-stream-skip:{}", p.idempotency_key),
                delivered_at: now_ms(),
                other_message_ids: vec![],
            });
        }
        let Ok(recipient) = normalize_mail_address(&p.conversation_id) else {
            return Err(RpcError::new(
                code::TERMINAL,
                format!(
                    "mail conversation `{}` is not an email address, so there is no one to send to",
                    p.conversation_id
                ),
            ));
        };
        let recipients = vec![recipient];
        let now = now_ms();
        if let Some(policy) = &self.autonomy_policy {
            let recent: Vec<u64> = lock(&self.recent_sends).iter().copied().collect();
            let verdict = evaluate_autonomy_policy(
                policy,
                &self.agent_id,
                &self.mailbox_address,
                &recipients,
                &recent,
                now,
            );
            if !verdict.allowed {
                return Err(RpcError::new(
                    code::FORBIDDEN,
                    format!(
                        "outbound mail requires CONFIRM_SEND ({:?}): {}",
                        verdict.code, verdict.reason
                    ),
                ));
            }
        }
        let headers = self
            .threads
            .reply_headers(&p.conversation_id, p.thread_id.as_deref());
        if !headers.thread_known {
            self.telemetry
                .emit(event("reply_context_missing", Level::Warn).attr(
                "detail",
                format!(
                    "the thread this replies in is no longer remembered, so it goes out as `{}`",
                    headers.subject
                ),
            ));
        }
        let sent = self.adapter.send_outbound(&MailOutboundRequest {
            idempotency_key: p.idempotency_key.clone(),
            from: self.mailbox_address.clone(),
            to: recipients,
            subject: headers.subject,
            text: p.text,
            in_reply_to: headers.in_reply_to,
            references: headers.references,
        });
        let id = match sent {
            Ok(id) => {
                self.health.record_send_ok(now_ms());
                id
            }
            Err(e) => {
                self.health.record_send_failure(now_ms());
                return Err(e);
            }
        };
        let mut recent = lock(&self.recent_sends);
        recent.push_back(now);
        while recent.len() > 1024 {
            recent.pop_front();
        }
        drop(recent);
        let receipt = DeliveryReceipt {
            external_message_id: id,
            delivered_at: now,
            other_message_ids: vec![],
        };
        lock(&self.receipts).insert(p.idempotency_key, receipt.clone());
        Ok(receipt)
    }

    fn execute_action(&self, request: &ActionRequest) -> ActionResult {
        #[derive(Deserialize)]
        struct Decision {
            sender: String,
            action: MailSenderPolicyAction,
            reason: String,
        }
        let decided = if request.action == ActionName::MailDecideSender {
            serde_json::from_value::<Decision>(request.args.clone())
                .map_err(|e| RpcError::new(code::TERMINAL, e.to_string()))
                .and_then(|d| self.adapter.decide_sender(&d.sender, d.action, &d.reason))
        } else {
            Err(RpcError::new(
                code::UNSUPPORTED,
                format!("mail can't do `{}`", request.action.as_str()),
            ))
        };
        match decided {
            Ok(changed) => ActionResult::ok(&request.request_id, json!({"changed": changed})),
            Err(e) => ActionResult::error(&request.request_id, e),
        }
    }

    fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    fn shutdown(&self, _reason: &str) {
        self.shutdown.trigger();
    }
}

struct SeenRing {
    cap: usize,
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenRing {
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

    fn insert(&mut self, key: String) {
        if self.set.insert(key.clone()) {
            self.order.push_back(key);
            while self.order.len() > self.cap {
                if let Some(old) = self.order.pop_front() {
                    self.set.remove(&old);
                }
            }
        }
    }
}

pub struct MailSense {
    client: Arc<SenseClient>,
    adapter: Arc<dyn MailAdapter>,
    cfg: MailSenseConfig,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
    seen: Arc<Mutex<SeenRing>>,
    threads: Arc<ThreadBook>,
    health: Arc<MailHealth>,
    poller: Option<std::thread::JoinHandle<()>>,
}

/// Says at startup what the sense will and will not do, so a missing file or policy shows
/// up before the first message does.
fn report_startup(cfg: &MailSenseConfig, threads: &ThreadBook, telemetry: &dyn TelemetrySink) {
    if threads.file().is_some() {
        telemetry.emit(event("threads_loaded", Level::Info).attr("count", threads.len()));
    } else {
        telemetry.emit(event("threads_not_persisted", Level::Warn).attr(
            "detail",
            "reply threads are kept in memory only, so after a restart replies lose their \
             subject and threading headers; pass --state-dir to keep them",
        ));
    }
    if cfg.autonomy_policy.is_none() {
        telemetry.emit(event("autonomy_gate_off", Level::Warn).attr(
            "detail",
            "outbound mail is sent without an autonomy policy; pass --autonomy-policy-file \
             to limit who the agent may email and how often",
        ));
    }
}

impl MailSense {
    pub fn start(
        cfg: MailSenseConfig,
        sense_token: &str,
        host: Arc<dyn Connector>,
        adapter: Arc<dyn MailAdapter>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Result<Self, MailConfigError> {
        cfg.validate()?;
        let threads = Arc::new(match &cfg.threads_file {
            Some(path) => ThreadBook::open(path.clone())?,
            None => ThreadBook::in_memory(),
        });
        report_startup(&cfg, &threads, telemetry.as_ref());
        let shutdown = Arc::new(ShutdownSignal::default());
        let health = Arc::new(MailHealth::new());
        let handler = Arc::new(
            MailHandler::new(
                Arc::clone(&adapter),
                &cfg,
                Arc::clone(&threads),
                Arc::clone(&shutdown),
                Arc::clone(&telemetry),
            )
            .with_health(Arc::clone(&health)),
        );
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, sense_token, capabilities()),
            host,
            handler,
            Arc::clone(&telemetry),
        ));
        health.publish_to(&client);
        let seen = Arc::new(Mutex::new(SeenRing::new(8192)));
        let poller = if !cfg.poll_interval.is_zero() {
            let client_p = Arc::clone(&client);
            let adapter_p = Arc::clone(&adapter);
            let cfg_p = cfg.clone();
            let tele_p = Arc::clone(&telemetry);
            let shut_p = Arc::clone(&shutdown);
            let seen_p = Arc::clone(&seen);
            let threads_p = Arc::clone(&threads);
            let health_p = Arc::clone(&health);
            Some(std::thread::spawn(move || {
                while !shut_p.wait(cfg_p.poll_interval) {
                    let _ = poll_once(
                        &client_p,
                        adapter_p.as_ref(),
                        &cfg_p,
                        tele_p.as_ref(),
                        &seen_p,
                        &threads_p,
                        &health_p,
                    );
                }
            }))
        } else {
            None
        };
        Ok(Self {
            client,
            adapter,
            cfg,
            telemetry,
            shutdown,
            seen,
            threads,
            health,
            poller,
        })
    }

    /// Runs one synchronous poll cycle (useful for deterministic tests and on-demand sync).
    pub fn poll_now(&self) -> Result<usize, RpcError> {
        poll_once(
            &self.client,
            self.adapter.as_ref(),
            &self.cfg,
            self.telemetry.as_ref(),
            &self.seen,
            &self.threads,
            &self.health,
        )
    }

    pub fn client(&self) -> &SenseClient {
        &self.client
    }

    /// What `GET /health` answers now.
    pub fn health(&self) -> MailHealthReport {
        self.health
            .report(self.client.wait_connected(Duration::ZERO))
    }

    /// Serves `GET /health` on `listen`, a loopback address such as `127.0.0.1:18795`. The
    /// server holds no strong reference to the sense, so stop it before [`Self::stop`].
    pub fn serve_health(&self, listen: &str) -> std::io::Result<HealthServer> {
        let health = Arc::clone(&self.health);
        let client = Arc::downgrade(&self.client);
        HealthServer::start(
            listen,
            Box::new(move || {
                let connected = client
                    .upgrade()
                    .is_some_and(|c| c.wait_connected(Duration::ZERO));
                health.report(connected)
            }),
        )
    }

    pub fn wait_for_shutdown(&self) {
        while !self.shutdown.wait(Duration::from_secs(1)) {}
    }

    pub fn stop(mut self) {
        self.shutdown.trigger();
        if let Some(p) = self.poller.take() {
            let _ = p.join();
        }
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.shutdown();
        }
    }
}

enum ItemDisposition {
    Delivered,
    SettledWithoutDelivery,
    RetryLater,
}

fn poll_once(
    client: &SenseClient,
    adapter: &dyn MailAdapter,
    cfg: &MailSenseConfig,
    telemetry: &dyn TelemetrySink,
    seen: &Mutex<SeenRing>,
    threads: &ThreadBook,
    health: &MailHealth,
) -> Result<usize, RpcError> {
    let MailPoll {
        mut messages,
        sender_policies,
    } = match adapter.poll_inbound() {
        Ok(poll) => {
            health.record_poll_ok(now_ms());
            poll
        }
        Err(e) => {
            health.record_poll_failure();
            telemetry.emit(
                TelemetryEvent::new("sense_mail", "poll_failed", Level::Warn, now_ms())
                    .attr("adapter", adapter.name())
                    .attr("error", e.message.as_str()),
            );
            return Err(e);
        }
    };
    // Oldest first, so what someone wrote while they waited is read in the order they wrote it.
    messages.sort_by_key(|m| m.received_at_ms);
    let mut delivered = 0usize;
    for item in messages {
        // Done once for each place a message lands, so mail that waited starts its turn when
        // its sender is let in.
        let placement = classify_resolved_mail_placement(
            &sender_policies,
            &cfg.resolved_mailbox,
            &item.sender,
            item.authentication.as_ref(),
        )
        .placement;
        let key = format!("{placement:?}:{}", item.message_id);
        if lock(seen).contains(&key) {
            continue;
        }
        let done = process_item(
            client,
            &item,
            &sender_policies,
            cfg,
            adapter.name(),
            telemetry,
            threads,
        );
        match done {
            ItemDisposition::Delivered => {
                health.record_inbound(now_ms());
                lock(seen).insert(key);
                delivered += 1;
            }
            ItemDisposition::SettledWithoutDelivery => {
                lock(seen).insert(key);
            }
            ItemDisposition::RetryLater => {}
        }
    }
    Ok(delivered)
}

fn process_item(
    client: &SenseClient,
    item: &MailPollItem,
    sender_policies: &[MailSenderPolicyRecord],
    cfg: &MailSenseConfig,
    adapter_name: &str,
    telemetry: &dyn TelemetrySink,
    threads: &ThreadBook,
) -> ItemDisposition {
    let outcome = match evaluate_inbound_mail(&InboundMailInput {
        sender_policies,
        resolved: &cfg.resolved_mailbox,
        sender: &item.sender,
        authentication: item.authentication.as_ref(),
        raw_size: item.raw_size,
        encrypted: item.encrypted.as_ref(),
        plaintext_fallback: item.plaintext.as_ref(),
        private_keys: &cfg.private_keys,
    }) {
        Ok(o) => o,
        Err(e) => {
            telemetry.emit(
                TelemetryEvent::new("sense_mail", "decrypt_failed", Level::Warn, now_ms())
                    .attr("message_id", item.message_id.as_str())
                    .attr("error", e.to_string()),
            );
            return ItemDisposition::SettledWithoutDelivery;
        }
    };

    match outcome {
        InboundMailOutcome::QuarantinedBeforeParse { reason, .. } => {
            telemetry.emit(
                TelemetryEvent::new("sense_mail", "mail_quarantined", Level::Warn, now_ms())
                    .attr("message_id", item.message_id.as_str())
                    .attr("reason", reason),
            );
            ItemDisposition::SettledWithoutDelivery
        }
        InboundMailOutcome::RetainedWithoutDelivery { classification } => {
            telemetry.emit(
                TelemetryEvent::new("sense_mail", "mail_retained", Level::Info, now_ms())
                    .attr("message_id", item.message_id.as_str())
                    .attr("placement", format!("{:?}", classification.placement)),
            );
            ItemDisposition::SettledWithoutDelivery
        }
        InboundMailOutcome::ScreenerCandidate { sender, .. } => {
            // Body-safe: NEVER the subject or body of unscreened mail. Owner-private: never a
            // conversation with the sender, so no reply to the notice can reach them.
            let held = match normalize_mail_address(&sender) {
                Ok(_) => "until `mail_sender` lets them in",
                Err(_) => "because nothing proves that address wrote it",
            };
            let params = InboundParams {
                idempotency_key: format!("mail:screener:{}", item.message_id),
                transport: TRANSPORT.into(),
                conversation_id: OWNER_PRIVATE_SCREENER.into(),
                thread_id: None,
                sender_external_id: SCREENER_SENDER_ID.into(),
                sent_at: item.received_at_ms,
                content_blocks: vec![ContentBlock::Text {
                    text: format!(
                        "New unscreened email in Screener from {sender}. Its subject and body \
                         are withheld {held}. This is a private notice: replies here are \
                         not emailed to anyone."
                    ),
                }],
                attachments: vec![],
                transport_meta: json!({
                    "adapter": adapter_name,
                    "placement": "screener",
                    "owner_private": true,
                    "audience": "owner",
                    "reply_policy": "withheld",
                    "screened_sender": sender,
                    "body_redacted": true,
                    "message_id": item.message_id,
                    "untrusted_external_evidence": true,
                }),
            };
            if client.send_inbound(&params).is_ok() {
                ItemDisposition::Delivered
            } else {
                ItemDisposition::RetryLater
            }
        }
        InboundMailOutcome::DeliveredToImbox { envelope, .. } => {
            let sender =
                normalize_mail_address(&item.sender).unwrap_or_else(|_| item.sender.clone());
            let thread = thread_root(&envelope, &item.message_id);
            // Remembered before the turn starts, so its reply finds the subject and headers.
            let context =
                ReplyContext::from_envelope(&sender, &thread, &envelope, item.received_at_ms);
            if let Err(e) = threads.remember(context) {
                telemetry.emit(
                    event("threads_save_failed", Level::Warn)
                        .attr("message_id", item.message_id.as_str())
                        .attr("error", e.to_string()),
                );
            }
            let text = format!("Subject: {}\n\n{}", envelope.subject, envelope.text);
            let params = InboundParams {
                idempotency_key: format!("mail:imbox:{}", item.message_id),
                transport: TRANSPORT.into(),
                conversation_id: sender.clone(),
                thread_id: Some(thread),
                sender_external_id: sender,
                sent_at: item.received_at_ms,
                content_blocks: vec![ContentBlock::Text { text }],
                attachments: vec![],
                transport_meta: json!({
                    "adapter": adapter_name,
                    "placement": "imbox",
                    // The Screener let this sender in.
                    "admitted": true,
                    "message_id": item.message_id,
                    "subject": envelope.subject,
                    "untrusted_external_evidence": true,
                }),
            };
            if client.send_inbound(&params).is_ok() {
                ItemDisposition::Delivered
            } else {
                ItemDisposition::RetryLater
            }
        }
    }
}
