//! Outbound handler: maps Sense Protocol frames onto Telegram Bot API using `ouro-chat-sense`
//! Markdown chunking, mobile formatting, throttled `editMessageText` streaming, typing
//! keepalives, inline keyboard Composed UI, reactions, and channel actions.

use crate::api::{Place, TelegramApi, Upload, UploadAs};
use crate::sent::{Progress, Sent};
use crate::update::encode_approval_callback;
use ouro_chat_sense::chunk::chunk_markdown;
use ouro_chat_sense::files::{FileEnd, Words, label, report};
use ouro_chat_sense::format::mobile_format;
use ouro_chat_sense::reaction::to_emoji;
use ouro_chat_sense::stream::{StreamSession, StreamThrottle};
use ouro_chat_sense::typing::TypingKeepalive;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, AttachmentRef, ComposedUi, Decision, DeliveryReceipt,
    OutboundKind, OutboundParams, ReactionParams, RpcError, SenseHandler, TypingParams,
    TypingState, UiStyle, UploadTimes, code, media, now_ms,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long a settled stream is remembered, so a late final for it edits instead of reposting.
const SETTLED_STREAM_RETENTION_MS: u64 = 600_000;
/// Telegram's answer to an edit whose text is already on screen: nothing left to do.
const NOT_MODIFIED: &str = "message is not modified";
// 10 MB: Telegram 2026-12-30, the most its Bot API takes as a photo; documented
const MAX_PHOTO_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct OutboundConfig {
    pub max_chars: usize,
    pub throttle: StreamThrottle,
    pub typing_refresh_ms: u64,
    pub typing_max_ms: u64,
    /// How long each step of a message gets.
    pub times: UploadTimes,
    /// Where how far each message got is kept; in memory only without it.
    pub sent_file: Option<PathBuf>,
}

impl Default for OutboundConfig {
    fn default() -> Self {
        Self {
            max_chars: 4_096,
            throttle: StreamThrottle::default(),
            typing_refresh_ms: 4_000,
            typing_max_ms: 120_000,
            times: UploadTimes::default(),
            sent_file: None,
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

pub(crate) struct BoundedMap<T> {
    cap: usize,
    order: VecDeque<String>,
    items: HashMap<String, T>,
}

impl<T> BoundedMap<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::new(),
            items: HashMap::new(),
        }
    }

    pub fn insert(&mut self, k: &str, v: T) {
        if self.items.insert(k.to_string(), v).is_none() {
            self.order.push_back(k.to_string());
            while self.order.len() > self.cap {
                if let Some(old) = self.order.pop_front() {
                    self.items.remove(&old);
                }
            }
        }
    }

    pub fn get(&self, k: &str) -> Option<&T> {
        self.items.get(k)
    }

    /// Everything held, oldest first.
    pub fn entries(&self) -> Vec<(String, T)>
    where
        T: Clone,
    {
        (self.order.iter())
            .filter_map(|k| Some((k.clone(), self.items.get(k)?.clone())))
            .collect()
    }
}

struct Stream {
    chat_id: String,
    /// The forum topic the stream's messages go in.
    thread_id: Option<String>,
    message_id: String,
    session: StreamSession,
    on_screen: String,
    latest: String,
    /// The parts sent after the first: each one's message and the words it shows.
    extra: Vec<(String, String)>,
    /// Why nobody knows whether the part after those is there.
    unanswered: Option<String>,
    /// The final text landed.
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
    receipts: Mutex<BoundedMap<DeliveryReceipt>>,
    sent: Sent,
    /// The keys of the messages being sent, so a repeat waits and finds the record.
    in_flight: Mutex<HashSet<String>>,
    landed: Condvar,
    callbacks: Mutex<BoundedMap<(Decision, String, String)>>,
    streams: Mutex<HashMap<String, Arc<Mutex<Stream>>>>,
    typing: Mutex<HashMap<String, Typing>>,
}

/// A send under one key that is going; dropped, it lets the next one with that key start.
struct Turn<'a>(&'a TelegramHandler, String);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        lock(&self.0.in_flight).remove(&self.1);
        self.0.landed.notify_all();
    }
}

impl TelegramHandler {
    pub fn new(
        api: Arc<TelegramApi>,
        cfg: OutboundConfig,
        telemetry: Arc<dyn TelemetrySink>,
        shutdown: Arc<ShutdownSignal>,
    ) -> Self {
        let sent = Sent::open(cfg.sent_file.clone(), Arc::clone(&telemetry));
        Self {
            api,
            sent,
            in_flight: Mutex::default(),
            landed: Condvar::new(),
            cfg,
            telemetry,
            shutdown,
            paused: AtomicBool::new(false),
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

    fn render(&self, text: &str) -> Vec<String> {
        chunk_markdown(&mobile_format(text), self.cfg.max_chars)
    }

    fn record_receipt(&self, key: &str, msg_id: &str) -> DeliveryReceipt {
        self.record_receipts(key, msg_id, vec![])
    }

    /// The receipt of a message whose later parts are `others`.
    fn record_receipts(&self, key: &str, msg_id: &str, others: Vec<String>) -> DeliveryReceipt {
        let r = DeliveryReceipt {
            external_message_id: msg_id.into(),
            delivered_at: now_ms(),
            other_message_ids: others,
        };
        lock(&self.receipts).insert(key, r.clone());
        r
    }

    fn send_message(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if p.composed_ui.is_some() && p.attachments.is_empty() {
            self.send_card(p)
        } else {
            self.send_in_parts(p, Instant::now())
        }
    }

    /// Sends the words, in as many messages as they need, then each file under them as a message
    /// of its own. A file Telegram refuses doesn't hold up the next one. When something doesn't
    /// arrive the answer is an error that says what became of each, and the same send asked again
    /// goes on from there. The host has been waiting since `asked`.
    fn send_in_parts(
        &self,
        p: &OutboundParams,
        asked: Instant,
    ) -> Result<DeliveryReceipt, RpcError> {
        let key = &p.idempotency_key;
        let (parts, mut keyboard) = self.words_of(p);
        let parts = if parts.iter().all(|s| s.trim().is_empty()) {
            vec![]
        } else {
            parts
        };
        let times = &self.cfg.times;
        // Nothing is started that the host may not wait for: it would arrive after the agent was
        // told that it didn't.
        let host_waits = asked + times.whole_message(p.attachments.iter().map(|a| a.bytes));
        let fits = |words: Duration, files: &[AttachmentRef]| {
            let needs = words + times.files(files.iter().map(|a| a.bytes)) + times.spare / 2;
            Instant::now() + needs <= host_waits
        };
        let no_time = || RpcError::new(code::RETRYABLE, "there was no time left to send it");
        let _turn = self.turn(key);
        let mut at = self.sent.get(key);
        if parts.is_empty() && p.attachments.is_empty() && at.words.is_empty() {
            return Err(RpcError::new(code::TERMINAL, "message has no text"));
        }
        // A pause lets a reply that is already on screen finish.
        let finishing = p.kind == OutboundKind::StreamFinal;
        let mut failed = None;
        let words_by = Instant::now() + times.words * 2;
        while failed.is_none()
            && let Some(&i) = at.short.first()
        {
            if Instant::now() + times.words > words_by {
                failed = Some(no_time());
            } else if let (Some(id), Some(part)) = (at.words.get(i), parts.get(i))
                && let Err(e) = self.edit(&p.conversation_id, id, part)
            {
                failed = Some(e);
            } else {
                at.short.remove(0);
                self.sent.save(key, &at);
            }
        }
        if failed.is_none()
            && at.words.len() < parts.len()
            && !fits(times.words * 2, &p.attachments)
        {
            failed = Some(no_time());
        }
        while at.unanswered.is_none() && failed.is_none() {
            let left_to_send = at.words.len() < parts.len() || at.files.len() < p.attachments.len();
            if left_to_send && !finishing && self.holds(p) {
                failed = Some(RpcError::new(code::RETRYABLE, "sense is paused"));
                break;
            }
            let place = Place {
                chat_id: &p.conversation_id,
                thread: p.thread_id.as_deref(),
                reply_to: (p.in_reply_to.as_deref())
                    .filter(|_| at.words.is_empty() && !at.files.iter().any(Result::is_ok)),
            };
            if let Some(part) = parts.get(at.words.len()) {
                // Half to go up and half for the answer, however long the parts before it took.
                if Instant::now() + times.words > words_by {
                    failed = Some(no_time());
                    break;
                }
                let last = at.words.len() + 1 == parts.len();
                let keyboard = if last { keyboard.take() } else { None };
                match self.step(key, &mut at, || {
                    self.api.send_text(place, part, keyboard, times.words / 2)
                }) {
                    Ok(id) => at.words.push(id),
                    Err(e) => failed = Some(e),
                }
            } else if let Some(file) = p.attachments.get(at.files.len()) {
                if !fits(Duration::ZERO, &p.attachments[at.files.len()..]) {
                    failed = Some(no_time());
                    break;
                }
                match self.step(key, &mut at, || self.send_file(p, place, file)) {
                    Ok(id) => at.files.push(Ok(id)),
                    Err(e) if e.code == code::TERMINAL => at.files.push(Err(e.message)),
                    Err(e) => failed = Some(e),
                }
            } else {
                break;
            }
            if let Some(e) = failed.take_if(|e| e.code == code::UNCONFIRMED) {
                at.unanswered = Some(e.message);
            }
            self.sent.save(key, &at);
        }
        if at.unanswered.is_none() && failed.is_none() && at.files.iter().all(Result::is_ok) {
            let mut ids: Vec<String> = (at.words.into_iter())
                .chain(at.files.into_iter().flatten())
                .collect();
            let first = ids.remove(0);
            return Ok(self.record_receipts(key, &first, ids));
        }
        Err(self.not_all_arrived(p, &parts, &at, failed))
    }

    /// Waits until no other send under `key` is going, and keeps others out until it is dropped.
    fn turn(&self, key: &str) -> Turn<'_> {
        let mut going = lock(&self.in_flight);
        while !going.insert(key.to_string()) {
            going = (self.landed.wait(going)).unwrap_or_else(PoisonError::into_inner);
        }
        Turn(self, key.to_string())
    }

    /// One post, with the record saying it is on its way for as long as nobody knows its answer.
    fn step(
        &self,
        key: &str,
        at: &mut Progress,
        post: impl FnOnce() -> Result<String, RpcError>,
    ) -> Result<String, RpcError> {
        at.sending = true;
        self.sent.save(key, at);
        let sent = post();
        at.sending = false;
        sent
    }

    /// What became of the text's `parts` and each file of `p`.
    fn not_all_arrived(
        &self,
        p: &OutboundParams,
        parts: &[String],
        at: &Progress,
        failed: Option<RpcError>,
    ) -> RpcError {
        let data = failed.as_ref().and_then(|e| e.data.clone());
        let (code, next) = match (&at.unanswered, failed) {
            (Some(why), _) => (code::UNCONFIRMED, FileEnd::Unanswered(why.clone())),
            (None, Some(e)) => (e.code, FileEnd::Refused(e.message)),
            (None, None) => (code::TERMINAL, FileEnd::NotTried),
        };
        let (arrived, next) = match (at.short.first(), next) {
            (Some(&i), FileEnd::Refused(why)) => {
                let why = format!("only its first words did ({why})");
                (i, FileEnd::Refused(why))
            }
            (_, next) => (at.words.len(), next),
        };
        let words = Words {
            arrived,
            of: parts.len(),
            next: next.clone(),
            next_text: parts.get(arrived).cloned().unwrap_or_default(),
        };
        let in_files = words.arrived >= parts.len();
        let files: Vec<(String, FileEnd)> = (p.attachments.iter().enumerate())
            .map(|(i, a)| {
                let end = match at.files.get(i) {
                    Some(Ok(_)) => FileEnd::Arrived,
                    Some(Err(why)) => FileEnd::Refused(why.clone()),
                    None if in_files && i == at.files.len() => next.clone(),
                    None => FileEnd::NotTried,
                };
                (label(a.name.as_deref(), i), end)
            })
            .collect();
        let missing = files.iter().filter(|(_, e)| *e != FileEnd::Arrived).count();
        let (event, count) = if files.is_empty() {
            (
                "text_not_delivered",
                parts.len().saturating_sub(words.arrived),
            )
        } else {
            ("attachments_not_delivered", missing)
        };
        self.telemetry.emit(
            TelemetryEvent::new("sense_telegram", event, Level::Warn, now_ms())
                .attr("count", count)
                .attr("code", code),
        );
        let partial = words.arrived > 0 || at.unanswered.is_some() || missing < files.len();
        let mut e = RpcError::new(code, report((!parts.is_empty()).then_some(&words), &files));
        e.data = if partial {
            Some(json!({"partial": true}))
        } else {
            data
        };
        e
    }

    /// Whether a pause keeps `p` from going out now.
    fn holds(&self, p: &OutboundParams) -> bool {
        p.waits_for_resume() && self.paused.load(Ordering::SeqCst)
    }

    /// One file as a message of its own: a picture as a photo, anything else as a document.
    fn send_file(
        &self,
        p: &OutboundParams,
        place: Place<'_>,
        a: &AttachmentRef,
    ) -> Result<String, RpcError> {
        let bytes = staged_bytes(a)
            .ok_or_else(|| RpcError::new(code::TERMINAL, "the file couldn't be read"))?;
        let mime = media::sniff_mime(&bytes).unwrap_or(&a.mime);
        let name = match a.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => media::name_for_type("", mime),
        };
        let file = Upload {
            name: &name,
            mime,
            bytes: &bytes,
        };
        let hand_over = self.cfg.times.hand_over(bytes.len() as u64);
        let send = |shown_as| {
            (self.api).send_file(place, file, shown_as, hand_over, self.cfg.times.answer)
        };
        // Telegram plays a GIF sent as a document and stills one sent as a photo.
        let picture = mime.starts_with("image/") && mime != "image/gif";
        if picture && bytes.len() <= MAX_PHOTO_BYTES {
            match send(UploadAs::Photo) {
                // Too long, too wide or a kind it won't draw: it still goes as a document.
                Err(e) if e.code == code::TERMINAL => {}
                sent => return sent,
            }
            if self.holds(p) {
                return Err(RpcError::new(code::RETRYABLE, "sense is paused"));
            }
        }
        send(UploadAs::Document)
    }

    /// The parts the text or card of `p` goes out as, and the buttons under the last one.
    fn words_of(&self, p: &OutboundParams) -> (Vec<String>, Option<Value>) {
        let (text, keyboard) = match &p.composed_ui {
            Some(ui) => self.draw(ui),
            None => (p.text.clone(), None),
        };
        (self.render(&text), keyboard)
    }

    /// Sends a card. How far it got isn't kept, so one whose answer was lost goes out again: an
    /// approval shown twice does less harm than one nobody sees.
    fn send_card(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let (parts, keyboard) = self.words_of(p);
        if parts.iter().all(|s| s.trim().is_empty()) {
            return Err(RpcError::new(code::TERMINAL, "message has no text"));
        }
        let mut ids = Vec::new();
        for (idx, part) in parts.iter().enumerate() {
            let kb = if idx + 1 == parts.len() {
                keyboard.clone()
            } else {
                None
            };
            ids.push(self.api.send_message(
                &p.conversation_id,
                p.thread_id.as_deref(),
                part,
                if idx == 0 {
                    p.in_reply_to.as_deref()
                } else {
                    None
                },
                kb,
            )?);
        }
        let first = ids.remove(0);
        Ok(self.record_receipts(&p.idempotency_key, &first, ids))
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
        let msg_id = self.api.send_message(
            &p.conversation_id,
            p.thread_id.as_deref(),
            &first,
            p.in_reply_to.as_deref(),
            None,
        )?;
        let stream = Stream {
            chat_id: p.conversation_id.clone(),
            thread_id: p.thread_id.clone(),
            message_id: msg_id.clone(),
            session,
            on_screen: first,
            latest: p.text.clone(),
            extra: vec![],
            unanswered: None,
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
            self.show(&mut s, &text)?;
        }
        let id = s.message_id.clone();
        drop(s);
        Ok(self.record_receipt(&p.idempotency_key, &id))
    }

    /// Edits a stream's message to its text so far.
    fn show(&self, s: &mut Stream, text: &str) -> Result<(), RpcError> {
        let first = self.render(text).swap_remove(0);
        if !first.trim().is_empty() && first != s.on_screen {
            self.api
                .edit_message_text(&s.chat_id, &s.message_id, &first)?;
            s.on_screen = first;
        }
        Ok(())
    }

    fn stream_final(&self, p: &OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let asked = Instant::now();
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
        let edited = self.show_first(&mut s);
        self.report_flush(&edited, now);
        // The host has it now: it retries, or sends the text whole as a new message, so no later
        // flush (at shutdown) may edit this stream to the full text as well.
        s.settled = true;
        edited?;
        // What is on screen is the start of this message, so the rest goes on from there, also
        // when a restart has forgotten the stream.
        let mut at = self.sent.get(&p.idempotency_key);
        if at.words.is_empty() {
            at.words.push(s.message_id.clone());
            at.words.extend(s.extra.iter().map(|(id, _)| id.clone()));
            let (parts, _) = self.words_of(p);
            let shown = s.extra.iter().map(|(_, shown)| shown);
            at.short = (parts.iter().enumerate().skip(1).zip(shown))
                .filter_map(|((i, part), shown)| (part != shown).then_some(i))
                .collect();
            at.unanswered = s.unanswered.clone();
            self.sent.save(&p.idempotency_key, &at);
        }
        drop(s);
        let receipt = self.send_in_parts(p, asked)?;
        lock(&self.streams).remove(sid);
        Ok(receipt)
    }

    /// One attempt to make everything a stream has so far land.
    fn flush(&self, s: &mut Stream, now: u64) {
        let result = (self.show_first(s))
            .and_then(|()| self.show_extra(s))
            .and_then(|()| self.post_rest(s));
        s.settled = result.is_ok();
        self.report_flush(&result, now);
    }

    fn report_flush(&self, result: &Result<(), RpcError>, now: u64) {
        if let Err(e) = result {
            self.telemetry.emit(
                TelemetryEvent::new("sense_telegram", "stream_flush_failed", Level::Warn, now)
                    .attr("code", e.code)
                    .attr("error", e.message.clone()),
            );
        }
    }

    /// Edits a stream's first message to the first part of its text.
    fn show_first(&self, s: &mut Stream) -> Result<(), RpcError> {
        let first = self.render(&s.latest).swap_remove(0);
        if !first.trim().is_empty() && first != s.on_screen {
            self.edit(&s.chat_id, &s.message_id, &first)?;
            s.on_screen = first;
        }
        Ok(())
    }

    /// Edits the parts posted while the text was still growing to what they say now.
    fn show_extra(&self, s: &mut Stream) -> Result<(), RpcError> {
        let parts = self.render(&s.latest);
        for (i, part) in parts.into_iter().enumerate().skip(1) {
            let Some((id, shown)) = s.extra.get_mut(i - 1) else {
                break;
            };
            if part != *shown {
                self.edit(&s.chat_id, id, &part)?;
                *shown = part;
            }
        }
        Ok(())
    }

    fn edit(&self, chat_id: &str, message_id: &str, text: &str) -> Result<(), RpcError> {
        match self.api.edit_message_text(chat_id, message_id, text) {
            // An earlier edit landed even though its answer was lost.
            Err(e) if e.code == code::TERMINAL && e.message.contains(NOT_MODIFIED) => Ok(()),
            done => done,
        }
    }

    /// Posts the parts of a stream's text after the first, up to one nobody knows the end of.
    fn post_rest(&self, s: &mut Stream) -> Result<(), RpcError> {
        let parts = self.render(&s.latest);
        while s.unanswered.is_none() && s.extra.len() + 1 < parts.len() {
            let place = Place {
                chat_id: &s.chat_id,
                thread: s.thread_id.as_deref(),
                reply_to: None,
            };
            let part = &parts[s.extra.len() + 1];
            match (self.api).send_text(place, part, None, self.cfg.times.words / 2) {
                Ok(id) => s.extra.push((id, part.clone())),
                Err(e) => {
                    if e.code == code::UNCONFIRMED {
                        s.unanswered = Some(e.message.clone());
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Background upkeep: shows text held back by the throttle, flushes streams the host stopped
    /// feeding (once; the host's final still comes), refreshes typing indicators and drops old
    /// finished streams.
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
                if s.session.is_finalized() {
                    self.flush(&mut s, now);
                } else if let Some(text) = s.session.held_back(now) {
                    let _ = self.show(&mut s, &text);
                }
            }
            if s.session.is_finalized()
                && now.saturating_sub(s.touched_ms) > SETTLED_STREAM_RETENTION_MS
            {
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
                self.flush(&mut s, now_ms());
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
        if opens_new && self.holds(&p) {
            return Err(RpcError::paused("sense is paused"));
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
    }

    fn shutdown(&self, _reason: &str) {
        self.flush_all();
        self.shutdown.trigger();
    }
}

impl TelegramHandler {
    /// A card as Telegram draws it: its text and inline keyboard. When a button can't carry
    /// its action (an id Telegram won't take as callback data), the card goes as text with a
    /// numbered reply per action.
    fn draw(&self, ui: &ComposedUi) -> (String, Option<Value>) {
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

fn staged_bytes(a: &AttachmentRef) -> Option<Vec<u8>> {
    let path = a.path.as_deref()?;
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    std::fs::read(path).ok()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::TelegramApiConfig;
    use ouro_sense_sdk::{HostMeta, MemorySink};
    use std::io::{Read, Write};

    type Script = Arc<Mutex<VecDeque<(u16, Value)>>>;

    /// A message id the stand-in says is deleted.
    const GONE: i64 = 404;

    /// A Bot API stand-in: `editMessageText`, `sendMessage` and uploads each answer from a script (then
    /// succeed), every other method succeeds. Records each method called, with the text it carried.
    struct MockApi {
        url: String,
        calls: Arc<Mutex<Vec<(String, String)>>>,
        bodies: Arc<Mutex<Vec<(String, Value)>>>,
        edit_script: Script,
        upload_script: Script,
        text_script: Script,
    }

    /// Each byte as the character of the same number, so any bytes can be compared as text.
    fn latin1(bytes: &[u8]) -> String {
        bytes.iter().map(|b| char::from(*b)).collect()
    }

    /// A multipart body's fields by name, a file as its name, type and bytes.
    fn multipart(content_type: &str, body: &[u8]) -> Value {
        let Some(boundary) = content_type.strip_prefix("multipart/form-data; boundary=") else {
            return Value::Null;
        };
        let body = format!("\r\n{}", latin1(body));
        let mut fields = serde_json::Map::new();
        for part in body.split(&format!("\r\n--{boundary}")).skip(1) {
            let Some((head, value)) = part.split_once("\r\n\r\n") else {
                assert_eq!(part, "--\r\n", "the closing boundary");
                continue;
            };
            let quoted: Vec<&str> = head.split('"').collect();
            let value = match quoted.get(3) {
                Some(file) => json!({
                    "name": file,
                    "type": head.split("Content-Type: ").nth(1),
                    "bytes": value,
                }),
                None => json!(value),
            };
            fields.insert(quoted[1].into(), value);
        }
        Value::Object(fields)
    }

    impl MockApi {
        fn start() -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.server_addr().to_ip().unwrap());
            let calls = Arc::new(Mutex::new(Vec::new()));
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let edit_script: Script = Arc::new(Mutex::new(VecDeque::new()));
            let upload_script: Script = Arc::new(Mutex::new(VecDeque::new()));
            let (log, script) = (Arc::clone(&calls), Arc::clone(&edit_script));
            let uploads = Arc::clone(&upload_script);
            let text_script: Script = Arc::new(Mutex::new(VecDeque::new()));
            let texts = Arc::clone(&text_script);
            let body_log = Arc::clone(&bodies);
            std::thread::spawn(move || {
                let mut ids = 41..;
                for mut req in server.incoming_requests() {
                    let method = req.url().rsplit('/').next().unwrap_or_default().to_string();
                    let mut body = Vec::new();
                    let _ = req.as_reader().read_to_end(&mut body);
                    let content_type = (req.headers().iter())
                        .find(|h| h.field.equiv("Content-Type"))
                        .map(|h| h.value.to_string())
                        .unwrap_or_default();
                    let sent: Value = serde_json::from_slice(&body)
                        .unwrap_or_else(|_| multipart(&content_type, &body));
                    let text = sent["text"].as_str().unwrap_or_default().to_string();
                    let gone = sent["reply_parameters"]["message_id"] == GONE;
                    lock(&log).push((method.clone(), text));
                    lock(&body_log).push((method.clone(), sent));
                    let scripted = match method.as_str() {
                        "editMessageText" => lock(&script).pop_front(),
                        "sendPhoto" | "sendDocument" => lock(&uploads).pop_front(),
                        "sendMessage" => lock(&texts).pop_front(),
                        _ => None,
                    };
                    let (status, reply) = scripted.unwrap_or_else(|| match method.as_str() {
                        "sendMessage" if gone => (
                            400,
                            json!({
                                "ok": false, "error_code": 400,
                                "description": "Bad Request: message to be replied not found",
                            }),
                        ),
                        "sendMessage" | "sendPhoto" | "sendDocument" => (
                            200,
                            json!({"ok": true, "result": {"message_id": ids.next()}}),
                        ),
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
                upload_script,
                text_script,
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

        /// The next upload is refused.
        fn fail_upload(&self, status: u16, description: &str) {
            lock(&self.upload_script).push_back((
                status,
                json!({"ok": false, "error_code": status, "description": description}),
            ));
        }

        /// Every method called, in order.
        fn methods(&self) -> Vec<String> {
            lock(&self.calls).iter().map(|(m, _)| m.clone()).collect()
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
        handler_with(&api.url, OutboundConfig::default())
    }

    fn handler_with(url: &str, cfg: OutboundConfig) -> (TelegramHandler, Arc<MemorySink>) {
        let api = TelegramApi::new(TelegramApiConfig {
            api_root: url.into(),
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
            ..cfg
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
            in_reply_to: None,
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
    fn an_invalid_topic_never_posts_to_the_main_chat() {
        let api = MockApi::start();
        let (h, _) = handler(&api);
        for topic in ["not-a-topic", "42 ", "0", "-1", "0042"] {
            let mut message = params(OutboundKind::Message, topic, "", "For this topic only");
            message.thread_id = Some(topic.into());
            assert_eq!(h.outbound(message).unwrap_err().code, code::TERMINAL);
        }
        assert_eq!(api.count("sendMessage"), 0);
    }

    #[test]
    fn an_invalid_topic_never_posts_a_file_or_its_caption() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let (h, _) = handler(&api);
        for (key, text, topic) in [("bare", "", "not-a-topic"), ("caption", "Here", "0042")] {
            let mut message = with_files(&dir, key, text, &[("cat.png", PNG), ("bill.pdf", PDF)]);
            message.thread_id = Some(topic.into());
            let result = h.outbound(message);
            assert!(api.methods().is_empty(), "{:?}", api.methods());
            let error = result.unwrap_err();
            assert_eq!(error.code, code::TERMINAL);
            assert!(error.message.contains("invalid Telegram topic"), "{error}");
        }
    }

    #[test]
    fn a_message_stays_in_its_topic_and_quotes_only_the_message_the_agent_names_once() {
        let api = MockApi::start();
        let (h, _) = handler(&api);
        h.outbound(params(OutboundKind::Message, "top", "", "hi"))
            .unwrap();
        let mut quoting = params(OutboundKind::Message, "in", "", &"word ".repeat(1_000));
        quoting.thread_id = Some("9".into());
        quoting.in_reply_to = Some("10".into());
        h.outbound(quoting).unwrap();
        let placed: Vec<(Value, Value)> = lock(&api.bodies)
            .iter()
            .filter(|(m, _)| m == "sendMessage")
            .map(|(_, b)| {
                (
                    b["message_thread_id"].clone(),
                    b["reply_parameters"]["message_id"].clone(),
                )
            })
            .collect();
        assert_eq!(
            placed,
            [
                (Value::Null, Value::Null),
                (json!(9), json!(10)),
                (json!(9), Value::Null)
            ]
        );
    }

    /// Which lets the host send its answer without the quote.
    #[test]
    fn a_reply_to_a_deleted_message_says_nothing_was_sent() {
        let api = MockApi::start();
        let (h, _) = handler(&api);
        for kind in [
            OutboundKind::Message,
            OutboundKind::StreamStart,
            OutboundKind::StreamFinal,
        ] {
            let mut quoting = params(kind, &format!("{kind:?}"), "s", "hi");
            quoting.in_reply_to = Some(GONE.to_string());
            let error = h.outbound(quoting).unwrap_err();
            assert_eq!(error.code, code::TERMINAL, "{kind:?}");
            assert_eq!(error.data, Some(json!({"nothing_sent": true})), "{kind:?}");
        }
    }

    #[test]
    fn a_failed_final_edit_goes_back_to_the_host_and_upkeep_never_retries_it() {
        let api = MockApi::start();
        let (h, telemetry) = handler(&api);
        stalled(&h, "net");
        api.fail_edit(502, "Bad Gateway");
        let t = now_ms() + 60_000;
        for later in [0, 1_000, 30_000, 120_000] {
            h.tick(t + later);
        }
        assert_eq!(
            api.count("editMessageText"),
            1,
            "flushed once, never retried"
        );
        assert_eq!(named(&telemetry, "stream_flush_failed").len(), 1);

        // The host's final fails back to the host, which owns the retry, and its retry lands.
        api.fail_edit(502, "Bad Gateway");
        let fin = params(
            OutboundKind::StreamFinal,
            "s-f",
            "net",
            "Start of a long answer, done",
        );
        assert_eq!(h.outbound(fin.clone()).unwrap_err().code, code::RETRYABLE);
        h.tick(t + 200_000);
        assert_eq!(api.count("editMessageText"), 2);
        h.outbound(fin).unwrap();
        assert_eq!(
            api.last("editMessageText").as_deref(),
            Some("Start of a long answer, done")
        );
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

    fn card(key: &str, ui: ComposedUi) -> OutboundParams {
        let mut p = params(OutboundKind::Message, key, "", "");
        p.stream_id = None;
        p.composed_ui = Some(ui);
        p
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

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\xff pixels \r\n--";
    const GIF: &[u8] = b"GIF89a frames";
    const PDF: &[u8] = b"%PDF-1.7 \xfe\xff";

    /// A message with `files` staged in `dir`, each under its own name.
    fn with_files(
        dir: &tempfile::TempDir,
        key: &str,
        text: &str,
        files: &[(&str, &[u8])],
    ) -> OutboundParams {
        let mut p = params(OutboundKind::Message, key, "", text);
        p.stream_id = None;
        p.attachments = (files.iter().enumerate())
            .map(|(i, (name, bytes))| {
                let path = dir.path().join(format!("staged-{i}"));
                std::fs::write(&path, bytes).unwrap();
                AttachmentRef {
                    handle: format!("h{i}"),
                    mime: "application/octet-stream".into(),
                    bytes: bytes.len() as u64,
                    name: Some((*name).into()),
                    path: Some(path.to_string_lossy().into_owned()),
                }
            })
            .collect();
        p
    }

    #[test]
    fn the_words_go_first_then_a_picture_as_a_photo_and_the_rest_as_documents() {
        assert!(crate::capabilities().media_upload, "or the host won't ask");
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let (h, _) = handler(&api);
        let mut p = with_files(
            &dir,
            "all",
            "Here they are",
            &[("cat.png", PNG), ("say \"hi\".gif", GIF), ("bill.pdf", PDF)],
        );
        p.thread_id = Some("9".into());
        p.in_reply_to = Some("10".into());
        let receipt = h.outbound(p.clone()).unwrap();
        assert_eq!(receipt.external_message_id, "41");
        assert_eq!(receipt.other_message_ids, ["42", "43", "44"]);
        let file = |name: &str, mime: &str, bytes: &[u8]| json!({"name": name, "type": mime, "bytes": latin1(bytes)});
        assert_eq!(
            *lock(&api.bodies),
            [
                (
                    "sendMessage".to_string(),
                    json!({"chat_id": 500, "message_thread_id": 9, "text": "Here they are",
                        "reply_parameters": {"message_id": 10}})
                ),
                (
                    "sendPhoto".to_string(),
                    json!({"chat_id": "500", "message_thread_id": "9",
                        "photo": file("cat.png", "image/png", PNG)})
                ),
                (
                    "sendDocument".to_string(),
                    json!({"chat_id": "500", "message_thread_id": "9",
                        "document": file("say 'hi'.gif", "image/gif", GIF)})
                ),
                (
                    "sendDocument".to_string(),
                    json!({"chat_id": "500", "message_thread_id": "9",
                        "document": file("bill.pdf", "application/pdf", PDF)})
                ),
            ]
        );
        // The same send asked again is already done.
        assert_eq!(h.outbound(p).unwrap(), receipt);
        assert_eq!(api.methods().len(), 4);
    }

    #[test]
    fn files_without_words_go_alone_and_only_the_first_quotes_the_message() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let (h, _) = handler(&api);
        let mut p = with_files(&dir, "bare", "", &[("a.pdf", PDF), ("b.pdf", PDF)]);
        p.in_reply_to = Some("10".into());
        let receipt = h.outbound(p).unwrap();
        assert_eq!(receipt.external_message_id, "41");
        assert_eq!(receipt.other_message_ids, ["42"]);
        let quotes: Vec<Value> = (lock(&api.bodies).iter())
            .map(|(_, b)| b["reply_parameters"].clone())
            .collect();
        assert_eq!(quotes, [json!("{\"message_id\":10}"), Value::Null]);
    }

    #[test]
    fn a_picture_telegram_will_not_draw_goes_as_a_document() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let (h, _) = handler(&api);
        api.fail_upload(400, "Bad Request: PHOTO_INVALID_DIMENSIONS");
        h.outbound(with_files(&dir, "long", "", &[("long.png", PNG)]))
            .unwrap();
        assert_eq!(api.methods(), ["sendPhoto", "sendDocument"]);
        // One too big for a photo isn't tried as one.
        let mut big = PNG.to_vec();
        big.resize(MAX_PHOTO_BYTES + 1, 0);
        h.outbound(with_files(&dir, "big", "", &[("big.png", &big)]))
            .unwrap();
        assert_eq!(api.methods(), ["sendPhoto", "sendDocument", "sendDocument"]);
    }

    #[test]
    fn a_refused_file_takes_nothing_with_it_and_the_agent_hears_which() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let (h, telemetry) = handler(&api);
        let mut p = with_files(
            &dir,
            "some",
            "Both",
            &[("a.pdf", PDF), ("gone.pdf", PDF), ("c.pdf", PDF)],
        );
        api.fail_upload(400, "Bad Request: file is broken");
        p.attachments[1].path = Some(dir.path().join("gone").to_string_lossy().into_owned());
        let e = h.outbound(p.clone()).unwrap_err();
        assert_eq!(e.code, code::TERMINAL);
        assert_eq!(e.data, Some(json!({"partial": true})));
        assert_eq!(
            e.message,
            "The text arrived. `a.pdf` didn't arrive: telegram sendDocument: Bad Request: file \
             is broken. `gone.pdf` didn't arrive: the file couldn't be read. `c.pdf` arrived. \
             Don't send again what arrived."
        );
        assert_eq!(named(&telemetry, "attachments_not_delivered").len(), 1);
        // The same send asked again says the same and sends nothing.
        assert_eq!(h.outbound(p).unwrap_err().message, e.message);
        assert_eq!(
            api.methods(),
            ["sendMessage", "sendDocument", "sendDocument"]
        );
    }

    #[test]
    fn a_lost_answer_stops_there_and_is_never_sent_again() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let (h, _) = handler(&api);
        let p = with_files(&dir, "lost", "Two", &[("a.png", PNG), ("b.pdf", PDF)]);
        api.fail_upload(502, "Bad Gateway");
        for _ in 0..2 {
            let e = h.outbound(p.clone()).unwrap_err();
            assert_eq!(e.code, code::UNCONFIRMED);
            assert_eq!(
                e.message,
                "The text arrived. `a.png` didn't get an answer, so it may have arrived: \
                 telegram sendPhoto: Bad Gateway. `b.pdf` wasn't tried. Don't send again what \
                 arrived."
            );
        }
        assert_eq!(api.methods(), ["sendMessage", "sendPhoto"]);
    }

    #[test]
    fn a_send_told_to_wait_goes_on_from_the_file_it_stopped_at() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let (h, _) = handler(&api);
        let p = with_files(&dir, "slow", "Two", &[("a.pdf", PDF), ("b.pdf", PDF)]);
        lock(&api.upload_script).push_back((200, json!({"ok": true, "result": {"message_id": 7}})));
        api.fail_upload(429, "Too Many Requests: retry after 5");
        let e = h.outbound(p.clone()).unwrap_err();
        assert_eq!(e.code, code::RETRYABLE);
        assert_eq!(
            e.message,
            "The text arrived. `a.pdf` arrived. `b.pdf` didn't arrive: telegram sendDocument: \
             Too Many Requests: retry after 5. Don't send again what arrived."
        );
        let receipt = h.outbound(p).unwrap();
        assert_eq!(receipt.external_message_id, "41");
        assert_eq!(receipt.other_message_ids, ["7", "42"]);
        assert_eq!(
            api.methods(),
            [
                "sendMessage",
                "sendDocument",
                "sendDocument",
                "sendDocument"
            ]
        );
    }

    /// Times short enough to run out in a test.
    fn short() -> UploadTimes {
        UploadTimes {
            connect: Duration::from_secs(4),
            bytes_per_second: 100_000_000,
            answer: Duration::from_secs(4),
            words: Duration::from_secs(4),
            spare: Duration::from_secs(20),
        }
    }

    /// The headers of the request on `s`, read no further than they go.
    fn request_head(s: &mut std::net::TcpStream) -> String {
        let (mut head, mut byte) = (Vec::new(), [0; 1]);
        while !head.ends_with(b"\r\n\r\n") && s.read(&mut byte).unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        latin1(&head)
    }

    /// The rest of the request `head` began, at most `chunk` bytes at a time with `pause` between.
    fn request_body(s: &mut std::net::TcpStream, head: &str, chunk: usize, pause: Duration) {
        let mut left: usize = (head.lines())
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut buf = vec![0; chunk];
        while left > 0 {
            let want = left.min(chunk);
            s.read_exact(&mut buf[..want]).unwrap();
            left -= want;
            std::thread::sleep(pause);
        }
    }

    fn accept(s: &mut std::net::TcpStream, id: u64) {
        let body = json!({"ok": true, "result": {"message_id": id}}).to_string();
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    /// A server that hands each connection to `serve` with its headers read, and its address.
    fn raw(
        mut serve: impl FnMut(std::net::TcpStream, String) + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let methods = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&methods);
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let mut s = s.unwrap();
                let head = request_head(&mut s);
                let path = head.split(' ').nth(1).unwrap_or_default();
                lock(&log).push(path.rsplit('/').next().unwrap_or_default().to_string());
                serve(s, head);
            }
        });
        (url, methods)
    }

    fn timed(times: UploadTimes) -> OutboundConfig {
        OutboundConfig {
            times,
            ..OutboundConfig::default()
        }
    }

    /// Sends `p`, and checks the answer came while the host was still waiting for it.
    fn answer_in_time(h: &TelegramHandler, p: &OutboundParams) -> RpcError {
        let started = Instant::now();
        let e = h.outbound(p.clone()).unwrap_err();
        let host = short().whole_message(p.attachments.iter().map(|a| a.bytes));
        assert!(started.elapsed() < host, "{:?}", started.elapsed());
        assert!(!e.message.contains("123:TEST"), "{}", e.message);
        e
    }

    #[test]
    fn an_upload_that_stalls_partway_is_reported_as_not_there_while_the_host_still_waits() {
        let dir = tempfile::tempdir().unwrap();
        let mut held = Vec::new();
        let (url, methods) = raw(move |mut s, head| {
            if head.contains("/sendMessage ") {
                request_body(&mut s, &head, 1_024, Duration::ZERO);
                accept(&mut s, 41);
            }
            // The upload is left unread with its connection open.
            held.push(s);
        });
        let (h, _) = handler_with(&url, timed(short()));
        let big = vec![0; 24 * 1024 * 1024];
        let p = with_files(&dir, "stall", "One", &[("big.bin", &big), ("b.pdf", PDF)]);
        let e = answer_in_time(&h, &p);
        assert_eq!(e.code, code::RETRYABLE);
        assert!(
            (e.message).starts_with("The text arrived. `big.bin` didn't arrive: "),
            "{}",
            e.message
        );
        assert!(e.message.contains("`b.pdf` wasn't tried."), "{}", e.message);
        assert_eq!(*lock(&methods), ["sendMessage", "sendDocument"]);
    }

    #[test]
    fn a_slow_upload_that_keeps_moving_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let (url, _) = raw(|mut s, head| {
            request_body(&mut s, &head, 256 * 1_024, Duration::from_millis(120));
            accept(&mut s, 41);
        });
        // It takes about eight seconds, twice the time a file gets to go up before its size counts.
        let slow = UploadTimes {
            bytes_per_second: 500_000,
            answer: Duration::from_secs(30),
            ..short()
        };
        let (h, _) = handler_with(&url, timed(slow));
        let big = vec![0; 16 * 1024 * 1024];
        let sent = h.outbound(with_files(&dir, "slow", "", &[("big.bin", &big)]));
        assert_eq!(sent.unwrap().external_message_id, "41");
    }

    #[test]
    fn a_file_all_sent_with_no_answer_may_be_there_and_one_never_connected_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let (url, methods) = raw(|mut s, head| request_body(&mut s, &head, 1_024, Duration::ZERO));
        let (h, _) = handler_with(&url, timed(short()));
        let p = with_files(&dir, "hung-up", "", &[("a.pdf", PDF)]);
        let e = answer_in_time(&h, &p);
        assert_eq!(e.code, code::UNCONFIRMED);
        assert_eq!(e.data, Some(json!({"partial": true})));
        assert_eq!(answer_in_time(&h, &p).code, code::UNCONFIRMED);
        assert_eq!(lock(&methods).len(), 1, "never sent again");

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let (h, _) = handler_with(&url, timed(short()));
        let e = answer_in_time(&h, &p);
        assert_eq!((e.code, e.data), (code::RETRYABLE, None));
    }

    #[test]
    fn words_with_no_answer_may_be_there_and_the_files_wait() {
        let dir = tempfile::tempdir().unwrap();
        let mut held = Vec::new();
        let (url, methods) = raw(move |mut s, head| {
            request_body(&mut s, &head, 1_024, Duration::ZERO);
            held.push(s);
        });
        let (h, _) = handler_with(&url, timed(short()));
        let p = with_files(&dir, "mute", "One", &[("a.pdf", PDF)]);
        let e = answer_in_time(&h, &p);
        assert_eq!(e.code, code::UNCONFIRMED);
        assert_eq!(
            e.message,
            "The text didn't get an answer, so it may have arrived: telegram sendMessage: \
             Telegram's answer didn't come. `a.pdf` wasn't tried."
        );
        assert_eq!(*lock(&methods), ["sendMessage"]);
    }

    #[test]
    fn a_long_text_stopped_partway_says_so_and_goes_on_from_there() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let cfg = OutboundConfig {
            max_chars: 40,
            ..OutboundConfig::default()
        };
        let (h, _) = handler_with(&api.url, cfg);
        let p = with_files(&dir, "long", &"word ".repeat(14), &[("a.pdf", PDF)]);
        lock(&api.text_script).extend([
            (200, json!({"ok": true, "result": {"message_id": 7}})),
            (
                429,
                json!({"ok": false, "description": "Too Many Requests"}),
            ),
        ]);
        let e = h.outbound(p.clone()).unwrap_err();
        assert_eq!(e.code, code::RETRYABLE);
        assert_eq!(e.data, Some(json!({"partial": true})));
        assert_eq!(
            e.message,
            "Only the first 1 of the text's 2 parts arrived. Part 2 of the text, which \
             starts `word word word word word word word`, didn't arrive: \
             telegram sendMessage: Too Many Requests. `a.pdf` wasn't tried. Don't send again \
             what arrived."
        );
        let receipt = h.outbound(p).unwrap();
        assert_eq!(receipt.external_message_id, "7");
        assert_eq!(receipt.other_message_ids, ["41", "42"]);
        assert_eq!(api.count("sendMessage"), 3);
    }

    /// A handler that cuts texts at 40 characters and keeps its record in `dir`, as if the sense
    /// had just started.
    fn restarted(url: &str, dir: &tempfile::TempDir) -> TelegramHandler {
        let cfg = OutboundConfig {
            max_chars: 40,
            sent_file: Some(dir.path().join("offset-sent.json")),
            ..OutboundConfig::default()
        };
        handler_with(url, cfg).0
    }

    /// Fourteen words: two parts at 40 characters.
    fn long_text(kind: OutboundKind, key: &str) -> OutboundParams {
        params(kind, key, "s", &"word ".repeat(14))
    }

    fn accepted(id: u64) -> (u16, Value) {
        (200, json!({"ok": true, "result": {"message_id": id}}))
    }

    fn refused(status: u16, why: &str) -> (u16, Value) {
        (status, json!({"ok": false, "description": why}))
    }

    #[test]
    fn a_long_text_alone_goes_on_from_the_part_it_stopped_at_also_after_a_restart() {
        for restarts in [false, true] {
            let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
            let mut h = restarted(&api.url, &dir);
            let p = long_text(OutboundKind::Message, "long");
            lock(&api.text_script).extend([accepted(7), refused(429, "Too Many Requests")]);
            let e = h.outbound(p.clone()).unwrap_err();
            assert_eq!(e.code, code::RETRYABLE);
            assert_eq!(e.data, Some(json!({"partial": true})));
            assert_eq!(
                e.message,
                "Only the first 1 of the text's 2 parts arrived. Part 2 of the text, which \
                 starts `word word word word word word word`, didn't arrive: telegram \
                 sendMessage: Too Many Requests. Don't send again what arrived."
            );
            for _ in 0..2 {
                if restarts {
                    h = restarted(&api.url, &dir);
                }
                let receipt = h.outbound(p.clone()).unwrap();
                assert_eq!(receipt.external_message_id, "7");
                assert_eq!(receipt.other_message_ids, ["41"]);
            }
            assert_eq!(api.count("sendMessage"), 3);
        }
    }

    #[test]
    fn a_text_whose_answer_was_lost_is_never_sent_again() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let p = long_text(OutboundKind::Message, "lost");
        lock(&api.text_script).extend([accepted(7), refused(502, "Bad Gateway")]);
        for _ in 0..2 {
            let e = restarted(&api.url, &dir).outbound(p.clone()).unwrap_err();
            assert_eq!(e.code, code::UNCONFIRMED);
            assert!(e.message.contains("may have arrived"), "{}", e.message);
        }
        assert_eq!(api.count("sendMessage"), 2);
    }

    #[test]
    fn a_streamed_reply_goes_on_after_the_part_on_screen_also_after_a_restart() {
        for restarts in [false, true] {
            let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
            let mut h = restarted(&api.url, &dir);
            lock(&api.text_script).extend([accepted(7), refused(429, "Too Many Requests")]);
            h.outbound(params(OutboundKind::StreamStart, "s-0", "s", "word"))
                .unwrap();
            let p = long_text(OutboundKind::StreamFinal, "s-f");
            let e = h.outbound(p.clone()).unwrap_err();
            assert_eq!(e.code, code::RETRYABLE);
            assert_eq!(e.data, Some(json!({"partial": true})));
            if restarts {
                h = restarted(&api.url, &dir);
            }
            // A pause doesn't cut off a reply that is partly on screen.
            h.pause(true);
            let receipt = h.outbound(p).unwrap();
            assert_eq!(receipt.external_message_id, "7");
            assert_eq!(receipt.other_message_ids, ["41"]);
            assert_eq!(api.count("editMessageText"), 1);
            assert_eq!(api.count("sendMessage"), 3);
        }
    }

    #[test]
    fn a_part_a_flush_got_no_answer_for_is_not_sent_again_by_the_final() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let h = restarted(&api.url, &dir);
        lock(&api.text_script).extend([accepted(7), refused(502, "Bad Gateway")]);
        h.outbound(params(OutboundKind::StreamStart, "s-0", "s", "word"))
            .unwrap();
        h.outbound(long_text(OutboundKind::StreamUpdate, "s-1"))
            .unwrap();
        h.tick(now_ms() + 60_000);
        h.flush_all();
        let e = h
            .outbound(long_text(OutboundKind::StreamFinal, "s-f"))
            .unwrap_err();
        assert_eq!(e.code, code::UNCONFIRMED);
        assert_eq!(api.count("sendMessage"), 2);
    }

    #[test]
    fn a_part_a_flush_posted_short_is_finished_by_the_final() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let h = restarted(&api.url, &dir);
        h.outbound(params(OutboundKind::StreamStart, "s-0", "s", "word"))
            .unwrap();
        let so_far = "word ".repeat(10);
        h.outbound(params(OutboundKind::StreamUpdate, "s-1", "s", &so_far))
            .unwrap();
        h.tick(now_ms() + 60_000);
        assert_eq!(api.count("sendMessage"), 2);
        let before = api.count("editMessageText");
        h.outbound(long_text(OutboundKind::StreamFinal, "s-f"))
            .unwrap();
        assert_eq!(api.count("sendMessage"), 2);
        assert_eq!(api.count("editMessageText"), before + 1);
    }

    #[test]
    fn a_short_part_that_could_not_be_finished_is_finished_after_a_restart() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let h = restarted(&api.url, &dir);
        h.outbound(params(OutboundKind::StreamStart, "s-0", "s", "word"))
            .unwrap();
        let so_far = "word ".repeat(10);
        h.outbound(params(OutboundKind::StreamUpdate, "s-1", "s", &so_far))
            .unwrap();
        h.tick(now_ms() + 60_000);
        assert_eq!(api.count("sendMessage"), 2);
        let edits = api.count("editMessageText");
        lock(&api.edit_script).push_back(refused(429, "Too Many Requests"));
        let p = params(OutboundKind::StreamFinal, "s-f", "s", &"word ".repeat(20));
        let e = h.outbound(p.clone()).unwrap_err();
        assert_eq!(e.code, code::RETRYABLE);
        assert_eq!(e.data, Some(json!({"partial": true})));
        assert_eq!(
            e.message,
            "Only the first 1 of the text's 3 parts arrived. Part 2 of the text, which starts \
             `word word word word word word word`, didn't arrive: only its first words did \
             (telegram editMessageText: Too Many Requests). Don't send again what arrived."
        );
        assert_eq!(api.count("sendMessage"), 2);
        let receipt = restarted(&api.url, &dir).outbound(p).unwrap();
        assert_eq!(receipt.other_message_ids.len(), 2);
        assert_eq!(api.count("sendMessage"), 3, "only the third part is new");
        assert_eq!(api.count("editMessageText"), edits + 2);
    }

    #[test]
    fn a_restart_sends_only_what_never_went() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let restarted = || {
            let cfg = OutboundConfig {
                sent_file: Some(dir.path().join("offset-sent.json")),
                ..OutboundConfig::default()
            };
            handler_with(&api.url, cfg).0
        };
        let p = with_files(&dir, "again", "Two", &[("a.pdf", PDF), ("b.pdf", PDF)]);
        lock(&api.upload_script).push_back((200, json!({"ok": true, "result": {"message_id": 7}})));
        api.fail_upload(429, "Too Many Requests");
        restarted().outbound(p.clone()).unwrap_err();
        for _ in 0..2 {
            let receipt = restarted().outbound(p.clone()).unwrap();
            assert_eq!(receipt.external_message_id, "41");
            assert_eq!(receipt.other_message_ids, ["7", "42"]);
        }
        assert_eq!(api.count("sendMessage"), 1);
        assert_eq!(api.count("sendDocument"), 3);

        let lost = with_files(&dir, "lost", "", &[("a.pdf", PDF)]);
        api.fail_upload(502, "Bad Gateway");
        for _ in 0..2 {
            let e = restarted().outbound(lost.clone()).unwrap_err();
            assert_eq!(e.code, code::UNCONFIRMED);
        }
        assert_eq!(api.count("sendDocument"), 4);
    }

    #[test]
    fn a_file_on_its_way_when_the_sense_stopped_may_be_there() {
        let dir = tempfile::tempdir().unwrap();
        let (record, then) = (dir.path().join("sent.json"), dir.path().join("then.json"));
        let (from, to) = (record.clone(), then.clone());
        let (url, methods) = raw(move |mut s, head| {
            request_body(&mut s, &head, 1_024, Duration::ZERO);
            std::fs::copy(&from, &to).unwrap();
            accept(&mut s, 41);
        });
        let with = |sent_file: &std::path::Path| {
            let cfg = OutboundConfig {
                sent_file: Some(sent_file.into()),
                ..OutboundConfig::default()
            };
            handler_with(&url, cfg).0
        };
        let p = with_files(&dir, "cut", "", &[("a.pdf", PDF), ("b.pdf", PDF)]);
        with(&record).outbound(p.clone()).unwrap();
        assert_eq!(lock(&methods).len(), 2);
        // `then` is the record as it stood while the second file was on its way.
        let e = with(&then).outbound(p).unwrap_err();
        assert_eq!(e.code, code::UNCONFIRMED);
        assert_eq!(
            e.message,
            "`a.pdf` arrived. `b.pdf` didn't get an answer, so it may have arrived: the Telegram \
             sense stopped before the answer came. Don't send again what arrived."
        );
        assert_eq!(lock(&methods).len(), 2, "nothing is sent again");
    }

    #[test]
    fn a_message_that_waited_too_long_for_its_turn_is_never_sent_late() {
        let (api, dir) = (MockApi::start(), tempfile::tempdir().unwrap());
        let times = UploadTimes {
            spare: Duration::from_millis(400),
            ..short()
        };
        let (h, _) = handler_with(&api.url, timed(times));
        let p = with_files(&dir, "late", "One", &[("a.pdf", PDF)]);
        let turn = h.turn("late");
        let e = std::thread::scope(|s| {
            let sent = s.spawn(|| h.outbound(p.clone()));
            std::thread::sleep(Duration::from_secs(4));
            drop(turn);
            sent.join().unwrap().unwrap_err()
        });
        assert_eq!((e.code, e.data), (code::RETRYABLE, None));
        assert!(e.message.contains("no time left"), "{}", e.message);
        assert!(api.methods().is_empty());
    }

    #[test]
    fn a_pause_stops_the_files_still_to_go() {
        let dir = tempfile::tempdir().unwrap();
        let (pause, paused) = std::sync::mpsc::channel::<()>();
        let (going, is_going) = std::sync::mpsc::channel::<()>();
        let (url, methods) = raw(move |mut s, head| {
            request_body(&mut s, &head, 1_024, Duration::ZERO);
            going.send(()).unwrap();
            paused.recv().unwrap();
            accept(&mut s, 41);
        });
        let (h, _) = handler_with(&url, OutboundConfig::default());
        let p = with_files(&dir, "hush", "", &[("a.pdf", PDF), ("b.pdf", PDF)]);
        let e = std::thread::scope(|s| {
            let sent = s.spawn(|| h.outbound(p.clone()));
            is_going.recv().unwrap();
            h.pause(true);
            pause.send(()).unwrap();
            sent.join().unwrap().unwrap_err()
        });
        assert_eq!(e.code, code::RETRYABLE);
        assert_eq!(
            e.message,
            "`a.pdf` arrived. `b.pdf` didn't arrive: sense is paused. Don't send again what arrived."
        );
        assert_eq!(lock(&methods).len(), 1);
    }

    #[test]
    fn an_answer_with_files_arrives_whole_during_a_pause() {
        let dir = tempfile::tempdir().unwrap();
        let (url, methods) = raw(move |mut s, head| {
            use std::io::Write;
            request_body(&mut s, &head, 1_024, Duration::ZERO);
            if head.contains("sendPhoto") {
                let body = r#"{"ok":false,"error_code":400,"description":"PHOTO_INVALID"}"#;
                let len = body.len();
                let head = format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {len}\r\n");
                let _ = write!(s, "{head}Connection: close\r\n\r\n{body}");
            } else {
                accept(&mut s, 41);
            }
        });
        let (h, _) = handler_with(&url, OutboundConfig::default());
        h.pause(true);
        let png = b"\x89PNG\r\n\x1a\n picture";
        let files = [("a.pdf", PDF), ("b.png", png.as_slice())];
        let key = "out:telegram:telegram:question:1";
        h.outbound(with_files(&dir, key, "", &files)).unwrap();
        let sent = ["sendDocument", "sendPhoto", "sendDocument"];
        assert_eq!(*lock(&methods), sent);
    }

    #[test]
    fn a_picture_refused_during_a_pause_is_not_tried_as_a_document() {
        let dir = tempfile::tempdir().unwrap();
        let (pause, paused) = std::sync::mpsc::channel::<()>();
        let (going, is_going) = std::sync::mpsc::channel::<()>();
        let (url, methods) = raw(move |mut s, head| {
            use std::io::Write;
            request_body(&mut s, &head, 1_024, Duration::ZERO);
            going.send(()).unwrap();
            paused.recv().unwrap();
            let body = r#"{"ok":false,"error_code":400,"description":"PHOTO_INVALID"}"#;
            let len = body.len();
            let head = format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {len}\r\n");
            let _ = write!(s, "{head}Connection: close\r\n\r\n{body}");
        });
        let (h, _) = handler_with(&url, OutboundConfig::default());
        let png = b"\x89PNG\r\n\x1a\n picture";
        let p = with_files(&dir, "hush-photo", "", &[("a.png", png)]);
        let e = std::thread::scope(|s| {
            let sent = s.spawn(|| h.outbound(p.clone()));
            is_going.recv().unwrap();
            h.pause(true);
            pause.send(()).unwrap();
            sent.join().unwrap().unwrap_err()
        });
        assert_eq!(e.code, code::RETRYABLE);
        assert_eq!(*lock(&methods), ["sendPhoto"]);
    }
}
