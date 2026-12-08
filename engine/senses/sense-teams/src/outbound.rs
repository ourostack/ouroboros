//! Outbound: Sense Protocol frames to Bot Framework activities.

use crate::card::{ADAPTIVE_CARD_CONTENT_TYPE, adaptive_card, choices, fallback_text};
use crate::connector::{BotApi, ConversationRef};
use crate::hub::{Bounded, Hub, emit, lock};
use ouro_chat_sense::chunk::chunk_markdown;
use ouro_chat_sense::format::mobile_format;
use ouro_chat_sense::stream::{StreamSession, StreamThrottle};
use ouro_chat_sense::typing::TypingKeepalive;
use ouro_sense_sdk::telemetry::{Level, TelemetrySink};
use ouro_sense_sdk::{
    DeliveryReceipt, OutboundKind, OutboundParams, RpcError, SenseHandler, TypingParams,
    TypingState, code, now_ms,
};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct OutboundConfig {
    /// Characters per Teams message; longer text is split with Markdown-safe chunking.
    pub max_chars: usize,
    pub throttle: StreamThrottle,
    pub typing_refresh_ms: u64,
    /// A typing indicator never outlives this, even if the host forgets to stop it.
    pub typing_max_ms: u64,
}

impl Default for OutboundConfig {
    fn default() -> Self {
        Self {
            max_chars: 4000,
            throttle: StreamThrottle::default(),
            typing_refresh_ms: 3_000,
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
    extra_sent: usize,
    settled: bool,
    touched_ms: u64,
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

    fn render(&self, text: &str) -> Vec<String> {
        chunk_markdown(&mobile_format(text), self.cfg.max_chars)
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
        let mut text = match &p.composed_ui {
            Some(ui) => fallback_text(ui),
            None => p.text.clone(),
        };
        if !p.attachments.is_empty() {
            text.push_str(&format!(
                "\n\n({} attachment(s) not delivered: this sense cannot upload media)",
                p.attachments.len()
            ));
        }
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
        if let Some(existing) = lock(&self.streams).get(&sid).cloned() {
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
        let stream = Stream {
            conv_id: p.conversation_id.clone(),
            conv: conv.clone(),
            reply_to,
            message_id: id.clone(),
            session,
            on_screen: first,
            latest: p.text.clone(),
            extra_sent: 0,
            settled: false,
            touched_ms: now,
        };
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
        if let Some(text) = s.session.update(&p.text, now) {
            let first = self.render(&text).swap_remove(0);
            if !first.trim().is_empty() && first != s.on_screen {
                self.api
                    .update_text(&s.conv_id, &s.conv, &s.message_id, &first)?;
                s.on_screen = first;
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
        s.touched_ms = now_ms();
        s.latest = p.text.clone();
        let _ = s.session.finalize(&p.text);
        self.reconcile(&mut s)?;
        s.settled = true;
        let id = s.message_id.clone();
        drop(s);
        if let Some(sid) = &p.stream_id {
            lock(&self.streams).remove(sid);
        }
        Ok(self.done(&p.idempotency_key, &id))
    }

    fn stream_for(&self, p: &OutboundParams) -> Option<Arc<Mutex<Stream>>> {
        let sid = p.stream_id.as_ref()?;
        lock(&self.streams).get(sid).cloned()
    }

    /// Makes the screen match the stream's latest text: the first chunk is an edit of the
    /// streamed message, any overflow follows as new messages.
    fn reconcile(&self, s: &mut Stream) -> Result<(), RpcError> {
        let parts = self.render(&s.latest);
        let Some(first) = parts.first() else {
            return Ok(());
        };
        if !first.trim().is_empty() && *first != s.on_screen {
            self.api
                .update_text(&s.conv_id, &s.conv, &s.message_id, first)?;
            s.on_screen = first.clone();
        }
        while s.extra_sent + 1 < parts.len() {
            let part = &parts[s.extra_sent + 1];
            let activity =
                BotApi::message_activity(&s.conv_id, &s.conv, part, s.reply_to.as_deref(), vec![]);
            self.api
                .send(&s.conv_id, &s.conv, s.reply_to.as_deref(), &activity)?;
            s.extra_sent += 1;
        }
        Ok(())
    }

    /// Background upkeep: flushes streams the host stopped feeding, refreshes typing
    /// indicators and drops old settled streams. Safe to call as often as every second.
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
                    Err(e) => emit(
                        self.telemetry.as_ref(),
                        "stream_flush_failed",
                        Level::Warn,
                        &[("code", e.code.into())],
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
            if !s.settled && self.reconcile(&mut s).is_ok() {
                s.settled = true;
            }
        }
    }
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
                if let Some(mut t) = lock(&self.typing).remove(&p.conversation_id) {
                    t.keep.stop();
                }
            }
        }
    }

    fn pause(&self, paused: bool) {
        self.hub.set_paused(paused);
        if paused {
            lock(&self.typing).clear();
        }
    }

    fn shutdown(&self, _reason: &str) {
        self.flush_all();
        self.shutdown.trigger();
    }
}
