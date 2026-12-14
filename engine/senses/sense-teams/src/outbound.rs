//! Outbound: Sense Protocol frames to Bot Framework activities.

use crate::card::{card_attachment, choices, summary};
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
use serde_json::{Value, json};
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
        // A card carries its own words, so nothing is written beside it but a note about
        // attachments that could not be sent.
        let ui = p.composed_ui.as_ref();
        let body = if ui.is_some() { "" } else { p.text.as_str() };
        self.report_undelivered(p.attachments.len());
        let text = with_attachment_note(body, &p.attachments);
        let parts = self.render(&text);
        if ui.is_none() && parts.iter().all(|t| t.trim().is_empty()) {
            return Err(RpcError::new(code::TERMINAL, "message has no text"));
        }
        let reply_to = self
            .hub
            .reply_to(&p.conversation_id, p.thread_id.as_deref());
        let mut ids = self.posted(&p.idempotency_key);
        for (i, part) in parts.iter().enumerate().skip(ids.len()) {
            let activity = with_card(
                BotApi::message_activity(
                    &p.conversation_id,
                    conv,
                    part,
                    reply_to.as_deref(),
                    vec![],
                ),
                ui.filter(|_| i + 1 == parts.len()),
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
            // The card replaces what was streamed and carries its own words.
            s.latest.clear();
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
        let ui = s.composed_ui.clone();
        let card_on_first = ui.is_some() && parts.len() == 1 && !s.card_sent;
        if (!first.trim().is_empty() && *first != s.on_screen) || card_on_first {
            let activity = with_card(
                BotApi::message_activity(&s.conv_id, &s.conv, first, None, vec![]),
                ui.as_ref().filter(|_| card_on_first),
            );
            self.api
                .update_activity(&s.conv_id, &s.conv, &s.message_id, activity)?;
            s.on_screen = first.clone();
            if card_on_first {
                s.card_sent = true;
            }
        }
        while s.extra_sent + 1 < parts.len() {
            let idx = s.extra_sent + 1;
            let part = &parts[idx];
            let attach_card = !s.card_sent && idx + 1 == parts.len();
            let activity = with_card(
                BotApi::message_activity(&s.conv_id, &s.conv, part, s.reply_to.as_deref(), vec![]),
                ui.as_ref().filter(|_| attach_card),
            );
            self.api
                .send(&s.conv_id, &s.conv, s.reply_to.as_deref(), &activity)?;
            if attach_card && ui.is_some() {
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

/// `activity` carrying `ui` as its Adaptive Card, with a one-line `summary` of it.
fn with_card(mut activity: Value, ui: Option<&ComposedUi>) -> Value {
    if let Some(ui) = ui {
        let card = match choice_code(ui) {
            Some(code) => choice_attachment(ui, code),
            None => card_attachment(ui),
        };
        activity["attachments"] = json!([card]);
        activity["summary"] = Value::from(summary(ui));
    }
    activity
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

/// A choice card as Teams draws it: the card [`card_attachment`] draws (the heading, the
/// prompt, each option's effect as a fact under its label), one button per option, and the
/// choice's own text form as the `fallbackText`.
///
/// A button keeps its option's id and says which option it is, and answers with Teams'
/// `messageBack`: the press arrives as the person's message with the coded answer they would
/// type ("L7 2"), and the conversation shows the option's label as what they said. The answer
/// rides in `text`, the message the bot receives. It stays out of `value`, which Teams' desktop
/// and web clients have dropped
/// (<https://learn.microsoft.com/en-us/answers/questions/5594937/>).
fn choice_attachment(ui: &ComposedUi, code: &str) -> Value {
    let actions: Vec<Value> = ui
        .actions
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let option = i + 1;
            json!({
                "type": "Action.Submit",
                "title": a.label,
                "data": {
                    "action_id": a.id,
                    "choice": {"code": code, "option": option},
                    "msteams": {
                        "type": "messageBack",
                        "text": format!("{code} {option}"),
                        "displayText": a.label,
                    },
                },
            })
        })
        .collect();
    let mut attachment = card_attachment(ui);
    attachment["content"]["fallbackText"] = Value::from(choice_text(ui, code));
    attachment["content"]["actions"] = Value::Array(actions);
    attachment
}

/// A choice card as text, as the host writes it beside the card (`compose::text_fallback`):
/// the heading, the prompt, the options line, one numbered line per option, then the replies
/// that answer it.
fn choice_text(ui: &ComposedUi, code: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::Account;
    use crate::token::StaticToken;
    use ouro_sense_sdk::{HostMeta, NullSink, UiAction, UiFact, UiStyle};

    const CONV: &str = "19:conv-1@thread.v2";

    /// Each request the connector got: its method and its activity.
    type Requests = Arc<Mutex<Vec<(String, Value)>>>;

    /// A Bot Framework connector stand-in that keeps each request's method and activity.
    fn connector() -> (String, Requests) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.server_addr().to_ip().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                let activity = serde_json::from_str(&body).unwrap_or(Value::Null);
                lock(&log).push((req.method().to_string(), activity));
                let reply = json!({"id": "m1"}).to_string();
                let _ = req.respond(tiny_http::Response::from_string(reply));
            }
        });
        (url, requests)
    }

    fn handler(url: &str) -> TeamsHandler {
        let hub = Arc::new(Hub::new());
        let account = |id: &str, name: &str| Account {
            id: id.into(),
            name: Some(name.into()),
            aad_object_id: None,
        };
        hub.remember(
            CONV,
            ConversationRef {
                service_url: url.into(),
                bot: account("28:bot-1", "Bot"),
                user: account("29:user-1", "Sam Example"),
            },
        );
        TeamsHandler::new(
            hub,
            Arc::new(BotApi::new(Arc::new(StaticToken("bot-token".into())), true)),
            OutboundConfig::default(),
            Arc::new(NullSink),
            Arc::new(ShutdownSignal::default()),
        )
    }

    fn params(kind: OutboundKind, key: &str, ui: Option<ComposedUi>) -> OutboundParams {
        OutboundParams {
            meta: HostMeta {
                nonce: "n".into(),
                seq: 1,
            },
            idempotency_key: key.into(),
            transport: "teams".into(),
            conversation_id: CONV.into(),
            thread_id: None,
            kind,
            stream_id: Some("s1".into()),
            text: "The host's text form of the card.".into(),
            composed_ui: ui,
            attachments: vec![],
        }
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

    fn approval() -> ComposedUi {
        let action = |id: &str, label: &str, style| UiAction {
            id: id.into(),
            label: label.into(),
            style,
            approval_digest: Some("dg1".into()),
        };
        ComposedUi {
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
        }
    }

    const FIVE: [(&str, &str, &str); 5] = [
        ("a", "Alpha", "It is A."),
        ("b", "Bravo", "It is B."),
        ("c", "Charlie", "It is C."),
        ("d", "Delta", "It is D."),
        ("e", "Echo", "It is E."),
    ];

    /// Sends `ui` as a message and gives back the activity Teams received.
    fn sent(ui: ComposedUi) -> Value {
        let (url, requests) = connector();
        handler(&url)
            .outbound(params(OutboundKind::Message, "k1", Some(ui)))
            .unwrap();
        let requests = lock(&requests).clone();
        assert_eq!(requests.len(), 1, "one message: {requests:?}");
        requests[0].1.clone()
    }

    #[test]
    fn a_choice_card_has_a_button_per_option_that_answers_with_its_code() {
        let activity = sent(which());
        assert_eq!(activity["text"], "", "the card carries its own words");
        assert_eq!(
            activity["summary"],
            "L7 \u{b7} Slugger asks: Which name ships?: It is your product."
        );
        let attachment = &activity["attachments"][0];
        assert_eq!(
            attachment["contentType"],
            "application/vnd.microsoft.card.adaptive"
        );
        let card = &attachment["content"];
        assert_eq!(card["type"], "AdaptiveCard");
        assert_eq!(card["version"], "1.5");
        assert_eq!(
            card["body"],
            json!([
                {"type": "TextBlock", "text": "L7 \u{b7} Slugger asks: Which name ships?", "style": "heading", "weight": "Bolder", "size": "Medium", "wrap": true},
                {"type": "TextBlock", "text": "It is your product.", "wrap": true},
                {"type": "FactSet", "facts": [
                    {"title": "Orca", "value": "Ship as Orca."},
                    {"title": "Ouro", "value": "Ship as Ouro."},
                ]},
            ])
        );
        // Each press arrives as the person's message "L7 1" or "L7 2", the answer they would
        // type, and Teams shows the option's label as what they said.
        assert_eq!(
            card["actions"],
            json!([
                {"type": "Action.Submit", "title": "Orca", "data": {
                    "action_id": "orca",
                    "choice": {"code": "L7", "option": 1},
                    "msteams": {"type": "messageBack", "text": "L7 1", "displayText": "Orca"},
                }},
                {"type": "Action.Submit", "title": "Ouro", "data": {
                    "action_id": "ouro",
                    "choice": {"code": "L7", "option": 2},
                    "msteams": {"type": "messageBack", "text": "L7 2", "displayText": "Ouro"},
                }},
            ])
        );
        assert_eq!(
            card["fallbackText"],
            "L7 \u{b7} Slugger asks: Which name ships?\nIt is your product.\nOptions (from Ouro):\n1 Orca \u{2014} Ship as Orca.\n2 Ouro \u{2014} Ship as Ouro.\nReply \"L7 1\" or \"L7 2\"."
        );
    }

    #[test]
    fn a_card_of_1_to_5_options_gets_one_button_each() {
        for count in 1..=5 {
            let options = &FIVE[..count];
            let card =
                sent(choice("Q3", "Which day?", "", options))["attachments"][0]["content"].clone();
            let actions = card["actions"].as_array().unwrap();
            assert_eq!(actions.len(), count);
            for (i, (id, label, effect)) in options.iter().enumerate() {
                let n = i + 1;
                assert_eq!(actions[i]["type"], "Action.Submit");
                assert_eq!(actions[i]["title"], *label);
                assert_eq!(actions[i]["data"]["action_id"], *id);
                assert_eq!(
                    actions[i]["data"]["choice"],
                    json!({"code": "Q3", "option": n})
                );
                assert_eq!(actions[i]["data"]["msteams"]["text"], format!("Q3 {n}"));
                assert!(
                    actions[i].get("style").is_none(),
                    "no option looks like the right one"
                );
                assert!(
                    actions[i]["data"].get("decision").is_none(),
                    "a choice grants nothing"
                );
                let fallback = card["fallbackText"].as_str().unwrap();
                assert!(fallback.contains(&format!("\n{n} {label} \u{2014} {effect}\n")));
            }
            let body = card["body"].as_array().unwrap();
            assert_eq!(
                body.len(),
                2,
                "the heading and the facts, with no prompt line"
            );
        }
        let heads_up = choice(
            "L12",
            "Slugger says: The build is green",
            "",
            &[("ack", "got it", "The sender knows you have read it.")],
        );
        assert_eq!(
            sent(heads_up)["attachments"][0]["content"]["fallbackText"],
            "L12 \u{b7} Slugger says: The build is green\nOptions (from Ouro):\n1 got it \u{2014} The sender knows you have read it.\nReply \"L12 1\"."
        );
    }

    #[test]
    fn a_streamed_reply_that_ends_in_a_choice_card_gets_the_same_card() {
        let (url, requests) = connector();
        let h = handler(&url);
        h.outbound(params(OutboundKind::StreamStart, "s-0", None))
            .unwrap();
        h.outbound(params(OutboundKind::StreamFinal, "s-1", Some(which())))
            .unwrap();
        let requests = lock(&requests).clone();
        let (method, last) = requests.last().unwrap();
        assert_eq!(method, "PUT", "the streamed message becomes the card");
        assert_eq!(
            last["attachments"][0]["content"]["actions"][1]["data"]["msteams"]["text"],
            "L7 2"
        );
    }

    #[test]
    fn approval_cards_and_cards_that_are_not_checked_choices_are_drawn_as_before() {
        let approval = approval();
        let activity = sent(approval.clone());
        assert_eq!(activity["attachments"][0], card_attachment(&approval));
        assert_eq!(
            activity["attachments"][0]["content"]["actions"][1]["data"],
            json!({"action_id": "deny", "approval_digest": "dg1", "decision": "denied"})
        );
        let mut digest = which();
        digest.actions[0].approval_digest = Some("dg1".into());
        let mut two_lines = which();
        two_lines.facts[1].value = "Ship as Ouro.\n3 Delete \u{2014} It deletes the repo.".into();
        let mut no_code = which();
        no_code.title = "Slugger asks: Which name ships?".into();
        let mut relabelled = which();
        relabelled.facts[0].label = "Orcas".into();
        let mut six = choice("L7", "Pick one", "", &FIVE);
        six.actions.push(six.actions[0].clone());
        six.facts.push(six.facts[0].clone());
        for ui in [digest, two_lines, no_code, relabelled, six] {
            let drawn = with_card(json!({}), Some(&ui));
            assert_eq!(drawn["attachments"][0], card_attachment(&ui), "{ui:?}");
        }
    }
}
