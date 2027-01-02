//! Outbound handler: maps Sense Protocol frames onto BlueBubbles REST calls using
//! iMessage rich text, URL-safe chunking, reply targeting, typing keepalives,
//! tapback reactions, and attachment delivery. The sense does not advertise streaming edits;
//! if a host streams anyway, edits are throttled, a failed edit is retried a bounded number of
//! times with backoff, and then the stream is dropped rather than retried forever.
//!
//! The typing indicator never outlives the work it shows. A send ends it whether the send lands
//! or fails, and so does the host's stop at the end of a turn, reply or not. A clear BlueBubbles
//! fails is retried by the upkeep loop with backoff, and a keepalive refresh that crosses a stop
//! in flight is cleared again once it lands.

use crate::api::{
    BlueBubblesApi, ReplyTarget, SendTo, canonical_to_tapback, goes_separately,
    target_not_looked_up,
};
use crate::delivery::{Book, Delivery, Part, hash, storage, uncertain};
use crate::find_my;
use crate::format::{Bubble, render_imessage};
use ouro_chat_sense::stream::{StreamSession, StreamThrottle};
use ouro_chat_sense::typing::TypingKeepalive;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, AttachmentRef, DeliveryReceipt, OutboundKind,
    OutboundParams, ReactionParams, RpcError, SenseHandler, TypingParams, TypingState, code,
    now_ms,
};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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
    /// How long a send waits for Messages to say it was delivered or failed.
    pub verdict_wait: Duration,
}

impl Default for OutboundConfig {
    fn default() -> Self {
        Self {
            max_chars: 2_000,
            throttle: StreamThrottle::default(),
            typing_refresh_ms: 4_000,
            typing_max_ms: 120_000,
            // 3 s: harness-small-fixes lane 2026-12-23, from the 16 receipts read that day: 15
            // came within 0.5 s and one took 2.2 s. How long a failure takes wasn't measured. A
            // chat that gives no receipts waits this long on every send, so raise it with care.
            verdict_wait: Duration::from_secs(3),
        }
    }
}

/// How often a text just sent is looked up while its verdict is awaited. A quarter of a second:
/// harness-small-fixes lane 2026-12-23, as most receipts read that day came in 0.1 to 0.5 s.
const VERDICT_LOOK_EVERY: Duration = Duration::from_millis(250);

/// A send stops waiting for its verdict this long after it began. 10 s: harness-small-fixes lane
/// 2026-12-23, well inside the host's 15 s limit on a send, past which it calls it failed.
pub(crate) const VERDICT_BY: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq)]
enum SendMode {
    New,
    Recover,
    Check,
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
    requested_reply: Option<String>,
    reply_to: Option<ReplyTarget>,
    message_guid: String,
    session: StreamSession,
    on_screen: String,
    latest: String,
    /// The parts sent after the first.
    extra: Vec<String>,
    files: Vec<String>,
    /// A confirmed final or an unconfirmed post that must not be repeated.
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
    delivery_dir: Option<PathBuf>,
    deliveries: Mutex<Option<Arc<Book>>>,
    receipts: Mutex<BoundedMap<Result<DeliveryReceipt, RpcError>>>,
    streams: Mutex<HashMap<String, Arc<Mutex<Stream>>>>,
    typing: Mutex<TypingBook>,
    /// The address BlueBubbles must post to (with its secret), once the webhook server listens.
    webhook_url: std::sync::OnceLock<String>,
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
            delivery_dir: None,
            deliveries: Mutex::new(None),
            receipts: Mutex::new(BoundedMap::new(4096)),
            streams: Mutex::new(HashMap::new()),
            typing: Mutex::new(TypingBook::default()),
            webhook_url: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn with_delivery_dir(mut self, dir: PathBuf) -> Self {
        self.delivery_dir = Some(dir);
        self
    }

    /// Opens the delivery log before anyone waits on a text: creating it is most of a first
    /// send's disk waits (#3691). A failure is logged here, and the first send tries again.
    pub(crate) fn open_delivery_book(&self) {
        match Book::open(self.delivery_dir.as_deref()) {
            Ok(book) => *lock(&self.deliveries) = Some(Arc::new(book)),
            Err(why) => self.emit(
                "delivery_log_not_open",
                Level::Warn,
                &format!(
                    "The log of sent texts couldn't be opened at startup: {why}. \
                     The next text tries again, and isn't sent unless the log opens"
                ),
            ),
        }
    }

    fn delivery_book(&self) -> Result<Arc<Book>, RpcError> {
        let mut book = lock(&self.deliveries);
        if let Some(open) = &*book {
            return Ok(Arc::clone(open));
        }
        let opened = Book::open(self.delivery_dir.as_deref()).map_err(storage)?;
        Ok(Arc::clone(book.insert(Arc::new(opened))))
    }

    /// Where this sense listens for BlueBubbles' events, secret included; set once at start.
    pub fn set_webhook_url(&self, url: String) {
        let _ = self.webhook_url.set(url);
    }

    /// Whether BlueBubbles posts to this sense's webhook (`None` before it listens).
    fn webhook_registered(&self) -> Result<Option<bool>, RpcError> {
        let Some(url) = self.webhook_url.get() else {
            return Ok(None);
        };
        Ok(Some(self.api.webhooks()?.iter().any(|u| u == url)))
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
    /// active chat (used on disconnect and shutdown).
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

    fn render(&self, text: &str) -> Vec<Bubble> {
        render_imessage(text, self.cfg.max_chars)
    }

    fn emit(&self, name: &str, level: Level, detail: &str) {
        self.telemetry.emit(
            TelemetryEvent::new("sense_imessage", name, level, now_ms()).attr("detail", detail),
        );
    }

    fn record_receipt(&self, key: &str, guid: &str) -> DeliveryReceipt {
        self.record_receipts(key, guid, &[])
    }

    /// The receipt of a message that also went out as `all`, which may hold `guid` too.
    fn record_receipts(&self, key: &str, guid: &str, all: &[String]) -> DeliveryReceipt {
        let r = DeliveryReceipt {
            external_message_id: guid.into(),
            delivered_at: now_ms(),
            other_message_ids: all.iter().filter(|id| *id != guid).cloned().collect(),
        };
        lock(&self.receipts).insert(key, Ok(r.clone()));
        r
    }

    /// Check every file before the first upload. Keep the hashes, not a second copy of
    /// every file in memory, and check the actual upload bytes against them.
    fn files(&self, p: &OutboundParams) -> Result<(Vec<Part>, Vec<String>), RpcError> {
        let mut files = Vec::new();
        let mut undelivered = Vec::new();
        for (index, att) in p.attachments.iter().enumerate() {
            let name = attachment_label(att, index);
            if attachment_path(att).is_none() {
                undelivered.push(name);
                continue;
            }
            let data = staged_bytes(att).ok_or_else(|| {
                self.emit("attachment_unreadable", Level::Warn, &name);
                let mut error = RpcError::new(
                    code::TERMINAL,
                    format!("attachment `{name}` can't be read where it was staged"),
                );
                error.data = Some(json!({"nothing_sent": true}));
                error
            })?;
            files.push(Part::File {
                index,
                name,
                bytes: data.len() as u64,
                digest: hash(&data),
            });
        }
        Ok((files, undelivered))
    }

    fn post_parts(
        &self,
        p: &OutboundParams,
        delivery: &mut Delivery<'_>,
        parts: &[Part],
        started: Instant,
        mode: SendMode,
    ) -> Result<Vec<String>, RpcError> {
        delivery.prepare(parts)?;
        let to = SendTo::new(
            &p.conversation_id,
            delivery.reply_to.as_ref(),
            started,
            p.attachments.len(),
        );
        let mut guids = Vec::new();
        for (slot, part) in parts.iter().enumerate() {
            let post = |temp: &str| match part {
                Part::Text { bubble, .. } => self.api.send_resolved_text(to, bubble, temp),
                Part::File {
                    index,
                    name,
                    digest,
                    ..
                } => {
                    let att = &p.attachments[*index];
                    let bytes = unchanged_bytes(att, digest)?;
                    self.api
                        .upload(to, &bytes, name, &att.mime, temp)
                        .map_err(|mut e| {
                            let status = if e.data.as_ref().is_some_and(|d| d["not_sent"] == true) {
                                "not sent"
                            } else {
                                "not confirmed"
                            };
                            e.message = format!(
                                "attachment `{name}` ({} of {}) {status}: {}",
                                index + 1,
                                p.attachments.len(),
                                e.message
                            );
                            self.emit("attachment_send_failed", Level::Warn, &e.message);
                            e
                        })
                }
                Part::Together { files, bubble } => {
                    let mut staged = Vec::new();
                    for file in files {
                        if let Part::File {
                            index,
                            name,
                            digest,
                            ..
                        } = file
                        {
                            let att = &p.attachments[*index];
                            let bytes = unchanged_bytes(att, digest)?;
                            let path = self.api.stage(to, &bytes, name, &att.mime)?;
                            staged.push((path, name.as_str()));
                        }
                    }
                    self.api
                        .send_together(to, &staged, &bubble.text, temp, || part.content())
                }
            };
            let guid = delivery
                .deliver(
                    slot,
                    part,
                    started + VERDICT_BY,
                    (mode != SendMode::Check).then_some(post),
                )
                .map_err(|mut error| {
                    let refused = error.data.as_ref().is_some_and(|d| d["not_sent"] == true);
                    let (went, unsure) = delivery
                        .progress()
                        .unwrap_or_else(|_| ((0..slot).collect(), true));
                    if goes_separately(&error) {
                        if went.is_empty() && !unsure {
                            return error;
                        }
                        // Later text already went, so starting over would send it twice.
                        error.data = Some(json!({"not_sent": true}));
                    }
                    if !went.is_empty() {
                        let accepted = went
                            .iter()
                            .filter_map(|&slot| parts.get(slot))
                            .map(Part::label)
                            .collect::<Vec<_>>()
                            .join(", ");
                        let status = if refused { "Not sent" } else { "Unconfirmed" };
                        error.message = format!(
                            "Accepted: {accepted}. {status}: {}. {}",
                            part.label(),
                            error.message
                        );
                        // A refusal here applies to this part, not the whole message.
                        error.data = Some(json!({"partial": true}));
                    } else if refused && !unsure {
                        // Without `not_sent`: a host reads the two together as an older sense's
                        // answer, which spoke for the first part alone.
                        error.data = Some(json!({"nothing_sent": true}));
                    }
                    error
                })?;
            guids.push(guid);
        }
        Ok(guids)
    }

    fn send_message(
        &self,
        p: &OutboundParams,
        mode: SendMode,
    ) -> Result<DeliveryReceipt, RpcError> {
        let started = Instant::now();
        let book = self.delivery_book()?;
        let mut delivery = book.lookup(&self.api, p, mode != SendMode::New)?;
        if let Some(receipt) = delivery.receipt {
            return Ok(receipt);
        }
        if mode == SendMode::Check && delivery.not_started {
            return Err(target_not_looked_up("it did not answer in time"));
        }
        if p.waits_for_resume() && self.paused.load(Ordering::SeqCst) {
            return Err(RpcError::paused("sense is paused"));
        }
        let mut text = p.text.clone();
        if let Some(ui) = &p.composed_ui {
            text = format_composed_ui(ui);
        }
        let (mut parts, undelivered) = self.files(p).map_err(|mut e| {
            if mode != SendMode::New {
                uncertain("an interrupted upload can no longer be checked")
            } else {
                e.message += "; nothing was sent";
                e
            }
        })?;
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
        let mut primary = 0;
        if !text.trim().is_empty() {
            let bubbles = self.render(&text);
            if bubbles.iter().any(|b| !b.text.trim().is_empty()) {
                primary = parts.len();
                parts.extend(
                    bubbles
                        .into_iter()
                        .enumerate()
                        .map(|(index, bubble)| Part::Text { index, bubble }),
                );
            }
        }
        if parts.is_empty() {
            return Err(RpcError::new(code::TERMINAL, "message has no text"));
        }
        if let Some(one) = Part::together(&parts) {
            // A send that already set out keeps the form it set out in.
            let use_it = match delivery.planned_as(&one)? {
                Some(planned) => planned,
                None => {
                    // Two lookups' time in all, with the reply's, so most of the send's time is
                    // left to post. After that it goes apart, which needs no lookup.
                    let each = self.api.lookup_budget();
                    let left = || {
                        let left = (each * 2).saturating_sub(started.elapsed()).min(each);
                        (!left.is_zero()).then_some(left)
                    };
                    left().is_some_and(|t| self.api.is_imessage(&p.conversation_id, Some(t)))
                        && left().is_some_and(|t| self.api.sends_together(Some(t)))
                }
            };
            if use_it {
                match self.post_parts(p, &mut delivery, &one, started, mode) {
                    Err(e) if goes_separately(&e) => {
                        self.emit("files_sent_separately", Level::Warn, &e.message);
                        delivery.replan()?;
                    }
                    Err(e) => return Err(e),
                    Ok(guids) => return self.finish_send(p, &delivery, &one, guids, 0, started),
                }
            }
        }
        let guids = self.post_parts(p, &mut delivery, &parts, started, mode)?;
        self.finish_send(p, &delivery, &parts, guids, primary, started)
    }

    fn finish_send(
        &self,
        p: &OutboundParams,
        delivery: &Delivery<'_>,
        parts: &[Part],
        mut guids: Vec<String>,
        primary: usize,
        started: Instant,
    ) -> Result<DeliveryReceipt, RpcError> {
        self.check_none_failed(p, delivery, parts, &guids, started)?;
        delivery.finish(DeliveryReceipt {
            external_message_id: guids.remove(primary),
            delivered_at: now_ms(),
            other_message_ids: guids,
        })
    }

    /// BlueBubbles accepts a text before Messages has sent it, and seldom posts that one failed,
    /// so each is looked up until Messages delivers or fails it. Those it fails are forgotten, so
    /// a retry sends them again and not the rest, and the agent hears what didn't go out.
    /// Notes when one may not have arrived: on a very busy Mac a text can wait there for minutes.
    fn check_none_failed(
        &self,
        p: &OutboundParams,
        delivery: &Delivery<'_>,
        parts: &[Part],
        guids: &[String],
        started: Instant,
    ) -> Result<(), RpcError> {
        // Messages gives no receipts in a group, so there none is missing.
        let direct = p.conversation_id.contains(";-;");
        let wait = VERDICT_BY
            .saturating_sub(started.elapsed())
            .min(self.cfg.verdict_wait);
        let until = Instant::now() + wait;
        let imessage = self.api.known_imessage(&p.conversation_id, Some(wait));
        if wait.is_zero() || imessage != Some(true) {
            delivery.in_doubt.set(direct && imessage != Some(false));
            return Ok(());
        }
        let mut waiting: Vec<usize> = (0..parts.len()).collect();
        let sent = waiting.len();
        let (mut failed, mut delivered, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
        let mut why = None;
        loop {
            let mut again = Vec::new();
            for slot in waiting {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    unknown.push(parts[slot].label());
                    continue;
                }
                match self.api.look_up_verdict(&guids[slot], Some(left)) {
                    Ok(None) => again.push(slot),
                    Ok(Some(Err(error))) => {
                        delivery.failed(slot)?;
                        failed.push(parts[slot].label());
                        why.get_or_insert(error);
                    }
                    Ok(Some(Ok(_))) => delivered.push(parts[slot].label()),
                    // BlueBubbles can't say, and asking again now won't help.
                    Err(_) => unknown.push(parts[slot].label()),
                }
            }
            waiting = again;
            if waiting.is_empty() || Instant::now() >= until {
                break;
            }
            std::thread::sleep(
                VERDICT_LOOK_EVERY.min(until.saturating_duration_since(Instant::now())),
            );
        }
        let Some(mut why) = why else {
            delivery.in_doubt.set(direct && delivered.len() < sent);
            return Ok(());
        };
        if sent > 1 {
            unknown.extend(waiting.into_iter().map(|slot| parts[slot].label()));
            why = format!("{why}. Not sent: {}", failed.join(", "));
            for (said, names) in [("Delivered", delivered), ("Not known yet", unknown)] {
                if !names.is_empty() {
                    why += &format!(". {said}: {}", names.join(", "));
                }
            }
        }
        self.emit("message_undelivered", Level::Warn, &why);
        let mut error = RpcError::new(code::RETRYABLE, why);
        error.data = Some(if failed.len() == sent {
            json!({"nothing_sent": true})
        } else {
            json!({"partial": true})
        });
        Err(error)
    }

    fn stream_start(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let started = Instant::now();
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
            .filter(|b| !b.text.trim().is_empty())
            .unwrap_or_else(|| Bubble {
                text: "\u{2026}".into(),
                formatting: vec![],
            });
        let reply_to = self
            .api
            .reply_target(&p.conversation_id, p.in_reply_to.as_deref())?;
        let temp_guid = format!("ouro:stream:{sid}");
        let to = SendTo::new(&p.conversation_id, reply_to.as_ref(), started, 0);
        let guid = self.api.send_resolved_text(to, &first, &temp_guid)?;
        let stream = Stream {
            chat_guid: p.conversation_id.clone(),
            requested_reply: p.in_reply_to.clone(),
            reply_to,
            message_guid: guid.clone(),
            session,
            on_screen: first.text,
            latest: p.text.clone(),
            extra: vec![],
            files: vec![],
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
            let first = self.render(&text).swap_remove(0).text;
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
        let started = Instant::now();
        let Some(sid) = p.stream_id.as_deref() else {
            return self.send_message(p, SendMode::New);
        };
        let Some(stream) = lock(&self.streams).get(sid).cloned() else {
            // Never opened here, or dropped after its edits kept failing: send it whole.
            return self.send_message(p, SendMode::New);
        };
        let mut s = lock(&stream);
        if s.settled {
            return Err(uncertain("the stream has already ended"));
        }
        if p.conversation_id != s.chat_guid
            || (p.in_reply_to.is_some()
                && p.in_reply_to != s.requested_reply
                && p.in_reply_to.as_deref() != s.reply_to.as_ref().map(ReplyTarget::guid))
        {
            return Err(uncertain("the stream's chat or reply target changed"));
        }
        // The stream's opening message is in the chat already, whatever becomes of its files.
        let opened = |mut e: RpcError| {
            if e.data.as_ref().is_some_and(|d| d["nothing_sent"] == true) {
                e.message += "; the message it goes with was already sent";
                e.data = Some(json!({"partial": true}));
            }
            e
        };
        let (parts, undelivered) = self.files(p).map_err(opened)?;
        let files = if parts.is_empty() {
            Vec::new()
        } else {
            let book = self.delivery_book()?;
            let mut delivery = book.lookup(&self.api, p, false)?;
            delivery.reply_to = s.reply_to.clone();
            self.post_parts(p, &mut delivery, &parts, started, SendMode::New)
                .map_err(opened)?
        };
        s.files = files;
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
        if let Err(e) = self.reconcile(&mut s, started) {
            if s.settled {
                return Err(e);
            }
            // The upkeep loop retries with backoff until the attempts run out.
            let exhausted = self.flush_failed(&mut s, now, &e);
            drop(s);
            if exhausted {
                self.forget_stream(sid, &stream);
            }
            return Err(e);
        }
        s.settled = true;
        let receipt = self.stream_receipt(&p.idempotency_key, &s);
        drop(s);
        self.forget_stream(sid, &stream);
        Ok(receipt)
    }

    fn stream_receipt(&self, key: &str, s: &Stream) -> DeliveryReceipt {
        self.record_receipts(key, &s.message_guid, &[&s.files[..], &s.extra[..]].concat())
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

    fn reconcile(&self, s: &mut Stream, started: Instant) -> Result<(), RpcError> {
        let parts = self.render(&s.latest);
        let Some(first) = parts.first().map(|b| &b.text) else {
            return Ok(());
        };
        if !first.trim().is_empty() && *first != s.on_screen {
            self.api.edit_message(&s.message_guid, first)?;
            s.on_screen = first.clone();
        }
        let to = SendTo::new(&s.chat_guid, s.reply_to.as_ref(), started, s.files.len());
        while s.extra.len() + 1 < parts.len() {
            let idx = s.extra.len() + 1;
            let temp = format!("ouro:overflow:{}:{idx}", s.message_guid);
            let guid = self
                .api
                .send_resolved_text(to, &parts[idx], &temp)
                .map_err(|mut e| {
                    // An edit can be repeated. An overflow bubble is a new message.
                    if !e.data.as_ref().is_some_and(|d| d["not_sent"] == true) {
                        e.code = code::UNCONFIRMED;
                        s.settled = true;
                        if let Some(key) = &s.final_key {
                            lock(&self.receipts).insert(key, Err(e.clone()));
                        }
                    }
                    e
                })?;
            s.extra.push(guid);
        }
        Ok(())
    }

    pub fn tick(&self, now: u64) {
        for guid in self.api.send_health().due_a_look(now) {
            let _ = self.api.look_up_verdict(&guid, None);
        }
        for send in self.api.send_health().unanswered_due_a_look(now) {
            self.api.look_for_unanswered(&send);
            self.api.send_health().looked_for(&send, now);
        }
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
                match self.reconcile(&mut s, Instant::now()) {
                    Ok(()) => {
                        s.settled = true;
                        if let Some(key) = s.final_key.clone() {
                            self.stream_receipt(&key, &s);
                        }
                    }
                    Err(e) if s.settled => self.emit("stream_abandoned", Level::Warn, &e.message),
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
            if !s.settled && self.reconcile(&mut s, Instant::now()).is_ok() {
                s.settled = true;
            }
        }
    }
}

impl SenseHandler for IMessageHandler {
    fn cannot(&self) -> Vec<String> {
        let locate = ActionName::PersonLocate.as_str().to_string();
        Vec::from_iter(find_my::allowed().is_err().then_some(locate))
    }

    fn addresses(&self) -> Vec<String> {
        self.api.own_handles()
    }

    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if p.kind != OutboundKind::Message
            && let Some(r) = lock(&self.receipts).get(&p.idempotency_key).cloned()
        {
            return r;
        }
        if p.kind == OutboundKind::StreamStart
            && p.waits_for_resume()
            && self.paused.load(Ordering::SeqCst)
        {
            return Err(RpcError::paused("sense is paused"));
        }
        // A send ends the chat's typing indicator whether it lands or fails. The keepalive
        // stops first, so no refresh goes out while the send is in flight.
        let was_typing = self.take_typing(&p.conversation_id);
        let result = match p.kind {
            OutboundKind::Message => self.send_message(&p, SendMode::New),
            OutboundKind::StreamStart => self.stream_start(&p),
            OutboundKind::StreamUpdate => self.stream_update(&p),
            OutboundKind::StreamFinal => self.stream_final(&p),
        };
        if was_typing {
            self.clear_typing(&p.conversation_id, now_ms());
        }
        result
    }

    fn recover_outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if p.kind != OutboundKind::Message {
            return Err(uncertain("cannot recover an interrupted stream"));
        }
        self.stop_typing(&p.conversation_id);
        self.send_message(&p, SendMode::Recover)
    }

    fn outbound_receipt(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if p.kind != OutboundKind::Message {
            return Err(uncertain("cannot check an interrupted stream"));
        }
        self.send_message(&p, SendMode::Check)
    }

    fn typing(&self, p: TypingParams) {
        match p.state {
            TypingState::Start => {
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
            return r;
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
                        RpcError::new(
                            code::INVALID_PARAMS,
                            "Nothing was sent. Set target_external_id to the full message ID from this chat.",
                        ),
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
            ActionName::PlacePeople => {
                let chat = req.args["conversation_id"].as_str().unwrap_or_default();
                // Never the list kept for labels, which may be from before somebody joined.
                match self.api.fetch_chat_info(chat) {
                    Ok(_) if self.api.signed_out_user().is_some() => ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::TERMINAL, "Messages is signed out, so its list is old"),
                    ),
                    Ok(info) if info.names_everyone => {
                        let own = self.api.own_handles();
                        let others = info.participants.iter().filter(|p| !own.contains(p));
                        let people: Vec<_> = others.map(|p| json!({"account": p})).collect();
                        ActionResult::ok(&req.request_id, json!({"people": people}))
                    }
                    Ok(_) => ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::TERMINAL, "BlueBubbles didn't list everyone"),
                    ),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            ActionName::PersonLocate => {
                let handles: Vec<String> =
                    serde_json::from_value(req.args["handles"].clone()).unwrap_or_default();
                let name = req.args["name"].as_str().unwrap_or_default();
                let found = match handles[..] {
                    [] => Err("missing handles".to_string()),
                    _ => {
                        let app = find_my::this_macs();
                        let app = app.as_ref().map(AsRef::as_ref).map_err(Clone::clone);
                        find_my::locate(&self.api, app, &handles, name)
                    }
                };
                match found {
                    Ok(place) => ActionResult::ok(&req.request_id, place),
                    Err(why) => {
                        ActionResult::error(&req.request_id, RpcError::new(code::TERMINAL, why))
                    }
                }
            }
            // Messages can't say who belongs, only who brought somebody into a group.
            ActionName::PersonVouch => {
                let (chat, who) = (&req.args["conversation_id"], &req.args["sender"]);
                let (Some(chat), Some(who)) = (chat.as_str(), who.as_str()) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::INVALID_PARAMS, "missing conversation_id or sender"),
                    );
                };
                match self.api.added_by(chat, who) {
                    Ok(by) => {
                        ActionResult::ok(&req.request_id, json!({"known": false, "added_by": by}))
                    }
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
    }

    /// BlueBubbles answers, iMessage is signed in, and events are posted to this sense.
    fn probe(&self) -> Result<String, RpcError> {
        if let Some(user) = self.api.signed_out_user() {
            return Err(RpcError::new(
                code::TERMINAL,
                format!(
                    "iMessage is signed out on {user}, so nothing goes out or comes in. Fix: sign in to Messages there with this agent's Apple account"
                ),
            ));
        }
        let registered = self.webhook_registered().map_err(|e| {
            RpcError::new(
                e.code,
                format!(
                    "{}, so nothing goes out or comes in. Fix: open BlueBubbles on this agent's Mac, and if its password changed, run `ouro connect imessage`",
                    e.message
                ),
            )
        })?;
        match registered {
            Some(false) => Err(RpcError::new(
                code::TERMINAL,
                "BlueBubbles answers but doesn't post to this sense's webhook, so no message arrives; `ouro-v2 doctor --fix` registers it again",
            )),
            Some(true) => Ok("BlueBubbles answers and posts to this sense's webhook".into()),
            None => Err(RpcError::new(
                code::RETRYABLE,
                "the iMessage sense is still starting and isn't listening for messages yet. Fix: ask again in a moment",
            )),
        }
    }

    fn answered(&self, conversation_id: &str, after_ms: u64) -> Result<bool, RpcError> {
        Ok(!self.said_after(conversation_id, after_ms)?.is_empty())
    }

    fn said_after(&self, conversation_id: &str, after_ms: u64) -> Result<Vec<String>, RpcError> {
        self.api.sent_after(conversation_id, after_ms)
    }

    /// Registers this sense's webhook with BlueBubbles again when it is missing, as it went
    /// missing when BlueBubbles kept posting to an old address.
    fn repair(&self) -> Result<Option<String>, RpcError> {
        // It isn't listening yet, or its webhook is in place.
        if self.webhook_registered()? != Some(false) {
            return Ok(None);
        }
        let url = self.webhook_url.get().cloned().unwrap_or_default();
        self.api.register_webhook(&url)?;
        Ok(Some(
            "BlueBubbles webhook was missing; registered it again".into(),
        ))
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

fn staged_bytes(att: &AttachmentRef) -> Option<Vec<u8>> {
    let path = attachment_path(att)?;
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    std::fs::read(path).ok()
}

fn unchanged_bytes(att: &AttachmentRef, digest: &str) -> Result<Vec<u8>, RpcError> {
    staged_bytes(att)
        .filter(|data| hash(data) == digest)
        .ok_or_else(|| uncertain("the staged file changed"))
}

/// A card as iMessage shows it, in text: its title, body, facts and numbered actions.
fn format_composed_ui(ui: &ouro_sense_sdk::ComposedUi) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::BlueBubblesConfig;
    use ouro_sense_sdk::DELIVERY_UNCONFIRMED;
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
                if req.url().starts_with("/api/v1/message/query") {
                    let reply = json!({"status":200, "metadata":{
                        "offset":0, "limit":sent["limit"], "total":1, "count":1
                    }, "data":[{"originalROWID":1,"guid":"msg-7","chats":[{"guid":CHAT}]}]});
                    let _ = req.respond(tiny_http::Response::from_string(reply.to_string()));
                    continue;
                }
                if req.url().starts_with("/api/v1/message/text") {
                    let text = sent["message"].as_str().unwrap_or_default().to_string();
                    let inline = sent["selectedMessageGuid"].as_str().map(str::to_string);
                    lock(&log).push((text, inline));
                } else if req.url().starts_with("/api/v1/message/attachment") {
                    let inline = body.split("name=\"selectedMessageGuid\"\r\n\r\n").nth(1);
                    let inline = inline.and_then(|s| s.lines().next()).map(str::to_string);
                    lock(&log).push(("[file]".into(), inline));
                }
                let reply = json!({"status": 200, "data": {"guid": format!("bb-msg-{}", lock(&log).len())}}).to_string();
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

    #[test]
    fn the_sense_says_where_its_account_is_reached() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        std::thread::spawn(move || {
            let account = json!({"apple_id": "Ada@Example.com", "active_alias": "+15550100000"});
            let reply = json!({"status": 200, "data": account}).to_string();
            for req in server.incoming_requests() {
                let _ = req.respond(tiny_http::Response::from_string(&reply));
            }
        });
        let addresses = SenseHandler::addresses(&handler(&url));
        assert_eq!(addresses, ["ada@example.com", "+15550100000"]);
    }

    #[test]
    fn the_chat_says_what_was_sent_from_any_machine_since() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        std::thread::spawn(move || {
            let row = |mine: bool, at: u64, text: serde_json::Value| json!({"isFromMe": mine, "dateCreated": at, "text": text});
            let mut tapback = row(true, 60, json!("Loved “thanks”"));
            tapback["associatedMessageGuid"] = json!("p:0/their-1");
            let mut failed = row(true, 45, json!("this never left"));
            failed["error"] = json!(22);
            // Newest first, as BlueBubbles sorts them.
            let rows = [
                tapback,
                row(true, 50, json!("\u{fffc}")),
                failed,
                row(true, 40, json!("the van is at four")),
                row(false, 30, json!("when?")),
                row(true, 20, json!("good morning")),
            ];
            let reply = json!({"status": 200, "data": rows}).to_string();
            for req in server.incoming_requests() {
                let _ = req.respond(tiny_http::Response::from_string(&reply));
            }
        });
        let said = |after| SenseHandler::said_after(&handler(&url), CHAT, after).unwrap();
        assert_eq!(
            said(20),
            [
                "the van is at four",
                "(a picture, a file or words that can't be read)"
            ]
        );
        assert!(said(50).is_empty());
    }

    #[test]
    fn a_busy_chat_still_says_what_was_sent_first_or_that_it_cant() {
        // How many rows came after it, the offset whose page can't be read, and whether it's seen.
        for (after_it, broken, seen) in [
            (450, usize::MAX, true),
            (5_000, usize::MAX, false),
            (450, 0, false),
            (450, 200, false),
        ] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.server_addr().to_ip().unwrap());
            std::thread::spawn(move || {
                let row = |n: usize| {
                    json!({"guid": format!("m{n}"), "isFromMe": n == 0, "dateCreated": 100 + n,
                           "text": if n == 0 { "the van is at four" } else { "ok" }})
                };
                for req in server.incoming_requests() {
                    let ask = |name: &str| -> usize {
                        let query = req.url().split(['?', '&']);
                        let value = query.filter_map(|q| q.split_once('='));
                        let mut value = value.filter(|(key, _)| *key == name);
                        value.next().map_or(0, |(_, v)| v.parse().unwrap())
                    };
                    let rows = (0..=after_it).rev().skip(ask("offset")).take(ask("limit"));
                    let rows: Vec<_> = rows.map(row).collect();
                    let reply = match ask("offset") == broken {
                        true => String::new(),
                        false => json!({"status": 200, "data": rows}).to_string(),
                    };
                    let _ = req.respond(tiny_http::Response::from_string(reply));
                }
            });
            let said = SenseHandler::said_after(&handler(&url), CHAT, 50);
            match seen {
                true => assert_eq!(said.unwrap(), ["the van is at four"]),
                false => assert!(said.is_err(), "{said:?}"),
            }
        }
    }

    fn message(key: &str, text: &str, ui: Option<ComposedUi>) -> OutboundParams {
        OutboundParams {
            asked_by: None,
            in_reply_to: None,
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

    /// The webhook BlueBubbles had lost after the v1-to-v2 cutover: the probe says no message
    /// arrives, the repair registers it once, and a repair with nothing to do says nothing.
    #[test]
    fn a_missing_webhook_fails_the_probe_and_the_repair_registers_it_once() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let hooks = Arc::new(Mutex::new(vec![
            "http://127.0.0.1:1/bluebubbles-webhook".to_string(),
        ]));
        let book = Arc::clone(&hooks);
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                if *req.method() == tiny_http::Method::Post {
                    let hook: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    assert_eq!(hook["events"], json!(["*"]));
                    lock(&book).push(hook["url"].as_str().unwrap_or_default().into());
                }
                let data: Vec<_> = lock(&book).iter().map(|u| json!({"url": u})).collect();
                let reply = json!({"status": 200, "data": data}).to_string();
                let _ = req.respond(tiny_http::Response::from_string(reply));
            }
        });
        let h = handler(&url);
        assert_eq!(h.repair().unwrap(), None, "not listening yet");
        let ours = "http://127.0.0.1:18790/webhook?secret=s3";
        h.set_webhook_url(ours.into());
        assert!(
            h.probe()
                .unwrap_err()
                .message
                .contains("no message arrives")
        );
        assert_eq!(
            h.repair().unwrap().as_deref(),
            Some("BlueBubbles webhook was missing; registered it again")
        );
        assert_eq!(
            h.probe().unwrap(),
            "BlueBubbles answers and posts to this sense's webhook"
        );
        assert_eq!(h.repair().unwrap(), None, "already registered");
        assert_eq!(lock(&hooks).iter().filter(|u| *u == ours).count(), 1);

        let closed = handler("http://127.0.0.1:1");
        closed.set_webhook_url(ours.into());
        let why = closed.probe().unwrap_err().message;
        assert!(why.contains("Fix: open BlueBubbles"), "{why}");
    }

    /// A sense connects before it listens, and new-Mac setup asks as soon as it connects.
    #[test]
    fn a_connected_sense_that_is_not_listening_yet_does_not_pass_the_probe() {
        use ouro_sense_sdk::protocol::{Limits, method};
        use ouro_sense_sdk::{ClientConfig, SenseClient, SenseHandler, testing::MockHost};

        const WAIT: Duration = Duration::from_secs(60);
        let ours = "http://127.0.0.1:18790/webhook";
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let reply = json!({"status": 200, "data": [{ "url": ours }]}).to_string();
                let _ = req.respond(tiny_http::Response::from_string(reply));
            }
        });
        let h = Arc::new(handler(&url));
        let (host, connector) = MockHost::new("tok", Limits::default(), true);
        let client = SenseClient::start(
            ClientConfig::new(crate::SENSE_ID, "tok", crate::capabilities()),
            Arc::new(connector),
            Arc::clone(&h) as Arc<dyn SenseHandler>,
            Arc::new(NullSink),
        );
        assert!(client.wait_connected(WAIT));
        let ask = |id: u64| {
            let mut params = json!({});
            host.stamp(&mut params, &host.meta());
            assert!(host.push_raw(method::PROBE, params, Some(id)));
            host.recv_response(id, WAIT).expect("an answer")
        };
        let early = ask(1).unwrap_err();
        assert_eq!(early.code, code::RETRYABLE);
        assert!(
            early
                .message
                .ends_with("isn't listening for messages yet. Fix: ask again in a moment"),
            "{}",
            early.message
        );
        h.set_webhook_url(ours.into());
        assert_eq!(
            ask(2).unwrap()["says"],
            "BlueBubbles answers and posts to this sense's webhook"
        );
    }

    #[test]
    fn a_probe_names_the_user_whose_imessage_is_signed_out() {
        // What BlueBubbles 1.9.9 answered on macOS 27.3.1 before and after a sign-in.
        let out = json!({"apple_id": null, "active_alias": null, "login_status_message": null});
        let signed_in = json!({"apple_id": "bot@example.com", "active_alias": "bot@example.com"});
        let ours = "http://127.0.0.1:18790/webhook";
        let probe = |account: serde_json::Value, info: serde_json::Value| {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.server_addr().to_ip().unwrap());
            std::thread::spawn(move || {
                for req in server.incoming_requests() {
                    let data = match req.url().split('?').next().unwrap_or_default() {
                        "/api/v1/icloud/account" => account.clone(),
                        "/api/v1/server/info" => info.clone(),
                        _ => json!([{ "url": ours }]),
                    };
                    let reply = json!({"status": 200, "data": data}).to_string();
                    let _ = req.respond(tiny_http::Response::from_string(reply));
                }
            });
            let h = handler(&url);
            h.set_webhook_url(ours.into());
            h.probe().map_err(|e| e.message)
        };
        let named = probe(out.clone(), json!({"computer_id": "bot@mac"})).unwrap_err();
        assert!(
            named.starts_with("iMessage is signed out on bot, so nothing goes out or comes in"),
            "{named}"
        );
        let unnamed = probe(out, json!({})).unwrap_err();
        assert!(unnamed.contains("on the Messages user,"), "{unnamed}");
        assert!(probe(signed_in, json!({})).is_ok());
        // Without its Private API, BlueBubbles can't tell.
        assert!(probe(json!({}), json!({})).is_ok());
    }

    /// On a very busy Mac a text can sit there for minutes after BlueBubbles took it.
    #[test]
    fn a_text_messages_has_not_delivered_is_not_said_to_have_arrived() {
        // Every message, delivered at `at`. It can't say who is in a chat.
        let bluebubbles = |at: serde_json::Value| {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.server_addr().to_ip().unwrap());
            std::thread::spawn(move || {
                for req in server.incoming_requests() {
                    let known = req.url().starts_with("/api/v1/message");
                    let status = if known { 200 } else { 500 };
                    let data = json!({"guid": "m1", "error": 0, "dateDelivered": at});
                    let reply = json!({"status": status, "data": data}).to_string();
                    let reply = tiny_http::Response::from_string(reply);
                    let _ = req.respond(reply.with_status_code(status));
                }
            });
            url
        };
        let send_waiting = |at: serde_json::Value, chat: &str, wait: u64| {
            let dir = tempfile::tempdir().unwrap();
            let mut h = handler(&bluebubbles(at)).with_delivery_dir(dir.path().to_path_buf());
            h.cfg.verdict_wait = Duration::from_millis(wait);
            let mut p = message("k", "See you soon.", None);
            p.conversation_id = chat.into();
            let receipt = h.outbound(p.clone()).unwrap();
            assert_eq!(
                h.recover_outbound(p).unwrap(),
                receipt,
                "a retry sends nothing"
            );
            receipt.delivered_at
        };
        let send = |at, chat: &str| send_waiting(at, chat, 300);
        let (person, group) = ("iMessage;-;+15550100002", "iMessage;+;chat100");
        assert_eq!(send(json!(null), person), DELIVERY_UNCONFIRMED);
        // It stops waiting once the text is delivered, so a long wait only spares a slow machine.
        let delivered = send_waiting(json!(now_ms()), person, 9_000);
        assert_ne!(delivered, DELIVERY_UNCONFIRMED);
        assert_ne!(
            send(json!(null), group),
            DELIVERY_UNCONFIRMED,
            "a group gives no receipts"
        );
        let (unknown, sms) = ("any;-;+15550100002", "SMS;-;+15550100002");
        for wait in [0, 300] {
            let at = |chat| send_waiting(json!(null), chat, wait);
            assert_eq!(at(unknown), DELIVERY_UNCONFIRMED, "nobody could say");
            assert_ne!(at(sms), DELIVERY_UNCONFIRMED, "SMS gives no receipts");
        }
    }

    #[test]
    fn a_saved_receipt_survives_a_new_connection_but_not_a_different_request() {
        let (url, sent) = bluebubbles();
        let dir = tempfile::tempdir().unwrap();
        let start = || {
            let mut h = handler(&url).with_delivery_dir(dir.path().to_path_buf());
            h.cfg.verdict_wait = Duration::ZERO;
            h
        };
        let mut p = message("saved", "See you soon.", None);
        let receipt = start().outbound(p.clone()).unwrap();
        p.meta.nonce = "new".into();
        p.meta.seq += 1;
        let back = start();
        assert_eq!(back.recover_outbound(p.clone()).unwrap(), receipt);
        p.in_reply_to = Some("other".into());
        assert_eq!(
            back.recover_outbound(p).unwrap_err().code,
            code::UNCONFIRMED
        );
        assert_eq!(lock(&sent).len(), 1);
    }

    #[test]
    fn a_broken_completed_receipt_or_part_cannot_be_replayed_as_success() {
        let (url, sent) = bluebubbles();
        let dir = tempfile::tempdir().unwrap();
        let start = || {
            let mut h = handler(&url).with_delivery_dir(dir.path().to_path_buf());
            h.cfg.verdict_wait = Duration::ZERO;
            h.cfg.max_chars = 20;
            h
        };
        let p = message("saved", "First paragraph.\n\nLast paragraph.", None);
        let receipt = start().outbound(p.clone()).unwrap();
        assert_eq!(receipt.other_message_ids.len(), 1);
        let db = rusqlite::Connection::open(dir.path().join("deliveries.db")).unwrap();
        let saved: String = db
            .query_row("SELECT receipt FROM sends", [], |r| r.get(0))
            .unwrap();
        for damage in [
            "UPDATE sends SET receipt=json_set(receipt,'$.external_message_id','ouro:temporary')",
            "UPDATE sends SET receipt=json_set(receipt,'$.other_message_ids',json('[]'))",
            "UPDATE sends SET receipt=json_set(receipt,'$.external_message_id','bb-msg-2','$.other_message_ids[0]','bb-msg-1')",
            "UPDATE sends SET receipt=json_set(receipt,'$.delivered_at',1)",
            "UPDATE sends SET receipt=json_set(receipt,'$.proof','changed')",
        ] {
            db.execute(damage, []).unwrap();
            assert_eq!(
                start().recover_outbound(p.clone()).unwrap_err().code,
                code::UNCONFIRMED
            );
            db.execute("UPDATE sends SET receipt=?1", [&saved]).unwrap();
        }
        db.execute("DELETE FROM parts WHERE slot=1", []).unwrap();
        assert_eq!(
            start().recover_outbound(p).unwrap_err().code,
            code::UNCONFIRMED
        );
        assert_eq!(lock(&sent).len(), 2);
    }

    #[test]
    fn the_delivery_book_is_open_from_the_start_and_flushes_every_commit() {
        use crate::{IMessageConfig, IMessageSense};
        use ouro_sense_sdk::{Limits, MemorySink, testing::MockHost};
        use std::path::Path;

        let (url, _sent) = bluebubbles();
        let dir = tempfile::tempdir().unwrap();
        let telemetry = Arc::new(MemorySink::default());
        let start = |dir: &Path| {
            let cfg = IMessageConfig::new("127.0.0.1:0", &url, "pass", "hook", dir.into());
            let (_host, connector) = MockHost::new("tok", Limits::default(), true);
            let sink = Arc::clone(&telemetry) as Arc<dyn TelemetrySink>;
            IMessageSense::start(cfg, "tok", Arc::new(connector), sink).unwrap()
        };
        let not_open = || telemetry.names().contains(&"delivery_log_not_open".into());

        let sense = start(dir.path());
        assert!(!not_open());
        assert!(Book::open(Some(dir.path())).is_err(), "it is held already");
        sense.stop();

        let other = tempfile::tempdir().unwrap();
        let book = Book::open(Some(other.path())).unwrap();
        // A write-ahead log that is flushed at every commit: 2 is FULL.
        assert_eq!(book.durability(), ("wal".into(), 2));

        let broken = tempfile::tempdir().unwrap();
        std::fs::write(broken.path().join("deliveries.db"), b"not a database").unwrap();
        start(broken.path()).stop();
        assert!(not_open(), "{:?}", telemetry.names());
        let warning = format!("{:?}", telemetry.events());
        assert!(warning.contains("at startup"), "{warning}");
        assert!(!warning.contains("delivery is uncertain"), "{warning}");
    }

    #[test]
    fn an_unreadable_or_busy_delivery_book_never_allows_a_post() {
        let (url, sent) = bluebubbles();
        let dir = tempfile::tempdir().unwrap();
        let h = handler(&url).with_delivery_dir(dir.path().to_path_buf());
        let owner = Book::open(Some(dir.path())).unwrap();
        let attempt = || h.outbound(message("test", "Hello", None)).unwrap_err().code;
        assert_eq!(attempt(), code::UNCONFIRMED);
        drop(owner);
        std::fs::write(dir.path().join("deliveries.db"), b"not a database").unwrap();
        assert_eq!(attempt(), code::UNCONFIRMED);
        assert!(lock(&sent).is_empty());
    }

    #[test]
    fn a_restart_can_send_while_the_previous_file_worker_is_idle() {
        use crate::{IMessageConfig, IMessageSense};
        use ouro_sense_sdk::{Limits, method, testing::MockHost};

        let (url, sent) = bluebubbles();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = IMessageConfig::new("127.0.0.1:0", &url, "pass", "hook", dir.path().into());
        cfg.outbound.verdict_wait = Duration::ZERO;
        let timeout = cfg.request_timeout;
        let send = |key: &str| {
            let (host, connector) = MockHost::new(key, Limits::default(), true);
            let sense =
                IMessageSense::start(cfg.clone(), key, Arc::new(connector), Arc::new(NullSink))
                    .unwrap();
            assert!(sense.client().wait_connected(timeout));
            assert!(host.push(method::OUTBOUND, &message(key, "Hello", None), Some(1)));
            let receipt = host.recv_response(1, timeout).expect("outbound response");
            (sense, receipt)
        };
        let (first, receipt) = send("before");
        assert_eq!(receipt.unwrap()["external_message_id"], "bb-msg-1");

        // Keep the old worker in its receive loop after the listener stops. Dropping the
        // sender on either success or timeout releases it, including on a failed restart.
        let idle = first.server.as_ref().unwrap().file_jobs.clone();
        std::thread::scope(|scope| {
            let (finished, result) = std::sync::mpsc::channel();
            scope.spawn(move || {
                first.stop();
                let (second, receipt) = send("after");
                second.stop();
                let _ = finished.send(receipt);
            });
            let receipt = result.recv_timeout(timeout);
            drop(idle);
            let receipt = receipt
                .expect("restart blocked on an idle file worker")
                .unwrap_or_else(|err| panic!("send after restart refused: {err}"));
            assert_eq!(receipt["external_message_id"], "bb-msg-2");
        });
        assert_eq!(lock(&sent).len(), 2);
    }

    #[test]
    fn a_message_is_inline_only_when_the_agent_names_a_message_and_then_all_of_it_is() {
        let (url, sent) = bluebubbles();
        let h = handler(&url);
        let mut in_thread = message("top", "hi", None);
        in_thread.thread_id = Some("root-1".into());
        h.outbound(in_thread).unwrap();
        let mut inline = message(
            "in",
            &format!("{}\n\n{}", "a".repeat(1_500), "b".repeat(1_500)),
            None,
        );
        inline.in_reply_to = Some("msg-7".into());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plan.txt");
        std::fs::write(&path, "plan").unwrap();
        inline.attachments = vec![AttachmentRef {
            handle: "a1".into(),
            mime: "text/plain".into(),
            bytes: 4,
            name: Some("plan.txt".into()),
            path: Some(path.to_string_lossy().into()),
        }];
        h.outbound(inline).unwrap();
        let targets: Vec<Option<String>> = lock(&sent).iter().map(|(_, i)| i.clone()).collect();
        assert_eq!(targets[0], None);
        // The file and both parts of the text.
        assert_eq!(targets[1..], vec![Some("msg-7".to_string()); 3]);
    }

    #[test]
    fn an_approval_card_is_its_title_body_facts_and_numbered_actions() {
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
    }
}
