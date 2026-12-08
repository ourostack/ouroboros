//! `MailSense` & `MailHandler`: polls configured mail adapters, applies auth-failure quarantine
//! ordering before body decryption/parsing, sends body-safe Screener notices vs Imbox inbound
//! turns over Sense Protocol v1, and enforces outbound policy gates.

use crate::adapters::{MailAdapter, MailOutboundRequest, MailPollItem};
use crate::contract::{
    InboundMailInput, InboundMailOutcome, MailAutonomyPolicy, MailConfigError,
    MailSenderPolicyRecord, ResolvedMailAddress, evaluate_autonomy_policy, evaluate_inbound_mail,
    reject_embedded_smtp,
};
use crate::{SENSE_ID, TRANSPORT};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock, DeliveryReceipt, InboundParams, OutboundKind,
    OutboundParams, RpcError, SenseClient, SenseHandler, code, now_ms,
};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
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
        actions: vec![],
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
    pub sender_policies: Vec<MailSenderPolicyRecord>,
    pub private_keys: BTreeMap<String, String>,
    pub autonomy_policy: Option<MailAutonomyPolicy>,
    pub poll_interval: Duration,
    /// Must always remain `false`; any `true` fails closed with `EmbeddedSmtpRemoved`.
    pub embedded_smtp_enabled: bool,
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
    shutdown: Arc<ShutdownSignal>,
    paused: AtomicBool,
    receipts: Mutex<HashMap<String, DeliveryReceipt>>,
    recent_sends: Mutex<VecDeque<u64>>,
}

impl MailHandler {
    pub fn new(
        adapter: Arc<dyn MailAdapter>,
        mailbox_address: String,
        agent_id: String,
        autonomy_policy: Option<MailAutonomyPolicy>,
        shutdown: Arc<ShutdownSignal>,
    ) -> Self {
        Self {
            adapter,
            mailbox_address,
            agent_id,
            autonomy_policy,
            shutdown,
            paused: AtomicBool::new(false),
            receipts: Mutex::new(HashMap::new()),
            recent_sends: Mutex::new(VecDeque::new()),
        }
    }
}

impl SenseHandler for MailHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if let Some(r) = lock(&self.receipts).get(&p.idempotency_key).cloned() {
            return Ok(r);
        }
        if self.paused.load(Ordering::SeqCst) {
            return Err(RpcError::new(code::RETRYABLE, "mail sense is paused"));
        }
        if !matches!(p.kind, OutboundKind::Message | OutboundKind::StreamFinal) {
            return Ok(DeliveryReceipt {
                external_message_id: format!("mail-stream-skip:{}", p.idempotency_key),
                delivered_at: now_ms(),
            });
        }
        let recipients = vec![p.conversation_id.clone()];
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
        let subject = p
            .thread_id
            .as_deref()
            .map(|t| format!("Re: {t}"))
            .unwrap_or_else(|| "Message from agent".into());
        let id = self.adapter.send_outbound(&MailOutboundRequest {
            idempotency_key: p.idempotency_key.clone(),
            from: self.mailbox_address.clone(),
            to: recipients,
            subject,
            text: p.text,
            in_reply_to: p.thread_id,
        })?;
        let mut recent = lock(&self.recent_sends);
        recent.push_back(now);
        while recent.len() > 1024 {
            recent.pop_front();
        }
        drop(recent);
        let receipt = DeliveryReceipt {
            external_message_id: id,
            delivered_at: now,
        };
        lock(&self.receipts).insert(p.idempotency_key, receipt.clone());
        Ok(receipt)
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
    poller: Option<std::thread::JoinHandle<()>>,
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
        let shutdown = Arc::new(ShutdownSignal::default());
        let handler = Arc::new(MailHandler::new(
            Arc::clone(&adapter),
            cfg.resolved_mailbox.address.clone(),
            cfg.resolved_mailbox.agent_id.clone(),
            cfg.autonomy_policy.clone(),
            Arc::clone(&shutdown),
        ));
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, sense_token, capabilities()),
            host,
            handler,
            Arc::clone(&telemetry),
        ));
        let seen = Arc::new(Mutex::new(SeenRing::new(8192)));
        let poller = if !cfg.poll_interval.is_zero() {
            let client_p = Arc::clone(&client);
            let adapter_p = Arc::clone(&adapter);
            let cfg_p = cfg.clone();
            let tele_p = Arc::clone(&telemetry);
            let shut_p = Arc::clone(&shutdown);
            let seen_p = Arc::clone(&seen);
            Some(std::thread::spawn(move || {
                while !shut_p.wait(cfg_p.poll_interval) {
                    let _ = poll_once(
                        &client_p,
                        adapter_p.as_ref(),
                        &cfg_p,
                        tele_p.as_ref(),
                        &seen_p,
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
        )
    }

    pub fn client(&self) -> &SenseClient {
        &self.client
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
) -> Result<usize, RpcError> {
    let items = adapter.poll_inbound()?;
    let mut delivered = 0usize;
    for item in items {
        if lock(seen).contains(&item.message_id) {
            continue;
        }
        match process_item(client, &item, cfg, adapter.name(), telemetry) {
            ItemDisposition::Delivered => {
                lock(seen).insert(item.message_id);
                delivered += 1;
            }
            ItemDisposition::SettledWithoutDelivery => {
                lock(seen).insert(item.message_id);
            }
            ItemDisposition::RetryLater => {}
        }
    }
    Ok(delivered)
}

fn process_item(
    client: &SenseClient,
    item: &MailPollItem,
    cfg: &MailSenseConfig,
    adapter_name: &str,
    telemetry: &dyn TelemetrySink,
) -> ItemDisposition {
    let outcome = match evaluate_inbound_mail(&InboundMailInput {
        sender_policies: &cfg.sender_policies,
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
            // Strictly body-safe notice: NEVER includes subject/body text of unscreened mail.
            let params = InboundParams {
                idempotency_key: format!("mail:screener:{}", item.message_id),
                transport: TRANSPORT.into(),
                conversation_id: sender.clone(),
                thread_id: None,
                sender_external_id: sender.clone(),
                sent_at: item.received_at_ms,
                content_blocks: vec![ContentBlock::Text {
                    text: format!(
                        "New unscreened email waiting in Screener from {sender} (body withheld pending Screener decision)."
                    ),
                }],
                attachments: vec![],
                transport_meta: json!({
                    "adapter": adapter_name,
                    "placement": "screener",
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
            let text = format!("Subject: {}\n\n{}", envelope.subject, envelope.text);
            let params = InboundParams {
                idempotency_key: format!("mail:imbox:{}", item.message_id),
                transport: TRANSPORT.into(),
                conversation_id: item.sender.clone(),
                thread_id: envelope.in_reply_to.clone(),
                sender_external_id: item.sender.clone(),
                sent_at: item.received_at_ms,
                content_blocks: vec![ContentBlock::Text { text }],
                attachments: vec![],
                transport_meta: json!({
                    "adapter": adapter_name,
                    "placement": "imbox",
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
