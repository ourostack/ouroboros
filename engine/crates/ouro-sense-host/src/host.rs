//! The host: one pipeline for every sense. Inbound is journaled before it is acknowledged,
//! conversations are served one turn at a time in arrival order, every outbound write is
//! journaled as `attempted` before it happens, and recovery after a crash stops and
//! reconciles rather than guessing.

use crate::auth::Authenticator;
use crate::compose;
use crate::config::HostConfig;
use crate::control::{self, CONTROL_MIN_TRUST, ControlIntent};
use crate::friends::FriendDirectory;
use crate::identity::{self, BoundSender};
use crate::link::{LinkError, SenseLink, lock};
use crate::media::{self, AttachmentError, OutboundFile, OutboundMedia, ReadScope};
use crate::notice::{Notice, NoticeOutcome, NoticeRouter};
use crate::runner::{ApprovalDecision, ApprovalPrompt, TurnReply, TurnRequest, TurnRunner};
use ouro_arc::{
    ArcStore, AttemptOutcome, DEFAULT_QUERY_MAX_BYTES, InboundEvent, InboundOutcome, QueryOptions,
    RecoveryDecision, SideEffectAttempt, TurnStart,
};
use ouro_core::exec::{CancelToken, Clock, Trust};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::{FrameReader, FrameWriter};
use ouro_sense_sdk::{
    ActionAuthorize, ActionCancel, ActionName, ActionRequest, ActionResult, AttachmentRef, BargeIn,
    ComposedUi, ContentBlock, Decision, DeliveryReceipt, Frame, HandshakeParams, HandshakeResult,
    HealthReport, InboundAck, InboundParams, OutboundKind, OutboundParams, PauseParams, RpcError,
    TypingParams, TypingState, UiAction, UiFact, UiStyle, code, method,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const ACTION_ACTION_TTL_MS: u64 = 60_000;

/// Transports where an inline reply stays part of one ongoing conversation: the turn joins
/// the conversation's session and the model is told which message it replies to, rather than
/// starting a fresh session per thread.
const UNIFIED_THREAD_TRANSPORTS: &[&str] = &["imessage"];

/// Most characters of a replied-to message the turn text quotes.
pub const QUOTE_SNIPPET_CHARS: usize = 240;

/// Longest message id the host looks up when quoting a reply; longer ones are not ids.
const MAX_QUOTED_ID_CHARS: usize = 512;

/// Something a person should look at: surfaced, never acted on automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub kind: String,
    pub key: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActionError {
    #[error("sense `{0}` is not connected")]
    NotConnected(String),
    #[error("unknown action request `{0}`")]
    UnknownRequest(String),
    #[error("approver trust {have:?} is below the required {need:?}")]
    InsufficientTrust { have: Trust, need: Trust },
    #[error("action request `{0}` was not sent: {1}")]
    Send(String, String),
}

struct Job {
    sense_id: String,
    key: String,
    params: InboundParams,
}

#[derive(Default)]
struct Conv {
    queue: VecDeque<Job>,
    running: bool,
}

#[derive(Clone)]
struct PendingApproval {
    session_id: String,
    out_key: String,
    prompt: ApprovalPrompt,
    ui: ComposedUi,
}

struct ActionEntry {
    sense_id: String,
    request: ActionRequest,
    result: Option<ActionResult>,
}

pub struct HostParts {
    pub config: HostConfig,
    pub store: ArcStore,
    pub friends: Arc<dyn FriendDirectory>,
    pub runner: Arc<dyn TurnRunner>,
    pub clock: Arc<dyn Clock>,
    pub telemetry: Arc<dyn TelemetrySink>,
}

struct Inner {
    config: HostConfig,
    auth: Authenticator,
    store: ArcStore,
    friends: Arc<dyn FriendDirectory>,
    runner: Arc<dyn TurnRunner>,
    clock: Arc<dyn Clock>,
    telemetry: Arc<dyn TelemetrySink>,
    notices: NoticeRouter,
    links: Mutex<HashMap<String, Arc<SenseLink>>>,
    health: Mutex<HashMap<String, HealthReport>>,
    convs: Mutex<HashMap<String, Conv>>,
    active_keys: Mutex<HashSet<String>>,
    queued: AtomicUsize,
    idle: (Mutex<()>, Condvar),
    approvals: Mutex<HashMap<String, PendingApproval>>,
    cancels: Mutex<HashMap<String, CancelToken>>,
    actions: Mutex<HashMap<String, ActionEntry>>,
    action_cv: Condvar,
    action_seq: AtomicU64,
    alerts: Mutex<Vec<Alert>>,
}

#[derive(Clone)]
pub struct Host {
    inner: Arc<Inner>,
}

fn conv_key(transport: &str, conversation_id: &str) -> String {
    format!("{transport}:{conversation_id}")
}

fn digest_of(v: &Value) -> String {
    Sha256::digest(ouro_sense_sdk::canonical_json(v).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Host {
    pub fn new(parts: HostParts) -> Self {
        let notices = NoticeRouter::new(parts.store.clone(), &parts.config);
        Self {
            inner: Arc::new(Inner {
                auth: Authenticator::from_config(&parts.config),
                config: parts.config,
                store: parts.store,
                friends: parts.friends,
                runner: parts.runner,
                clock: parts.clock,
                telemetry: parts.telemetry,
                notices,
                links: Mutex::new(HashMap::new()),
                health: Mutex::new(HashMap::new()),
                convs: Mutex::new(HashMap::new()),
                active_keys: Mutex::new(HashSet::new()),
                queued: AtomicUsize::new(0),
                idle: (Mutex::new(()), Condvar::new()),
                approvals: Mutex::new(HashMap::new()),
                cancels: Mutex::new(HashMap::new()),
                actions: Mutex::new(HashMap::new()),
                action_cv: Condvar::new(),
                action_seq: AtomicU64::new(1),
                alerts: Mutex::new(Vec::new()),
            }),
        }
    }

    pub fn store(&self) -> &ArcStore {
        &self.inner.store
    }

    pub fn notices(&self) -> &NoticeRouter {
        &self.inner.notices
    }

    pub fn take_alerts(&self) -> Vec<Alert> {
        std::mem::take(&mut *lock(&self.inner.alerts))
    }

    pub fn health(&self, sense_id: &str) -> Option<HealthReport> {
        lock(&self.inner.health).get(sense_id).cloned()
    }

    pub fn is_connected(&self, sense_id: &str) -> bool {
        lock(&self.inner.links)
            .get(sense_id)
            .is_some_and(|l| l.is_open())
    }

    /// Blocks until every accepted turn has finished (for tests and orderly shutdown).
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let (m, cv) = &self.inner.idle;
        let mut guard = lock(m);
        while self.inner.queued.load(Ordering::SeqCst) > 0 {
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            guard = cv
                .wait_timeout(guard, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        true
    }

    pub fn shutdown(&self) {
        let links: Vec<_> = lock(&self.inner.links).values().cloned().collect();
        for l in links {
            l.close();
        }
    }

    fn now(&self) -> u64 {
        self.inner.clock.now_ms()
    }

    fn emit(&self, name: &str, level: Level, attrs: &[(&str, Value)]) {
        let mut e = TelemetryEvent::new("sense_host", name, level, self.now());
        for (k, v) in attrs {
            e = e.attr(k, v.clone());
        }
        self.inner.telemetry.emit(e);
    }

    fn alert(&self, kind: &str, key: &str, detail: &str) {
        self.emit(
            "alert",
            Level::Warn,
            &[("kind", json!(kind)), ("key", json!(key))],
        );
        lock(&self.inner.alerts).push(Alert {
            kind: kind.into(),
            key: key.into(),
            detail: detail.into(),
        });
    }

    // ---- connection ----------------------------------------------------------------------

    /// Serves one plugin connection to its end: authenticated handshake, then frames.
    pub fn serve_connection(&self, conn: ouro_sense_sdk::transport::Connection) {
        let ouro_sense_sdk::transport::Connection {
            reader,
            writer,
            closer,
        } = conn;
        let max_frame =
            usize::try_from(self.inner.config.limits.max_frame_bytes).unwrap_or(1024 * 1024);
        let mut frames = FrameReader::new(reader, max_frame);
        let mut out = FrameWriter::new(writer);
        let Ok(Some(Frame::Request {
            id,
            method: m,
            params,
        })) = frames.next_frame()
        else {
            closer();
            return;
        };
        let reject = |out: &mut FrameWriter, c: i64, msg: &str| {
            let _ = out.send(&Frame::err(id, RpcError::new(c, msg)));
            closer();
        };
        if m != method::HANDSHAKE {
            return reject(&mut out, code::INVALID_REQUEST, "handshake required first");
        }
        let Ok(hello) = serde_json::from_value::<HandshakeParams>(params) else {
            return reject(&mut out, code::INVALID_PARAMS, "bad handshake");
        };
        if !self.inner.auth.verify(&hello.sense_id, &hello.token) {
            self.emit(
                "auth_rejected",
                Level::Warn,
                &[("sense_id", json!(hello.sense_id))],
            );
            return reject(&mut out, code::UNAUTHENTICATED, "authentication failed");
        }
        if hello.protocol_version.split('.').next() != Some("1") {
            return reject(&mut out, code::UNSUPPORTED, "unsupported protocol version");
        }
        let mut limits = self.inner.config.limits.clone();
        limits.max_inflight = limits.max_inflight.min(hello.max_inflight.max(1));
        let nonce = self.new_nonce(&hello.sense_id);
        let paused = self.inner.notices.is_paused().unwrap_or(false);
        let result = HandshakeResult {
            agent_id: self.inner.config.agent_id.clone(),
            session_nonce: nonce.clone(),
            limits: limits.clone(),
            paused,
        };
        let link = Arc::new(SenseLink::new(
            &hello.sense_id,
            hello.capabilities,
            limits,
            nonce,
            out,
            closer,
        ));
        // Snapshot pre-existing crash recovery synchronously BEFORE answering handshake so
        // newly arriving inbound frames can never be double-enqueued by `recover_incomplete`.
        let (retries, replays) = self.plan_recovery(&hello.sense_id);
        // Registered before the plugin can see the answer: a sense that has seen its handshake
        // succeed is already addressable by `request_action`.
        let mut replaced = None;
        let answered = link.accept(&Frame::ok(id, &result), || {
            replaced = lock(&self.inner.links).insert(hello.sense_id.clone(), Arc::clone(&link));
        });
        if let Some(old) = replaced {
            old.close();
        }
        if !answered {
            let mut links = lock(&self.inner.links);
            if links
                .get(&hello.sense_id)
                .is_some_and(|l| Arc::ptr_eq(l, &link))
            {
                links.remove(&hello.sense_id);
            }
            drop(links);
            self.emit(
                "handshake_failed",
                Level::Warn,
                &[("sense_id", json!(hello.sense_id))],
            );
            return;
        }
        self.emit(
            "connected",
            Level::Info,
            &[("sense_id", json!(hello.sense_id))],
        );
        if !retries.is_empty() || !replays.is_empty() {
            let host = self.clone();
            let link = Arc::clone(&link);
            std::thread::spawn(move || host.execute_recovery(&link, retries, replays));
        }
        while let Ok(Some(frame)) = frames.next_frame() {
            self.on_frame(&link, frame);
        }
        link.close();
        let mut links = lock(&self.inner.links);
        if links
            .get(&hello.sense_id)
            .is_some_and(|l| Arc::ptr_eq(l, &link))
        {
            links.remove(&hello.sense_id);
        }
        drop(links);
        self.emit(
            "disconnected",
            Level::Info,
            &[("sense_id", json!(hello.sense_id))],
        );
    }

    fn new_nonce(&self, _sense_id: &str) -> String {
        ouro_core::random_hex(&ouro_core::OsRng, 16)
    }

    fn on_frame(&self, link: &Arc<SenseLink>, frame: Frame) {
        match frame {
            Frame::Request {
                id,
                method: m,
                params,
            } if m == method::INBOUND => {
                let reply = match self.handle_inbound(link, params) {
                    Ok(ack) => Frame::ok(id, &ack),
                    Err(e) => Frame::err(id, e),
                };
                link.respond(&reply);
            }
            Frame::Request { id, .. } => {
                link.respond(&Frame::err(
                    id,
                    RpcError::new(code::METHOD_NOT_FOUND, "unsupported method"),
                ));
            }
            Frame::Notification { method: m, params } => match m.as_str() {
                method::HEALTH => {
                    if let Ok(report) = serde_json::from_value::<HealthReport>(params) {
                        lock(&self.inner.health).insert(link.sense_id.clone(), report);
                    }
                }
                method::ACTION_RESULT => {
                    if let Ok(result) = serde_json::from_value::<ActionResult>(params) {
                        self.on_action_result(&link.sense_id, result);
                    }
                }
                method::BARGE_IN => {
                    if let Ok(b) = serde_json::from_value::<BargeIn>(params) {
                        self.on_barge_in(link, &b);
                    }
                }
                _ => {}
            },
            Frame::Response { id, outcome } => link.complete(id, outcome),
        }
    }

    // ---- inbound -------------------------------------------------------------------------

    fn handle_inbound(&self, link: &Arc<SenseLink>, params: Value) -> Result<InboundAck, RpcError> {
        let p: InboundParams = serde_json::from_value(params)
            .map_err(|e| RpcError::new(code::INVALID_PARAMS, e.to_string()))?;
        let binding = self
            .inner
            .config
            .binding(&link.sense_id)
            .ok_or_else(|| RpcError::new(code::FORBIDDEN, "sense is not configured"))?;
        // The transport must be one the host bound to this plugin; nothing else is honoured.
        identity::bind_in_tenant(
            binding,
            self.inner.friends.as_ref(),
            &p.transport,
            &p.sender_external_id,
            tenant_of(&p),
        )
        .map_err(|e| RpcError::new(code::FORBIDDEN, e.to_string()))?;
        if self.inner.queued.load(Ordering::SeqCst) >= self.inner.config.max_queued_turns {
            return Err(RpcError::new(code::BACKPRESSURE, "too many turns queued"));
        }
        let key = format!("{}:{}:{}", link.sense_id, p.transport, p.idempotency_key);
        let payload = json!({"sense_id": link.sense_id, "key": key, "params": p});
        let outcome = self
            .inner
            .store
            .record_inbound(
                &InboundEvent {
                    transport: &p.transport,
                    idempotency_key: &key,
                    payload: &payload,
                },
                self.now(),
            )
            .map_err(|e| RpcError::new(code::INTERNAL_ERROR, e.to_string()))?;
        match outcome {
            InboundOutcome::Duplicate { .. } => Ok(InboundAck {
                accepted: true,
                duplicate: true,
                seq: None,
            }),
            InboundOutcome::Fresh { seq } => {
                self.enqueue(Job {
                    sense_id: link.sense_id.clone(),
                    key,
                    params: p,
                });
                Ok(InboundAck {
                    accepted: true,
                    duplicate: false,
                    seq: Some(seq),
                })
            }
        }
    }

    fn enqueue(&self, job: Job) {
        if !lock(&self.inner.active_keys).insert(job.key.clone()) {
            return;
        }
        let ck = conv_key(&job.params.transport, &job.params.conversation_id);
        self.inner.queued.fetch_add(1, Ordering::SeqCst);
        let start = {
            let mut convs = lock(&self.inner.convs);
            let conv = convs.entry(ck.clone()).or_default();
            conv.queue.push_back(job);
            !std::mem::replace(&mut conv.running, true)
        };
        if start {
            let host = self.clone();
            std::thread::spawn(move || host.drain(&ck));
        }
    }

    /// One worker per conversation: FIFO, so a conversation never has two turns in flight.
    fn drain(&self, ck: &str) {
        loop {
            let job = {
                let mut convs = lock(&self.inner.convs);
                let Some(conv) = convs.get_mut(ck) else {
                    return;
                };
                match conv.queue.pop_front() {
                    Some(j) => j,
                    None => {
                        convs.remove(ck);
                        return;
                    }
                }
            };
            let key = job.key.clone();
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| self.process(&job, ck)));
            if outcome.is_err() {
                let _ = self.inner.store.fail_turn(
                    &key,
                    "turn worker panicked",
                    self.inner.config.max_turn_attempts,
                );
                self.alert("turn_panic", &key, "a turn worker panicked");
            }
            lock(&self.inner.active_keys).remove(&key);
            self.inner.queued.fetch_sub(1, Ordering::SeqCst);
            let (m, cv) = &self.inner.idle;
            let _g = lock(m);
            cv.notify_all();
        }
    }

    fn process(&self, job: &Job, ck: &str) {
        let max = self.inner.config.max_turn_attempts;
        let attempt = match self.inner.store.begin_turn(&job.key, max, self.now()) {
            Ok(TurnStart::Started { attempt }) => attempt,
            Ok(TurnStart::Exhausted { attempts }) => {
                self.alert(
                    "turn_abandoned",
                    &job.key,
                    &format!("gave up after {attempts} attempts"),
                );
                return;
            }
            Ok(_) | Err(_) => return,
        };
        let Some(link) = lock(&self.inner.links).get(&job.sense_id).cloned() else {
            // The plugin is gone; the turn stays incomplete and replays when it returns.
            let _ = self
                .inner
                .store
                .fail_turn(&job.key, "sense disconnected", max + 1);
            return;
        };
        let Some(binding) = self.inner.config.binding(&job.sense_id) else {
            return;
        };
        let p = &job.params;
        let Ok(sender) = identity::bind_in_tenant(
            binding,
            self.inner.friends.as_ref(),
            &p.transport,
            &p.sender_external_id,
            tenant_of(p),
        ) else {
            let _ = self.inner.store.complete_turn(&job.key);
            return;
        };
        let session_id = match &p.thread_id {
            Some(t) if !unified_threads(&p.transport) => format!("{ck}#{t}"),
            _ => ck.to_string(),
        };
        let mut ctx = Ctx {
            link: &link,
            job,
            session_id,
            sender,
            attempt,
            sent: 0,
            notices: 0,
        };
        let done = self.run_job(&mut ctx);
        if done {
            let _ = self.inner.store.complete_turn(&job.key);
        }
    }

    /// Returns whether the turn is finished (false leaves it incomplete for replay).
    fn run_job(&self, ctx: &mut Ctx<'_>) -> bool {
        let p = &ctx.job.params;
        let ck = conv_key(&p.transport, &p.conversation_id);
        let mut text = String::new();
        let mut answer: Option<(String, String, Decision)> = None;
        for block in &p.content_blocks {
            match block {
                ContentBlock::Text { text: t } => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
                ContentBlock::Reaction {
                    target_external_id,
                    name,
                } => {
                    text.push_str(&format!(
                        "[reaction :{name}: to message {target_external_id}]"
                    ));
                }
                ContentBlock::ApprovalAnswer {
                    request_id,
                    digest,
                    decision,
                } => answer = Some((request_id.clone(), digest.clone(), *decision)),
            }
        }
        let has_words = p
            .content_blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { .. }));
        let mut media_notes = Vec::new();
        let mut staged_media = Vec::new();
        for att in &p.attachments {
            match media::validate(&self.inner.config.media, &p.transport, att) {
                Ok(m) => {
                    media_notes.push(m.describe());
                    if m.vlm_safe {
                        staged_media.push(m);
                    }
                }
                Err(e) => {
                    self.emit(
                        "media_rejected",
                        Level::Warn,
                        &[("error", json!(e.to_string()))],
                    );
                    media_notes.push(format!("[attachment rejected: {e}]"));
                }
            }
        }

        if let Some((request_id, digest, decision)) = answer {
            return self.handle_answer(ctx, &ck, &request_id, &digest, decision);
        }
        if has_words {
            let one_text = p.content_blocks.len() == 1 && p.attachments.is_empty();
            if one_text
                && let Some(intent) = control::classify(&text)
                && ctx.sender.effective >= CONTROL_MIN_TRUST
            {
                return self.handle_control(ctx, intent);
            }
            let pending = lock(&self.inner.approvals).get(&ck).cloned();
            if let Some(pending) = pending
                && let Some(action) = compose::match_reply(&pending.ui, &text)
            {
                let decision = if action.id == "approve" {
                    Decision::Granted
                } else {
                    Decision::Denied
                };
                return self.handle_answer(
                    ctx,
                    &ck,
                    &pending.prompt.checkpoint_id,
                    &pending.prompt.digest,
                    decision,
                );
            }
        }
        if !has_words && media_notes.is_empty() {
            // A bare reaction is evidence, not a reason to wake the model.
            return true;
        }
        // After control and approval matching, so an inline `/pause` or `1` still works.
        if let Some(marker) = self.reply_marker(p)
            && !text.contains(&marker)
        {
            text = if text.is_empty() {
                marker
            } else {
                format!("{marker}\n{text}")
            };
        }
        for note in &media_notes {
            text.push('\n');
            text.push_str(note);
        }

        let cancel = CancelToken::new();
        lock(&self.inner.cancels).insert(ck.clone(), cancel.clone());
        self.typing(ctx.link, p, TypingState::Start);
        let req = TurnRequest {
            session_id: ctx.session_id.clone(),
            text,
            sender: ctx.sender.clone(),
            attempt: ctx.attempt,
            cancel,
            media: staged_media,
        };
        let mut stream = StreamState::default();
        let reply = self
            .inner
            .runner
            .run(&req, &mut |d| self.on_delta(ctx, &mut stream, d));
        lock(&self.inner.cancels).remove(&ck);
        self.typing(ctx.link, p, TypingState::Stop);
        self.finish_reply(ctx, &ck, reply, Some(stream))
    }

    fn typing(&self, link: &SenseLink, p: &InboundParams, state: TypingState) {
        if link.capabilities.typing {
            let _ = link.notify(
                method::TYPING,
                &TypingParams {
                    meta: SenseLink::blank_meta(),
                    transport: p.transport.clone(),
                    conversation_id: p.conversation_id.clone(),
                    thread_id: p.thread_id.clone(),
                    state,
                },
            );
        }
    }

    fn on_delta(&self, ctx: &Ctx<'_>, stream: &mut StreamState, delta: &str) {
        if !ctx.link.capabilities.streaming_edits {
            stream.buffer.push_str(delta);
            return;
        }
        let kind = if stream.id.is_none() {
            stream.id = Some(format!("s-{}", ctx.job.key));
            OutboundKind::StreamStart
        } else {
            OutboundKind::StreamUpdate
        };
        stream.buffer.push_str(delta);
        // Streamed pieces are display only: the journaled final carries the whole text.
        let _ = self.send_outbound_unjournaled(ctx, kind, stream.id.clone(), &stream.buffer);
    }

    fn finish_reply(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        reply: TurnReply,
        stream: Option<StreamState>,
    ) -> bool {
        let stream_id = stream.and_then(|s| s.id);
        match reply {
            TurnReply::Text(t) => {
                let kind = if stream_id.is_some() {
                    OutboundKind::StreamFinal
                } else {
                    OutboundKind::Message
                };
                self.deliver(ctx, kind, stream_id, &t, None)
            }
            TurnReply::Silent => {
                if let Some(id) = stream_id {
                    // Never leave a started stream unfinished.
                    return self.deliver(ctx, OutboundKind::StreamFinal, Some(id), "", None);
                }
                true
            }
            TurnReply::NeedsApproval(prompt) => {
                let ui = approval_card(&prompt);
                let out_key = answer_key(&ctx.job.key, ctx.sent + 1);
                lock(&self.inner.approvals).insert(
                    ck.to_string(),
                    PendingApproval {
                        session_id: ctx.session_id.clone(),
                        out_key,
                        prompt: prompt.clone(),
                        ui: ui.clone(),
                    },
                );
                let kind = if stream_id.is_some() {
                    OutboundKind::StreamFinal
                } else {
                    OutboundKind::Message
                };
                self.deliver(ctx, kind, stream_id, &compose::text_fallback(&ui), Some(ui))
            }
            TurnReply::Failed {
                retryable,
                outage,
                detail,
            } => {
                if let Some(id) = stream_id {
                    // Closing the failed attempt's stream is housekeeping, not an answer.
                    self.deliver_notice(ctx, OutboundKind::StreamFinal, Some(id), "");
                }
                self.on_failure(ctx, retryable, outage, &detail)
            }
        }
    }

    fn on_failure(&self, ctx: &mut Ctx<'_>, retryable: bool, outage: bool, detail: &str) -> bool {
        let max = self.inner.config.max_turn_attempts;
        let p = &ctx.job.params;
        let channel = conv_key(&p.transport, &p.conversation_id);
        // Only a retryable failure goes back to `pending` for another attempt. Any other is
        // settled now: the turn stays `running` and `process` completes it.
        let status = retryable.then(|| self.inner.store.fail_turn(&ctx.job.key, detail, max));
        self.emit(
            "turn_failed",
            Level::Warn,
            &[("outage", json!(outage)), ("retryable", json!(retryable))],
        );
        let (dedupe, text) = if outage {
            (
                "provider-outage".to_string(),
                "I can't reach my model right now, so I haven't answered yet. I'll pick this up when it's back; /pause still works.",
            )
        } else {
            (
                format!("turn-failed:{}", ctx.job.key),
                "I hit a problem answering that and couldn't finish.",
            )
        };
        let notice = Notice {
            channel,
            dedupe_key: dedupe,
            text: text.into(),
        };
        if let Ok(NoticeOutcome::Sent { text, .. }) =
            self.inner.notices.admit_reply(&notice, self.now())
        {
            self.deliver_notice(ctx, OutboundKind::Message, None, &text);
        }
        match status {
            // An outage keeps the turn for replay until the attempt bound abandons it.
            Some(status) => matches!(status, Ok(ouro_arc::TurnStatus::Abandoned)),
            None => true,
        }
    }

    fn handle_control(&self, ctx: &mut Ctx<'_>, intent: ControlIntent) -> bool {
        let paused = intent == ControlIntent::Pause;
        if self.inner.notices.set_paused(paused, self.now()).is_err() {
            return false;
        }
        let links: Vec<_> = lock(&self.inner.links).values().cloned().collect();
        for l in links {
            let _ = l.notify(
                method::PAUSE,
                &PauseParams {
                    meta: SenseLink::blank_meta(),
                    paused,
                },
            );
        }
        self.emit("control", Level::Info, &[("paused", json!(paused))]);
        self.deliver(
            ctx,
            OutboundKind::Message,
            None,
            control::acknowledgement(intent),
            None,
        )
    }

    fn handle_answer(
        &self,
        ctx: &mut Ctx<'_>,
        ck: &str,
        request_id: &str,
        digest: &str,
        decision: Decision,
    ) -> bool {
        let pending = lock(&self.inner.approvals).get(ck).cloned();
        let Some(pending) = pending else {
            return self.deliver(
                ctx,
                OutboundKind::Message,
                None,
                "That approval isn't current, so I did nothing.",
                None,
            );
        };
        if pending.prompt.expires_at_ms <= self.now() {
            lock(&self.inner.approvals).remove(ck);
            return self.deliver(
                ctx,
                OutboundKind::Message,
                None,
                "That approval expired, so I did nothing.",
                None,
            );
        }
        let id_matches = request_id == pending.prompt.checkpoint_id
            || pending.ui.actions.iter().any(|a| a.id == request_id)
            || request_id == format!("approval-{}", pending.out_key);
        let digest_matches = ct_eq_bytes(pending.prompt.digest.as_bytes(), digest.as_bytes());
        if !id_matches || !digest_matches {
            return self.deliver(
                ctx,
                OutboundKind::Message,
                None,
                "That approval isn't current, so I did nothing.",
                None,
            );
        }
        if ctx.sender.effective < pending.prompt.min_trust {
            return self.deliver(
                ctx,
                OutboundKind::Message,
                None,
                "That needs someone with higher trust to approve it; I left it waiting.",
                None,
            );
        }
        lock(&self.inner.approvals).remove(ck);
        let cancel = CancelToken::new();
        let reply = self.inner.runner.resume(
            &pending.session_id,
            &ApprovalDecision {
                checkpoint_id: pending.prompt.checkpoint_id,
                digest: digest.into(),
                approved: decision == Decision::Granted,
                actor_trust: ctx.sender.effective,
            },
            &cancel,
        );
        self.finish_reply(ctx, ck, reply, None)
    }

    // ---- reply context -------------------------------------------------------------------

    /// What the turn text says about the message an inline reply answers: who wrote it and
    /// what it said when the sense or this host's own journals know, else only its id.
    fn reply_marker(&self, p: &InboundParams) -> Option<String> {
        let id = reply_target(p)?;
        let quote = sense_quote(p).or_else(|| self.recall_quote(p, &id));
        Some(match quote {
            Some(q) => format!(
                "[replying to {}: \"{}\"]",
                self.quote_author(p, &q.author),
                q.text
            ),
            None => format!("[replying to message {id}]"),
        })
    }

    /// Finds a replied-to message among what this host handled in the same conversation:
    /// first the agent's own sends (by the id on their receipt), then inbound messages.
    fn recall_quote(&self, p: &InboundParams, id: &str) -> Option<Quote> {
        let fits = |v: &str| !v.contains('\0') && v.chars().count() <= MAX_QUOTED_ID_CHARS;
        if !fits(id) || !fits(&p.conversation_id) || !fits(&p.transport) {
            return None;
        }
        let (transport, conversation, id) = (
            sql_text(&p.transport),
            sql_text(&p.conversation_id),
            sql_text(id),
        );
        let sent = format!(
            "SELECT p.payload AS payload FROM side_effect_journal j \
             JOIN side_effect_payloads p ON p.idempotency_key = j.idempotency_key \
             WHERE j.action = {action} AND j.receipt IS NOT NULL \
             AND json_extract(j.receipt, '$.external_message_id') = {id} \
             AND json_extract(p.payload, '$.transport') = {transport} \
             AND json_extract(p.payload, '$.conversation_id') = {conversation} \
             ORDER BY j.rowid DESC LIMIT 1",
            action = sql_text(method::OUTBOUND),
        );
        let own = self
            .recall_payload(&sent)
            .and_then(|v| serde_json::from_value::<OutboundParams>(v).ok())
            .and_then(|out| describe_sent(&out));
        if let Some(text) = own {
            return Some(Quote {
                author: QuoteAuthor::Agent,
                text,
            });
        }
        let heard = format!(
            "SELECT payload FROM inbound_journal WHERE transport = {transport} \
             AND json_extract(payload, '$.params.conversation_id') = {conversation} \
             AND (json_extract(payload, '$.params.transport_meta.message_guid') = {id} \
             OR CAST(json_extract(payload, '$.params.transport_meta.message_id') AS TEXT) = {id}) \
             ORDER BY seq DESC LIMIT 1"
        );
        let payload = self.recall_payload(&heard)?;
        let inbound: InboundParams = serde_json::from_value(payload.get("params")?.clone()).ok()?;
        let text = describe_heard(&inbound)?;
        Some(Quote {
            author: QuoteAuthor::Sender(inbound.sender_external_id),
            text,
        })
    }

    /// The `payload` column of a one-row read-only lookup in the journals.
    fn recall_payload(&self, sql: &str) -> Option<Value> {
        let found = self.inner.store.query_readonly(
            sql,
            QueryOptions {
                max_rows: 1,
                max_bytes: DEFAULT_QUERY_MAX_BYTES,
            },
        );
        let rows = match found {
            Ok(r) => r.rows,
            Err(e) => {
                self.emit(
                    "reply_context_unavailable",
                    Level::Warn,
                    &[("error", json!(e.to_string()))],
                );
                return None;
            }
        };
        let raw = rows.first()?.get("payload")?.as_str()?;
        serde_json::from_str(raw).ok()
    }

    /// Who wrote a quoted message, as the turn text names them.
    fn quote_author(&self, p: &InboundParams, author: &QuoteAuthor) -> String {
        match author {
            QuoteAuthor::Agent => "you".into(),
            QuoteAuthor::Sender(id) if *id == p.sender_external_id => "their own message".into(),
            QuoteAuthor::Sender(id) => self
                .inner
                .friends
                .lookup_in_tenant(&p.transport, id, tenant_of(p))
                .map(|f| f.name.trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "someone else".into()),
            QuoteAuthor::Unknown => "a message".into(),
        }
    }

    // ---- outbound ------------------------------------------------------------------------

    fn outbound_params(
        &self,
        ctx: &Ctx<'_>,
        key: &str,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
        ui: Option<ComposedUi>,
    ) -> OutboundParams {
        let p = &ctx.job.params;
        let composed = ui.filter(|_| ctx.link.capabilities.composed_ui);
        OutboundParams {
            meta: SenseLink::blank_meta(),
            idempotency_key: key.into(),
            transport: p.transport.clone(),
            conversation_id: p.conversation_id.clone(),
            thread_id: p.thread_id.clone(),
            kind,
            stream_id,
            text: text.into(),
            composed_ui: composed,
            attachments: Vec::new(),
        }
    }

    fn send_outbound_unjournaled(
        &self,
        ctx: &Ctx<'_>,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
    ) -> Result<DeliveryReceipt, LinkError> {
        let key = format!("stream:{}:{}", ctx.job.key, self.now());
        let params = self.outbound_params(ctx, &key, kind, stream_id, text, None);
        let v = ctx.link.request(method::OUTBOUND, &params, SEND_TIMEOUT)?;
        serde_json::from_value(v).map_err(|_| LinkError::Disconnected)
    }

    /// Delivers the turn's answer under `out:<turn>:<n>`. A receipt on one of these keys is
    /// what recovery reads as "this turn was answered".
    fn deliver(
        &self,
        ctx: &mut Ctx<'_>,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
        ui: Option<ComposedUi>,
    ) -> bool {
        ctx.sent += 1;
        let key = answer_key(&ctx.job.key, ctx.sent);
        self.deliver_keyed(ctx, &key, kind, stream_id, text, ui)
    }

    /// Delivers housekeeping (an outage or error notice, or the close of a failed attempt's
    /// stream) under `notice:<turn>:<attempt>:<n>`. Kept apart from the answer keys, a notice
    /// never counts as the answer and never takes the key a replay's answer needs.
    fn deliver_notice(
        &self,
        ctx: &mut Ctx<'_>,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
    ) -> bool {
        ctx.notices += 1;
        let key = format!("notice:{}:{}:{}", ctx.job.key, ctx.attempt, ctx.notices);
        self.deliver_keyed(ctx, &key, kind, stream_id, text, None)
    }

    /// Journals `attempted` before the write, then records the receipt. Returns whether the
    /// outbound is settled (a failed or uncertain write leaves the turn for recovery).
    fn deliver_keyed(
        &self,
        ctx: &Ctx<'_>,
        key: &str,
        kind: OutboundKind,
        stream_id: Option<String>,
        text: &str,
        ui: Option<ComposedUi>,
    ) -> bool {
        let params = self.outbound_params(ctx, key, kind, stream_id, text, ui);
        let payload = serde_json::to_value(&params).unwrap_or(Value::Null);
        let digest = digest_of(&payload);
        let supports = self
            .inner
            .config
            .binding(&ctx.link.sense_id)
            .is_some_and(|b| b.idempotent_outbound);
        let store = &self.inner.store;
        if store.save_side_effect_payload(key, &payload).is_err() {
            return false;
        }
        match store.begin_side_effect(
            &SideEffectAttempt {
                idempotency_key: key,
                action: method::OUTBOUND,
                digest: &digest,
                supports_idempotency: supports,
                can_reconcile: false,
            },
            self.now(),
        ) {
            Ok(AttemptOutcome::Started { .. }) => self.send_journaled(ctx.link, key, &params),
            Ok(AttemptOutcome::Existing(rec)) => {
                // Replaying a turn reaches the same keys: delivered ones are skipped, uncertain
                // ones wait for recovery instead of being sent a second time.
                rec.receipt.is_some()
            }
            Err(_) => false,
        }
    }

    fn send_journaled(&self, link: &SenseLink, key: &str, params: &OutboundParams) -> bool {
        match link.request(method::OUTBOUND, params, SEND_TIMEOUT) {
            Ok(v) => {
                let _ = self.inner.store.record_receipt(key, &v, self.now());
                true
            }
            Err(e) => {
                self.emit(
                    "outbound_uncertain",
                    Level::Warn,
                    &[("key", json!(key)), ("error", json!(e.to_string()))],
                );
                false
            }
        }
    }

    /// Broadcasts a pause/resume notification to all connected senses.
    pub fn notify_pause(&self, paused: bool) {
        let links: Vec<_> = lock(&self.inner.links).values().cloned().collect();
        for l in links {
            let _ = l.notify(
                method::PAUSE,
                &PauseParams {
                    meta: SenseLink::blank_meta(),
                    paused,
                },
            );
        }
    }

    /// Sends a proactive outbound message through a connected sense, respecting the durable
    /// non-LLM pause switch and journaling the outbound side effect before delivery.
    pub fn send_proactive(
        &self,
        sense_id: &str,
        conversation_id: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<String, String> {
        self.send_proactive_with_attachments(sense_id, conversation_id, text, &[], idempotency_key)
    }

    /// Checks the local files a proactive message attaches, reading only inside `scope`, and
    /// stages a copy of each (see [`media::prepare_outbound`]). The error names the file and
    /// says what is wrong with it.
    pub fn prepare_attachments(
        &self,
        files: &[OutboundFile],
        scope: &ReadScope,
    ) -> Result<Vec<OutboundMedia>, AttachmentError> {
        files
            .iter()
            .map(|f| {
                media::prepare_outbound(&self.inner.config.media, scope, f).map_err(|error| {
                    self.emit(
                        "outbound_attachment_refused",
                        Level::Warn,
                        &[("path", json!(f.path)), ("error", json!(error.to_string()))],
                    );
                    AttachmentError {
                        path: f.path.clone(),
                        error,
                    }
                })
            })
            .collect()
    }

    /// [`Host::send_proactive`] with files [`Host::prepare_attachments`] staged. The sense
    /// sends them before the text, and the text may be empty when there is at least one. The
    /// journal keeps the staged copies' paths, never their bytes.
    pub fn send_proactive_with_attachments(
        &self,
        sense_id: &str,
        conversation_id: &str,
        text: &str,
        attachments: &[OutboundMedia],
        idempotency_key: &str,
    ) -> Result<String, String> {
        if sense_id.trim().is_empty() {
            return Err("sense_id must not be empty".into());
        }
        if conversation_id.trim().is_empty() {
            return Err("conversation_id must not be empty".into());
        }
        if text.trim().is_empty() && attachments.is_empty() {
            return Err("text must not be empty unless the message has an attachment".into());
        }
        if idempotency_key.trim().is_empty() {
            return Err("idempotency_key must not be empty".into());
        }
        if self.inner.notices.is_paused().unwrap_or(false) {
            return Err("outbound messaging is paused".into());
        }
        let sense_pause_key = format!("paused:{sense_id}");
        if self.inner.store.flag(&sense_pause_key).unwrap_or(false) {
            return Err(format!("sense `{sense_id}` is paused"));
        }
        let link = self.link_for(sense_id).map_err(|e| e.to_string())?;
        if !attachments.is_empty() && !link.capabilities.media_upload {
            return Err(format!(
                "sense `{sense_id}` can't send attachments; send the text alone or use a sense that can"
            ));
        }
        for m in attachments {
            media::check_staged(&self.inner.config.media, m)
                .map_err(|e| format!("attachment `{}` is not ready to send: {e}", m.name))?;
        }
        let binding = self.inner.config.binding(sense_id);
        let transport = binding
            .and_then(|b| b.transports.first().map(|t| t.transport.clone()))
            .unwrap_or_else(|| sense_id.to_string());
        let supports_idempotency = binding.is_some_and(|b| b.idempotent_outbound);
        let params = OutboundParams {
            meta: SenseLink::blank_meta(),
            idempotency_key: idempotency_key.into(),
            transport,
            conversation_id: conversation_id.into(),
            thread_id: None,
            kind: OutboundKind::Message,
            stream_id: None,
            text: text.into(),
            composed_ui: None,
            attachments: attachments
                .iter()
                .map(OutboundMedia::attachment_ref)
                .collect(),
        };
        let payload = serde_json::to_value(&params).unwrap_or(Value::Null);
        let digest = digest_of(&payload);
        let store = &self.inner.store;
        store
            .save_side_effect_payload(idempotency_key, &payload)
            .map_err(|e| format!("failed to store outbound payload: {e}"))?;
        match store
            .begin_side_effect(
                &SideEffectAttempt {
                    idempotency_key,
                    action: method::OUTBOUND,
                    digest: &digest,
                    supports_idempotency,
                    can_reconcile: false,
                },
                self.now(),
            )
            .map_err(|e| format!("failed to journal outbound side effect: {e}"))?
        {
            AttemptOutcome::Existing(rec) => {
                if let Some(receipt) = rec.receipt {
                    return Ok(receipt_message_id(&receipt, idempotency_key));
                }
                return Err(format!(
                    "outbound `{idempotency_key}` already attempted without receipt; refusing duplicate send"
                ));
            }
            AttemptOutcome::Started { .. } => {}
        }
        self.emit(
            "outbound_attempted",
            Level::Info,
            &[
                ("sense_id", json!(sense_id)),
                ("conversation_id", json!(conversation_id)),
                ("key", json!(idempotency_key)),
                ("attachments", json!(attachments.len())),
            ],
        );
        match link.request(method::OUTBOUND, &params, SEND_TIMEOUT) {
            Ok(v) => {
                let _ = store.record_receipt(idempotency_key, &v, self.now());
                let msg_id = receipt_message_id(&v, idempotency_key);
                self.emit(
                    "outbound_delivered",
                    Level::Info,
                    &[
                        ("sense_id", json!(sense_id)),
                        ("conversation_id", json!(conversation_id)),
                        ("key", json!(idempotency_key)),
                        ("message_id", json!(msg_id)),
                    ],
                );
                Ok(msg_id)
            }
            Err(e) => {
                self.emit(
                    "outbound_uncertain",
                    Level::Warn,
                    &[
                        ("sense_id", json!(sense_id)),
                        ("key", json!(idempotency_key)),
                        ("error", json!(e.to_string())),
                    ],
                );
                Err(format!("sense `{sense_id}` failed to deliver: {e}"))
            }
        }
    }

    // ---- recovery ------------------------------------------------------------------------

    fn owns_transport(&self, sense_id: &str, transport: &str) -> bool {
        self.inner
            .config
            .binding(sense_id)
            .is_some_and(|b| b.ceiling_for(transport).is_some())
    }

    /// Stop-and-reconcile after a crash or reconnect: finish what is provably safe, surface
    /// the rest, never send something twice on a guess.
    pub fn recover_for(&self, link: &Arc<SenseLink>) {
        let (retries, replays) = self.plan_recovery(&link.sense_id);
        self.execute_recovery(link, retries, replays);
    }

    fn plan_recovery(&self, sense_id: &str) -> (Vec<(String, OutboundParams)>, Vec<Job>) {
        let store = &self.inner.store;
        let now = self.now();
        let mut retries = Vec::new();
        let mut replays = Vec::new();
        if let Ok(effects) = store.recover_side_effects(now) {
            for eff in effects {
                let payload = store
                    .side_effect_payload(&eff.idempotency_key)
                    .ok()
                    .flatten();
                let params = payload
                    .as_ref()
                    .and_then(|v| serde_json::from_value::<OutboundParams>(v.clone()).ok());
                let Some(params) = params else {
                    self.alert(
                        "outbound_unknown",
                        &eff.idempotency_key,
                        "no stored payload to resend",
                    );
                    continue;
                };
                if matches!(eff.decision, RecoveryDecision::Unknown) {
                    self.alert(
                        "outbound_unknown",
                        &eff.idempotency_key,
                        "a send was in flight at the crash and the sense cannot confirm it; not resending",
                    );
                    continue;
                }
                if !self.owns_transport(sense_id, &params.transport) {
                    continue;
                }
                match eff.decision {
                    RecoveryDecision::RetrySameKey => {
                        retries.push((eff.idempotency_key, params));
                    }
                    RecoveryDecision::NeedsReconcile | RecoveryDecision::Unknown => {
                        self.alert(
                            "outbound_unknown",
                            &eff.idempotency_key,
                            "a send was in flight at the crash and the sense cannot confirm it; not resending",
                        );
                    }
                }
            }
        }
        // Only this sense's turns, and never one a worker holds: another sense's live turn, or
        // one of this sense's still queued or running, is left exactly as it is. The live set
        // stays locked across the recovery, so no turn can start between check and reset.
        let turns = {
            let active = lock(&self.inner.active_keys);
            store.recover_incomplete_where(self.inner.config.max_turn_attempts, |t| {
                !active.contains(&t.inbound_key)
                    && t.payload.get("sense_id").and_then(Value::as_str) == Some(sense_id)
            })
        };
        if let Ok(turns) = turns {
            for key in turns.abandoned {
                self.alert("turn_abandoned", &key, "too many failed attempts");
            }
            for t in turns.replay {
                let Some(params) = t
                    .payload
                    .get("params")
                    .and_then(|v| serde_json::from_value::<InboundParams>(v.clone()).ok())
                else {
                    continue;
                };
                replays.push(Job {
                    sense_id: sense_id.to_string(),
                    key: t.inbound_key,
                    params,
                });
            }
        }
        (retries, replays)
    }

    fn execute_recovery(
        &self,
        link: &Arc<SenseLink>,
        retries: Vec<(String, OutboundParams)>,
        replays: Vec<Job>,
    ) {
        let store = &self.inner.store;
        let now = self.now();
        for (key, params) in retries {
            if store.retry_with_same_key(&key, now).is_ok() {
                self.send_journaled(link, &key, &params);
            }
        }
        for job in replays {
            // A turn whose answer already landed (perhaps through a retry just above) is done:
            // replaying it would run the model again and send a second answer.
            if self.answered(&job.key) {
                let completed = store.complete_turn(&job.key).is_ok();
                self.emit(
                    "turn_already_answered",
                    Level::Info,
                    &[("key", json!(job.key)), ("completed", json!(completed))],
                );
                continue;
            }
            self.enqueue(job);
        }
    }

    /// Whether some `out:<turn>:<n>` holds a receipt: the turn's answer reached the person.
    fn answered(&self, turn_key: &str) -> bool {
        (1u32..)
            .map_while(|n| {
                self.inner
                    .store
                    .get_side_effect(&answer_key(turn_key, n))
                    .ok()
                    .flatten()
            })
            .any(|rec| rec.receipt.is_some())
    }

    // ---- call control --------------------------------------------------------------------

    fn link_for(&self, sense_id: &str) -> Result<Arc<SenseLink>, ActionError> {
        lock(&self.inner.links)
            .get(sense_id)
            .filter(|l| l.is_open())
            .cloned()
            .ok_or_else(|| ActionError::NotConnected(sense_id.into()))
    }

    /// Sends a call-control action. Consequential ones are held by the plugin until
    /// [`Host::authorize_action`] answers them.
    pub fn request_action(
        &self,
        sense_id: &str,
        action: ActionName,
        args: Value,
    ) -> Result<String, ActionError> {
        let link = self.link_for(sense_id)?;
        let n = self.inner.action_seq.fetch_add(1, Ordering::SeqCst);
        let request_id = format!("act-{n}");
        let request = ActionRequest {
            meta: SenseLink::blank_meta(),
            request_id: request_id.clone(),
            action,
            args,
            deadline: self.now() + ACTION_ACTION_TTL_MS,
        };
        lock(&self.inner.actions).insert(
            request_id.clone(),
            ActionEntry {
                sense_id: sense_id.into(),
                request: request.clone(),
                result: None,
            },
        );
        link.notify(method::ACTION_REQUEST, &request)
            .map_err(|e| ActionError::Send(request_id.clone(), e.to_string()))?;
        Ok(request_id)
    }

    /// Authorizes (or denies) a held action. The approver must be bound through a transport
    /// and carry at least [`CONTROL_MIN_TRUST`]; the frame carries the digest and an expiry.
    pub fn authorize_action(
        &self,
        request_id: &str,
        approver: &BoundSender,
        decision: Decision,
    ) -> Result<(), ActionError> {
        if approver.effective < CONTROL_MIN_TRUST {
            return Err(ActionError::InsufficientTrust {
                have: approver.effective,
                need: CONTROL_MIN_TRUST,
            });
        }
        let (sense_id, digest) = {
            let actions = lock(&self.inner.actions);
            let e = actions
                .get(request_id)
                .ok_or_else(|| ActionError::UnknownRequest(request_id.into()))?;
            (e.sense_id.clone(), e.request.digest())
        };
        let link = self.link_for(&sense_id)?;
        link.notify(
            method::ACTION_AUTHORIZE,
            &ActionAuthorize {
                meta: SenseLink::blank_meta(),
                request_id: request_id.into(),
                decision,
                approval_digest: Some(digest),
                expires_at: self.now() + ACTION_ACTION_TTL_MS,
            },
        )
        .map_err(|e| ActionError::Send(request_id.into(), e.to_string()))
    }

    pub fn cancel_action(&self, request_id: &str) -> Result<(), ActionError> {
        let sense_id = lock(&self.inner.actions)
            .get(request_id)
            .map(|e| e.sense_id.clone())
            .ok_or_else(|| ActionError::UnknownRequest(request_id.into()))?;
        self.link_for(&sense_id)?
            .notify(
                method::ACTION_CANCEL,
                &ActionCancel {
                    meta: SenseLink::blank_meta(),
                    request_id: request_id.into(),
                },
            )
            .map_err(|e| ActionError::Send(request_id.into(), e.to_string()))
    }

    pub fn wait_action_result(&self, request_id: &str, timeout: Duration) -> Option<ActionResult> {
        let deadline = std::time::Instant::now() + timeout;
        let mut actions = lock(&self.inner.actions);
        loop {
            if let Some(r) = actions.get(request_id).and_then(|e| e.result.clone()) {
                return Some(r);
            }
            let left = deadline.checked_duration_since(std::time::Instant::now())?;
            actions = self
                .inner
                .action_cv
                .wait_timeout(actions, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    fn on_action_result(&self, sense_id: &str, result: ActionResult) {
        let mut actions = lock(&self.inner.actions);
        // Only the plugin the request went to may complete it.
        if let Some(e) = actions
            .get_mut(&result.request_id)
            .filter(|e| e.sense_id == sense_id)
        {
            e.result = Some(result);
            self.inner.action_cv.notify_all();
        }
    }

    /// The caller talked over the agent: cancel the running turn and the in-flight speech.
    fn on_barge_in(&self, link: &Arc<SenseLink>, b: &BargeIn) {
        if !self.owns_transport(&link.sense_id, &b.transport) {
            return;
        }
        if let Some(c) = lock(&self.inner.cancels).get(&conv_key(&b.transport, &b.call_id)) {
            c.cancel();
        }
        let _ = self.request_action(
            &link.sense_id,
            ActionName::ResponseCancel,
            json!({"call_id": b.call_id}),
        );
        self.emit(
            "barge_in",
            Level::Info,
            &[("transport", json!(b.transport))],
        );
    }
}

struct Ctx<'a> {
    link: &'a Arc<SenseLink>,
    job: &'a Job,
    session_id: String,
    sender: BoundSender,
    attempt: u32,
    /// Answer messages delivered so far (`out:` keys).
    sent: u32,
    /// Notices delivered so far in this attempt (`notice:` keys).
    notices: u32,
}

#[derive(Default)]
struct StreamState {
    id: Option<String>,
    buffer: String,
}

/// The idempotency key of a turn's `n`th answer message.
fn answer_key(turn_key: &str, n: u32) -> String {
    format!("out:{turn_key}:{n}")
}

fn unified_threads(transport: &str) -> bool {
    UNIFIED_THREAD_TRANSPORTS.contains(&transport)
}

/// The message an inline reply answers, as the sense reported it or the host recalled it.
struct Quote {
    author: QuoteAuthor,
    /// One line of what it said (see [`snippet`]), never blank.
    text: String,
}

enum QuoteAuthor {
    /// The agent's own message.
    Agent,
    /// A message from someone on the transport, by their external id.
    Sender(String),
    /// The sense knows what it said but not who said it.
    Unknown,
}

/// The id of the message an inbound replies to: the sense's `transport_meta.reply_to`, else,
/// on a unified-thread transport, the thread it was sent in.
fn reply_target(p: &InboundParams) -> Option<String> {
    let named = p
        .transport_meta
        .get("reply_to")
        .and_then(|r| r.get("message_id"))
        .and_then(id_text);
    named.or_else(|| {
        let tid = p
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())?;
        unified_threads(&p.transport).then(|| tid.to_string())
    })
}

/// What the sense itself reported about the replied-to message (`transport_meta.reply_to`
/// with `text`, and `from_me` or `sender_external_id` when it knows who wrote it).
fn sense_quote(p: &InboundParams) -> Option<Quote> {
    let r = p.transport_meta.get("reply_to")?;
    let text = snippet(r.get("text").and_then(Value::as_str)?)?;
    let author = if r.get("from_me").and_then(Value::as_bool) == Some(true) {
        QuoteAuthor::Agent
    } else if let Some(id) = r.get("sender_external_id").and_then(id_text) {
        QuoteAuthor::Sender(id)
    } else {
        QuoteAuthor::Unknown
    };
    Some(Quote { author, text })
}

/// A message id as text: senses report them as strings or numbers.
fn id_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// What an agent's send said, attachments named.
fn describe_sent(out: &OutboundParams) -> Option<String> {
    let parts =
        std::iter::once(out.text.clone()).chain(out.attachments.iter().map(attachment_label));
    snippet(&parts.collect::<Vec<_>>().join(" "))
}

/// What an inbound message said, attachments named.
fn describe_heard(p: &InboundParams) -> Option<String> {
    let words = p.content_blocks.iter().filter_map(|b| match b {
        ContentBlock::Text { text } => Some(text.clone()),
        _ => None,
    });
    let parts = words.chain(p.attachments.iter().map(attachment_label));
    snippet(&parts.collect::<Vec<_>>().join(" "))
}

fn attachment_label(a: &AttachmentRef) -> String {
    match a.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => format!("[attachment: {name}]"),
        None => "[attachment]".into(),
    }
}

/// One line of at most [`QUOTE_SNIPPET_CHARS`] characters, cut with an ellipsis; `None` when
/// there is nothing to quote.
pub fn snippet(raw: &str) -> Option<String> {
    let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= QUOTE_SNIPPET_CHARS {
        return Some(line);
    }
    let cut: String = line.chars().take(QUOTE_SNIPPET_CHARS).collect();
    Some(format!("{}\u{2026}", cut.trim_end()))
}

/// A SQL string literal: quotes doubled, so any value reads as data.
fn sql_text(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "''"))
}

fn receipt_message_id(v: &Value, fallback: &str) -> String {
    v.get("external_message_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn approval_card(p: &ApprovalPrompt) -> ComposedUi {
    ComposedUi {
        title: "Approval needed".into(),
        body: p.summary.clone(),
        facts: vec![UiFact {
            label: "Needs".into(),
            value: format!("{:?} trust or higher", p.min_trust),
        }],
        actions: vec![
            UiAction {
                id: "approve".into(),
                label: "Approve".into(),
                style: UiStyle::Primary,
                approval_digest: Some(p.digest.clone()),
            },
            UiAction {
                id: "deny".into(),
                label: "Deny".into(),
                style: UiStyle::Destructive,
                approval_digest: Some(p.digest.clone()),
            },
        ],
    }
}

/// The tenant a plugin reported in `transport_meta`; evidence only, used to narrow identity matches.
fn tenant_of(p: &InboundParams) -> Option<&str> {
    p.transport_meta
        .get("tenant_id")
        .or_else(|| p.transport_meta.get("tenantId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
