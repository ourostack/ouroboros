//! Interactive `ouro-v2 chat` terminal REPL with non-TTY piping fallback.
//!
//! Talks to a running `ouro-daemon` over its bearer-authenticated loopback Control API
//! (`ControlClient`) when available, or directly against an in-process [`Daemon`].

use crate::ax::did_you_mean;
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{
    CancelToken, DEFAULT_MAX_TOKENS, Effort, Message, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, Trust, estimate_tokens,
};
use ouro_daemon::{ControlClient, Daemon, TurnRequest};
use ouro_mind::{ContextBudget, LaneName};
use ouro_providers::catalog::model_supports_effort;
use ouro_providers::model_context_window;
use serde_json::{Value, json};
use std::cell::OnceCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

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
    "/cancel",
    "/compact",
    "/quit",
    "/exit",
];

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

/// The model `/compact` summarizes with when the chat talks to a live daemon. It is built
/// on first use, so a chat that never compacts never touches credentials; a failed build is
/// not remembered, so `/compact` picks up a credential added mid-chat.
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

    fn get(&self) -> Result<Arc<dyn ModelExecutor>, String> {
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
        self.first_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(|| e.to_string());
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
        let error = self
            .tally
            .first_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_default();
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

/// What `/compact` did: the daemon's before/after counts and which summary it wrote.
struct Compaction {
    data: Value,
    kind: SummaryKind,
}

pub enum ChatBackend<'a> {
    Live {
        daemon: &'a Daemon,
        client: ControlClient,
        addr: String,
        /// The configured lane model, so `/compact` writes a real summary.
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
            Self::Live { client, .. } => {
                let body = json!({
                    "digest": digest,
                    "approved": approved,
                    "session": session,
                    "lane": lane.as_str(),
                    "trust": trust_str(trust),
                });
                client.decide_approval(checkpoint_id, &body)
            }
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

    fn send_turn(
        &self,
        session: &str,
        message: &str,
        lane: LaneName,
        trust: Trust,
    ) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => {
                let body = json!({
                    "message": message,
                    "lane": lane.as_str(),
                    "trust": trust_str(trust),
                });
                client.post_message(session, &body)
            }
            Self::Local { daemon, model } => {
                let mut req = TurnRequest::new(session, message);
                req.lane = lane;
                req.trust = trust;
                req.transport = Some("cli".into());
                daemon
                    .run_turn_arc(&req, Arc::clone(model))
                    .map(|r| r.to_json())
                    .map_err(|e| e.to_string())
            }
        }
    }

    /// The model `/compact` summarizes with: the chat's own model locally, the configured
    /// lane model next to a live daemon; `Err` says why no model is available here.
    fn compaction_model(&self) -> Result<Arc<dyn ModelExecutor>, String> {
        match self {
            Self::Live { summarizer, .. } => summarizer.get(),
            Self::Local { model, .. } => Ok(Arc::clone(model)),
        }
    }

    fn compact(&self, session: &str, lane: LaneName, trust: Trust) -> Result<Compaction, String> {
        let daemon = self.daemon();
        match self.compaction_model() {
            Ok(model) => {
                let probe = ProbedModel::new(model);
                let data = daemon
                    .compact_session(session, lane, trust, Some(&probe))
                    .map_err(|e| e.to_string())?;
                let kind = probe.kind(data["compacted"] == json!(true));
                Ok(Compaction { data, kind })
            }
            Err(why) => {
                let data = daemon
                    .compact_session(session, lane, trust, None)
                    .map_err(|e| e.to_string())?;
                let kind = if data["compacted"] == json!(true) {
                    SummaryKind::Mechanical {
                        why: format!("no model is available to this terminal: {why}"),
                    }
                } else {
                    SummaryKind::None
                };
                Ok(Compaction { data, kind })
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

fn help_text() -> Vec<String> {
    vec![
        "Commands:".into(),
        "  /help                               Show available slash commands".into(),
        "  /status                             Show model, effort, context, work, and senses"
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
        "  /approvals [approve|deny <id> <dg>] List or decide pending digest-bound approvals"
            .into(),
        "  /cancel                             Cancel the turn this session is waiting on".into(),
        "  /compact                            Summarize older history to free context".into(),
        "  /quit, /exit                        Leave the chat session".into(),
    ]
}

fn first_sentence(text: &str) -> &str {
    text.split(". ").next().unwrap_or(text).trim()
}

fn emit_line(
    lines: &mut Vec<String>,
    writer: &mut Option<&mut dyn Write>,
    stream_output: bool,
    line: String,
) {
    if stream_output && let Some(w) = writer.as_deref_mut() {
        let _ = writeln!(w, "{line}");
        let _ = w.flush();
    }
    lines.push(line);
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

/// What Ctrl-C does to a message in flight, for the backend in use.
fn interrupt_hint(backend: &ChatBackend<'_>) -> &'static str {
    match backend {
        ChatBackend::Live { .. } => {
            "Each message runs to completion before the prompt returns. Ctrl-C stops waiting for it; the daemon still finishes the reply and saves it to this session."
        }
        ChatBackend::Local { .. } => {
            "Each message runs to completion before the prompt returns. Ctrl-C stops it and ends this chat."
        }
    }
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

/// Runs the interactive (or piped non-TTY) chat loop over `stdin` until `/quit`, `/exit`, or EOF.
pub fn run_chat(
    backend: &ChatBackend<'_>,
    opts: ChatOptions,
    stdin: &mut dyn Read,
    mut writer: Option<&mut dyn Write>,
) -> ChatSummary {
    let daemon = backend.daemon();
    let agent = daemon.bundle().agent.name.clone();
    let mut session = opts.session;
    let lane = opts.lane;
    let trust = opts.trust;
    let stream_output = opts.stream_output;
    let mut turns = 0usize;
    let mut commands = 0usize;
    let mut new_seq = 0u64;
    let mut lines: Vec<String> = Vec::new();
    let mut transcript: Vec<Value> = Vec::new();
    let lane_view = LaneView::of(daemon, lane);
    // What answers this chat's turns: `--synthetic` swaps in the offline model.
    let model_label = if opts.synthetic {
        "synthetic".to_string()
    } else {
        lane_view.label()
    };
    // What `/compact` summarizes with: the chat's model locally, the configured one beside
    // a live daemon.
    let summarizer_label = match backend {
        ChatBackend::Live { .. } => lane_view.label(),
        ChatBackend::Local { .. } => model_label.clone(),
    };
    let mut last_input_tokens: Option<u64> = None;

    if opts.interactive {
        let endpoint = match backend {
            ChatBackend::Live { addr, .. } => format!("daemon@{addr}"),
            ChatBackend::Local { .. } => "local".into(),
        };
        emit_line(
            &mut lines,
            &mut writer,
            stream_output,
            format!(
                "ouro-v2 chat: agent={agent} session={session} lane={} trust={} mode={endpoint} (type /help or /quit)",
                lane.as_str(),
                trust_str(trust)
            ),
        );
    }

    let mut reader = BufReader::new(stdin);
    let mut buf = String::new();
    loop {
        if opts.interactive
            && stream_output
            && let Some(w) = writer.as_deref_mut()
        {
            let _ = write!(w, "ouro[{session}]> ");
            let _ = w.flush();
        }
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                emit_line(
                    &mut lines,
                    &mut writer,
                    stream_output,
                    format!("error reading stdin: {e}"),
                );
                break;
            }
        }
        let input = buf.trim();
        if input.is_empty() {
            continue;
        }

        if input.starts_with('/') {
            let mut parts = input.split_whitespace();
            let cmd = parts.next().unwrap_or("");
            let rest: Vec<&str> = parts.collect();
            commands += 1;

            match cmd {
                "/quit" | "/exit" => {
                    transcript.push(json!({"type": "command", "command": cmd, "ok": true}));
                    if let Some(note) = waiting_note(backend, &session) {
                        emit_line(&mut lines, &mut writer, stream_output, note);
                    }
                    emit_line(&mut lines, &mut writer, stream_output, "goodbye.".into());
                    return ChatSummary {
                        agent,
                        mode: backend.mode_label().to_string(),
                        session,
                        lane: lane.as_str().to_string(),
                        trust: trust_str(trust).to_string(),
                        turns,
                        commands,
                        lines,
                        transcript,
                    };
                }
                "/help" => {
                    let out = help_text();
                    transcript.push(json!({
                        "type": "command",
                        "command": "/help",
                        "ok": true,
                        "commands": SLASH_COMMANDS,
                    }));
                    for l in out {
                        emit_line(&mut lines, &mut writer, stream_output, l);
                    }
                }
                "/status" => match backend.status() {
                    Ok(st) => {
                        let status_label = st["status"].as_str().unwrap_or("unknown");
                        let paused = st["paused"].as_bool().unwrap_or(false);
                        let approvals = st["pending_approvals"].as_u64().unwrap_or(0);
                        let jobs = st["running_jobs"].as_u64().unwrap_or(0);
                        let used = backend.session_text_tokens(&session);
                        let out = [
                            format!(
                                "status: agent={agent} state={status_label} mode={} session={session} lane={} trust={}",
                                backend.mode_label(),
                                lane.as_str(),
                                trust_str(trust)
                            ),
                            format!(
                                "  model: {model_label}; effort: {}",
                                lane_view.effort_label()
                            ),
                            format!(
                                "  context: {}",
                                context_line(&lane_view, used, last_input_tokens)
                            ),
                            format!(
                                "  work: {approvals} approval(s) waiting; {jobs} job(s) running{}",
                                if paused { "; paused" } else { "" }
                            ),
                            format!("  senses: {}", senses_line(&st)),
                        ];
                        transcript.push(json!({
                            "type": "command",
                            "command": "/status",
                            "ok": true,
                            "model": model_label,
                            "lane": lane_view.to_json(),
                            "context": {
                                "context_window": lane_view.context_window,
                                "compacts_at": lane_view.compacts_at,
                                "session_text_tokens_estimate": used,
                                "last_turn_input_tokens": last_input_tokens,
                            },
                            "data": st,
                        }));
                        for line in out {
                            emit_line(&mut lines, &mut writer, stream_output, line);
                        }
                    }
                    Err(e) => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/status",
                            "ok": false,
                            "error": e,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("status error: {e}"),
                        );
                    }
                },
                "/model" => {
                    let other = LaneView::of(
                        daemon,
                        match lane {
                            LaneName::Outward => LaneName::Inner,
                            LaneName::Inner => LaneName::Outward,
                        },
                    );
                    let source = if opts.synthetic {
                        format!("--synthetic; agent.json names {}", lane_view.label())
                    } else {
                        "from agent.json".into()
                    };
                    let mut out = vec![
                        format!(
                            "model: {model_label} answers the {} lane ({source}); {} window, compaction starts at {}",
                            lane.as_str(),
                            tokens(lane_view.context_window),
                            tokens(lane_view.compacts_at)
                        ),
                        format!("  {} lane: {}", other.lane.as_str(), other.label()),
                        format!(
                            "  to change it: ouro use --agent {agent} --lane {} --provider <provider> --model <model>",
                            lane.as_str()
                        ),
                    ];
                    if !rest.is_empty() {
                        out.push("  /model only shows the model; chat cannot switch it.".into());
                    }
                    transcript.push(json!({
                        "type": "command",
                        "command": "/model",
                        "ok": true,
                        "model": model_label,
                        "synthetic": opts.synthetic,
                        "lanes": [lane_view.to_json(), other.to_json()],
                    }));
                    for line in out {
                        emit_line(&mut lines, &mut writer, stream_output, line);
                    }
                }
                "/effort" => {
                    let mut out = vec![match lane_view.effort {
                        Some(_) => format!(
                            "effort: {} on the {} lane ({})",
                            lane_view.effort_label(),
                            lane.as_str(),
                            lane_view.label()
                        ),
                        None => format!(
                            "effort: provider default on the {} lane ({}); agent.json sets none",
                            lane.as_str(),
                            lane_view.label()
                        ),
                    }];
                    out.push(format!(
                        "  to change it: set \"effort\" to low, medium, high, xhigh or max on the `{}` lane in agent.json",
                        lane.as_str()
                    ));
                    if !rest.is_empty() {
                        out.push("  /effort only shows the effort; chat cannot change it.".into());
                    }
                    transcript.push(json!({
                        "type": "command",
                        "command": "/effort",
                        "ok": true,
                        "lane": lane.as_str(),
                        "effort": lane_view.effort.map(Effort::as_str),
                        "effort_supported": lane_view.effort_supported,
                    }));
                    for line in out {
                        emit_line(&mut lines, &mut writer, stream_output, line);
                    }
                }
                "/cancel" => match backend.session_approvals(&session) {
                    Ok(waiting) if waiting.is_empty() => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/cancel",
                            "ok": true,
                            "cancelled": [],
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!(
                                "nothing to cancel: no turn in session `{session}` is waiting on an approval."
                            ),
                        );
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("  {}", interrupt_hint(backend)),
                        );
                    }
                    Ok(waiting) => {
                        let mut cancelled = Vec::new();
                        let mut errors = Vec::new();
                        for a in &waiting {
                            let cp = a["checkpoint_id"].as_str().unwrap_or("");
                            let dg = a["digest"].as_str().unwrap_or("");
                            let tool = a["tool"].as_str().unwrap_or("tool");
                            match backend.decide_approval(cp, dg, false, &session, lane, trust) {
                                Ok(v) => {
                                    if let Some(n) =
                                        v.pointer("/usage/input_tokens").and_then(Value::as_u64)
                                    {
                                        last_input_tokens = Some(n);
                                    }
                                    let reply = v["text"].as_str().unwrap_or("");
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!(
                                            "cancelled: declined `{tool}` (checkpoint {cp}); the turn ended without running it"
                                        ),
                                    );
                                    if !reply.is_empty() {
                                        emit_line(
                                            &mut lines,
                                            &mut writer,
                                            stream_output,
                                            reply.to_string(),
                                        );
                                    }
                                    cancelled.push(json!({
                                        "checkpoint_id": cp,
                                        "tool": tool,
                                        "data": v,
                                    }));
                                }
                                Err(e) => {
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!("could not cancel `{tool}` (checkpoint {cp}): {e}"),
                                    );
                                    errors.push(json!({
                                        "checkpoint_id": cp,
                                        "tool": tool,
                                        "error": e,
                                    }));
                                }
                            }
                        }
                        transcript.push(json!({
                            "type": "command",
                            "command": "/cancel",
                            "ok": errors.is_empty(),
                            "cancelled": cancelled,
                            "errors": errors,
                        }));
                    }
                    Err(e) => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/cancel",
                            "ok": false,
                            "error": e,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("cancel error: {e}"),
                        );
                    }
                },
                "/sessions" => match backend.conversations() {
                    Ok(val) => {
                        let empty = Vec::new();
                        let list = val["conversations"].as_array().unwrap_or(&empty);
                        transcript.push(json!({
                            "type": "command",
                            "command": "/sessions",
                            "ok": true,
                            "count": list.len(),
                            "active": session,
                            "data": val,
                        }));
                        if list.is_empty() {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("sessions: none saved yet (active: {session})"),
                            );
                        } else {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("sessions ({}):", list.len()),
                            );
                            for c in list {
                                let id = c["id"].as_str().unwrap_or("");
                                let count = c["message_count"].as_u64().unwrap_or(0);
                                let preview = c["last_preview"]
                                    .as_str()
                                    .or_else(|| c["preview"].as_str())
                                    .unwrap_or("");
                                let marker = if id == session { "*" } else { " " };
                                emit_line(
                                    &mut lines,
                                    &mut writer,
                                    stream_output,
                                    format!("  {marker} {id} ({count} msg) {preview}"),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/sessions",
                            "ok": false,
                            "error": e,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("sessions error: {e}"),
                        );
                    }
                },
                "/resume" => {
                    let Some(target) = rest.first().copied().filter(|s| !s.is_empty()) else {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/resume",
                            "ok": false,
                            "error": "missing session id",
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            "usage: /resume <session-id>".into(),
                        );
                        continue;
                    };
                    session = target.to_string();
                    match backend.conversation(&session) {
                        Ok(conv) => {
                            let count = conv["message_count"].as_u64().unwrap_or(0);
                            transcript.push(json!({
                                "type": "command",
                                "command": "/resume",
                                "ok": true,
                                "session": session,
                                "message_count": count,
                            }));
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("resumed session `{session}` ({count} message(s))"),
                            );
                            if let Some(msgs) = conv["messages"].as_array() {
                                let start = msgs.len().saturating_sub(4);
                                for m in &msgs[start..] {
                                    let role = m["role"].as_str().unwrap_or("?");
                                    let text = m["text"].as_str().unwrap_or("");
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!("  [{role}] {text}"),
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            transcript.push(json!({
                                "type": "command",
                                "command": "/resume",
                                "ok": false,
                                "session": session,
                                "error": e,
                            }));
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!(
                                    "switched to session `{session}` (could not load history: {e})"
                                ),
                            );
                        }
                    }
                }
                "/new" => {
                    new_seq += 1;
                    session = match rest.first().copied().filter(|s| !s.is_empty()) {
                        Some(custom) => custom.to_string(),
                        None => format!("chat-{}-{new_seq}", daemon.clock().now_ms()),
                    };
                    transcript.push(json!({
                        "type": "command",
                        "command": "/new",
                        "ok": true,
                        "session": session,
                    }));
                    emit_line(
                        &mut lines,
                        &mut writer,
                        stream_output,
                        format!("started new session `{session}`"),
                    );
                }
                "/skills" => {
                    let mut items: Vec<(String, String)> = daemon
                        .extensions()
                        .skill_list()
                        .into_iter()
                        .map(|s| (s.name.clone(), s.description.clone()))
                        .collect();
                    for s in &daemon.bundle().skills {
                        if !items.iter().any(|(n, _)| n == &s.name) {
                            items.push((s.name.clone(), String::new()));
                        }
                    }
                    items.sort_by(|a, b| a.0.cmp(&b.0));
                    let names: Vec<String> = items.iter().map(|(n, _)| n.clone()).collect();
                    transcript.push(json!({
                        "type": "command",
                        "command": "/skills",
                        "ok": true,
                        "skills": names,
                    }));
                    emit_line(
                        &mut lines,
                        &mut writer,
                        stream_output,
                        format!("skills ({}):", items.len()),
                    );
                    for (name, desc) in items {
                        let summary = first_sentence(&desc);
                        if summary.is_empty() {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("  - {name}"),
                            );
                        } else {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("  - {name}: {summary}"),
                            );
                        }
                    }
                }
                "/tools" => match daemon.tool_descriptors() {
                    Ok(descs) => {
                        let names: Vec<String> = descs.iter().map(|d| d.name.clone()).collect();
                        transcript.push(json!({
                            "type": "command",
                            "command": "/tools",
                            "ok": true,
                            "tools": names,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("tools ({}):", descs.len()),
                        );
                        for d in descs {
                            let summary = first_sentence(&d.description);
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("  - {} [{:?}]: {summary}", d.name, d.effect),
                            );
                        }
                    }
                    Err(e) => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/tools",
                            "ok": false,
                            "error": e.to_string(),
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("tools error: {e}"),
                        );
                    }
                },
                "/habits" => {
                    let habits = &daemon.bundle().habits;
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
                    transcript.push(json!({
                        "type": "command",
                        "command": "/habits",
                        "ok": true,
                        "habits": summary_list,
                    }));
                    if habits.is_empty() {
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            "habits: none configured".into(),
                        );
                    } else {
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("habits ({}):", habits.len()),
                        );
                        for h in habits {
                            let cadence = h.cadence.as_deref().unwrap_or("manual");
                            let status = h.status.as_deref().unwrap_or("active");
                            let last = h.last_run.as_deref().unwrap_or("never");
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!(
                                    "  - {} [cadence={cadence}, status={status}, last_run={last}]",
                                    h.title
                                ),
                            );
                        }
                    }
                }
                "/approvals" => {
                    if let Some(&sub @ ("approve" | "deny")) = rest.first() {
                        if let (Some(&cp), Some(&dg)) = (rest.get(1), rest.get(2)) {
                            let approved = sub == "approve";
                            match backend.decide_approval(cp, dg, approved, &session, lane, trust) {
                                Ok(v) => {
                                    let status = v["status"].as_str().unwrap_or("completed");
                                    let text = v["text"].as_str().unwrap_or("");
                                    transcript.push(json!({
                                        "type": "command",
                                        "command": "/approvals",
                                        "decision": sub,
                                        "checkpoint_id": cp,
                                        "ok": true,
                                        "data": v,
                                    }));
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!("approval {cp} {sub}d ({status}): {text}"),
                                    );
                                }
                                Err(e) => {
                                    transcript.push(json!({
                                        "type": "command",
                                        "command": "/approvals",
                                        "decision": sub,
                                        "checkpoint_id": cp,
                                        "ok": false,
                                        "error": e,
                                    }));
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!("approval error: {e}"),
                                    );
                                }
                            }
                        } else {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("usage: /approvals {sub} <checkpoint-id> <digest>"),
                            );
                        }
                    } else {
                        match backend.approvals() {
                            Ok(val) => {
                                let empty = Vec::new();
                                let list = val["approvals"].as_array().unwrap_or(&empty);
                                transcript.push(json!({
                                    "type": "command",
                                    "command": "/approvals",
                                    "ok": true,
                                    "count": list.len(),
                                    "data": val,
                                }));
                                if list.is_empty() {
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        "approvals: none pending".into(),
                                    );
                                } else {
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!("pending approvals ({}):", list.len()),
                                    );
                                    for a in list {
                                        let id = a["checkpoint_id"].as_str().unwrap_or("");
                                        let tool = a["tool"].as_str().unwrap_or("");
                                        let dg = a["digest"].as_str().unwrap_or("");
                                        emit_line(
                                            &mut lines,
                                            &mut writer,
                                            stream_output,
                                            format!("  - {id} tool={tool} digest={dg}"),
                                        );
                                    }
                                }
                            }
                            Err(e) => {
                                transcript.push(json!({
                                    "type": "command",
                                    "command": "/approvals",
                                    "ok": false,
                                    "error": e,
                                }));
                                emit_line(
                                    &mut lines,
                                    &mut writer,
                                    stream_output,
                                    format!("approvals error: {e}"),
                                );
                            }
                        }
                    }
                }
                "/compact" => match backend.compact(&session, lane, trust) {
                    Ok(Compaction { data, kind }) => {
                        let count = |k: &str| data[k].as_u64().unwrap_or(0);
                        let size = |k: &str| tokens(data[k].as_u64().unwrap_or(0) as usize);
                        let line = if kind == SummaryKind::None {
                            format!(
                                "session `{session}` already compact ({} message(s), ~{} tokens); {}",
                                count("before_messages"),
                                size("before_tokens"),
                                kind.describe(&summarizer_label)
                            )
                        } else {
                            format!(
                                "compacted session `{session}`: {} -> {} message(s), ~{} -> ~{} tokens; {}",
                                count("before_messages"),
                                count("after_messages"),
                                size("before_tokens"),
                                size("after_tokens"),
                                kind.describe(&summarizer_label)
                            )
                        };
                        transcript.push(json!({
                            "type": "command",
                            "command": "/compact",
                            "ok": true,
                            "summary": kind.to_json(&summarizer_label),
                            "data": data,
                        }));
                        emit_line(&mut lines, &mut writer, stream_output, line);
                    }
                    Err(e) => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/compact",
                            "ok": false,
                            "error": e,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("compact error: {e}"),
                        );
                    }
                },
                other => {
                    let hint = match did_you_mean(other, SLASH_COMMANDS) {
                        Some(s) => format!("did you mean `{s}`? Type /help for commands."),
                        None => "type /help for available commands.".into(),
                    };
                    transcript.push(json!({
                        "type": "command",
                        "command": other,
                        "ok": false,
                        "error": format!("unknown command `{other}`"),
                    }));
                    emit_line(
                        &mut lines,
                        &mut writer,
                        stream_output,
                        format!("unknown command `{other}`; {hint}"),
                    );
                }
            }
            continue;
        }

        // Ordinary user turn.
        turns += 1;
        match backend.send_turn(&session, input, lane, trust) {
            Ok(v) => {
                if let Some(n) = v.pointer("/usage/input_tokens").and_then(Value::as_u64) {
                    last_input_tokens = Some(n);
                }
                let status = v["status"].as_str().unwrap_or("completed");
                let text = v["text"].as_str().unwrap_or("");
                transcript.push(json!({
                    "type": "turn",
                    "session": session,
                    "user": input,
                    "status": status,
                    "assistant": text,
                    "approval": v.get("approval").cloned().unwrap_or(Value::Null),
                }));
                if let Some(a) = v.get("approval").filter(|a| !a.is_null()) {
                    let cp = a["checkpoint_id"].as_str().unwrap_or("");
                    let tool = a["tool"].as_str().unwrap_or("tool");
                    let dg = a["digest"].as_str().unwrap_or("");
                    emit_line(
                        &mut lines,
                        &mut writer,
                        stream_output,
                        format!(
                            "approval required for `{tool}` (checkpoint={cp} digest={dg}); run `/approvals approve {cp} {dg}` or `/approvals deny {cp} {dg}`"
                        ),
                    );
                } else {
                    emit_line(&mut lines, &mut writer, stream_output, text.to_string());
                }
            }
            Err(e) => {
                transcript.push(json!({
                    "type": "turn",
                    "session": session,
                    "user": input,
                    "ok": false,
                    "error": e,
                }));
                emit_line(
                    &mut lines,
                    &mut writer,
                    stream_output,
                    format!("error: {e}"),
                );
            }
        }
    }

    // End of input without `/quit`.
    if let Some(note) = waiting_note(backend, &session) {
        emit_line(&mut lines, &mut writer, stream_output, note);
    }
    ChatSummary {
        agent,
        mode: backend.mode_label().to_string(),
        session,
        lane: lane.as_str().to_string(),
        trust: trust_str(trust).to_string(),
        turns,
        commands,
        lines,
        transcript,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
    use ouro_daemon::SyntheticModel;
    use std::io::Cursor;
    use std::path::Path;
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
                ouro_core::ContentBlock::CompactionSummary { kind, .. } => Some(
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
/compact
/statuz
/quit
should-not-run
";
        let summary = chat(&backend, "repl-main", script);

        assert_eq!(summary.agent, "repl-agent");
        assert_eq!(summary.mode, "local");
        assert_eq!(summary.turns, 2);
        assert_eq!(summary.commands, 16);
        assert_eq!(summary.session, "repl-main");
        let text = summary.text();
        for expected in [
            "/compact",
            "/cancel",
            "/model",
            "/effort",
            "status: agent=repl-agent state=ready mode=local session=repl-main lane=outward trust=family",
            "  model: synthetic/synthetic-1; effort: provider default",
            "  context: no messages in this session yet; 200k window, compaction starts at 144k",
            "(<1% of the window); the last turn sent 1 input token; 200k window",
            "  work: 0 approval(s) waiting; 0 job(s) running",
            "  senses: cli configured",
            "model: synthetic/synthetic-1 answers the outward lane (from agent.json); 200k window, compaction starts at 144k",
            "  inner lane: synthetic/synthetic-1",
            "  to change it: ouro use --agent repl-agent --lane outward --provider <provider> --model <model>",
            "effort: provider default on the outward lane (synthetic/synthetic-1); agent.json sets none",
            "nothing to cancel: no turn in session `repl-main` is waiting on an approval.",
            "Ctrl-C stops it and ends this chat.",
            "synthetic reply: hello world",
            "started new session `second-session`",
            "synthetic reply: second turn",
            "resumed session `repl-main`",
            "skill-management",
            "apply_patch",
            "Daily sweep",
            "approvals: none pending",
            "session `repl-main` already compact (2 message(s), ~",
            "nothing to summarize",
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
        assert!(
            status["context"]["session_text_tokens_estimate"]
                .as_u64()
                .unwrap()
                > 0
        );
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
        assert_eq!(compact["summary"]["kind"], "model");
        assert_eq!(compact["summary"]["model"], "synthetic/synthetic-1");
        assert!(compact["summary"]["calls"].as_u64().unwrap() >= 1);
        assert_eq!(summary_kinds(&root, "long-chat"), ["llm"]);
    }

    #[test]
    fn live_compact_builds_the_configured_model_once_and_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        long_history(&daemon, "live-chat");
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
        let quiet = chat(&backend, "live-chat", "/model\n/effort\n");
        assert_eq!(
            builds.load(Ordering::SeqCst),
            0,
            "no /compact, no model built"
        );
        assert!(quiet.text().contains("model: synthetic/synthetic-1"));

        let summary = chat(&backend, "live-chat", "/compact\n/compact\n");
        let text = summary.text();
        assert!(
            text.contains("summarized by synthetic/synthetic-1"),
            "{text}"
        );
        assert_eq!(builds.load(Ordering::SeqCst), 1, "built once, then reused");
        assert_eq!(summary_kinds(&root, "live-chat"), ["llm"]);
    }

    #[test]
    fn live_compact_without_a_model_says_it_wrote_a_mechanical_summary() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        long_history(&daemon, "no-model");
        let backend = ChatBackend::Live {
            daemon: &daemon,
            client: dead_client(),
            addr: "127.0.0.1:9".into(),
            summarizer: Summarizer::new(|| {
                Err("provider `anthropic` needs a credential; run `ouro-v2 auth`".to_string())
            }),
        };
        let summary = chat(&backend, "no-model", "/compact\n");
        let text = summary.text();
        assert!(
            text.contains(
                "mechanical summary, no model wrote it: no model is available to this terminal: provider `anthropic` needs a credential; run `ouro-v2 auth`"
            ),
            "{text}"
        );
        assert_eq!(summary.transcript[0]["summary"]["kind"], "mechanical");
        assert_eq!(summary_kinds(&root, "no-model"), ["mechanical"]);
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
        let text = chat(&backend, "outage", "/compact\n").text();
        assert!(
            text.contains(
                "mechanical summary, no model wrote it: the model failed (provider unavailable: upstream 503)"
            ),
            "{text}"
        );
        assert_eq!(summary_kinds(&root, "outage"), ["mechanical"]);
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
    }
}
