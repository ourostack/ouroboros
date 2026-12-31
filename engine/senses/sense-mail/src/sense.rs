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
    MailSenderPolicyAction, MailSenderPolicyMatch, MailSenderPolicyRecord, ResolvedMailAddress,
    SenderPolicyMatchKind, classify_resolved_mail_placement, evaluate_autonomy_policy,
    evaluate_inbound_mail, normalize_mail_address, reject_embedded_smtp,
};
use crate::health::{HealthServer, MailHealth, MailHealthReport};
use crate::threads::{ReplyContext, ThreadBook, thread_root};
use crate::{SENSE_ID, TRANSPORT};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, Capabilities, ClientConfig, ContentBlock,
    DeliveryReceipt, InboundAck, InboundParams, OffsetFile, OutboundKind, OutboundParams, RpcError,
    SenseClient, SenseHandler, code, now_ms,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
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
    /// Where reply contexts and outbound receipts are kept across restarts.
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
    receipts: MailReceipts,
    recent_sends: Mutex<VecDeque<u64>>,
    health: Arc<MailHealth>,
    /// Where mail goes to the host from, once the sense has started.
    intake: OnceLock<(Weak<SenseClient>, Arc<Intake>)>,
}

/// Teams chose 512 in December 2026 as far more than one agent sends during the host's
/// ten-minute resend window; use the same retention for mail receipts.
const REMEMBERED_MAIL_RECEIPTS: usize = 512;

#[derive(Clone, Serialize, Deserialize)]
enum MailReceiptState {
    Sending,
    Delivered(DeliveryReceipt),
}

#[derive(Default, Serialize, Deserialize)]
struct SavedMailReceipts(Vec<(String, MailReceiptState)>);

struct MailReceipts {
    file: Option<OffsetFile<SavedMailReceipts>>,
    entries: Mutex<Vec<(String, MailReceiptState)>>,
}

enum BeginMailSend {
    Started,
    Delivered(DeliveryReceipt),
    Unconfirmed,
}

impl MailReceipts {
    fn open(file: Option<PathBuf>) -> io::Result<Self> {
        let file = file.map(OffsetFile::<SavedMailReceipts>::new);
        let entries = file
            .as_ref()
            .map(OffsetFile::load)
            .transpose()?
            .flatten()
            .unwrap_or_default()
            .0;
        Ok(Self {
            file,
            entries: Mutex::new(entries),
        })
    }

    fn state(&self, key: &str) -> Option<MailReceiptState> {
        lock(&self.entries)
            .iter()
            .find(|(saved, _)| saved == key)
            .map(|(_, state)| state.clone())
    }

    fn begin(&self, key: &str) -> io::Result<BeginMailSend> {
        let mut entries = lock(&self.entries);
        if let Some((_, state)) = entries.iter().find(|(saved, _)| saved == key) {
            return Ok(match state {
                MailReceiptState::Sending => BeginMailSend::Unconfirmed,
                MailReceiptState::Delivered(receipt) => BeginMailSend::Delivered(receipt.clone()),
            });
        }
        let mut next = entries.clone();
        next.push((key.to_string(), MailReceiptState::Sending));
        Self::trim(&mut next);
        if let Some(file) = &self.file {
            file.save(&SavedMailReceipts(next.clone()))?;
        }
        *entries = next;
        Ok(BeginMailSend::Started)
    }

    fn complete(&self, key: &str, receipt: &DeliveryReceipt) -> io::Result<()> {
        let mut entries = lock(&self.entries);
        let mut next = entries.clone();
        let Some(index) = next.iter().position(|(saved, _)| saved == key) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "mail send has no in-progress receipt",
            ));
        };
        next.remove(index);
        next.push((
            key.to_string(),
            MailReceiptState::Delivered(receipt.clone()),
        ));
        Self::trim(&mut next);
        if let Some(file) = &self.file {
            file.save(&SavedMailReceipts(next.clone()))?;
        }
        *entries = next;
        Ok(())
    }

    fn clear_sending(&self, key: &str) -> io::Result<()> {
        let mut entries = lock(&self.entries);
        let mut next = entries.clone();
        let Some(index) = next
            .iter()
            .position(|(saved, state)| saved == key && matches!(state, MailReceiptState::Sending))
        else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "mail send has no in-progress receipt",
            ));
        };
        next.remove(index);
        if let Some(file) = &self.file {
            file.save(&SavedMailReceipts(next.clone()))?;
        }
        *entries = next;
        Ok(())
    }

    fn trim(entries: &mut Vec<(String, MailReceiptState)>) {
        while entries
            .iter()
            .filter(|(_, state)| matches!(state, MailReceiptState::Delivered(_)))
            .count()
            > REMEMBERED_MAIL_RECEIPTS
        {
            let Some(oldest) = entries
                .iter()
                .position(|(_, state)| matches!(state, MailReceiptState::Delivered(_)))
            else {
                break;
            };
            entries.remove(oldest);
        }
    }
}

impl MailHandler {
    pub fn new(
        adapter: Arc<dyn MailAdapter>,
        cfg: &MailSenseConfig,
        threads: Arc<ThreadBook>,
        shutdown: Arc<ShutdownSignal>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Result<Self, MailConfigError> {
        let receipts_file = cfg
            .threads_file
            .as_ref()
            .map(|path| path.with_file_name("outbound-receipts.json"));
        let receipts = MailReceipts::open(receipts_file).map_err(|e| {
            MailConfigError::Invalid(format!("cannot load mail outbound receipts: {e}"))
        })?;
        Ok(Self {
            adapter,
            mailbox_address: cfg.resolved_mailbox.address.clone(),
            agent_id: cfg.resolved_mailbox.agent_id.clone(),
            autonomy_policy: cfg.autonomy_policy.clone(),
            threads,
            telemetry,
            shutdown,
            paused: AtomicBool::new(false),
            receipts,
            recent_sends: Mutex::new(VecDeque::new()),
            health: Arc::new(MailHealth::new()),
            intake: OnceLock::new(),
        })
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

    /// Saves a decision on a sender. Letting one in also starts turns on what they wrote while
    /// they waited, and says on how many messages. Decisions are saved one at a time, and one that
    /// waited too long isn't, so it can't replace a newer one.
    fn decide(&self, d: &Decision, deadline: u64) -> Result<Value, RpcError> {
        let nothing_done = |why: &str| {
            RpcError::new(
                code::RETRYABLE,
                format!("{why}, so nothing was decided; it's safe to repeat"),
            )
        };
        let started = self.intake.get().and_then(|(c, i)| Some((c.upgrade()?, i)));
        let Some((client, intake)) = started else {
            return Err(nothing_done("the mail sense is still starting"));
        };
        let stop_at = deadline.saturating_sub(ANSWER_MARGIN_MS);
        let _reading = lock(&intake.reading);
        if now_ms() >= stop_at {
            return Err(nothing_done("reading the mailbox took too long"));
        }
        let changed = self.adapter.decide_sender(&d.sender, d.action, &d.reason)?;
        if d.action != MailSenderPolicyAction::Allow {
            return Ok(json!({"changed": changed}));
        }
        let brought = intake.bring_waiting(&client, d, stop_at)?;
        Ok(json!({
            "changed": changed,
            "started": brought.started,
            "could_not_start": brought.could_not_start,
            "more": brought.more,
        }))
    }
}

#[derive(Deserialize)]
struct Decision {
    sender: String,
    action: MailSenderPolicyAction,
    reason: String,
}

impl SenseHandler for MailHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        match self.receipts.state(&p.idempotency_key) {
            Some(MailReceiptState::Delivered(receipt)) => return Ok(receipt),
            Some(MailReceiptState::Sending) => {
                return Err(mail_send_unconfirmed(
                    "a previous send may already have left",
                ));
            }
            None => {}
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
        if p.waits_for_resume() && self.paused.load(Ordering::SeqCst) {
            return Err(RpcError::paused("mail sense is paused"));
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
        match self.receipts.begin(&p.idempotency_key) {
            Ok(BeginMailSend::Started) => {}
            Ok(BeginMailSend::Delivered(receipt)) => return Ok(receipt),
            Ok(BeginMailSend::Unconfirmed) => {
                return Err(mail_send_unconfirmed(
                    "a previous send may already have left",
                ));
            }
            Err(e) => {
                return Err(RpcError::new(
                    code::RETRYABLE,
                    format!(
                        "mail receipt could not be saved, so nothing was sent; it is safe to retry ({e})"
                    ),
                ));
            }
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
                if e.code == code::TERMINAL {
                    if let Err(clear_error) = self.receipts.clear_sending(&p.idempotency_key) {
                        return Err(RpcError::new(
                            code::TERMINAL,
                            format!(
                                "{} (could not clear the in-progress receipt: {clear_error})",
                                e.message
                            ),
                        ));
                    }
                    return Err(e);
                }
                return Err(mail_send_unconfirmed(
                    "the mail command did not confirm whether it sent the email",
                ));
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
        if let Err(e) = self.receipts.complete(&p.idempotency_key, &receipt) {
            return Err(mail_send_unconfirmed(&format!(
                "the email was sent, but its receipt could not be saved ({e})"
            )));
        }
        Ok(receipt)
    }

    fn execute_action(&self, request: &ActionRequest) -> ActionResult {
        let decided = if request.action == ActionName::MailDecideSender {
            serde_json::from_value::<Decision>(request.args.clone())
                .map_err(|e| RpcError::new(code::TERMINAL, e.to_string()))
                .and_then(|d| self.decide(&d, request.deadline))
        } else {
            Err(RpcError::new(
                code::UNSUPPORTED,
                format!("mail can't do `{}`", request.action.as_str()),
            ))
        };
        match decided {
            Ok(done) => ActionResult::ok(&request.request_id, done),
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

fn mail_send_unconfirmed(detail: &str) -> RpcError {
    RpcError::new(
        code::UNCONFIRMED,
        format!("{detail}. Do not resend; check the Sent folder first."),
    )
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
    intake: Arc<Intake>,
    shutdown: Arc<ShutdownSignal>,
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
            "reply threads or outbound receipts are kept in memory only, so a restart can lose \
             reply context or confirmation that an email was sent; pass --state-dir to keep them",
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
            )?
            .with_health(Arc::clone(&health)),
        );
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, sense_token, capabilities()),
            host,
            Arc::clone(&handler) as Arc<dyn SenseHandler>,
            Arc::clone(&telemetry),
        ));
        health.publish_to(&client);
        let poll_interval = cfg.poll_interval;
        let intake = Arc::new(Intake {
            adapter,
            cfg,
            telemetry,
            seen: Mutex::new(SeenRing::new(8192)),
            threads,
            health: Arc::clone(&health),
            shutdown: Arc::clone(&shutdown),
            reading: Mutex::new(()),
        });
        let _ = (handler.intake).set((Arc::downgrade(&client), Arc::clone(&intake)));
        let poller = (!poll_interval.is_zero()).then(|| {
            let client = Arc::clone(&client);
            let intake = Arc::clone(&intake);
            let shutdown = Arc::clone(&shutdown);
            std::thread::spawn(move || {
                while !shutdown.wait(poll_interval) {
                    let _ = intake.poll(&client);
                }
            })
        });
        Ok(Self {
            client,
            intake,
            shutdown,
            health,
            poller,
        })
    }

    /// Runs one synchronous poll cycle (useful for deterministic tests and on-demand sync).
    pub fn poll_now(&self) -> Result<usize, RpcError> {
        self.intake.poll(&self.client)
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
    /// The host has it, and said whether it had it before and whether a turn answers it.
    Delivered(InboundAck),
    SettledWithoutDelivery,
    RetryLater,
}

fn hand_to_host(client: &SenseClient, params: &InboundParams) -> ItemDisposition {
    match client.send_inbound(params) {
        Ok(ack) => ItemDisposition::Delivered(ack),
        Err(_) => ItemDisposition::RetryLater,
    }
}

/// How many waiting messages one decision starts turns on, at most. The daemon queues 64 for all
/// senses together, and turns away everyone's messages beyond that.
// 25: Claude 2026-12-27, for #4079, as many as one mailbox read already hands over; derived
const MAX_STARTED: usize = 25;
/// How long before an action's deadline to stop, so its answer still gets there: one request to
/// the mail service may take 15 seconds. Same author and date.
const ANSWER_MARGIN_MS: u64 = 15_000;

/// What letting someone in did with the mail they had waiting.
#[derive(Default)]
struct Brought {
    started: usize,
    /// Those that can't be opened, failed the sender check, or are from someone the host refuses.
    could_not_start: usize,
    /// Whether some may be left for a repeat.
    more: bool,
}

/// Mail on its way from the mailbox to the host.
struct Intake {
    adapter: Arc<dyn MailAdapter>,
    cfg: MailSenseConfig,
    telemetry: Arc<dyn TelemetrySink>,
    seen: Mutex<SeenRing>,
    threads: Arc<ThreadBook>,
    health: Arc<MailHealth>,
    shutdown: Arc<ShutdownSignal>,
    /// Held while mail is read and handed over, or a sender is decided on, so letting someone in
    /// counts all it starts.
    reading: Mutex<()>,
}

impl Intake {
    /// Reads the mailbox's newest mail, and says how much of it went to the host.
    fn poll(&self, client: &SenseClient) -> Result<usize, RpcError> {
        let _reading = lock(&self.reading);
        let MailPoll {
            mut messages,
            sender_policies,
        } = match self.adapter.poll_inbound() {
            Ok(poll) => {
                self.health.record_poll_ok(now_ms());
                poll
            }
            Err(e) => {
                self.health.record_poll_failure();
                self.telemetry.emit(
                    event("poll_failed", Level::Warn)
                        .attr("adapter", self.adapter.name())
                        .attr("error", e.message.as_str()),
                );
                return Err(e);
            }
        };
        // Oldest first, so what someone wrote while they waited is read in the order they wrote it.
        messages.sort_by_key(|m| m.received_at_ms);
        let mut delivered = 0;
        for item in &messages {
            if let Some(ItemDisposition::Delivered(_)) =
                self.take_in(client, item, &sender_policies)
            {
                delivered += 1;
            }
        }
        Ok(delivered)
    }

    /// Hands the host what the sender just let in by `d` wrote while they waited, however old,
    /// until `stop_at`. None starts a turn twice: the host knows each message it has had, even
    /// after a restart. The caller holds `reading`.
    fn bring_waiting(
        &self,
        client: &SenseClient,
        d: &Decision,
        stop_at: u64,
    ) -> Result<Brought, RpcError> {
        let decided = [MailSenderPolicyRecord {
            schema_version: 1,
            policy_id: "just-let-in".into(),
            agent_id: self.cfg.resolved_mailbox.agent_id.clone(),
            scope: "native".into(),
            matcher: MailSenderPolicyMatch {
                kind: SenderPolicyMatchKind::Email,
                value: d.sender.clone(),
            },
            action: d.action,
            reason: d.reason.clone(),
            created_at: String::new(),
        }];
        let unfinished = |started: usize, code: i64, why: &str| {
            let next = match code {
                code::RETRYABLE => " Repeat this to bring the rest; nothing starts twice.",
                _ => "",
            };
            RpcError::new(
                code,
                format!(
                    "They are let in, and {started} of their waiting messages started turns, but \
                     not all of them could be brought: {why}.{next}"
                ),
            )
        };
        let mut brought = Brought::default();
        let mut after = None;
        loop {
            let page = (self.adapter.waiting_from(&d.sender, after.as_deref()))
                .map_err(|e| unfinished(brought.started, e.code, &e.message))?;
            for item in &page.messages {
                if brought.started == MAX_STARTED || self.out_of_time(stop_at) {
                    brought.more = true;
                    return Ok(brought);
                }
                match self.take_in(client, item, &decided) {
                    None => {}
                    Some(ItemDisposition::Delivered(ack)) if ack.duplicate => {}
                    Some(ItemDisposition::Delivered(ack)) if ack.accepted => brought.started += 1,
                    Some(ItemDisposition::RetryLater) => {
                        let why = "the daemon is busy or away";
                        return Err(unfinished(brought.started, code::RETRYABLE, why));
                    }
                    Some(_) => brought.could_not_start += 1,
                }
            }
            let Some(next) = page.next else {
                return Ok(brought);
            };
            if self.out_of_time(stop_at) {
                brought.more = true;
                return Ok(brought);
            }
            after = Some(next);
        }
    }

    fn out_of_time(&self, stop_at: u64) -> bool {
        now_ms() >= stop_at || self.shutdown.wait(Duration::ZERO)
    }

    /// Hands one message to the host, once for each place it lands, so mail that waited starts its
    /// turn when its sender is let in. `None`: that was done before.
    fn take_in(
        &self,
        client: &SenseClient,
        item: &MailPollItem,
        sender_policies: &[MailSenderPolicyRecord],
    ) -> Option<ItemDisposition> {
        let placement = classify_resolved_mail_placement(
            sender_policies,
            &self.cfg.resolved_mailbox,
            &item.sender,
            item.authentication.as_ref(),
        )
        .placement;
        let key = format!("{placement:?}:{}", item.message_id);
        if lock(&self.seen).contains(&key) {
            return None;
        }
        let done = process_item(
            client,
            item,
            sender_policies,
            &self.cfg,
            self.adapter.name(),
            self.telemetry.as_ref(),
            &self.threads,
        );
        if let ItemDisposition::Delivered(_) = done {
            self.health.record_inbound(now_ms());
        }
        if !matches!(done, ItemDisposition::RetryLater) {
            lock(&self.seen).insert(key);
        }
        Some(done)
    }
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
            hand_to_host(client, &params)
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
            hand_to_host(client, &params)
        }
    }
}
