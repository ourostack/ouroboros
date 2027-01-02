//! Outbound: Sense Protocol frames to Bot Framework activities.

use crate::card::{card_attachment, choices, summary};
use crate::connector::{BotApi, ConversationRef, retry_after_ms, unconfirmed};
use crate::health::SendHealth;
use crate::hub::{Hub, StoredConversationRef, emit, lock};
use crate::ledger::{Delivery, Ledger};
use crate::markdown::{DEFAULT_TEAMS_MAX_BYTES, chunk_teams_markdown};
use crate::picture;
use ouro_chat_sense::typing::TypingKeepalive;
use ouro_sense_sdk::telemetry::{Level, TelemetrySink};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, AttachmentRef, ComposedUi, DeliveryReceipt,
    OutboundKind, OutboundParams, RpcError, SenseHandler, TakeOverParams, TypingParams,
    TypingState, code, now_ms,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const MAX_STREAM_RETRY_BACKOFF_MS: u64 = 30_000;
/// How long a closed stream is remembered, so a late final for it edits instead of reposting.
const SETTLED_STREAM_RETENTION_MS: u64 = 600_000;
/// How long after the host's last word this sense may still close a stream by itself. Another copy
/// of the agent takes over 3 minutes after this machine's last note at the soonest, and the host
/// shows words only within a minute of one.
const CLOSE_WITHIN_MS: u64 = 120_000;
/// Attachments named one by one in a "not delivered" note; the rest are counted.
const MAX_LISTED_ATTACHMENTS: usize = 10;
const MAX_ATTACHMENT_LABEL_CHARS: usize = 80;
/// Marks a kept reason among message ids, which never start with a space.
const REFUSED: &str = " ";

#[derive(Debug, Clone)]
pub struct OutboundConfig {
    /// Characters per Teams message; longer text is split with Markdown-safe chunking.
    pub max_chars: usize,
    /// UTF-8 bytes per Teams message; keeps payloads safely under Teams' ~28 KB activity limit.
    pub max_bytes: usize,
    /// The least time between two pieces of one streamed message.
    pub stream_every_ms: u64,
    /// A streamed message nobody has written to for this long is closed with what it says.
    pub stream_stall_ms: u64,
    pub typing_refresh_ms: u64,
    /// A typing indicator never outlives this, even if the host forgets to stop it.
    pub typing_max_ms: u64,
}

impl Default for OutboundConfig {
    fn default() -> Self {
        Self {
            max_chars: 4000,
            max_bytes: DEFAULT_TEAMS_MAX_BYTES,
            // Teams takes one request a second per stream (its "Stream agent messages" page).
            stream_every_ms: 1_000,
            stream_stall_ms: 15_000,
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

/// One message shown as it is written. Teams opens it on the first piece, takes the whole text so
/// far with each later one, and closes it with an ordinary message under the same id.
struct Stream {
    /// The host's name for it.
    sid: String,
    conv_id: String,
    conv: ConversationRef,
    thread_id: Option<String>,
    /// What Teams calls the stream and then the message; `None` until the first piece lands.
    message_id: Option<String>,
    /// First words Teams may have shown without returning a stream id.
    uncertain_open: Option<String>,
    /// Pieces Teams took.
    pieces: u64,
    on_screen: String,
    latest: String,
    /// Teams ended the stream, so only an edit changes the message now.
    closed: bool,
    /// Teams refused a piece, so it is sent no more of them, only the final.
    refused: bool,
    /// The host has sent the final, and owns what becomes of it.
    finished: bool,
    fed_ms: u64,
    next_ms: u64,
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
    ledger: Mutex<Ledger>,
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
        let ledger = Mutex::new(Ledger::open(None, Arc::clone(&telemetry)));
        Self {
            hub,
            api,
            cfg,
            telemetry,
            shutdown,
            ledger,
            streams: Mutex::new(HashMap::new()),
            typing: Mutex::new(HashMap::new()),
            allowed_tenants: vec![],
        }
    }

    /// Keeps what was sent in `path`, so a sense that restarts does not send it again.
    pub fn with_deliveries_file(mut self, path: Option<PathBuf>) -> Self {
        self.ledger = Mutex::new(Ledger::open(path, Arc::clone(&self.telemetry)));
        self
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

    /// Everybody in a chat but the agent, as Teams lists them now. A channel's list can leave out
    /// people it is shared with, so a channel has no answer.
    fn people(&self, conv_id: &str) -> Result<Value, RpcError> {
        let no = |why: &str| RpcError::new(code::TERMINAL, why);
        if conv_id.contains("@thread.") && !conv_id.ends_with("@thread.v2") {
            return Err(no("Teams doesn't list everyone who reads a channel"));
        }
        let conv = (self.hub.conversation(conv_id))
            .ok_or_else(|| no("nobody has written in this conversation yet"))?;
        let members = self.api.members(conv_id, &conv)?;
        let others = members.iter().filter(|m| m["id"] != conv.bot.id.as_str());
        let people: Vec<Value> = others
            .map(|m| {
                let account = [&m["aadObjectId"], &m["objectId"], &m["id"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                    .find(|id| !id.trim().is_empty());
                json!({"account": account, "name": m["name"], "tenant_id": m["tenantId"]})
            })
            .collect();
        Ok(json!({"people": people}))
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

    /// Stops all active typing keepalives (used on disconnect and shutdown).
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

    /// A streamed message is split only where Teams' size limit is, never at `max_chars`: a split
    /// would take back words already on screen.
    fn render_streamed(&self, text: &str) -> Vec<String> {
        chunk_teams_markdown(text, usize::MAX, self.cfg.max_bytes)
    }

    fn receipt(ids: &[String]) -> DeliveryReceipt {
        DeliveryReceipt {
            external_message_id: ids.first().cloned().unwrap_or_default(),
            delivered_at: now_ms(),
            other_message_ids: ids.iter().skip(1).cloned().collect(),
        }
    }

    fn cached(&self, key: &str) -> Option<DeliveryReceipt> {
        match lock(&self.ledger).delivery(key) {
            Some(Delivery::Done(r)) => Some(r.clone()),
            _ => None,
        }
    }

    /// `err`, which refuses the message `p`, saying whether any try at it may have posted something.
    fn refused(&self, p: &OutboundParams, err: RpcError) -> RpcError {
        if self.nothing_of(p) {
            err.nothing_sent()
        } else {
            err.may_have_arrived()
        }
    }

    /// Whether Teams certainly has neither words nor pictures of `p`.
    fn nothing_of(&self, p: &OutboundParams) -> bool {
        self.nothing_posted(&p.idempotency_key) && self.nothing_posted(&pictures_key(p))
    }

    /// Whether Teams certainly has nothing of what is kept under `key`.
    fn nothing_posted(&self, key: &str) -> bool {
        match lock(&self.ledger).delivery(key) {
            None => true,
            Some(Delivery::Partial(ids)) => ids.is_empty(),
            Some(_) => false,
        }
    }

    fn posted(&self, key: &str) -> Vec<String> {
        match lock(&self.ledger).delivery(key) {
            Some(Delivery::Partial(ids) | Delivery::Sending(ids)) => ids.clone(),
            _ => Vec::new(),
        }
    }

    fn store(&self, key: &str, d: Delivery) {
        lock(&self.ledger).record(key, d);
    }

    fn done(&self, key: &str, message_ids: &[String]) -> DeliveryReceipt {
        let r = Self::receipt(message_ids);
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
        // Made before the words go, so the note under them can name what isn't coming.
        let pictures: Vec<Result<Value, String>> = (p.attachments.iter())
            .map(|a| match ui {
                Some(_) => Err("a card goes out alone".into()),
                None => picture::inline(a),
            })
            .collect();
        let undelivered: Vec<_> = (p.attachments.iter().zip(&pictures))
            .filter(|(_, picture)| picture.is_err())
            .map(|(a, _)| a.clone())
            .collect();
        self.report_undelivered(undelivered.len());
        let text = with_attachment_note(body, &undelivered);
        let parts = self.render(&text);
        let words = ui.is_some() || parts.iter().any(|t| !t.trim().is_empty());
        if !words && pictures.is_empty() {
            let err = RpcError::new(code::TERMINAL, "message has no text");
            return Err(self.refused(p, err));
        }
        let mut receipt = None;
        if words {
            // With attachments, an earlier try may have got the words there and no further.
            receipt = match self.cached(&p.idempotency_key) {
                None => Some(self.post_parts(p, conv, &parts, ui)?),
                there => there,
            };
        }
        self.stop_typing(&p.conversation_id);
        if let Some(ui) = &p.composed_ui {
            let options = choices(ui);
            if options.iter().any(Option::is_some) {
                self.hub.offer_options(&p.conversation_id, options);
            }
        }
        match receipt {
            Some(receipt) if pictures.is_empty() => Ok(receipt),
            receipt => self.post_pictures(p, conv, &pictures, receipt),
        }
    }

    /// Posts `pictures`, one for each attachment of `p`, each as a message of its own, once the
    /// words are there. When one doesn't arrive the answer is an error that says what did, so the
    /// agent neither thinks it was seen nor sends the rest again.
    fn post_pictures(
        &self,
        p: &OutboundParams,
        conv: &ConversationRef,
        pictures: &[Result<Value, String>],
        words: Option<DeliveryReceipt>,
    ) -> Result<DeliveryReceipt, RpcError> {
        let reply_to = reply_target(p);
        let key = pictures_key(p);
        // What became of each attachment so far: its message's id, or why it won't come.
        let mut ends = self.posted(&key);
        if matches!(
            lock(&self.ledger).delivery(&key),
            Some(Delivery::Sending(_))
        ) {
            return Err(unconfirmed());
        }
        let mut lost = None;
        for picture in pictures.iter().skip(ends.len()) {
            let end = match picture {
                Err(why) => format!("{REFUSED}{why}"),
                Ok(picture) => {
                    let mut activity = BotApi::message_activity(
                        &p.conversation_id,
                        conv,
                        "",
                        reply_to.as_deref(),
                        vec![picture.clone()],
                    );
                    // Named for a client that lists or announces it without drawing it.
                    activity["summary"] = picture["name"].clone();
                    self.store(&key, Delivery::Sending(ends.clone()));
                    let sent =
                        self.api
                            .send(&p.conversation_id, conv, reply_to.as_deref(), &activity);
                    match sent {
                        Ok(id) => id,
                        Err(e) if e.code == code::TERMINAL => format!("{REFUSED}{}", e.message),
                        Err(e) => {
                            if e.code != code::UNCONFIRMED {
                                self.store(&key, Delivery::Partial(ends.clone()));
                            }
                            lost = Some(e);
                            break;
                        }
                    }
                }
            };
            ends.push(end);
            self.store(&key, Delivery::Partial(ends.clone()));
        }
        if lost.is_none() && !ends.iter().any(|end| end.starts_with(REFUSED)) {
            let words = words
                .into_iter()
                .flat_map(|r| std::iter::once(r.external_message_id).chain(r.other_message_ids));
            let ids: Vec<String> = words.chain(ends).collect();
            return Ok(self.done(&key, &ids));
        }
        let mut said = match words {
            Some(_) => "The text arrived.".to_string(),
            None => String::new(),
        };
        for (i, a) in p.attachments.iter().enumerate() {
            let name = one_line(a.name.as_deref().unwrap_or_default())
                .unwrap_or_else(|| format!("attachment {}", i + 1));
            let end = match (ends.get(i), &lost) {
                (Some(end), _) => match end.strip_prefix(REFUSED) {
                    Some(why) => format!("didn't arrive: {why}"),
                    None => "arrived".into(),
                },
                (None, Some(e)) if i == ends.len() => {
                    format!("didn't get an answer: {}", e.message)
                }
                _ => "wasn't tried".into(),
            };
            said.push_str(&format!(" `{name}` {end}."));
        }
        said.push_str(" Don't send again what arrived.");
        let mut err = lost.unwrap_or_else(|| RpcError::new(code::TERMINAL, ""));
        err.message = said.trim_start().into();
        err.data = Some(json!({"partial": true}));
        Err(err)
    }

    /// A lost answer leaves the same `Sending` record as a restart mid-post. Only a card goes
    /// out again in doubt: one shown twice still works, one missing leaves nothing to answer.
    fn post_parts(
        &self,
        p: &OutboundParams,
        conv: &ConversationRef,
        parts: &[String],
        ui: Option<&ComposedUi>,
    ) -> Result<DeliveryReceipt, RpcError> {
        let reply_to = reply_target(p);
        let key = p.idempotency_key.as_str();
        let card_at = |i: usize| ui.filter(|_| i + 1 == parts.len());
        let mut ids = self.posted(key);
        let nothing_before = self.nothing_of(p);
        let in_doubt = matches!(lock(&self.ledger).delivery(key), Some(Delivery::Sending(_)));
        if in_doubt && card_at(ids.len()).is_none() {
            return Err(unconfirmed());
        }
        for (i, part) in parts.iter().enumerate().skip(ids.len()) {
            let card = card_at(i);
            let activity = with_card(
                BotApi::message_activity(
                    &p.conversation_id,
                    conv,
                    part,
                    reply_to.as_deref(),
                    vec![],
                ),
                card,
            );
            self.store(key, Delivery::Sending(ids.clone()));
            match self
                .api
                .send(&p.conversation_id, conv, reply_to.as_deref(), &activity)
            {
                Ok(id) => ids.push(id),
                Err(err) if err.code == code::UNCONFIRMED && card.is_none() => return Err(err),
                Err(mut err) => {
                    let unsure = err.code == code::UNCONFIRMED;
                    if unsure {
                        err.code = code::RETRYABLE;
                    }
                    let nothing_there = ids.is_empty() && nothing_before && !unsure;
                    // A card that may be there leaves its `Sending` record, so that no later
                    // refusal says nothing was sent.
                    if nothing_there || !ids.is_empty() {
                        self.store(key, Delivery::Partial(ids));
                    }
                    err = match nothing_there {
                        true => err.nothing_sent(),
                        false => err.may_have_arrived(),
                    };
                    return Err(err);
                }
            }
            if i + 1 < parts.len() {
                self.store(key, Delivery::Partial(ids.clone()));
            }
        }
        Ok(self.done(key, &ids))
    }

    /// Takes the text so far. The first words go out at once; the rest from [`Self::tick`], so a
    /// slow answer from Teams never holds up the turn that is writing.
    fn stream_text(
        &self,
        p: &OutboundParams,
        conv: &ConversationRef,
    ) -> Result<DeliveryReceipt, RpcError> {
        let sid = (p.stream_id.as_ref())
            .ok_or_else(|| RpcError::new(code::TERMINAL, "a stream needs a stream_id"))?;
        let now = now_ms();
        // Release the stream map before locking a stream: upkeep locks them in that order too.
        let stream = match self.known_stream(sid, p, conv) {
            Some(stream) => stream,
            None if p.waits_for_resume() && self.hub.is_paused() => {
                return Err(RpcError::paused("sense is paused"));
            }
            None => self.add_stream(sid, p, conv, None),
        };
        let mut s = lock(&stream);
        s.fed_ms = now;
        s.latest.clone_from(&p.text);
        if s.message_id.is_none() {
            self.show(&mut s, now);
        }
        Ok(Self::receipt(s.message_id.as_slice()))
    }

    /// The stream `sid`, taken up again if this sense restarted since it opened. What is on screen
    /// is not known then, so it takes no more pieces and its close writes the whole text.
    fn known_stream(
        &self,
        sid: &str,
        p: &OutboundParams,
        conv: &ConversationRef,
    ) -> Option<Arc<Mutex<Stream>>> {
        let known = lock(&self.streams).get(sid).cloned();
        known.or_else(|| {
            let id = lock(&self.ledger).stream(sid).cloned()?;
            Some(self.add_stream(sid, p, conv, Some(id)))
        })
    }

    fn add_stream(
        &self,
        sid: &str,
        p: &OutboundParams,
        conv: &ConversationRef,
        message_id: Option<String>,
    ) -> Arc<Mutex<Stream>> {
        let stream = Arc::new(Mutex::new(Stream {
            sid: sid.into(),
            conv_id: p.conversation_id.clone(),
            conv: conv.clone(),
            thread_id: p.thread_id.clone(),
            refused: message_id.is_some(),
            message_id,
            uncertain_open: None,
            pieces: 0,
            on_screen: String::new(),
            latest: String::new(),
            closed: false,
            finished: false,
            fed_ms: now_ms(),
            // Its first words may go at once, whenever its caller read the clock.
            next_ms: 0,
        }));
        lock(&self.streams).insert(sid.into(), Arc::clone(&stream));
        stream
    }

    fn forget_stream(&self, sid: &str) {
        lock(&self.streams).remove(sid);
        lock(&self.ledger).stream_ended(sid);
    }

    /// Streams what there is to add, if Teams can take it now.
    fn show(&self, s: &mut Stream, now: u64) {
        if s.closed || s.refused || s.uncertain_open.is_some() || now < s.next_ms {
            return;
        }
        let text = self.render_streamed(steady(&s.latest)).swap_remove(0);
        // Teams refuses a piece that does not go on from the last; the close puts it right.
        if text.trim().is_empty() || text == s.on_screen || !text.starts_with(&s.on_screen) {
            return;
        }
        let mut info = json!({"streamType": "streaming", "streamSequence": s.pieces + 1});
        if let Some(id) = &s.message_id {
            info["streamId"] = Value::from(id.as_str());
        }
        match self.post_streamed(s, "typing", &text, info) {
            Ok(id) => {
                if s.message_id.is_none() {
                    lock(&self.ledger).stream_opened(&s.sid, &id);
                    s.message_id = Some(id);
                    self.stop_typing(&s.conv_id);
                }
                s.pieces += 1;
                s.on_screen = text;
                s.next_ms = now.saturating_add(self.cfg.stream_every_ms);
            }
            Err(e) => {
                self.report_stream_failure("stream_piece_failed", &e);
                if e.code == code::UNCONFIRMED {
                    s.uncertain_open = Some(text);
                    return;
                }
                self.back_off(s, &e, now);
                // Teams takes no more pieces: the final brings the rest.
                s.refused = e.code == code::TERMINAL;
            }
        }
    }

    fn back_off(&self, s: &mut Stream, e: &RpcError, now: u64) {
        let wait = retry_after_ms(e).unwrap_or(0);
        let wait = wait.clamp(self.cfg.stream_every_ms, MAX_STREAM_RETRY_BACKOFF_MS);
        s.next_ms = now.saturating_add(wait);
    }

    /// Posts one request of a stream, `info` being its `streaminfo`.
    fn post_streamed(
        &self,
        s: &Stream,
        kind: &str,
        text: &str,
        mut info: Value,
    ) -> Result<String, RpcError> {
        // A thread takes the request that opens the stream; the stream id places the rest.
        let thread = s.thread_id.as_deref().filter(|_| s.message_id.is_none());
        let mut activity = BotApi::message_activity(&s.conv_id, &s.conv, text, thread, vec![]);
        activity["type"] = Value::from(kind);
        // Names the message being answered, without which Teams draws the stream its old way.
        // Only the reply-chain address puts a reply in a thread, so in a chat this stays level.
        if let Some(answered) = s.thread_id.clone().or(self.hub.last_heard(&s.conv_id)) {
            activity["replyToId"] = Value::from(answered);
        }
        info["type"] = Value::from("streaminfo");
        activity["entities"] = json!([info]);
        if let Some(id) = &s.message_id {
            activity["id"] = Value::from(id.as_str());
        }
        self.api.send(&s.conv_id, &s.conv, thread, &activity)
    }

    fn stream_final(
        &self,
        p: &OutboundParams,
        conv: &ConversationRef,
    ) -> Result<DeliveryReceipt, RpcError> {
        let sid = p.stream_id.as_deref().unwrap_or_default();
        let Some(stream) = self.known_stream(sid, p, conv) else {
            // Nothing was streamed that this sense knows of; the final text still has to land.
            return self.send_message(p, conv);
        };
        let mut s = lock(&stream);
        s.fed_ms = now_ms();
        s.finished = true;
        // An empty final, or a card, which carries its own words, ends what was streamed as it is.
        let ends_as_is = p.composed_ui.is_some() || p.text.trim().is_empty();
        if !ends_as_is {
            s.latest.clone_from(&p.text);
        }
        let Some(id) = s.message_id.clone() else {
            // The fallback also splits at max_chars. Stop for an exact first part in either
            // rendering, not for a preview that is only a prefix of that part.
            let in_doubt = !ends_as_is
                && s.uncertain_open.as_ref().is_some_and(|first| {
                    let text = with_attachment_note(&p.text, &p.attachments);
                    self.render(&text).first() == Some(first)
                        || self.render_streamed(&text).first() == Some(first)
                });
            if in_doubt {
                self.store(&p.idempotency_key, Delivery::Sending(vec![]));
            }
            drop(s);
            self.forget_stream(sid);
            if in_doubt {
                return Err(unconfirmed());
            }
            if p.composed_ui.is_none() && p.text.trim().is_empty() {
                return Ok(self.done(&p.idempotency_key, &[]));
            }
            return self.send_message(p, conv);
        };
        let text = if ends_as_is {
            s.latest.clone()
        } else {
            self.report_undelivered(p.attachments.len());
            with_attachment_note(&s.latest, &p.attachments)
        };
        let parts = self.render_streamed(&text);
        // A message from before a restart or from another machine can be gone by now.
        let unseen = s.pieces == 0;
        match self.finish(&mut s, &parts[0]) {
            Err(e) if unseen && is_gone(&e) && !ends_as_is => {
                drop(s);
                self.forget_stream(sid);
                return self.send_message(p, conv);
            }
            finished => finished?,
        }
        drop(s);
        let receipt = if p.composed_ui.is_some() {
            self.send_message(p, conv)?
        } else {
            if self.posted(&p.idempotency_key).is_empty() {
                self.store(&p.idempotency_key, Delivery::Partial(vec![id]));
            }
            self.post_parts(p, conv, &parts, None)?
        };
        self.forget_stream(sid);
        Ok(receipt)
    }

    /// Ends the streamed message saying exactly `text`. The final request does it when `text`
    /// goes on from what is on screen; otherwise, or when Teams has already ended the stream (it
    /// allows ten minutes), an ordinary edit of the same message does.
    fn finish(&self, s: &mut Stream, text: &str) -> Result<(), RpcError> {
        // No text: a restart took it, and what is on screen stays.
        let Some(id) = s.message_id.clone().filter(|_| !text.is_empty()) else {
            return Ok(());
        };
        let result = (|| {
            if !s.closed {
                let goes_on = text.starts_with(&s.on_screen);
                let last = if goes_on { text } else { &s.on_screen }.to_string();
                let info = json!({"streamId": id, "streamType": "final"});
                match self.post_streamed(s, "message", &last, info) {
                    Ok(_) => s.on_screen = last,
                    Err(e) if e.code == code::TERMINAL => {
                        self.report_stream_failure("stream_close_refused", &e);
                        s.on_screen.clear();
                    }
                    Err(e) => return Err(e),
                }
                s.closed = true;
            }
            if s.on_screen != text {
                self.api.update_text(&s.conv_id, &s.conv, &id, text)?;
                s.on_screen = text.into();
            }
            Ok(())
        })();
        if let Err(e) = &result {
            self.report_stream_failure("stream_flush_failed", e);
        }
        result
    }

    fn report_stream_failure(&self, event: &'static str, e: &RpcError) {
        let status = e.data.as_ref().and_then(|d| d.get("http_status")).cloned();
        emit(
            self.telemetry.as_ref(),
            event,
            Level::Warn,
            &[
                ("code", e.code.into()),
                ("http_status", status.unwrap_or(Value::Null)),
                ("error", e.message.clone().into()),
            ],
        );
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

    /// Background upkeep: streams what was written since the last piece, closes streams the host
    /// stopped feeding (its final still comes), refreshes typing indicators and drops old
    /// finished streams. Safe to call as often as every second.
    pub fn tick(&self, now: u64) {
        let streams: Vec<(String, Arc<Mutex<Stream>>)> = lock(&self.streams)
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        let mut expired = Vec::new();
        for (sid, stream) in streams {
            let mut s = lock(&stream);
            if !s.finished && now.saturating_sub(s.fed_ms) >= self.cfg.stream_stall_ms {
                if now >= s.next_ms && may_close(&s, now) {
                    let text = self.render_streamed(&s.latest).swap_remove(0);
                    if let Err(e) = self.finish(&mut s, &text) {
                        self.back_off(&mut s, &e, now);
                    }
                }
            } else if !s.finished {
                self.show(&mut s, now);
            }
            if now.saturating_sub(s.fed_ms) > SETTLED_STREAM_RETENTION_MS {
                expired.push((sid, Arc::clone(&stream)));
            }
        }
        // Only after every stream lock is released: `stream_text` takes the map first.
        for (sid, stream) in expired {
            let live = lock(&self.streams).get(&sid).cloned();
            if live.is_some_and(|live| Arc::ptr_eq(&live, &stream)) {
                self.forget_stream(&sid);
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

    /// Closes every open stream with its latest text; used at shutdown so nothing is left
    /// showing a half-written reply.
    pub fn flush_all(&self) {
        let streams: Vec<Arc<Mutex<Stream>>> = lock(&self.streams).values().cloned().collect();
        for stream in streams {
            let mut s = lock(&stream);
            if !s.finished && may_close(&s, now_ms()) {
                let text = self.render_streamed(&s.latest).swap_remove(0);
                let _ = self.finish(&mut s, &text);
            }
        }
    }
}

/// The part of a text still being written that will read the same once more of it is there. A
/// heading or a table row is drawn whole, a line that is only marks may yet turn out to be a list
/// item or bold, and a trailing emoji may yet take a skin tone.
fn steady(text: &str) -> &str {
    let text = text.trim_end_matches(|c: char| !c.is_ascii() && !c.is_alphanumeric());
    let start = text.rfind('\n').map_or(0, |i| i + 1);
    let line = text[start..].trim_start_matches(['>', ' ', '\t']);
    let undecided = line.starts_with(['#', '|'])
        || line
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_ascii_punctuation() || c == ' ');
    if undecided { &text[..start] } else { text }
}

/// `activity` carrying `ui` as its Adaptive Card, with a one-line `summary` of it.
fn with_card(mut activity: Value, ui: Option<&ComposedUi>) -> Value {
    if let Some(ui) = ui {
        activity["attachments"] = json!([card_attachment(ui)]);
        activity["summary"] = Value::from(summary(ui));
    }
    activity
}

/// `text` with a note under it naming the attachments that aren't coming.
fn with_attachment_note(text: &str, attachments: &[AttachmentRef]) -> String {
    match attachment_note(attachments) {
        None => text.to_string(),
        Some(note) if text.trim().is_empty() => note,
        Some(note) => format!("{text}\n\n{note}"),
    }
}

/// Stands in for attachments that aren't coming: how many, then one line per file with its name,
/// type and size, so the reader knows exactly what is missing.
fn attachment_note(attachments: &[AttachmentRef]) -> Option<String> {
    let count = attachments.len();
    if count == 0 {
        return None;
    }
    let plural = if count == 1 { "" } else { "s" };
    let mut note = format!("({count} attachment{plural} not delivered)");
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

/// Whether this sense may still end a stream the host left. After a sleep or an outage only the
/// host's final ends it, since the host first hears whether another copy answered.
fn may_close(s: &Stream, now: u64) -> bool {
    now.saturating_sub(s.fed_ms) < CLOSE_WITHIN_MS
}

/// Whether Teams says that the message to edit isn't there.
fn is_gone(e: &RpcError) -> bool {
    let status = e.data.as_ref().and_then(|d| d["http_status"].as_u64());
    e.code == code::TERMINAL && matches!(status, Some(404 | 410))
}

impl SenseHandler for TeamsHandler {
    fn take_over(&self, p: TakeOverParams) -> Result<(), RpcError> {
        if self.hub.conversation(&p.conversation_id).is_none() {
            let route = serde_json::from_value::<StoredConversationRef>(p.route);
            let route = route.map_err(|e| RpcError::new(code::INVALID_PARAMS, e.to_string()))?;
            if !self.api.reaches(&route.service_url) {
                let why = "another machine gave a service url that isn't allowed";
                return Err(RpcError::new(code::TERMINAL, why));
            }
            let tenant = route.tenant_id.clone();
            let kept = self.hub.remember_verified(
                &p.conversation_id,
                route.into_ref(None),
                tenant.as_deref(),
            );
            if let Err(e) = kept {
                let error = [("error", e.to_string().into())];
                emit(
                    self.telemetry.as_ref(),
                    "conversations_persist_failed",
                    Level::Warn,
                    &error,
                );
            }
        }
        if let Some(message) = p.message_id {
            // A try that a restart of the host cut off may have left its words open in the same
            // message. Closing them later would put them over what is written there now.
            let streams: Vec<_> = lock(&self.streams).values().cloned().collect();
            for stream in streams {
                let mut s = lock(&stream);
                if s.sid != p.stream_id && s.message_id.as_ref() == Some(&message) {
                    s.finished = true;
                }
            }
            lock(&self.ledger).stream_opened(&p.stream_id, &message);
        }
        Ok(())
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        let answer = match req.action {
            ActionName::PersonVouch => self.knows(&req.args).map(|known| json!({"known": known})),
            ActionName::PlacePeople => {
                self.people(req.args["conversation_id"].as_str().unwrap_or_default())
            }
            _ => {
                let e = RpcError::new(code::UNSUPPORTED, "action not supported by sense-teams");
                return ActionResult::error(&req.request_id, e);
            }
        };
        match answer {
            Ok(answer) => ActionResult::ok(&req.request_id, answer),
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
        let whole = match p.kind {
            OutboundKind::Message if !p.attachments.is_empty() => pictures_key(&p),
            _ => p.idempotency_key.clone(),
        };
        if let Some(r) = self.cached(&whole) {
            return Ok(r);
        }
        let conv = self.hub.conversation(&p.conversation_id).ok_or_else(|| {
            let err = RpcError::new(
                code::TERMINAL,
                "no known service url for this conversation; the user must message first",
            );
            self.refused(&p, err)
        })?;
        if p.kind == OutboundKind::Message && p.waits_for_resume() && self.hub.is_paused() {
            return Err(self.refused(&p, RpcError::paused("sense is paused")));
        }
        match p.kind {
            OutboundKind::Message => self.send_message(&p, &conv),
            OutboundKind::StreamStart | OutboundKind::StreamUpdate => self.stream_text(&p, &conv),
            OutboundKind::StreamFinal => self.stream_final(&p, &conv),
        }
    }

    fn typing(&self, p: TypingParams) {
        match p.state {
            TypingState::Start => {
                if self.hub.conversation(&p.conversation_id).is_none() {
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
    }

    fn shutdown(&self, _reason: &str) {
        self.stop_all_typing();
        self.flush_all();
        self.shutdown.trigger();
    }
}

/// What the pictures of `p` are kept under, apart from its words, which arrive first.
fn pictures_key(p: &OutboundParams) -> String {
    format!("{}:pictures", p.idempotency_key)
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
            asked_by: None,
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

    #[test]
    fn a_streams_first_words_go_out_though_the_clock_ticked_while_it_opened() {
        let (url, requests) = connector();
        let h = handler(&url);
        let conv = h.hub.conversation(CONV).unwrap();
        let first = params(OutboundKind::StreamStart, "k0", None);
        let arrived = now_ms();
        std::thread::sleep(Duration::from_millis(5));
        let stream = h.add_stream("s1", &first, &conv, None);
        let mut s = lock(&stream);
        s.latest = "First words".into();
        h.show(&mut s, arrived);
        assert_eq!(s.message_id.as_deref(), Some("m1"));
        assert_eq!(lock(&requests).len(), 1);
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
