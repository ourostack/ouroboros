//! OTel-compatible structured events and counts-only telemetry.

use crate::exec::{ModelError, TriedModel};
use crate::redact::SecretRedactor;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn otel_severity(self) -> (u8, &'static str) {
        match self {
            Level::Debug => (5, "DEBUG"),
            Level::Info => (9, "INFO"),
            Level::Warn => (13, "WARN"),
            Level::Error => (17, "ERROR"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryEvent {
    pub component: String,
    pub name: String,
    pub level: Level,
    pub ts_ms: u64,
    pub attrs: BTreeMap<String, Value>,
}

#[derive(Clone, Copy)]
pub enum PreparationPhase {
    /// What the sense host does first: waiting for a model, checking the sender and reading
    /// attachments. On Windows it also waits for a foreground command to leave the session.
    Host,
    /// Telling the `friends` server what the turn opens with and what an earlier attempt wrote, and
    /// waiting for the MCP servers to start when they aren't running.
    Friends,
    Refresh,
    Ready,
    State,
    Journal,
    ModelWait,
    /// Waiting for whatever else has the session, and claiming it.
    SessionAdmission,
    History,
    /// Waiting for word of what became of a text an earlier attempt sent.
    EarlierSend,
    /// Waiting for a command of the turn that went on while the daemon was replaced, and ending
    /// those of turns that are over.
    Command,
    /// What was left to wait for the other copies' notes, which are read beside the steps before
    /// it ([`NotesRead`]), and what they say of this chat.
    Notes,
    /// Asking what became of sends nobody confirmed.
    UnconfirmedSends,
    /// The rest of what the turn is told of ([`EvidenceParts`]).
    Evidence,
    Desk,
    Board,
    HooksLoad,
    Tools,
    SessionStartHooks,
    DeskContext,
    TurnStartHooks,
    /// Picking what was said before that applies to this message.
    SaidBefore,
    Context,
    /// Ready, and waiting for the person to stop writing.
    Quiet,
}

impl PreparationPhase {
    pub const ALL: [Self; 24] = [
        Self::Host,
        Self::Friends,
        Self::Refresh,
        Self::Ready,
        Self::State,
        Self::Journal,
        Self::ModelWait,
        Self::SessionAdmission,
        Self::History,
        Self::EarlierSend,
        Self::Command,
        Self::Notes,
        Self::UnconfirmedSends,
        Self::Evidence,
        Self::Desk,
        Self::Board,
        Self::HooksLoad,
        Self::Tools,
        Self::SessionStartHooks,
        Self::DeskContext,
        Self::TurnStartHooks,
        Self::SaidBefore,
        Self::Context,
        Self::Quiet,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Friends => "friends",
            Self::Refresh => "refresh",
            Self::Ready => "ready",
            Self::State => "state",
            Self::Journal => "journal",
            Self::ModelWait => "model_wait",
            Self::SessionAdmission => "session_admission",
            Self::History => "history",
            Self::EarlierSend => "earlier_send",
            Self::Command => "command",
            Self::Notes => "notes",
            Self::UnconfirmedSends => "unconfirmed_sends",
            Self::Evidence => "evidence",
            Self::Desk => "desk",
            Self::Board => "board",
            Self::HooksLoad => "hooks_load",
            Self::Tools => "tools",
            Self::SessionStartHooks => "session_start_hooks",
            Self::DeskContext => "desk_context",
            Self::SaidBefore => "said_before",
            Self::TurnStartHooks => "turn_start_hooks",
            Self::Context => "context",
            Self::Quiet => "quiet",
        }
    }
}

/// Where a turn's read of the other copies' notes spent its time. Only times and how it ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotesRead {
    /// Waiting for other git on the same repository.
    pub git_ms: u64,
    pub fetch_ms: u64,
    /// Going through what the fetch brought.
    pub take_in_ms: u64,
    /// Asking the chat itself what another copy may have said there.
    pub chat_ms: u64,
    /// `None` when the turn didn't need to read them.
    pub ended: Option<NotesReadEnd>,
}

impl NotesRead {
    pub fn failed() -> Self {
        Self {
            ended: Some(NotesReadEnd::Failed),
            ..Self::default()
        }
    }
}

/// After any but `Read`, the turn went on without being sure of the newest notes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotesReadEnd {
    Read,
    Failed,
    /// Its time was over.
    GaveUp,
    /// Not tried, because a beat had just found the remote out of reach.
    RemoteAway,
}

/// Where telling a turn who wrote, what is owed to them and what limits people set spent its time.
/// Only times. Without a roster to tell, who wrote and the picture are looked up beside the steps
/// before it, so they can add up to more than the `evidence` step.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceParts {
    /// Who wrote.
    pub sender_ms: u64,
    /// Which chats the owner's agent owes an answer.
    pub owed_ms: u64,
    /// Working out who is in the group, and telling the `friends` server.
    pub roster_ms: u64,
    /// Waiting for the `friends` server's picture of the room.
    pub picture_ms: u64,
    /// What other copies sent from this chat.
    pub sends_ms: u64,
    /// The limits people set.
    pub limits_ms: u64,
}

/// What a chat's turn waited for before its host took it up, which the other times of its row
/// don't count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeforeReady {
    /// Held while another copy of the agent might be the one to answer.
    pub held_ms: u64,
    /// Waiting for its sender to stop writing, when `late` kept it from getting ready meanwhile.
    pub quiet_ms: u64,
    /// `None` when it did get ready meanwhile.
    pub late: Option<Late>,
}

/// Why a turn didn't get ready while its sender might still be writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Late {
    /// The host is set not to wait for more messages.
    NoWait,
    /// Its sense doesn't show typing, so nobody waits for more there.
    NoTyping,
    /// It is what another session had for the chat.
    News,
    /// The agent doesn't know who wrote.
    UnknownSender,
    /// It may answer a question the agent asked.
    Question,
    /// An approval is open in the chat, whether or not its card is out yet.
    OpenCard,
    /// What they write next can't be part of it, as when it asked for a turn of its own.
    OnItsOwn,
    /// It was put back to be answered, as after a restart, whether or not a try of it had begun.
    CameBack,
    /// Whether an earlier try began couldn't be read.
    StoreFailed,
}

const MODEL_BLOCKED: &str = "model_blocked";
const BLOCK_TRY: &str = "model_block_try";
/// What a request for a first word ([`crate::waiting`]) used.
pub(crate) const WORD_REQUEST: &str = "word_request";

thread_local! {
    static TURN: RefCell<Option<Turn>> = const { RefCell::new(None) };
}

/// The turn a thread works for. What the thread reports meanwhile belongs to it
/// ([`TelemetryEvent::in_turn`]), whichever part of the program reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub id: i64,
    /// Its chat, or what it is instead, such as `habit:<id>`.
    pub session: Arc<str>,
    pub began_ms: u64,
}

impl Turn {
    /// A new turn in `session`.
    pub fn new(session: &str, now_ms: u64) -> Self {
        Self {
            id: crate::turn::new_turn_id(),
            session: session.into(),
            began_ms: now_ms,
        }
    }

    /// This thread's turn.
    pub fn current() -> Option<Self> {
        TURN.with_borrow(Clone::clone)
    }

    /// Makes `turn` this thread's until the scope is dropped. A thread that works for another
    /// one's turn is given that one's [`Self::current`].
    pub fn enter(turn: Option<Self>) -> TurnScope {
        TurnScope(TURN.replace(turn), PhantomData)
    }
}

/// Puts back the turn the thread had before.
#[must_use]
pub struct TurnScope(Option<Turn>, PhantomData<*const ()>);

impl Drop for TurnScope {
    fn drop(&mut self) {
        TURN.set(self.0.take());
    }
}

impl TelemetryEvent {
    pub fn new(component: &str, name: &str, level: Level, ts_ms: u64) -> Self {
        Self {
            component: component.into(),
            name: name.into(),
            level,
            ts_ms,
            attrs: BTreeMap::new(),
        }
    }

    pub fn attr(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.attrs.insert(key.into(), value.into());
        self
    }

    /// Says which turn it is of: this thread's, in which chat, and how far into it this was.
    pub fn in_turn(self) -> Self {
        let Some(turn) = Turn::current() else {
            return self;
        };
        let into = self.ts_ms.saturating_sub(turn.began_ms);
        self.attr("turn_id", turn.id)
            .attr("session_id", &*turn.session)
            .attr("turn_ms", into)
    }

    /// Only fixed numeric startup measurements and flags, never account or message attributes.
    pub fn preparation_summary(&self) -> Option<Self> {
        if self.component != "daemon" || self.name != "turn_preparation" {
            return None;
        }
        let mut safe = Self::new("daemon", "turn_preparation", Level::Info, self.ts_ms);
        if let Some(id) = self.attrs.get("turn_id").and_then(Value::as_i64) {
            safe = safe.attr("turn_id", id);
        }
        if let Some(value) = self.attrs.get("elapsed_ms").and_then(Value::as_u64) {
            safe = safe.attr("elapsed_ms", value);
        }
        if let Some(value) = self.attrs.get("finished").and_then(Value::as_bool) {
            safe = safe.attr("finished", value);
        }
        let mut phases = BTreeMap::new();
        for phase in PreparationPhase::ALL {
            if let Some(value) = self
                .attrs
                .get("phases_ms")
                .and_then(|phases| phases.get(phase.name()))
                .and_then(Value::as_u64)
            {
                phases.insert(phase.name(), value);
            }
        }
        // Read as its type, so nothing else gets through.
        let notes_read = (self.attrs.get("notes_read"))
            .and_then(|read| serde_json::from_value::<NotesRead>(read.clone()).ok());
        if let Some(read) = notes_read {
            safe = safe.attr("notes_read", json!(read));
        }
        let evidence_parts = (self.attrs.get("evidence_parts"))
            .and_then(|parts| serde_json::from_value::<EvidenceParts>(parts.clone()).ok());
        if let Some(parts) = evidence_parts {
            safe = safe.attr("evidence_parts", json!(parts));
        }
        let before = (self.attrs.get("before_ready"))
            .and_then(|before| serde_json::from_value::<BeforeReady>(before.clone()).ok());
        if let Some(before) = before {
            safe = safe.attr("before_ready", json!(before));
        }
        Some(safe.attr("phases_ms", json!(phases)))
    }

    /// Only the times and counts of a [`WORD_REQUEST`].
    pub fn request_summary(&self) -> Option<Self> {
        if self.component != "engine" || self.name != WORD_REQUEST {
            return None;
        }
        let mut safe = Self::new("engine", WORD_REQUEST, Level::Info, self.ts_ms);
        for key in [
            "first_byte_ms",
            "input_tokens",
            "cache_read_tokens",
            "cache_write_tokens",
        ] {
            if let Some(number) = self.attrs.get(key).and_then(Value::as_u64) {
                safe = safe.attr(key, number);
            }
        }
        Some(safe)
    }

    /// One model provider's block, however it ended: who was asked with what result, and who
    /// answered, if anybody did. The reasons they gave stay with the turn, because they can quote it.
    pub fn model_blocked(
        component: &str,
        ts_ms: u64,
        lane: &str,
        tried: &[TriedModel],
        answered_by: Option<&str>,
    ) -> Self {
        let tried: Vec<_> = (tried.iter().cloned())
            .map(|asked| TriedModel {
                said: None,
                ..asked
            })
            .collect();
        Self::new(component, MODEL_BLOCKED, Level::Warn, ts_ms)
            .attr("lane", lane)
            .attr("category", tried.first().map(|t| t.outcome.as_str()))
            .attr("tried", json!(tried))
            .attr("answered_by", answered_by)
    }

    /// What is kept of a [`Self::model_blocked`]: known categories and models' names, and nothing
    /// of what was asked or said.
    pub fn block_summary(&self) -> Option<Self> {
        if self.name != MODEL_BLOCKED {
            return None;
        }
        let tried = self.attrs.get("tried").cloned().unwrap_or_default();
        let mut tried: Vec<TriedModel> = serde_json::from_value(tried).unwrap_or_default();
        for asked in &mut tried {
            if asked.outcome != TriedModel::NOT_ASKED
                && asked.was_listed()
                && ModelError::refusal_category(&asked.outcome).is_none()
            {
                asked.outcome = ModelError::UNLISTED_REFUSAL.into();
            }
        }
        let text = |key| self.attrs.get(key).and_then(Value::as_str);
        Some(Self::model_blocked(
            &self.component,
            self.ts_ms,
            text("lane").unwrap_or_default(),
            &tried,
            text("answered_by"),
        ))
    }

    /// What came of one try to let the usual model go on after a blocked turn: for which `part` of
    /// the chat ([`Self::BLOCK_PARTS`]), which try it was, the outcome
    /// ([`Self::BLOCK_TRY_OUTCOMES`]), and how many messages that part has.
    pub fn block_try(
        ts_ms: u64,
        part: &str,
        number: usize,
        outcome: &str,
        messages: Option<usize>,
    ) -> Self {
        let event = Self::new("daemon", BLOCK_TRY, Level::Info, ts_ms)
            .attr("part", part)
            .attr("try", number)
            .attr("outcome", outcome);
        match messages {
            Some(messages) => event.attr("messages", messages),
            None => event,
        }
    }

    pub const BLOCK_PARTS: [&str; 2] = ["turn", "stretch"];
    pub const BLOCK_TRY_OUTCOMES: [&str; 6] = [
        "summary",
        "left_out",
        "refused",
        "failed",
        "nothing_found",
        "used_up",
    ];

    /// What is kept of a [`Self::block_try`]: known words and counts.
    pub fn block_tried(&self) -> Option<Self> {
        if self.name != BLOCK_TRY {
            return None;
        }
        let known = |key, words: &[&'static str]| {
            let word = self.attrs.get(key)?.as_str()?;
            words.iter().copied().find(|&known| known == word)
        };
        let count = |key| Some(self.attrs.get(key)?.as_u64()? as usize);
        Some(Self::block_try(
            self.ts_ms,
            known("part", &Self::BLOCK_PARTS)?,
            count("try")?,
            known("outcome", &Self::BLOCK_TRY_OUTCOMES)?,
            count("messages"),
        ))
    }

    /// OTLP/JSON `LogRecord` shape, ready for an exporter.
    pub fn to_otlp_log(&self) -> Value {
        let (number, text) = self.level.otel_severity();
        let attributes: Vec<Value> = self
            .attrs
            .iter()
            .map(|(k, v)| json!({ "key": k, "value": otlp_value(v) }))
            .collect();
        json!({
            "timeUnixNano": (self.ts_ms as u128 * 1_000_000).to_string(),
            "severityNumber": number,
            "severityText": text,
            "body": { "stringValue": format!("{}:{}", self.component, self.name) },
            "attributes": attributes,
        })
    }
}

fn otlp_value(v: &Value) -> Value {
    match v {
        Value::String(s) => json!({ "stringValue": s }),
        Value::Bool(b) => json!({ "boolValue": b }),
        Value::Number(n) if n.is_i64() || n.is_u64() => json!({ "intValue": n.to_string() }),
        Value::Number(n) => json!({ "doubleValue": n }),
        other => json!({ "stringValue": other.to_string() }),
    }
}

pub trait TelemetrySink: Send + Sync {
    fn emit(&self, event: TelemetryEvent);
}

#[derive(Default)]
pub struct MemorySink(Mutex<Vec<TelemetryEvent>>);

impl MemorySink {
    pub fn events(&self) -> Vec<TelemetryEvent> {
        self.0.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn names(&self) -> Vec<String> {
        self.events().into_iter().map(|e| e.name).collect()
    }
}

impl TelemetrySink for MemorySink {
    fn emit(&self, event: TelemetryEvent) {
        if let Ok(mut g) = self.0.lock() {
            g.push(event);
        }
    }
}

pub struct NullSink;

impl TelemetrySink for NullSink {
    fn emit(&self, _event: TelemetryEvent) {}
}

/// Scrubs every attribute through the redactor before the inner sink sees it.
pub struct RedactingSink<S: TelemetrySink> {
    inner: S,
    redactor: std::sync::Arc<SecretRedactor>,
}

impl<S: TelemetrySink> RedactingSink<S> {
    pub fn new(inner: S, redactor: std::sync::Arc<SecretRedactor>) -> Self {
        Self { inner, redactor }
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }
}

impl<S: TelemetrySink> TelemetrySink for RedactingSink<S> {
    fn emit(&self, mut event: TelemetryEvent) {
        let attrs: Map<String, Value> = event.attrs.into_iter().collect();
        let clean = self.redactor.redact_value(&Value::Object(attrs));
        event.attrs = match clean {
            Value::Object(m) => m.into_iter().collect(),
            _ => BTreeMap::new(),
        };
        self.inner.emit(event);
    }
}

/// Passes every event on, and writes each at `min` or above as one JSON line to `out`: what a
/// daemon's log shows (`ouro-v2 up --foreground` logs to stderr). Wrap it in a
/// [`RedactingSink`] so the line is scrubbed too.
pub struct EchoSink {
    inner: std::sync::Arc<dyn TelemetrySink>,
    min: Level,
    out: Mutex<Box<dyn std::io::Write + Send>>,
}

impl EchoSink {
    pub fn new(
        inner: std::sync::Arc<dyn TelemetrySink>,
        min: Level,
        out: Box<dyn std::io::Write + Send>,
    ) -> Self {
        Self {
            inner,
            min,
            out: Mutex::new(out),
        }
    }

    pub fn stderr(inner: std::sync::Arc<dyn TelemetrySink>, min: Level) -> Self {
        Self::new(inner, min, Box::new(std::io::stderr()))
    }
}

impl TelemetrySink for EchoSink {
    fn emit(&self, event: TelemetryEvent) {
        if event.level >= self.min
            && let (Ok(line), Ok(mut out)) = (serde_json::to_string(&event), self.out.lock())
        {
            // A log that cannot be written must never stop the event reaching the sink.
            let _ = writeln!(out, "{line}");
        }
        self.inner.emit(event);
    }
}

/// Operational counts only: no message text ever enters this type.
#[derive(Debug, Default)]
pub struct Counters(Mutex<BTreeMap<String, u64>>);

impl Counters {
    pub fn incr(&self, key: &str) {
        if let Ok(mut g) = self.0.lock() {
            *g.entry(key.to_string()).or_insert(0) += 1;
        }
    }

    pub fn get(&self, key: &str) -> u64 {
        self.0
            .lock()
            .map(|g| g.get(key).copied().unwrap_or(0))
            .unwrap_or(0)
    }

    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        self.0.lock().map(|g| g.clone()).unwrap_or_default()
    }
}
