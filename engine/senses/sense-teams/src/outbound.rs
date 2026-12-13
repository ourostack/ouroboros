//! Outbound: Sense Protocol frames to Bot Framework activities.

use crate::card::{ADAPTIVE_CARD_CONTENT_TYPE, adaptive_card, choices, fallback_text};
use crate::connector::{BotApi, ConversationRef, retry_after_ms};
use crate::health::SendHealth;
use crate::hub::{Bounded, Hub, emit, lock};
use crate::markdown::{DEFAULT_TEAMS_MAX_BYTES, chunk_teams_markdown};
use ouro_chat_sense::stream::{StreamSession, StreamThrottle};
use ouro_chat_sense::typing::TypingKeepalive;
use ouro_sense_sdk::telemetry::{Level, TelemetrySink};
use ouro_sense_sdk::{
    AttachmentRef, ComposedUi, DeliveryReceipt, OutboundKind, OutboundParams, RpcError,
    SenseHandler, TypingParams, TypingState, code, now_ms,
};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Failed attempts to settle a finished stream before it is given up on. Upkeep retries a
/// retryable failure with exponential backoff (or Teams' `Retry-After`) until then, and gives
/// up on a terminal one at once, so a broken edit can never spin the upkeep thread.
pub const MAX_STREAM_FLUSH_ATTEMPTS: u32 = 6;
const STREAM_FLUSH_BASE_BACKOFF_MS: u64 = 1_000;
const MAX_STREAM_RETRY_BACKOFF_MS: u64 = 30_000;
/// How long a settled stream is remembered, so a late final for it edits instead of reposting.
const SETTLED_STREAM_RETENTION_MS: u64 = 600_000;
/// Attachments named one by one in a "not delivered" note; the rest are counted.
const MAX_LISTED_ATTACHMENTS: usize = 10;
const MAX_ATTACHMENT_LABEL_CHARS: usize = 80;

#[derive(Debug, Clone)]
pub struct OutboundConfig {
    /// Characters per Teams message; longer text is split with Markdown-safe chunking.
    pub max_chars: usize,
    /// UTF-8 bytes per Teams message; keeps payloads safely under Teams' ~28 KB activity limit.
    pub max_bytes: usize,
    pub throttle: StreamThrottle,
    pub typing_refresh_ms: u64,
    /// A typing indicator never outlives this, even if the host forgets to stop it.
    pub typing_max_ms: u64,
}

impl Default for OutboundConfig {
    fn default() -> Self {
        Self {
            max_chars: 4000,
            max_bytes: DEFAULT_TEAMS_MAX_BYTES,
            throttle: StreamThrottle::default(),
            typing_refresh_ms: 3_500,
            typing_max_ms: 120_000,
        }
    }
}

/// Raised once the host asks the plugin to shut down.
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

    pub fn is_set(&self) -> bool {
        *lock(&self.done)
    }

    /// Blocks until triggered or the timeout passes; true when triggered.
    pub fn wait(&self, timeout: Duration) -> bool {
        let guard = lock(&self.done);
        match self.cv.wait_timeout_while(guard, timeout, |d| !*d) {
            Ok((g, _)) => *g,
            Err(e) => *e.into_inner().0,
        }
    }
}

enum Delivery {
    /// Chunks already posted for a multi-part message, so a retry does not repeat them.
    Partial(Vec<String>),
    Done(DeliveryReceipt),
}

struct Stream {
    conv_id: String,
    conv: ConversationRef,
    reply_to: Option<String>,
    message_id: String,
    session: StreamSession,
    on_screen: String,
    latest: String,
    composed_ui: Option<ComposedUi>,
    card_sent: bool,
    extra_sent: usize,
    /// Settled means nothing more will be tried: the final text landed, or it was given up on.
    settled: bool,
    touched_ms: u64,
    retry_not_before_ms: u64,
    /// Failed attempts to settle the finished stream; see [`MAX_STREAM_FLUSH_ATTEMPTS`].
    flush_failures: u32,
    /// Attachments sent with this stream, listed in a note under the final text.
    undelivered: Vec<AttachmentRef>,
}

struct Typing {
    keep: TypingKeepalive,
    started_ms: u64,
}

pub struct TeamsHandler {
    hub: Arc<Hub>,
    api: Arc<BotApi>,
    cfg: OutboundConfig,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
    receipts: Mutex<Bounded<Delivery>>,
    streams: Mutex<HashMap<String, Arc<Mutex<Stream>>>>,
    typing: Mutex<HashMap<String, Typing>>,
}

impl TeamsHandler {
    pub fn new(
        hub: Arc<Hub>,
        api: Arc<BotApi>,
        cfg: OutboundConfig,
        telemetry: Arc<dyn TelemetrySink>,
        shutdown: Arc<ShutdownSignal>,
    ) -> Self {
        Self {
            hub,
            api,
            cfg,
            telemetry,
            shutdown,
            receipts: Mutex::new(Bounded::new(4096)),
            streams: Mutex::new(HashMap::new()),
            typing: Mutex::new(HashMap::new()),
        }
    }

    pub fn send_health(&self) -> Arc<SendHealth> {
        self.api.send_health()
    }

    /// Stops any active typing keepalive for one conversation.
    pub fn stop_typing(&self, conv_id: &str) {
        if let Some(mut t) = lock(&self.typing).remove(conv_id) {
            t.keep.stop();
        }
    }

    /// Stops all active typing keepalives (used on pause, disconnect, and shutdown).
    pub fn stop_all_typing(&self) {
        let mut typing = lock(&self.typing);
        for t in typing.values_mut() {
            t.keep.stop();
        }
        typing.clear();
    }

    fn render(&self, text: &str) -> Vec<String> {
        chunk_teams_markdown(text, self.cfg.max_chars, self.cfg.max_bytes)
    }

    fn receipt(id: &str) -> DeliveryReceipt {
        DeliveryReceipt {
            external_message_id: id.into(),
            delivered_at: now_ms(),
        }
    }

    fn cached(&self, key: &str) -> Option<DeliveryReceipt> {
        match lock(&self.receipts).get(key) {
            Some(Delivery::Done(r)) => Some(r.clone()),
            _ => None,
        }
    }

    fn posted(&self, key: &str) -> Vec<String> {
        match lock(&self.receipts).get(key) {
            Some(Delivery::Partial(ids)) => ids.clone(),
            _ => Vec::new(),
        }
    }

    fn store(&self, key: &str, d: Delivery) {
        lock(&self.receipts).insert(key, d);
    }

    fn done(&self, key: &str, message_id: &str) -> DeliveryReceipt {
        let r = Self::receipt(message_id);
        self.store(key, Delivery::Done(r.clone()));
        r
    }

    fn send_message(
        &self,
        p: &OutboundParams,
        conv: &ConversationRef,
    ) -> Result<DeliveryReceipt, RpcError> {
        let body = match &p.composed_ui {
            Some(ui) => fallback_text(ui),
            None => p.text.clone(),
        };
        self.report_undelivered(p.attachments.len());
        let text = with_attachment_note(&body, &p.attachments);
        let parts = self.render(&text);
        let card = p.composed_ui.as_ref().map(adaptive_card);
        if card.is_none() && parts.iter().all(|t| t.trim().is_empty()) {
            return Err(RpcError::new(code::TERMINAL, "message has no text"));
        }
        let reply_to = self
            .hub
            .reply_to(&p.conversation_id, p.thread_id.as_deref());
        let mut ids = self.posted(&p.idempotency_key);
        for (i, part) in parts.iter().enumerate().skip(ids.len()) {
            let attachments = match (&card, i + 1 == parts.len()) {
                (Some(c), true) => {
                    vec![serde_json::json!({
                        "contentType": ADAPTIVE_CARD_CONTENT_TYPE,
                        "content": c,
                    })]
                }
                _ => vec![],
            };
            let activity = BotApi::message_activity(
                &p.conversation_id,
                conv,
                part,
                reply_to.as_deref(),
                attachments,
            );
            ids.push(
                self.api
                    .send(&p.conversation_id, conv, reply_to.as_deref(), &activity)?,
            );
            self.store(&p.idempotency_key, Delivery::Partial(ids.clone()));
        }
        self.stop_typing(&p.conversation_id);
        if let Some(ui) = &p.composed_ui {
            let options = choices(ui);
            if options.iter().any(Option::is_some) {
                self.hub.offer_options(&p.conversation_id, options);
            }
        }
        Ok(self.done(&p.idempotency_key, ids.first().map_or("", String::as_str)))
    }

    fn stream_start(
        &self,
        p: &OutboundParams,
        conv: &ConversationRef,
    ) -> Result<DeliveryReceipt, RpcError> {
        let sid = p
            .stream_id
            .clone()
            .ok_or_else(|| RpcError::new(code::TERMINAL, "stream_start needs a stream_id"))?;
        // Release the stream map before locking a stream: upkeep locks them in that order too.
        let existing = lock(&self.streams).get(&sid).cloned();
        if let Some(existing) = existing {
            let id = lock(&existing).message_id.clone();
            return Ok(self.done(&p.idempotency_key, &id));
        }
        let now = now_ms();
        let mut session = StreamSession::new(self.cfg.throttle.clone(), now);
        let shown = session.update(&p.text, now);
        let first = shown
            .as_deref()
            .map(|t| self.render(t).swap_remove(0))
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "\u{2026}".into());
        let reply_to = self
            .hub
            .reply_to(&p.conversation_id, p.thread_id.as_deref());
        let activity = BotApi::message_activity(
            &p.conversation_id,
            conv,
            &first,
            reply_to.as_deref(),
            vec![],
        );
        let id = self
            .api
            .send(&p.conversation_id, conv, reply_to.as_deref(), &activity)?;
        self.stop_typing(&p.conversation_id);
        let mut stream = Stream {
            conv_id: p.conversation_id.clone(),
            conv: conv.clone(),
            reply_to,
            message_id: id.clone(),
            session,
            on_screen: first,
            latest: p.text.clone(),
            composed_ui: None,
            card_sent: false,
            extra_sent: 0,
            settled: false,
            touched_ms: now,
            retry_not_before_ms: 0,
            flush_failures: 0,
            undelivered: Vec::new(),
        };
        self.keep_undelivered(&mut stream, &p.attachments);
        lock(&self.streams).insert(sid, Arc::new(Mutex::new(stream)));
        Ok(self.done(&p.idempotency_key, &id))
    }

    fn stream_update(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let stream = self
            .stream_for(p)
            .ok_or_else(|| RpcError::new(code::TERMINAL, "unknown stream"))?;
        let mut s = lock(&stream);
        let now = now_ms();
        s.touched_ms = now;
        s.latest = p.text.clone();
        self.keep_undelivered(&mut s, &p.attachments);
        if now >= s.retry_not_before_ms
            && let Some(text) = s.session.update(&p.text, now)
        {
            let first = self.render(&text).swap_remove(0);
            if !first.trim().is_empty() && first != s.on_screen {
                match self
                    .api
                    .update_text(&s.conv_id, &s.conv, &s.message_id, &first)
                {
                    Ok(()) => {
                        s.on_screen = first;
                        s.retry_not_before_ms = 0;
                    }
                    Err(e) => {
                        if let Some(ms) = retry_after_ms(&e) {
                            s.retry_not_before_ms =
                                now.saturating_add(ms.min(MAX_STREAM_RETRY_BACKOFF_MS));
                        }
                        return Err(e);
                    }
                }
            }
        }
        let id = s.message_id.clone();
        drop(s);
        Ok(self.done(&p.idempotency_key, &id))
    }

    fn stream_final(
        &self,
        p: &OutboundParams,
        conv: &ConversationRef,
    ) -> Result<DeliveryReceipt, RpcError> {
        let Some(stream) = self.stream_for(p) else {
            // The stream is gone (restart); the final text still has to land.
            return self.send_message(p, conv);
        };
        let mut s = lock(&stream);
        let now = now_ms();
        s.touched_ms = now;
        self.keep_undelivered(&mut s, &p.attachments);
        if let Some(ui) = &p.composed_ui {
            s.latest = fallback_text(ui);
            s.composed_ui = Some(ui.clone());
        } else if !p.text.trim().is_empty() {
            s.latest = p.text.clone();
        }
        let latest = s.latest.clone();
        let _ = s.session.finalize(&latest);
        // The host asked for this final, so it is always tried, even inside a backoff window
        // or after upkeep gave up; the host keeps its own retry budget.
        self.settle(&mut s, now)?;
        let id = s.message_id.clone();
        let ui = s.composed_ui.clone();
        drop(s);
        self.stop_typing(&p.conversation_id);
        if let Some(ui) = &ui {
            let options = choices(ui);
            if options.iter().any(Option::is_some) {
                self.hub.offer_options(&p.conversation_id, options);
            }
        }
        if let Some(sid) = &p.stream_id {
            lock(&self.streams).remove(sid);
        }
        Ok(self.done(&p.idempotency_key, &id))
    }

    fn stream_for(&self, p: &OutboundParams) -> Option<Arc<Mutex<Stream>>> {
        let sid = p.stream_id.as_ref()?;
        lock(&self.streams).get(sid).cloned()
    }

    /// Records attachments that arrived with a stream frame; they are listed under the final
    /// text, since this sense cannot upload them.
    fn keep_undelivered(&self, s: &mut Stream, attachments: &[AttachmentRef]) {
        let before = s.undelivered.len();
        for a in attachments {
            if !s.undelivered.iter().any(|known| known.handle == a.handle) {
                s.undelivered.push(a.clone());
            }
        }
        self.report_undelivered(s.undelivered.len() - before);
    }

    fn report_undelivered(&self, count: usize) {
        if count > 0 {
            emit(
                self.telemetry.as_ref(),
                "attachments_not_delivered",
                Level::Warn,
                &[("count", count.into())],
            );
        }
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
        let http_status = e
            .data
            .as_ref()
            .and_then(|d| d.get("http_status"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if e.code != code::RETRYABLE || attempts >= MAX_STREAM_FLUSH_ATTEMPTS {
            s.settled = true;
            emit(
                self.telemetry.as_ref(),
                "stream_flush_abandoned",
                Level::Error,
                &[
                    ("code", e.code.into()),
                    ("http_status", http_status),
                    ("attempts", attempts.into()),
                ],
            );
            return;
        }
        let backoff = retry_after_ms(e).unwrap_or_else(|| {
            STREAM_FLUSH_BASE_BACKOFF_MS.saturating_mul(1u64 << (attempts - 1).min(16))
        });
        let wait = backoff.min(MAX_STREAM_RETRY_BACKOFF_MS);
        s.retry_not_before_ms = now.saturating_add(wait);
        emit(
            self.telemetry.as_ref(),
            "stream_flush_failed",
            Level::Warn,
            &[
                ("code", e.code.into()),
                ("http_status", http_status),
                ("attempt", attempts.into()),
                ("retry_in_ms", wait.into()),
            ],
        );
    }

    /// Makes the screen match the stream's latest text: the first chunk is an edit of the
    /// streamed message, any overflow follows as new messages. Only for finished streams, so
    /// the attachments note goes under the text here.
    fn reconcile(&self, s: &mut Stream) -> Result<(), RpcError> {
        let parts = self.render(&with_attachment_note(&s.latest, &s.undelivered));
        let Some(first) = parts.first() else {
            return Ok(());
        };
        let card = s.composed_ui.as_ref().map(adaptive_card);
        let card_on_first = card.is_some() && parts.len() == 1 && !s.card_sent;
        if (!first.trim().is_empty() && *first != s.on_screen) || card_on_first {
            let attachments = if card_on_first && let Some(c) = &card {
                vec![serde_json::json!({
                    "contentType": ADAPTIVE_CARD_CONTENT_TYPE,
                    "content": c,
                })]
            } else {
                vec![]
            };
            self.api
                .update_activity(&s.conv_id, &s.conv, &s.message_id, first, attachments)?;
            s.on_screen = first.clone();
            if card_on_first {
                s.card_sent = true;
            }
        }
        while s.extra_sent + 1 < parts.len() {
            let idx = s.extra_sent + 1;
            let part = &parts[idx];
            let attach_card = !s.card_sent && idx + 1 == parts.len();
            let attachments = match (&card, attach_card) {
                (Some(c), true) => vec![serde_json::json!({
                    "contentType": ADAPTIVE_CARD_CONTENT_TYPE,
                    "content": c,
                })],
                _ => vec![],
            };
            let activity = BotApi::message_activity(
                &s.conv_id,
                &s.conv,
                part,
                s.reply_to.as_deref(),
                attachments,
            );
            self.api
                .send(&s.conv_id, &s.conv, s.reply_to.as_deref(), &activity)?;
            if attach_card && card.is_some() {
                s.card_sent = true;
            }
            s.extra_sent += 1;
        }
        Ok(())
    }

    /// Background upkeep: flushes streams the host stopped feeding, retries failed final edits
    /// within [`MAX_STREAM_FLUSH_ATTEMPTS`], refreshes typing indicators and drops old settled
    /// streams. Safe to call as often as every second.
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
            .filter_map(|(c, t)| t.keep.tick(now).then(|| c.clone()))
            .collect();
        drop(typing);
        for conv_id in due {
            self.send_typing(&conv_id);
        }
    }

    fn send_typing(&self, conv_id: &str) {
        if let Some(conv) = self.hub.conversation(conv_id)
            && let Err(e) = self.api.typing(conv_id, &conv)
        {
            emit(
                self.telemetry.as_ref(),
                "typing_failed",
                Level::Debug,
                &[("code", e.code.into())],
            );
        }
    }

    /// Settles every open stream with its latest text; used at shutdown so nothing is left
    /// showing a half-written reply.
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

/// `text` with the note for attachments Teams cannot receive from this sense under it.
fn with_attachment_note(text: &str, attachments: &[AttachmentRef]) -> String {
    match attachment_note(attachments) {
        None => text.to_string(),
        Some(note) if text.trim().is_empty() => note,
        Some(note) => format!("{text}\n\n{note}"),
    }
}

/// Stands in for attachments this sense cannot upload: how many, why, then one line per file
/// with its name, type and size, so the reader knows exactly what is missing.
fn attachment_note(attachments: &[AttachmentRef]) -> Option<String> {
    let count = attachments.len();
    if count == 0 {
        return None;
    }
    let plural = if count == 1 { "" } else { "s" };
    let mut note = format!(
        "({count} attachment{plural} not delivered: this Teams connection cannot upload files)"
    );
    for (i, a) in attachments.iter().take(MAX_LISTED_ATTACHMENTS).enumerate() {
        let name = one_line(a.name.as_deref().unwrap_or_default())
            .unwrap_or_else(|| format!("attachment {}", i + 1));
        let mime = one_line(&a.mime).unwrap_or_else(|| "unknown type".into());
        note.push_str(&format!("\n- `{name}` ({mime}, {})", human_size(a.bytes)));
    }
    if count > MAX_LISTED_ATTACHMENTS {
        note.push_str(&format!("\n- and {} more", count - MAX_LISTED_ATTACHMENTS));
    }
    Some(note)
}

/// A label safe for one Markdown list line inside a code span: no control characters or
/// backticks, whitespace collapsed, long labels cut.
fn one_line(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() || c == '`' { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().count() <= MAX_ATTACHMENT_LABEL_CHARS {
        return Some(cleaned);
    }
    let mut cut: String = cleaned
        .chars()
        .take(MAX_ATTACHMENT_LABEL_CHARS - 1)
        .collect();
    cut.push('\u{2026}');
    Some(cut)
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

impl SenseHandler for TeamsHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if let Some(r) = self.cached(&p.idempotency_key) {
            return Ok(r);
        }
        let conv = self.hub.conversation(&p.conversation_id).ok_or_else(|| {
            RpcError::new(
                code::TERMINAL,
                "no known service url for this conversation; the user must message first",
            )
        })?;
        let opens_new = matches!(p.kind, OutboundKind::Message | OutboundKind::StreamStart);
        if opens_new && self.hub.is_paused() {
            return Err(RpcError::new(code::RETRYABLE, "sense is paused"));
        }
        match p.kind {
            OutboundKind::Message => self.send_message(&p, &conv),
            OutboundKind::StreamStart => self.stream_start(&p, &conv),
            OutboundKind::StreamUpdate => self.stream_update(&p),
            OutboundKind::StreamFinal => self.stream_final(&p, &conv),
        }
    }

    fn typing(&self, p: TypingParams) {
        match p.state {
            TypingState::Start => {
                if self.hub.is_paused() || self.hub.conversation(&p.conversation_id).is_none() {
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
                self.send_typing(&p.conversation_id);
            }
            TypingState::Stop => {
                self.stop_typing(&p.conversation_id);
            }
        }
    }

    fn pause(&self, paused: bool) {
        self.hub.set_paused(paused);
        if paused {
            self.stop_all_typing();
        }
    }

    fn shutdown(&self, _reason: &str) {
        self.stop_all_typing();
        self.flush_all();
        self.shutdown.trigger();
    }
}
