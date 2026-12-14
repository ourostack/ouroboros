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

/// Failed attempts to settle a finished stream before it is given up on. Upkeep retries a
/// retryable failure with exponential backoff until then, and gives up on a terminal one at
/// once, so a broken edit can never spin the upkeep thread.
pub const MAX_STREAM_FLUSH_ATTEMPTS: u32 = 6;
const STREAM_FLUSH_BASE_BACKOFF_MS: u64 = 1_000;
const MAX_STREAM_RETRY_BACKOFF_MS: u64 = 30_000;
/// How long a settled stream is remembered, so a late final for it edits instead of reposting.
const SETTLED_STREAM_RETENTION_MS: u64 = 600_000;
/// Telegram's answer to an edit whose text is already on screen: nothing left to do.
const NOT_MODIFIED: &str = "message is not modified";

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
    /// Settled means nothing more will be tried: the final text landed, or it was given up on.
    settled: bool,
    touched_ms: u64,
    retry_not_before_ms: u64,
    /// Failed attempts to settle the finished stream; see [`MAX_STREAM_FLUSH_ATTEMPTS`].
    flush_failures: u32,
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
            Some(ui) => self.draw(ui),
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
        // Release the stream map before locking a stream: upkeep locks them in that order too.
        let existing = lock(&self.streams).get(&sid).cloned();
        if let Some(existing) = existing {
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
            retry_not_before_ms: 0,
            flush_failures: 0,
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
        let now = now_ms();
        s.touched_ms = now;
        s.latest = p.text.clone();
        let _ = s.session.finalize(&p.text);
        // The host asked for this final, so it is always tried, even inside a backoff window
        // or after upkeep gave up; the host keeps its own retry budget.
        self.settle(&mut s, now)?;
        let id = s.message_id.clone();
        drop(s);
        lock(&self.streams).remove(sid);
        Ok(self.record_receipt(&p.idempotency_key, &id))
    }

    /// One attempt to make a finished stream's final text land. A failure is counted: a
    /// retryable one backs off, a terminal one or the attempt cap gives the stream up.
    fn settle(&self, s: &mut Stream, now: u64) -> Result<(), RpcError> {
        match self.reconcile(s) {
            Ok(()) => {
                s.settled = true;
                s.retry_not_before_ms = 0;
                Ok(())
            }
            Err(e) => {
                self.flush_failed(s, &e, now);
                Err(e)
            }
        }
    }

    fn flush_failed(&self, s: &mut Stream, e: &RpcError, now: u64) {
        s.flush_failures = s.flush_failures.saturating_add(1);
        let attempts = s.flush_failures;
        let event = |name: &str, level: Level| {
            TelemetryEvent::new("sense_telegram", name, level, now)
                .attr("code", e.code)
                .attr("attempts", attempts)
                .attr("error", e.message.clone())
        };
        if e.code != code::RETRYABLE || attempts >= MAX_STREAM_FLUSH_ATTEMPTS {
            s.settled = true;
            self.telemetry
                .emit(event("stream_flush_abandoned", Level::Error));
            return;
        }
        let backoff = STREAM_FLUSH_BASE_BACKOFF_MS.saturating_mul(1u64 << (attempts - 1).min(16));
        let wait = backoff.min(MAX_STREAM_RETRY_BACKOFF_MS);
        s.retry_not_before_ms = now.saturating_add(wait);
        self.telemetry
            .emit(event("stream_flush_failed", Level::Warn).attr("retry_in_ms", wait));
    }

    fn reconcile(&self, s: &mut Stream) -> Result<(), RpcError> {
        let parts = self.render(&s.latest);
        let Some(first) = parts.first() else {
            return Ok(());
        };
        if !first.trim().is_empty() && *first != s.on_screen {
            match self.api.edit_message_text(&s.chat_id, &s.message_id, first) {
                Ok(()) => {}
                // An earlier edit landed even though its answer was lost.
                Err(e) if e.code == code::TERMINAL && e.message.contains(NOT_MODIFIED) => {}
                Err(e) => return Err(e),
            }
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

    /// Background upkeep: flushes streams the host stopped feeding, retries failed final edits
    /// within [`MAX_STREAM_FLUSH_ATTEMPTS`], refreshes typing indicators and drops old settled
    /// streams.
    pub fn tick(&self, now: u64) {
        let streams: Vec<(String, Arc<Mutex<Stream>>)> = lock(&self.streams)
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        let mut expired = Vec::new();
        for (sid, stream) in streams {
            let mut s = lock(&stream);
            if !s.session.is_finalized() {
                let _ = s.session.flush_stalled(now);
            }
            if s.session.is_finalized() && !s.settled && now >= s.retry_not_before_ms {
                let _ = self.settle(&mut s, now);
            }
            if s.settled && now.saturating_sub(s.touched_ms) > SETTLED_STREAM_RETENTION_MS {
                expired.push((sid, Arc::clone(&stream)));
            }
        }
        if !expired.is_empty() {
            // Only after every stream lock is released: `stream_start` takes the map first.
            let mut map = lock(&self.streams);
            for (sid, stream) in expired {
                if map.get(&sid).is_some_and(|live| Arc::ptr_eq(live, &stream)) {
                    map.remove(&sid);
                }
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
            if !s.settled {
                let _ = self.settle(&mut s, now_ms());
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
    /// A card as Telegram draws it: its text and inline keyboard. A choice card gets a button
    /// per option, each on its own row. When a button can't carry its action (an id Telegram
    /// won't take as callback data), the card goes as text with a numbered reply per action.
    fn draw(&self, ui: &ComposedUi) -> (String, Option<Value>) {
        if let Some(code) = choice_code(ui) {
            return (choice_text(ui), Some(choice_keyboard(ui, code)));
        }
        if ui.actions.is_empty() {
            return (render_ui_text(ui), None);
        }
        match self.build_inline_keyboard(ui) {
            Some(keyboard) => (render_ui_text(ui), Some(keyboard)),
            None => (numbered_text(ui), None),
        }
    }

    /// One row of buttons, or `None` when the card has no actions or an action without an
    /// approval digest has an id Telegram can't take as callback data (1 to 64 bytes).
    fn build_inline_keyboard(&self, ui: &ComposedUi) -> Option<Value> {
        if ui.actions.is_empty() {
            return None;
        }
        let carried = ui
            .actions
            .iter()
            .all(|a| a.approval_digest.is_some() || (1..=64).contains(&a.id.len()));
        if !carried {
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
                    None => a.id.clone(),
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

/// A card whose buttons can't be drawn, as text: what [`render_ui_text`] shows, then a
/// numbered reply per action, as the host's own text fallback writes them.
fn numbered_text(ui: &ComposedUi) -> String {
    let mut text = render_ui_text(ui);
    text.push('\n');
    for (i, a) in ui.actions.iter().enumerate() {
        text.push_str(&format!("\nReply {} to {}", i + 1, a.label));
    }
    text
}

/// The code of a choice card, as the host's `compose::choice_card` builds one: a heading that
/// starts with a code a person types ("L7 · Which name ships?"), 1 to 5 options without an
/// approval digest, each option's effect the fact under its label, and every field on one
/// line. Anything else, an approval card included, is drawn as before.
fn choice_code(ui: &ComposedUi) -> Option<&str> {
    let (code, _) = ui.title.split_once(" \u{b7} ")?;
    let typeable = code.len() <= 12
        && code.starts_with(|c: char| c.is_ascii_uppercase())
        && code
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    let options = (1..=5).contains(&ui.actions.len())
        && ui.facts.len() == ui.actions.len()
        && ui
            .actions
            .iter()
            .zip(&ui.facts)
            .all(|(a, f)| a.approval_digest.is_none() && a.label == f.label);
    let one_line = [ui.title.as_str(), ui.body.as_str()]
        .into_iter()
        .chain(
            ui.facts
                .iter()
                .flat_map(|f| [f.label.as_str(), f.value.as_str()]),
        )
        .all(|field| !field.chars().any(breaks_line));
    (typeable && options && one_line).then_some(code)
}

/// A line break, a control character or a direction override.
fn breaks_line(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}'
                | '\u{2029}'
                | '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// A choice card's text above its buttons: the heading, the prompt, then each option's label
/// and what picking it does. The buttons say the labels, so nothing here is numbered.
fn choice_text(ui: &ComposedUi) -> String {
    let mut lines = vec![ui.title.clone()];
    if !ui.body.trim().is_empty() {
        lines.push(ui.body.trim().to_string());
    }
    lines.push(String::new());
    for f in &ui.facts {
        lines.push(format!("{} \u{2014} {}", f.label, f.value));
    }
    lines.join("\n")
}

/// One button per option, each on its own row so its label shows whole. A press sends the
/// coded answer a person would type ("L7 2"), which reaches the host as their reply.
fn choice_keyboard(ui: &ComposedUi, code: &str) -> Value {
    let rows: Vec<Value> = ui
        .actions
        .iter()
        .enumerate()
        .map(|(i, a)| json!([{"text": a.label, "callback_data": format!("{code} {}", i + 1)}]))
        .collect();
    Value::Array(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::TelegramApiConfig;
    use ouro_sense_sdk::{HostMeta, MemorySink};

    type Script = Arc<Mutex<VecDeque<(u16, Value)>>>;

    /// A Bot API stand-in: `editMessageText` answers from a script (then succeeds), every
    /// other method succeeds. Records each method called, with the text it carried.
    struct MockApi {
        url: String,
        calls: Arc<Mutex<Vec<(String, String)>>>,
        bodies: Arc<Mutex<Vec<(String, Value)>>>,
        edit_script: Script,
    }

    impl MockApi {
        fn start() -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.server_addr().to_ip().unwrap());
            let calls = Arc::new(Mutex::new(Vec::new()));
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let edit_script: Script = Arc::new(Mutex::new(VecDeque::new()));
            let (log, script) = (Arc::clone(&calls), Arc::clone(&edit_script));
            let body_log = Arc::clone(&bodies);
            std::thread::spawn(move || {
                for mut req in server.incoming_requests() {
                    let method = req.url().rsplit('/').next().unwrap_or_default().to_string();
                    let mut body = String::new();
                    let _ = req.as_reader().read_to_string(&mut body);
                    let sent: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let text = sent["text"].as_str().unwrap_or_default().to_string();
                    lock(&log).push((method.clone(), text));
                    lock(&body_log).push((method.clone(), sent));
                    let scripted = (method == "editMessageText")
                        .then(|| lock(&script).pop_front())
                        .flatten();
                    let (status, reply) = scripted.unwrap_or_else(|| match method.as_str() {
                        "sendMessage" => (200, json!({"ok": true, "result": {"message_id": 41}})),
                        _ => (200, json!({"ok": true, "result": true})),
                    });
                    let _ = req.respond(
                        tiny_http::Response::from_string(reply.to_string())
                            .with_status_code(status),
                    );
                }
            });
            Self {
                url,
                calls,
                bodies,
                edit_script,
            }
        }

        /// The whole body of the last `method` call.
        fn last_body(&self, method: &str) -> Option<Value> {
            lock(&self.bodies)
                .iter()
                .rev()
                .find(|(m, _)| m == method)
                .map(|(_, b)| b.clone())
        }

        fn fail_edit(&self, status: u16, description: &str) {
            lock(&self.edit_script).push_back((
                status,
                json!({"ok": false, "error_code": status, "description": description}),
            ));
        }

        fn count(&self, method: &str) -> usize {
            lock(&self.calls)
                .iter()
                .filter(|(m, _)| m == method)
                .count()
        }

        fn last(&self, method: &str) -> Option<String> {
            lock(&self.calls)
                .iter()
                .rev()
                .find(|(m, _)| m == method)
                .map(|(_, t)| t.clone())
        }
    }

    fn handler(api: &MockApi) -> (TelegramHandler, Arc<MemorySink>) {
        let api = TelegramApi::new(TelegramApiConfig {
            api_root: api.url.clone(),
            bot_token: "123:TEST".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        let cfg = OutboundConfig {
            // One early edit, then nothing until the final.
            throttle: StreamThrottle {
                min_interval_ms: 3_600_000,
                min_delta_chars: 1,
                stall_ms: 15_000,
            },
            ..OutboundConfig::default()
        };
        let telemetry = Arc::new(MemorySink::default());
        let h = TelegramHandler::new(
            Arc::new(api),
            cfg,
            Arc::clone(&telemetry) as Arc<dyn TelemetrySink>,
            Arc::new(ShutdownSignal::default()),
        );
        (h, telemetry)
    }

    fn params(kind: OutboundKind, key: &str, sid: &str, text: &str) -> OutboundParams {
        OutboundParams {
            meta: HostMeta {
                nonce: "n".into(),
                seq: 1,
            },
            idempotency_key: key.into(),
            transport: "telegram".into(),
            conversation_id: "500".into(),
            thread_id: None,
            kind,
            stream_id: Some(sid.into()),
            text: text.into(),
            composed_ui: None,
            attachments: vec![],
        }
    }

    /// Starts a stream and leaves it unfinished, as a host that stopped feeding it would.
    fn stalled(h: &TelegramHandler, sid: &str) {
        h.outbound(params(OutboundKind::StreamStart, "s-0", sid, "Start"))
            .unwrap();
        h.outbound(params(
            OutboundKind::StreamUpdate,
            "s-1",
            sid,
            "Start of a long answer",
        ))
        .unwrap();
    }

    fn named(t: &MemorySink, name: &str) -> Vec<TelemetryEvent> {
        t.events().into_iter().filter(|e| e.name == name).collect()
    }

    #[test]
    fn failing_final_edit_backs_off_and_is_given_up_after_the_attempt_cap() {
        let api = MockApi::start();
        let (h, telemetry) = handler(&api);
        stalled(&h, "cap");
        for _ in 0..MAX_STREAM_FLUSH_ATTEMPTS {
            api.fail_edit(502, "Bad Gateway");
        }
        let mut t = now_ms() + 60_000;
        h.tick(t);
        assert_eq!(api.count("editMessageText"), 1, "stalled stream flushed");
        h.tick(t + 999);
        assert_eq!(
            api.count("editMessageText"),
            1,
            "no retry inside the backoff"
        );
        let mut waits = Vec::new();
        for attempt in 2..=MAX_STREAM_FLUSH_ATTEMPTS {
            let wait = 1_000u64 << (attempt - 2);
            waits.push(json!(wait));
            t += wait;
            h.tick(t);
            assert_eq!(api.count("editMessageText"), attempt as usize);
        }
        for later in [1_000, 60_000, 120_000] {
            h.tick(t + later);
        }
        assert_eq!(
            api.count("editMessageText"),
            MAX_STREAM_FLUSH_ATTEMPTS as usize,
            "given up: upkeep never tries again"
        );
        let failed = named(&telemetry, "stream_flush_failed");
        let backoffs: Vec<_> = failed
            .iter()
            .map(|e| e.attrs["retry_in_ms"].clone())
            .collect();
        assert_eq!(backoffs, waits);
        let abandoned = named(&telemetry, "stream_flush_abandoned");
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].level, Level::Error);
        assert_eq!(abandoned[0].attrs["attempts"], MAX_STREAM_FLUSH_ATTEMPTS);
        assert_eq!(abandoned[0].attrs["code"], code::RETRYABLE);

        // A final the host still sends is always tried, and lands once Telegram recovers.
        h.outbound(params(
            OutboundKind::StreamFinal,
            "s-f",
            "cap",
            "Start of a long answer, done",
        ))
        .unwrap();
        assert_eq!(
            api.last("editMessageText").as_deref(),
            Some("Start of a long answer, done")
        );
    }

    #[test]
    fn terminal_final_edit_failure_is_given_up_without_upkeep_retries() {
        let api = MockApi::start();
        let (h, telemetry) = handler(&api);
        stalled(&h, "gone");
        api.fail_edit(400, "Bad Request: message to edit not found");
        let t = now_ms() + 60_000;
        for later in [0, 1_000, 30_000, 120_000] {
            h.tick(t + later);
        }
        assert_eq!(api.count("editMessageText"), 1);
        let abandoned = named(&telemetry, "stream_flush_abandoned");
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].attrs["code"], code::TERMINAL);
        assert_eq!(abandoned[0].attrs["attempts"], 1);

        // A final the host sends gets the terminal answer back; upkeep leaves it alone.
        h.outbound(params(OutboundKind::StreamStart, "h-0", "h", "Hi"))
            .unwrap();
        api.fail_edit(403, "Forbidden: bot was blocked by the user");
        let err = h
            .outbound(params(OutboundKind::StreamFinal, "h-f", "h", "Hi there"))
            .unwrap_err();
        assert_eq!(err.code, code::TERMINAL);
        h.tick(now_ms() + 60_000);
        assert_eq!(api.count("editMessageText"), 2);
        assert_eq!(named(&telemetry, "stream_flush_abandoned").len(), 2);
    }

    #[test]
    fn an_edit_telegram_calls_not_modified_counts_as_landed() {
        let api = MockApi::start();
        let (h, telemetry) = handler(&api);
        stalled(&h, "same");
        api.fail_edit(
            400,
            "Bad Request: message is not modified: specified new message content and reply \
             markup are exactly the same",
        );
        let t = now_ms() + 60_000;
        h.tick(t);
        h.tick(t + 60_000);
        assert_eq!(api.count("editMessageText"), 1);
        assert!(named(&telemetry, "stream_flush_abandoned").is_empty());
        assert!(named(&telemetry, "stream_flush_failed").is_empty());
    }

    #[test]
    fn settled_streams_are_forgotten_after_ten_minutes() {
        let api = MockApi::start();
        let (h, _) = handler(&api);
        stalled(&h, "old");
        let t = now_ms() + 60_000;
        h.tick(t);
        assert_eq!(api.count("editMessageText"), 1);
        h.tick(t + 600_001);
        // The stream is gone, so a very late final is posted as a fresh message.
        h.outbound(params(
            OutboundKind::StreamFinal,
            "late",
            "old",
            "Start of a long answer",
        ))
        .unwrap();
        assert_eq!(api.count("sendMessage"), 2);
        assert_eq!(api.count("editMessageText"), 1);
    }

    /// A choice card as the host's `compose::choice_card` builds it.
    fn choice(code: &str, title: &str, prompt: &str, options: &[(&str, &str, &str)]) -> ComposedUi {
        ComposedUi {
            title: format!("{code} \u{b7} {title}"),
            body: prompt.into(),
            facts: options
                .iter()
                .map(|(_, label, effect)| ouro_sense_sdk::UiFact {
                    label: (*label).into(),
                    value: (*effect).into(),
                })
                .collect(),
            actions: options
                .iter()
                .map(|(id, label, _)| ouro_sense_sdk::UiAction {
                    id: (*id).into(),
                    label: (*label).into(),
                    style: UiStyle::Secondary,
                    approval_digest: None,
                })
                .collect(),
        }
    }

    /// The letter in ouro-ui-core#150.
    fn which() -> ComposedUi {
        choice(
            "L7",
            "Slugger asks: Which name ships?",
            "It is your product.",
            &[
                ("orca", "Orca", "Ship as Orca."),
                ("ouro", "Ouro", "Ship as Ouro."),
            ],
        )
    }

    /// The host's text form of [`which`] (`compose::text_fallback`).
    const WHICH_TEXT: &str = "L7 \u{b7} Slugger asks: Which name ships?\nIt is your product.\nOptions (from Ouro):\n1 Orca \u{2014} Ship as Orca.\n2 Ouro \u{2014} Ship as Ouro.\nReply \"L7 1\" or \"L7 2\".";

    const FIVE: [(&str, &str, &str); 5] = [
        ("a", "Alpha", "It is A."),
        ("b", "Bravo", "It is B."),
        ("c", "Charlie", "It is C."),
        ("d", "Delta", "It is D."),
        ("e", "Echo", "It is E."),
    ];

    fn card(key: &str, ui: ComposedUi) -> OutboundParams {
        let mut p = params(OutboundKind::Message, key, "", WHICH_TEXT);
        p.stream_id = None;
        p.composed_ui = Some(ui);
        p
    }

    #[test]
    fn a_choice_card_has_a_button_per_option_that_answers_with_its_code() {
        let api = MockApi::start();
        let (h, _) = handler(&api);
        h.outbound(card("c1", which())).unwrap();
        let sent = api.last_body("sendMessage").unwrap();
        assert_eq!(
            sent["text"],
            "L7 \u{b7} Slugger asks: Which name ships?\nIt is your product.\n\nOrca \u{2014} Ship as Orca.\nOuro \u{2014} Ship as Ouro."
        );
        // A press sends "L7 1" or "L7 2", the answer a person would type, so it reaches the
        // host as their reply.
        assert_eq!(
            sent["reply_markup"]["inline_keyboard"],
            json!([
                [{"text": "Orca", "callback_data": "L7 1"}],
                [{"text": "Ouro", "callback_data": "L7 2"}],
            ])
        );
        assert!(
            sent.get("parse_mode").is_none(),
            "plain text, as every card"
        );
    }

    #[test]
    fn a_card_of_1_to_5_options_gets_one_row_per_option() {
        let api = MockApi::start();
        let (h, _) = handler(&api);
        for count in 1..=5 {
            let options = &FIVE[..count];
            h.outbound(card(
                &format!("c{count}"),
                choice("Q3", "Which day?", "", options),
            ))
            .unwrap();
            let sent = api.last_body("sendMessage").unwrap();
            let rows = sent["reply_markup"]["inline_keyboard"].as_array().unwrap();
            assert_eq!(rows.len(), count);
            for (i, (_, label, effect)) in options.iter().enumerate() {
                assert_eq!(
                    rows[i],
                    json!([{"text": label, "callback_data": format!("Q3 {}", i + 1)}])
                );
                let text = sent["text"].as_str().unwrap();
                assert!(
                    text.contains(&format!("\n{label} \u{2014} {effect}")),
                    "{text}"
                );
            }
            assert!(
                sent["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("Q3 \u{b7} Which day?\n\n")
            );
        }
        let heads_up = choice(
            "L12",
            "Slugger says: The build is green",
            "",
            &[("ack", "got it", "The sender knows you have read it.")],
        );
        h.outbound(card("c-heads-up", heads_up)).unwrap();
        assert_eq!(
            api.last_body("sendMessage").unwrap()["reply_markup"]["inline_keyboard"],
            json!([[{"text": "got it", "callback_data": "L12 1"}]])
        );
    }

    #[test]
    fn approval_cards_keep_their_one_row_of_signed_buttons() {
        let api = MockApi::start();
        let (h, _) = handler(&api);
        let action = |id: &str, label: &str, style| ouro_sense_sdk::UiAction {
            id: id.into(),
            label: label.into(),
            style,
            approval_digest: Some("dg1".into()),
        };
        let approval = ComposedUi {
            title: "Approval needed".into(),
            body: "Run the deploy".into(),
            facts: vec![ouro_sense_sdk::UiFact {
                label: "Needs".into(),
                value: "Friend trust or higher".into(),
            }],
            actions: vec![
                action("approve", "Approve", UiStyle::Primary),
                action("deny", "Deny", UiStyle::Destructive),
            ],
        };
        h.outbound(card("a1", approval)).unwrap();
        let sent = api.last_body("sendMessage").unwrap();
        assert_eq!(
            sent["text"],
            "**Approval needed**\nRun the deploy\n- Needs: Friend trust or higher"
        );
        assert_eq!(
            sent["reply_markup"]["inline_keyboard"],
            json!([[
                {"text": "Approve", "callback_data": encode_approval_callback(Decision::Granted, "approve", "dg1")},
                {"text": "Deny", "callback_data": encode_approval_callback(Decision::Denied, "deny", "dg1")},
            ]])
        );
    }

    #[test]
    fn a_card_whose_buttons_cannot_carry_its_actions_goes_as_numbered_text() {
        let api = MockApi::start();
        let (h, _) = handler(&api);
        let plain = |ids: [&str; 2]| ComposedUi {
            title: "Which name ships?".into(),
            body: String::new(),
            facts: vec![],
            actions: ids
                .iter()
                .zip(["Orca", "Ouro"])
                .map(|(id, label)| ouro_sense_sdk::UiAction {
                    id: (*id).into(),
                    label: label.into(),
                    style: UiStyle::Secondary,
                    approval_digest: None,
                })
                .collect(),
        };
        // Telegram takes 1 to 64 bytes of callback data.
        let too_long = "x".repeat(65);
        let too_many_bytes = "\u{e9}".repeat(33);
        for (n, ids) in [
            ["", "ouro"],
            [too_long.as_str(), "ouro"],
            ["orca", too_many_bytes.as_str()],
        ]
        .into_iter()
        .enumerate()
        {
            h.outbound(card(&format!("n{n}"), plain(ids))).unwrap();
            let sent = api.last_body("sendMessage").unwrap();
            assert!(sent.get("reply_markup").is_none(), "{ids:?}");
            assert_eq!(
                sent["text"],
                "**Which name ships?**\n\nReply 1 to Orca\nReply 2 to Ouro"
            );
        }
        // Ids that fit are the buttons' data, as before.
        h.outbound(card("fits", plain(["orca", "ouro"]))).unwrap();
        assert_eq!(
            api.last_body("sendMessage").unwrap()["reply_markup"]["inline_keyboard"],
            json!([[
                {"text": "Orca", "callback_data": "orca"},
                {"text": "Ouro", "callback_data": "ouro"},
            ]])
        );
    }

    #[test]
    fn a_streamed_reply_that_ends_in_a_choice_card_lands_as_its_numbered_text() {
        let api = MockApi::start();
        let (h, _) = handler(&api);
        h.outbound(params(OutboundKind::StreamStart, "s-0", "c", "Thinking"))
            .unwrap();
        let mut last = params(OutboundKind::StreamFinal, "s-1", "c", WHICH_TEXT);
        last.composed_ui = Some(which());
        h.outbound(last).unwrap();
        // A stream's last edit draws no card, approvals included, so the person gets the
        // text form and answers "L7 2".
        assert_eq!(api.last("editMessageText").as_deref(), Some(WHICH_TEXT));
    }
}
