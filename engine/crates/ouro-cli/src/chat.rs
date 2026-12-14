//! Interactive `ouro-v2 chat`: a terminal REPL, with a line-by-line fallback for pipes.
//!
//! The chat talks to a running `ouro-daemon` over its bearer-authenticated loopback Control API
//! (`ControlClient`) when one is up, or runs turns itself on an in-process [`Daemon`]. In a
//! terminal it reads keys itself: replies stream in as the model writes them, tool calls show
//! as they run, a line under each turn says what it cost, Ctrl-C stops the turn and keeps the
//! chat, and a message typed while a turn runs steers it. Piped, it reads whole lines and prints
//! only replies and command output, so scripts can rely on what it writes.
//!
//! Next to a live daemon the chat never opens the daemon's state itself: turns, approvals,
//! `/compact` and `/reflect` go through the Control API, so it cannot race the daemon's locks.
//! A turn streams from `POST /v1/turns/stream`, and Ctrl-C stops it with
//! `POST /v1/turns/{session}/cancel`. A daemon that predates them answers each turn whole, and
//! Ctrl-C then only stops the chat waiting for it.

#[path = "chat_render.rs"]
mod render;

use self::render::{
    Edit, Key, KeyDecoder, LineEditor, Paint, RawTerminal, ToolEnd, TurnUsage, clip, elapsed,
    footer, one_line, spinner, tool_finished, tool_label, tool_started,
};
use crate::ax::did_you_mean;
use ouro_arc::{ArcStore, bundle_db_path};
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{
    CancelToken, ContentBlock, DEFAULT_MAX_TOKENS, Effort, Message, ModelError, ModelEvent,
    ModelExecutor, ModelRequest, ModelStream, Trust, estimate_tokens,
};
use ouro_daemon::control_api::{TurnStream, TurnStreamEvent};
use ouro_daemon::tools::SUBAGENT_ARC_KIND;
use ouro_daemon::{ControlClient, Daemon, TurnRequest, imessage_health};
use ouro_mind::{ContextBudget, LaneName};
use ouro_providers::catalog::model_supports_effort;
use ouro_providers::model_context_window;
use serde_json::{Value, json};
use std::cell::OnceCell;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, Scope, ThreadId};
use std::time::{Duration, Instant};

pub const SLASH_COMMANDS: &[&str] = &[
    "/help",
    "/status",
    "/model",
    "/effort",
    "/sessions",
    "/resume",
    "/new",
    "/skills",
    "/tools",
    "/habits",
    "/approvals",
    "/approve",
    "/deny",
    "/cancel",
    "/compact",
    "/reflect",
    "/doctor",
    "/quit",
    "/exit",
];

/// How often the spinner moves while the chat waits.
const TICK: Duration = Duration::from_millis(80);

/// What one lane runs on, read from `agent.json` and the provider catalog. The chat
/// `/status`, `/model` and `/effort` commands and `ouro-v2 status` all read it from here.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneView {
    pub lane: LaneName,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    /// False when the catalog knows the model and lists no reasoning effort for it, so
    /// providers leave a configured effort out of the request.
    pub effort_supported: bool,
    /// The window turns are budgeted against: the model's own, capped by `context.max_tokens`.
    pub context_window: usize,
    /// Where automatic compaction starts (the budget's soft threshold).
    pub compacts_at: usize,
}

impl LaneView {
    pub fn of(daemon: &Daemon, lane: LaneName) -> Self {
        let agent = &daemon.bundle().agent;
        let cfg = agent.lane(lane);
        let model = cfg.model.clone().unwrap_or_default();
        // The daemon budgets turns the same way: the model's window capped by
        // `context.max_tokens`, with room kept for the lane's output ceiling.
        let model_window = model_context_window(&model);
        let context_window = agent
            .context
            .max_tokens
            .map_or(model_window, |cap| cap.min(model_window));
        let budget = ContextBudget::from_settings(
            context_window,
            cfg.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            &agent.context,
        );
        Self {
            lane,
            provider: cfg.provider.clone(),
            model: cfg.model.clone(),
            effort: cfg.effort,
            effort_supported: model_supports_effort(&model),
            context_window,
            compacts_at: budget.soft_threshold(),
        }
    }

    /// `provider/model`, or what is missing from the lane.
    pub fn label(&self) -> String {
        match (&self.provider, &self.model) {
            (Some(p), Some(m)) => format!("{p}/{m}"),
            (Some(p), None) => format!("{p} (no model set)"),
            (None, Some(m)) => format!("{m} (no provider set)"),
            (None, None) => "not configured".into(),
        }
    }

    pub fn effort_label(&self) -> String {
        match self.effort {
            Some(e) if self.effort_supported => e.as_str().into(),
            Some(e) => format!(
                "{} (not sent: this model takes no effort setting)",
                e.as_str()
            ),
            None => "provider default".into(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "lane": self.lane.as_str(),
            "provider": self.provider,
            "model": self.model,
            "effort": self.effort.map(Effort::as_str),
            "effort_supported": self.effort_supported,
            "context_window": self.context_window,
            "compacts_at": self.compacts_at,
        })
    }
}

/// Token counts for people: `850`, `1.2k`, `200k`, `1.5M`.
pub fn tokens(n: usize) -> String {
    let scaled = |v: f64, unit: &str| {
        let text = format!("{v:.1}");
        format!("{}{unit}", text.strip_suffix(".0").unwrap_or(&text))
    };
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => scaled(n as f64 / 1_000.0, "k"),
        _ => scaled(n as f64 / 1_000_000.0, "M"),
    }
}

/// One line naming every configured sense and its live state, e.g. `cli configured, teams
/// connected`, from a status payload's `senses` block.
pub fn senses_line(status: &Value) -> String {
    let list: Vec<String> = status
        .pointer("/senses/senses")
        .and_then(Value::as_array)
        .map(|senses| {
            senses
                .iter()
                .map(|s| {
                    let name = s["name"].as_str().or(s["id"].as_str()).unwrap_or("?");
                    let state = s["status"].as_str().unwrap_or("unknown");
                    let paused = if s["paused"] == json!(true) {
                        ", paused"
                    } else {
                        ""
                    };
                    format!("{name} {state}{paused}")
                })
                .collect()
        })
        .unwrap_or_default();
    if list.is_empty() {
        "none configured".into()
    } else {
        list.join(", ")
    }
}

/// A model built on first use, so a chat that never needs it never touches credentials; a
/// failed build is not remembered, so a credential added mid-chat is picked up. Next to a live
/// daemon the chat itself needs no model: the daemon runs turns, compaction and reflection
/// with its own.
pub struct Summarizer<'a> {
    build: Box<dyn Fn() -> Result<Arc<dyn ModelExecutor>, String> + 'a>,
    built: OnceCell<Arc<dyn ModelExecutor>>,
}

impl<'a> Summarizer<'a> {
    pub fn new(build: impl Fn() -> Result<Arc<dyn ModelExecutor>, String> + 'a) -> Self {
        Self {
            build: Box::new(build),
            built: OnceCell::new(),
        }
    }

    /// The model, built now if it was not yet; `Err` says why none could be built.
    pub fn get(&self) -> Result<Arc<dyn ModelExecutor>, String> {
        if let Some(model) = self.built.get() {
            return Ok(Arc::clone(model));
        }
        let model = (self.build)()?;
        Ok(Arc::clone(self.built.get_or_init(|| model)))
    }
}

/// Which kind of summary `/compact` wrote, as seen from the model calls it made.
#[derive(Debug, Clone, PartialEq)]
enum SummaryKind {
    /// Nothing needed summarizing, so no summary was written.
    None,
    /// The model answered every call: the summary is in its words.
    Model { calls: u32 },
    /// Some calls failed, so part of the summary may be the mechanical one.
    Partial {
        calls: u32,
        failed: u32,
        error: String,
    },
    /// The mechanical summary (counts, files and ids, no model), and why.
    Mechanical { why: String },
}

impl SummaryKind {
    /// `none`, `model`, `partial` or `mechanical`: the daemon's own names for these.
    fn mode(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Model { .. } => "model",
            Self::Partial { .. } => "partial",
            Self::Mechanical { .. } => "mechanical",
        }
    }

    fn to_json(&self, model: &str) -> Value {
        match self {
            Self::None => json!({"kind": "none"}),
            Self::Model { calls } => json!({"kind": "model", "model": model, "calls": calls}),
            Self::Partial {
                calls,
                failed,
                error,
            } => json!({
                "kind": "partial",
                "model": model,
                "calls": calls,
                "failed": failed,
                "error": error,
            }),
            Self::Mechanical { why } => json!({"kind": "mechanical", "why": why}),
        }
    }

    fn describe(&self, model: &str) -> String {
        match self {
            Self::None => "nothing to summarize".into(),
            Self::Model { calls } => format!("summarized by {model} ({calls} model call(s))"),
            Self::Partial {
                calls,
                failed,
                error,
            } => format!(
                "summarized by {model}, but {failed} of {calls} model call(s) failed ({error}), so part of the summary is mechanical"
            ),
            Self::Mechanical { why } => format!("mechanical summary, no model wrote it: {why}"),
        }
    }
}

/// Counts how the model answered the calls `/compact` made, so the chat can say truthfully
/// whether the model or the mechanical fallback wrote the summary.
struct ProbedModel {
    inner: Arc<dyn ModelExecutor>,
    tally: Arc<Tally>,
}

#[derive(Default)]
struct Tally {
    answered: AtomicU32,
    failed: AtomicU32,
    first_error: Mutex<Option<String>>,
}

impl Tally {
    fn fail(&self, e: &ModelError) {
        self.failed.fetch_add(1, Ordering::SeqCst);
        lock(&self.first_error).get_or_insert_with(|| e.to_string());
    }
}

impl ProbedModel {
    fn new(inner: Arc<dyn ModelExecutor>) -> Self {
        Self {
            inner,
            tally: Arc::new(Tally::default()),
        }
    }

    fn kind(&self, compacted: bool) -> SummaryKind {
        let answered = self.tally.answered.load(Ordering::SeqCst);
        let failed = self.tally.failed.load(Ordering::SeqCst);
        let error = lock(&self.tally.first_error).clone().unwrap_or_default();
        match (compacted, answered, failed) {
            (false, _, _) => SummaryKind::None,
            (true, 0, 0) => SummaryKind::Mechanical {
                why: "the model was not called for this history".into(),
            },
            (true, calls, 0) => SummaryKind::Model { calls },
            (true, 0, _) => SummaryKind::Mechanical {
                why: format!("the model failed ({error})"),
            },
            (true, answered, failed) => SummaryKind::Partial {
                calls: answered + failed,
                failed,
                error,
            },
        }
    }
}

impl ModelExecutor for ProbedModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        match self.inner.complete(request, cancel) {
            Ok(stream) => Ok(Box::new(Observed {
                stream,
                tally: Arc::clone(&self.tally),
                failed: false,
            })),
            Err(e) => {
                self.tally.fail(&e);
                Err(e)
            }
        }
    }
}

/// A model stream that reports to the tally: a failure as soon as one arrives, an answer
/// when the compactor is done with a stream that never failed.
struct Observed {
    stream: ModelStream,
    tally: Arc<Tally>,
    failed: bool,
}

impl Iterator for Observed {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.stream.next();
        if let Some(Err(e)) = &item
            && !self.failed
        {
            self.failed = true;
            self.tally.fail(e);
        }
        item
    }
}

impl Drop for Observed {
    fn drop(&mut self) {
        if !self.failed {
            self.tally.answered.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// What `/compact` did offline: the daemon's before/after counts and which summary it wrote.
struct Compaction {
    data: Value,
    kind: SummaryKind,
}

/// `/compact` with no live daemon: the chat's own model summarizes, inside this process's
/// daemon, and a probe counts whether it answered.
fn compact_local(
    daemon: &Daemon,
    model: Arc<dyn ModelExecutor>,
    session: &str,
    lane: LaneName,
    trust: Trust,
) -> Result<Compaction, String> {
    let probe = ProbedModel::new(model);
    let data = daemon
        .compact_session(session, lane, trust, Some(&probe))
        .map_err(|e| e.to_string())?;
    let kind = probe.kind(data["compacted"] == json!(true));
    Ok(Compaction { data, kind })
}

pub enum ChatBackend<'a> {
    Live {
        daemon: &'a Daemon,
        client: ControlClient,
        addr: String,
        /// Kept for callers that build one; the live daemon compacts with its own model.
        summarizer: Summarizer<'a>,
    },
    Local {
        daemon: &'a Daemon,
        model: Arc<dyn ModelExecutor>,
    },
}

impl<'a> ChatBackend<'a> {
    fn daemon(&self) -> &'a Daemon {
        match self {
            Self::Live { daemon, .. } | Self::Local { daemon, .. } => daemon,
        }
    }

    fn mode_label(&self) -> &'static str {
        match self {
            Self::Live { .. } => "daemon",
            Self::Local { .. } => "local",
        }
    }

    fn status(&self) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => client.status(),
            Self::Local { daemon, .. } => daemon.status().map_err(|e| e.to_string()),
        }
    }

    fn conversations(&self) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => client.conversations(),
            Self::Local { daemon, .. } => daemon.list_conversations().map_err(|e| e.to_string()),
        }
    }

    fn conversation(&self, id: &str) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => client.conversation(id),
            Self::Local { daemon, .. } => daemon.read_conversation(id).map_err(|e| e.to_string()),
        }
    }

    fn approvals(&self) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => client.approvals(),
            Self::Local { daemon, .. } => daemon.approvals_snapshot().map_err(|e| e.to_string()),
        }
    }

    /// Approvals the turns of `session` are paused on.
    fn session_approvals(&self, session: &str) -> Result<Vec<Value>, String> {
        let all = self.approvals()?;
        Ok(all["approvals"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter(|a| a["session_id"].as_str() == Some(session))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    fn decide_approval(
        &self,
        checkpoint_id: &str,
        digest: &str,
        approved: bool,
        session: &str,
        lane: LaneName,
        trust: Trust,
    ) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => client.decide_approval(
                checkpoint_id,
                &decision_body(digest, approved, session, lane, trust),
            ),
            Self::Local { daemon, model } => {
                let answer = ApprovalAnswer {
                    checkpoint_id: checkpoint_id.into(),
                    digest: digest.into(),
                    approved,
                    actor_trust: trust,
                };
                daemon
                    .decide_approval_arc(&answer, Some(session), lane, Arc::clone(model))
                    .map(|r| r.to_json())
                    .map_err(|e| e.to_string())
            }
        }
    }

    /// Rough tokens of message text in `session`; tool calls and results are not counted.
    fn session_text_tokens(&self, session: &str) -> Option<usize> {
        let conv = self.conversation(session).ok()?;
        let messages: Vec<Message> = conv["messages"]
            .as_array()?
            .iter()
            .map(|m| Message::user_text(m["text"].as_str().unwrap_or_default()))
            .collect();
        Some(estimate_tokens(&messages))
    }
}

/// The Control API body that decides an approval.
fn decision_body(
    digest: &str,
    approved: bool,
    session: &str,
    lane: LaneName,
    trust: Trust,
) -> Value {
    json!({
        "digest": digest,
        "approved": approved,
        "session": session,
        "lane": lane.as_str(),
        "trust": trust_str(trust),
    })
}

pub struct ChatOptions {
    pub session: String,
    pub lane: LaneName,
    pub trust: Trust,
    pub interactive: bool,
    pub stream_output: bool,
    /// `--synthetic` replaced the configured model with the offline synthetic one.
    pub synthetic: bool,
}

#[derive(Debug, Clone)]
pub struct ChatSummary {
    pub agent: String,
    pub mode: String,
    pub session: String,
    pub lane: String,
    pub trust: String,
    pub turns: usize,
    pub commands: usize,
    pub lines: Vec<String>,
    pub transcript: Vec<Value>,
}

impl ChatSummary {
    pub fn to_data_json(&self) -> Value {
        json!({
            "agent": self.agent,
            "mode": self.mode,
            "session": self.session,
            "lane": self.lane,
            "trust": self.trust,
            "turns": self.turns,
            "commands": self.commands,
            "transcript": self.transcript,
        })
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

pub fn trust_str(trust: Trust) -> &'static str {
    match trust {
        Trust::Stranger => "stranger",
        Trust::Acquaintance => "acquaintance",
        Trust::Friend => "friend",
        Trust::Family => "family",
    }
}

/// Where the chat's input comes from.
pub enum Keyboard<'r> {
    /// Whole lines, as a pipe (or a terminal left in line mode) delivers them: each message
    /// runs to completion before the next line is read.
    Lines(&'r mut dyn Read),
    /// Key presses from a terminal in raw mode, read on a thread of their own so the chat hears
    /// Ctrl-C and typing while a turn runs. `width` is the terminal's width in columns.
    Keys {
        keys: Box<dyn Read + Send>,
        width: usize,
    },
}

/// Runs the chat over `stdin` until `/quit`, `/exit`, Ctrl-D or the end of input. In a terminal
/// (`opts.interactive`, with output streamed to it) it puts the terminal in raw mode and reads
/// keys itself; anywhere else, or where raw mode is unavailable, it reads lines.
pub fn run_chat(
    backend: &ChatBackend<'_>,
    opts: ChatOptions,
    stdin: &mut dyn Read,
    writer: Option<&mut dyn Write>,
) -> ChatSummary {
    let terminal = opts.interactive
        && opts.stream_output
        && writer.is_some()
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();
    if terminal
        && let Some(raw) = RawTerminal::enter()
        && let Some(keys) = raw.keys()
    {
        let width = raw.width().unwrap_or(80);
        let measure = || raw.width();
        let keyboard = Keyboard::Keys {
            keys: Box::new(keys),
            width,
        };
        return chat_loop(backend, opts, keyboard, writer, Some(&measure));
    }
    chat_loop(backend, opts, Keyboard::Lines(stdin), writer, None)
}

/// Runs the chat with input from `keyboard`: what [`run_chat`] does once it knows where keys
/// come from. Tests drive it with scripted key presses.
pub fn run_chat_with(
    backend: &ChatBackend<'_>,
    opts: ChatOptions,
    keyboard: Keyboard<'_>,
    writer: Option<&mut dyn Write>,
) -> ChatSummary {
    chat_loop(backend, opts, keyboard, writer, None)
}

fn chat_loop(
    backend: &ChatBackend<'_>,
    opts: ChatOptions,
    keyboard: Keyboard<'_>,
    writer: Option<&mut dyn Write>,
    measure: Option<&dyn Fn() -> Option<usize>>,
) -> ChatSummary {
    // `&mut dyn` is invariant in what it points to: shorten each borrow's object lifetime
    // here, so the chat can hold them all for one lifetime.
    let writer = writer.map(|w| w as &mut dyn Write);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let (input, width) = match keyboard {
            Keyboard::Lines(read) => (Input::Lines(BufReader::new(read as &mut dyn Read)), 80),
            Keyboard::Keys { keys, width } => {
                let keys_tx = tx.clone();
                // Not scoped: a read of the terminal blocks until a key comes, and leaving the
                // chat must not wait for one.
                thread::spawn(move || read_keys(keys, &keys_tx));
                (Input::Keys(Box::default()), width)
            }
        };
        let mut chat = Chat::new(backend, opts, input, writer, width, tx, rx, measure);
        chat.run(scope);
        chat.summary()
    })
}

/// Sends what the keyboard types to the chat until it closes.
fn read_keys(mut keys: Box<dyn Read + Send>, tx: &Sender<Event>) {
    let mut buf = [0u8; 1024];
    loop {
        match keys.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.send(Event::Keys(buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = tx.send(Event::KeysClosed);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- What the chat hears -----------------------------------------------------------------------

/// Everything the chat waits on arrives here: keys, and what its jobs report.
enum Event {
    Keys(Vec<u8>),
    KeysClosed,
    /// Reply text as the model writes it.
    Delta {
        seq: u64,
        text: String,
    },
    /// The model asked for a tool call.
    ToolStarted {
        seq: u64,
        id: String,
        name: String,
        input: Value,
    },
    /// A tool call's result went back to the model.
    ToolFinished {
        seq: u64,
        id: String,
        end: ToolEnd,
        took: Option<Duration>,
    },
    /// The daemon took a turn: streamed, or, when it predates streamed turns, to answer whole.
    Sent {
        seq: u64,
        streamed: bool,
    },
    /// A turn (or an approval's resumed turn) ended: its report, or why it failed.
    Done {
        seq: u64,
        result: Result<Value, String>,
    },
    /// A command's work finished.
    Ready {
        seq: u64,
    },
}

/// Tells the chat a job ended, even when its thread ends some other way.
struct DoneGuard {
    seq: u64,
    tx: Sender<Event>,
    sent: bool,
}

impl DoneGuard {
    fn new(seq: u64, tx: Sender<Event>) -> Self {
        Self {
            seq,
            tx,
            sent: false,
        }
    }

    fn send(mut self, result: Result<Value, String>) {
        self.sent = true;
        let _ = self.tx.send(Event::Done {
            seq: self.seq,
            result,
        });
    }
}

impl Drop for DoneGuard {
    fn drop(&mut self) {
        if !self.sent {
            let _ = self.tx.send(Event::Done {
                seq: self.seq,
                result: Err("the turn stopped unexpectedly".into()),
            });
        }
    }
}

/// Tells the chat a command's work is over, however it ended.
struct ReadyGuard {
    seq: u64,
    tx: Sender<Event>,
}

impl Drop for ReadyGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(Event::Ready { seq: self.seq });
    }
}

// ---- The narrated model --------------------------------------------------------------------------

/// The model in-process turns run on, wrapped so the chat sees each tool call as the model asks
/// for it and its result as the next step carries it back, and so Ctrl-C can stop the turn: it
/// cancels every model call the turn made and refuses the next.
struct Narrator {
    inner: Arc<dyn ModelExecutor>,
    watch: Arc<Mutex<Option<Watch>>>,
}

/// The turn the narrator reports on.
struct Watch {
    seq: u64,
    /// The thread the turn runs on; calls from other threads (sub-agents) are not narrated.
    thread: Option<ThreadId>,
    tx: Sender<Event>,
    tokens: Vec<CancelToken>,
    cancelled: bool,
    /// Tool calls asked for whose results have not come back yet.
    asked: Vec<String>,
    asked_at: Option<Instant>,
}

impl Watch {
    /// Reports the tool results `request` carries back to the model.
    fn results(&mut self, request: &ModelRequest) {
        if self.asked.is_empty() {
            return;
        }
        // A lone call's time is its own; calls run together share theirs, so none is shown.
        let took = self
            .asked_at
            .filter(|_| self.asked.len() == 1)
            .map(|at| at.elapsed());
        for message in request.messages.iter().rev().take(4) {
            for block in &message.content {
                let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } = block
                else {
                    continue;
                };
                let Some(at) = self.asked.iter().position(|id| id == tool_use_id) else {
                    continue;
                };
                let id = self.asked.remove(at);
                let end = if *is_error {
                    let why = content.lines().find(|l| !l.trim().is_empty());
                    ToolEnd::Failed(why.unwrap_or_default().to_string())
                } else {
                    ToolEnd::Ok
                };
                let _ = self.tx.send(Event::ToolFinished {
                    seq: self.seq,
                    id,
                    end,
                    took,
                });
            }
        }
    }
}

impl Narrator {
    fn new(inner: Arc<dyn ModelExecutor>) -> Self {
        Self {
            inner,
            watch: Arc::new(Mutex::new(None)),
        }
    }

    fn watch(&self, seq: u64, tx: Sender<Event>) {
        *lock(&self.watch) = Some(Watch {
            seq,
            thread: None,
            tx,
            tokens: Vec::new(),
            cancelled: false,
            asked: Vec::new(),
            asked_at: None,
        });
    }

    /// Called on the turn's own thread as it starts.
    fn bind(&self, seq: u64) {
        if let Some(w) = lock(&self.watch).as_mut().filter(|w| w.seq == seq) {
            w.thread = Some(thread::current().id());
        }
    }

    fn cancel(&self, seq: u64) {
        if let Some(w) = lock(&self.watch).as_mut().filter(|w| w.seq == seq) {
            w.cancelled = true;
            for token in &w.tokens {
                token.cancel();
            }
        }
    }

    fn unwatch(&self, seq: u64) {
        let mut watch = lock(&self.watch);
        if watch.as_ref().is_some_and(|w| w.seq == seq) {
            *watch = None;
        }
    }
}

impl ModelExecutor for Narrator {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let told = {
            let mut watch = lock(&self.watch);
            let Some(w) = watch.as_mut() else {
                drop(watch);
                return self.inner.complete(request, cancel);
            };
            if w.cancelled {
                cancel.cancel();
                return Err(ModelError::Cancelled);
            }
            w.tokens.push(cancel.clone());
            if w.thread == Some(thread::current().id()) {
                w.results(request);
                Some((w.seq, w.tx.clone()))
            } else {
                None
            }
        };
        let stream = self.inner.complete(request, cancel)?;
        Ok(Box::new(Narrated {
            stream,
            cancel: cancel.clone(),
            told,
            watch: Arc::clone(&self.watch),
            ended: false,
        }))
    }
}

/// A model stream that stops as soon as its call is cancelled and reports tool calls as the
/// model asks for them.
struct Narrated {
    stream: ModelStream,
    cancel: CancelToken,
    told: Option<(u64, Sender<Event>)>,
    watch: Arc<Mutex<Option<Watch>>>,
    ended: bool,
}

impl Iterator for Narrated {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }
        if self.cancel.is_cancelled() {
            self.ended = true;
            return Some(Err(ModelError::Cancelled));
        }
        let item = self.stream.next();
        if let (
            Some(Ok(ModelEvent::Block(ContentBlock::ToolUse { id, name, input }))),
            Some((seq, tx)),
        ) = (&item, &self.told)
        {
            if let Some(w) = lock(&self.watch).as_mut().filter(|w| w.seq == *seq) {
                w.asked.push(id.clone());
                w.asked_at = Some(Instant::now());
            }
            let _ = tx.send(Event::ToolStarted {
                seq: *seq,
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            });
        }
        item
    }
}

// ---- The daemon's turns ---------------------------------------------------------------------------

/// What the daemon beside the chat does with a turn, as far as the chat has seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonTurns {
    /// No turn has gone to it yet; the chat expects a stream.
    Unknown,
    /// It streams turns (`POST /v1/turns/stream`) and stops one when asked.
    Streamed,
    /// It predates streamed turns: each answers whole, and Ctrl-C only stops the chat waiting.
    Whole,
}

/// Runs a turn in the daemon beside the chat. The daemon streams it, so the chat sees its reply
/// text and tool calls as they come; a daemon that predates streamed turns runs it the old way
/// and answers when it ends. `streams` is false once the daemon has shown it predates them, so
/// the turn goes the old way at once.
fn daemon_turn(
    client: &ControlClient,
    seq: u64,
    tx: &Sender<Event>,
    session: &str,
    body: Value,
    streams: bool,
) -> Result<Value, String> {
    let opened = if streams {
        let mut streamed = body.clone();
        streamed["session"] = json!(session);
        client.stream_turn(&streamed)?
    } else {
        TurnStream::Unsupported
    };
    let events = match opened {
        TurnStream::Events(events) => events,
        TurnStream::Unsupported => {
            let _ = tx.send(Event::Sent {
                seq,
                streamed: false,
            });
            return client.post_message(session, &body);
        }
    };
    let _ = tx.send(Event::Sent {
        seq,
        streamed: true,
    });
    let text = |data: &Value, key: &str| data[key].as_str().unwrap_or_default().to_string();
    for event in events {
        let TurnStreamEvent { event, data } = event?;
        let told = match event.as_str() {
            "delta" => Event::Delta {
                seq,
                text: text(&data, "text"),
            },
            "tool_start" => Event::ToolStarted {
                seq,
                id: text(&data, "id"),
                name: text(&data, "name"),
                input: data["input"].clone(),
            },
            "tool_end" => Event::ToolFinished {
                seq,
                id: text(&data, "id"),
                end: if data["ok"] == json!(true) {
                    ToolEnd::Ok
                } else {
                    ToolEnd::Failed(text(&data, "error"))
                },
                took: data["took_ms"].as_u64().map(Duration::from_millis),
            },
            "done" => return Ok(data),
            "error" => {
                let why = data.pointer("/error/message").and_then(Value::as_str);
                return Err(why.unwrap_or("the turn failed").to_string());
            }
            _ => continue,
        };
        let _ = tx.send(told);
    }
    Err("the daemon's stream ended before the turn did".into())
}

// ---- What the chat writes ---------------------------------------------------------------------

/// The chat's output: the writer, and what a person read, line by line, for the summary.
struct Out<'w> {
    writer: Option<&'w mut dyn Write>,
    /// Writes reach the writer at all (`--json` keeps lines for the summary only).
    stream: bool,
    /// A terminal in raw mode: colors, the spinner, tool lines and the line under each turn.
    rich: bool,
    paint: Paint,
    width: usize,
    lines: Vec<String>,
    /// Characters on the terminal's current line since the last new line.
    col: usize,
    /// A bottom line (the prompt, or the spinner) is drawn where the cursor is.
    bottom: bool,
    /// The last thing written was not reply text, so a reply resumes on a line of its own.
    after_break: bool,
    /// Tool lines written one under another just above the cursor, by tool call id, with where
    /// each sits in `lines`, so a finished call is redrawn in place.
    tool_rows: Vec<(String, usize)>,
}

impl<'w> Out<'w> {
    fn new(writer: Option<&'w mut dyn Write>, stream: bool, rich: bool, width: usize) -> Self {
        Self {
            writer,
            stream,
            rich,
            paint: Paint(rich),
            width,
            lines: Vec::new(),
            col: 0,
            bottom: false,
            after_break: true,
            tool_rows: Vec::new(),
        }
    }

    fn write(&mut self, text: &str) {
        if !self.stream {
            return;
        }
        if let Some(w) = self.writer.as_deref_mut() {
            let _ = w.write_all(text.as_bytes());
            let _ = w.flush();
        }
    }

    /// The widest line that fits without wrapping.
    fn fit(&self, text: &str) -> String {
        clip(text, self.width.saturating_sub(1).max(20))
    }

    fn clear_bottom(&mut self) {
        if self.bottom {
            self.write("\r\x1b[2K");
            self.bottom = false;
        }
    }

    /// Ends a partial line, so what comes next starts a line of its own.
    fn break_line(&mut self) {
        self.clear_bottom();
        if self.col > 0 {
            self.write("\n");
            self.col = 0;
        }
    }

    /// A line kept for the summary; `styled` is how a terminal shows `plain`.
    fn styled(&mut self, plain: &str, styled: &str) {
        self.break_line();
        self.tool_rows.clear();
        self.after_break = true;
        self.lines.push(plain.to_string());
        self.write(styled);
        self.write("\n");
    }

    fn line(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.styled(&text, &text);
    }

    /// A line kept for the summary, dim in a terminal.
    fn quiet(&mut self, text: &str) {
        let styled = self.paint.dim(text);
        self.styled(text, &styled);
    }

    /// A line of the terminal's own (hints, completions), not kept for the summary.
    fn chrome(&mut self, styled: &str) {
        if !self.rich {
            return;
        }
        self.break_line();
        self.tool_rows.clear();
        self.after_break = true;
        self.write(styled);
        self.write("\n");
    }

    /// Kept for the summary without being written: a reply the terminal already streamed.
    fn keep(&mut self, text: &str) {
        self.lines.push(text.to_string());
    }

    /// Reply text as it streams in.
    fn delta(&mut self, text: &str) {
        let text = if self.after_break {
            text.trim_start_matches('\n')
        } else {
            text
        };
        // The model's text never moves the cursor or restyles the terminal.
        let text: String = text
            .chars()
            .map(|c| match c {
                '\n' | '\t' => c,
                c if c.is_control() => ' ',
                c => c,
            })
            .collect();
        if text.is_empty() {
            return;
        }
        self.clear_bottom();
        self.tool_rows.clear();
        self.after_break = false;
        self.write(&text);
        match text.rfind('\n') {
            Some(at) => self.col = text[at + 1..].chars().count(),
            None => self.col += text.chars().count(),
        }
    }

    /// Ends the reply being streamed.
    fn end_reply(&mut self) {
        self.break_line();
        self.after_break = true;
    }

    fn tool_started(&mut self, id: &str, line: &str) {
        let line = self.fit(line);
        let styled = self.paint.tool_line(&line);
        self.break_line();
        self.after_break = true;
        self.lines.push(line);
        self.tool_rows.push((id.to_string(), self.lines.len() - 1));
        self.write(&styled);
        self.write("\n");
    }

    /// A tool call's ending, drawn over the line its start was, when that line is still in reach.
    fn tool_finished(&mut self, id: &str, line: &str) {
        let line = self.fit(line);
        let styled = self.paint.tool_line(&line);
        self.clear_bottom();
        match self.tool_rows.iter().position(|(row, _)| row == id) {
            Some(at) if self.col == 0 && self.rich => {
                let up = self.tool_rows.len() - at;
                if let Some(kept) = self.lines.get_mut(self.tool_rows[at].1) {
                    *kept = line;
                }
                self.write(&format!("\x1b[{up}A\r\x1b[2K{styled}\r\x1b[{up}B"));
            }
            _ => {
                self.break_line();
                self.tool_rows.clear();
                self.after_break = true;
                self.lines.push(line);
                self.write(&styled);
                self.write("\n");
            }
        }
    }

    /// Draws the bottom line (the prompt or the spinner, with what is being typed) where the
    /// cursor is, when that is the start of a line.
    fn draw_bottom(&mut self, rendered: &str) {
        if !self.rich || self.col > 0 {
            return;
        }
        self.write(rendered);
        self.bottom = true;
    }

    /// Leaves the prompt and what was typed on screen, and moves to the next line.
    fn commit(&mut self, prompt: &str, prompt_cols: usize, text: &str) {
        if !self.rich {
            return;
        }
        let pad = format!("\n{}", " ".repeat(prompt_cols));
        self.write(&format!("\r\x1b[2K{prompt}{}\n", text.replace('\n', &pad)));
        self.bottom = false;
        self.col = 0;
        self.after_break = true;
        self.tool_rows.clear();
    }

    /// A blank line, to set a finished turn apart from the next prompt.
    fn gap(&mut self) {
        if self.rich {
            self.break_line();
            self.write("\n");
            self.tool_rows.clear();
        }
    }

    fn clear_screen(&mut self) {
        self.write("\x1b[2J\x1b[H");
        self.col = 0;
        self.bottom = false;
        self.tool_rows.clear();
    }
}

// ---- The chat ------------------------------------------------------------------------------------

/// Where the chat reads from.
enum Input<'r> {
    Lines(BufReader<&'r mut dyn Read>),
    Keys(Box<KeyInput>),
}

#[derive(Default)]
struct KeyInput {
    decoder: KeyDecoder,
    editor: LineEditor,
    /// Keys read but not acted on yet: typed ahead of a turn, they wait for the prompt.
    pending: VecDeque<Key>,
    /// The keyboard reached its end.
    closed: bool,
    /// Ctrl-C was pressed on an empty prompt: another leaves.
    armed: bool,
}

/// What reading the next line came to.
enum Next {
    Line(String),
    /// Ctrl-D or a second Ctrl-C: the person is leaving.
    Leave,
    /// The input ended.
    End,
}

/// What a job the chat starts does, so its ending can be told.
#[derive(Debug, Clone)]
enum Job {
    /// A message sent as a turn.
    Turn { session: String, message: String },
    /// An approval decided: the paused turn resumes (approved) or ends (declined).
    Decide {
        session: String,
        checkpoint: String,
        digest: String,
        tool: String,
        approved: bool,
    },
}

impl Job {
    fn session(&self) -> &str {
        match self {
            Self::Turn { session, .. } | Self::Decide { session, .. } => session,
        }
    }
}

/// A tool call drawn while its turn runs.
struct ToolRow {
    id: String,
    name: String,
    label: String,
}

/// A job the chat waits on.
struct Running {
    seq: u64,
    job: Job,
    started: Instant,
    /// Reply text streamed so far.
    streamed: bool,
    /// Tool calls asked for whose results have not come back.
    tools: Vec<ToolRow>,
    /// Every tool the turn called, by name.
    called: Vec<String>,
    /// Ctrl-C asked the turn to stop.
    stopping: bool,
    /// The daemon has the turn: its stream is open, or it answers whole.
    taken: bool,
    /// Ctrl-C came before the daemon had the turn, so it is asked to stop it once it has.
    stop_when_taken: bool,
    /// Guidance sent to the turn while it ran, in order.
    steered: Vec<String>,
    /// Keys typed before the job started wait for the prompt rather than steer it.
    hold_keys: bool,
}

enum Waited {
    Done(Result<Value, String>),
    /// Ctrl-C: the chat stopped waiting for a daemon turn, which goes on without it.
    Detached,
}

struct Chat<'e> {
    backend: &'e ChatBackend<'e>,
    daemon: &'e Daemon,
    /// In-process turns run on this, so the chat sees their tool calls and can stop them.
    narrator: Option<Arc<Narrator>>,
    input: Input<'e>,
    out: Out<'e>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    measure: Option<&'e dyn Fn() -> Option<usize>>,
    agent: String,
    session: String,
    lane: LaneName,
    trust: Trust,
    interactive: bool,
    synthetic: bool,
    turns: usize,
    commands: usize,
    new_seq: u64,
    transcript: Vec<Value>,
    lane_view: LaneView,
    /// What answers this chat's turns: `--synthetic` swaps in the offline model.
    model_label: String,
    /// What `/compact` summarizes with: the chat's model locally, the lane's in the daemon.
    summarizer_label: String,
    last_input_tokens: Option<u64>,
    last_usage: Option<TurnUsage>,
    chat_usage: TurnUsage,
    /// Numbers each job, so events from one the chat stopped waiting for are told apart.
    seq: u64,
    /// Messages and commands to run next, before reading more input.
    queue: VecDeque<String>,
    /// Daemon turns the chat stopped waiting for: their replies still print when they land.
    detached: HashMap<u64, Job>,
    /// Whether the daemon beside the chat streams turns and stops them when asked.
    daemon_turns: DaemonTurns,
    /// Ctrl-D came while a job ran: the chat leaves once what is queued has run.
    leaving: bool,
    frame: usize,
}

impl<'e> Chat<'e> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        backend: &'e ChatBackend<'e>,
        opts: ChatOptions,
        input: Input<'e>,
        writer: Option<&'e mut dyn Write>,
        width: usize,
        tx: Sender<Event>,
        rx: Receiver<Event>,
        measure: Option<&'e dyn Fn() -> Option<usize>>,
    ) -> Self {
        let daemon = backend.daemon();
        let lane_view = LaneView::of(daemon, opts.lane);
        let model_label = if opts.synthetic {
            "synthetic".to_string()
        } else {
            lane_view.label()
        };
        let summarizer_label = match backend {
            ChatBackend::Live { .. } => lane_view.label(),
            ChatBackend::Local { .. } => model_label.clone(),
        };
        let narrator = match backend {
            ChatBackend::Local { model, .. } => Some(Arc::new(Narrator::new(Arc::clone(model)))),
            ChatBackend::Live { .. } => None,
        };
        let rich = matches!(input, Input::Keys(_)) && opts.stream_output && writer.is_some();
        Self {
            backend,
            daemon,
            narrator,
            input,
            out: Out::new(writer, opts.stream_output, rich, width.max(20)),
            tx,
            rx,
            measure,
            agent: daemon.bundle().agent.name.clone(),
            session: opts.session,
            lane: opts.lane,
            trust: opts.trust,
            interactive: opts.interactive,
            synthetic: opts.synthetic,
            turns: 0,
            commands: 0,
            new_seq: 0,
            transcript: Vec::new(),
            lane_view,
            model_label,
            summarizer_label,
            last_input_tokens: None,
            last_usage: None,
            chat_usage: TurnUsage::default(),
            seq: 0,
            queue: VecDeque::new(),
            detached: HashMap::new(),
            daemon_turns: DaemonTurns::Unknown,
            leaving: false,
            frame: 0,
        }
    }

    fn keys_mode(&self) -> bool {
        matches!(self.input, Input::Keys(_))
    }

    fn summary(self) -> ChatSummary {
        ChatSummary {
            agent: self.agent,
            mode: self.backend.mode_label().to_string(),
            session: self.session,
            lane: self.lane.as_str().to_string(),
            trust: trust_str(self.trust).to_string(),
            turns: self.turns,
            commands: self.commands,
            lines: self.out.lines,
            transcript: self.transcript,
        }
    }

    fn command(&mut self, entry: Value) {
        self.transcript.push(entry);
    }

    fn run<'s>(&mut self, scope: &'s Scope<'s, 'e>) {
        if self.out.rich {
            // Bracketed paste: a pasted block arrives as one message, new lines and all.
            self.out.write("\x1b[?2004h");
        }
        self.banner();
        loop {
            let line = match self.queue.pop_front() {
                Some(line) => {
                    let (prompt, cols) = self.prompt();
                    self.out.commit(&prompt, cols, &line);
                    line
                }
                None if self.leaving => {
                    self.leave(true);
                    break;
                }
                None => match self.next_line() {
                    Next::Line(line) => line,
                    Next::Leave => {
                        self.leave(true);
                        break;
                    }
                    Next::End => {
                        self.leave(false);
                        break;
                    }
                },
            };
            if !self.handle(scope, &line) {
                break;
            }
        }
        if self.out.rich {
            self.out.write("\x1b[?2004l");
        }
    }

    fn banner(&mut self) {
        if !self.interactive {
            return;
        }
        let endpoint = match self.backend {
            ChatBackend::Live { addr, .. } => format!("daemon@{addr}"),
            ChatBackend::Local { .. } => "local".into(),
        };
        let rest = format!(
            "agent={} session={} lane={} trust={} mode={endpoint} (type /help or /quit)",
            self.agent,
            self.session,
            self.lane.as_str(),
            trust_str(self.trust)
        );
        let styled = format!("{} {rest}", self.out.paint.bold("ouro-v2 chat:"));
        self.out.styled(&format!("ouro-v2 chat: {rest}"), &styled);
        let hint = format!(
            "{} answers. Enter sends; Alt-Enter adds a line; Ctrl-C stops a turn; Ctrl-D leaves.",
            self.model_label
        );
        let hint = self.out.paint.dim(&hint);
        self.out.chrome(&hint);
    }

    /// `ouro[session]> `, styled, and how many columns it takes.
    fn prompt(&self) -> (String, usize) {
        let plain = format!("ouro[{}]> ", self.session);
        (self.out.paint.accent(&plain), plain.chars().count())
    }

    // ---- Reading -------------------------------------------------------------------------------

    fn next_line(&mut self) -> Next {
        if self.keys_mode() {
            return self.next_keyed_line();
        }
        let prompt = self.interactive && self.out.stream;
        let mut buf = String::new();
        loop {
            if prompt {
                self.out.write(&format!("ouro[{}]> ", self.session));
            }
            buf.clear();
            let read = match &mut self.input {
                Input::Lines(reader) => reader.read_line(&mut buf),
                Input::Keys(_) => return Next::End,
            };
            match read {
                Ok(0) => return Next::End,
                Ok(_) => {}
                Err(e) => {
                    self.out.line(format!("error reading stdin: {e}"));
                    return Next::End;
                }
            }
            let input = buf.trim();
            if !input.is_empty() {
                return Next::Line(input.to_string());
            }
        }
    }

    fn next_keyed_line(&mut self) -> Next {
        if let Some(width) = self.measure.and_then(|m| m()) {
            self.out.width = width.max(20);
        }
        self.draw_prompt();
        loop {
            let key = match &mut self.input {
                Input::Keys(k) => k.pending.pop_front(),
                Input::Lines(_) => return Next::End,
            };
            if let Some(key) = key {
                if let Some(next) = self.prompt_key(key) {
                    return next;
                }
                continue;
            }
            if matches!(&self.input, Input::Keys(k) if k.closed) {
                self.commit_prompt();
                return Next::End;
            }
            match self.rx.recv() {
                Ok(Event::Keys(bytes)) => self.queue_keys(&bytes),
                Ok(Event::KeysClosed) => self.keys_closed(),
                Ok(Event::Done { seq, result }) => {
                    self.late(seq, result);
                    self.draw_prompt();
                }
                Ok(_) => {}
                Err(_) => return Next::End,
            }
        }
    }

    fn queue_keys(&mut self, bytes: &[u8]) {
        if let Input::Keys(k) = &mut self.input {
            let keys = k.decoder.feed(bytes);
            k.pending.extend(keys);
        }
    }

    fn keys_closed(&mut self) {
        if let Input::Keys(k) = &mut self.input {
            let tail = k.decoder.flush();
            k.pending.extend(tail);
            k.closed = true;
        }
    }

    fn draw_prompt(&mut self) {
        let (prompt, cols) = self.prompt();
        if let Input::Keys(k) = &self.input {
            let rendered = k.editor.render(&prompt, cols, self.out.width);
            self.out.draw_bottom(&rendered);
        }
    }

    /// Leaves the prompt line, with what it holds, on screen.
    fn commit_prompt(&mut self) {
        let (prompt, cols) = self.prompt();
        let text = match &self.input {
            Input::Keys(k) => k.editor.line(),
            Input::Lines(_) => String::new(),
        };
        self.out.commit(&prompt, cols, &text);
    }

    fn prompt_key(&mut self, key: Key) -> Option<Next> {
        let Input::Keys(k) = &mut self.input else {
            return Some(Next::End);
        };
        let interrupt = key == Key::CtrlC;
        let was_armed = std::mem::replace(&mut k.armed, false);
        let edit = k.editor.apply(key);
        match edit {
            Edit::Redraw => self.draw_prompt(),
            Edit::Nothing => {}
            Edit::Submit(line) => {
                let (prompt, cols) = self.prompt();
                self.out.commit(&prompt, cols, &line);
                let line = line.trim();
                if !line.is_empty() {
                    return Some(Next::Line(line.to_string()));
                }
                self.draw_prompt();
            }
            Edit::Interrupt { cleared: true } => self.draw_prompt(),
            Edit::Interrupt { cleared: false } => {
                self.commit_prompt();
                if interrupt && was_armed {
                    return Some(Next::Leave);
                }
                if let Input::Keys(k) = &mut self.input {
                    k.armed = true;
                }
                let hint = self
                    .out
                    .paint
                    .dim("(press Ctrl-C again or Ctrl-D to leave)");
                self.out.chrome(&hint);
                self.draw_prompt();
            }
            Edit::Eof => {
                self.commit_prompt();
                return Some(Next::Leave);
            }
            Edit::ClearScreen => {
                self.out.clear_screen();
                self.draw_prompt();
            }
            Edit::Complete => {
                let options = match &mut self.input {
                    Input::Keys(k) => k.editor.complete(SLASH_COMMANDS),
                    Input::Lines(_) => Vec::new(),
                };
                if !options.is_empty() {
                    self.out.clear_bottom();
                    let listed = self.out.paint.dim(&options.join("  "));
                    self.out.chrome(&listed);
                }
                self.draw_prompt();
            }
        }
        None
    }

    // ---- Doing -------------------------------------------------------------------------------

    /// Runs one line of input: a message or a slash command. `false` ends the chat.
    fn handle<'s>(&mut self, scope: &'s Scope<'s, 'e>, input: &str) -> bool {
        if !input.starts_with('/') {
            self.turns += 1;
            let job = Job::Turn {
                session: self.session.clone(),
                message: input.to_string(),
            };
            self.start(scope, job);
            return true;
        }
        let mut parts = input.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();
        self.commands += 1;
        match cmd {
            "/quit" | "/exit" => {
                self.command(json!({"type": "command", "command": cmd, "ok": true}));
                self.leave(true);
                return false;
            }
            "/help" => self.help(),
            "/status" => self.status(),
            "/model" => self.model(&rest),
            "/effort" => self.effort(&rest),
            "/cancel" => self.cancel(),
            "/sessions" => self.sessions(),
            "/resume" => self.resume(&rest),
            "/new" => self.new_session(&rest),
            "/skills" => self.skills(),
            "/tools" => self.tools(),
            "/habits" => self.habits(),
            "/approvals" => self.approvals(&rest),
            "/approve" | "/deny" => self.decide(scope, cmd, &rest),
            "/compact" => self.compact(scope),
            "/reflect" => self.reflect(scope),
            "/doctor" => self.doctor(scope),
            other => self.unknown(other),
        }
        true
    }

    /// Leaving with a turn paused on an approval would strand it silently, so say so.
    fn leave(&mut self, goodbye: bool) {
        if let Some(note) = waiting_note(self.backend, &self.session) {
            self.out.line(note);
        }
        if !self.detached.is_empty() {
            self.out.line(format!(
                "note: {} turn(s) this chat stopped waiting for still run in the daemon; their replies are saved to their sessions",
                self.detached.len()
            ));
        }
        if goodbye {
            self.out.line("goodbye.");
        }
    }

    /// Starts `job` on a thread of its own and waits for it, showing its progress.
    fn start<'s>(&mut self, scope: &'s Scope<'s, 'e>, job: Job) {
        self.seq += 1;
        let seq = self.seq;
        let hold_keys = matches!(&self.input, Input::Keys(k) if !k.pending.is_empty());
        let mut run = Running {
            seq,
            job: job.clone(),
            started: Instant::now(),
            streamed: false,
            tools: Vec::new(),
            called: Vec::new(),
            stopping: false,
            taken: false,
            stop_when_taken: false,
            steered: Vec::new(),
            hold_keys,
        };
        if let Job::Decide { tool, approved, .. } = &job {
            let verb = if *approved { "approving" } else { "declining" };
            let note = self.out.paint.dim(&format!("↳ {verb} `{tool}`"));
            self.out.chrome(&note);
        }
        let (lane, trust) = (self.lane, self.trust);
        let tx = self.tx.clone();
        match (self.backend, &self.narrator) {
            (ChatBackend::Local { .. }, Some(narrator)) => {
                narrator.watch(seq, tx.clone());
                let narrator = Arc::clone(narrator);
                let daemon = self.daemon;
                scope.spawn(move || {
                    let done = DoneGuard::new(seq, tx.clone());
                    narrator.bind(seq);
                    let model: Arc<dyn ModelExecutor> = narrator;
                    let result = match job {
                        Job::Turn { session, message } => {
                            let mut req = TurnRequest::new(&session, &message);
                            req.lane = lane;
                            req.trust = trust;
                            req.transport = Some("cli".into());
                            let mut on_delta = |text: &str| {
                                let _ = tx.send(Event::Delta {
                                    seq,
                                    text: text.to_string(),
                                });
                            };
                            daemon
                                .run_turn_arc_streaming(&req, model, &mut on_delta)
                                .map(|r| r.to_json())
                                .map_err(|e| e.to_string())
                        }
                        Job::Decide {
                            session,
                            checkpoint,
                            digest,
                            approved,
                            ..
                        } => {
                            let answer = ApprovalAnswer {
                                checkpoint_id: checkpoint,
                                digest,
                                approved,
                                actor_trust: trust,
                            };
                            daemon
                                .decide_approval_arc(&answer, Some(&session), lane, model)
                                .map(|r| r.to_json())
                                .map_err(|e| e.to_string())
                        }
                    };
                    done.send(result);
                });
            }
            (ChatBackend::Live { client, .. }, _) => {
                let client = client.clone();
                let streams = self.daemon_turns != DaemonTurns::Whole;
                // Not scoped: Ctrl-C stops waiting for a turn the daemon cannot stop, and
                // leaving the chat must not wait for the daemon to finish one.
                thread::spawn(move || {
                    let done = DoneGuard::new(seq, tx.clone());
                    let result = match job {
                        Job::Turn { session, message } => daemon_turn(
                            &client,
                            seq,
                            &tx,
                            &session,
                            json!({
                                "message": message,
                                "lane": lane.as_str(),
                                "trust": trust_str(trust),
                            }),
                            streams,
                        ),
                        Job::Decide {
                            session,
                            checkpoint,
                            digest,
                            approved,
                            ..
                        } => client.decide_approval(
                            &checkpoint,
                            &decision_body(&digest, approved, &session, lane, trust),
                        ),
                    };
                    done.send(result);
                });
            }
            (ChatBackend::Local { .. }, None) => {
                let _ = tx.send(Event::Done {
                    seq,
                    result: Err("no model to run the turn on".into()),
                });
            }
        }
        match self.wait(&mut run) {
            Waited::Done(result) => self.finish(run, result),
            Waited::Detached => self.detach(run),
        }
    }

    fn wait(&mut self, run: &mut Running) -> Waited {
        loop {
            let event = if self.out.rich {
                match self.rx.recv_timeout(TICK) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => {
                        self.frame += 1;
                        self.draw_status(run, false);
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        return Waited::Done(Err("the chat lost track of the turn".into()));
                    }
                }
            } else {
                match self.rx.recv() {
                    Ok(event) => event,
                    Err(_) => return Waited::Done(Err("the chat lost track of the turn".into())),
                }
            };
            match event {
                Event::Done { seq, result } if seq == run.seq => return Waited::Done(result),
                Event::Done { seq, result } => self.late(seq, result),
                Event::Delta { seq, text } if seq == run.seq => {
                    if self.out.rich && !text.trim().is_empty() {
                        run.streamed = true;
                    }
                    if self.out.rich {
                        self.out.delta(&text);
                    }
                }
                Event::ToolStarted {
                    seq,
                    id,
                    name,
                    input,
                } if seq == run.seq => {
                    if self.out.rich {
                        self.out.tool_started(&id, &tool_started(&name, &input));
                    }
                    run.called.push(name.clone());
                    run.tools.push(ToolRow {
                        id,
                        label: tool_label(&name, &input),
                        name,
                    });
                }
                Event::ToolFinished { seq, id, end, took } if seq == run.seq => {
                    if let Some(at) = run.tools.iter().position(|t| t.id == id) {
                        let row = run.tools.remove(at);
                        if self.out.rich {
                            self.out
                                .tool_finished(&row.id, &tool_finished(&row.label, &end, took));
                        }
                    }
                }
                Event::Sent { seq, streamed } => {
                    self.daemon_turns = if streamed {
                        DaemonTurns::Streamed
                    } else {
                        DaemonTurns::Whole
                    };
                    if seq == run.seq {
                        run.taken = true;
                        if run.stop_when_taken
                            && let Some(waited) = self.stop_taken(run)
                        {
                            return waited;
                        }
                        self.draw_status(run, false);
                    }
                }
                Event::Keys(bytes) => {
                    if let Some(waited) = self.turn_keys(&bytes, run) {
                        return waited;
                    }
                }
                Event::KeysClosed => self.keys_closed(),
                _ => {}
            }
        }
    }

    /// Whether Ctrl-C can only stop the chat waiting for a turn: the daemon beside it predates
    /// stopping turns.
    fn waits_only(&self) -> bool {
        matches!(self.backend, ChatBackend::Live { .. }) && self.daemon_turns == DaemonTurns::Whole
    }

    /// The spinner line under a running job, with whatever is being typed.
    fn draw_status(&mut self, run: &Running, typed: bool) {
        if !self.out.rich {
            return;
        }
        let Input::Keys(k) = &self.input else {
            return;
        };
        if typed && self.out.col > 0 && !k.editor.is_empty() {
            // Typing shows on a line of its own, even in the middle of a reply.
            self.out.break_line();
        }
        let live = matches!(self.backend, ChatBackend::Live { .. });
        // An approval's resumed turn, or any turn of a daemon that predates streamed turns,
        // shows nothing until it ends.
        let whole = live && (self.waits_only() || matches!(run.job, Job::Decide { .. }));
        let label = if run.stopping {
            "stopping"
        } else if whole {
            "waiting for the daemon"
        } else if !run.tools.is_empty() {
            "running tools"
        } else {
            "thinking"
        };
        let spin = spinner(self.frame, label, run.started.elapsed());
        let rendered = if k.editor.is_empty() {
            let hint = if self.waits_only() {
                "Ctrl-C stops waiting; type to steer"
            } else {
                "Ctrl-C stops it; type to steer"
            };
            let line = self.out.fit(&format!("{spin} · {hint}"));
            format!("\r\x1b[2K{}", self.out.paint.dim(&line))
        } else {
            let prefix = format!("{spin} › ");
            let cols = prefix.chars().count();
            k.editor
                .render(&self.out.paint.dim(&prefix), cols, self.out.width)
        };
        self.out.draw_bottom(&rendered);
    }

    fn turn_keys(&mut self, bytes: &[u8], run: &mut Running) -> Option<Waited> {
        let keys = match &mut self.input {
            Input::Keys(k) => k.decoder.feed(bytes),
            Input::Lines(_) => return None,
        };
        if run.hold_keys {
            // Typed ahead of this job: the keys wait for the prompt. Ctrl-C still stops it.
            let stop = keys.contains(&Key::CtrlC);
            if let Input::Keys(k) = &mut self.input {
                k.pending
                    .extend(keys.into_iter().filter(|key| *key != Key::CtrlC));
            }
            return if stop { self.stop(run) } else { None };
        }
        for key in keys {
            if let Some(waited) = self.turn_key(key, run) {
                return Some(waited);
            }
        }
        None
    }

    fn turn_key(&mut self, key: Key, run: &mut Running) -> Option<Waited> {
        let edit = match &mut self.input {
            Input::Keys(k) if key == Key::CtrlC && k.editor.is_empty() => None,
            Input::Keys(k) => Some(k.editor.apply(key)),
            Input::Lines(_) => return None,
        };
        match edit {
            None => return self.stop(run),
            Some(Edit::Submit(line)) => {
                let line = line.trim().to_string();
                if !line.is_empty() {
                    return self.typed_during(run, line);
                }
                self.draw_status(run, true);
            }
            Some(Edit::ClearScreen) => {
                self.out.clear_screen();
                self.draw_status(run, true);
            }
            Some(Edit::Complete) => {
                if let Input::Keys(k) = &mut self.input {
                    k.editor.complete(SLASH_COMMANDS);
                }
                self.draw_status(run, true);
            }
            Some(Edit::Redraw | Edit::Interrupt { .. }) => self.draw_status(run, true),
            // Ctrl-D on an empty line: leave, once this job ends rather than in the middle of it.
            Some(Edit::Eof) if !self.leaving => {
                self.leaving = true;
                let hint = if self.waits_only() {
                    "(leaving when this turn ends; Ctrl-C stops waiting for it now)"
                } else {
                    "(leaving when this turn ends; Ctrl-C stops it now)"
                };
                let hint = self.out.paint.dim(hint);
                self.out.chrome(&hint);
                self.draw_status(run, false);
            }
            Some(Edit::Nothing | Edit::Eof) => {}
        }
        None
    }

    /// A line entered while a job runs: `/cancel` stops it, other commands wait for it, and a
    /// message steers it (or, when it cannot take guidance, goes next).
    fn typed_during(&mut self, run: &mut Running, line: String) -> Option<Waited> {
        if line == "/cancel" {
            return self.stop(run);
        }
        if line.starts_with('/') {
            self.out
                .quiet(&format!("↳ queued {line}: it runs when this turn ends"));
            self.queue.push_back(line);
            self.draw_status(run, false);
            return None;
        }
        let session = run.job.session().to_string();
        let steered = match self.backend {
            ChatBackend::Local { .. } => self
                .daemon
                .steer_turn(None, &session, &line)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            ChatBackend::Live { client, .. } => client.steer_turn(&session, &line).map(|_| ()),
        };
        let shown = clip(&one_line(&line), 60);
        match steered {
            Ok(()) => {
                self.out.quiet(&format!("↳ steering: {shown}"));
                run.steered.push(line);
            }
            Err(_) => {
                self.out.quiet(&format!(
                    "↳ queued: {shown} (the turn cannot take guidance now, so it goes next)"
                ));
                self.queue.push_back(line);
            }
        }
        self.draw_status(run, false);
        None
    }

    /// Ctrl-C (or `/cancel`) while a job runs: the turn is asked to stop, in process or in the
    /// daemon, and ends at its current step. A daemon turn the daemon cannot stop is left to
    /// finish while the chat stops waiting for it.
    fn stop(&mut self, run: &mut Running) -> Option<Waited> {
        // A daemon that has not taken the turn yet cannot stop it, and if it never does, a
        // second Ctrl-C must still get the person out.
        if self.waits_only() || run.stop_when_taken {
            return Some(Waited::Detached);
        }
        if run.stopping {
            let hint = self
                .out
                .paint
                .dim("(still stopping: the turn ends as soon as its current step lets go)");
            self.out.chrome(&hint);
        } else {
            match self.backend {
                ChatBackend::Local { .. } => {
                    if let Some(narrator) = &self.narrator {
                        narrator.cancel(run.seq);
                    }
                }
                ChatBackend::Live { .. } if matches!(run.job, Job::Turn { .. }) && !run.taken => {
                    run.stop_when_taken = true;
                }
                ChatBackend::Live { client, .. } => {
                    if let Err(why) = self.ask_daemon_to_stop(client, run.job.session()) {
                        if let Some(why) = why {
                            self.out.quiet(&format!("↳ {why}"));
                        }
                        return Some(Waited::Detached);
                    }
                }
            }
            run.stopping = true;
        }
        self.draw_status(run, false);
        None
    }

    /// The daemon took a turn that Ctrl-C already asked to stop: it stops it now, or, when it
    /// cannot, the chat stops waiting for it.
    fn stop_taken(&mut self, run: &mut Running) -> Option<Waited> {
        run.stop_when_taken = false;
        let ChatBackend::Live { client, .. } = self.backend else {
            return None;
        };
        if self.waits_only() {
            return Some(Waited::Detached);
        }
        match self.ask_daemon_to_stop(client, run.job.session()) {
            Ok(()) => None,
            Err(why) => {
                if let Some(why) = why {
                    self.out.quiet(&format!("↳ {why}"));
                }
                Some(Waited::Detached)
            }
        }
    }

    /// Asks the daemon to stop the turn running in `session`. `Err` says why it will not stop
    /// (nothing, when the daemon predates stopping turns), so the chat stops waiting instead.
    fn ask_daemon_to_stop(
        &mut self,
        client: &ControlClient,
        session: &str,
    ) -> Result<(), Option<String>> {
        let path = format!("/v1/turns/{}/cancel", encode_segment(session));
        match client.post(&path, &json!({})) {
            Ok((code, v)) if (200..300).contains(&code) && v["cancelled"] == json!(true) => Ok(()),
            Ok((code, v)) if (200..300).contains(&code) => {
                let why = v["summary"].as_str().unwrap_or("it found no turn to stop");
                Err(Some(format!("the daemon did not stop this turn: {why}")))
            }
            Ok((code, v)) if not_found(code, &v) => {
                self.daemon_turns = DaemonTurns::Whole;
                Err(None)
            }
            Ok((code, v)) => Err(Some(format!(
                "the daemon did not stop this turn: {}",
                http_error(code, &v)
            ))),
            Err(e) => Err(Some(format!(
                "could not ask the daemon to stop this turn: {e}"
            ))),
        }
    }

    fn detach(&mut self, run: Running) {
        self.out.end_reply();
        self.out.quiet(&format!(
            "⏹ stopped waiting; the daemon still finishes this turn and saves its reply to session `{}`",
            run.job.session()
        ));
        if let Job::Turn { session, message } = &run.job {
            self.command(json!({
                "type": "turn",
                "session": session,
                "user": message,
                "status": "detached",
            }));
        }
        self.detached.insert(run.seq, run.job);
        self.out.gap();
    }

    /// A reply from a daemon turn the chat stopped waiting for.
    fn late(&mut self, seq: u64, result: Result<Value, String>) {
        let Some(job) = self.detached.remove(&seq) else {
            return;
        };
        self.out.clear_bottom();
        let what = match &job {
            Job::Turn { message, .. } => format!("“{}”", clip(&one_line(message), 40)),
            Job::Decide { tool, .. } => format!("the decision on `{tool}`"),
        };
        match result {
            Ok(v) => {
                self.account(&v);
                let text = v["text"].as_str().unwrap_or("");
                self.out.quiet(&format!("↳ the reply to {what} came in:"));
                self.out.line(text);
                if let Job::Turn { session, message } = &job {
                    self.command(json!({
                        "type": "turn",
                        "session": session,
                        "user": message,
                        "status": v["status"].as_str().unwrap_or("completed"),
                        "assistant": text,
                        "late": true,
                    }));
                }
            }
            Err(e) => self.out.line(format!("↳ the turn for {what} failed: {e}")),
        }
        self.out.gap();
    }

    fn account(&mut self, report: &Value) {
        if let Some(n) = report
            .pointer("/usage/input_tokens")
            .and_then(Value::as_u64)
        {
            self.last_input_tokens = Some(n);
        }
        if let Some(usage) = TurnUsage::of(report) {
            self.last_usage = Some(usage);
            self.chat_usage.add(&usage);
        }
    }

    /// Tells how a job ended.
    fn finish(&mut self, mut run: Running, result: Result<Value, String>) {
        if let Some(narrator) = &self.narrator {
            narrator.unwatch(run.seq);
        }
        let took = run.started.elapsed();
        self.out.end_reply();
        let approval = result
            .as_ref()
            .ok()
            .and_then(|v| v.get("approval"))
            .filter(|a| !a.is_null())
            .cloned();
        let status = match &result {
            Ok(v) => v["status"].as_str().unwrap_or("completed").to_string(),
            Err(_) => "failed".to_string(),
        };
        let stopped = run.stopping && (result.is_err() || status == "cancelled");
        // Calls still open: the one the turn paused on waits, the rest stopped with the turn.
        for row in std::mem::take(&mut run.tools) {
            let end = match &approval {
                Some(a) if a["tool"].as_str() == Some(row.name.as_str()) => ToolEnd::Waiting,
                Some(_) => continue,
                None if result.is_err() || status == "cancelled" => ToolEnd::Stopped,
                None => continue,
            };
            if self.out.rich {
                self.out
                    .tool_finished(&row.id, &tool_finished(&row.label, &end, None));
            }
        }
        match (&run.job, result) {
            (Job::Turn { session, message }, Ok(v)) => {
                self.account(&v);
                let text = v["text"].as_str().unwrap_or("");
                self.command(json!({
                    "type": "turn",
                    "session": session,
                    "user": message,
                    "status": status,
                    "assistant": text,
                    "approval": approval.clone().unwrap_or(Value::Null),
                    "usage": v.get("usage").cloned().unwrap_or(Value::Null),
                    "steps": v["steps"],
                    "tools": run.called,
                    "steered": run.steered,
                    "took_ms": took.as_millis() as u64,
                }));
                if let Some(a) = &approval {
                    self.approval_notice(a);
                } else if stopped {
                    self.stopped_line();
                } else if run.streamed {
                    self.out.keep(text);
                } else if !self.out.rich || !text.is_empty() {
                    self.out.line(text);
                }
                self.footer(&v, took);
                self.resend_undelivered(&v, &run);
            }
            (Job::Turn { session, message }, Err(e)) => {
                if stopped {
                    self.stopped_line();
                } else {
                    self.out.styled(
                        &format!("error: {e}"),
                        &self.out.paint.red(&format!("error: {e}")),
                    );
                }
                self.command(json!({
                    "type": "turn",
                    "session": session,
                    "user": message,
                    "ok": false,
                    "status": if stopped { "cancelled" } else { "failed" },
                    "error": e,
                }));
                self.footer(&Value::Null, took);
            }
            (
                Job::Decide {
                    session,
                    checkpoint,
                    tool,
                    approved,
                    ..
                },
                Ok(v),
            ) => {
                self.account(&v);
                let text = v["text"].as_str().unwrap_or("");
                let head = if *approved {
                    format!("approved `{tool}` (checkpoint {checkpoint}); the turn went on")
                } else {
                    format!(
                        "declined `{tool}` (checkpoint {checkpoint}); the turn ended without running it"
                    )
                };
                self.out.line(head);
                if let Some(a) = &approval {
                    self.approval_notice(a);
                } else if !text.is_empty() {
                    self.out.line(text);
                }
                self.command(json!({
                    "type": "command",
                    "command": if *approved { "/approve" } else { "/deny" },
                    "ok": true,
                    "checkpoint_id": checkpoint,
                    "tool": tool,
                    "session": session,
                    "data": v,
                }));
                self.footer(&v, took);
            }
            (
                Job::Decide {
                    checkpoint,
                    tool,
                    approved,
                    ..
                },
                Err(e),
            ) => {
                self.out.line(format!("approval error: {e}"));
                self.command(json!({
                    "type": "command",
                    "command": if *approved { "/approve" } else { "/deny" },
                    "ok": false,
                    "checkpoint_id": checkpoint,
                    "tool": tool,
                    "error": e,
                }));
            }
        }
        self.out.gap();
    }

    fn stopped_line(&mut self) {
        let line = "⏹ stopped: the turn ended where it was; send a message to carry on";
        let styled = self.out.paint.yellow(line);
        self.out.styled(line, &styled);
    }

    /// The line under a turn, in a terminal: what it cost and how long it took.
    fn footer(&mut self, report: &Value, took: Duration) {
        if !self.out.rich {
            return;
        }
        let steps = report["steps"].as_u64().unwrap_or(0);
        let line = footer(TurnUsage::of(report), steps, took);
        self.out.quiet(&line);
    }

    /// Guidance sent after the turn's last step never reached it: send it as the next message.
    fn resend_undelivered(&mut self, report: &Value, run: &Running) {
        let missed = report["undelivered_guidance"].as_u64().unwrap_or(0) as usize;
        if missed == 0 || run.steered.is_empty() {
            return;
        }
        let missed: Vec<String> = run
            .steered
            .iter()
            .rev()
            .take(missed)
            .rev()
            .cloned()
            .collect();
        self.out.quiet(&format!(
            "↳ the turn ended before it read {} message(s) you sent while it ran; they go next",
            missed.len()
        ));
        for line in missed.into_iter().rev() {
            self.queue.push_front(line);
        }
    }

    fn approval_notice(&mut self, a: &Value) {
        let cp = a["checkpoint_id"].as_str().unwrap_or("");
        let tool = a["tool"].as_str().unwrap_or("tool");
        let call = tool_label(tool, &a["arguments"]);
        let line =
            format!("approval needed: `{call}`; `/approve {cp}` runs it, `/deny {cp}` declines it");
        let styled = self.out.paint.yellow(&line);
        self.out.styled(&line, &styled);
    }

    /// Runs a command's `work` on a thread of its own, with the spinner going, and returns what
    /// it returned. Keys typed meanwhile wait for the prompt.
    fn busy<'s, T, F>(
        &mut self,
        scope: &'s Scope<'s, 'e>,
        label: &str,
        work: F,
    ) -> Result<T, String>
    where
        T: Send + 's,
        F: FnOnce() -> T + Send + 's,
    {
        self.seq += 1;
        let seq = self.seq;
        let tx = self.tx.clone();
        let handle = scope.spawn(move || {
            let _ready = ReadyGuard { seq, tx };
            work()
        });
        let started = Instant::now();
        loop {
            let event = if self.out.rich {
                let line = self.out.fit(&spinner(self.frame, label, started.elapsed()));
                let line = format!("\r\x1b[2K{}", self.out.paint.dim(&line));
                self.out.draw_bottom(&line);
                match self.rx.recv_timeout(TICK) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => {
                        self.frame += 1;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match self.rx.recv() {
                    Ok(event) => event,
                    Err(_) => break,
                }
            };
            match event {
                Event::Ready { seq: done } if done == seq => break,
                Event::Keys(bytes) => {
                    let keys = match &mut self.input {
                        Input::Keys(k) => k.decoder.feed(&bytes),
                        Input::Lines(_) => Vec::new(),
                    };
                    if keys.contains(&Key::CtrlC) {
                        let hint = self
                            .out
                            .paint
                            .dim(&format!("({label} cannot be stopped; it ends on its own)"));
                        self.out.chrome(&hint);
                    }
                    if let Input::Keys(k) = &mut self.input {
                        k.pending
                            .extend(keys.into_iter().filter(|key| *key != Key::CtrlC));
                    }
                }
                Event::KeysClosed => self.keys_closed(),
                Event::Done { seq, result } => self.late(seq, result),
                _ => {}
            }
        }
        self.out.clear_bottom();
        handle
            .join()
            .map_err(|_| format!("{label} stopped unexpectedly"))
    }

    // ---- Commands ------------------------------------------------------------------------------

    fn help(&mut self) {
        for line in help_text(self.keys_mode()) {
            self.out.line(line);
        }
        self.command(json!({
            "type": "command",
            "command": "/help",
            "ok": true,
            "commands": SLASH_COMMANDS,
        }));
    }

    fn status(&mut self) {
        let st = match self.backend.status() {
            Ok(st) => st,
            Err(e) => {
                self.command(json!({
                    "type": "command",
                    "command": "/status",
                    "ok": false,
                    "error": e,
                }));
                self.out.line(format!("status error: {e}"));
                return;
            }
        };
        let status_label = st["status"].as_str().unwrap_or("unknown");
        let paused = st["paused"].as_bool().unwrap_or(false);
        let approvals = st["pending_approvals"].as_u64().unwrap_or(0);
        let jobs = st["running_jobs"].as_u64().unwrap_or(0);
        let active = st["active_turns"].as_array().cloned().unwrap_or_default();
        let children = running_children(self.daemon.bundle().root());
        let used = self.backend.session_text_tokens(&self.session);
        let sub_agents = match &children {
            Ok(n) => format!("{n} sub-agent(s) running"),
            Err(e) => format!("sub-agents unknown ({e})"),
        };
        let mut out = vec![
            format!(
                "status: agent={} state={status_label} mode={} session={} lane={} trust={}",
                self.agent,
                self.backend.mode_label(),
                self.session,
                self.lane.as_str(),
                trust_str(self.trust)
            ),
            format!(
                "  model: {}; effort: {}",
                self.model_label,
                self.lane_view.effort_label()
            ),
            format!(
                "  context: {}",
                context_line(&self.lane_view, used, self.last_input_tokens)
            ),
            format!("  cache: {}", cache_line(self.last_usage, self.chat_usage)),
            format!(
                "  work: {approvals} approval(s) waiting; {jobs} job(s) running; {} turn(s) running; {sub_agents}{}",
                active.len(),
                if paused { "; paused" } else { "" }
            ),
        ];
        if !active.is_empty() {
            let now = self.daemon.clock().now_ms();
            out.push(format!("  running: {}", running_line(&active, now)));
        }
        out.push(format!("  senses: {}", senses_line(&st)));
        self.command(json!({
            "type": "command",
            "command": "/status",
            "ok": true,
            "model": self.model_label,
            "lane": self.lane_view.to_json(),
            "context": {
                "context_window": self.lane_view.context_window,
                "compacts_at": self.lane_view.compacts_at,
                "session_text_tokens_estimate": used,
                "last_turn_input_tokens": self.last_input_tokens,
            },
            "cache": {
                "last_turn": self.last_usage.as_ref().map(usage_json),
                "chat": usage_json(&self.chat_usage),
            },
            "work": {
                "approvals": approvals,
                "jobs": jobs,
                "turns": active.len(),
                "sub_agents": children.as_ref().ok(),
                "paused": paused,
            },
            "data": st,
        }));
        for line in out {
            self.out.line(line);
        }
    }

    fn model(&mut self, rest: &[&str]) {
        let other = LaneView::of(
            self.daemon,
            match self.lane {
                LaneName::Outward => LaneName::Inner,
                LaneName::Inner => LaneName::Outward,
            },
        );
        let source = if self.synthetic {
            format!("--synthetic; agent.json names {}", self.lane_view.label())
        } else {
            "from agent.json".into()
        };
        let mut out = vec![
            format!(
                "model: {} answers the {} lane ({source}); {} window, compaction starts at {}",
                self.model_label,
                self.lane.as_str(),
                tokens(self.lane_view.context_window),
                tokens(self.lane_view.compacts_at)
            ),
            format!("  {} lane: {}", other.lane.as_str(), other.label()),
            format!(
                "  to change it: ouro use --agent {} --lane {} --provider <provider> --model <model>",
                self.agent,
                self.lane.as_str()
            ),
        ];
        if !rest.is_empty() {
            out.push("  /model only shows the model; chat cannot switch it.".into());
        }
        self.command(json!({
            "type": "command",
            "command": "/model",
            "ok": true,
            "model": self.model_label,
            "synthetic": self.synthetic,
            "lanes": [self.lane_view.to_json(), other.to_json()],
        }));
        for line in out {
            self.out.line(line);
        }
    }

    fn effort(&mut self, rest: &[&str]) {
        let lane = self.lane.as_str();
        let mut out = vec![match self.lane_view.effort {
            Some(_) => format!(
                "effort: {} on the {lane} lane ({})",
                self.lane_view.effort_label(),
                self.lane_view.label()
            ),
            None => format!(
                "effort: provider default on the {lane} lane ({}); agent.json sets none",
                self.lane_view.label()
            ),
        }];
        out.push(format!(
            "  to change it: set \"effort\" to low, medium, high, xhigh or max on the `{lane}` lane in agent.json"
        ));
        if !rest.is_empty() {
            out.push("  /effort only shows the effort; chat cannot change it.".into());
        }
        self.command(json!({
            "type": "command",
            "command": "/effort",
            "ok": true,
            "lane": lane,
            "effort": self.lane_view.effort.map(Effort::as_str),
            "effort_supported": self.lane_view.effort_supported,
        }));
        for line in out {
            self.out.line(line);
        }
    }

    /// What Ctrl-C does to a turn in flight, for this backend and keyboard.
    fn interrupt_hint(&self) -> &'static str {
        match self.keys_mode() {
            true if self.waits_only() => {
                "While a turn runs, Ctrl-C stops waiting for it (the daemon still finishes it and saves the reply to this session); a message typed then steers it."
            }
            true => {
                "While a turn runs, Ctrl-C stops it and keeps this chat open; a message typed then steers it."
            }
            false => "Each message runs to completion before the next line is read.",
        }
    }

    /// `/cancel` at the prompt: no turn of this chat is running, so it declines the approvals
    /// this session's paused turns wait on.
    fn cancel(&mut self) {
        let waiting = match self.backend.session_approvals(&self.session) {
            Ok(waiting) => waiting,
            Err(e) => {
                self.command(json!({
                    "type": "command",
                    "command": "/cancel",
                    "ok": false,
                    "error": e,
                }));
                self.out.line(format!("cancel error: {e}"));
                return;
            }
        };
        if waiting.is_empty() {
            self.command(json!({
                "type": "command",
                "command": "/cancel",
                "ok": true,
                "cancelled": [],
            }));
            self.out.line(format!(
                "nothing to cancel: no turn in session `{}` is waiting on an approval.",
                self.session
            ));
            let hint = self.interrupt_hint();
            self.out.line(format!("  {hint}"));
            return;
        }
        let mut cancelled = Vec::new();
        let mut errors = Vec::new();
        for a in &waiting {
            let cp = a["checkpoint_id"].as_str().unwrap_or("");
            let dg = a["digest"].as_str().unwrap_or("");
            let tool = a["tool"].as_str().unwrap_or("tool");
            match self
                .backend
                .decide_approval(cp, dg, false, &self.session, self.lane, self.trust)
            {
                Ok(v) => {
                    self.account(&v);
                    let reply = v["text"].as_str().unwrap_or("");
                    self.out.line(format!(
                        "cancelled: declined `{tool}` (checkpoint {cp}); the turn ended without running it"
                    ));
                    if !reply.is_empty() {
                        self.out.line(reply);
                    }
                    cancelled.push(json!({"checkpoint_id": cp, "tool": tool, "data": v}));
                }
                Err(e) => {
                    self.out
                        .line(format!("could not cancel `{tool}` (checkpoint {cp}): {e}"));
                    errors.push(json!({"checkpoint_id": cp, "tool": tool, "error": e}));
                }
            }
        }
        self.command(json!({
            "type": "command",
            "command": "/cancel",
            "ok": errors.is_empty(),
            "cancelled": cancelled,
            "errors": errors,
        }));
    }

    fn sessions(&mut self) {
        let val = match self.backend.conversations() {
            Ok(val) => val,
            Err(e) => {
                self.command(json!({
                    "type": "command",
                    "command": "/sessions",
                    "ok": false,
                    "error": e,
                }));
                self.out.line(format!("sessions error: {e}"));
                return;
            }
        };
        let list = val["conversations"].as_array().cloned().unwrap_or_default();
        self.command(json!({
            "type": "command",
            "command": "/sessions",
            "ok": true,
            "count": list.len(),
            "active": self.session,
            "data": val,
        }));
        if list.is_empty() {
            self.out.line(format!(
                "sessions: none saved yet (active: {})",
                self.session
            ));
            return;
        }
        self.out.line(format!("sessions ({}):", list.len()));
        for c in &list {
            let id = c["id"].as_str().unwrap_or("");
            let count = c["message_count"].as_u64().unwrap_or(0);
            let preview = c["last_preview"]
                .as_str()
                .or_else(|| c["preview"].as_str())
                .unwrap_or("");
            let marker = if id == self.session { "*" } else { " " };
            self.out
                .line(format!("  {marker} {id} ({count} msg) {preview}"));
        }
    }

    fn resume(&mut self, rest: &[&str]) {
        let Some(target) = rest.first().copied().filter(|s| !s.is_empty()) else {
            self.command(json!({
                "type": "command",
                "command": "/resume",
                "ok": false,
                "error": "missing session id",
            }));
            self.out.line("usage: /resume <session-id>");
            return;
        };
        self.session = target.to_string();
        match self.backend.conversation(&self.session) {
            Ok(conv) => {
                let count = conv["message_count"].as_u64().unwrap_or(0);
                self.command(json!({
                    "type": "command",
                    "command": "/resume",
                    "ok": true,
                    "session": self.session,
                    "message_count": count,
                }));
                self.out.line(format!(
                    "resumed session `{}` ({count} message(s))",
                    self.session
                ));
                if let Some(msgs) = conv["messages"].as_array() {
                    let start = msgs.len().saturating_sub(4);
                    for m in &msgs[start..] {
                        let role = m["role"].as_str().unwrap_or("?");
                        let text = m["text"].as_str().unwrap_or("");
                        self.out.line(format!("  [{role}] {text}"));
                    }
                }
            }
            Err(e) => {
                self.command(json!({
                    "type": "command",
                    "command": "/resume",
                    "ok": false,
                    "session": self.session,
                    "error": e,
                }));
                self.out.line(format!(
                    "switched to session `{}` (could not load history: {e})",
                    self.session
                ));
            }
        }
    }

    fn new_session(&mut self, rest: &[&str]) {
        self.new_seq += 1;
        self.session = match rest.first().copied().filter(|s| !s.is_empty()) {
            Some(custom) => custom.to_string(),
            None => format!("chat-{}-{}", self.daemon.clock().now_ms(), self.new_seq),
        };
        self.command(json!({
            "type": "command",
            "command": "/new",
            "ok": true,
            "session": self.session,
        }));
        self.out
            .line(format!("started new session `{}`", self.session));
    }

    fn skills(&mut self) {
        let mut items: Vec<(String, String)> = self
            .daemon
            .extensions()
            .skill_list()
            .into_iter()
            .map(|s| (s.name.clone(), s.description.clone()))
            .collect();
        for s in &self.daemon.bundle().skills {
            if !items.iter().any(|(n, _)| n == &s.name) {
                items.push((s.name.clone(), String::new()));
            }
        }
        items.sort_by(|a, b| a.0.cmp(&b.0));
        let names: Vec<String> = items.iter().map(|(n, _)| n.clone()).collect();
        self.command(json!({
            "type": "command",
            "command": "/skills",
            "ok": true,
            "skills": names,
        }));
        self.out.line(format!("skills ({}):", items.len()));
        for (name, desc) in items {
            let summary = first_sentence(&desc);
            if summary.is_empty() {
                self.out.line(format!("  - {name}"));
            } else {
                self.out.line(format!("  - {name}: {summary}"));
            }
        }
    }

    fn tools(&mut self) {
        if let ChatBackend::Live { addr, .. } = self.backend {
            // Listing tools here would load this process's own copy of the daemon's state
            // (jobs, sub-agents) beside the live daemon's, so ask the daemon instead.
            let why = "the daemon runs this agent's tools and does not list them over its Control API yet";
            self.command(json!({
                "type": "command",
                "command": "/tools",
                "ok": false,
                "error": why,
            }));
            self.out.line(format!(
                "tools: {why} (daemon at {addr}); ask the agent which tools it has"
            ));
            return;
        }
        match self.daemon.tool_descriptors() {
            Ok(descs) => {
                let names: Vec<String> = descs.iter().map(|d| d.name.clone()).collect();
                self.command(json!({
                    "type": "command",
                    "command": "/tools",
                    "ok": true,
                    "tools": names,
                }));
                self.out.line(format!("tools ({}):", descs.len()));
                for d in descs {
                    let summary = first_sentence(&d.description);
                    self.out
                        .line(format!("  - {} [{:?}]: {summary}", d.name, d.effect));
                }
            }
            Err(e) => {
                self.command(json!({
                    "type": "command",
                    "command": "/tools",
                    "ok": false,
                    "error": e.to_string(),
                }));
                self.out.line(format!("tools error: {e}"));
            }
        }
    }

    fn habits(&mut self) {
        let habits = &self.daemon.bundle().habits;
        let summary_list: Vec<Value> = habits
            .iter()
            .map(|h| {
                json!({
                    "file": h.file,
                    "title": h.title,
                    "cadence": h.cadence,
                    "status": h.status,
                    "last_run": h.last_run,
                })
            })
            .collect();
        self.command(json!({
            "type": "command",
            "command": "/habits",
            "ok": true,
            "habits": summary_list,
        }));
        if habits.is_empty() {
            self.out.line("habits: none configured");
            return;
        }
        self.out.line(format!("habits ({}):", habits.len()));
        for h in habits {
            let cadence = h.cadence.as_deref().unwrap_or("manual");
            let status = h.status.as_deref().unwrap_or("active");
            let last = h.last_run.as_deref().unwrap_or("never");
            self.out.line(format!(
                "  - {} [cadence={cadence}, status={status}, last_run={last}]",
                h.title
            ));
        }
    }

    fn approvals(&mut self, rest: &[&str]) {
        if let Some(&sub @ ("approve" | "deny")) = rest.first() {
            self.decide_by_digest(sub, rest);
            return;
        }
        let val = match self.backend.approvals() {
            Ok(val) => val,
            Err(e) => {
                self.command(json!({
                    "type": "command",
                    "command": "/approvals",
                    "ok": false,
                    "error": e,
                }));
                self.out.line(format!("approvals error: {e}"));
                return;
            }
        };
        let list = val["approvals"].as_array().cloned().unwrap_or_default();
        self.command(json!({
            "type": "command",
            "command": "/approvals",
            "ok": true,
            "count": list.len(),
            "data": val,
        }));
        if list.is_empty() {
            self.out.line("approvals: none pending");
            return;
        }
        self.out
            .line(format!("pending approvals ({}):", list.len()));
        for a in &list {
            let id = a["checkpoint_id"].as_str().unwrap_or("");
            let tool = a["tool"].as_str().unwrap_or("");
            let dg = a["digest"].as_str().unwrap_or("");
            let session = a["session_id"].as_str().unwrap_or("?");
            let args = render::tool_args(&a["arguments"]);
            self.out.line(format!(
                "  - {id} tool={tool} digest={dg} session={session}{}",
                if args.is_empty() {
                    String::new()
                } else {
                    format!(": {args}")
                }
            ));
        }
        self.out.line(
            "  `/approve <id>` runs one, `/deny <id>` declines it; the start of an id is enough",
        );
    }

    /// `/approvals approve|deny <checkpoint> <digest>`: the long form, decided at once.
    fn decide_by_digest(&mut self, sub: &str, rest: &[&str]) {
        let (Some(&cp), Some(&dg)) = (rest.get(1), rest.get(2)) else {
            self.out
                .line(format!("usage: /approvals {sub} <checkpoint-id> <digest>"));
            return;
        };
        let approved = sub == "approve";
        match self
            .backend
            .decide_approval(cp, dg, approved, &self.session, self.lane, self.trust)
        {
            Ok(v) => {
                self.account(&v);
                let status = v["status"].as_str().unwrap_or("completed");
                let text = v["text"].as_str().unwrap_or("");
                self.out
                    .line(format!("approval {cp} {sub}d ({status}): {text}"));
                self.command(json!({
                    "type": "command",
                    "command": "/approvals",
                    "decision": sub,
                    "checkpoint_id": cp,
                    "ok": true,
                    "data": v,
                }));
            }
            Err(e) => {
                self.out.line(format!("approval error: {e}"));
                self.command(json!({
                    "type": "command",
                    "command": "/approvals",
                    "decision": sub,
                    "checkpoint_id": cp,
                    "ok": false,
                    "error": e,
                }));
            }
        }
    }

    /// `/approve <id>` and `/deny <id>`: the approval by its id (or the start of it), decided
    /// with its own digest; the paused turn resumes or ends here, like any turn.
    fn decide<'s>(&mut self, scope: &'s Scope<'s, 'e>, cmd: &str, rest: &[&str]) {
        let approved = cmd == "/approve";
        let refuse = |chat: &mut Self, why: String| {
            chat.command(json!({
                "type": "command",
                "command": cmd,
                "ok": false,
                "error": why,
            }));
            chat.out.line(why);
        };
        let Some(&wanted) = rest.first() else {
            refuse(
                self,
                format!("usage: {cmd} <approval-id>; `/approvals` lists the ones waiting"),
            );
            return;
        };
        let list = match self.backend.approvals() {
            Ok(val) => val["approvals"].as_array().cloned().unwrap_or_default(),
            Err(e) => {
                refuse(self, format!("approvals error: {e}"));
                return;
            }
        };
        let id_of = |a: &Value| a["checkpoint_id"].as_str().unwrap_or("").to_string();
        let exact: Vec<&Value> = list.iter().filter(|a| id_of(a) == wanted).collect();
        let found = if exact.is_empty() {
            list.iter()
                .filter(|a| id_of(a).starts_with(wanted))
                .collect()
        } else {
            exact
        };
        let a = match found.as_slice() {
            [one] => (*one).clone(),
            [] => {
                refuse(
                    self,
                    format!(
                        "no approval `{wanted}` is waiting; `/approvals` lists the ones that are"
                    ),
                );
                return;
            }
            many => {
                refuse(
                    self,
                    format!(
                        "`{wanted}` matches {} approvals; type more of its id",
                        many.len()
                    ),
                );
                return;
            }
        };
        let session = a["session_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.session)
            .to_string();
        let job = Job::Decide {
            session,
            checkpoint: id_of(&a),
            digest: a["digest"].as_str().unwrap_or("").to_string(),
            tool: a["tool"].as_str().unwrap_or("tool").to_string(),
            approved,
        };
        self.start(scope, job);
    }

    fn compact<'s>(&mut self, scope: &'s Scope<'s, 'e>) {
        let session = self.session.clone();
        let (lane, trust) = (self.lane, self.trust);
        match self.backend {
            ChatBackend::Local { model, .. } => {
                let daemon = self.daemon;
                let model = Arc::clone(model);
                let target = session.clone();
                let done = self
                    .busy(scope, "compacting", move || {
                        compact_local(daemon, model, &target, lane, trust)
                    })
                    .and_then(|r| r);
                match done {
                    Ok(Compaction { data, kind }) => {
                        let label = self.summarizer_label.clone();
                        let line = compaction_line(&session, &data, &kind.describe(&label), "");
                        self.command(json!({
                            "type": "command",
                            "command": "/compact",
                            "ok": true,
                            "mode": kind.mode(),
                            "summary": kind.to_json(&label),
                            "data": data,
                        }));
                        self.out.line(line);
                    }
                    Err(e) => self.compact_failed(&e),
                }
            }
            ChatBackend::Live { client, addr, .. } => {
                let client = client.clone();
                let path = format!("/v1/sessions/{}/compact", encode_segment(&session));
                let body = json!({"lane": lane.as_str(), "trust": trust_str(trust)});
                let done = self
                    .busy(scope, "compacting", move || client.post_turn(&path, &body))
                    .and_then(|r| r);
                match done {
                    Ok((code, data)) if (200..300).contains(&code) => {
                        // The daemon names the model it summarized with; that wins over this
                        // chat's reading of agent.json, which may be older.
                        let label = match data["model"].as_str() {
                            Some(m) if Some(m) != self.lane_view.model.as_deref() => m.to_string(),
                            _ => self.summarizer_label.clone(),
                        };
                        let (mode, how) = daemon_compaction(&data, &label);
                        let line = compaction_line(&session, &data, &how, " in the daemon");
                        self.command(json!({
                            "type": "command",
                            "command": "/compact",
                            "ok": true,
                            "mode": mode,
                            "summary": {"kind": mode, "model": label, "why": data["why"]},
                            "data": data,
                        }));
                        self.out.line(line);
                    }
                    Ok((code, data)) if not_found(code, &data) => {
                        let why = "the daemon has no compaction endpoint yet";
                        self.command(json!({
                            "type": "command",
                            "command": "/compact",
                            "ok": false,
                            "error": why,
                        }));
                        self.out.line(format!(
                            "compact: {why} (daemon at {addr}), so nothing changed; it still compacts session `{session}` itself before a turn passes {} tokens",
                            tokens(self.lane_view.compacts_at)
                        ));
                    }
                    Ok((code, data)) => self.compact_failed(&http_error(code, &data)),
                    Err(e) => self.compact_failed(&e),
                }
            }
        }
    }

    fn compact_failed(&mut self, e: &str) {
        self.command(json!({
            "type": "command",
            "command": "/compact",
            "ok": false,
            "error": e,
        }));
        self.out.line(format!("compact error: {e}"));
    }

    fn reflect<'s>(&mut self, scope: &'s Scope<'s, 'e>) {
        let session = self.session.clone();
        let target = session.clone();
        let done = match self.backend {
            ChatBackend::Local { .. } => {
                let daemon = self.daemon;
                self.busy(scope, "reflecting", move || {
                    daemon
                        .reflect_session(&target)
                        .map_err(|e| e.to_string())
                        .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
                })
                .and_then(|r| r)
            }
            ChatBackend::Live { client, addr, .. } => {
                let client = client.clone();
                let path = format!("/v1/sessions/{}/reflect", encode_segment(&target));
                let reply = self
                    .busy(scope, "reflecting", move || {
                        client.post_turn(&path, &json!({}))
                    })
                    .and_then(|r| r);
                match reply {
                    Ok((code, data)) if (200..300).contains(&code) => Ok(data),
                    Ok((code, data)) if not_found(code, &data) => {
                        let why = "the daemon has no reflection endpoint yet";
                        self.command(json!({
                            "type": "command",
                            "command": "/reflect",
                            "ok": false,
                            "error": why,
                        }));
                        self.out.line(format!(
                            "reflect: {why} (daemon at {addr}), so nothing was reflected"
                        ));
                        return;
                    }
                    Ok((code, data)) => Err(http_error(code, &data)),
                    Err(e) => Err(e),
                }
            }
        };
        match done {
            Ok(data) => {
                for line in reflection_lines(&session, &data) {
                    self.out.line(line);
                }
                self.command(json!({
                    "type": "command",
                    "command": "/reflect",
                    "ok": true,
                    "data": data,
                }));
            }
            Err(e) => {
                self.command(json!({
                    "type": "command",
                    "command": "/reflect",
                    "ok": false,
                    "error": e,
                }));
                self.out.line(format!("reflect error: {e}"));
            }
        }
    }

    fn doctor<'s>(&mut self, scope: &'s Scope<'s, 'e>) {
        let daemon = self.daemon;
        let checked = self.busy(scope, "checking", move || {
            let mut data = daemon.doctor();
            imessage_health::extend_doctor(daemon, &mut data);
            data
        });
        match checked {
            Ok(data) => {
                let (healthy, lines) = doctor_lines(&data);
                for line in lines {
                    self.out.line(line);
                }
                self.command(json!({
                    "type": "command",
                    "command": "/doctor",
                    "ok": true,
                    "healthy": healthy,
                    "data": data,
                }));
            }
            Err(e) => {
                self.command(json!({
                    "type": "command",
                    "command": "/doctor",
                    "ok": false,
                    "error": e,
                }));
                self.out.line(format!("doctor error: {e}"));
            }
        }
    }

    fn unknown(&mut self, other: &str) {
        let hint = match did_you_mean(other, SLASH_COMMANDS) {
            Some(s) => format!("did you mean `{s}`? Type /help for commands."),
            None => "type /help for available commands.".into(),
        };
        self.command(json!({
            "type": "command",
            "command": other,
            "ok": false,
            "error": format!("unknown command `{other}`"),
        }));
        self.out.line(format!("unknown command `{other}`; {hint}"));
    }
}

// ---- Words ---------------------------------------------------------------------------------------

fn help_text(keys: bool) -> Vec<String> {
    let mut lines: Vec<String> = vec![
        "Commands:".into(),
        "  /help                               Show available slash commands".into(),
        "  /status                             Show model, effort, context, cache, work, and senses"
            .into(),
        "  /model                              Show the model each lane uses and how to change it"
            .into(),
        "  /effort                             Show the reasoning effort this lane asks for".into(),
        "  /sessions                           List saved conversation sessions".into(),
        "  /resume <id>                        Switch to an existing session and show recent turns"
            .into(),
        "  /new [id]                           Start a fresh conversation session".into(),
        "  /skills                             List loaded bundle and plugin skills".into(),
        "  /tools                              List available built-in and MCP tools".into(),
        "  /habits                             List bundle habits and cadences".into(),
        "  /approvals                          List the tool calls waiting for your approval"
            .into(),
        "  /approve <id>, /deny <id>           Run or decline one waiting tool call".into(),
        "  /cancel                             Decline the approvals this session waits on"
            .into(),
        "  /compact                            Summarize older history to free context".into(),
        "  /reflect                            Save episodes and promises from this session"
            .into(),
        "  /doctor                             Check the bundle, lanes, senses and self-healing"
            .into(),
        "  /quit, /exit                        Leave the chat session".into(),
    ];
    if keys {
        lines.push(
            "Keys: Enter sends; Alt-Enter or Ctrl-J adds a line; Up and Down recall; Tab completes a command; Ctrl-C stops a turn or clears the line; Ctrl-D leaves. A message typed while a turn runs steers it."
                .into(),
        );
    }
    lines
}

fn first_sentence(text: &str) -> &str {
    text.split(". ").next().unwrap_or(text).trim()
}

fn percent(part: usize, whole: usize) -> String {
    match (part * 100).checked_div(whole) {
        Some(0) if part > 0 => "<1%".into(),
        Some(p) => format!("{p}%"),
        None => "?%".into(),
    }
}

/// `/status`'s context line: how much this session holds, what the last turn sent, and the
/// budget it is measured against.
fn context_line(view: &LaneView, used: Option<usize>, last_input: Option<u64>) -> String {
    let usage = match used {
        Some(n) if n > 0 => format!(
            "~{} tokens of message text in this session ({} of the window)",
            tokens(n),
            percent(n, view.context_window)
        ),
        _ => "no messages in this session yet".into(),
    };
    let last = last_input
        .map(|n| {
            let unit = if n == 1 { "token" } else { "tokens" };
            format!("; the last turn sent {} input {unit}", tokens(n as usize))
        })
        .unwrap_or_default();
    format!(
        "{usage}{last}; {} window, compaction starts at {}",
        tokens(view.context_window),
        tokens(view.compacts_at)
    )
}

/// `/status`'s cache line: how much of the prompts the provider read from its cache.
fn cache_line(last: Option<TurnUsage>, chat: TurnUsage) -> String {
    match last {
        None => "no turn in this chat yet".into(),
        Some(last) => format!(
            "last turn {}; this chat {}",
            last.cache_share(),
            chat.cache_share()
        ),
    }
}

fn usage_json(usage: &TurnUsage) -> Value {
    json!({
        "input_tokens": usage.input,
        "output_tokens": usage.output,
        "cache_read_tokens": usage.cache_read,
        "cache_write_tokens": usage.cache_write,
    })
}

/// `cli \`chat\` for 3s, teams \`conv-1\` for 2m 05s`: the turns running now.
fn running_line(active: &[Value], now_ms: u64) -> String {
    let mut parts: Vec<String> = active
        .iter()
        .take(3)
        .map(|t| {
            let transport = t["transport"].as_str().unwrap_or("?");
            let session = t["session_id"].as_str().unwrap_or("?");
            match t["started_ms"].as_u64() {
                Some(at) => format!(
                    "{transport} `{session}` for {}",
                    elapsed(Duration::from_millis(now_ms.saturating_sub(at)))
                ),
                None => format!("{transport} `{session}`"),
            }
        })
        .collect();
    if active.len() > 3 {
        parts.push(format!("{} more", active.len() - 3));
    }
    parts.join(", ")
}

/// Sub-agents the bundle's records say are running, read without loading the daemon's state,
/// so asking beside a live daemon changes nothing.
fn running_children(bundle_root: &Path) -> Result<usize, String> {
    let db = bundle_db_path(bundle_root);
    if !db.is_file() {
        return Ok(0);
    }
    let store = ArcStore::open(&db).map_err(|e| e.to_string())?;
    let records = store.list(SUBAGENT_ARC_KIND).map_err(|e| e.to_string())?;
    Ok(records
        .iter()
        .filter(|r| r.body["state"].as_str() == Some("running"))
        .count())
}

/// `compacted session \`s\`: 8 -> 3 message(s), ~2k -> ~400 tokens; <how>`.
fn compaction_line(session: &str, data: &Value, how: &str, place: &str) -> String {
    let count = |k: &str| data[k].as_u64().unwrap_or(0);
    let size = |k: &str| tokens(data[k].as_u64().unwrap_or(0) as usize);
    if data["compacted"] != json!(true) {
        return format!(
            "session `{session}` already compact ({} message(s), ~{} tokens); {how}",
            count("before_messages"),
            size("before_tokens"),
        );
    }
    let frame = if data["work_frame"]
        .as_str()
        .is_some_and(|f| !f.trim().is_empty())
    {
        "; the active work frame carried over"
    } else {
        ""
    };
    format!(
        "compacted session `{session}`{place}: {} -> {} message(s), ~{} -> ~{} tokens; {how}{frame}",
        count("before_messages"),
        count("after_messages"),
        size("before_tokens"),
        size("after_tokens"),
    )
}

/// What the daemon's compaction report says about who wrote the summary: its mode and the words
/// for it.
fn daemon_compaction(data: &Value, model: &str) -> (String, String) {
    let why = data["why"].as_str().unwrap_or("");
    let compacted = data["compacted"] == json!(true);
    let mode = data["mode"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| if compacted { "compacted" } else { "none" }.to_string());
    let how = match mode.as_str() {
        "none" => "nothing to summarize".to_string(),
        "model" => format!("summarized by {model}"),
        "mechanical" if why.is_empty() => "mechanical summary, no model wrote it".to_string(),
        "mechanical" => format!("mechanical summary, no model wrote it: {why}"),
        "partial" => {
            format!("summarized by {model}, but part of the summary is mechanical ({why})")
        }
        _ => "the daemon summarized it".to_string(),
    };
    (mode, how)
}

/// What `/reflect` found, from a session reflection report.
fn reflection_lines(session: &str, data: &Value) -> Vec<String> {
    let list = |k: &str| data[k].as_array().cloned().unwrap_or_default();
    let episodes = list("episodes_saved");
    let promises = list("promises");
    let opened = list("obligations_opened");
    let kept = list("obligations_fulfilled");
    let skipped = list("skipped");
    let proposals = data
        .pointer("/psyche/proposals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut lines = Vec::new();
    if episodes.len() + promises.len() + opened.len() + kept.len() + proposals.len() == 0 {
        lines.push(format!(
            "reflected on session `{session}`: nothing new to keep"
        ));
    } else {
        lines.push(format!(
            "reflected on session `{session}`: {} episode(s) saved, {} promise(s) found, {} obligation(s) opened, {} kept, {} psyche line(s) proposed",
            episodes.len(),
            promises.len(),
            opened.len(),
            kept.len(),
            proposals.len()
        ));
    }
    for p in promises.iter().take(5) {
        let quote = clip(&one_line(p["quotedSnippet"].as_str().unwrap_or("")), 80);
        let kind = p["kind"].as_str().unwrap_or("promise").replace('_', " ");
        let status = p["status"].as_str().unwrap_or("open");
        let due = p
            .pointer("/dueHint/text")
            .and_then(Value::as_str)
            .map(|d| format!(", due {d}"))
            .unwrap_or_default();
        let at = format!(
            "{}#{}",
            p["sessionId"].as_str().unwrap_or(session),
            p["turnIndex"].as_u64().unwrap_or(0)
        );
        lines.push(format!(
            "  promise: “{quote}” ({kind}, {status}{due}) [{at}]"
        ));
    }
    if promises.len() > 5 {
        lines.push(format!("  … and {} more promise(s)", promises.len() - 5));
    }
    for id in episodes.iter().take(3).filter_map(Value::as_str) {
        lines.push(format!("  episode saved: {id}"));
    }
    for p in proposals.iter().take(3) {
        let file = match p["target"].as_str() {
            Some("lore") => "LORE.md",
            _ => "TACIT.md",
        };
        let line = clip(&one_line(p["line"].as_str().unwrap_or("")), 80);
        lines.push(format!(
            "  psyche: proposes “{line}” for {file}; nothing is written until someone applies it"
        ));
    }
    if !skipped.is_empty() {
        let mut reasons: Vec<String> = skipped
            .iter()
            .filter_map(|s| s["reason"].as_str())
            .map(|r| r.replace('_', " "))
            .collect();
        reasons.sort();
        reasons.dedup();
        lines.push(format!(
            "  skipped {} stretch(es) of turns: {}",
            skipped.len(),
            reasons.join(", ")
        ));
    }
    lines
}

/// `/doctor`'s report: whether every check passed, and the lines that say so.
fn doctor_lines(data: &Value) -> (bool, Vec<String>) {
    let checks = data["checks"].as_array().cloned().unwrap_or_default();
    let failing: Vec<String> = checks
        .iter()
        .filter(|c| c["ok"] != json!(true))
        .filter_map(|c| c["check"].as_str().map(str::to_string))
        .collect();
    let healing = &data["self_healing"];
    let healing = if healing.is_null() {
        "not checked".to_string()
    } else if healing["healthy"] == json!(true) {
        "ok".to_string()
    } else {
        let breaches: Vec<String> = healing["breaches"]
            .as_array()
            .map(|b| {
                b.iter()
                    .filter_map(Value::as_str)
                    .map(|c| c.replace('_', " "))
                    .collect()
            })
            .unwrap_or_default();
        if breaches.is_empty() {
            "needs attention".to_string()
        } else {
            breaches.join(", ")
        }
    };
    let count = |k: &str| {
        data.pointer(&format!("/summary/{k}"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let mut lines = Vec::new();
    if failing.is_empty() {
        lines.push(format!(
            "doctor: all {} checks pass; self-healing {healing}",
            checks.len()
        ));
    } else {
        lines.push(format!(
            "doctor: {} of {} checks fail ({} error(s), {} warning(s)): {}",
            failing.len(),
            checks.len(),
            count("error"),
            count("warning"),
            failing.join(", ")
        ));
        lines.push(format!("  self-healing: {healing}"));
    }
    let findings: Vec<&Value> = data["diagnostics"]
        .as_array()
        .map(|d| {
            d.iter()
                .filter(|d| matches!(d["severity"].as_str(), Some("error" | "warning")))
                .collect()
        })
        .unwrap_or_default();
    for d in findings.iter().take(5) {
        let sev = d["severity"].as_str().unwrap_or("warning");
        let code = d["code"].as_str().unwrap_or("finding");
        let msg = d["message"].as_str().unwrap_or("");
        match d["repair"].as_str().filter(|r| !r.is_empty()) {
            Some(fix) => lines.push(format!("  [{sev}] {code}: {msg} Fix: {fix}")),
            None => lines.push(format!("  [{sev}] {code}: {msg}")),
        }
    }
    if findings.len() > 5 {
        lines.push(format!(
            "  … and {} more; `ouro-v2 doctor` lists them all",
            findings.len() - 5
        ));
    }
    (failing.is_empty(), lines)
}

/// Leaving with a turn paused on an approval would strand it silently, so say so.
fn waiting_note(backend: &ChatBackend<'_>, session: &str) -> Option<String> {
    let waiting = backend.session_approvals(session).ok()?;
    if waiting.is_empty() {
        return None;
    }
    Some(format!(
        "note: {} approval(s) in session `{session}` still wait; `/cancel` in `ouro-v2 chat --session {session}` declines them, or decide with `ouro-v2 approvals --session {session}`",
        waiting.len()
    ))
}

/// A path segment as the Control API reads it.
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The daemon answered that it has no such route: it predates the endpoint.
fn not_found(code: u16, body: &Value) -> bool {
    code == 404 && body.pointer("/error/code").and_then(Value::as_str) == Some("not_found")
}

fn http_error(code: u16, body: &Value) -> String {
    let msg = body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("request failed");
    format!("HTTP {code}: {msg}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::{
        Effect, StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
    };
    use ouro_daemon::SyntheticModel;
    use std::io::Cursor;
    use std::sync::atomic::AtomicUsize;

    fn make_bundle(dir: &Path) -> std::path::PathBuf {
        make_bundle_with(
            dir,
            json!({"provider": "synthetic", "model": "synthetic-1"}),
        )
    }

    fn make_bundle_with(dir: &Path, outward: Value) -> std::path::PathBuf {
        let root = dir.join("repl-agent.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::create_dir_all(root.join("habits")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name": "repl-agent",
                "outward": outward,
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
                "senses": {"cli": {"enabled": true}},
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
        std::fs::write(
            root.join("habits/daily.md"),
            "---\ntitle: Daily sweep\ncadence: daily\nstatus: active\n---\nCheck things.\n",
        )
        .unwrap();
        root
    }

    fn opts(session: &str) -> ChatOptions {
        ChatOptions {
            session: session.into(),
            lane: LaneName::Outward,
            trust: Trust::Family,
            interactive: false,
            stream_output: false,
            synthetic: false,
        }
    }

    fn chat(backend: &ChatBackend<'_>, session: &str, script: &str) -> ChatSummary {
        let mut cursor = Cursor::new(script.as_bytes().to_vec());
        run_chat(backend, opts(session), &mut cursor, None)
    }

    /// Fills `session` with enough history that `/compact` has something to summarize.
    fn long_history(daemon: &Daemon, session: &str) {
        for i in 0..4 {
            let message = format!("turn {i}: {}", "the quarterly numbers ".repeat(45));
            let report = daemon
                .run_turn(&TurnRequest::new(session, &message), &SyntheticModel)
                .unwrap();
            assert_eq!(report.status, "completed");
        }
    }

    /// The summary kinds `/compact` left in the session's saved history.
    fn summary_kinds(root: &Path, session: &str) -> Vec<String> {
        let path = root.join(format!("state/sessions/{session}.history.json"));
        let history: Vec<Message> =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        history
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                ContentBlock::CompactionSummary { kind, .. } => Some(
                    serde_json::to_value(kind)
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_string(),
                ),
                _ => None,
            })
            .collect()
    }

    /// A port nothing listens on, so a live client aimed at it fails fast.
    fn dead_client() -> ControlClient {
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        ControlClient::new(format!("http://{addr}"), "unused")
    }

    #[test]
    fn non_tty_piped_chat_handles_all_slash_commands_and_turns() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        let backend = ChatBackend::Local {
            daemon: &daemon,
            model: Arc::new(SyntheticModel),
        };
        let script = "\
/help
/status
hello world
/status
/model
/effort
/cancel
/sessions
/new second-session
second turn
/resume repl-main
/skills
/tools
/habits
/approvals
/approve
/deny nope
/compact
/reflect
/doctor
/statuz
/quit
should-not-run
";
        let summary = chat(&backend, "repl-main", script);

        assert_eq!(summary.agent, "repl-agent");
        assert_eq!(summary.mode, "local");
        assert_eq!(summary.turns, 2);
        assert_eq!(summary.commands, 20);
        assert_eq!(summary.session, "repl-main");
        let text = summary.text();
        for expected in [
            "/compact",
            "/cancel",
            "/model",
            "/effort",
            "/approve <id>, /deny <id>",
            "/reflect",
            "/doctor",
            "status: agent=repl-agent state=ready mode=local session=repl-main lane=outward trust=family",
            "  model: synthetic/synthetic-1; effort: provider default",
            "  context: no messages in this session yet; 200k window, compaction starts at 144k",
            "  cache: no turn in this chat yet",
            "(<1% of the window); the last turn sent 1 input token; 200k window",
            "  cache: last turn 0 of 1 input tokens from cache (0%); this chat 0 of 1 input tokens from cache (0%)",
            "  work: 0 approval(s) waiting; 0 job(s) running; 0 turn(s) running; 0 sub-agent(s) running",
            "  senses: cli configured",
            "model: synthetic/synthetic-1 answers the outward lane (from agent.json); 200k window, compaction starts at 144k",
            "  inner lane: synthetic/synthetic-1",
            "  to change it: ouro use --agent repl-agent --lane outward --provider <provider> --model <model>",
            "effort: provider default on the outward lane (synthetic/synthetic-1); agent.json sets none",
            "nothing to cancel: no turn in session `repl-main` is waiting on an approval.",
            "  Each message runs to completion before the next line is read.",
            "synthetic reply: hello world",
            "started new session `second-session`",
            "synthetic reply: second turn",
            "resumed session `repl-main`",
            "skill-management",
            "apply_patch",
            "Daily sweep",
            "approvals: none pending",
            "usage: /approve <approval-id>; `/approvals` lists the ones waiting",
            "no approval `nope` is waiting; `/approvals` lists the ones that are",
            "session `repl-main` already compact (2 message(s), ~",
            "nothing to summarize",
            "reflected on session `repl-main`",
            "doctor: ",
            "did you mean `/status`",
            "goodbye.",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
        assert!(
            text.contains("tokens of message text in this session (<1% of the window)"),
            "{text}"
        );
        assert!(!text.contains("should-not-run"), "{text}");
        assert!(!text.contains("note:"), "nothing was left waiting: {text}");
        assert!(
            !text.contains('\x1b'),
            "piped output has no escapes: {text}"
        );
        assert!(
            !text.contains("tokens: "),
            "piped output has no footer: {text}"
        );
        assert!(!text.contains("Keys:"), "piped help names no keys: {text}");

        let status = summary
            .transcript
            .iter()
            .filter(|t| t["command"] == "/status")
            .nth(1)
            .unwrap();
        assert_eq!(status["model"], "synthetic/synthetic-1");
        assert_eq!(status["lane"]["context_window"], 200_000);
        assert_eq!(status["context"]["compacts_at"], 144_000);
        assert_eq!(status["context"]["last_turn_input_tokens"], 1);
        assert_eq!(status["cache"]["last_turn"]["input_tokens"], 1);
        assert_eq!(status["cache"]["chat"]["output_tokens"], 1);
        assert_eq!(status["work"]["sub_agents"], 0);
        assert!(
            status["context"]["session_text_tokens_estimate"]
                .as_u64()
                .unwrap()
                > 0
        );
        let turn = summary
            .transcript
            .iter()
            .find(|t| t["type"] == "turn")
            .unwrap();
        assert_eq!(turn["status"], "completed");
        assert_eq!(turn["assistant"], "synthetic reply: hello world");
        assert_eq!(turn["usage"]["input_tokens"], 1);
        assert!(turn["took_ms"].is_u64());
        let compact = summary
            .transcript
            .iter()
            .find(|t| t["command"] == "/compact")
            .unwrap();
        assert_eq!(compact["mode"], "none");
        let doctor = summary
            .transcript
            .iter()
            .find(|t| t["command"] == "/doctor")
            .unwrap();
        assert_eq!(doctor["ok"], true);
        assert!(doctor["data"]["checks"].is_array());
        let reflect = summary
            .transcript
            .iter()
            .find(|t| t["command"] == "/reflect")
            .unwrap();
        assert_eq!(reflect["ok"], true);
        assert_eq!(reflect["data"]["session"], "repl-main");
    }

    #[test]
    fn compact_summarizes_with_the_chat_model_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        long_history(&daemon, "long-chat");
        let backend = ChatBackend::Local {
            daemon: &daemon,
            model: Arc::new(SyntheticModel),
        };
        let summary = chat(&backend, "long-chat", "/compact\n");
        let text = summary.text();
        assert!(
            text.contains("compacted session `long-chat`: 8 -> "),
            "{text}"
        );
        assert!(
            text.contains("summarized by synthetic/synthetic-1 ("),
            "says which model wrote it: {text}"
        );
        let compact = &summary.transcript[0];
        assert_eq!(compact["mode"], "model");
        assert_eq!(compact["summary"]["kind"], "model");
        assert_eq!(compact["summary"]["model"], "synthetic/synthetic-1");
        assert!(compact["summary"]["calls"].as_u64().unwrap() >= 1);
        assert_eq!(compact["data"]["before_messages"], 8);
        assert_eq!(summary_kinds(&root, "long-chat"), ["llm"]);
    }

    #[test]
    fn live_chat_never_compacts_the_bundle_itself_or_builds_a_model() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        long_history(&daemon, "live-chat");
        let before =
            std::fs::read_to_string(root.join("state/sessions/live-chat.history.json")).unwrap();
        let builds = AtomicUsize::new(0);
        let backend = ChatBackend::Live {
            daemon: &daemon,
            client: dead_client(),
            addr: "127.0.0.1:9".into(),
            summarizer: Summarizer::new(|| {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(SyntheticModel) as Arc<dyn ModelExecutor>)
            }),
        };
        let summary = chat(
            &backend,
            "live-chat",
            "/model\n/effort\n/compact\n/reflect\n/tools\n",
        );
        let text = summary.text();
        assert_eq!(summary.mode, "daemon");
        assert!(text.contains("model: synthetic/synthetic-1"), "{text}");
        assert!(text.contains("compact error: "), "{text}");
        assert!(text.contains("reflect error: "), "{text}");
        assert!(
            text.contains(
                "tools: the daemon runs this agent's tools and does not list them over its Control API yet (daemon at 127.0.0.1:9)"
            ),
            "{text}"
        );
        assert_eq!(builds.load(Ordering::SeqCst), 0, "the chat built no model");
        let after =
            std::fs::read_to_string(root.join("state/sessions/live-chat.history.json")).unwrap();
        assert_eq!(before, after, "the live daemon's session was left alone");
        assert!(summary_kinds(&root, "live-chat").is_empty());
        let compact = summary
            .transcript
            .iter()
            .find(|t| t["command"] == "/compact")
            .unwrap();
        assert_eq!(compact["ok"], false);
    }

    #[test]
    fn the_summarizer_builds_its_model_once_and_only_when_asked() {
        let builds = AtomicUsize::new(0);
        let summarizer = Summarizer::new(|| {
            builds.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(SyntheticModel) as Arc<dyn ModelExecutor>)
        });
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        summarizer.get().unwrap();
        summarizer.get().unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 1);

        let failing = Summarizer::new(|| Err("no credential".to_string()));
        assert_eq!(failing.get().err().as_deref(), Some("no credential"));
    }

    struct Down;

    impl ModelExecutor for Down {
        fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            Err(ModelError::Unavailable("upstream 503".into()))
        }
    }

    #[test]
    fn a_failing_model_is_reported_as_the_mechanical_fallback_it_caused() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        long_history(&daemon, "outage");
        let backend = ChatBackend::Local {
            daemon: &daemon,
            model: Arc::new(Down),
        };
        let summary = chat(&backend, "outage", "/compact\nhello\n");
        let text = summary.text();
        assert!(
            text.contains(
                "mechanical summary, no model wrote it: the model failed (provider unavailable: upstream 503)"
            ),
            "{text}"
        );
        assert_eq!(summary.transcript[0]["mode"], "mechanical");
        assert_eq!(summary_kinds(&root, "outage"), ["mechanical"]);
        assert!(
            text.contains("error: turn failed: provider unavailable: upstream 503"),
            "a failed turn says why: {text}"
        );
        assert_eq!(summary.transcript[1]["ok"], false);
        assert_eq!(summary.transcript[1]["status"], "failed");
    }

    struct Wire(Arc<AtomicUsize>);

    impl ToolExecutor for Wire {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("wire_money", "Send money.", json!({"type": "object"}))
                    .with_effect(Effect::Consequential, true),
            ]
        }

        fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOutcome::ok("sent")
        }
    }

    #[test]
    fn cancel_declines_the_approval_a_paused_turn_waits_on() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let ran = Arc::new(AtomicUsize::new(0));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_tools(Box::new(Wire(Arc::clone(&ran))));
        let paused = daemon
            .run_turn(
                &TurnRequest::new("pay", r#"/tool wire_money {"amount":5}"#),
                &SyntheticModel,
            )
            .unwrap();
        assert_eq!(paused.status, "awaiting_approval");
        let backend = ChatBackend::Local {
            daemon: &daemon,
            model: Arc::new(SyntheticModel),
        };

        let left = chat(&backend, "pay", "/status\n/quit\n").text();
        assert!(left.contains("  work: 1 approval(s) waiting"), "{left}");
        assert!(
            left.contains(
                "note: 1 approval(s) in session `pay` still wait; `/cancel` in `ouro-v2 chat --session pay` declines them"
            ),
            "leaving warns about the stranded turn: {left}"
        );

        let summary = chat(&backend, "pay", "/cancel\n/approvals\n");
        let text = summary.text();
        assert!(
            text.contains("cancelled: declined `wire_money` (checkpoint "),
            "{text}"
        );
        assert!(text.contains("the turn ended without running it"), "{text}");
        assert!(text.contains("approvals: none pending"), "{text}");
        assert!(!text.contains("note:"), "{text}");
        assert_eq!(ran.load(Ordering::SeqCst), 0, "the declined tool never ran");
        assert_eq!(summary.transcript[0]["ok"], true);
        assert_eq!(summary.transcript[0]["cancelled"][0]["tool"], "wire_money");
    }

    #[test]
    fn the_long_approval_form_still_decides_by_digest() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let ran = Arc::new(AtomicUsize::new(0));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_tools(Box::new(Wire(Arc::clone(&ran))));
        let paused = daemon
            .run_turn(
                &TurnRequest::new("pay", r#"/tool wire_money {"amount":5}"#),
                &SyntheticModel,
            )
            .unwrap();
        let approval = paused.approval.unwrap();
        let cp = approval["checkpoint_id"].as_str().unwrap();
        let dg = approval["digest"].as_str().unwrap();
        let backend = ChatBackend::Local {
            daemon: &daemon,
            model: Arc::new(SyntheticModel),
        };
        let script = format!("/approvals approve {cp}\n/approvals approve {cp} {dg}\n");
        let summary = chat(&backend, "pay", &script);
        let text = summary.text();
        assert!(
            text.contains("usage: /approvals approve <checkpoint-id> <digest>"),
            "{text}"
        );
        assert!(
            text.contains(&format!("approval {cp} approved (completed)")),
            "{text}"
        );
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        assert_eq!(summary.transcript[0]["decision"], "approve");
        assert_eq!(summary.transcript[0]["ok"], true);
    }

    #[test]
    fn effort_and_model_lines_follow_agent_json() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle_with(
            dir.path(),
            json!({"provider": "openai", "model": "gpt-4o", "effort": "high"}),
        );
        let daemon = Daemon::open(&root).unwrap();
        let view = LaneView::of(&daemon, LaneName::Outward);
        assert_eq!(view.context_window, 128_000);
        assert_eq!(
            view.effort_label(),
            "high (not sent: this model takes no effort setting)"
        );

        let backend = ChatBackend::Local {
            daemon: &daemon,
            model: Arc::new(SyntheticModel),
        };
        let mut cursor = Cursor::new(b"/model\n/effort extreme\n".to_vec());
        let mut synthetic = opts("s");
        synthetic.synthetic = true;
        let text = run_chat(&backend, synthetic, &mut cursor, None).text();
        assert!(
            text.contains(
                "model: synthetic answers the outward lane (--synthetic; agent.json names openai/gpt-4o); 128k window"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "effort: high (not sent: this model takes no effort setting) on the outward lane (openai/gpt-4o)"
            ),
            "{text}"
        );
        assert!(text.contains("/effort only shows the effort"), "{text}");

        let supported = make_bundle_with(
            &dir.path().join("b"),
            json!({"provider": "anthropic", "model": "claude-opus-5", "effort": "max"}),
        );
        let view = LaneView::of(&Daemon::open(&supported).unwrap(), LaneName::Outward);
        assert_eq!(view.effort_label(), "max");
        assert_eq!(view.context_window, 1_000_000);
        assert_eq!(view.to_json()["effort"], "max");
        assert_eq!(
            LaneView {
                provider: None,
                model: None,
                ..view.clone()
            }
            .label(),
            "not configured"
        );
        assert_eq!(
            LaneView {
                model: None,
                ..view.clone()
            }
            .label(),
            "anthropic (no model set)"
        );
        assert_eq!(
            LaneView {
                provider: None,
                ..view
            }
            .label(),
            "claude-opus-5 (no provider set)"
        );
    }

    #[test]
    fn token_counts_and_shares_read_naturally() {
        assert_eq!(tokens(850), "850");
        assert_eq!(tokens(1_200), "1.2k");
        assert_eq!(tokens(200_000), "200k");
        assert_eq!(tokens(1_500_000), "1.5M");
        assert_eq!(percent(0, 10), "0%");
        assert_eq!(percent(1, 200_000), "<1%");
        assert_eq!(percent(50, 200), "25%");
        assert_eq!(percent(5, 0), "?%");
        assert_eq!(senses_line(&json!({})), "none configured");
        assert_eq!(
            senses_line(&json!({"senses": {"senses": [
                {"name": "teams", "status": "connected", "paused": true},
                {"id": "cli", "status": "configured"}
            ]}})),
            "teams connected, paused, cli configured"
        );
        assert_eq!(
            cache_line(None, TurnUsage::default()),
            "no turn in this chat yet"
        );
        let last = TurnUsage {
            input: 300,
            output: 20,
            cache_read: 1_100,
            cache_write: 0,
        };
        assert_eq!(
            cache_line(Some(last), last),
            "last turn 1.1k of 1.4k input tokens from cache (78%); this chat 1.1k of 1.4k input tokens from cache (78%)"
        );
    }

    #[test]
    fn running_turns_read_by_transport_session_and_age() {
        let turn = |transport: &str, session: &str, started: u64| json!({"transport": transport, "session_id": session, "started_ms": started});
        let active = vec![
            turn("cli", "chat", 7_000),
            turn("teams", "conv-1", 0),
            json!({"transport": "imessage", "session_id": "dm"}),
            turn("cli", "late", 9_000),
        ];
        assert_eq!(
            running_line(&active, 10_000),
            "cli `chat` for 3.0s, teams `conv-1` for 10s, imessage `dm`, 1 more"
        );
    }

    #[test]
    fn sub_agents_are_counted_from_the_bundle_records_without_loading_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            running_children(dir.path()),
            Ok(0),
            "no database, none running"
        );
        let db = bundle_db_path(dir.path());
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = ArcStore::open(&db).unwrap();
        store
            .put_record(SUBAGENT_ARC_KIND, "a", &json!({"state": "running"}))
            .unwrap();
        store
            .put_record(SUBAGENT_ARC_KIND, "b", &json!({"state": "finished"}))
            .unwrap();
        drop(store);
        assert_eq!(running_children(dir.path()), Ok(1));
        std::fs::write(&db, "not a database").unwrap();
        assert!(running_children(dir.path()).is_err());
    }

    #[test]
    fn help_names_the_keys_only_where_keys_are_read() {
        let lines = help_text(false);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("  /approve <id>, /deny <id>"))
        );
        assert!(!lines.iter().any(|l| l.starts_with("Keys:")));
        let keyed = help_text(true);
        assert!(
            keyed
                .last()
                .unwrap()
                .starts_with("Keys: Enter sends; Alt-Enter or Ctrl-J")
        );
        for cmd in SLASH_COMMANDS {
            let named = keyed.iter().any(|l| l.contains(cmd));
            assert!(named, "/help names {cmd}");
        }
    }

    #[test]
    fn compaction_reports_say_who_wrote_the_summary() {
        let data = json!({
            "compacted": true,
            "before_messages": 8,
            "after_messages": 3,
            "before_tokens": 2_000,
            "after_tokens": 400,
            "work_frame": "goal: ship it",
        });
        assert_eq!(
            compaction_line("s", &data, "summarized by m", " in the daemon"),
            "compacted session `s` in the daemon: 8 -> 3 message(s), ~2k -> ~400 tokens; summarized by m; the active work frame carried over"
        );
        let unchanged = json!({"compacted": false, "before_messages": 2, "before_tokens": 12});
        assert_eq!(
            compaction_line("s", &unchanged, "nothing to summarize", ""),
            "session `s` already compact (2 message(s), ~12 tokens); nothing to summarize"
        );
        let mode = |v: Value| daemon_compaction(&v, "p/m");
        assert_eq!(
            mode(json!({"compacted": true, "mode": "model"})),
            ("model".into(), "summarized by p/m".into())
        );
        assert_eq!(
            mode(json!({"compacted": true, "mode": "mechanical", "why": "no credential"})),
            (
                "mechanical".into(),
                "mechanical summary, no model wrote it: no credential".into()
            )
        );
        assert_eq!(
            mode(json!({"compacted": true, "mode": "mechanical"})).1,
            "mechanical summary, no model wrote it"
        );
        assert_eq!(
            mode(json!({"compacted": true, "mode": "partial", "why": "1 of 2 calls failed"})).1,
            "summarized by p/m, but part of the summary is mechanical (1 of 2 calls failed)"
        );
        assert_eq!(
            mode(json!({"compacted": false})),
            ("none".into(), "nothing to summarize".into())
        );
        assert_eq!(
            mode(json!({"compacted": true})),
            ("compacted".into(), "the daemon summarized it".into())
        );
        let partial = SummaryKind::Partial {
            calls: 2,
            failed: 1,
            error: "503".into(),
        };
        assert_eq!(partial.mode(), "partial");
        assert_eq!(partial.to_json("m")["failed"], 1);
        assert!(
            partial
                .describe("m")
                .contains("1 of 2 model call(s) failed (503)")
        );
        assert_eq!(SummaryKind::None.to_json("m")["kind"], "none");
        let mechanical = SummaryKind::Mechanical { why: "w".into() };
        assert_eq!(mechanical.to_json("m")["why"], "w");
    }

    #[test]
    fn the_probe_tells_model_partial_and_mechanical_summaries_apart() {
        struct Flaky(AtomicUsize);
        impl ModelExecutor for Flaky {
            fn complete(
                &self,
                request: &ModelRequest,
                cancel: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                match self.0.fetch_add(1, Ordering::SeqCst) {
                    0 => SyntheticModel.complete(request, cancel),
                    1 => Ok(Box::new(
                        vec![Err(ModelError::Unavailable("mid-stream".into()))].into_iter(),
                    )),
                    _ => Err(ModelError::Unavailable("down".into())),
                }
            }
        }
        let probe = ProbedModel::new(Arc::new(Flaky(AtomicUsize::new(0))));
        let request = ModelRequest::new("outward", "m", vec![Message::user_text("hi")]);
        let token = CancelToken::new();
        assert_eq!(
            probe.kind(true),
            SummaryKind::Mechanical {
                why: "the model was not called for this history".into()
            }
        );
        let answered: Vec<_> = probe.complete(&request, &token).unwrap().collect();
        assert!(answered.iter().all(Result::is_ok));
        assert_eq!(probe.kind(true), SummaryKind::Model { calls: 1 });
        let failed: Vec<_> = probe.complete(&request, &token).unwrap().collect();
        assert!(failed[0].is_err());
        assert!(probe.complete(&request, &token).is_err());
        assert_eq!(
            probe.kind(true),
            SummaryKind::Partial {
                calls: 3,
                failed: 2,
                error: "provider unavailable: mid-stream".into()
            }
        );
        assert_eq!(probe.kind(false), SummaryKind::None);
    }

    #[test]
    fn reflection_reports_list_promises_episodes_and_proposals() {
        let empty = json!({"session": "s", "episodes_saved": [], "promises": [], "skipped": [],
            "obligations_opened": [], "obligations_fulfilled": [], "psyche": {"proposals": []}});
        assert_eq!(
            reflection_lines("s", &empty),
            ["reflected on session `s`: nothing new to keep"]
        );
        let promise = |i: u64| {
            json!({"quotedSnippet": format!("I'll send the\nnumbers {i}"), "kind": "agent_commitment",
                "status": "open", "dueHint": {"text": "by Friday"}, "sessionId": "s", "turnIndex": i})
        };
        let full = json!({
            "episodes_saved": ["ep-1"],
            "promises": (0..7).map(promise).collect::<Vec<_>>(),
            "obligations_opened": ["o-1"],
            "obligations_fulfilled": [],
            "skipped": [{"reason": "below_salience"}, {"reason": "already_reflected"},
                {"reason": "below_salience"}],
            "psyche": {"proposals": [{"target": "lore", "line": "- Ship small."},
                {"target": "tacit", "line": "- Ask first."}]},
        });
        let lines = reflection_lines("s", &full);
        assert_eq!(
            lines[0],
            "reflected on session `s`: 1 episode(s) saved, 7 promise(s) found, 1 obligation(s) opened, 0 kept, 2 psyche line(s) proposed"
        );
        assert_eq!(
            lines[1],
            "  promise: “I'll send the numbers 0” (agent commitment, open, due by Friday) [s#0]"
        );
        assert!(lines.contains(&"  … and 2 more promise(s)".to_string()));
        assert!(lines.contains(&"  episode saved: ep-1".to_string()));
        assert!(lines.contains(
            &"  psyche: proposes “- Ship small.” for LORE.md; nothing is written until someone applies it"
                .to_string()
        ));
        assert!(lines.iter().any(|l| l.contains("for TACIT.md")));
        assert_eq!(
            lines.last().unwrap(),
            "  skipped 3 stretch(es) of turns: already reflected, below salience"
        );
    }

    #[test]
    fn doctor_reports_fit_on_a_few_lines() {
        let healthy = json!({"checks": [{"check": "bundle", "ok": true}],
            "self_healing": {"healthy": true}, "diagnostics": []});
        assert_eq!(
            doctor_lines(&healthy),
            (
                true,
                vec!["doctor: all 1 checks pass; self-healing ok".to_string()]
            )
        );
        let finding = |i: usize| {
            json!({"severity": if i.is_multiple_of(2) { "error" } else { "warning" }, "code": format!("c{i}"),
                "message": "broken.", "repair": if i == 0 { "run x" } else { "" }})
        };
        let mut findings: Vec<Value> = (0..7).map(finding).collect();
        findings.push(json!({"severity": "info", "code": "fyi", "message": "fine"}));
        let sick = json!({
            "checks": [{"check": "bundle", "ok": true}, {"check": "lanes", "ok": false},
                {"check": "senses", "ok": false}],
            "summary": {"error": 4, "warning": 3},
            "self_healing": {"healthy": false, "breaches": ["stale_lease", "orphan_child"]},
            "diagnostics": findings,
        });
        let (ok, lines) = doctor_lines(&sick);
        assert!(!ok);
        assert_eq!(
            lines[0],
            "doctor: 2 of 3 checks fail (4 error(s), 3 warning(s)): lanes, senses"
        );
        assert_eq!(lines[1], "  self-healing: stale lease, orphan child");
        assert_eq!(lines[2], "  [error] c0: broken. Fix: run x");
        assert_eq!(lines[3], "  [warning] c1: broken.");
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[7], "  … and 2 more; `ouro-v2 doctor` lists them all");
        let unknown = json!({"checks": [{"check": "x", "ok": false}],
            "self_healing": {"healthy": false}});
        assert_eq!(
            doctor_lines(&unknown).1[1],
            "  self-healing: needs attention"
        );
        assert_eq!(
            doctor_lines(&json!({"checks": []})).1[0],
            "doctor: all 0 checks pass; self-healing not checked"
        );
    }

    #[test]
    fn control_api_paths_and_errors_read_cleanly() {
        assert_eq!(encode_segment("chat-1"), "chat-1");
        assert_eq!(encode_segment("a b/c"), "a%20b%2Fc");
        let missing = json!({"ok": false, "error": {"code": "not_found", "message": "no route"}});
        assert!(not_found(404, &missing));
        assert!(!not_found(500, &missing));
        assert!(!not_found(404, &json!({"error": {"code": "unknown_view"}})));
        assert_eq!(http_error(500, &missing), "HTTP 500: no route");
        assert_eq!(http_error(502, &json!({})), "HTTP 502: request failed");
        let body = decision_body("dg", true, "s", LaneName::Inner, Trust::Friend);
        assert_eq!(
            body,
            json!({"digest": "dg", "approved": true, "session": "s", "lane": "inner", "trust": "friend"})
        );
        assert_eq!(trust_str(Trust::Stranger), "stranger");
        assert_eq!(trust_str(Trust::Acquaintance), "acquaintance");
    }

    /// A model that answers from a script: each call takes the next list of events.
    struct Scripted(Mutex<VecDeque<Vec<ModelEvent>>>);

    impl Scripted {
        fn new(calls: Vec<Vec<ModelEvent>>) -> Self {
            Self(Mutex::new(calls.into()))
        }
    }

    impl ModelExecutor for Scripted {
        fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            let events = lock(&self.0).pop_front().unwrap_or_default();
            Ok(Box::new(events.into_iter().map(Ok)))
        }
    }

    fn events(rx: &Receiver<Event>) -> Vec<Event> {
        rx.try_iter().collect()
    }

    #[test]
    fn the_narrator_reports_tool_calls_as_the_model_asks_and_their_results_come_back() {
        let (tx, rx) = mpsc::channel();
        let call = ContentBlock::tool_use("t1", "read_file", json!({"path": "src/lib.rs"}));
        let narrator = Narrator::new(Arc::new(Scripted::new(vec![
            vec![
                ModelEvent::Block(call.clone()),
                ModelEvent::Stop(StopReason::ToolUse),
            ],
            vec![ModelEvent::TextDelta("done".into())],
            vec![ModelEvent::TextDelta("unwatched".into())],
        ])));
        narrator.watch(7, tx);
        narrator.bind(7);
        let token = CancelToken::new();
        let first = ModelRequest::new("outward", "m", vec![Message::user_text("go")]);
        let streamed: Vec<_> = narrator.complete(&first, &token).unwrap().collect();
        assert_eq!(streamed.len(), 2);
        match events(&rx).as_slice() {
            [
                Event::ToolStarted {
                    seq: 7,
                    id,
                    name,
                    input,
                },
            ] => {
                assert_eq!((id.as_str(), name.as_str()), ("t1", "read_file"));
                assert_eq!(input["path"], "src/lib.rs");
            }
            _ => panic!("expected one tool start"),
        }
        let second = ModelRequest::new(
            "outward",
            "m",
            vec![
                Message::user_text("go"),
                Message::assistant(vec![call]),
                Message::user(vec![ContentBlock::tool_result(
                    "t1",
                    "\nexit 1\nstderr: boom",
                    true,
                )]),
            ],
        );
        let _ = narrator.complete(&second, &token).unwrap().count();
        match events(&rx).as_slice() {
            [
                Event::ToolFinished {
                    seq: 7,
                    id,
                    end,
                    took,
                },
            ] => {
                assert_eq!(id, "t1");
                assert_eq!(end, &ToolEnd::Failed("exit 1".into()));
                assert!(took.is_some(), "a lone call has its own time");
            }
            _ => panic!("expected one tool end"),
        }

        // Calls from another thread (a sub-agent) are not narrated.
        std::thread::scope(|s| {
            s.spawn(|| {
                let _ = narrator.complete(&first, &token).unwrap().count();
            });
        });
        assert!(events(&rx).is_empty());

        narrator.unwatch(7);
        narrator.cancel(7);
        assert!(!token.is_cancelled(), "an unwatched turn is not cancelled");
    }

    #[test]
    fn cancelling_stops_the_open_stream_and_refuses_the_next_call() {
        let (tx, _rx) = mpsc::channel();
        let narrator = Narrator::new(Arc::new(Scripted::new(vec![vec![
            ModelEvent::TextDelta("one".into()),
            ModelEvent::TextDelta("two".into()),
        ]])));
        narrator.watch(1, tx);
        narrator.bind(1);
        let token = CancelToken::new();
        let request = ModelRequest::new("outward", "m", vec![Message::user_text("go")]);
        let mut stream = narrator.complete(&request, &token).unwrap();
        assert!(matches!(stream.next(), Some(Ok(ModelEvent::TextDelta(_)))));
        narrator.cancel(2);
        assert!(
            !token.is_cancelled(),
            "another turn's cancel does not reach this one"
        );
        narrator.cancel(1);
        assert!(token.is_cancelled());
        assert!(matches!(stream.next(), Some(Err(ModelError::Cancelled))));
        assert!(stream.next().is_none());
        let fresh = CancelToken::new();
        assert!(matches!(
            narrator.complete(&request, &fresh),
            Err(ModelError::Cancelled)
        ));
        assert!(
            fresh.is_cancelled(),
            "the turn sees its own token cancelled"
        );
    }

    #[test]
    fn a_failed_tool_with_no_words_and_calls_run_together_read_cleanly() {
        let (tx, rx) = mpsc::channel();
        let mut watch = Watch {
            seq: 3,
            thread: None,
            tx,
            tokens: Vec::new(),
            cancelled: false,
            asked: vec!["a".into(), "b".into()],
            asked_at: Some(Instant::now()),
        };
        let request = ModelRequest::new(
            "outward",
            "m",
            vec![Message::user(vec![
                ContentBlock::tool_result("a", "ok", false),
                ContentBlock::tool_result("b", "  ", true),
                ContentBlock::tool_result("zzz", "not ours", false),
            ])],
        );
        watch.results(&request);
        let seen = events(&rx);
        assert_eq!(seen.len(), 2);
        for event in &seen {
            match event {
                Event::ToolFinished { id, end, took, .. } => {
                    assert!(took.is_none(), "calls run together share their time");
                    match id.as_str() {
                        "a" => assert_eq!(end, &ToolEnd::Ok),
                        _ => assert_eq!(end, &ToolEnd::Failed(String::new())),
                    }
                }
                _ => panic!("only tool ends"),
            }
        }
        assert!(watch.asked.is_empty());
        watch.results(&request);
        assert!(events(&rx).is_empty(), "nothing asked, nothing told");
    }

    #[test]
    fn the_terminal_output_redraws_tool_lines_in_place_and_keeps_reply_text_clean() {
        let mut buf: Vec<u8> = Vec::new();
        {
            let mut out = Out::new(Some(&mut buf), true, true, 40);
            out.delta("\n\nhello\x1b[2J");
            assert_eq!(out.col, 9);
            out.delta(" there\nnext");
            assert_eq!(out.col, 4);
            out.tool_started("t1", "▸ read_file src/lib.rs");
            out.tool_started("t2", "▸ grep fn main");
            out.tool_finished("t1", "✓ read_file src/lib.rs (12ms)");
            out.tool_finished("gone", "✗ shell: exit 1");
            out.chrome("hint");
            out.draw_bottom("PROMPT");
            assert!(out.bottom);
            out.commit("> ", 2, "two\nlines");
            out.gap();
            out.clear_screen();
            assert_eq!(
                out.lines,
                [
                    "✓ read_file src/lib.rs (12ms)",
                    "▸ grep fn main",
                    "✗ shell: exit 1"
                ]
            );
        }
        let text = String::from_utf8(buf).unwrap();
        assert!(
            text.starts_with("hello [2J there\nnext\n"),
            "the escape byte is blanked, so the model cannot restyle the terminal: {text:?}"
        );
        assert!(
            text.contains("\x1b[2A\r\x1b[2K"),
            "redrawn two lines up: {text:?}"
        );
        assert!(text.contains("\r\x1b[2B"), "and back down: {text:?}");
        assert!(text.contains("\r\x1b[2K> two\n  lines\n"), "{text:?}");
        assert!(text.ends_with("\x1b[2J\x1b[H"), "{text:?}");

        let mut plain: Vec<u8> = Vec::new();
        {
            let mut out = Out::new(Some(&mut plain), true, false, 80);
            out.chrome("hint");
            out.draw_bottom("PROMPT");
            out.commit("> ", 2, "typed");
            out.gap();
            out.tool_finished("t1", "✓ x");
            out.quiet("kept");
            out.keep("streamed");
            assert_eq!(out.lines, ["✓ x", "kept", "streamed"]);
        }
        assert_eq!(String::from_utf8(plain).unwrap(), "✓ x\nkept\n");

        let mut silent: Vec<u8> = Vec::new();
        {
            let mut out = Out::new(Some(&mut silent), false, false, 80);
            out.line("kept only");
            assert_eq!(out.lines, ["kept only"]);
        }
        assert!(
            silent.is_empty(),
            "--json writes nothing while the chat runs"
        );
    }

    #[test]
    fn a_dropped_job_still_reports_its_end() {
        let (tx, rx) = mpsc::channel();
        drop(DoneGuard::new(4, tx.clone()));
        DoneGuard::new(5, tx.clone()).send(Ok(json!({"text": "hi"})));
        drop(ReadyGuard { seq: 6, tx });
        let seen = events(&rx);
        assert!(matches!(
            &seen[0],
            Event::Done { seq: 4, result: Err(e) } if e == "the turn stopped unexpectedly"
        ));
        assert!(matches!(
            &seen[1],
            Event::Done {
                seq: 5,
                result: Ok(_)
            }
        ));
        assert!(matches!(&seen[2], Event::Ready { seq: 6 }));
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn the_key_reader_forwards_typing_until_the_keyboard_closes() {
        struct Flaky(u8);
        impl Read for Flaky {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 => Err(std::io::ErrorKind::Interrupted.into()),
                    2 => {
                        buf[0] = b'x';
                        Ok(1)
                    }
                    _ => Err(std::io::ErrorKind::BrokenPipe.into()),
                }
            }
        }
        let (tx, rx) = mpsc::channel();
        read_keys(Box::new(Flaky(0)), &tx);
        let seen = events(&rx);
        assert!(matches!(&seen[0], Event::Keys(b) if b == b"x"));
        assert!(matches!(seen[1], Event::KeysClosed));
        let (tx, rx) = mpsc::channel();
        drop(rx);
        read_keys(Box::new(Cursor::new(b"y".to_vec())), &tx);
    }
}
