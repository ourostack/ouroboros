//! Outbound handler: maps Sense Protocol frames onto BlueBubbles REST calls using
//! iMessage plain-text formatting, URL-safe chunking, reply targeting, typing keepalives,
//! tapback reactions, and attachment delivery. The sense does not advertise streaming edits;
//! if a host streams anyway, edits are throttled, a failed edit is retried a bounded number of
//! times with backoff, and then the stream is dropped rather than retried forever.
//!
//! The typing indicator never outlives the work it shows. A send ends it whether the send lands
//! or fails, and so does the host's stop at the end of a turn, reply or not. A clear BlueBubbles
//! fails is retried by the upkeep loop with backoff, and a keepalive refresh that crosses a stop
//! in flight is cleared again once it lands.

use crate::api::{BlueBubblesApi, canonical_to_tapback};
use crate::format::{chunk_imessage, format_for_imessage};
use ouro_chat_sense::stream::{StreamSession, StreamThrottle};
use ouro_chat_sense::thread::{ReplyMap, ThreadKey};
use ouro_chat_sense::typing::TypingKeepalive;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, AttachmentRef, DeliveryReceipt, OutboundKind,
    OutboundParams, ReactionParams, RpcError, SenseHandler, TypingParams, TypingState, code,
    now_ms,
};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Attempts, in all, to put a finished stream's final text on screen. Then the stream is
/// dropped: the host's same-key retry of the final sends the whole text as a new message.
pub const MAX_FLUSH_ATTEMPTS: u32 = 3;
/// Backoff before the first retry of a failed final; it doubles with each failure.
pub const FLUSH_RETRY_BASE_MS: u64 = 1_000;
/// Attempts, in all, to clear a typing indicator before it is left to BlueBubbles.
pub const MAX_TYPING_CLEAR_ATTEMPTS: u32 = 4;
/// Backoff before the first retry of a failed typing clear; it doubles with each failure.
pub const TYPING_CLEAR_RETRY_BASE_MS: u64 = 1_000;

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
            max_chars: 2_000,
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
    chat_guid: String,
    reply_to: Option<String>,
    message_guid: String,
    session: StreamSession,
    on_screen: String,
    latest: String,
    extra_sent: usize,
    settled: bool,
    touched_ms: u64,
    /// A mid-stream edit failed: later updates stop editing (each failure can cost a full
    /// request timeout) and leave the screen to the final.
    live_edits_failed: bool,
    /// Failed attempts to put the final text on screen.
    flush_failures: u32,
    /// When the upkeep loop may next retry the final, after backoff.
    retry_at_ms: u64,
    /// The host's final, so a settle that lands later answers the host's same-key retry.
    final_key: Option<String>,
}

struct Typing {
    keep: TypingKeepalive,
    started_ms: u64,
}

/// A typing clear BlueBubbles failed, owed until it lands or its attempts run out.
struct PendingClear {
    attempts: u32,
    retry_at_ms: u64,
}

/// Typing per chat: the indicators being kept up, and the clears still owed.
#[derive(Default)]
struct TypingBook {
    active: HashMap<String, Typing>,
    clears: HashMap<String, PendingClear>,
}

pub struct IMessageHandler {
    api: Arc<BlueBubblesApi>,
    cfg: OutboundConfig,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
    paused: AtomicBool,
    replies: Mutex<ReplyMap>,
    receipts: Mutex<BoundedMap<DeliveryReceipt>>,
    streams: Mutex<HashMap<String, Arc<Mutex<Stream>>>>,
    typing: Mutex<TypingBook>,
}

impl IMessageHandler {
    pub fn new(
        api: Arc<BlueBubblesApi>,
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
            streams: Mutex::new(HashMap::new()),
            typing: Mutex::new(TypingBook::default()),
        }
    }

    pub fn observe_inbound(&self, chat_guid: &str, thread_id: Option<&str>, message_guid: &str) {
        lock(&self.replies).observe(
            ThreadKey {
                conversation_id: chat_guid.into(),
                thread_id: thread_id.map(str::to_string),
            },
            message_guid,
        );
    }

    pub fn send_health(&self) -> Arc<crate::health::SendHealth> {
        self.api.send_health()
    }

    /// Stops any active typing keepalive for one chat and notifies BlueBubbles to clear the
    /// typing indicator when it was active.
    pub fn stop_typing(&self, chat_guid: &str) {
        if self.take_typing(chat_guid) {
            self.clear_typing(chat_guid, now_ms());
        }
    }

    /// Stops all active typing keepalives and sends BlueBubbles stop-typing calls for every
    /// active chat (used on pause, disconnect, and shutdown).
    pub fn stop_all_typing(&self) {
        let active: Vec<String> = lock(&self.typing)
            .active
            .drain()
            .map(|(chat, _)| chat)
            .collect();
        let now = now_ms();
        for chat in active {
            self.clear_typing(&chat, now);
        }
    }

    /// Stops a chat's typing keepalive; returns whether one was running.
    fn take_typing(&self, chat_guid: &str) -> bool {
        lock(&self.typing).active.remove(chat_guid).is_some()
    }

    /// Clears a chat's typing indicator. A clear that fails for a reason that can pass is owed,
    /// and the upkeep loop retries it with backoff, so a failed call doesn't leave "..." on the
    /// person's screen.
    fn clear_typing(&self, chat_guid: &str, now: u64) {
        let result = self.api.set_typing(chat_guid, false);
        let mut book = lock(&self.typing);
        let Err(e) = result else {
            book.clears.remove(chat_guid);
            return;
        };
        if book.active.contains_key(chat_guid) {
            // Typing started again meanwhile: there is nothing to clear.
            book.clears.remove(chat_guid);
            return;
        }
        let attempts = book.clears.get(chat_guid).map_or(0, |c| c.attempts) + 1;
        let retry = e.code == code::RETRYABLE && attempts < MAX_TYPING_CLEAR_ATTEMPTS;
        if retry {
            let backoff = TYPING_CLEAR_RETRY_BASE_MS << (attempts - 1).min(16);
            book.clears.insert(
                chat_guid.to_string(),
                PendingClear {
                    attempts,
                    retry_at_ms: now.saturating_add(backoff),
                },
            );
        } else {
            book.clears.remove(chat_guid);
        }
        drop(book);
        let name = if retry {
            "typing_clear_failed"
        } else {
            "typing_clear_abandoned"
        };
        self.emit(name, Level::Warn, &e.message);
    }

    /// Sends a typing indicator. If the chat stopped typing while the call was in flight, the
    /// stop's clear may have landed first, so the indicator is cleared again.
    fn show_typing(&self, chat_guid: &str, now: u64) {
        let _ = self.api.set_typing(chat_guid, true);
        let still_typing = lock(&self.typing).active.contains_key(chat_guid);
        if !still_typing {
            self.clear_typing(chat_guid, now);
        }
    }

    fn reply_to(&self, chat_guid: &str, thread_id: Option<&str>) -> Option<String> {
        lock(&self.replies).reply_to(&ThreadKey {
            conversation_id: chat_guid.into(),
            thread_id: thread_id.map(str::to_string),
        })
    }

    fn render(&self, text: &str) -> Vec<String> {
        chunk_imessage(&format_for_imessage(text), self.cfg.max_chars)
    }

    fn emit(&self, name: &str, level: Level, detail: &str) {
        self.telemetry.emit(
            TelemetryEvent::new("sense_imessage", name, level, now_ms()).attr("detail", detail),
        );
    }

    fn record_receipt(&self, key: &str, guid: &str) -> DeliveryReceipt {
        let r = DeliveryReceipt {
            external_message_id: guid.into(),
            delivered_at: now_ms(),
        };
        lock(&self.receipts).insert(key, r.clone());
        r
    }

    /// Uploads a message's attachments, in order, before any of its text. One with no file
    /// behind it is returned by name for the text to mention. One whose file can't be read,
    /// or whose staged name is now a link, refuses the whole send before anything goes out, so
    /// the agent hears the message failed instead of its caption arriving alone. Each upload
    /// is remembered under the message's key, so a retry of the same message after a later
    /// failure skips what already went out.
    fn send_attachments(
        &self,
        chat_guid: &str,
        idempotency_key: &str,
        attachments: &[AttachmentRef],
    ) -> Result<(Option<String>, Vec<String>), RpcError> {
        for (idx, att) in attachments.iter().enumerate() {
            let Some(path) = attachment_path(att) else {
                continue;
            };
            let readable = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
                && std::fs::File::open(path).is_ok();
            if !readable {
                let label = attachment_label(att, idx);
                self.emit("attachment_unreadable", Level::Warn, &label);
                return Err(RpcError::new(
                    code::TERMINAL,
                    format!(
                        "attachment `{label}` can't be read where it was staged; nothing was sent"
                    ),
                ));
            }
        }
        let mut first_guid = None;
        let mut undelivered = Vec::new();
        for (idx, att) in attachments.iter().enumerate() {
            let label = attachment_label(att, idx);
            let Some(path) = attachment_path(att) else {
                undelivered.push(label);
                continue;
            };
            let progress_key = format!("{idempotency_key}:att:{idx}");
            let sent = lock(&self.receipts)
                .get(&progress_key)
                .map(|r| r.external_message_id.clone());
            let guid = match sent {
                Some(guid) => guid,
                None => {
                    let temp_guid = format!("ouro:att:{idempotency_key}:{idx}");
                    let guid = self
                        .api
                        .send_attachment(chat_guid, path, &label, &att.mime, &temp_guid)
                        .map_err(|mut e| {
                            e.message = format!(
                                "attachment `{label}` ({} of {}) not sent: {}",
                                idx + 1,
                                attachments.len(),
                                e.message
                            );
                            self.emit("attachment_send_failed", Level::Warn, &e.message);
                            e
                        })?;
                    self.record_receipt(&progress_key, &guid);
                    guid
                }
            };
            if first_guid.is_none() {
                first_guid = Some(guid);
            }
        }
        Ok((first_guid, undelivered))
    }

    fn send_message(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut text = p.text.clone();
        if let Some(ui) = &p.composed_ui {
            text = format_composed_ui(ui);
        }
        let (att_guid, undelivered) =
            self.send_attachments(&p.conversation_id, &p.idempotency_key, &p.attachments)?;
        if !undelivered.is_empty() {
            let note = format!(
                "({} attachment(s) not delivered: {})",
                undelivered.len(),
                undelivered.join(", ")
            );
            if text.trim().is_empty() {
                text = note;
            } else {
                text.push_str("\n\n");
                text.push_str(&note);
            }
        }
        let parts = self.render(&text);
        let has_text = parts.iter().any(|s| !s.trim().is_empty());
        if !has_text && att_guid.is_none() {
            return Err(RpcError::new(code::TERMINAL, "message has no text"));
        }
        let reply_to = self.reply_to(&p.conversation_id, p.thread_id.as_deref());
        let mut first_guid = att_guid.unwrap_or_default();
        if has_text {
            for (idx, part) in parts.iter().enumerate() {
                // A long reply goes out in parts. Each one sent is remembered under the
                // message's key, so the host's retry after a later part fails sends only the rest.
                let progress_key = format!("{}:part:{idx}", p.idempotency_key);
                let sent = lock(&self.receipts)
                    .get(&progress_key)
                    .map(|r| r.external_message_id.clone());
                let guid = match sent {
                    Some(guid) => guid,
                    None => {
                        let temp_guid = format!("ouro:{}:{idx}", p.idempotency_key);
                        let guid = self.api.send_text(
                            &p.conversation_id,
                            part,
                            if idx == 0 { reply_to.as_deref() } else { None },
                            &temp_guid,
                        )?;
                        if parts.len() > 1 {
                            self.record_receipt(&progress_key, &guid);
                        }
                        guid
                    }
                };
                if idx == 0 {
                    first_guid = guid;
                }
            }
        }
        Ok(self.record_receipt(&p.idempotency_key, &first_guid))
    }

    fn stream_start(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let sid = p
            .stream_id
            .clone()
            .ok_or_else(|| RpcError::new(code::TERMINAL, "stream_start needs stream_id"))?;
        // Never hold the map while taking a stream's lock: the upkeep loop takes them the
        // other way round.
        let existing = lock(&self.streams).get(&sid).cloned();
        if let Some(existing) = existing {
            let guid = lock(&existing).message_guid.clone();
            return Ok(self.record_receipt(&p.idempotency_key, &guid));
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
        let temp_guid = format!("ouro:stream:{sid}");
        let guid =
            self.api
                .send_text(&p.conversation_id, &first, reply_to.as_deref(), &temp_guid)?;
        let stream = Stream {
            chat_guid: p.conversation_id.clone(),
            reply_to,
            message_guid: guid.clone(),
            session,
            on_screen: first,
            latest: p.text.clone(),
            extra_sent: 0,
            settled: false,
            touched_ms: now,
            live_edits_failed: false,
            flush_failures: 0,
            retry_at_ms: 0,
            final_key: None,
        };
        lock(&self.streams).insert(sid, Arc::new(Mutex::new(stream)));
        Ok(self.record_receipt(&p.idempotency_key, &guid))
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
            if !s.live_edits_failed && !first.trim().is_empty() && first != s.on_screen {
                if let Err(e) = self.api.edit_message(&s.message_guid, &first) {
                    s.live_edits_failed = true;
                    self.emit("stream_edit_failed", Level::Warn, &e.message);
                    return Err(e);
                }
                s.on_screen = first;
            }
        }
        let guid = s.message_guid.clone();
        drop(s);
        Ok(self.record_receipt(&p.idempotency_key, &guid))
    }

    fn stream_final(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let Some(sid) = p.stream_id.as_deref() else {
            return self.send_message(p);
        };
        let Some(stream) = lock(&self.streams).get(sid).cloned() else {
            // Never opened here, or dropped after its edits kept failing: send it whole.
            return self.send_message(p);
        };
        let (_, undelivered) =
            self.send_attachments(&p.conversation_id, &p.idempotency_key, &p.attachments)?;
        let mut s = lock(&stream);
        let now = now_ms();
        s.touched_ms = now;
        if let Some(ui) = &p.composed_ui {
            s.latest = format_composed_ui(ui);
        } else if !p.text.trim().is_empty() {
            s.latest = p.text.clone();
        }
        if !undelivered.is_empty() {
            let note = format!(
                "({} attachment(s) not delivered: {})",
                undelivered.len(),
                undelivered.join(", ")
            );
            if s.latest.trim().is_empty() {
                s.latest = note;
            } else {
                s.latest.push_str("\n\n");
                s.latest.push_str(&note);
            }
        }
        let latest = s.latest.clone();
        let _ = s.session.finalize(&latest);
        s.final_key = Some(p.idempotency_key.clone());
        if let Err(e) = self.reconcile(&mut s) {
            // The upkeep loop retries with backoff until the attempts run out.
            let exhausted = self.flush_failed(&mut s, now, &e);
            drop(s);
            if exhausted {
                self.forget_stream(sid, &stream);
            }
            return Err(e);
        }
        s.settled = true;
        let guid = s.message_guid.clone();
        drop(s);
        self.forget_stream(sid, &stream);
        Ok(self.record_receipt(&p.idempotency_key, &guid))
    }

    /// Counts a failed attempt at a stream's final text and schedules the next one. Returns
    /// whether the attempts are spent and the stream must be dropped.
    fn flush_failed(&self, s: &mut Stream, now: u64, e: &RpcError) -> bool {
        s.flush_failures += 1;
        let backoff = FLUSH_RETRY_BASE_MS << s.flush_failures.saturating_sub(1).min(16);
        s.retry_at_ms = now.saturating_add(backoff);
        let exhausted = s.flush_failures >= MAX_FLUSH_ATTEMPTS;
        let name = if exhausted {
            "stream_abandoned"
        } else {
            "stream_flush_failed"
        };
        self.emit(name, Level::Warn, &e.message);
        exhausted
    }

    /// Drops a stream from the map, unless a newer stream has taken its id meanwhile.
    fn forget_stream(&self, sid: &str, stream: &Arc<Mutex<Stream>>) {
        let mut streams = lock(&self.streams);
        if streams.get(sid).is_some_and(|s| Arc::ptr_eq(s, stream)) {
            streams.remove(sid);
        }
    }

    fn reconcile(&self, s: &mut Stream) -> Result<(), RpcError> {
        let parts = self.render(&s.latest);
        let Some(first) = parts.first() else {
            return Ok(());
        };
        if !first.trim().is_empty() && *first != s.on_screen {
            self.api.edit_message(&s.message_guid, first)?;
            s.on_screen = first.clone();
        }
        while s.extra_sent + 1 < parts.len() {
            let idx = s.extra_sent + 1;
            let temp = format!("ouro:overflow:{}:{idx}", s.message_guid);
            let _ = self
                .api
                .send_text(&s.chat_guid, &parts[idx], s.reply_to.as_deref(), &temp)?;
            s.extra_sent += 1;
        }
        Ok(())
    }

    pub fn tick(&self, now: u64) {
        let streams: Vec<(String, Arc<Mutex<Stream>>)> = lock(&self.streams)
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        let mut forget = Vec::new();
        for (sid, stream) in streams {
            let mut s = lock(&stream);
            if !s.session.is_finalized() {
                let _ = s.session.flush_stalled(now);
            }
            let mut exhausted = false;
            if s.session.is_finalized() && !s.settled && now >= s.retry_at_ms {
                match self.reconcile(&mut s) {
                    Ok(()) => {
                        s.settled = true;
                        if let Some(key) = s.final_key.clone() {
                            self.record_receipt(&key, &s.message_guid);
                        }
                    }
                    Err(e) => exhausted = self.flush_failed(&mut s, now, &e),
                }
            }
            let idle = s.settled && now.saturating_sub(s.touched_ms) > 600_000;
            drop(s);
            // Released first: the map is never taken while a stream is held.
            if exhausted || idle {
                forget.push((sid, stream));
            }
        }
        for (sid, stream) in forget {
            self.forget_stream(&sid, &stream);
        }
        let (clear, due) = {
            let mut book = lock(&self.typing);
            let TypingBook { active, clears } = &mut *book;
            let mut clear: Vec<String> = active
                .iter()
                .filter(|(_, t)| now.saturating_sub(t.started_ms) > self.cfg.typing_max_ms)
                .map(|(chat, _)| chat.clone())
                .collect();
            for chat in &clear {
                active.remove(chat);
            }
            // A chat typing again owes no clear; the rest are retried once their backoff ends.
            clears.retain(|chat, _| !active.contains_key(chat));
            clear.extend(
                clears
                    .iter()
                    .filter(|(_, c)| now >= c.retry_at_ms)
                    .map(|(chat, _)| chat.clone()),
            );
            let due: Vec<String> = active
                .iter_mut()
                .filter_map(|(chat, t)| t.keep.tick(now).then(|| chat.clone()))
                .collect();
            (clear, due)
        };
        for chat in clear {
            self.clear_typing(&chat, now);
        }
        for chat in due {
            self.show_typing(&chat, now);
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

impl SenseHandler for IMessageHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if let Some(r) = lock(&self.receipts).get(&p.idempotency_key).cloned() {
            return Ok(r);
        }
        let opens_new = matches!(p.kind, OutboundKind::Message | OutboundKind::StreamStart);
        if opens_new && self.paused.load(Ordering::SeqCst) {
            return Err(RpcError::new(code::RETRYABLE, "sense is paused"));
        }
        // A send ends the chat's typing indicator whether it lands or fails. The keepalive
        // stops first, so no refresh goes out while the send is in flight.
        let was_typing = self.take_typing(&p.conversation_id);
        let result = match p.kind {
            OutboundKind::Message => self.send_message(&p),
            OutboundKind::StreamStart => self.stream_start(&p),
            OutboundKind::StreamUpdate => self.stream_update(&p),
            OutboundKind::StreamFinal => self.stream_final(&p),
        };
        if was_typing {
            self.clear_typing(&p.conversation_id, now_ms());
        }
        result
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
                {
                    let mut book = lock(&self.typing);
                    book.clears.remove(&p.conversation_id);
                    book.active.insert(
                        p.conversation_id.clone(),
                        Typing {
                            keep,
                            started_ms: now,
                        },
                    );
                }
                self.show_typing(&p.conversation_id, now);
            }
            TypingState::Stop => {
                // Sent even when no keepalive runs here, so a turn that ends without a reply
                // always clears the indicator.
                self.take_typing(&p.conversation_id);
                self.clear_typing(&p.conversation_id, now_ms());
            }
        }
    }

    fn reaction(&self, p: ReactionParams) -> Result<DeliveryReceipt, RpcError> {
        if let Some(r) = lock(&self.receipts).get(&p.idempotency_key).cloned() {
            return Ok(r);
        }
        let tapback = canonical_to_tapback(&p.name).ok_or_else(|| {
            RpcError::new(
                code::UNSUPPORTED,
                format!("unsupported iMessage tapback `{}`", p.name),
            )
        })?;
        let guid = self
            .api
            .react(&p.conversation_id, &p.target_external_id, tapback)?;
        Ok(self.record_receipt(&p.idempotency_key, &guid))
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        match req.action {
            ActionName::ChannelReact => {
                let Some(chat) = req.args.get("conversation_id").and_then(|v| v.as_str()) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing conversation_id"),
                    );
                };
                let Some(target) = req.args.get("target_external_id").and_then(|v| v.as_str())
                else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing target_external_id"),
                    );
                };
                let Some(name) = req.args.get("name").and_then(|v| v.as_str()) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing name"),
                    );
                };
                let Some(tapback) = canonical_to_tapback(name) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::UNSUPPORTED, "unsupported tapback"),
                    );
                };
                match self.api.react(chat, target, tapback) {
                    Ok(guid) => ActionResult::ok(&req.request_id, json!({"message_guid": guid})),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            ActionName::ChannelEdit => {
                let Some(guid) = req.args.get("message_id").and_then(|v| v.as_str()) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing message_id"),
                    );
                };
                let Some(text) = req.args.get("text").and_then(|v| v.as_str()) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing text"),
                    );
                };
                match self.api.edit_message(guid, text) {
                    Ok(()) => ActionResult::ok(&req.request_id, json!({"edited": true})),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            _ => ActionResult::error(
                &req.request_id,
                RpcError::new(code::UNSUPPORTED, "action not supported by sense-imessage"),
            ),
        }
    }

    fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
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

/// The name an attachment goes out under: its own, else its place in the message.
fn attachment_label(att: &AttachmentRef, idx: usize) -> String {
    att.name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| format!("attachment-{}", idx + 1))
}

/// The file behind an attachment, when it names one.
fn attachment_path(att: &AttachmentRef) -> Option<&Path> {
    att.path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(Path::new)
}

/// A card as iMessage shows it, in text: a choice card as its own text form, anything else as
/// its title, body, facts and numbered actions.
fn format_composed_ui(ui: &ouro_sense_sdk::ComposedUi) -> String {
    if let Some(code) = choice_code(ui) {
        return choice_text(ui, code);
    }
    let mut lines = vec![ui.title.clone()];
    if !ui.body.trim().is_empty() {
        lines.push(ui.body.clone());
    }
    for f in &ui.facts {
        lines.push(format!("- {}: {}", f.label, f.value));
    }
    for (i, a) in ui.actions.iter().enumerate() {
        lines.push(format!("{}. {}", i + 1, a.label));
    }
    lines.join("\n")
}

/// The code of a choice card, as the host's `compose::choice_card` builds one: a heading that
/// starts with a code a person types ("L7 · Which name ships?"), 1 to 5 options without an
/// approval digest, each option's effect the fact under its label, and every field on one
/// line. Anything else, an approval card included, is drawn as before.
fn choice_code(ui: &ouro_sense_sdk::ComposedUi) -> Option<&str> {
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

/// A choice card as text, as the host writes it (`compose::text_fallback`): the heading, the
/// prompt, the options line, one numbered line per option, then the replies that answer it,
/// which a person types on their phone ("L7 2").
fn choice_text(ui: &ouro_sense_sdk::ComposedUi, code: &str) -> String {
    let mut lines = vec![ui.title.clone()];
    if !ui.body.trim().is_empty() {
        lines.push(ui.body.trim().to_string());
    }
    lines.push("Options (from Ouro):".into());
    for (i, f) in ui.facts.iter().enumerate() {
        lines.push(format!("{} {} \u{2014} {}", i + 1, f.label, f.value));
    }
    let answers: Vec<String> = (1..=ui.actions.len())
        .map(|n| format!("\"{code} {n}\""))
        .collect();
    let replies = match answers.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    };
    lines.push(format!("Reply {replies}."));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::BlueBubblesConfig;
    use ouro_sense_sdk::{ComposedUi, HostMeta, NullSink, UiAction, UiFact, UiStyle};

    const CHAT: &str = "iMessage;-;+15550100000";

    /// Each text sent, with the message it answers inline.
    type Sent = Arc<Mutex<Vec<(String, Option<String>)>>>;

    /// A BlueBubbles server stand-in that keeps the text of each message sent through it, and
    /// the message it was sent as an inline reply to.
    fn bluebubbles() -> (String, Sent) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let texts = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&texts);
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                let sent: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                if req.url().starts_with("/api/v1/message/text") {
                    let text = sent["message"].as_str().unwrap_or_default().to_string();
                    let inline = sent["selectedMessageGuid"].as_str().map(str::to_string);
                    lock(&log).push((text, inline));
                }
                let reply = json!({"status": 200, "data": {"guid": "bb-msg-1"}}).to_string();
                let _ = req.respond(tiny_http::Response::from_string(reply));
            }
        });
        (url, texts)
    }

    fn handler(url: &str) -> IMessageHandler {
        let api = BlueBubblesApi::new(BlueBubblesConfig {
            base_url: url.into(),
            password: "pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        IMessageHandler::new(
            Arc::new(api),
            OutboundConfig::default(),
            Arc::new(NullSink),
            Arc::new(ShutdownSignal::default()),
        )
    }

    fn message(key: &str, text: &str, ui: Option<ComposedUi>) -> OutboundParams {
        OutboundParams {
            meta: HostMeta {
                nonce: "n".into(),
                seq: 1,
            },
            idempotency_key: key.into(),
            transport: "imessage".into(),
            conversation_id: CHAT.into(),
            thread_id: None,
            kind: OutboundKind::Message,
            stream_id: None,
            text: text.into(),
            composed_ui: ui,
            attachments: vec![],
        }
    }

    /// Sends `p` and gives back the text the person's phone receives.
    fn delivered(p: OutboundParams) -> String {
        let (url, texts) = bluebubbles();
        handler(&url).outbound(p).unwrap();
        let texts = lock(&texts).clone();
        assert_eq!(texts.len(), 1, "one message: {texts:?}");
        texts[0].0.clone()
    }

    #[test]
    fn a_reply_is_inline_only_when_the_person_wrote_inline_and_only_its_first_part() {
        let (url, sent) = bluebubbles();
        let h = handler(&url);
        h.observe_inbound(CHAT, None, "top-1");
        h.outbound(message("top", "hi", None)).unwrap();
        h.observe_inbound(CHAT, Some("root-1"), "inline-1");
        let mut threaded = message(
            "in",
            &format!("{}\n\n{}", "a".repeat(1_500), "b".repeat(1_500)),
            None,
        );
        threaded.thread_id = Some("root-1".into());
        h.outbound(threaded).unwrap();
        let inline: Vec<Option<String>> = lock(&sent).iter().map(|(_, i)| i.clone()).collect();
        assert_eq!(inline, [None, Some("inline-1".into()), None]);
    }

    /// A choice card as the host's `compose::choice_card` builds it.
    fn choice(code: &str, title: &str, prompt: &str, options: &[(&str, &str, &str)]) -> ComposedUi {
        ComposedUi {
            title: format!("{code} \u{b7} {title}"),
            body: prompt.into(),
            facts: options
                .iter()
                .map(|(_, label, effect)| UiFact {
                    label: (*label).into(),
                    value: (*effect).into(),
                })
                .collect(),
            actions: options
                .iter()
                .map(|(id, label, _)| UiAction {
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

    #[test]
    fn the_hosts_text_form_of_a_choice_card_reaches_the_phone_as_written() {
        // iMessage draws no cards, so the host sends the card's text form alone.
        assert_eq!(delivered(message("t1", WHICH_TEXT, None)), WHICH_TEXT);
    }

    #[test]
    fn a_choice_card_is_its_numbered_text_form_with_the_replies_that_answer_it() {
        assert_eq!(format_composed_ui(&which()), WHICH_TEXT);
        assert_eq!(delivered(message("c1", "", Some(which()))), WHICH_TEXT);
        let heads_up = choice(
            "L12",
            "Slugger says: The build is green",
            "",
            &[("ack", "got it", "The sender knows you have read it.")],
        );
        assert_eq!(
            format_composed_ui(&heads_up),
            "L12 \u{b7} Slugger says: The build is green\nOptions (from Ouro):\n1 got it \u{2014} The sender knows you have read it.\nReply \"L12 1\"."
        );
        for count in 1..=5 {
            let text = format_composed_ui(&choice("Q3", "Which day?", "", &FIVE[..count]));
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), count + 3, "{text}");
            for (i, (_, label, effect)) in FIVE[..count].iter().enumerate() {
                assert_eq!(lines[i + 2], format!("{} {label} \u{2014} {effect}", i + 1));
            }
            let replies: Vec<String> = (1..=count).map(|n| format!("\"Q3 {n}\"")).collect();
            assert!(
                lines[count + 2].starts_with("Reply ")
                    && replies
                        .iter()
                        .all(|r| lines[count + 2].contains(r.as_str()))
            );
            // Nothing the phone would show as markup or reflow.
            assert_eq!(
                chunk_imessage(&format_for_imessage(&text), 2_000),
                vec![text]
            );
        }
    }

    #[test]
    fn approval_cards_and_cards_that_are_not_checked_choices_are_shown_as_before() {
        let action = |id: &str, label: &str, style| UiAction {
            id: id.into(),
            label: label.into(),
            style,
            approval_digest: Some("dg1".into()),
        };
        let approval = ComposedUi {
            title: "Approval needed".into(),
            body: "Run the deploy".into(),
            facts: vec![UiFact {
                label: "Needs".into(),
                value: "Friend trust or higher".into(),
            }],
            actions: vec![
                action("approve", "Approve", UiStyle::Primary),
                action("deny", "Deny", UiStyle::Destructive),
            ],
        };
        assert_eq!(
            format_composed_ui(&approval),
            "Approval needed\nRun the deploy\n- Needs: Friend trust or higher\n1. Approve\n2. Deny"
        );
        let mut digest = which();
        digest.actions[0].approval_digest = Some("dg1".into());
        let mut two_lines = which();
        two_lines.body = "It is your product.\n3 Delete \u{2014} It deletes the repo.".into();
        let mut no_code = which();
        no_code.title = "Slugger asks: Which name ships?".into();
        for ui in [digest, two_lines, no_code] {
            assert!(
                !format_composed_ui(&ui).contains("Options (from Ouro):"),
                "{ui:?}"
            );
        }
    }
}
