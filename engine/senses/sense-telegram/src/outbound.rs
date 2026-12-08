//! Outbound handler: maps Sense Protocol frames onto Telegram Bot API using `ouro-chat-sense`
//! Markdown chunking, mobile formatting, throttled `editMessageText` streaming, typing
//! keepalives, inline keyboard Composed UI, reactions, and channel actions.

use crate::api::TelegramApi;
use crate::update::encode_approval_callback;
use ouro_chat_sense::chunk::chunk_markdown;
use ouro_chat_sense::format::mobile_format;
use ouro_chat_sense::reaction::to_emoji;
use ouro_chat_sense::stream::{StreamSession, StreamThrottle};
use ouro_chat_sense::thread::{ReplyMap, ThreadKey};
use ouro_chat_sense::typing::TypingKeepalive;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, ComposedUi, Decision, DeliveryReceipt, OutboundKind,
    OutboundParams, ReactionParams, RpcError, SenseHandler, TypingParams, TypingState, UiStyle,
    code, now_ms,
};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone)]
pub struct OutboundConfig {
    pub max_chars: usize,
    pub throttle: StreamThrottle,
    pub typing_refresh_ms: u64,
    pub typing_max_ms: u64,
}

impl Default for OutboundConfig {
    fn default() -> Self {
        Self {
            max_chars: 4_096,
            throttle: StreamThrottle::default(),
            typing_refresh_ms: 4_000,
            typing_max_ms: 120_000,
        }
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
        let guard = lock(&self.done);
        match self.cv.wait_timeout_while(guard, timeout, |d| !*d) {
            Ok((g, _)) => *g,
            Err(e) => *e.into_inner().0,
        }
    }
}

struct BoundedMap<T> {
    cap: usize,
    order: VecDeque<String>,
    items: HashMap<String, T>,
}

impl<T> BoundedMap<T> {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::new(),
            items: HashMap::new(),
        }
    }

    fn insert(&mut self, k: &str, v: T) {
        if self.items.insert(k.to_string(), v).is_none() {
            self.order.push_back(k.to_string());
            while self.order.len() > self.cap {
                if let Some(old) = self.order.pop_front() {
                    self.items.remove(&old);
                }
            }
        }
    }

    fn get(&self, k: &str) -> Option<&T> {
        self.items.get(k)
    }
}

struct Stream {
    chat_id: String,
    reply_to: Option<String>,
    message_id: String,
    session: StreamSession,
    on_screen: String,
    latest: String,
    extra_sent: usize,
    settled: bool,
    touched_ms: u64,
}

struct Typing {
    keep: TypingKeepalive,
    started_ms: u64,
}

pub struct TelegramHandler {
    api: Arc<TelegramApi>,
    cfg: OutboundConfig,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
    paused: AtomicBool,
    replies: Mutex<ReplyMap>,
    receipts: Mutex<BoundedMap<DeliveryReceipt>>,
    callbacks: Mutex<BoundedMap<(Decision, String, String)>>,
    streams: Mutex<HashMap<String, Arc<Mutex<Stream>>>>,
    typing: Mutex<HashMap<String, Typing>>,
}

impl TelegramHandler {
    pub fn new(
        api: Arc<TelegramApi>,
        cfg: OutboundConfig,
        telemetry: Arc<dyn TelemetrySink>,
        shutdown: Arc<ShutdownSignal>,
    ) -> Self {
        Self {
            api,
            cfg,
            telemetry,
            shutdown,
            paused: AtomicBool::new(false),
            replies: Mutex::new(ReplyMap::new(4096)),
            receipts: Mutex::new(BoundedMap::new(4096)),
            callbacks: Mutex::new(BoundedMap::new(4096)),
            streams: Mutex::new(HashMap::new()),
            typing: Mutex::new(HashMap::new()),
        }
    }

    /// Resolves a tokenized `ouro:tok:<hex>` Telegram callback payload back to its full
    /// `(Decision, request_id, full_sha256_digest)` without truncating 64-char digests.
    pub fn resolve_callback(&self, data: &str) -> Option<(Decision, String, String)> {
        let tok = data.strip_prefix("ouro:tok:")?;
        lock(&self.callbacks).get(tok).cloned()
    }

    pub fn observe_inbound(&self, chat_id: &str, thread_id: Option<&str>, message_id: &str) {
        lock(&self.replies).observe(
            ThreadKey {
                conversation_id: chat_id.into(),
                thread_id: thread_id.map(str::to_string),
            },
            message_id,
        );
    }

    fn reply_to(&self, chat_id: &str, thread_id: Option<&str>) -> Option<String> {
        lock(&self.replies)
            .target(
                &ThreadKey {
                    conversation_id: chat_id.into(),
                    thread_id: thread_id.map(str::to_string),
                },
                true,
            )
            .reply_to
            .or_else(|| thread_id.map(str::to_string))
    }

    fn render(&self, text: &str) -> Vec<String> {
        chunk_markdown(&mobile_format(text), self.cfg.max_chars)
    }

    fn record_receipt(&self, key: &str, msg_id: &str) -> DeliveryReceipt {
        let r = DeliveryReceipt {
            external_message_id: msg_id.into(),
            delivered_at: now_ms(),
        };
        lock(&self.receipts).insert(key, r.clone());
        r
    }

    fn send_message(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let (text, keyboard) = match &p.composed_ui {
            Some(ui) => (render_ui_text(ui), self.build_inline_keyboard(ui)),
            None => (p.text.clone(), None),
        };
        let parts = self.render(&text);
        if parts.iter().all(|s| s.trim().is_empty()) {
            return Err(RpcError::new(code::TERMINAL, "message has no text"));
        }
        let reply_to = self.reply_to(&p.conversation_id, p.thread_id.as_deref());
        let mut first_id = String::new();
        for (idx, part) in parts.iter().enumerate() {
            let kb = if idx + 1 == parts.len() {
                keyboard.clone()
            } else {
                None
            };
            let id = self.api.send_message(
                &p.conversation_id,
                part,
                if idx == 0 { reply_to.as_deref() } else { None },
                kb,
            )?;
            if idx == 0 {
                first_id = id;
            }
        }
        Ok(self.record_receipt(&p.idempotency_key, &first_id))
    }

    fn stream_start(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let sid = p
            .stream_id
            .clone()
            .ok_or_else(|| RpcError::new(code::TERMINAL, "stream_start needs stream_id"))?;
        if let Some(existing) = lock(&self.streams).get(&sid).cloned() {
            let id = lock(&existing).message_id.clone();
            return Ok(self.record_receipt(&p.idempotency_key, &id));
        }
        let now = now_ms();
        let mut session = StreamSession::new(self.cfg.throttle.clone(), now);
        let shown = session.update(&p.text, now);
        let first = shown
            .as_deref()
            .map(|t| self.render(t).swap_remove(0))
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "\u{2026}".into());
        let reply_to = self.reply_to(&p.conversation_id, p.thread_id.as_deref());
        let msg_id =
            self.api
                .send_message(&p.conversation_id, &first, reply_to.as_deref(), None)?;
        let stream = Stream {
            chat_id: p.conversation_id.clone(),
            reply_to,
            message_id: msg_id.clone(),
            session,
            on_screen: first,
            latest: p.text.clone(),
            extra_sent: 0,
            settled: false,
            touched_ms: now,
        };
        lock(&self.streams).insert(sid, Arc::new(Mutex::new(stream)));
        Ok(self.record_receipt(&p.idempotency_key, &msg_id))
    }

    fn stream_update(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let sid = p
            .stream_id
            .as_deref()
            .ok_or_else(|| RpcError::new(code::TERMINAL, "stream_update needs stream_id"))?;
        let stream = lock(&self.streams)
            .get(sid)
            .cloned()
            .ok_or_else(|| RpcError::new(code::TERMINAL, "unknown stream"))?;
        let mut s = lock(&stream);
        let now = now_ms();
        s.touched_ms = now;
        s.latest = p.text.clone();
        if let Some(text) = s.session.update(&p.text, now) {
            let first = self.render(&text).swap_remove(0);
            if !first.trim().is_empty() && first != s.on_screen {
                self.api
                    .edit_message_text(&s.chat_id, &s.message_id, &first)?;
                s.on_screen = first;
            }
        }
        let id = s.message_id.clone();
        drop(s);
        Ok(self.record_receipt(&p.idempotency_key, &id))
    }

    fn stream_final(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let Some(sid) = p.stream_id.as_deref() else {
            return self.send_message(p);
        };
        let Some(stream) = lock(&self.streams).get(sid).cloned() else {
            return self.send_message(p);
        };
        let mut s = lock(&stream);
        s.touched_ms = now_ms();
        s.latest = p.text.clone();
        let _ = s.session.finalize(&p.text);
        self.reconcile(&mut s)?;
        s.settled = true;
        let id = s.message_id.clone();
        drop(s);
        lock(&self.streams).remove(sid);
        Ok(self.record_receipt(&p.idempotency_key, &id))
    }

    fn reconcile(&self, s: &mut Stream) -> Result<(), RpcError> {
        let parts = self.render(&s.latest);
        let Some(first) = parts.first() else {
            return Ok(());
        };
        if !first.trim().is_empty() && *first != s.on_screen {
            self.api
                .edit_message_text(&s.chat_id, &s.message_id, first)?;
            s.on_screen = first.clone();
        }
        while s.extra_sent + 1 < parts.len() {
            let idx = s.extra_sent + 1;
            let _ = self
                .api
                .send_message(&s.chat_id, &parts[idx], s.reply_to.as_deref(), None)?;
            s.extra_sent += 1;
        }
        Ok(())
    }

    pub fn tick(&self, now: u64) {
        let streams: Vec<(String, Arc<Mutex<Stream>>)> = lock(&self.streams)
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        for (sid, stream) in streams {
            let mut s = lock(&stream);
            if !s.session.is_finalized() {
                let _ = s.session.flush_stalled(now);
            }
            if s.session.is_finalized() && !s.settled {
                match self.reconcile(&mut s) {
                    Ok(()) => s.settled = true,
                    Err(e) => self.telemetry.emit(
                        TelemetryEvent::new(
                            "sense_telegram",
                            "stream_flush_failed",
                            Level::Warn,
                            now,
                        )
                        .attr("error", e.message),
                    ),
                }
            }
            if s.settled && now.saturating_sub(s.touched_ms) > 600_000 {
                lock(&self.streams).remove(&sid);
            }
        }
        let mut typing = lock(&self.typing);
        typing.retain(|_, t| now.saturating_sub(t.started_ms) <= self.cfg.typing_max_ms);
        let due: Vec<String> = typing
            .iter_mut()
            .filter_map(|(chat, t)| t.keep.tick(now).then(|| chat.clone()))
            .collect();
        drop(typing);
        for chat in due {
            let _ = self.api.send_typing(&chat);
        }
    }

    pub fn flush_all(&self) {
        let streams: Vec<Arc<Mutex<Stream>>> = lock(&self.streams).values().cloned().collect();
        for stream in streams {
            let mut s = lock(&stream);
            let latest = s.latest.clone();
            let _ = s.session.finalize(&latest);
            if !s.settled && self.reconcile(&mut s).is_ok() {
                s.settled = true;
            }
        }
    }
}

impl SenseHandler for TelegramHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if let Some(r) = lock(&self.receipts).get(&p.idempotency_key).cloned() {
            return Ok(r);
        }
        let opens_new = matches!(p.kind, OutboundKind::Message | OutboundKind::StreamStart);
        if opens_new && self.paused.load(Ordering::SeqCst) {
            return Err(RpcError::new(code::RETRYABLE, "sense is paused"));
        }
        match p.kind {
            OutboundKind::Message => self.send_message(&p),
            OutboundKind::StreamStart => self.stream_start(&p),
            OutboundKind::StreamUpdate => self.stream_update(&p),
            OutboundKind::StreamFinal => self.stream_final(&p),
        }
    }

    fn typing(&self, p: TypingParams) {
        match p.state {
            TypingState::Start => {
                if self.paused.load(Ordering::SeqCst) {
                    return;
                }
                let now = now_ms();
                let mut keep = TypingKeepalive::new(self.cfg.typing_refresh_ms);
                keep.tick(now);
                lock(&self.typing).insert(
                    p.conversation_id.clone(),
                    Typing {
                        keep,
                        started_ms: now,
                    },
                );
                let _ = self.api.send_typing(&p.conversation_id);
            }
            TypingState::Stop => {
                if let Some(mut t) = lock(&self.typing).remove(&p.conversation_id) {
                    t.keep.stop();
                }
            }
        }
    }

    fn reaction(&self, p: ReactionParams) -> Result<DeliveryReceipt, RpcError> {
        if let Some(r) = lock(&self.receipts).get(&p.idempotency_key).cloned() {
            return Ok(r);
        }
        let emoji = to_emoji(&p.name).ok_or_else(|| {
            RpcError::new(code::UNSUPPORTED, format!("unknown reaction `{}`", p.name))
        })?;
        self.api
            .set_message_reaction(&p.conversation_id, &p.target_external_id, emoji)?;
        Ok(self.record_receipt(&p.idempotency_key, &p.target_external_id))
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        let arg = |k: &str| req.args.get(k).and_then(Value::as_str);
        match req.action {
            ActionName::ChannelReact => {
                let (Some(chat), Some(mid), Some(name)) = (
                    arg("conversation_id"),
                    arg("target_external_id"),
                    arg("name"),
                ) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing reaction args"),
                    );
                };
                let Some(emoji) = to_emoji(name) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::UNSUPPORTED, "unsupported reaction"),
                    );
                };
                match self.api.set_message_reaction(chat, mid, emoji) {
                    Ok(()) => ActionResult::ok(&req.request_id, json!({"emoji": emoji})),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            ActionName::ChannelEdit => {
                let (Some(chat), Some(mid), Some(text)) =
                    (arg("conversation_id"), arg("message_id"), arg("text"))
                else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing edit args"),
                    );
                };
                match self.api.edit_message_text(chat, mid, text) {
                    Ok(()) => ActionResult::ok(&req.request_id, json!({"edited": true})),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            ActionName::ChannelDelete => {
                let (Some(chat), Some(mid)) = (arg("conversation_id"), arg("message_id")) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing delete args"),
                    );
                };
                match self.api.delete_message(chat, mid) {
                    Ok(()) => ActionResult::ok(&req.request_id, json!({"deleted": true})),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            ActionName::ChannelPin => {
                let (Some(chat), Some(mid)) = (arg("conversation_id"), arg("message_id")) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing pin args"),
                    );
                };
                match self.api.pin_chat_message(chat, mid) {
                    Ok(()) => ActionResult::ok(&req.request_id, json!({"pinned": true})),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            _ => ActionResult::error(
                &req.request_id,
                RpcError::new(code::UNSUPPORTED, "action not supported by sense-telegram"),
            ),
        }
    }

    fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        if paused {
            lock(&self.typing).clear();
        }
    }

    fn shutdown(&self, _reason: &str) {
        self.flush_all();
        self.shutdown.trigger();
    }
}

impl TelegramHandler {
    fn build_inline_keyboard(&self, ui: &ComposedUi) -> Option<Value> {
        if ui.actions.is_empty() {
            return None;
        }
        let row: Vec<Value> = ui
            .actions
            .iter()
            .map(|a| {
                let cb = match &a.approval_digest {
                    Some(digest) => {
                        let id_lower = a.id.to_ascii_lowercase();
                        let is_deny = a.style == UiStyle::Destructive
                            || matches!(
                                id_lower.as_str(),
                                "deny" | "denied" | "reject" | "decline" | "no" | "cancel"
                            );
                        let dec = if is_deny {
                            Decision::Denied
                        } else {
                            Decision::Granted
                        };
                        let inline = encode_approval_callback(dec, &a.id, digest);
                        if inline.len() <= 64 {
                            inline
                        } else {
                            let tok = ouro_sense_sdk::random_token_hex(16);
                            lock(&self.callbacks).insert(&tok, (dec, a.id.clone(), digest.clone()));
                            format!("ouro:tok:{tok}")
                        }
                    }
                    None => a.id.chars().take(64).collect(),
                };
                json!({"text": a.label, "callback_data": cb})
            })
            .collect();
        Some(json!([row]))
    }
}

fn render_ui_text(ui: &ComposedUi) -> String {
    let mut lines = vec![format!("**{}**", ui.title)];
    if !ui.body.trim().is_empty() {
        lines.push(ui.body.clone());
    }
    for f in &ui.facts {
        lines.push(format!("- {}: {}", f.label, f.value));
    }
    lines.join("\n")
}
