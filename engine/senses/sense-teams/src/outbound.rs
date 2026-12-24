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
    ActionName, ActionRequest, ActionResult, AttachmentRef, ComposedUi, DeliveryReceipt,
    OutboundKind, OutboundParams, RpcError, SenseHandler, TypingParams, TypingState, code, now_ms,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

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
    /// Overflow activity IDs and their text. A stall flush can precede a longer final edit.
    overflow: Vec<(String, String)>,
    /// The final text landed.
    settled: bool,
    touched_ms: u64,
    retry_not_before_ms: u64,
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
    allowed_tenants: Vec<String>,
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
            allowed_tenants: vec![],
        }
    }

    /// The tenants whose people the agent works with; with none, Teams is an open channel.
    pub fn with_allowed_tenants(mut self, tenants: Vec<String>) -> Self {
        self.allowed_tenants = tenants;
        self
    }

    /// Whether the sender of an inbound belongs to an allowed tenant. A one-on-one chat is its
    /// tenant's own. A group chat or channel can hold people from anywhere, so there Teams is
    /// asked for the sender's own tenant; guests and anonymous people are outsiders whatever
    /// tenant they are shown under.
    fn knows(&self, args: &Value) -> Result<bool, RpcError> {
        let allowed = |tenant: &Value| {
            tenant.as_str().is_some_and(|t| {
                self.allowed_tenants
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(t))
            })
        };
        let meta = &args["transport_meta"];
        if !allowed(&meta["tenant_id"]) {
            return Ok(false);
        }
        if meta["conversation_type"] == "personal" {
            return Ok(true);
        }
        let conv_id = args["conversation_id"].as_str().unwrap_or_default();
        let (Some(conv), Some(id)) = (
            self.hub.conversation(conv_id),
            meta["member_id"].as_str().filter(|id| !id.is_empty()),
        ) else {
            return Ok(false);
        };
        let member = self.api.member(conv_id, &conv, id)?;
        let outsider = member["userRole"].as_str().is_some_and(|role| {
            ["guest", "anonymous"]
                .iter()
                .any(|r| r.eq_ignore_ascii_case(role))
        });
        Ok(allowed(&member["tenantId"]) && !outsider)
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
        let reply_to = reply_target(p);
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
        let reply_to = reply_target(p);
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
            overflow: Vec::new(),
            settled: false,
            touched_ms: now,
            retry_not_before_ms: 0,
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
        // Always tried, even inside a backoff window: the host owns the retry budget, and sends
        // the text whole as a new message if this edit never lands.
        if let Err(e) = self.settle(&mut s) {
            // The host has it now: it retries, or sends the text whole as a new message, so
            // no later flush (at shutdown) may edit this stream to the full text as well.
            s.settled = true;
            return Err(e);
        }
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

    /// One attempt to make a finished stream's final text land. A failure goes back to the
    /// caller; the host retries it.
    fn settle(&self, s: &mut Stream) -> Result<(), RpcError> {
        let result = self.reconcile(s);
        match &result {
            Ok(()) => {
                s.settled = true;
                s.retry_not_before_ms = 0;
            }
            Err(e) => emit(
                self.telemetry.as_ref(),
                "stream_flush_failed",
                Level::Warn,
                &[
                    ("code", e.code.into()),
                    (
                        "http_status",
                        e.data
                            .as_ref()
                            .and_then(|d| d.get("http_status"))
                            .cloned()
                            .unwrap_or(Value::Null),
                    ),
                ],
            ),
        }
        result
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
        for (idx, part) in parts.iter().enumerate().skip(1) {
            let attach_card = ui.is_some() && !s.card_sent && idx + 1 == parts.len();
            let existing = s.overflow.get_mut(idx - 1);
            if !attach_card && existing.as_ref().is_some_and(|(_, shown)| shown == part) {
                continue;
            }
            let activity = with_card(
                BotApi::message_activity(&s.conv_id, &s.conv, part, s.reply_to.as_deref(), vec![]),
                ui.as_ref().filter(|_| attach_card),
            );
            if let Some((id, shown)) = existing {
                self.api
                    .update_activity(&s.conv_id, &s.conv, id, activity)?;
                shown.clone_from(part);
            } else {
                let id = self
                    .api
                    .send(&s.conv_id, &s.conv, s.reply_to.as_deref(), &activity)?;
                s.overflow.push((id, part.clone()));
            }
            s.card_sent |= attach_card;
        }
        Ok(())
    }

    /// Background upkeep: flushes streams the host stopped feeding (once; the host's final
    /// still comes), refreshes typing indicators and drops old finished streams. Safe to call
    /// as often as every second.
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
                    let _ = self.settle(&mut s);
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
                let _ = self.settle(&mut s);
            }
        }
    }
}

/// `activity` carrying `ui` as its Adaptive Card, with a one-line `summary` of it.
fn with_card(mut activity: Value, ui: Option<&ComposedUi>) -> Value {
    if let Some(ui) = ui {
        activity["attachments"] = json!([card_attachment(ui)]);
        activity["summary"] = Value::from(summary(ui));
    }
    activity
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
    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        if req.action != ActionName::PersonVouch {
            let e = RpcError::new(code::UNSUPPORTED, "action not supported by sense-teams");
            return ActionResult::error(&req.request_id, e);
        }
        match self.knows(&req.args) {
            Ok(known) => ActionResult::ok(&req.request_id, json!({"known": known})),
            Err(e) => {
                emit(
                    self.telemetry.as_ref(),
                    "member_lookup_failed",
                    Level::Warn,
                    &[("error", e.message.clone().into())],
                );
                ActionResult::error(&req.request_id, e)
            }
        }
    }

    fn probe(&self) -> Result<String, RpcError> {
        self.api
            .refresh_credential()
            .map(|()| "bot credential refreshed OK".to_string())
            .map_err(|e| {
                RpcError::new(
                    code::RETRYABLE,
                    format!("bot credential refresh failed: {e}"),
                )
            })
    }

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

/// The activity a post answers. A channel post goes in its thread, under the thread's root; a
/// chat message answers the message the agent named, else goes out top-level.
fn reply_target(p: &OutboundParams) -> Option<String> {
    p.thread_id.clone().or_else(|| p.in_reply_to.clone())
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

    /// Tokens that count invalidations and fail once told to.
    #[derive(Default)]
    struct Flaky {
        invalidated: std::sync::atomic::AtomicUsize,
        fail: std::sync::atomic::AtomicBool,
    }

    impl crate::token::TokenProvider for Flaky {
        fn token(&self) -> Result<String, String> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                Err("token endpoint answered 401".into())
            } else {
                Ok("t".into())
            }
        }
        fn invalidate(&self) {
            self.invalidated
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// `doctor --probe`: a fresh token, past the cache, proves the bot's credential.
    #[test]
    fn a_probe_refreshes_the_bot_credential_past_its_cache() {
        let tokens = Arc::new(Flaky::default());
        let h = TeamsHandler::new(
            Arc::new(Hub::new()),
            Arc::new(BotApi::new(tokens.clone(), true)),
            OutboundConfig::default(),
            Arc::new(NullSink),
            Arc::new(ShutdownSignal::default()),
        );
        assert_eq!(h.probe().unwrap(), "bot credential refreshed OK");
        assert_eq!(
            tokens.invalidated.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        tokens.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let e = h.probe().unwrap_err();
        assert_eq!(
            e.message,
            "bot credential refresh failed: token endpoint answered 401"
        );
    }

    fn params(kind: OutboundKind, key: &str, ui: Option<ComposedUi>) -> OutboundParams {
        OutboundParams {
            in_reply_to: None,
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
    fn an_approval_card_is_drawn_with_its_signed_buttons() {
        let approval = approval();
        let activity = sent(approval.clone());
        assert_eq!(activity["attachments"][0], card_attachment(&approval));
        assert_eq!(
            activity["attachments"][0]["content"]["actions"][1]["data"],
            json!({"action_id": "deny", "approval_digest": "dg1", "decision": "denied"})
        );
    }
}
