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
        edit_script: Script,
    }

    impl MockApi {
        fn start() -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.server_addr().to_ip().unwrap());
            let calls = Arc::new(Mutex::new(Vec::new()));
            let edit_script: Script = Arc::new(Mutex::new(VecDeque::new()));
            let (log, script) = (Arc::clone(&calls), Arc::clone(&edit_script));
            std::thread::spawn(move || {
                for mut req in server.incoming_requests() {
                    let method = req.url().rsplit('/').next().unwrap_or_default().to_string();
                    let mut body = String::new();
                    let _ = req.as_reader().read_to_string(&mut body);
                    let sent: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let text = sent["text"].as_str().unwrap_or_default().to_string();
                    lock(&log).push((method.clone(), text));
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
                edit_script,
            }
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
}
