//! The single unified turn loop used by every entry point, including resume after approval
//! and in-process sub-agents.
//!
//! Each step sends history to the model and runs the tool calls it asks for. Consecutive
//! read-only calls run at the same time; every other call runs alone. Results land in
//! history in the order the calls ran: as the model asked for them, with `rest` last. A host
//! steers a running turn through its [`CancelToken`] and watches it through a [`TurnObserver`].

use crate::breaker::{BreakReason, LoopBreaker};
use crate::estimate_tokens;
use crate::exec::{
    Alive, CancelToken, Clock, DEFAULT_MAX_TOKENS, Effort, EndsTurn, ModelError, ModelExecutor,
    ModelRequest, ModelResponse, OutputOnceEnded, PICTURE_REFUSED, Rng, StopReason, SystemBlock,
    ThinkingConfig, ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust, Usage,
    collect_response, collect_response_streaming, offered_tools, random_hex,
};
use crate::going_on::{Ahead, Became, Bell, Heard, Out, Reach, Running};
use crate::hooks::{HookEvent, HookOutcome, Hooks};
use crate::message::{
    ContentBlock, Effect, Message, Role, ToolDescriptor, apply_conversation_cache_checkpoint,
    cut_off_call, deed, sort_tool_descriptors, tail,
};
pub use crate::policy::ApprovalDisposition;
use crate::policy::{
    ApprovalAnswer, ApprovalCheckpoint, ApprovalError, ApprovalStage, ApprovalStore,
    DEFAULT_EXECUTION_LEASE_MS, ExecutionOwner, ExpiringRole, PolicyDecision, PolicyEngine,
    StoredApproval, validate_answer_against_checkpoint,
};
use crate::redact::SecretRedactor;
use crate::so_far::SoFar;
use crate::telemetry::{Level, TelemetryEvent, TelemetrySink, Turn, TurnScope, WORD_REQUEST};
use crate::waiting::{
    NOT_SENT, StillGoes, TOLD_ALREADY, Wait, Waiting, after_more, go_ahead, is_rest,
    may_open_with_more, still_goes,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Default for [`TurnConfig::max_parallel_reads`].
pub const DEFAULT_MAX_PARALLEL_READS: usize = 8;

/// Sent as the user's next message when a step hit the output token limit in its text.
pub const CONTINUE_PROMPT: &str = "[harness: cut off] Your reply was cut off at the output token limit. Continue exactly where it stopped, without repeating anything.";

/// Sent instead when the step had only thought: no text and no call came out of it. Either
/// prompt goes on with the last words of the reply so far.
pub const THOUGHT_ONLY_PROMPT: &str = "[harness: cut off] Your last step used its whole output token limit on thinking, so it said nothing and called nothing. That thinking is gone. Go on with a smaller piece of the work: thinking, text and calls share one limit per step.";

/// Sent beside the results of a step whose call was cut. Told only in the call's own result, a
/// model often gave up there (15 of 16 replays with gpt-oss-20b; none with this).
pub const CUT_CALL_PROMPT: &str = "[harness: cut off] Your last call was cut off at the output token limit and did not run, so nothing in it was saved. Go on with the task now: make that call again from its start, in smaller parts.";

/// Sent when the model wrote a tool call out as text ([`StopReason::WroteCall`]).
pub const WROTE_CALL_PROMPT: &str = "[harness: call not made] Your last step wrote a tool call out as text, so nothing ran and nobody saw that text. If you have that tool, make the call itself. An answer holds only the words meant for the reader, and all of them: what you wrote beside that call may not have reached anyone.";

/// 3 in a row: Slugger 2026-12-31, as v1 answers the same slip (ourostack/ouroboros#3857); guess, not measured
const WROTE_CALL_LIMIT: u32 = 3;

/// Opens the message that has a turn go on after the daemon restarted or the model failed. What it
/// goes on to follows: [`UNTIL_REPLIED`], or the second look it was.
pub const GO_ON: &str = "[You were cut off before you finished. The steps you completed are saved above. Go on from there without repeating them";

/// Opens it instead when the restart cut nothing off: the daemon let the turn go between two steps,
/// or each call it was in the middle of has its own result.
pub const LET_GO: &str = "[The daemon restarted, and that cut nothing off: any calls you made have their results above. Go on from there without repeating them, except one whose result says it did not run";

/// Ends [`GO_ON`] and [`LET_GO`] in a turn that owes somebody a reply.
pub const UNTIL_REPLIED: &str = ", until they have the reply you owe.]";

/// Result text for calls skipped because guidance arrived before a consequential call ran.
const STEERED_SKIP: &str = "new guidance arrived before this ran; re-plan with it";

/// Starts the result of a change held so that what was said about its tool is read first.
const NOT_RUN_YET: &str = "this did not run yet, so you can read this first. Make the call again \
    if it still fits, changed where this changes it, or leave it out if this rules it out";

/// Result text for the calls made after a held one in the same step.
const REMINDED_SKIP: &str =
    "the call before it was held for you to read something. Make this one again if it still fits";

/// Result text for a call skipped because the daemon stops while the turn stands still.
const HELD_SKIP: &str = "this did not run: they said to wait, and Ouro is stopping now. Call it again \
    when you go on";

/// Result text for a change skipped because the job was told something its turn hasn't read.
const TOLD_SKIP: &str = "this did not run: something new came for this job, or it was cancelled. \
    Read it when it comes, then re-plan. If you are a sub-agent it won't come to you: change \
    nothing more, and end with what is done and what is left";

/// Added when the skipped call could have said it is safe to finish first.
const STEERED_FINISH: &str = "If it still stands, run it now; with `repeatable: true` a call that is safe to run twice is finished before new guidance is read";

/// Prefix and text recorded when an approved tool call was interrupted mid-flight by a crash.
pub const INTERRUPTED_TOOL_RESULT_PREFIX: &str = "interrupted:";
const INTERRUPTED_TOOL_RESULT: &str = "interrupted: the process crashed while this approved tool \
    call was executing; its outcome is unknown — verify state before retrying";

/// Starts the result of a tool call that never ran.
pub const SKIPPED_TOOL_RESULT_PREFIX: &str = "skipped:";
/// Result text recorded when a tool call was skipped because the turn was cancelled before start.
const CANCELLED_TOOL_RESULT: &str = "skipped: cancelled";

/// Prefix and text recorded when an approval checkpoint expired before the gated tool ran.
pub const EXPIRED_TOOL_RESULT_PREFIX: &str = "expired:";
const EXPIRED_TOOL_RESULT: &str = "expired: approval timed out before this tool call was approved";

/// Prefix recorded when a `PostToolUse` hook replaces model-visible output with a block notice.
pub const HOOK_BLOCKED_TOOL_RESULT_PREFIX: &str = "blocked by hook:";

#[derive(Debug, Clone)]
pub struct TurnConfig {
    pub bundle_id: String,
    pub session_id: String,
    pub lane: String,
    pub model: String,
    pub system: Vec<SystemBlock>,
    /// See [`ModelRequest::max_tokens`].
    pub max_tokens: Option<u32>,
    pub thinking: Option<ThinkingConfig>,
    pub effort: Option<Effort>,
    pub trust: Trust,
    /// Who approved the call this turn resumes with. Only that call runs with their trust.
    pub approver: Option<Trust>,
    /// The turn whose approval this one answers, when it goes on with that turn's work.
    pub goes_on: Option<crate::effort::GoesOn>,
    pub approval_ttl_ms: u64,
    /// Renewable lease duration for an in-flight [`ApprovalStage::Executing`] claim.
    pub execution_lease_ms: u64,
    pub subagent_depth: u32,
    /// Hard stop once input+output tokens reach this (sub-agent budgets).
    pub token_budget: Option<u64>,
    /// The model steps whoever delegated this run gave it. An agent's own turn has no limit.
    pub step_budget: Option<u32>,
    /// Absolute `Clock` deadline in ms.
    pub deadline_ms: Option<u64>,
    /// Most consecutive read-only tool calls run at the same time; 1 runs them one by one.
    pub max_parallel_reads: usize,
    /// The chat this turn answers, if any: each batch of tool results tells the model how long
    /// the person has waited, and once it writes there with `send_message` its text no longer
    /// goes there (see [`Waiting`]).
    pub waiting: Option<Waiting>,
    /// The address bound by the host, never taken from the model's tool input.
    pub chat: Option<serde_json::Value>,
    /// Message-sense chats only; jobs, calls and local entry points leave this off.
    pub hedge_silent_model: bool,
    /// Whether what it writes before a tool call is then a finished message of its own there, and
    /// not the start of one long reply.
    pub steps_are_messages: bool,
    /// The models that are never asked in place of one that was blocked.
    pub never_stand_in: Vec<String>,
    /// Only a host providing the built-in terminal action opts in to silent completion.
    pub rest_enabled: bool,
    /// The host needs a final result, even after tools ran. A deliberate rest still ends the turn.
    pub expects_result: bool,
    /// What the turn answers, which its calls' [`ToolContext::action_key`]s come from.
    pub cause: Option<Arc<Cause>>,
    /// The message the turn answers, for [`CancelToken::message`].
    pub message: Option<Arc<crate::exec::Answering>>,
    /// What was said before about a tool, asked just before each call. Sub-agents have it too.
    pub remind: Option<Arc<dyn Remind>>,
    /// What the agent should read before it goes on from a word to who waits. Sub-agents don't.
    pub brings: Option<Arc<dyn Brings>>,
    /// Who words what a backup model is told when it answers a step of this turn.
    pub on_backup: Option<crate::BackupTeller>,
}

/// What a host knows about a tool that the model should read before it uses it.
pub trait Remind: std::fmt::Debug + Send + Sync {
    /// The words to show for `call`, or `None` when nothing applies or `seen`, the conversation
    /// up to the call, has them already. A call that changes something isn't run until the model
    /// has read them and made it again. A call that only reads runs, and brings them along.
    fn before(&self, call: &ToolCall, seen: &[&ContentBlock]) -> Option<String>;

    /// Whether [`Self::before`] has words for `call`, asked without showing them.
    fn applies(&self, call: &ToolCall, seen: &[&ContentBlock]) -> bool {
        self.before(call, seen).is_some()
    }
}

/// What a host makes beside a turn for the agent to read once it has written to who waits on it.
pub trait Brings: std::fmt::Debug + Send + Sync {
    /// `result`, of a message that reached them, with what there is to read added, or `None` when
    /// there is nothing. Asked once every call beside the message has run, so it may take a while,
    /// but not past `cancel`. A `rest` beside the message runs only when there is nothing.
    fn with(&self, result: &str, cancel: &CancelToken) -> Option<String>;
}

/// The message or occurrence a turn answers, and how often it has made each call.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Cause {
    key: String,
    made: Mutex<HashMap<String, u32>>,
}

impl Cause {
    pub fn new(key: &str) -> Arc<Self> {
        Arc::new(Self {
            key: key.into(),
            made: Mutex::default(),
        })
    }

    /// Count a call already in this turn's saved history before the model continues.
    pub fn remember_call(&self, tool: &str, input: &serde_json::Value) {
        self.action_key(tool, input);
    }

    /// The key of the next call of `tool` with `input`. A turn that makes the same call twice
    /// means it twice, so each gets its own.
    pub fn action_key(&self, tool: &str, input: &serde_json::Value) -> String {
        let call = format!("{}\0{tool}\0{}", self.key, deed(tool, input));
        let digest = Sha256::digest(call.as_bytes());
        let digest: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        let mut made = self.made.lock().unwrap_or_else(PoisonError::into_inner);
        let n = made.entry(digest.clone()).or_default();
        *n += 1;
        format!("{digest}-{n}")
    }
}

impl TurnConfig {
    pub fn new(bundle_id: &str, session_id: &str, lane: &str, model: &str) -> Self {
        Self {
            bundle_id: bundle_id.into(),
            session_id: session_id.into(),
            lane: lane.into(),
            model: model.into(),
            system: Vec::new(),
            max_tokens: None,
            thinking: None,
            effort: None,
            trust: Trust::Friend,
            approver: None,
            goes_on: None,
            approval_ttl_ms: 15 * 60 * 1000,
            execution_lease_ms: DEFAULT_EXECUTION_LEASE_MS,
            subagent_depth: 0,
            token_budget: None,
            step_budget: None,
            deadline_ms: None,
            max_parallel_reads: DEFAULT_MAX_PARALLEL_READS,
            waiting: None,
            chat: None,
            hedge_silent_model: false,
            steps_are_messages: false,
            never_stand_in: Vec::new(),
            rest_enabled: false,
            expects_result: false,
            cause: None,
            message: None,
            remind: None,
            brings: None,
            on_backup: None,
        }
    }
}

pub struct TurnDeps<'a> {
    pub model: &'a dyn ModelExecutor,
    pub tools: &'a dyn ToolExecutor,
    pub hooks: &'a Hooks,
    pub policy: &'a PolicyEngine,
    pub approvals: &'a dyn ApprovalStore,
    pub telemetry: &'a dyn TelemetrySink,
    pub redactor: &'a SecretRedactor,
    pub clock: &'a dyn Clock,
    pub rng: &'a dyn Rng,
    pub cancel: &'a CancelToken,
}

/// Streamed as its own piece when a step that said something goes on to call tools: what streams
/// after it is a new message, not more of this one.
pub const STEP_END: &str = "\u{1e}";

type OnDelta<'a> = &'a mut dyn FnMut(&str);
type OnStep<'a> = &'a mut dyn FnMut(&[Message]);
type OnCallEnd<'a> = &'a mut dyn FnMut(&ContentBlock);
type News<'a> = &'a mut dyn FnMut(&[Message], &mut NewsStep) -> Result<Vec<String>, String>;

/// What is arriving with this step, not what is still queued for the next one.
pub struct NewsStep {
    pub guided: bool,
    pub tool_result: bool,
    /// Advance only when showing a reading. It is committed with the news.
    pub clock: Option<crate::TurnClock>,
}

/// Optional callbacks into a running turn; all default to none.
#[derive(Default)]
pub struct TurnObserver<'a> {
    /// Receives assistant text as it streams, with [`STEP_END`] as a piece of its own.
    pub on_delta: Option<OnDelta<'a>>,
    /// Receives the whole history each time the turn adds to it: tool calls about to run, their
    /// results, delivered guidance, a continuation request, or the final reply. A host that saves
    /// history here knows, after a crash, which calls may have run without a result.
    pub on_step_complete: Option<OnStep<'a>>,
    /// Receives the result of a call that has ended while later calls of its step still have to
    /// run. The history gets a step's results together, once the last one has ended, so a host
    /// that keeps these knows more after a crash in the middle. Calls that run once an approval
    /// is answered aren't told: their results are kept with that approval, all together. With
    /// [`TurnConfig::brings`] the last call's is told too, since that may hold the step up.
    pub on_call_end: Option<OnCallEnd<'a>>,
    /// Asked before each model step, with the history the step goes on from, for what the turn
    /// should know that happened since the last one. It joins the history with the step's results; it never skips a tool call or waits.
    pub news: Option<News<'a>>,
    /// Kept at the label of the older model that wrote the turn's latest words, or `None` when
    /// the turn's own model did. A finished reply says it by itself; one cut short doesn't.
    pub taken_over: Option<&'a mut Option<String>>,
}

impl TurnObserver<'_> {
    /// Marks the end of a step that calls tools, if it `said` anything, after the `line` that says
    /// who wrote it.
    fn step_end(&mut self, said: bool, line: Option<String>) {
        if said && let Some(cb) = self.on_delta.as_deref_mut() {
            if let Some(line) = line {
                cb(&format!("\n\n{line}"));
            }
            cb(STEP_END);
        }
    }

    fn calls_ended(&mut self, results: &[ContentBlock]) {
        if let Some(cb) = self.on_call_end.as_deref_mut() {
            results.iter().for_each(cb);
        }
    }

    fn step_complete(&mut self, history: &[Message]) {
        if let Some(cb) = self.on_step_complete.as_deref_mut() {
            cb(history);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TurnOutcome {
    Completed {
        text: String,
        steps: u32,
        usage: Usage,
    },
    AwaitingApproval(Box<ApprovalCheckpoint>),
    LoopBroken {
        reason: BreakReason,
        usage: Usage,
    },
    Cancelled,
    BudgetExceeded {
        usage: Usage,
    },
    TimedOut {
        usage: Usage,
    },
}

/// Active ownership fence passed into [`OnHistoryCommit`] so durable history writers can
/// re-verify ownership inside their atomic storage transaction (e.g. SQLite `IMMEDIATE`
/// transaction) serialized with checkpoint CAS and retirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryOwnershipFence {
    pub checkpoint_id: String,
    pub secondary_checkpoint_id: Option<String>,
    pub claim_id: String,
}

impl HistoryOwnershipFence {
    /// Returns every `(checkpoint_id, claim_id)` pair that must still be owned at the durable
    /// write boundary.
    pub fn entries(&self) -> Vec<(&str, &str)> {
        let mut out = Vec::with_capacity(if self.secondary_checkpoint_id.is_some() {
            2
        } else {
            1
        });
        out.push((self.checkpoint_id.as_str(), self.claim_id.as_str()));
        if let Some(secondary) = self.secondary_checkpoint_id.as_deref() {
            out.push((secondary, self.claim_id.as_str()));
        }
        out
    }
}

/// Error returned by a fallible durable history commit hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryCommitError {
    /// Another claimant took over or retired one of the fenced checkpoints before the atomic
    /// write boundary; zero bytes were persisted.
    OwnershipLost,
    /// Underlying persistence or I/O failure.
    Io(String),
}

impl From<String> for HistoryCommitError {
    fn from(detail: String) -> Self {
        Self::Io(detail)
    }
}

/// Fallible durable history commit hook invoked before retiring an approval checkpoint.
pub type OnHistoryCommit<'a> =
    &'a mut dyn FnMut(&[Message], Option<&HistoryOwnershipFence>) -> Result<(), HistoryCommitError>;

/// Injectable OS process-liveness oracle used to decide whether a same-host process holding an
/// [`ApprovalStage::Executing`] lease is still alive. Defaults to [`is_os_pid_alive`].
pub type PidLiveness<'a> = &'a dyn Fn(u32) -> bool;

/// This machine's stable id, from `~/.ouro-cli/machine.json`; never writes it.
pub fn read_local_machine_id() -> Option<String> {
    machine_id_in(&read_machine_file(&machine_file()?).ok()?)
}

/// The hostname this machine had when it got that id: a network can rename a Mac for a while.
pub fn read_local_machine_name() -> Option<String> {
    let file = read_machine_file(&machine_file()?).ok()?;
    Some(file["hostnameAliases"][0].as_str()?.into())
}

/// This machine's stable id, made on first use.
#[cfg(feature = "machine-id")]
pub fn local_machine_id() -> std::io::Result<String> {
    let path = machine_file().ok_or(std::io::ErrorKind::NotFound)?;
    local_machine_id_at(&path, local_host_id, &crate::OsRng, jiff::Timestamp::now())
}

#[cfg(feature = "machine-id")]
fn local_machine_id_at(
    path: &std::path::Path,
    hostname: impl FnOnce() -> &'static str,
    rng: &dyn Rng,
    now: jiff::Timestamp,
) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, Write};

    let missing = match read_machine_file(path) {
        Ok(file) => {
            if let Some(id) = machine_id_in(&file) {
                return Ok(id);
            }
            false
        }
        Err(e) if e.kind() == ErrorKind::NotFound => true,
        Err(e) => return Err(e),
    };
    let dir = path.parent().ok_or(ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(dir)?;
    let id = format!("machine_{}", random_hex(rng, 16));
    let host = hostname();
    let timestamp = format!("{now:.3}");
    let stage = |prior: &serde_json::Value| -> std::io::Result<tempfile::NamedTempFile> {
        let file = new_machine_record(prior, &id, host, &timestamp);
        let mut pending = tempfile::NamedTempFile::new_in(dir)?;
        writeln!(pending, "{file:#}")?;
        pending.as_file().sync_all()?;
        Ok(pending)
    };
    if missing {
        match stage(&serde_json::Value::Null)?.persist_noclobber(path) {
            Ok(_) => return Ok(id),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.error),
        }
    }
    // As in src/heart/machine-identity.ts, serialize repairs, then reread before replacing.
    // The transaction only holds the lock. The identity lives solely in machine.json.
    let mut lock =
        rusqlite::Connection::open(path.with_added_extension("lock")).map_err(Error::other)?;
    let _guard = lock
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(Error::other)?;
    let prior = read_machine_file(path)?;
    if let Some(winner) = machine_id_in(&prior) {
        return Ok(winner);
    }
    stage(&prior)?.persist(path).map_err(|e| e.error)?;
    Ok(id)
}

#[cfg(feature = "machine-id")]
fn new_machine_record(
    prior: &serde_json::Value,
    id: &str,
    host: &str,
    timestamp: &str,
) -> serde_json::Value {
    let date = |key: &str| {
        prior[key]
            .as_str()
            .filter(|s| s.parse::<jiff::Timestamp>().is_ok())
    };
    let updated = date("updatedAt").unwrap_or(timestamp);
    let created = date("createdAt").unwrap_or(updated);
    let mut aliases = Vec::new();
    for name in prior["hostnameAliases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .chain(std::iter::once(host))
        .map(str::trim)
    {
        if !name.is_empty() && !aliases.contains(&name) {
            aliases.push(name);
        }
    }
    serde_json::json!({
        "schemaVersion": 1, "machineId": id, "hostnameAliases": aliases,
        "createdAt": created, "updatedAt": updated,
    })
}

fn machine_file() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(std::path::Path::new(&home).join(".ouro-cli/machine.json"))
}

fn read_machine_file(path: &std::path::Path) -> std::io::Result<serde_json::Value> {
    let file: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    if !file.is_object() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "machine.json is not an object",
        ));
    }
    Ok(file)
}

fn machine_id_in(file: &serde_json::Value) -> Option<String> {
    ["machineId", "machine_id"]
        .into_iter()
        .filter_map(|key| file[key].as_str())
        .map(str::trim)
        .find(|id| !id.is_empty())
        .map(String::from)
}

/// Returns a stable host identifier for the current machine, cached for the life of the process.
pub fn local_host_id() -> &'static str {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(detect_local_host_id).as_str()
}

fn detect_local_host_id() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(raw) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(unix)]
    if let Ok(out) = std::process::Command::new("hostname").output_once_ended()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(windows)]
    if let Ok(name) = std::env::var("COMPUTERNAME") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(windows)]
    if let Ok(out) = std::process::Command::new("hostname").output_once_ended()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "local".to_string()
}

/// Safe cross-platform OS process liveness check (zombies count as dead). If the platform
/// probe tool cannot be executed, returns `true` conservatively so callers respect the active
/// lease until expiry rather than falsely declaring a live owner dead.
pub fn is_os_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let Some(end) = stat.rfind(')') else {
                    return true;
                };
                let state = stat[end + 1..].split_whitespace().next();
                !matches!(state, Some("Z"))
            }
            Err(_) => !std::path::Path::new("/proc/self/stat").exists(),
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Ok(out) = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output_once_ended()
        else {
            return true;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let Some(stat) = text.lines().find_map(|l| l.split_whitespace().next()) else {
            return false;
        };
        !stat.starts_with('Z')
    }
    #[cfg(windows)]
    {
        let Ok(out) = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
        else {
            return true;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        text.contains(&format!("\"{pid}\""))
    }
}

/// When a process started, in words that stay the same for as long as it runs, or `None` when this
/// system doesn't say.
fn process_start(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let stat = String::from_utf8_lossy(&stat);
        // The name before the last `)` may hold spaces.
        let after_name = &stat[stat.rfind(')')? + 1..];
        after_name.split_whitespace().nth(19).map(str::to_string)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // `ps` prints local time, and another daemon may run in another time zone or language.
        let out = std::process::Command::new("ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .envs([("TZ", "UTC"), ("LC_ALL", "C")])
            .output_once_ended()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let started = text.split_whitespace().collect::<Vec<_>>().join(" ");
        (!started.is_empty()).then_some(started)
    }
    #[cfg(windows)]
    {
        // `Get-Process` tells an ordinary user nothing of a service's start.
        let ask = format!(
            "(Get-CimInstance Win32_Process -Filter 'ProcessId={pid}').CreationDate.ToFileTimeUtc()"
        );
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ask])
            .output_once_ended()
            .ok()?;
        let started = String::from_utf8_lossy(&out.stdout).trim().to_string();
        started.parse::<u64>().is_ok().then_some(started)
    }
}

/// The claims turns in this process hold: how many times over, and the turn that holds each.
type ActiveClaims = Mutex<HashMap<String, (usize, CancelToken)>>;

fn active_claims() -> &'static ActiveClaims {
    static CLAIMS: OnceLock<ActiveClaims> = OnceLock::new();
    CLAIMS.get_or_init(Mutex::default)
}

/// Ends in `@` and when this process started, nothing if that can't be read, so that
/// [`is_execution_owner_live`] knows a later process with the same number isn't the owner.
fn next_claim_id(rng: &dyn Rng) -> String {
    static NEXT_CLAIM_SEQ: AtomicU64 = AtomicU64::new(1);
    static STARTED: OnceLock<String> = OnceLock::new();
    let seq = NEXT_CLAIM_SEQ.fetch_add(1, Ordering::Relaxed);
    if STARTED.get().is_none()
        && let Some(started) = process_start(std::process::id())
    {
        let _ = STARTED.set(started);
    }
    let started = STARTED.get().map_or("", String::as_str);
    format!("claim-{seq}-{}@{started}", random_hex(rng, 8))
}

/// A turn left behind for dead may never return to let go of its claim, so it holds none.
fn is_claim_active_in_process(claim_id: &str) -> bool {
    !claim_id.is_empty()
        && active_claims()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(claim_id)
            .is_some_and(|(_, turn)| !turn.is_abandoned())
}

struct ActiveClaimGuard {
    claim_id: String,
}

impl ActiveClaimGuard {
    fn enter(claim_id: String, turn: &CancelToken) -> Self {
        let mut claims = active_claims()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let held = claims.entry(claim_id.clone());
        held.or_insert_with(|| (0, turn.clone())).0 += 1;
        Self { claim_id }
    }
}

impl Drop for ActiveClaimGuard {
    fn drop(&mut self) {
        let mut claims = active_claims()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((count, _)) = claims.get_mut(&self.claim_id) {
            if *count <= 1 {
                claims.remove(&self.claim_id);
            } else {
                *count -= 1;
            }
        }
    }
}

struct HeartbeatStop<'a>(&'a (Mutex<bool>, Condvar));

impl Drop for HeartbeatStop<'_> {
    fn drop(&mut self) {
        let (m, cv) = self.0;
        *m.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cv.notify_all();
    }
}

/// Returns `true` when an [`ApprovalStage::Executing`], [`ApprovalStage::Expiring`], or
/// [`ApprovalStage::Executed`] checkpoint's owning claimant is still live, meaning competing
/// processes MUST NOT enter crash recovery or concurrently mutate session history.
///
/// Positive local liveness is checked BEFORE lease expiry: an active in-process claim guard or
/// a demonstrably live same-host `owner_pid` is never superseded merely because a lease
/// timestamp passed (e.g. during transient SQLite busy contention). Conversely, a dead
/// same-host `owner_pid` allows immediate crash recovery without waiting for lease expiry.
/// A live process that started at another time than `claim_id` names only has the owner's number.
/// Lease expiry governs only remote-host owners (whose PID cannot be probed locally) and legacy
/// unowned `Executing`/`Expiring`/`Executed` rows.
pub fn is_execution_owner_live(
    owner_pid: u32,
    owner_host: &str,
    claim_id: &str,
    lease_expires_at_ms: u64,
    now_ms: u64,
    local_host: &str,
    pid_alive: PidLiveness<'_>,
) -> bool {
    if is_claim_active_in_process(claim_id) {
        return true;
    }
    if !owner_host.is_empty() && owner_host == local_host && owner_pid != 0 {
        if owner_pid == std::process::id() {
            // Same OS process, but `claim_id` is no longer in the active claim set (for
            // example, the previous worker thread panicked and dropped its guard).
            return false;
        }
        let started = claim_id.split_once('@').map_or("", |(_, started)| started);
        return pid_alive(owner_pid)
            && (started.is_empty()
                || process_start(owner_pid).is_none_or(|now_there| now_there == started));
    }
    lease_expires_at_ms > 0 && now_ms < lease_expires_at_ms
}

/// Convenience liveness check for an [`ApprovalStage`] using the real local host and OS PID
/// liveness probe.
pub fn is_execution_owner_live_default(stage: &ApprovalStage, now_ms: u64) -> bool {
    match stage {
        ApprovalStage::Executing {
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
            ..
        }
        | ApprovalStage::Expiring {
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
            ..
        }
        | ApprovalStage::Executed {
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
            ..
        } => is_execution_owner_live(
            *owner_pid,
            owner_host,
            claim_id,
            *lease_expires_at_ms,
            now_ms,
            local_host_id(),
            &is_os_pid_alive,
        ),
        ApprovalStage::Pending => false,
    }
}

/// Outcome of resuming an approval checkpoint, preserving execution disposition and whether
/// the checkpoint was retired even when a subsequent model or history-persistence step fails.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeReport {
    pub disposition: Option<ApprovalDisposition>,
    pub checkpoint_retired: bool,
    pub result: Result<TurnOutcome, TurnError>,
}

impl ResumeReport {
    fn unconfirmed_refusal(
        deps: &TurnDeps<'_>,
        disposition: Option<ApprovalDisposition>,
        cause: ApprovalError,
    ) -> Self {
        let cause = match deps.cancel.stop_refused_approval() {
            Ok(()) => cause,
            Err(detail) => ApprovalError::Store(detail),
        };
        Self::failed(disposition, false, TurnError::RefusalRetirement(cause))
    }

    fn ok(
        disposition: Option<ApprovalDisposition>,
        checkpoint_retired: bool,
        outcome: TurnOutcome,
    ) -> Self {
        Self {
            disposition,
            checkpoint_retired,
            result: Ok(outcome),
        }
    }

    fn failed(
        disposition: Option<ApprovalDisposition>,
        checkpoint_retired: bool,
        err: TurnError,
    ) -> Self {
        Self {
            disposition,
            checkpoint_retired,
            result: Err(err),
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TurnError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error("the model gave no result (it stopped with {0:?})")]
    NoResult(StopReason),
    #[error(transparent)]
    Approval(#[from] ApprovalError),
    #[error("the model refused the turn, but approval settlement was not confirmed; do not retry")]
    RefusalRetirement(#[source] ApprovalError),
    #[error("history is not resumable: {0}")]
    NotResumable(String),
    #[error("failed to persist session history: {0}")]
    HistoryPersist(String),
}

fn event(deps: &TurnDeps, cfg: &TurnConfig, name: &str, level: Level) -> TelemetryEvent {
    TelemetryEvent::new("engine", name, level, deps.clock.now_ms())
        .attr("session_id", cfg.session_id.as_str())
        .attr("lane", cfg.lane.as_str())
}

fn ms(took: Duration) -> u64 {
    u64::try_from(took.as_millis()).unwrap_or(u64::MAX)
}

/// Puts on record that `what` happened `at` then, with the turn's id.
fn record_at(deps: &TurnDeps, cfg: &TurnConfig, what: &str, at: Instant) {
    let mut event = event(deps, cfg, what, Level::Info);
    event.ts_ms = event.ts_ms.saturating_sub(ms(at.elapsed()));
    if let Some(id) = deps.cancel.turn_id() {
        event = event.attr("turn_id", id);
    }
    deps.telemetry.emit(event);
}

/// A number for a turn's records, which says nothing about it.
pub fn new_turn_id() -> i64 {
    let mut bytes = [0; 8];
    crate::OsRng.fill(&mut bytes);
    i64::from_ne_bytes(bytes)
}

/// Begins the turn's records. It is the turn its host began on this thread for the same session,
/// or a new one.
fn begin_turn_trace(deps: &TurnDeps, cfg: &TurnConfig) -> TurnScope {
    let turn = Turn::current()
        .filter(|turn| *turn.session == *cfg.session_id)
        .unwrap_or_else(|| Turn::new(&cfg.session_id, deps.clock.now_ms()));
    deps.cancel.set_turn_id(turn.id);
    let scope = Turn::enter(Some(turn));
    deps.telemetry
        .emit(event(deps, cfg, "turn_start", Level::Info).in_turn());
    deps.cancel.set_ready(true);
    scope
}

fn end_turn_trace(deps: &TurnDeps, cfg: &TurnConfig, failed: bool) {
    let level = if failed { Level::Warn } else { Level::Info };
    deps.telemetry
        .emit(event(deps, cfg, "turn_end", level).in_turn());
}

/// Times one step: the model's reply, then the calls it asked for. It says so when dropped, which
/// writes to the database, so it is kept until the step is saved. One that failed or was cancelled
/// counts for as long as it ran. A restart takes the one under way with it.
struct StepTimer<'a> {
    deps: &'a TurnDeps<'a>,
    cfg: &'a TurnConfig,
    began: Instant,
    /// Unset while the model replies.
    model: Option<Duration>,
    /// How long its calls ran, and how many it asked for.
    calls: Option<(Duration, usize)>,
    /// Whether it only asked for something that another step reads.
    no_step: bool,
}

impl Drop for StepTimer<'_> {
    fn drop(&mut self) {
        if self.no_step {
            return;
        }
        let model = self.model.unwrap_or_else(|| self.began.elapsed());
        let (calls, count) = self.calls.unwrap_or_default();
        self.deps.telemetry.emit(
            event(self.deps, self.cfg, "step_timed", Level::Debug)
                .attr("model_ms", ms(model))
                .attr("calls_ms", ms(calls))
                .attr("calls", count)
                .attr("subagent", self.cfg.subagent_depth > 0),
        );
    }
}

/// Emits a `hook_run` event for each hook in `out`, tagged with the turn's session and lane.
fn record_hooks(deps: &TurnDeps, cfg: &TurnConfig, out: &HookOutcome) {
    for run in &out.runs {
        deps.telemetry.emit(
            run.telemetry("engine", deps.clock.now_ms())
                .attr("session_id", cfg.session_id.as_str())
                .attr("lane", cfg.lane.as_str()),
        );
    }
}

/// Runs `event` hooks with the turn's session id.
fn run_hooks(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    event: HookEvent,
    subject: &str,
    input: &serde_json::Value,
) -> HookOutcome {
    if !deps.hooks.handles(event) {
        return HookOutcome::default();
    }
    let out = deps.hooks.run_in_session(
        &cfg.session_id,
        cfg.trust,
        event,
        subject,
        input,
        deps.cancel,
    );
    record_hooks(deps, cfg, &out);
    out
}

/// Runs `sessionStart` hooks; returns context they inject.
pub fn session_start(deps: &TurnDeps, cfg: &TurnConfig) -> Vec<String> {
    let out = run_hooks(
        deps,
        cfg,
        HookEvent::SessionStart,
        &cfg.session_id,
        &serde_json::json!({}),
    );
    deps.telemetry
        .emit(event(deps, cfg, "session_start", Level::Info));
    out.injected_context
}

pub fn session_end(deps: &TurnDeps, cfg: &TurnConfig) {
    run_hooks(
        deps,
        cfg,
        HookEvent::SessionEnd,
        &cfg.session_id,
        &serde_json::json!({}),
    );
    deps.telemetry
        .emit(event(deps, cfg, "session_end", Level::Info));
}

/// Runs `turnStart` hooks on the user message that is about to start a turn, before the host
/// adds its turn context. `sense` is what their matcher matches and the hooks get the
/// message's text as `prompt`.
///
/// The host puts the returned `injected_context` with the turn's other evidence. When
/// `blocked` is set it does not run the turn or keep the message, and reports
/// [`blocked_turn`] instead.
pub fn turn_start(deps: &TurnDeps, cfg: &TurnConfig, sense: &str, user: &Message) -> HookOutcome {
    let input = serde_json::json!({ "prompt": user.text(), "sense": sense, "lane": cfg.lane });
    run_hooks(deps, cfg, HookEvent::TurnStart, sense, &input)
}

/// What a turn a `turnStart` hook blocked reports: the hook's reason, with nothing sent to the
/// model.
pub fn blocked_turn(reason: &str) -> TurnOutcome {
    TurnOutcome::Completed {
        text: format!("blocked by hook: {reason}"),
        steps: 0,
        usage: Usage::default(),
    }
}

/// Runs `turnEnd` hooks once a turn that reached the model has ended, after an approval
/// resume too. They observe: a block is ignored.
pub fn turn_end(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    sense: &str,
    outcome: &Result<TurnOutcome, TurnError>,
) {
    if !deps.hooks.handles(HookEvent::TurnEnd) {
        return;
    }
    let input = match outcome {
        Ok(TurnOutcome::Completed { text, steps, .. }) => serde_json::json!({
            "outcome": "completed", "text": text, "steps": steps
        }),
        Ok(TurnOutcome::AwaitingApproval(cp)) => serde_json::json!({
            "outcome": "awaiting_approval", "tool": cp.tool_call.name
        }),
        Ok(TurnOutcome::LoopBroken { reason, .. }) => {
            serde_json::json!({ "outcome": "loop_broken", "reason": reason.to_string() })
        }
        Ok(TurnOutcome::Cancelled) => serde_json::json!({ "outcome": "cancelled" }),
        Ok(TurnOutcome::BudgetExceeded { .. }) => {
            serde_json::json!({ "outcome": "budget_exceeded" })
        }
        Ok(TurnOutcome::TimedOut { .. }) => serde_json::json!({ "outcome": "timed_out" }),
        Err(e) => serde_json::json!({ "outcome": "error", "error": e.to_string() }),
    };
    run_hooks(deps, cfg, HookEvent::TurnEnd, sense, &input);
}

/// `content` with context from tool hooks after it, marked as the hooks'.
pub fn with_hook_context(content: String, context: &[String]) -> String {
    if context.is_empty() {
        return content;
    }
    format!(
        "{content}\n\n<hook_context>\n{}\n</hook_context>",
        context.join("\n\n")
    )
}

pub fn run_turn(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    user: Message,
) -> Result<TurnOutcome, TurnError> {
    run_turn_observed(deps, cfg, history, user, TurnObserver::default())
}

/// Runs a turn like [`run_turn`], forwarding assistant `TextDelta` chunks to `on_delta` in real
/// time while collecting the complete response for history, tool calls, usage, and blank-turn retry.
pub fn run_turn_streaming(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    user: Message,
    on_delta: &mut dyn FnMut(&str),
) -> Result<TurnOutcome, TurnError> {
    let observer = TurnObserver {
        on_delta: Some(on_delta),
        ..TurnObserver::default()
    };
    run_turn_observed(deps, cfg, history, user, observer)
}

/// Runs a turn like [`run_turn`], streaming text and reporting each completed step to
/// `observer`.
pub fn run_turn_observed(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    user: Message,
    observer: TurnObserver<'_>,
) -> Result<TurnOutcome, TurnError> {
    run_turn_counted(deps, cfg, history, user, observer, &mut Usage::default())
}

/// Runs a turn like [`run_turn_observed`], adding what it spends to `usage`, which a turn that
/// fails has spent too.
pub fn run_turn_counted(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    user: Message,
    mut observer: TurnObserver<'_>,
    usage: &mut Usage,
) -> Result<TurnOutcome, TurnError> {
    let _turn = begin_turn_trace(deps, cfg);
    let turn_start = history.len();
    let turn_clock = user.turn_clock.clone();
    history.push(user);
    let mut no_commit: Option<OnHistoryCommit<'_>> = None;
    let mut dctx = DriveContext {
        turn_start,
        turn_clock,
        prior_tool_effect: false,
        refused_picture_ids: Vec::new(),
        observer: &mut observer,
        commit_history: &mut no_commit,
        predecessor_id: None,
        predecessor_disposition: None,
        ownership_fence: None,
        suspended_successor_generation: None,
    };
    let outcome = drive(deps, cfg, history, usage, &mut dctx);
    end_turn_trace(deps, cfg, outcome.is_err());
    outcome
}

/// Resumes a turn suspended on a digest-bound approval. Verification and session/history
/// checks happen before consuming the checkpoint, so a wrong session or bad answer never
/// burns a pending approval.
pub fn resume_turn(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    answer: &ApprovalAnswer,
) -> Result<TurnOutcome, TurnError> {
    resume_turn_observed(deps, cfg, history, answer, TurnObserver::default())
}

/// Resumes a suspended turn like [`resume_turn`], streaming assistant `TextDelta` chunks to
/// `on_delta` in real time.
pub fn resume_turn_streaming(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    answer: &ApprovalAnswer,
    on_delta: &mut dyn FnMut(&str),
) -> Result<TurnOutcome, TurnError> {
    let observer = TurnObserver {
        on_delta: Some(on_delta),
        ..TurnObserver::default()
    };
    resume_turn_observed(deps, cfg, history, answer, observer)
}

/// Resumes a suspended turn like [`resume_turn`], streaming text and reporting each completed
/// step to `observer`.
///
/// The checkpoint is never deleted before the approved step executes and its outcome is
/// durably committed: it transitions `Pending -> Executing -> Executed` via atomic CAS before
/// removal so concurrent claimants can never double-execute and crashes recover without
/// re-running a consequential tool or losing a pending approval.
pub fn resume_turn_observed(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    answer: &ApprovalAnswer,
    observer: TurnObserver<'_>,
) -> Result<TurnOutcome, TurnError> {
    resume_turn_durable(deps, cfg, history, answer, observer, None).result
}

/// Resumes a suspended turn with an optional fallible history-commit hook, returning the
/// truthful [`ApprovalDisposition`] and whether the answered checkpoint was retired even if
/// a subsequent model or persistence step fails.
pub fn resume_turn_durable(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    answer: &ApprovalAnswer,
    observer: TurnObserver<'_>,
    commit_history: Option<OnHistoryCommit<'_>>,
) -> ResumeReport {
    let _turn = begin_turn_trace(deps, cfg);
    let report = resume_turn_durable_with_liveness(
        deps,
        cfg,
        history,
        answer,
        observer,
        commit_history,
        &is_os_pid_alive,
    );
    end_turn_trace(deps, cfg, report.result.is_err());
    report
}

/// Same as [`resume_turn_durable`], with an injectable OS PID liveness predicate for
/// deterministic cross-process [`ApprovalStage::Executing`] ownership tests.
pub fn resume_turn_durable_with_liveness(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    answer: &ApprovalAnswer,
    mut observer: TurnObserver<'_>,
    mut commit_history: Option<OnHistoryCommit<'_>>,
    pid_alive: PidLiveness<'_>,
) -> ResumeReport {
    let stored = match deps.approvals.get_with_generation(&answer.checkpoint_id) {
        Ok(Some(stored)) => stored,
        Ok(None) => {
            return ResumeReport::failed(
                None,
                false,
                TurnError::Approval(ApprovalError::Unknown(answer.checkpoint_id.clone())),
            );
        }
        Err(err) => return ResumeReport::failed(None, false, err.into()),
    };
    let mut checkpoint = stored.checkpoint;
    let mut generation = stored.generation;
    // Approving one call lends the rest of the turn nothing: it goes on with the asker's trust at most.
    let cfg = &TurnConfig {
        trust: cfg.trust.min(checkpoint.asker_trust),
        approver: Some(answer.actor_trust),
        ..cfg.clone()
    };
    let now_ms = deps.clock.now_ms();
    if checkpoint.stage.is_expiring()
        || (checkpoint.stage.is_pending() && now_ms >= checkpoint.expires_at_ms)
    {
        if checkpoint.session_id != cfg.session_id {
            return ResumeReport::failed(
                None,
                false,
                TurnError::NotResumable(format!(
                    "approval belongs to session `{}`, not `{}`",
                    checkpoint.session_id, cfg.session_id
                )),
            );
        }
        if checkpoint.stage.is_pending()
            && let Some(ref holder) = checkpoint.pending_hold
            && is_execution_owner_live(
                holder.owner_pid,
                &holder.owner_host,
                &holder.claim_id,
                holder.lease_expires_at_ms,
                now_ms,
                local_host_id(),
                pid_alive,
            )
        {
            deps.telemetry.emit(
                event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                    .attr("approval_id", checkpoint.id.as_str())
                    .attr("owner_pid", holder.owner_pid)
                    .attr("tool", checkpoint.tool_call.name.as_str()),
            );
            return ResumeReport::failed(
                None,
                false,
                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
            );
        }
        // Consult explicit `expiring_role` FIRST — BEFORE any legacy history inference or
        // predecessor/successor scan — so dead-owner crash recovery of dual-`Expiring`
        // checkpoints can NEVER reverse predecessor `A` and successor `B`.
        let explicit_role = match &checkpoint.stage {
            ApprovalStage::Expiring { expiring_role, .. } => expiring_role.clone(),
            _ => None,
        };
        if let Some(role) = explicit_role {
            match role {
                ExpiringRole::Predecessor {
                    successor_id,
                    disposition: pred_disp,
                } => {
                    return match deps.approvals.get_with_generation(&successor_id) {
                        Ok(Some(stored_successor))
                            if stored_successor.checkpoint.session_id == cfg.session_id =>
                        {
                            let pred_results = predecessor_stage_results(&checkpoint.stage);
                            execute_dual_expired_recovery(
                                deps,
                                cfg,
                                DualExpiredRecovery {
                                    predecessor: &mut checkpoint,
                                    predecessor_generation: generation,
                                    predecessor_results: pred_results,
                                    successor: stored_successor,
                                    disposition: pred_disp,
                                    report_disposition: pred_disp,
                                    conflict_id_from_successor: false,
                                },
                                history,
                                &mut observer,
                                &mut commit_history,
                                pid_alive,
                            )
                        }
                        Ok(_) => ResumeReport::failed(
                            None,
                            false,
                            TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                        ),
                        Err(err) => ResumeReport::failed(None, false, err.into()),
                    };
                }
                ExpiringRole::Successor { predecessor_id } => {
                    return match deps.approvals.get_with_generation(&predecessor_id) {
                        Ok(Some(stored_pred))
                            if stored_pred.checkpoint.session_id == cfg.session_id =>
                        {
                            let mut predecessor = stored_pred.checkpoint;
                            let pred_generation = stored_pred.generation;
                            let pred_disp =
                                resolve_predecessor_disposition(&checkpoint, &predecessor, history);
                            let pred_results = predecessor_stage_results(&predecessor.stage);
                            execute_dual_expired_recovery(
                                deps,
                                cfg,
                                DualExpiredRecovery {
                                    predecessor: &mut predecessor,
                                    predecessor_generation: pred_generation,
                                    predecessor_results: pred_results,
                                    successor: StoredApproval {
                                        checkpoint,
                                        generation,
                                    },
                                    disposition: pred_disp,
                                    report_disposition: ApprovalDisposition::Expired,
                                    conflict_id_from_successor: true,
                                },
                                history,
                                &mut observer,
                                &mut commit_history,
                                pid_alive,
                            )
                        }
                        Ok(_) => ResumeReport::failed(
                            None,
                            false,
                            TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                        ),
                        Err(err) => ResumeReport::failed(None, false, err.into()),
                    };
                }
                ExpiringRole::Standalone => {
                    // Explicitly standalone expired checkpoint: skip predecessor/successor
                    // discovery and finish standalone expiry directly below.
                }
            }
        } else {
            // For pre-upgrade untagged `Expiring` rows (`expiring_role == None`), resolve
            // predecessor/successor roles from `preserved_disposition` + shared `claim_id`
            // FIRST — BEFORE any legacy history inference — failing closed when ambiguous so
            // identical consecutive batches can never reverse `A` (`Executed`) and `B` (`Expired`).
            if let ApprovalStage::Expiring {
                claim_id,
                preserved_disposition,
                expiring_role: None,
                ..
            } = &checkpoint.stage
            {
                let claim_id_owned = claim_id.clone();
                let preserved_disposition = *preserved_disposition;
                if let Some(pred_disp) = preserved_disposition {
                    return match find_untagged_expiring_successor_by_claim(
                        deps.approvals,
                        &cfg.session_id,
                        &checkpoint.id,
                        &claim_id_owned,
                    ) {
                        Ok(Some(stored_successor)) => {
                            let pred_results = predecessor_stage_results(&checkpoint.stage);
                            execute_dual_expired_recovery(
                                deps,
                                cfg,
                                DualExpiredRecovery {
                                    predecessor: &mut checkpoint,
                                    predecessor_generation: generation,
                                    predecessor_results: pred_results,
                                    successor: stored_successor,
                                    disposition: pred_disp,
                                    report_disposition: pred_disp,
                                    conflict_id_from_successor: false,
                                },
                                history,
                                &mut observer,
                                &mut commit_history,
                                pid_alive,
                            )
                        }
                        Ok(None) => ResumeReport::failed(
                            None,
                            false,
                            TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                        ),
                        Err(err) => ResumeReport::failed(None, false, err),
                    };
                }
                if !claim_id_owned.is_empty() {
                    match find_untagged_expiring_predecessor_by_claim(
                        deps.approvals,
                        &cfg.session_id,
                        &checkpoint.id,
                        &claim_id_owned,
                    ) {
                        Ok(UntaggedExpiringPeer::MatchedPredecessor(stored_pred, pred_disp)) => {
                            let stored_pred = *stored_pred;
                            let mut predecessor = stored_pred.checkpoint;
                            let pred_generation = stored_pred.generation;
                            let pred_results = predecessor_stage_results(&predecessor.stage);
                            return execute_dual_expired_recovery(
                                deps,
                                cfg,
                                DualExpiredRecovery {
                                    predecessor: &mut predecessor,
                                    predecessor_generation: pred_generation,
                                    predecessor_results: pred_results,
                                    successor: StoredApproval {
                                        checkpoint,
                                        generation,
                                    },
                                    disposition: pred_disp,
                                    report_disposition: ApprovalDisposition::Expired,
                                    conflict_id_from_successor: true,
                                },
                                history,
                                &mut observer,
                                &mut commit_history,
                                pid_alive,
                            );
                        }
                        Ok(UntaggedExpiringPeer::Ambiguous) => {
                            return ResumeReport::failed(
                                None,
                                false,
                                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                            );
                        }
                        Ok(UntaggedExpiringPeer::None) => {}
                        Err(err) => return ResumeReport::failed(None, false, err),
                    }
                }
            }
            let retained_predecessor = match find_retained_predecessor(
                deps.approvals,
                &cfg.session_id,
                &checkpoint,
                history,
            ) {
                Ok(pred) => pred,
                Err(err) => return ResumeReport::failed(None, false, err),
            };
            if let Some(stored_pred) = retained_predecessor {
                let mut predecessor = stored_pred.checkpoint;
                let pred_generation = stored_pred.generation;
                let pred_disp = resolve_predecessor_disposition(&checkpoint, &predecessor, history);
                let pred_results = predecessor_stage_results(&predecessor.stage);
                return execute_dual_expired_recovery(
                    deps,
                    cfg,
                    DualExpiredRecovery {
                        predecessor: &mut predecessor,
                        predecessor_generation: pred_generation,
                        predecessor_results: pred_results,
                        successor: StoredApproval {
                            checkpoint,
                            generation,
                        },
                        disposition: pred_disp,
                        report_disposition: ApprovalDisposition::Expired,
                        conflict_id_from_successor: true,
                    },
                    history,
                    &mut observer,
                    &mut commit_history,
                    pid_alive,
                );
            }
        }
        // Reserve exclusive expiry ownership via atomic CAS BEFORE mutating or committing
        // history so neither a concurrent Pending -> Executing claim nor a competing Expiring
        // writer can race with expiry preservation.
        let expiring = match reserve_expiring_ownership(
            deps,
            cfg,
            &mut checkpoint,
            generation,
            now_ms,
            pid_alive,
        ) {
            Ok(reserved) => reserved,
            Err(err) => return ResumeReport::failed(None, false, err),
        };
        generation = expiring.generation;
        let single_disp = match &checkpoint.stage {
            ApprovalStage::Expiring {
                preserved_disposition: Some(disp),
                ..
            } => *disp,
            _ => ApprovalDisposition::Expired,
        };
        if !checkpoint.completed.is_empty() {
            let hcfg = HeartbeatConfig {
                approvals: deps.approvals,
                clock: deps.clock,
                checkpoint: &checkpoint,
                initial_generation: generation,
                claim_id: &expiring.claim_id,
                stage_kind: FencedStageKind::Expiring,
                lease_ms: cfg.execution_lease_ms,
                caller_cancel: deps.cancel,
            };
            let (commit_res, final_gen, lost) = with_checkpoint_heartbeat(hcfg, |fence| {
                fence.verify_still_owner()?;
                preserve_expired_checkpoint_in_history(&checkpoint, history);
                commit_step(history, &mut observer, &mut commit_history, Some(fence))?;
                fence.verify_still_owner()?;
                Ok(())
            });
            generation = final_gen;
            if lost {
                drop(expiring);
                return ResumeReport::failed(
                    None,
                    false,
                    TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                );
            }
            if let Err(err) = commit_res {
                drop(expiring);
                return ResumeReport::failed(
                    error_report_disposition(&err, single_disp),
                    false,
                    err,
                );
            }
        }
        let report = match deps.approvals.retire_if_generation_with_disposition(
            &checkpoint.id,
            generation,
            single_disp,
        ) {
            Ok(true) => ResumeReport::failed(
                Some(single_disp),
                true,
                TurnError::Approval(ApprovalError::Expired),
            ),
            Ok(false) => ResumeReport::failed(
                None,
                false,
                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
            ),
            Err(err) => ResumeReport::failed(Some(single_disp), false, err.into()),
        };
        drop(expiring);
        return report;
    }
    if let Err(err) = validate_answer_against_checkpoint(answer, &checkpoint) {
        return ResumeReport::failed(None, false, err.into());
    }
    if checkpoint.session_id != cfg.session_id {
        return ResumeReport::failed(
            None,
            false,
            TurnError::NotResumable(format!(
                "approval belongs to session `{}`, not `{}`",
                checkpoint.session_id, cfg.session_id
            )),
        );
    }
    for id in &checkpoint.read_notes {
        deps.cancel.read_note(id);
    }
    let mut usage = Usage::default();
    let disposition: ApprovalDisposition;
    let executed_reservation: ExecutedReservation;
    let mut initial_commit: Option<InitialExecutedCommit> = None;
    match checkpoint.stage.clone() {
        ApprovalStage::Expiring { .. } => {
            return ResumeReport::failed(None, false, TurnError::Approval(ApprovalError::Expired));
        }
        ApprovalStage::Pending => {
            if let Some(holder) = checkpoint.pending_hold.clone() {
                if is_execution_owner_live(
                    holder.owner_pid,
                    &holder.owner_host,
                    &holder.claim_id,
                    holder.lease_expires_at_ms,
                    now_ms,
                    local_host_id(),
                    pid_alive,
                ) {
                    deps.telemetry.emit(
                        event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                            .attr("approval_id", checkpoint.id.as_str())
                            .attr("owner_pid", holder.owner_pid)
                            .attr("tool", checkpoint.tool_call.name.as_str()),
                    );
                    return ResumeReport::failed(
                        None,
                        false,
                        TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                    );
                }
                // The owner holding `pending_hold` died or its lease expired while recovering
                // predecessor `A`. Check whether `A` still exists on disk: if so, finish
                // live-successor recovery (atomically retiring `A` and unholding `B`) before
                // claiming `B`; if `A` is already retired, clear the stale hold safely.
                let retained_pred = match holder.predecessor_id.as_deref() {
                    Some(pid) if pid != checkpoint.id => {
                        match deps.approvals.get_with_generation(pid) {
                            Ok(Some(stored)) if stored.checkpoint.session_id == cfg.session_id => {
                                Ok(Some(stored))
                            }
                            Ok(_) => find_retained_predecessor(
                                deps.approvals,
                                &cfg.session_id,
                                &checkpoint,
                                history,
                            ),
                            Err(err) => Err(err.into()),
                        }
                    }
                    _ => find_retained_predecessor(
                        deps.approvals,
                        &cfg.session_id,
                        &checkpoint,
                        history,
                    ),
                };
                match retained_pred {
                    Ok(Some(stored_pred)) => {
                        if stored_pred.checkpoint.stage.is_expiring()
                            || stored_pred.checkpoint.stage.is_pending()
                        {
                            return ResumeReport::failed(
                                None,
                                false,
                                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                            );
                        }
                        let mut predecessor = stored_pred.checkpoint;
                        let pred_generation = stored_pred.generation;
                        let pred_disp =
                            resolve_predecessor_disposition(&checkpoint, &predecessor, history);
                        let pred_results = predecessor_stage_results(&predecessor.stage);
                        let conflict_id = checkpoint.id.clone();
                        match execute_live_successor_pair_recovery(
                            deps,
                            cfg,
                            LiveSuccessorPairRecovery {
                                predecessor: &mut predecessor,
                                predecessor_generation: pred_generation,
                                predecessor_results: pred_results,
                                successor: &mut checkpoint,
                                successor_generation: generation,
                                disposition: pred_disp,
                                conflict_id,
                            },
                            history,
                            &mut observer,
                            &mut commit_history,
                            pid_alive,
                        ) {
                            Ok(new_gen) => {
                                generation = new_gen;
                            }
                            Err(err) => return ResumeReport::failed(None, false, err),
                        }
                    }
                    Ok(None) => {
                        checkpoint.pending_hold = None;
                    }
                    Err(err) => return ResumeReport::failed(None, false, err),
                }
            }
            let (calls, needs_restore) = match prepare_pending_calls(history, &checkpoint) {
                Ok(prepared) => prepared,
                Err(err) => return ResumeReport::failed(None, false, err),
            };
            // Ensure an unambiguous durable `assistant_message_id` BEFORE transitioning
            // Pending -> Executing so a crash at the very next instruction after CAS can
            // never match an earlier completed un-ID'd step in `history`.
            let ensured_step_id = checkpoint
                .assistant_message_id
                .clone()
                .or_else(|| {
                    (!needs_restore)
                        .then(|| history.last().and_then(|m| m.id.clone()))
                        .flatten()
                })
                .or_else(|| {
                    checkpoint
                        .assistant_message
                        .as_ref()
                        .and_then(|m| m.id.clone())
                })
                .unwrap_or_else(|| format!("step_{}", random_hex(deps.rng, 8)));
            checkpoint.assistant_message_id = Some(ensured_step_id.clone());
            if let Some(msg) = checkpoint.assistant_message.as_mut() {
                msg.id = Some(ensured_step_id);
            }
            checkpoint.pending_hold = None;
            let owner_pid = std::process::id();
            let owner_host = local_host_id().to_string();
            let claim_id = next_claim_id(deps.rng);
            let lease_ms = cfg.execution_lease_ms.max(100);
            let lease_expires_at_ms = deps.clock.now_ms().saturating_add(lease_ms);
            let executing_guard = ActiveClaimGuard::enter(claim_id.clone(), deps.cancel);
            let executing_stage = ApprovalStage::executing(
                answer.approved,
                owner_pid,
                owner_host.clone(),
                claim_id.clone(),
                lease_expires_at_ms,
            );
            let claimed = match cas_checkpoint_stage(
                deps.approvals,
                &checkpoint,
                generation,
                executing_stage.clone(),
            ) {
                Ok(claimed) => claimed,
                Err(err) => return ResumeReport::failed(None, false, err),
            };
            if !claimed {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_claim_conflict", Level::Warn)
                        .attr("approval_id", checkpoint.id.as_str())
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
                return ResumeReport::failed(
                    None,
                    false,
                    TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                );
            }
            checkpoint.stage = executing_stage;
            generation = generation.saturating_add(1);
            if needs_restore {
                if let Some(msg) = checkpoint_assistant_message(&checkpoint) {
                    let hcfg = HeartbeatConfig {
                        approvals: deps.approvals,
                        clock: deps.clock,
                        checkpoint: &checkpoint,
                        initial_generation: generation,
                        claim_id: &claim_id,
                        stage_kind: FencedStageKind::Executing,
                        lease_ms: cfg.execution_lease_ms,
                        caller_cancel: deps.cancel,
                    };
                    let (commit_res, final_gen, lost) = with_checkpoint_heartbeat(hcfg, |fence| {
                        fence.verify_still_owner()?;
                        history.push(msg);
                        commit_step(history, &mut observer, &mut commit_history, Some(fence))?;
                        fence.verify_still_owner()?;
                        Ok(())
                    });
                    generation = final_gen;
                    if lost {
                        drop(executing_guard);
                        return ResumeReport::failed(
                            None,
                            false,
                            TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                        );
                    }
                    if let Err(err) = commit_res {
                        drop(executing_guard);
                        return ResumeReport::failed(
                            error_report_disposition(&err, ApprovalDisposition::InterruptedUnknown),
                            false,
                            err,
                        );
                    }
                }
            } else if let Some(last) = history.last_mut()
                && last.id.is_none()
            {
                last.id = checkpoint.assistant_message_id.clone();
            }
            if let Some(teller) = &cfg.on_backup {
                (teller.0).step_made_by(checkpoint.made_by_backup.as_deref());
            }
            deps.telemetry.emit(
                event(deps, cfg, "approval_resolved", Level::Info)
                    .attr("approved", answer.approved)
                    .attr("tool", checkpoint.tool_call.name.as_str()),
            );
            let hcfg = HeartbeatConfig {
                approvals: deps.approvals,
                clock: deps.clock,
                checkpoint: &checkpoint,
                initial_generation: generation,
                claim_id: &claim_id,
                stage_kind: FencedStageKind::Executing,
                lease_ms: cfg.execution_lease_ms,
                caller_cancel: deps.cancel,
            };
            // The step that asked ended when it did: what was approved is timed by itself.
            let mut timer = None;
            let (call_step_res, final_gen, executing_lost) =
                with_checkpoint_heartbeat(hcfg, |fence| {
                    fence.verify_still_owner()?;
                    let fenced_deps = TurnDeps {
                        model: deps.model,
                        tools: deps.tools,
                        hooks: deps.hooks,
                        policy: deps.policy,
                        approvals: deps.approvals,
                        telemetry: deps.telemetry,
                        redactor: deps.redactor,
                        clock: deps.clock,
                        rng: deps.rng,
                        cancel: fence.cancel,
                    };
                    let mut breaker = LoopBreaker::default();
                    let assistant_message_index = history.len().checked_sub(1);
                    let assistant_message_id = history
                        .last()
                        .and_then(|m| m.id.as_deref())
                        .or(checkpoint.assistant_message_id.as_deref());
                    let batch = CallBatch {
                        calls: &calls,
                        history,
                        turn_start: current_turn_start(history),
                        refused_picture_ids: &checkpoint.refused_picture_ids,
                        start: checkpoint.call_index,
                        results: checkpoint.completed.clone(),
                        forced: Some((checkpoint.tool_call.clone(), answer.approved)),
                        turn_clock: checkpoint.turn_clock.as_ref(),
                        assistant_message: history.last(),
                        assistant_message_id,
                        assistant_message_index,
                        predecessor_id: Some(checkpoint.id.as_str()),
                        predecessor_disposition: None,
                        ownership_fence: Some(fence),
                        unsent: checkpoint.words_unsent,
                        no_word: false,
                        // Approved from elsewhere, its reply goes there and not to the chat.
                        wrote: cfg.waiting.as_ref().is_none_or(|w| w.wrote),
                        ahead: VecDeque::new(),
                    };
                    let timer = timer.insert(StepTimer {
                        deps,
                        cfg,
                        began: Instant::now(),
                        model: Some(Duration::ZERO),
                        calls: None,
                        no_step: false,
                    });
                    let left = calls.len().saturating_sub(checkpoint.call_index);
                    let step = process_calls(&fenced_deps, cfg, batch, &mut breaker, None);
                    timer.calls = Some((timer.began.elapsed(), left));
                    if fence.is_lost() {
                        return Err(fence.lost_error());
                    }
                    Ok(step)
                });
            generation = final_gen;
            if executing_lost {
                drop(executing_guard);
                return ResumeReport::failed(
                    None,
                    false,
                    TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                );
            }
            let call_step = match call_step_res {
                Ok(step) => step,
                Err(err) => {
                    drop(executing_guard);
                    return ResumeReport::failed(None, false, err);
                }
            };
            // Derive final disposition strictly from the actual outcome of the gated call.
            disposition = call_step.forced_disposition.unwrap_or(if answer.approved {
                ApprovalDisposition::InterruptedUnknown
            } else {
                ApprovalDisposition::Denied
            });
            match call_step.step {
                Step::Done(results) | Step::Steered(results) | Step::Rested(results) => {
                    let next_stage = ApprovalStage::executed(
                        answer.approved,
                        results.clone(),
                        false,
                        Some(disposition),
                        owner_pid,
                        owner_host,
                        claim_id.clone(),
                        deps.clock.now_ms().saturating_add(lease_ms),
                    );
                    match cas_checkpoint_stage(
                        deps.approvals,
                        &checkpoint,
                        generation,
                        next_stage.clone(),
                    ) {
                        Ok(true) => {
                            checkpoint.stage = next_stage;
                            generation = generation.saturating_add(1);
                            executed_reservation = ExecutedReservation {
                                generation,
                                claim_id,
                                _claim_guard: executing_guard,
                            };
                        }
                        Ok(false) => {
                            return ResumeReport::failed(
                                Some(disposition),
                                false,
                                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                            );
                        }
                        Err(err) => return ResumeReport::failed(Some(disposition), false, err),
                    }
                    initial_commit = Some(InitialExecutedCommit {
                        needs_restore: false,
                        ensure_assistant_id: false,
                        results,
                        interrupted_recovered_approved: None,
                    });
                }
                Step::Suspended(cp, succ_generation) => {
                    // Commit session history durably under a dual-checkpoint heartbeat + ownership
                    // fence covering BOTH predecessor A (`Executing`) and newly created held
                    // successor B (`PendingHold`), then atomically retire A and clear B's
                    // `pending_hold` in ONE `retire_and_update_atomic` transaction.
                    let report = commit_and_retire_predecessor_for_new_successor(
                        deps,
                        cfg,
                        NewSuccessorHandoff {
                            predecessor: &checkpoint,
                            predecessor_generation: generation,
                            predecessor_stage_kind: FencedStageKind::Executing,
                            successor: cp,
                            successor_generation: succ_generation,
                            claim_id: &claim_id,
                            disposition,
                        },
                        history,
                        &mut observer,
                        &mut commit_history,
                    );
                    drop(executing_guard);
                    return report;
                }
                Step::Broken(reason, results) => {
                    let next_stage = ApprovalStage::executed(
                        answer.approved,
                        results.clone(),
                        false,
                        Some(disposition),
                        owner_pid,
                        owner_host,
                        claim_id.clone(),
                        deps.clock.now_ms().saturating_add(lease_ms),
                    );
                    match cas_checkpoint_stage(
                        deps.approvals,
                        &checkpoint,
                        generation,
                        next_stage.clone(),
                    ) {
                        Ok(true) => {
                            checkpoint.stage = next_stage;
                            generation = generation.saturating_add(1);
                        }
                        Ok(false) => {
                            return ResumeReport::failed(
                                Some(disposition),
                                false,
                                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                            );
                        }
                        Err(err) => return ResumeReport::failed(Some(disposition), false, err),
                    }
                    let hcfg = HeartbeatConfig {
                        approvals: deps.approvals,
                        clock: deps.clock,
                        checkpoint: &checkpoint,
                        initial_generation: generation,
                        claim_id: &claim_id,
                        stage_kind: FencedStageKind::Executed,
                        lease_ms: cfg.execution_lease_ms,
                        caller_cancel: deps.cancel,
                    };
                    let (commit_res, final_gen, lost) = with_checkpoint_heartbeat(hcfg, |fence| {
                        fence.verify_still_owner()?;
                        history.push(Message::user(results));
                        commit_step(history, &mut observer, &mut commit_history, Some(fence))?;
                        fence.verify_still_owner()?;
                        Ok(())
                    });
                    generation = final_gen;
                    if lost {
                        drop(executing_guard);
                        return ResumeReport::failed(
                            None,
                            false,
                            TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                        );
                    }
                    if let Err(err) = commit_res {
                        drop(executing_guard);
                        return ResumeReport::failed(
                            error_report_disposition(&err, disposition),
                            false,
                            err,
                        );
                    }
                    let retired = deps.approvals.retire_if_generation_with_disposition(
                        &checkpoint.id,
                        generation,
                        disposition,
                    );
                    drop(executing_guard);
                    match retired {
                        Ok(true) => {
                            return ResumeReport::ok(
                                Some(disposition),
                                true,
                                TurnOutcome::LoopBroken { reason, usage },
                            );
                        }
                        Ok(false) => {
                            return ResumeReport::failed(
                                Some(disposition),
                                false,
                                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                            );
                        }
                        Err(err) => {
                            return ResumeReport::failed(Some(disposition), false, err.into());
                        }
                    }
                }
                Step::Cancelled(results) => {
                    let next_stage = ApprovalStage::executed(
                        answer.approved,
                        results.clone(),
                        false,
                        Some(disposition),
                        owner_pid,
                        owner_host,
                        claim_id.clone(),
                        deps.clock.now_ms().saturating_add(lease_ms),
                    );
                    match cas_checkpoint_stage(
                        deps.approvals,
                        &checkpoint,
                        generation,
                        next_stage.clone(),
                    ) {
                        Ok(true) => {
                            checkpoint.stage = next_stage;
                            generation = generation.saturating_add(1);
                        }
                        Ok(false) => {
                            return ResumeReport::failed(
                                Some(disposition),
                                false,
                                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                            );
                        }
                        Err(err) => return ResumeReport::failed(Some(disposition), false, err),
                    }
                    let hcfg = HeartbeatConfig {
                        approvals: deps.approvals,
                        clock: deps.clock,
                        checkpoint: &checkpoint,
                        initial_generation: generation,
                        claim_id: &claim_id,
                        stage_kind: FencedStageKind::Executed,
                        lease_ms: cfg.execution_lease_ms,
                        caller_cancel: deps.cancel,
                    };
                    let (commit_res, final_gen, lost) = with_checkpoint_heartbeat(hcfg, |fence| {
                        fence.verify_still_owner()?;
                        history.push(Message::user(results));
                        commit_step(history, &mut observer, &mut commit_history, Some(fence))?;
                        fence.verify_still_owner()?;
                        Ok(())
                    });
                    generation = final_gen;
                    if lost {
                        drop(executing_guard);
                        return ResumeReport::failed(
                            None,
                            false,
                            TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                        );
                    }
                    if let Err(err) = commit_res {
                        drop(executing_guard);
                        return ResumeReport::failed(
                            error_report_disposition(&err, disposition),
                            false,
                            err,
                        );
                    }
                    let retired = deps.approvals.retire_if_generation_with_disposition(
                        &checkpoint.id,
                        generation,
                        disposition,
                    );
                    drop(executing_guard);
                    match retired {
                        Ok(true) => {
                            return ResumeReport::ok(
                                Some(disposition),
                                true,
                                TurnOutcome::Cancelled,
                            );
                        }
                        Ok(false) => {
                            return ResumeReport::failed(
                                Some(disposition),
                                false,
                                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                            );
                        }
                        Err(err) => {
                            return ResumeReport::failed(Some(disposition), false, err.into());
                        }
                    }
                }
                Step::OwnershipLost(err) => {
                    drop(executing_guard);
                    return ResumeReport::failed(
                        error_report_disposition(&err, disposition),
                        false,
                        err,
                    );
                }
            }
        }
        ApprovalStage::Executing {
            approved,
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
        } => {
            if answer.approved != approved {
                return ResumeReport::failed(
                    None,
                    false,
                    TurnError::NotResumable(
                        "approval was already resolved with a different decision".into(),
                    ),
                );
            }
            if is_execution_owner_live(
                owner_pid,
                &owner_host,
                &claim_id,
                lease_expires_at_ms,
                deps.clock.now_ms(),
                local_host_id(),
                pid_alive,
            ) {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                        .attr("approval_id", checkpoint.id.as_str())
                        .attr("owner_pid", owner_pid)
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
                return ResumeReport::failed(
                    None,
                    false,
                    TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                );
            }
            match find_successor(
                deps.approvals,
                &cfg.session_id,
                &checkpoint,
                history,
                deps.clock.now_ms(),
            ) {
                Ok(Successor::Live(stored_successor)) => {
                    let disp = stored_successor
                        .checkpoint
                        .predecessor_disposition
                        .unwrap_or_else(|| {
                            derive_successor_predecessor_disposition(
                                approved,
                                &stored_successor.checkpoint,
                                history,
                                &checkpoint,
                            )
                        });
                    return finish_dual_checkpoint_recovery(
                        deps,
                        cfg,
                        DualRecovery {
                            predecessor: &mut checkpoint,
                            predecessor_generation: generation,
                            predecessor_results: None,
                            successor: stored_successor,
                            disposition: disp,
                        },
                        history,
                        &mut observer,
                        &mut commit_history,
                        pid_alive,
                    );
                }
                Ok(Successor::Expired(stored_successor)) => {
                    let disp = stored_successor
                        .checkpoint
                        .predecessor_disposition
                        .unwrap_or_else(|| {
                            derive_successor_predecessor_disposition(
                                approved,
                                &stored_successor.checkpoint,
                                history,
                                &checkpoint,
                            )
                        });
                    return execute_dual_expired_recovery(
                        deps,
                        cfg,
                        DualExpiredRecovery {
                            predecessor: &mut checkpoint,
                            predecessor_generation: generation,
                            predecessor_results: None,
                            successor: stored_successor,
                            disposition: disp,
                            report_disposition: disp,
                            conflict_id_from_successor: false,
                        },
                        history,
                        &mut observer,
                        &mut commit_history,
                        pid_alive,
                    );
                }
                Ok(Successor::None) => {}
                Err(err) => return ResumeReport::failed(None, false, err),
            }
            if let Some(batch) = unambiguous_completed_result_batch(history, &checkpoint) {
                disposition =
                    disposition_from_batch(approved, false, batch, &checkpoint.tool_call.id)
                        .unwrap_or(ApprovalDisposition::InterruptedUnknown);
                if has_completed_assistant_reply_for(history, &checkpoint) {
                    match deps.approvals.retire_if_generation_with_disposition(
                        &checkpoint.id,
                        generation,
                        disposition,
                    ) {
                        Ok(true) => {
                            if let Some(outcome) =
                                completed_assistant_reply_for(history, &checkpoint, &mut observer)
                            {
                                return ResumeReport::ok(Some(disposition), true, outcome);
                            }
                        }
                        Ok(false) => {
                            return ResumeReport::failed(
                                None,
                                false,
                                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                            );
                        }
                        Err(err) => {
                            return ResumeReport::failed(Some(disposition), false, err.into());
                        }
                    }
                }
                if history
                    .last()
                    .is_some_and(|m| m.role == Role::Assistant && m.has_tool_use())
                {
                    return ResumeReport::failed(
                        Some(disposition),
                        false,
                        TurnError::NotResumable(
                            "history ends in unanswered tool calls after executing approval".into(),
                        ),
                    );
                }
                if history.last().is_some_and(|m| m.role == Role::Assistant) {
                    return ResumeReport::failed(
                        Some(disposition),
                        false,
                        TurnError::NotResumable(
                            "history ends in proactive or non-model assistant message after executing approval"
                                .into(),
                        ),
                    );
                }
                let batch_results: Vec<ContentBlock> = batch
                    .iter()
                    .flat_map(|m| m.content.iter().cloned())
                    .collect();
                let reserved = match reserve_executed_ownership(
                    deps,
                    cfg,
                    &mut checkpoint,
                    generation,
                    approved,
                    batch_results,
                    false,
                    disposition,
                    deps.clock.now_ms(),
                    pid_alive,
                ) {
                    Ok(reserved) => reserved,
                    Err(err) => {
                        return ResumeReport::failed(
                            error_report_disposition(&err, disposition),
                            false,
                            err,
                        );
                    }
                };
                executed_reservation = reserved;
            } else {
                let (calls, needs_restore) = match prepare_pending_calls(history, &checkpoint) {
                    Ok(prepared) => prepared,
                    Err(err) => return ResumeReport::failed(None, false, err),
                };
                let mut results = checkpoint.completed.clone();
                let id = &checkpoint.tool_call.id;
                results.push(if approved {
                    ContentBlock::tool_result(id, INTERRUPTED_TOOL_RESULT, true)
                } else {
                    ContentBlock::not_run(id, "denied by the approver")
                });
                skipped(
                    &calls,
                    checkpoint.call_index + 1,
                    &mut results,
                    "interrupted by a crash during the previous call",
                );
                let interrupted = approved;
                disposition = if approved {
                    ApprovalDisposition::InterruptedUnknown
                } else {
                    ApprovalDisposition::Denied
                };
                let reserved = match reserve_executed_ownership(
                    deps,
                    cfg,
                    &mut checkpoint,
                    generation,
                    approved,
                    results.clone(),
                    interrupted,
                    disposition,
                    deps.clock.now_ms(),
                    pid_alive,
                ) {
                    Ok(reserved) => reserved,
                    Err(err) => {
                        return ResumeReport::failed(
                            error_report_disposition(&err, disposition),
                            false,
                            err,
                        );
                    }
                };
                executed_reservation = reserved;
                initial_commit = Some(InitialExecutedCommit {
                    needs_restore,
                    ensure_assistant_id: true,
                    results,
                    interrupted_recovered_approved: Some(approved),
                });
            }
        }
        ApprovalStage::Executed {
            approved,
            results,
            interrupted,
            disposition: stored_disposition,
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
        } => {
            if answer.approved != approved {
                return ResumeReport::failed(
                    None,
                    false,
                    TurnError::NotResumable(
                        "approval was already resolved with a different decision".into(),
                    ),
                );
            }
            if is_execution_owner_live(
                owner_pid,
                &owner_host,
                &claim_id,
                lease_expires_at_ms,
                deps.clock.now_ms(),
                local_host_id(),
                pid_alive,
            ) {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                        .attr("approval_id", checkpoint.id.as_str())
                        .attr("owner_pid", owner_pid)
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
                return ResumeReport::failed(
                    None,
                    false,
                    TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                );
            }
            disposition = stored_disposition.unwrap_or_else(|| {
                derive_disposition_from_results(
                    approved,
                    interrupted,
                    &results,
                    history,
                    &checkpoint,
                )
            });
            match find_successor(
                deps.approvals,
                &cfg.session_id,
                &checkpoint,
                history,
                deps.clock.now_ms(),
            ) {
                Ok(Successor::Live(stored_successor)) => {
                    let disp = stored_successor
                        .checkpoint
                        .predecessor_disposition
                        .unwrap_or(disposition);
                    return finish_dual_checkpoint_recovery(
                        deps,
                        cfg,
                        DualRecovery {
                            predecessor: &mut checkpoint,
                            predecessor_generation: generation,
                            predecessor_results: Some(results),
                            successor: stored_successor,
                            disposition: disp,
                        },
                        history,
                        &mut observer,
                        &mut commit_history,
                        pid_alive,
                    );
                }
                Ok(Successor::Expired(stored_successor)) => {
                    let disp = stored_successor
                        .checkpoint
                        .predecessor_disposition
                        .unwrap_or(disposition);
                    return execute_dual_expired_recovery(
                        deps,
                        cfg,
                        DualExpiredRecovery {
                            predecessor: &mut checkpoint,
                            predecessor_generation: generation,
                            predecessor_results: Some(results),
                            successor: stored_successor,
                            disposition: disp,
                            report_disposition: disp,
                            conflict_id_from_successor: false,
                        },
                        history,
                        &mut observer,
                        &mut commit_history,
                        pid_alive,
                    );
                }
                Ok(Successor::None) => {}
                Err(err) => {
                    return ResumeReport::failed(
                        error_report_disposition(&err, disposition),
                        false,
                        err,
                    );
                }
            }
            if current_turn_has_tool_result_for(history, &checkpoint) {
                if has_completed_assistant_reply_for(history, &checkpoint) {
                    match deps.approvals.retire_if_generation_with_disposition(
                        &checkpoint.id,
                        generation,
                        disposition,
                    ) {
                        Ok(true) => {
                            deps.telemetry.emit(
                                event(deps, cfg, "approval_resumed_from_executed", Level::Info)
                                    .attr("approved", approved)
                                    .attr("tool", checkpoint.tool_call.name.as_str()),
                            );
                            if let Some(outcome) =
                                completed_assistant_reply_for(history, &checkpoint, &mut observer)
                            {
                                return ResumeReport::ok(Some(disposition), true, outcome);
                            }
                        }
                        Ok(false) => {
                            return ResumeReport::failed(
                                None,
                                false,
                                TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                            );
                        }
                        Err(err) => {
                            return ResumeReport::failed(Some(disposition), false, err.into());
                        }
                    }
                }
                if history
                    .last()
                    .is_some_and(|m| m.role == Role::Assistant && m.has_tool_use())
                {
                    return ResumeReport::failed(
                        Some(disposition),
                        false,
                        TurnError::NotResumable(
                            "history ends in unanswered tool calls after executed approval".into(),
                        ),
                    );
                }
                if history.last().is_some_and(|m| m.role == Role::Assistant) {
                    return ResumeReport::failed(
                        Some(disposition),
                        false,
                        TurnError::NotResumable(
                            "history ends in proactive or non-model assistant message after executed approval"
                                .into(),
                        ),
                    );
                }
                let reserved = match reserve_executed_ownership(
                    deps,
                    cfg,
                    &mut checkpoint,
                    generation,
                    approved,
                    results,
                    interrupted,
                    disposition,
                    deps.clock.now_ms(),
                    pid_alive,
                ) {
                    Ok(reserved) => reserved,
                    Err(err) => {
                        return ResumeReport::failed(
                            error_report_disposition(&err, disposition),
                            false,
                            err,
                        );
                    }
                };
                executed_reservation = reserved;
                deps.telemetry.emit(
                    event(deps, cfg, "approval_resumed_from_executed", Level::Info)
                        .attr("approved", approved)
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
            } else if let Ok((_, needs_restore)) = prepare_pending_calls(history, &checkpoint) {
                let reserved = match reserve_executed_ownership(
                    deps,
                    cfg,
                    &mut checkpoint,
                    generation,
                    approved,
                    results.clone(),
                    interrupted,
                    disposition,
                    deps.clock.now_ms(),
                    pid_alive,
                ) {
                    Ok(reserved) => reserved,
                    Err(err) => {
                        return ResumeReport::failed(
                            error_report_disposition(&err, disposition),
                            false,
                            err,
                        );
                    }
                };
                executed_reservation = reserved;
                deps.telemetry.emit(
                    event(deps, cfg, "approval_resumed_from_executed", Level::Info)
                        .attr("approved", approved)
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
                initial_commit = Some(InitialExecutedCommit {
                    needs_restore,
                    ensure_assistant_id: true,
                    results,
                    interrupted_recovered_approved: None,
                });
            } else if has_completed_assistant_reply_for(history, &checkpoint) {
                match deps.approvals.retire_if_generation_with_disposition(
                    &checkpoint.id,
                    generation,
                    disposition,
                ) {
                    Ok(true) => {
                        deps.telemetry.emit(
                            event(deps, cfg, "approval_resumed_from_executed", Level::Info)
                                .attr("approved", approved)
                                .attr("tool", checkpoint.tool_call.name.as_str()),
                        );
                        if let Some(outcome) =
                            completed_assistant_reply_for(history, &checkpoint, &mut observer)
                        {
                            return ResumeReport::ok(Some(disposition), true, outcome);
                        }
                    }
                    Ok(false) => {
                        return ResumeReport::failed(
                            None,
                            false,
                            TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                        );
                    }
                    Err(err) => {
                        return ResumeReport::failed(Some(disposition), false, err.into());
                    }
                }
                return ResumeReport::failed(
                    Some(disposition),
                    false,
                    TurnError::NotResumable("pending call no longer matches history".into()),
                );
            } else if !history.last().is_some_and(|m| m.role == Role::User) {
                return ResumeReport::failed(
                    Some(disposition),
                    false,
                    TurnError::NotResumable("pending call no longer matches history".into()),
                );
            } else {
                let reserved = match reserve_executed_ownership(
                    deps,
                    cfg,
                    &mut checkpoint,
                    generation,
                    approved,
                    results,
                    interrupted,
                    disposition,
                    deps.clock.now_ms(),
                    pid_alive,
                ) {
                    Ok(reserved) => reserved,
                    Err(err) => {
                        return ResumeReport::failed(
                            error_report_disposition(&err, disposition),
                            false,
                            err,
                        );
                    }
                };
                executed_reservation = reserved;
                deps.telemetry.emit(
                    event(deps, cfg, "approval_resumed_from_executed", Level::Info)
                        .attr("approved", approved)
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
            }
        }
    }
    let (drive_res, final_gen, ownership_lost) = run_fenced_executed_turn(
        deps,
        cfg,
        &checkpoint,
        &executed_reservation,
        disposition,
        initial_commit,
        FencedTurnIo {
            history,
            usage: &mut usage,
            observer: &mut observer,
            commit_history: &mut commit_history,
        },
    );
    if ownership_lost {
        drop(executed_reservation);
        let cause = ApprovalError::AlreadyClaimed(checkpoint.id);
        return if matches!(drive_res, Err(TurnError::Model(ModelError::Refused(_)))) {
            ResumeReport::unconfirmed_refusal(deps, None, cause)
        } else {
            ResumeReport::failed(None, false, TurnError::Approval(cause))
        };
    }
    match drive_res {
        Ok(FencedDriveOutcome {
            outcome: TurnOutcome::AwaitingApproval(cp),
            suspended_successor_generation,
        }) => {
            let report = commit_and_retire_predecessor_for_new_successor(
                deps,
                cfg,
                NewSuccessorHandoff {
                    predecessor: &checkpoint,
                    predecessor_generation: final_gen,
                    predecessor_stage_kind: FencedStageKind::Executed,
                    successor: cp,
                    successor_generation: suspended_successor_generation,
                    claim_id: &executed_reservation.claim_id,
                    disposition,
                },
                history,
                &mut observer,
                &mut commit_history,
            );
            drop(executed_reservation);
            report
        }
        Ok(FencedDriveOutcome { outcome, .. }) => {
            let retired = deps.approvals.retire_if_generation_with_disposition(
                &checkpoint.id,
                final_gen,
                disposition,
            );
            drop(executed_reservation);
            match retired {
                Ok(true) => ResumeReport::ok(Some(disposition), true, outcome),
                Ok(false) => ResumeReport::failed(
                    None,
                    false,
                    TurnError::Approval(ApprovalError::AlreadyClaimed(checkpoint.id)),
                ),
                Err(err) => ResumeReport::failed(Some(disposition), false, err.into()),
            }
        }
        Err(err) => {
            if matches!(err, TurnError::Approval(ApprovalError::AlreadyClaimed(_))) {
                drop(executed_reservation);
                return ResumeReport::failed(None, false, err);
            }
            if matches!(err, TurnError::HistoryPersist(_) | TurnError::Approval(_)) {
                drop(executed_reservation);
                // History commit or ownership-verification store read failed: retain the
                // checkpoint so retry never loses the executed or interrupted tool result.
                return ResumeReport::failed(Some(disposition), false, err);
            }
            // The tool result (or interrupted recovery result) is already committed in
            // `history`; record the authoritative shared disposition and retire the spent
            // checkpoint conditionally on our generation while preserving the model error
            // for outage retry handling.
            // An attempt left behind only retires it: the one in its place decides how the turn ends.
            if let TurnError::Model(ModelError::Refused(reason)) = &err
                && !deps.cancel.is_abandoned()
            {
                let retired = deps.approvals.retire_refused_if_generation(
                    &checkpoint.id,
                    final_gen,
                    disposition,
                    reason,
                    &deps.cancel.steer_notes(),
                    deps.clock.now_ms(),
                );
                drop(executed_reservation);
                // Only the owner that committed the refusal may settle it. Losing the
                // generation is not an invitation to resume or retry the refused request.
                return match retired {
                    Ok(true) => ResumeReport::failed(Some(disposition), true, err),
                    Ok(false) => ResumeReport::unconfirmed_refusal(
                        deps,
                        None,
                        ApprovalError::AlreadyClaimed(checkpoint.id),
                    ),
                    Err(error) => ResumeReport::unconfirmed_refusal(deps, Some(disposition), error),
                };
            }
            let retired = deps.approvals.retire_if_generation_with_disposition(
                &checkpoint.id,
                final_gen,
                disposition,
            );
            drop(executed_reservation);
            ResumeReport::failed(Some(disposition), matches!(retired, Ok(true)), err)
        }
    }
}

fn commit_step(
    history: &[Message],
    observer: &mut TurnObserver<'_>,
    commit_history: &mut Option<OnHistoryCommit<'_>>,
    fence: Option<&OwnershipFence<'_>>,
) -> Result<(), TurnError> {
    persist_step(history, commit_history, fence)?;
    observer.step_complete(history);
    Ok(())
}

fn persist_step(
    history: &[Message],
    commit_history: &mut Option<OnHistoryCommit<'_>>,
    fence: Option<&OwnershipFence<'_>>,
) -> Result<(), TurnError> {
    if let Some(fence) = fence {
        fence.verify_still_owner()?;
    }
    let history_fence = fence.map(OwnershipFence::to_history_fence);
    if let Some(commit) = commit_history.as_deref_mut()
        && let Err(err) = commit(history, history_fence.as_ref())
    {
        return match err {
            HistoryCommitError::OwnershipLost => {
                if let Some(fence) = fence {
                    Err(fence.mark_lost())
                } else {
                    Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                        String::new(),
                    )))
                }
            }
            HistoryCommitError::Io(detail) => {
                if let Some(fence) = fence
                    && fence.is_lost()
                {
                    return Err(fence.lost_error());
                }
                Err(TurnError::HistoryPersist(detail))
            }
        };
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FencedStageKind {
    Executing,
    Executed,
    Expiring,
    PendingHold,
}

fn checkpoint_matches_claim(
    cp: &ApprovalCheckpoint,
    kind: FencedStageKind,
    expected_claim: &str,
) -> Option<u64> {
    match (kind, &cp.stage) {
        (
            FencedStageKind::Executing,
            ApprovalStage::Executing {
                claim_id,
                lease_expires_at_ms,
                ..
            },
        )
        | (
            FencedStageKind::Executed,
            ApprovalStage::Executed {
                claim_id,
                lease_expires_at_ms,
                ..
            },
        )
        | (
            FencedStageKind::Expiring,
            ApprovalStage::Expiring {
                claim_id,
                lease_expires_at_ms,
                ..
            },
        ) if claim_id == expected_claim => Some(*lease_expires_at_ms),
        (FencedStageKind::PendingHold, ApprovalStage::Pending) => cp
            .pending_hold
            .as_ref()
            .filter(|h| h.claim_id == expected_claim)
            .map(|h| h.lease_expires_at_ms),
        _ => None,
    }
}

fn checkpoint_lease_expires_at_ms(cp: &ApprovalCheckpoint, kind: FencedStageKind) -> u64 {
    match (kind, &cp.stage) {
        (
            FencedStageKind::Executing,
            ApprovalStage::Executing {
                lease_expires_at_ms,
                ..
            },
        )
        | (
            FencedStageKind::Executed,
            ApprovalStage::Executed {
                lease_expires_at_ms,
                ..
            },
        )
        | (
            FencedStageKind::Expiring,
            ApprovalStage::Expiring {
                lease_expires_at_ms,
                ..
            },
        ) => *lease_expires_at_ms,
        (FencedStageKind::PendingHold, ApprovalStage::Pending) => cp
            .pending_hold
            .as_ref()
            .map_or(0, |h| h.lease_expires_at_ms),
        _ => 0,
    }
}

fn with_checkpoint_renewed_lease(
    cp: &ApprovalCheckpoint,
    kind: FencedStageKind,
    renewed_expires: u64,
) -> Option<ApprovalCheckpoint> {
    let mut updated = cp.clone();
    match (kind, &mut updated.stage) {
        (
            FencedStageKind::Executing,
            ApprovalStage::Executing {
                lease_expires_at_ms,
                ..
            },
        )
        | (
            FencedStageKind::Executed,
            ApprovalStage::Executed {
                lease_expires_at_ms,
                ..
            },
        )
        | (
            FencedStageKind::Expiring,
            ApprovalStage::Expiring {
                lease_expires_at_ms,
                ..
            },
        ) => {
            *lease_expires_at_ms = renewed_expires;
            Some(updated)
        }
        (FencedStageKind::PendingHold, ApprovalStage::Pending) => {
            let hold = updated.pending_hold.as_mut()?;
            hold.lease_expires_at_ms = renewed_expires;
            Some(updated)
        }
        _ => None,
    }
}

/// Shared end-to-end ownership fence linking a lease-renewal heartbeat to every history
/// commit, model call, tool dispatch, and successor checkpoint write.
struct OwnershipFence<'a> {
    store: &'a dyn ApprovalStore,
    clock: &'a dyn Clock,
    checkpoint_id: &'a str,
    secondary_checkpoint_id: Option<&'a str>,
    conflict_id: &'a str,
    claim_id: &'a str,
    stage_kind: FencedStageKind,
    secondary_stage_kind: Option<FencedStageKind>,
    ownership_lost: &'a AtomicBool,
    cancel: &'a CancelToken,
}

impl OwnershipFence<'_> {
    fn is_lost(&self) -> bool {
        self.ownership_lost.load(Ordering::Acquire)
    }

    fn lost_error(&self) -> TurnError {
        TurnError::Approval(ApprovalError::AlreadyClaimed(self.conflict_id.to_string()))
    }

    fn mark_lost(&self) -> TurnError {
        self.ownership_lost.store(true, Ordering::Release);
        self.cancel.cancel();
        self.lost_error()
    }

    fn to_history_fence(&self) -> HistoryOwnershipFence {
        HistoryOwnershipFence {
            checkpoint_id: self.checkpoint_id.to_string(),
            secondary_checkpoint_id: self.secondary_checkpoint_id.map(str::to_string),
            claim_id: self.claim_id.to_string(),
        }
    }

    fn check_one(&self, id: &str, kind: FencedStageKind) -> Result<(), TurnError> {
        let Some(stored) = self.store.get_with_generation(id)? else {
            return Err(self.mark_lost());
        };
        let Some(lease_expires_at_ms) =
            checkpoint_matches_claim(&stored.checkpoint, kind, self.claim_id)
        else {
            return Err(self.mark_lost());
        };
        if lease_expires_at_ms > 0 && self.clock.now_ms() >= lease_expires_at_ms {
            return Err(self.mark_lost());
        }
        Ok(())
    }

    /// Synchronously verifies that this claimant still owns the fenced checkpoint(s) with an
    /// unexpired lease. On any loss (different claimant, missing/retired row, or expired
    /// lease), flips `ownership_lost`, cancels the linked `CancelToken`, and returns
    /// `Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))`.
    fn verify_still_owner(&self) -> Result<(), TurnError> {
        if self.is_lost() {
            self.cancel.cancel();
            return Err(self.lost_error());
        }
        self.check_one(self.checkpoint_id, self.stage_kind)?;
        if let Some(secondary_id) = self.secondary_checkpoint_id {
            let secondary_kind = self.secondary_stage_kind.unwrap_or(self.stage_kind);
            self.check_one(secondary_id, secondary_kind)?;
        }
        Ok(())
    }
}

struct HeartbeatConfig<'a> {
    approvals: &'a dyn ApprovalStore,
    clock: &'a dyn Clock,
    checkpoint: &'a ApprovalCheckpoint,
    initial_generation: u64,
    claim_id: &'a str,
    stage_kind: FencedStageKind,
    lease_ms: u64,
    caller_cancel: &'a CancelToken,
}

/// Runs `body` while a scoped background heartbeat periodically renews `checkpoint`'s lease.
/// Any detected ownership loss (different claimant, missing/retired checkpoint, or failing to
/// renew past lease expiry) immediately sets `ownership_lost` and cancels the linked child
/// `CancelToken` passed to `body` through [`OwnershipFence`].
fn with_checkpoint_heartbeat<T>(
    hcfg: HeartbeatConfig<'_>,
    body: impl FnOnce(&OwnershipFence<'_>) -> Result<T, TurnError>,
) -> (Result<T, TurnError>, u64, bool) {
    let lease_ms = hcfg.lease_ms.max(100);
    let renew_interval = Duration::from_millis((lease_ms / 3).clamp(50, 30_000));
    let retry_base = Duration::from_millis(
        (u64::try_from(renew_interval.as_millis()).unwrap_or(u64::MAX) / 2).clamp(20, 250),
    );
    let retry_cap = Duration::from_secs(1).min(renew_interval.max(retry_base));
    let ownership_lost = AtomicBool::new(false);
    let fence_cancel = hcfg.caller_cancel.child();
    let gen_state = Mutex::new((hcfg.initial_generation, false));
    let stop_cv = (Mutex::new(false), Condvar::new());
    let initial_lease = checkpoint_lease_expires_at_ms(hcfg.checkpoint, hcfg.stage_kind);
    let fence = OwnershipFence {
        store: hcfg.approvals,
        clock: hcfg.clock,
        checkpoint_id: &hcfg.checkpoint.id,
        secondary_checkpoint_id: None,
        conflict_id: &hcfg.checkpoint.id,
        claim_id: hcfg.claim_id,
        stage_kind: hcfg.stage_kind,
        secondary_stage_kind: None,
        ownership_lost: &ownership_lost,
        cancel: &fence_cancel,
    };
    let body_res = std::thread::scope(|scope| {
        let _stop_guard = HeartbeatStop(&stop_cv);
        let approvals_ref = hcfg.approvals;
        let clock_ref = hcfg.clock;
        let cp_ref = hcfg.checkpoint;
        let claim_ref = hcfg.claim_id;
        let stage_kind = hcfg.stage_kind;
        let gen_ref = &gen_state;
        let stop_ref = &stop_cv;
        let lost_ref = &ownership_lost;
        let cancel_ref = &fence_cancel;
        scope.spawn(move || {
            let (lock, cv) = stop_ref;
            let mut next_wait = renew_interval;
            let mut backoff = retry_base;
            let mut last_lease_expires_at_ms = initial_lease;
            let mark_lost = || {
                lost_ref.store(true, Ordering::Release);
                cancel_ref.cancel();
            };
            loop {
                let stopped = {
                    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    let (guard, _) = cv
                        .wait_timeout_while(guard, next_wait, |s| !*s)
                        .unwrap_or_else(PoisonError::into_inner);
                    *guard
                };
                if stopped || lost_ref.load(Ordering::Acquire) {
                    break;
                }
                if cancel_ref.is_abandoned() {
                    mark_lost();
                    break;
                }
                let mut state = gen_ref.lock().unwrap_or_else(PoisonError::into_inner);
                if *lock.lock().unwrap_or_else(PoisonError::into_inner) {
                    break;
                }
                let (current_gen, gen_uncertain) = &mut *state;
                if *gen_uncertain {
                    match approvals_ref.get_with_generation(&cp_ref.id) {
                        Ok(Some(stored)) => {
                            let Some(stored_lease) =
                                checkpoint_matches_claim(&stored.checkpoint, stage_kind, claim_ref)
                            else {
                                mark_lost();
                                break;
                            };
                            *current_gen = stored.generation;
                            *gen_uncertain = false;
                            last_lease_expires_at_ms = stored_lease;
                        }
                        Ok(None) => {
                            mark_lost();
                            break;
                        }
                        Err(_) => {
                            if last_lease_expires_at_ms > 0
                                && clock_ref.now_ms() >= last_lease_expires_at_ms
                            {
                                mark_lost();
                                break;
                            }
                            next_wait = backoff;
                            backoff = backoff.saturating_mul(2).min(retry_cap);
                            continue;
                        }
                    }
                }
                let renewed_expires = clock_ref.now_ms().saturating_add(lease_ms);
                let Some(renewed_cp) =
                    with_checkpoint_renewed_lease(cp_ref, stage_kind, renewed_expires)
                else {
                    mark_lost();
                    break;
                };
                match approvals_ref.compare_and_swap(*current_gen, &renewed_cp) {
                    Ok(true) => {
                        *current_gen = current_gen.saturating_add(1);
                        last_lease_expires_at_ms = renewed_expires;
                        next_wait = renew_interval;
                        backoff = retry_base;
                    }
                    Ok(false) => match approvals_ref.get_with_generation(&cp_ref.id) {
                        Ok(Some(stored)) => {
                            let Some(stored_lease) =
                                checkpoint_matches_claim(&stored.checkpoint, stage_kind, claim_ref)
                            else {
                                mark_lost();
                                break;
                            };
                            *current_gen = stored.generation;
                            *gen_uncertain = false;
                            last_lease_expires_at_ms = stored_lease;
                            if last_lease_expires_at_ms > 0
                                && clock_ref.now_ms() >= last_lease_expires_at_ms
                            {
                                let retry_expires = clock_ref.now_ms().saturating_add(lease_ms);
                                let retry_ok = with_checkpoint_renewed_lease(
                                    cp_ref,
                                    stage_kind,
                                    retry_expires,
                                )
                                .is_some_and(|updated| {
                                    matches!(
                                        approvals_ref.compare_and_swap(*current_gen, &updated),
                                        Ok(true)
                                    )
                                });
                                if retry_ok {
                                    *current_gen = current_gen.saturating_add(1);
                                    last_lease_expires_at_ms = retry_expires;
                                    next_wait = renew_interval;
                                    backoff = retry_base;
                                } else {
                                    mark_lost();
                                    break;
                                }
                            } else {
                                next_wait = backoff;
                                backoff = backoff.saturating_mul(2).min(retry_cap);
                            }
                        }
                        Ok(None) => {
                            mark_lost();
                            break;
                        }
                        Err(_) => {
                            if last_lease_expires_at_ms > 0
                                && clock_ref.now_ms() >= last_lease_expires_at_ms
                            {
                                mark_lost();
                                break;
                            }
                            *gen_uncertain = true;
                            next_wait = backoff;
                            backoff = backoff.saturating_mul(2).min(retry_cap);
                        }
                    },
                    Err(_) => {
                        if last_lease_expires_at_ms > 0
                            && clock_ref.now_ms() >= last_lease_expires_at_ms
                        {
                            mark_lost();
                            break;
                        }
                        *gen_uncertain = true;
                        next_wait = backoff;
                        backoff = backoff.saturating_mul(2).min(retry_cap);
                    }
                }
            }
        });
        body(&fence)
    });
    let (mut final_gen, gen_uncertain) = *gen_state.lock().unwrap_or_else(PoisonError::into_inner);
    if !ownership_lost.load(Ordering::Acquire) && gen_uncertain {
        match hcfg.approvals.get_with_generation(&hcfg.checkpoint.id) {
            Ok(Some(stored)) => {
                if checkpoint_matches_claim(&stored.checkpoint, hcfg.stage_kind, hcfg.claim_id)
                    .is_some()
                {
                    final_gen = stored.generation;
                } else {
                    ownership_lost.store(true, Ordering::Release);
                }
            }
            Ok(None) => {
                ownership_lost.store(true, Ordering::Release);
            }
            Err(_) => {}
        }
    }
    let lost = ownership_lost.load(Ordering::Acquire);
    // Preserve an observed refusal without granting the stale owner permission
    // to commit. Ordinary cancellation still takes the contention path.
    if lost && !matches!(body_res, Err(TurnError::Model(ModelError::Refused(_)))) {
        (
            Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                hcfg.checkpoint.id.clone(),
            ))),
            final_gen,
            true,
        )
    } else {
        (body_res, final_gen, lost)
    }
}

struct DualHeartbeatConfig<'a> {
    approvals: &'a dyn ApprovalStore,
    clock: &'a dyn Clock,
    primary: &'a ApprovalCheckpoint,
    initial_primary_gen: u64,
    primary_stage_kind: FencedStageKind,
    secondary: &'a ApprovalCheckpoint,
    initial_secondary_gen: u64,
    secondary_stage_kind: FencedStageKind,
    conflict_id: &'a str,
    claim_id: &'a str,
    lease_ms: u64,
    caller_cancel: &'a CancelToken,
}

/// Runs `body` while a scoped background heartbeat atomically renews BOTH `primary` and
/// `secondary`'s leases together via `compare_and_swap_many`, wiring any detected ownership
/// loss into [`OwnershipFence`].
fn with_dual_checkpoint_heartbeat<T>(
    hcfg: DualHeartbeatConfig<'_>,
    body: impl FnOnce(&OwnershipFence<'_>) -> Result<T, TurnError>,
) -> (Result<T, TurnError>, u64, u64, bool) {
    let lease_ms = hcfg.lease_ms.max(100);
    let renew_interval = Duration::from_millis((lease_ms / 3).clamp(50, 30_000));
    let retry_base = Duration::from_millis(
        (u64::try_from(renew_interval.as_millis()).unwrap_or(u64::MAX) / 2).clamp(20, 250),
    );
    let retry_cap = Duration::from_secs(1).min(renew_interval.max(retry_base));
    let ownership_lost = AtomicBool::new(false);
    let fence_cancel = hcfg.caller_cancel.child();
    let gen_state = Mutex::new((hcfg.initial_primary_gen, hcfg.initial_secondary_gen, false));
    let stop_cv = (Mutex::new(false), Condvar::new());
    let initial_lease = checkpoint_lease_expires_at_ms(hcfg.primary, hcfg.primary_stage_kind).min(
        checkpoint_lease_expires_at_ms(hcfg.secondary, hcfg.secondary_stage_kind),
    );
    let fence = OwnershipFence {
        store: hcfg.approvals,
        clock: hcfg.clock,
        checkpoint_id: &hcfg.primary.id,
        secondary_checkpoint_id: Some(&hcfg.secondary.id),
        conflict_id: hcfg.conflict_id,
        claim_id: hcfg.claim_id,
        stage_kind: hcfg.primary_stage_kind,
        secondary_stage_kind: Some(hcfg.secondary_stage_kind),
        ownership_lost: &ownership_lost,
        cancel: &fence_cancel,
    };
    let body_res = std::thread::scope(|scope| {
        let _stop_guard = HeartbeatStop(&stop_cv);
        let approvals_ref = hcfg.approvals;
        let clock_ref = hcfg.clock;
        let primary_ref = hcfg.primary;
        let primary_kind = hcfg.primary_stage_kind;
        let secondary_ref = hcfg.secondary;
        let secondary_kind = hcfg.secondary_stage_kind;
        let claim_ref = hcfg.claim_id;
        let gen_ref = &gen_state;
        let stop_ref = &stop_cv;
        let lost_ref = &ownership_lost;
        let cancel_ref = &fence_cancel;
        scope.spawn(move || {
            let (lock, cv) = stop_ref;
            let mut next_wait = renew_interval;
            let mut backoff = retry_base;
            let mut last_lease_expires_at_ms = initial_lease;
            let mark_lost = || {
                lost_ref.store(true, Ordering::Release);
                cancel_ref.cancel();
            };
            let refresh_both = || -> Result<Option<(u64, u64, u64)>, ApprovalError> {
                let Some(p) = approvals_ref.get_with_generation(&primary_ref.id)? else {
                    return Ok(None);
                };
                let Some(s) = approvals_ref.get_with_generation(&secondary_ref.id)? else {
                    return Ok(None);
                };
                let Some(p_lease) =
                    checkpoint_matches_claim(&p.checkpoint, primary_kind, claim_ref)
                else {
                    return Ok(None);
                };
                let Some(s_lease) =
                    checkpoint_matches_claim(&s.checkpoint, secondary_kind, claim_ref)
                else {
                    return Ok(None);
                };
                Ok(Some((p.generation, s.generation, p_lease.min(s_lease))))
            };
            loop {
                let stopped = {
                    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    let (guard, _) = cv
                        .wait_timeout_while(guard, next_wait, |s| !*s)
                        .unwrap_or_else(PoisonError::into_inner);
                    *guard
                };
                if stopped || lost_ref.load(Ordering::Acquire) {
                    break;
                }
                if cancel_ref.is_abandoned() {
                    mark_lost();
                    break;
                }
                let mut state = gen_ref.lock().unwrap_or_else(PoisonError::into_inner);
                if *lock.lock().unwrap_or_else(PoisonError::into_inner) {
                    break;
                }
                let (cur_primary_gen, cur_secondary_gen, gen_uncertain) = &mut *state;
                if *gen_uncertain {
                    match refresh_both() {
                        Ok(Some((pg, sg, min_lease))) => {
                            *cur_primary_gen = pg;
                            *cur_secondary_gen = sg;
                            *gen_uncertain = false;
                            last_lease_expires_at_ms = min_lease;
                        }
                        Ok(None) => {
                            mark_lost();
                            break;
                        }
                        Err(_) => {
                            if last_lease_expires_at_ms > 0
                                && clock_ref.now_ms() >= last_lease_expires_at_ms
                            {
                                mark_lost();
                                break;
                            }
                            next_wait = backoff;
                            backoff = backoff.saturating_mul(2).min(retry_cap);
                            continue;
                        }
                    }
                }
                let renewed_expires = clock_ref.now_ms().saturating_add(lease_ms);
                let (Some(next_primary), Some(next_secondary)) = (
                    with_checkpoint_renewed_lease(primary_ref, primary_kind, renewed_expires),
                    with_checkpoint_renewed_lease(secondary_ref, secondary_kind, renewed_expires),
                ) else {
                    mark_lost();
                    break;
                };
                match approvals_ref.compare_and_swap_many(&[
                    (*cur_primary_gen, &next_primary),
                    (*cur_secondary_gen, &next_secondary),
                ]) {
                    Ok(true) => {
                        *cur_primary_gen = cur_primary_gen.saturating_add(1);
                        *cur_secondary_gen = cur_secondary_gen.saturating_add(1);
                        last_lease_expires_at_ms = renewed_expires;
                        next_wait = renew_interval;
                        backoff = retry_base;
                    }
                    Ok(false) => match refresh_both() {
                        Ok(Some((pg, sg, min_lease))) => {
                            *cur_primary_gen = pg;
                            *cur_secondary_gen = sg;
                            *gen_uncertain = false;
                            last_lease_expires_at_ms = min_lease;
                            if last_lease_expires_at_ms > 0
                                && clock_ref.now_ms() >= last_lease_expires_at_ms
                            {
                                mark_lost();
                                break;
                            }
                            next_wait = backoff;
                            backoff = backoff.saturating_mul(2).min(retry_cap);
                        }
                        Ok(None) => {
                            mark_lost();
                            break;
                        }
                        Err(_) => {
                            if last_lease_expires_at_ms > 0
                                && clock_ref.now_ms() >= last_lease_expires_at_ms
                            {
                                mark_lost();
                                break;
                            }
                            *gen_uncertain = true;
                            next_wait = backoff;
                            backoff = backoff.saturating_mul(2).min(retry_cap);
                        }
                    },
                    Err(_) => {
                        if last_lease_expires_at_ms > 0
                            && clock_ref.now_ms() >= last_lease_expires_at_ms
                        {
                            mark_lost();
                            break;
                        }
                        *gen_uncertain = true;
                        next_wait = backoff;
                        backoff = backoff.saturating_mul(2).min(retry_cap);
                    }
                }
            }
        });
        body(&fence)
    });
    let (mut final_primary_gen, mut final_secondary_gen, gen_uncertain) =
        *gen_state.lock().unwrap_or_else(PoisonError::into_inner);
    if !ownership_lost.load(Ordering::Acquire) && gen_uncertain {
        match (
            hcfg.approvals.get_with_generation(&hcfg.primary.id),
            hcfg.approvals.get_with_generation(&hcfg.secondary.id),
        ) {
            (Ok(Some(p)), Ok(Some(s)))
                if checkpoint_matches_claim(
                    &p.checkpoint,
                    hcfg.primary_stage_kind,
                    hcfg.claim_id,
                )
                .is_some()
                    && checkpoint_matches_claim(
                        &s.checkpoint,
                        hcfg.secondary_stage_kind,
                        hcfg.claim_id,
                    )
                    .is_some() =>
            {
                final_primary_gen = p.generation;
                final_secondary_gen = s.generation;
            }
            (Ok(_), Ok(_)) => {
                ownership_lost.store(true, Ordering::Release);
            }
            _ => {}
        }
    }
    let lost = ownership_lost.load(Ordering::Acquire);
    if lost {
        (
            Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                hcfg.conflict_id.to_string(),
            ))),
            final_primary_gen,
            final_secondary_gen,
            true,
        )
    } else {
        (body_res, final_primary_gen, final_secondary_gen, false)
    }
}

struct InitialExecutedCommit {
    needs_restore: bool,
    ensure_assistant_id: bool,
    results: Vec<ContentBlock>,
    interrupted_recovered_approved: Option<bool>,
}

struct FencedTurnIo<'a, 'b, 'c> {
    history: &'a mut Vec<Message>,
    usage: &'a mut Usage,
    observer: &'a mut TurnObserver<'b>,
    commit_history: &'a mut Option<OnHistoryCommit<'c>>,
}

struct FencedDriveOutcome {
    outcome: TurnOutcome,
    suspended_successor_generation: Option<u64>,
}

/// Runs the initial recovered-result `commit_history` (if needed) AND post-tool `drive`
/// inside a single continuous [`ApprovalStage::Executed`] lease heartbeat + [`OwnershipFence`].
///
/// The heartbeat starts STRICTLY BEFORE any initial `commit_history`, and ownership is
/// verified BEFORE initial `commit_history`, AFTER initial `commit_history` (before entering
/// `drive`), and at every model call, tool dispatch, history commit, and checkpoint write
/// inside `drive`.
fn run_fenced_executed_turn(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    checkpoint: &ApprovalCheckpoint,
    reservation: &ExecutedReservation,
    disposition: ApprovalDisposition,
    initial_commit: Option<InitialExecutedCommit>,
    io: FencedTurnIo<'_, '_, '_>,
) -> (Result<FencedDriveOutcome, TurnError>, u64, bool) {
    let FencedTurnIo {
        history,
        usage,
        observer,
        commit_history,
    } = io;
    let hcfg = HeartbeatConfig {
        approvals: deps.approvals,
        clock: deps.clock,
        checkpoint,
        initial_generation: reservation.generation,
        claim_id: &reservation.claim_id,
        stage_kind: FencedStageKind::Executed,
        lease_ms: cfg.execution_lease_ms,
        caller_cancel: deps.cancel,
    };
    with_checkpoint_heartbeat(hcfg, |fence| {
        // A retry can restore the call after its result: overflow may have cut
        // the original call and the opening. Match the saved step by approval.
        let prepared = history
            .iter()
            .rev()
            .filter_map(|m| m.turn_clock.as_ref())
            .find(|clock| clock.approval_id.as_deref() == Some(checkpoint.id.as_str()))
            .cloned();
        if let Some(init) = initial_commit {
            fence.verify_still_owner()?;
            if init.needs_restore {
                if let Some(msg) = checkpoint_assistant_message(checkpoint) {
                    history.push(msg);
                }
            } else if init.ensure_assistant_id
                && let Some(last) = history.last_mut()
                && last.id.is_none()
                && checkpoint.assistant_message_id.is_some()
            {
                last.id = checkpoint.assistant_message_id.clone();
            }
            history.push(Message {
                turn_clock: prepared.clone(),
                ..Message::user(init.results)
            });
            commit_step(history, observer, commit_history, Some(fence))?;
            // Re-verify ownership right AFTER initial `commit_history` returns so a stalled
            // commit that lost its lease to a remote takeover NEVER enters `drive()`.
            fence.verify_still_owner()?;
            if let Some(approved) = init.interrupted_recovered_approved {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_interrupted_recovered", Level::Warn)
                        .attr("approved", approved)
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
            }
        } else {
            fence.verify_still_owner()?;
        }
        let fenced_deps = TurnDeps {
            model: deps.model,
            tools: deps.tools,
            hooks: deps.hooks,
            policy: deps.policy,
            approvals: deps.approvals,
            telemetry: deps.telemetry,
            redactor: deps.redactor,
            clock: deps.clock,
            rng: deps.rng,
            cancel: fence.cancel,
        };
        let turn_start = current_turn_start(history);
        let mut dctx = DriveContext {
            turn_start,
            turn_clock: prepared.or_else(|| checkpoint.turn_clock.clone()),
            prior_tool_effect: true,
            refused_picture_ids: checkpoint.refused_picture_ids.clone(),
            observer,
            commit_history,
            predecessor_id: Some(checkpoint.id.as_str()),
            predecessor_disposition: Some(disposition),
            ownership_fence: Some(fence),
            suspended_successor_generation: None,
        };
        let outcome = drive(&fenced_deps, cfg, history, usage, &mut dctx)?;
        if fence.is_lost() {
            return Err(fence.lost_error());
        }
        Ok(FencedDriveOutcome {
            outcome,
            suspended_successor_generation: dctx.suspended_successor_generation,
        })
    })
}

struct NewSuccessorHandoff<'a> {
    predecessor: &'a ApprovalCheckpoint,
    predecessor_generation: u64,
    predecessor_stage_kind: FencedStageKind,
    successor: Box<ApprovalCheckpoint>,
    successor_generation: Option<u64>,
    claim_id: &'a str,
    disposition: ApprovalDisposition,
}

/// Completes handoff from an owned `Executing` / `Executed` predecessor `A` to a newly minted
/// successor `B` (persisted with `pending_hold: Some(owner_A)` before `put(&B)`):
/// 1. Verifies BOTH `A` and `B.pending_hold` still belong to `claim_id`,
/// 2. Renews BOTH leases under `with_dual_checkpoint_heartbeat` while committing `history`
///    fenced on `[(A.id, claim_id), (B.id, claim_id)]`,
/// 3. Atomically retires `A` (recording `disposition`) AND clears `B.pending_hold = None` in
///    ONE `retire_and_update_atomic` transaction.
fn commit_and_retire_predecessor_for_new_successor(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    handoff: NewSuccessorHandoff<'_>,
    history: &[Message],
    observer: &mut TurnObserver<'_>,
    commit_history: &mut Option<OnHistoryCommit<'_>>,
) -> ResumeReport {
    let NewSuccessorHandoff {
        predecessor,
        predecessor_generation,
        predecessor_stage_kind,
        mut successor,
        successor_generation,
        claim_id,
        disposition,
    } = handoff;
    let stored_pred = match deps.approvals.get_with_generation(&predecessor.id) {
        Ok(Some(stored))
            if stored.generation == predecessor_generation
                && checkpoint_matches_claim(
                    &stored.checkpoint,
                    predecessor_stage_kind,
                    claim_id,
                )
                .is_some() =>
        {
            stored
        }
        Ok(_) => {
            return ResumeReport::failed(
                None,
                false,
                TurnError::Approval(ApprovalError::AlreadyClaimed(predecessor.id.clone())),
            );
        }
        Err(err) => return ResumeReport::failed(Some(disposition), false, err.into()),
    };
    let stored_succ = match deps.approvals.get_with_generation(&successor.id) {
        Ok(Some(stored))
            if successor_generation.is_none_or(|g| stored.generation == g)
                && checkpoint_matches_claim(
                    &stored.checkpoint,
                    FencedStageKind::PendingHold,
                    claim_id,
                )
                .is_some() =>
        {
            stored
        }
        Ok(_) => {
            return ResumeReport::failed(
                None,
                false,
                TurnError::Approval(ApprovalError::AlreadyClaimed(predecessor.id.clone())),
            );
        }
        Err(err) => return ResumeReport::failed(Some(disposition), false, err.into()),
    };
    let hcfg = DualHeartbeatConfig {
        approvals: deps.approvals,
        clock: deps.clock,
        primary: &stored_pred.checkpoint,
        initial_primary_gen: stored_pred.generation,
        primary_stage_kind: predecessor_stage_kind,
        secondary: &stored_succ.checkpoint,
        initial_secondary_gen: stored_succ.generation,
        secondary_stage_kind: FencedStageKind::PendingHold,
        conflict_id: &predecessor.id,
        claim_id,
        lease_ms: cfg.execution_lease_ms,
        caller_cancel: deps.cancel,
    };
    let (commit_res, final_pred_gen, final_succ_gen, lost) =
        with_dual_checkpoint_heartbeat(hcfg, |fence| {
            fence.verify_still_owner()?;
            commit_step(history, observer, commit_history, Some(fence))?;
            fence.verify_still_owner()?;
            Ok(())
        });
    if lost {
        return ResumeReport::failed(
            None,
            false,
            TurnError::Approval(ApprovalError::AlreadyClaimed(predecessor.id.clone())),
        );
    }
    if let Err(err) = commit_res {
        return ResumeReport::failed(error_report_disposition(&err, disposition), false, err);
    }
    let mut unheld_succ = stored_succ.checkpoint;
    unheld_succ.pending_hold = None;
    match deps.approvals.retire_and_update_atomic(
        &[(predecessor.id.as_str(), final_pred_gen, disposition)],
        &[(final_succ_gen, &unheld_succ)],
    ) {
        Ok(true) => {
            successor.pending_hold = None;
            ResumeReport::ok(
                Some(disposition),
                true,
                TurnOutcome::AwaitingApproval(successor),
            )
        }
        Ok(false) => ResumeReport::failed(
            None,
            false,
            TurnError::Approval(ApprovalError::AlreadyClaimed(predecessor.id.clone())),
        ),
        Err(err) => ResumeReport::failed(Some(disposition), false, err.into()),
    }
}

struct ExpiringReservation {
    generation: u64,
    claim_id: String,
    _claim_guard: ActiveClaimGuard,
}

/// Atomically reserves exclusive recoverable [`ApprovalStage::Expiring`] ownership on
/// `checkpoint` before mutating or committing session history.
///
/// - `Pending`: CAS `Pending -> Expiring(this_owner)` and hold an in-process
///   [`ActiveClaimGuard`] until retirement completes.
/// - `Expiring(existing_owner)`: if `existing_owner` is live, immediately fails with
///   [`ApprovalError::AlreadyClaimed`] without touching history; if dead or expired, requires
///   winning an atomic `Expiring(old_gen) -> Expiring(this_owner, new_gen)` takeover CAS
///   before touching history so strictly one recoverer writes history.
fn reserve_expiring_ownership(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    checkpoint: &mut ApprovalCheckpoint,
    generation: u64,
    now_ms: u64,
    pid_alive: PidLiveness<'_>,
) -> Result<ExpiringReservation, TurnError> {
    let (preserved_disposition, preserved_results, existing_role) = match &checkpoint.stage {
        ApprovalStage::Pending => {
            if let Some(ref holder) = checkpoint.pending_hold
                && is_execution_owner_live(
                    holder.owner_pid,
                    &holder.owner_host,
                    &holder.claim_id,
                    holder.lease_expires_at_ms,
                    now_ms,
                    local_host_id(),
                    pid_alive,
                )
            {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                        .attr("approval_id", checkpoint.id.as_str())
                        .attr("owner_pid", holder.owner_pid)
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    checkpoint.id.clone(),
                )));
            }
            (None, Vec::new(), Some(ExpiringRole::Standalone))
        }
        ApprovalStage::Expiring {
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
            preserved_disposition,
            preserved_results,
            expiring_role,
        } => {
            if is_execution_owner_live(
                *owner_pid,
                owner_host,
                claim_id,
                *lease_expires_at_ms,
                now_ms,
                local_host_id(),
                pid_alive,
            ) {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_expiry_in_progress", Level::Warn)
                        .attr("approval_id", checkpoint.id.as_str())
                        .attr("owner_pid", *owner_pid)
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    checkpoint.id.clone(),
                )));
            }
            (
                *preserved_disposition,
                preserved_results.clone(),
                expiring_role.clone().or(Some(ExpiringRole::Standalone)),
            )
        }
        ApprovalStage::Executing { .. } | ApprovalStage::Executed { .. } => {
            return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                checkpoint.id.clone(),
            )));
        }
    };
    let owner_pid = std::process::id();
    let owner_host = local_host_id().to_string();
    let claim_id = next_claim_id(deps.rng);
    let lease_ms = cfg.execution_lease_ms.max(100);
    let lease_expires_at_ms = now_ms.saturating_add(lease_ms);
    let claim_guard = ActiveClaimGuard::enter(claim_id.clone(), deps.cancel);
    let next_stage = ApprovalStage::Expiring {
        owner_pid,
        owner_host,
        claim_id: claim_id.clone(),
        lease_expires_at_ms,
        preserved_disposition,
        preserved_results,
        expiring_role: existing_role,
    };
    let mut updated = checkpoint.clone();
    updated.stage = next_stage.clone();
    updated.pending_hold = None;
    match deps.approvals.compare_and_swap(generation, &updated) {
        Ok(true) => {
            checkpoint.stage = next_stage;
            checkpoint.pending_hold = None;
            Ok(ExpiringReservation {
                generation: generation.saturating_add(1),
                claim_id,
                _claim_guard: claim_guard,
            })
        }
        Ok(false) => Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            checkpoint.id.clone(),
        ))),
        Err(err) => Err(err.into()),
    }
}

fn cas_checkpoint_stage(
    store: &dyn ApprovalStore,
    checkpoint: &ApprovalCheckpoint,
    expected_generation: u64,
    stage: ApprovalStage,
) -> Result<bool, TurnError> {
    let mut updated = checkpoint.clone();
    updated.stage = stage;
    Ok(store.compare_and_swap(expected_generation, &updated)?)
}

fn error_report_disposition(
    err: &TurnError,
    disposition: ApprovalDisposition,
) -> Option<ApprovalDisposition> {
    if matches!(err, TurnError::Approval(ApprovalError::AlreadyClaimed(_))) {
        None
    } else {
        Some(disposition)
    }
}

struct ExecutedReservation {
    generation: u64,
    claim_id: String,
    _claim_guard: ActiveClaimGuard,
}

/// Atomically reserves exclusive recoverable [`ApprovalStage::Executed`] ownership on
/// `checkpoint` before mutating or committing session history or entering post-tool `drive`.
///
/// - `Executing`: CAS `Executing(old_gen) -> Executed(this_owner, new_gen)` and hold an
///   in-process [`ActiveClaimGuard`] until retirement completes.
/// - `Executed(existing_owner)`: if `existing_owner` is live, immediately fails with
///   [`ApprovalError::AlreadyClaimed`] without touching history or invoking `drive`; if dead
///   or expired (or legacy unowned), requires winning an atomic
///   `Executed(old_gen) -> Executed(this_owner, new_gen)` takeover CAS before mutating history
///   or invoking `drive`.
#[allow(clippy::too_many_arguments)]
fn reserve_executed_ownership(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    checkpoint: &mut ApprovalCheckpoint,
    generation: u64,
    approved: bool,
    results: Vec<ContentBlock>,
    interrupted: bool,
    disposition: ApprovalDisposition,
    now_ms: u64,
    pid_alive: PidLiveness<'_>,
) -> Result<ExecutedReservation, TurnError> {
    match &checkpoint.stage {
        ApprovalStage::Executing { .. } => {}
        ApprovalStage::Executed {
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
            ..
        } => {
            if is_execution_owner_live(
                *owner_pid,
                owner_host,
                claim_id,
                *lease_expires_at_ms,
                now_ms,
                local_host_id(),
                pid_alive,
            ) {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                        .attr("approval_id", checkpoint.id.as_str())
                        .attr("owner_pid", *owner_pid)
                        .attr("tool", checkpoint.tool_call.name.as_str()),
                );
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    checkpoint.id.clone(),
                )));
            }
        }
        ApprovalStage::Pending | ApprovalStage::Expiring { .. } => {
            return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                checkpoint.id.clone(),
            )));
        }
    }
    let owner_pid = std::process::id();
    let owner_host = local_host_id().to_string();
    let claim_id = next_claim_id(deps.rng);
    let lease_ms = cfg.execution_lease_ms.max(100);
    let lease_expires_at_ms = now_ms.saturating_add(lease_ms);
    let claim_guard = ActiveClaimGuard::enter(claim_id.clone(), deps.cancel);
    let next_stage = ApprovalStage::executed(
        approved,
        results,
        interrupted,
        Some(disposition),
        owner_pid,
        owner_host,
        claim_id.clone(),
        lease_expires_at_ms,
    );
    match cas_checkpoint_stage(deps.approvals, checkpoint, generation, next_stage.clone()) {
        Ok(true) => {
            checkpoint.stage = next_stage;
            Ok(ExecutedReservation {
                generation: generation.saturating_add(1),
                claim_id,
                _claim_guard: claim_guard,
            })
        }
        Ok(false) => Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            checkpoint.id.clone(),
        ))),
        Err(err) => Err(err),
    }
}

enum Successor {
    None,
    Live(StoredApproval),
    Expired(StoredApproval),
}

fn is_successor_candidate_stage(stage: &ApprovalStage) -> bool {
    matches!(
        stage,
        ApprovalStage::Pending
            | ApprovalStage::Expiring {
                expiring_role: Some(ExpiringRole::Successor { .. }),
                ..
            }
            | ApprovalStage::Expiring {
                expiring_role: None,
                preserved_disposition: None,
                ..
            }
    )
}

enum UntaggedExpiringPeer {
    MatchedPredecessor(Box<StoredApproval>, ApprovalDisposition),
    Ambiguous,
    None,
}

/// Resolves the companion successor for a pre-upgrade untagged `Expiring` predecessor
/// (`expiring_role: None`, `preserved_disposition: Some(_)`) strictly via shared `claim_id`,
/// failing closed (`Ok(None)`) whenever `claim_id` is empty or the companion is missing or
/// ambiguous.
fn find_untagged_expiring_successor_by_claim(
    store: &dyn ApprovalStore,
    session_id: &str,
    pred_id: &str,
    claim_id: &str,
) -> Result<Option<StoredApproval>, TurnError> {
    if claim_id.is_empty() {
        return Ok(None);
    }
    let all = store.list_session(session_id)?;
    let mut companion_id: Option<String> = None;
    for peer in &all {
        if peer.id == pred_id {
            continue;
        }
        let ApprovalStage::Expiring {
            claim_id: peer_claim,
            preserved_disposition,
            expiring_role,
            ..
        } = &peer.stage
        else {
            continue;
        };
        if peer_claim != claim_id {
            continue;
        }
        let is_valid_successor = preserved_disposition.is_none()
            && match expiring_role {
                None => true,
                Some(ExpiringRole::Successor { predecessor_id }) => predecessor_id == pred_id,
                Some(ExpiringRole::Predecessor { .. } | ExpiringRole::Standalone) => false,
            };
        if !is_valid_successor || companion_id.is_some() {
            return Ok(None);
        }
        companion_id = Some(peer.id.clone());
    }
    let Some(succ_id) = companion_id else {
        return Ok(None);
    };
    let Some(stored) = store.get_with_generation(&succ_id)? else {
        return Ok(None);
    };
    if stored.checkpoint.session_id != session_id {
        return Ok(None);
    }
    let still_valid = matches!(
        &stored.checkpoint.stage,
        ApprovalStage::Expiring {
            claim_id: c,
            preserved_disposition: None,
            expiring_role: None,
            ..
        } if c == claim_id
    ) || matches!(
        &stored.checkpoint.stage,
        ApprovalStage::Expiring {
            claim_id: c,
            preserved_disposition: None,
            expiring_role: Some(ExpiringRole::Successor { predecessor_id }),
            ..
        } if c == claim_id && predecessor_id == pred_id
    );
    Ok(still_valid.then_some(stored))
}

/// Resolves the companion predecessor for a pre-upgrade untagged `Expiring` row
/// (`expiring_role: None`, `preserved_disposition: None`) strictly via shared `claim_id` BEFORE
/// any legacy history inference. Returns [`UntaggedExpiringPeer::Ambiguous`] if multiple peers
/// share `claim_id` or if a shared-`claim_id` peer also lacks `preserved_disposition` / explicit
/// predecessor metadata, guaranteeing fail-closed recovery on identical consecutive batches.
fn find_untagged_expiring_predecessor_by_claim(
    store: &dyn ApprovalStore,
    session_id: &str,
    succ_id: &str,
    claim_id: &str,
) -> Result<UntaggedExpiringPeer, TurnError> {
    if claim_id.is_empty() {
        return Ok(UntaggedExpiringPeer::None);
    }
    let all = store.list_session(session_id)?;
    let mut matched_peer: Option<&ApprovalCheckpoint> = None;
    for peer in &all {
        if peer.id == succ_id {
            continue;
        }
        let ApprovalStage::Expiring {
            claim_id: peer_claim,
            ..
        } = &peer.stage
        else {
            continue;
        };
        if peer_claim != claim_id {
            continue;
        }
        if matched_peer.is_some() {
            return Ok(UntaggedExpiringPeer::Ambiguous);
        }
        matched_peer = Some(peer);
    }
    let Some(peer) = matched_peer else {
        return Ok(UntaggedExpiringPeer::None);
    };
    let peer_disp = match &peer.stage {
        ApprovalStage::Expiring {
            preserved_disposition: Some(disp),
            expiring_role: None,
            ..
        } => Some(*disp),
        ApprovalStage::Expiring {
            expiring_role:
                Some(ExpiringRole::Predecessor {
                    successor_id,
                    disposition,
                }),
            ..
        } if successor_id == succ_id => Some(*disposition),
        _ => None,
    };
    if peer_disp.is_none() {
        return Ok(UntaggedExpiringPeer::Ambiguous);
    }
    let Some(stored) = store.get_with_generation(&peer.id)? else {
        return Ok(UntaggedExpiringPeer::Ambiguous);
    };
    if stored.checkpoint.session_id != session_id {
        return Ok(UntaggedExpiringPeer::Ambiguous);
    }
    let refreshed_disp = match &stored.checkpoint.stage {
        ApprovalStage::Expiring {
            claim_id: c,
            preserved_disposition: Some(disp),
            expiring_role: None,
            ..
        } if c == claim_id => Some(*disp),
        ApprovalStage::Expiring {
            claim_id: c,
            expiring_role:
                Some(ExpiringRole::Predecessor {
                    successor_id,
                    disposition,
                }),
            ..
        } if c == claim_id && successor_id == succ_id => Some(*disposition),
        _ => None,
    };
    match refreshed_disp {
        Some(disp) => Ok(UntaggedExpiringPeer::MatchedPredecessor(
            Box::new(stored),
            disp,
        )),
        None => Ok(UntaggedExpiringPeer::Ambiguous),
    }
}

/// Strictly symmetric successor lookup matching [`find_retained_predecessor`]:
/// 1. Matches any checkpoint `B` in `session_id` with explicit `B.predecessor_id == Some(A.id)`.
/// 2. If none carries an explicit link, checks checkpoints `B` with `B.predecessor_id == None`
///    whose causal predecessor (via the shared [`predecessor_causal_rank`] /
///    [`is_legacy_retained_predecessor`] check) is `A`.
/// 3. Re-fetches `B` via `get_with_generation`: if an observed successor `B` disappeared between
///    `list_session` and `get_with_generation` (or has already moved to `Executing`/`Executed`),
///    returns `Err(ApprovalError::AlreadyClaimed)` immediately rather than `Successor::None`.
fn find_successor(
    store: &dyn ApprovalStore,
    session_id: &str,
    predecessor: &ApprovalCheckpoint,
    history: &[Message],
    now_ms: u64,
) -> Result<Successor, TurnError> {
    let all = store.list_session(session_id)?;
    let explicit_match = all.iter().find(|cp| {
        cp.id != predecessor.id && cp.predecessor_id.as_deref() == Some(predecessor.id.as_str())
    });
    let matched = explicit_match.or_else(|| {
        let turn_start = current_turn_start(history);
        all.iter().find(|cp| {
            if cp.id == predecessor.id || cp.predecessor_id.is_some() {
                return false;
            }
            if matches!(
                cp.stage,
                ApprovalStage::Expiring {
                    expiring_role: Some(
                        ExpiringRole::Predecessor { .. } | ExpiringRole::Standalone
                    ),
                    ..
                }
            ) {
                return false;
            }
            if is_successor_candidate_stage(&cp.stage) {
                return is_legacy_retained_predecessor(&all, predecessor, cp, history);
            }
            if !is_legacy_retained_predecessor(&all, predecessor, cp, history) {
                return false;
            }
            let same_batch = predecessor_causal_rank(predecessor, cp, history)
                .is_some_and(|rank| rank.same_batch);
            same_batch
                || originating_assistant_index(history, cp).is_some_and(|idx| idx >= turn_start)
        })
    });
    let Some(cp) = matched else {
        return Ok(Successor::None);
    };
    if !is_successor_candidate_stage(&cp.stage) {
        return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            cp.id.clone(),
        )));
    }
    let Some(stored) = store.get_with_generation(&cp.id)? else {
        return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            cp.id.clone(),
        )));
    };
    if matches!(
        stored.checkpoint.stage,
        ApprovalStage::Expiring {
            expiring_role: Some(ExpiringRole::Predecessor { .. } | ExpiringRole::Standalone),
            ..
        }
    ) {
        return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            stored.checkpoint.id,
        )));
    }
    if stored.checkpoint.stage.is_expiring()
        || (stored.checkpoint.stage.is_pending() && now_ms >= stored.checkpoint.expires_at_ms)
    {
        return Ok(Successor::Expired(stored));
    }
    if stored.checkpoint.stage.is_pending() {
        return Ok(Successor::Live(stored));
    }
    Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
        stored.checkpoint.id,
    )))
}

fn is_retained_predecessor_stage(stage: &ApprovalStage) -> bool {
    matches!(
        stage,
        ApprovalStage::Executing { .. }
            | ApprovalStage::Executed { .. }
            | ApprovalStage::Expiring {
                expiring_role: Some(ExpiringRole::Predecessor { .. }),
                ..
            }
            | ApprovalStage::Expiring {
                expiring_role: None,
                preserved_disposition: Some(_),
                ..
            }
    )
}

fn blocks_have_tool_result(blocks: &[ContentBlock], call_id: &str) -> bool {
    blocks.iter().any(|block| {
        matches!(
            block,
            ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == call_id
        )
    })
}

fn precedes_in_same_assistant_batch(
    assistant_msg: Option<&Message>,
    cand: &ApprovalCheckpoint,
    successor: &ApprovalCheckpoint,
) -> bool {
    if cand.tool_call.id == successor.tool_call.id {
        return false;
    }
    if blocks_have_tool_result(&successor.completed, &cand.tool_call.id) {
        return true;
    }
    if cand.call_index < successor.call_index {
        return true;
    }
    assistant_msg
        .and_then(|m| message_tool_calls(m).ok())
        .is_some_and(|calls| {
            let pos_a = calls.iter().position(|c| c.id == cand.tool_call.id);
            let pos_b = calls.iter().position(|c| c.id == successor.tool_call.id);
            matches!((pos_a, pos_b), (Some(a), Some(b)) if a < b)
        })
}

/// Resolves `cand`'s originating assistant message index anywhere inside the full current user
/// turn (`turn_start..`) causally preceding `successor`, even when one or more intermediate
/// completed tool batches ran between `cand` and `successor`.
fn predecessor_assistant_index_in_current_turn(
    history: &[Message],
    cand: &ApprovalCheckpoint,
    successor: &ApprovalCheckpoint,
) -> Option<usize> {
    if history.is_empty() {
        return None;
    }
    let turn_start = current_turn_start(history);
    let succ_idx = originating_assistant_index(history, successor);
    let valid_pos = |cand_idx: usize| -> bool {
        cand_idx >= turn_start
            && match succ_idx {
                Some(s_idx) => {
                    cand_idx < s_idx
                        || (cand_idx == s_idx
                            && precedes_in_same_assistant_batch(
                                history.get(cand_idx),
                                cand,
                                successor,
                            ))
                }
                None => cand_idx < history.len(),
            }
    };
    let matches_at = |cand_idx: usize| -> bool {
        if !valid_pos(cand_idx) || !assistant_matches_checkpoint(&history[cand_idx], cand) {
            return false;
        }
        if succ_idx == Some(cand_idx)
            && precedes_in_same_assistant_batch(history.get(cand_idx), cand, successor)
        {
            return true;
        }
        let batch = contiguous_result_batch(history, cand_idx);
        batch_has_tool_result(batch, &cand.tool_call.id)
            && !batch_has_expired_tool_result(batch, &cand.tool_call.id)
    };

    if let Some(target_id) = cand.assistant_message_id.as_deref() {
        return (turn_start..history.len())
            .rev()
            .find(|&idx| history[idx].id.as_deref() == Some(target_id) && matches_at(idx));
    }
    if let Some(idx) = cand.assistant_message_index {
        if idx < history.len() && matches_at(idx) {
            return Some(idx);
        }
        let upper = idx.min(history.len() - 1);
        if turn_start <= upper {
            return (turn_start..=upper)
                .rev()
                .find(|&cand_idx| matches_at(cand_idx));
        }
        return None;
    }
    (turn_start..history.len())
        .rev()
        .find(|&cand_idx| matches_at(cand_idx))
}

fn predecessor_has_tool_result_in_current_turn(
    history: &[Message],
    predecessor: &ApprovalCheckpoint,
    successor: &ApprovalCheckpoint,
) -> bool {
    predecessor_assistant_index_in_current_turn(history, predecessor, successor).is_some_and(
        |idx| {
            batch_has_tool_result(
                contiguous_result_batch(history, idx),
                &predecessor.tool_call.id,
            )
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PredecessorRank {
    same_batch: bool,
    history_index: Option<usize>,
    call_index: usize,
    created_at_ms: Option<u64>,
}

/// Determines whether `cand` causally preceded `successor` in the current turn and returns its
/// causal proximity rank (higher is causally nearer to `successor`).
///
/// Causal ordering is derived strictly from current-turn history position, same-batch call
/// order / `successor.completed`, and `created_at_ms` when present on both checkpoints —
/// NEVER from configurable `expires_at_ms`.
fn predecessor_causal_rank(
    cand: &ApprovalCheckpoint,
    successor: &ApprovalCheckpoint,
    history: &[Message],
) -> Option<PredecessorRank> {
    if !is_retained_predecessor_stage(&cand.stage) {
        return None;
    }
    if let (Some(cand_created), Some(succ_created)) = (cand.created_at_ms, successor.created_at_ms)
        && cand_created > succ_created
    {
        return None;
    }
    let hist_idx = predecessor_assistant_index_in_current_turn(history, cand, successor);
    let succ_idx = originating_assistant_index(history, successor);
    if let (Some(c_idx), Some(s_idx)) = (hist_idx, succ_idx)
        && c_idx == s_idx
        && precedes_in_same_assistant_batch(history.get(c_idx), cand, successor)
    {
        return Some(PredecessorRank {
            same_batch: true,
            history_index: Some(c_idx),
            call_index: cand.call_index,
            created_at_ms: cand.created_at_ms,
        });
    }
    let same_batch_allowed = succ_idx
        .and_then(|s_idx| history.get(s_idx))
        .is_none_or(|msg| assistant_matches_checkpoint(msg, cand));
    if same_batch_allowed {
        let same_step_id = successor.assistant_message_id.is_some()
            && cand.assistant_message_id == successor.assistant_message_id;
        let same_step_idx = successor.assistant_message_id.is_none()
            && cand.assistant_message_id.is_none()
            && successor.assistant_message_index.is_some()
            && cand.assistant_message_index == successor.assistant_message_index
            && cand
                .assistant_message
                .as_ref()
                .is_some_and(|a| successor.assistant_message.as_ref().is_some_and(|b| a == b));
        let batch_msg = succ_idx
            .and_then(|idx| history.get(idx))
            .or(successor.assistant_message.as_ref())
            .or(cand.assistant_message.as_ref());
        if (same_step_id || same_step_idx)
            && precedes_in_same_assistant_batch(batch_msg, cand, successor)
        {
            return Some(PredecessorRank {
                same_batch: true,
                history_index: hist_idx,
                call_index: cand.call_index,
                created_at_ms: cand.created_at_ms,
            });
        }
        let step_ids_compatible = match (
            cand.assistant_message_id.as_deref(),
            successor.assistant_message_id.as_deref(),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let step_indices_compatible = match (
            cand.assistant_message_index,
            successor.assistant_message_index,
        ) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let assistant_msgs_compatible = match (
            cand.assistant_message.as_ref(),
            successor.assistant_message.as_ref(),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        if step_ids_compatible
            && step_indices_compatible
            && assistant_msgs_compatible
            && blocks_have_tool_result(&successor.completed, &cand.tool_call.id)
            && precedes_in_same_assistant_batch(batch_msg, cand, successor)
        {
            return Some(PredecessorRank {
                same_batch: true,
                history_index: hist_idx,
                call_index: cand.call_index,
                created_at_ms: cand.created_at_ms,
            });
        }
    }
    hist_idx.map(|idx| PredecessorRank {
        same_batch: false,
        history_index: Some(idx),
        call_index: cand.call_index,
        created_at_ms: cand.created_at_ms,
    })
}

/// Returns legacy candidate predecessor IDs for `successor` (`predecessor_id == None`) within
/// `all`, ordered strictly by causal proximity descending (higher is causally nearer).
fn ranked_legacy_predecessors(
    all: &[ApprovalCheckpoint],
    successor: &ApprovalCheckpoint,
    history: &[Message],
) -> Vec<(PredecessorRank, String)> {
    let mut candidates: Vec<(PredecessorRank, String)> = all
        .iter()
        .filter_map(|cand| {
            if cand.id == successor.id {
                return None;
            }
            let rank = predecessor_causal_rank(cand, successor, history)?;
            Some((rank, cand.id.clone()))
        })
        .collect();
    candidates.sort_by(|a, b| b.cmp(a));
    candidates
}

/// Returns `true` iff legacy unlinked `successor` (`predecessor_id == None`) causally identifies
/// `predecessor` as its highest-ranked retained predecessor among `all`, strictly symmetric with
/// [`find_retained_predecessor`].
fn is_legacy_retained_predecessor(
    all: &[ApprovalCheckpoint],
    predecessor: &ApprovalCheckpoint,
    successor: &ApprovalCheckpoint,
    history: &[Message],
) -> bool {
    if successor.id == predecessor.id || successor.predecessor_id.is_some() {
        return false;
    }
    let Some(pred_rank) = predecessor_causal_rank(predecessor, successor, history) else {
        return false;
    };
    !all.iter().any(|other| {
        other.id != successor.id
            && other.id != predecessor.id
            && predecessor_causal_rank(other, successor, history).is_some_and(|other_rank| {
                (other_rank, other.id.as_str()) > (pred_rank, predecessor.id.as_str())
            })
    })
}

/// Locates any retained predecessor checkpoint A left on disk when successor checkpoint B is
/// targeted directly (for example via delayed CLI or control-API expiry), returning both the
/// checkpoint and its store generation for generation-checked atomic dual retirement. Uses B's
/// explicit `predecessor_id` when present, and falls back to scanning session checkpoints
/// across the full current user turn (`turn_start..`) ordered strictly by causal proximity
/// (never `expires_at_ms`) for legacy pre-upgrade checkpoints.
fn find_retained_predecessor(
    store: &dyn ApprovalStore,
    session_id: &str,
    successor: &ApprovalCheckpoint,
    history: &[Message],
) -> Result<Option<StoredApproval>, TurnError> {
    if let Some(pred_id) = successor.predecessor_id.as_deref().or_else(|| {
        successor
            .pending_hold
            .as_ref()
            .and_then(|h| h.predecessor_id.as_deref())
    }) {
        if pred_id == successor.id {
            return Ok(None);
        }
        return Ok(store.get_with_generation(pred_id)?.filter(|stored| {
            stored.checkpoint.session_id == session_id
                && is_retained_predecessor_stage(&stored.checkpoint.stage)
        }));
    }
    let all = store.list_session(session_id)?;
    let candidates = ranked_legacy_predecessors(&all, successor, history);
    for (_, cand_id) in candidates {
        if let Some(stored) = store.get_with_generation(&cand_id)?
            && stored.checkpoint.session_id == session_id
            && predecessor_causal_rank(&stored.checkpoint, successor, history).is_some()
        {
            return Ok(Some(stored));
        }
    }
    Ok(None)
}

fn resolve_predecessor_disposition(
    successor: &ApprovalCheckpoint,
    predecessor: &ApprovalCheckpoint,
    history: &[Message],
) -> ApprovalDisposition {
    if let ApprovalStage::Expiring {
        expiring_role: Some(ExpiringRole::Predecessor { disposition, .. }),
        ..
    } = &predecessor.stage
    {
        return *disposition;
    }
    if let Some(disp) = successor.predecessor_disposition {
        return disp;
    }
    match &predecessor.stage {
        ApprovalStage::Executed {
            approved,
            results,
            interrupted,
            disposition,
            ..
        } => disposition.unwrap_or_else(|| {
            if !*approved {
                return ApprovalDisposition::Denied;
            }
            if *interrupted {
                return ApprovalDisposition::InterruptedUnknown;
            }
            disposition_from_blocks(*approved, *interrupted, results, &predecessor.tool_call.id)
                .or_else(|| {
                    predecessor_assistant_index_in_current_turn(history, predecessor, successor)
                        .and_then(|idx| {
                            disposition_from_batch(
                                *approved,
                                *interrupted,
                                contiguous_result_batch(history, idx),
                                &predecessor.tool_call.id,
                            )
                        })
                })
                .unwrap_or(ApprovalDisposition::InterruptedUnknown)
        }),
        ApprovalStage::Executing { approved, .. } => {
            derive_successor_predecessor_disposition(*approved, successor, history, predecessor)
        }
        ApprovalStage::Expiring {
            preserved_disposition,
            preserved_results,
            ..
        } => preserved_disposition
            .or_else(|| {
                (!preserved_results.is_empty())
                    .then(|| {
                        disposition_from_blocks(
                            true,
                            false,
                            preserved_results,
                            &predecessor.tool_call.id,
                        )
                    })
                    .flatten()
            })
            .or_else(|| {
                predecessor_assistant_index_in_current_turn(history, predecessor, successor)
                    .and_then(|idx| {
                        disposition_from_batch(
                            true,
                            false,
                            contiguous_result_batch(history, idx),
                            &predecessor.tool_call.id,
                        )
                    })
            })
            .unwrap_or(ApprovalDisposition::Executed),
        ApprovalStage::Pending => ApprovalDisposition::Executed,
    }
}

fn predecessor_stage_results(stage: &ApprovalStage) -> Option<Vec<ContentBlock>> {
    match stage {
        ApprovalStage::Executed { results, .. } => Some(results.clone()),
        ApprovalStage::Expiring {
            preserved_results, ..
        } if !preserved_results.is_empty() => Some(preserved_results.clone()),
        _ => None,
    }
}

fn checkpoint_assistant_message(cp: &ApprovalCheckpoint) -> Option<Message> {
    let mut msg = cp.assistant_message.clone()?;
    if msg.id.is_none() {
        msg.id = cp.assistant_message_id.clone();
    }
    Some(msg)
}

/// Preserves all completed predecessor tool results carried on an expired checkpoint into
/// `history`, restoring its originating assistant tool-call message idempotently if missing
/// and appending only the missing results belonging to THAT originating assistant message's
/// immediate contiguous result batch (never suppressing results because an earlier turn or an
/// earlier assistant step in the same turn emitted identical tool calls).
fn preserve_expired_checkpoint_in_history(
    expired: &ApprovalCheckpoint,
    history: &mut Vec<Message>,
) {
    let turn_start = current_turn_start(history);
    let mut batch_start = history.len();
    while batch_start > turn_start && is_tool_result_message(&history[batch_start - 1]) {
        batch_start -= 1;
    }
    let originating_idx = if let Some(target_id) = expired.assistant_message_id.as_deref() {
        // Compaction-proof & collision-proof durable step ID binding: find the exact
        // originating assistant message anywhere in `history` even if mid-turn prefix
        // compaction shifted its absolute index, while never matching an earlier identical
        // same-turn step carrying a distinct step ID.
        history.iter().rposition(|msg| {
            msg.id.as_deref() == Some(target_id) && assistant_matches_checkpoint(msg, expired)
        })
    } else if let Some(idx) = expired.assistant_message_index {
        // Secondary fallback for legacy index-only checkpoints lacking `assistant_message_id`:
        // verify exact `idx` first, then fall back to a collision-safe tail scan across
        // `turn_start..=min(idx, len - 1)` when mid-turn prefix compaction shifted indices
        // downward.
        legacy_indexed_assistant_index(history, expired, idx)
    } else if batch_start > turn_start
        && assistant_matches_checkpoint(&history[batch_start - 1], expired)
    {
        let candidate_idx = batch_start - 1;
        let batch = contiguous_result_batch(history, candidate_idx);
        let has_later_message = candidate_idx + 1 + batch.len() < history.len();
        let full_results_then_later =
            has_later_message && batch_has_all_tool_results(&history[candidate_idx], batch);
        // Legacy checkpoint without `assistant_message_id` or `assistant_message_index`: an
        // earlier step in the same turn emitted identical tool calls and already produced a
        // non-expired result for this call ID (or already has a full set of results followed
        // by a later message). Never suppress this expired checkpoint's results against that
        // earlier step, regardless of whether `expired.completed` is empty or non-empty.
        let prior_step_collision = full_results_then_later
            || (!batch.is_empty()
                && batch_has_tool_result(batch, &expired.tool_call.id)
                && !batch_has_expired_tool_result(batch, &expired.tool_call.id));
        (!prior_step_collision).then_some(candidate_idx)
    } else {
        None
    };

    let orig_idx = match originating_idx {
        Some(idx) => idx,
        None => {
            if let Some(msg) = checkpoint_assistant_message(expired) {
                history.push(msg);
                history.len() - 1
            } else {
                let tail_batch = &history[batch_start..];
                if batch_has_expired_tool_result(tail_batch, &expired.tool_call.id) {
                    return;
                }
                let mut results = expired.completed.clone();
                results.push(ContentBlock::not_run(
                    &expired.tool_call.id,
                    EXPIRED_TOOL_RESULT,
                ));
                history.push(Message::user(results));
                return;
            }
        }
    };

    let calls = message_tool_calls(&history[orig_idx]).ok().or_else(|| {
        expired
            .assistant_message
            .as_ref()
            .and_then(|m| message_tool_calls(m).ok())
    });
    let mut desired = expired.completed.clone();
    desired.push(ContentBlock::not_run(
        &expired.tool_call.id,
        EXPIRED_TOOL_RESULT,
    ));
    if let Some(calls) = calls {
        skipped(
            &calls,
            expired.call_index.saturating_add(1),
            &mut desired,
            "approval expired before this tool call ran",
        );
    }

    // Scan ONLY the contiguous tool-result entries immediately following `orig_idx`
    // (stopping at any non-tool message).
    let batch_len = contiguous_result_batch(history, orig_idx).len();
    let batch_end = orig_idx + 1 + batch_len;
    let batch = &history[orig_idx + 1..batch_end];
    let missing: Vec<ContentBlock> = desired
        .into_iter()
        .filter(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => {
                !batch_has_tool_result(batch, tool_use_id)
            }
            _ => true,
        })
        .collect();
    if missing.is_empty() {
        return;
    }
    if batch_len > 0 {
        history[batch_end - 1].content.extend(missing);
    } else {
        history.insert(batch_end, Message::user(missing));
    }
}

struct DualRecovery<'a> {
    predecessor: &'a mut ApprovalCheckpoint,
    predecessor_generation: u64,
    predecessor_results: Option<Vec<ContentBlock>>,
    successor: StoredApproval,
    disposition: ApprovalDisposition,
}

struct LiveSuccessorPairRecovery<'a> {
    predecessor: &'a mut ApprovalCheckpoint,
    predecessor_generation: u64,
    predecessor_results: Option<Vec<ContentBlock>>,
    successor: &'a mut ApprovalCheckpoint,
    successor_generation: u64,
    disposition: ApprovalDisposition,
    conflict_id: String,
}

/// Atomically reserves `(A -> owned Executing/Executed, B -> Pending { pending_hold: Some(owner) })`
/// via `compare_and_swap_many`, commits `A`'s results + `B`'s originating assistant message under
/// a dual-checkpoint heartbeat renewing BOTH `A` and `B.pending_hold` + [`OwnershipFence`], and
/// atomically retires `A` AND clears `B.pending_hold = None` in ONE `retire_and_update_atomic`
/// transaction. Returns `Ok(new_successor_generation)` on success.
fn execute_live_successor_pair_recovery(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    recovery: LiveSuccessorPairRecovery<'_>,
    history: &mut Vec<Message>,
    observer: &mut TurnObserver<'_>,
    commit_history: &mut Option<OnHistoryCommit<'_>>,
    pid_alive: PidLiveness<'_>,
) -> Result<u64, TurnError> {
    let LiveSuccessorPairRecovery {
        predecessor,
        predecessor_generation,
        predecessor_results,
        successor,
        successor_generation,
        disposition,
        conflict_id,
    } = recovery;
    let now_ms = deps.clock.now_ms();
    if !successor.stage.is_pending() {
        return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            conflict_id,
        )));
    }
    if let Some(ref holder) = successor.pending_hold
        && is_execution_owner_live(
            holder.owner_pid,
            &holder.owner_host,
            &holder.claim_id,
            holder.lease_expires_at_ms,
            now_ms,
            local_host_id(),
            pid_alive,
        )
    {
        deps.telemetry.emit(
            event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                .attr("approval_id", successor.id.as_str())
                .attr("owner_pid", holder.owner_pid)
                .attr("tool", successor.tool_call.name.as_str()),
        );
        return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            conflict_id,
        )));
    }
    let owner_pid = std::process::id();
    let owner_host = local_host_id().to_string();
    let claim_id = next_claim_id(deps.rng);
    let lease_ms = cfg.execution_lease_ms.max(100);
    let lease_expires_at_ms = now_ms.saturating_add(lease_ms);
    let (next_stage, stage_kind) = match &predecessor.stage {
        ApprovalStage::Executing {
            approved,
            owner_pid: existing_pid,
            owner_host: existing_host,
            claim_id: existing_claim,
            lease_expires_at_ms: existing_exp,
        } => {
            if is_execution_owner_live(
                *existing_pid,
                existing_host,
                existing_claim,
                *existing_exp,
                now_ms,
                local_host_id(),
                pid_alive,
            ) {
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    conflict_id,
                )));
            }
            (
                ApprovalStage::executing(
                    *approved,
                    owner_pid,
                    owner_host.clone(),
                    claim_id.clone(),
                    lease_expires_at_ms,
                ),
                FencedStageKind::Executing,
            )
        }
        ApprovalStage::Executed {
            approved,
            results,
            interrupted,
            owner_pid: existing_pid,
            owner_host: existing_host,
            claim_id: existing_claim,
            lease_expires_at_ms: existing_exp,
            ..
        } => {
            if is_execution_owner_live(
                *existing_pid,
                existing_host,
                existing_claim,
                *existing_exp,
                now_ms,
                local_host_id(),
                pid_alive,
            ) {
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    conflict_id,
                )));
            }
            (
                ApprovalStage::executed(
                    *approved,
                    results.clone(),
                    *interrupted,
                    Some(disposition),
                    owner_pid,
                    owner_host.clone(),
                    claim_id.clone(),
                    lease_expires_at_ms,
                ),
                FencedStageKind::Executed,
            )
        }
        ApprovalStage::Pending | ApprovalStage::Expiring { .. } => {
            return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                conflict_id,
            )));
        }
    };
    let hold = ExecutionOwner {
        owner_pid,
        owner_host,
        claim_id: claim_id.clone(),
        lease_expires_at_ms,
        predecessor_id: Some(predecessor.id.clone()),
    };
    // Atomically reserve BOTH predecessor A (owned by `claim_id`) AND live successor B
    // (`Pending` with recoverable `pending_hold: Some(owner)`) in ONE `compare_and_swap_many`
    // transaction so neither a competing approval of B (even reading B's fresh generation!) nor
    // a concurrent expired-successor recovery can mutate or execute B until A atomically retires.
    let claim_guard = ActiveClaimGuard::enter(claim_id.clone(), deps.cancel);
    let mut next_pred = predecessor.clone();
    next_pred.stage = next_stage.clone();
    next_pred.pending_hold = None;
    let mut next_succ = successor.clone();
    next_succ.pending_hold = Some(hold.clone());
    match deps.approvals.compare_and_swap_many(&[
        (predecessor_generation, &next_pred),
        (successor_generation, &next_succ),
    ]) {
        Ok(true) => {
            predecessor.stage = next_stage;
            predecessor.pending_hold = None;
            successor.pending_hold = Some(hold);
        }
        Ok(false) => {
            return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                conflict_id,
            )));
        }
        Err(err) => return Err(err.into()),
    }
    let pred_gen = predecessor_generation.saturating_add(1);
    let succ_gen = successor_generation.saturating_add(1);
    let pred_ref: &ApprovalCheckpoint = &*predecessor;
    let succ_ref: &ApprovalCheckpoint = &*successor;
    let hcfg = DualHeartbeatConfig {
        approvals: deps.approvals,
        clock: deps.clock,
        primary: pred_ref,
        initial_primary_gen: pred_gen,
        primary_stage_kind: stage_kind,
        secondary: succ_ref,
        initial_secondary_gen: succ_gen,
        secondary_stage_kind: FencedStageKind::PendingHold,
        conflict_id: &conflict_id,
        claim_id: &claim_id,
        lease_ms: cfg.execution_lease_ms,
        caller_cancel: deps.cancel,
    };
    let (commit_res, final_pred_gen, final_succ_gen, lost) =
        with_dual_checkpoint_heartbeat(hcfg, |fence| {
            fence.verify_still_owner()?;
            if let Some(results) = predecessor_results
                && !predecessor_has_tool_result_in_current_turn(history, pred_ref, succ_ref)
                && let Ok((_, needs_restore)) = prepare_pending_calls(history, pred_ref)
            {
                if needs_restore && let Some(msg) = checkpoint_assistant_message(pred_ref) {
                    history.push(msg);
                }
                history.push(Message::user(results));
            }
            if let Some(msg) = checkpoint_assistant_message(succ_ref)
                && originating_assistant_index(history, succ_ref).is_none()
                && history.last().is_some_and(|m| m.role == Role::User)
            {
                history.push(msg);
            }
            commit_step(history, observer, commit_history, Some(fence))?;
            fence.verify_still_owner()?;
            Ok(())
        });
    if lost {
        drop(claim_guard);
        return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            conflict_id,
        )));
    }
    if let Err(err) = commit_res {
        drop(claim_guard);
        return Err(err);
    }
    // Atomically retire predecessor A (recording its disposition and deleting A on
    // `final_pred_gen`) AND clear live successor B's `pending_hold = None` (on `final_succ_gen`)
    // in ONE single all-or-nothing transaction.
    let mut unheld_succ = successor.clone();
    unheld_succ.pending_hold = None;
    let retired = deps.approvals.retire_and_update_atomic(
        &[(predecessor.id.as_str(), final_pred_gen, disposition)],
        &[(final_succ_gen, &unheld_succ)],
    );
    drop(claim_guard);
    match retired {
        Ok(true) => {
            successor.pending_hold = None;
            Ok(final_succ_gen.saturating_add(1))
        }
        Ok(false) => Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            conflict_id,
        ))),
        Err(err) => Err(err.into()),
    }
}

fn finish_dual_checkpoint_recovery(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    recovery: DualRecovery<'_>,
    history: &mut Vec<Message>,
    observer: &mut TurnObserver<'_>,
    commit_history: &mut Option<OnHistoryCommit<'_>>,
    pid_alive: PidLiveness<'_>,
) -> ResumeReport {
    let DualRecovery {
        predecessor,
        predecessor_generation,
        predecessor_results,
        successor,
        disposition,
    } = recovery;
    let mut succ_cp = successor.checkpoint;
    let succ_gen = successor.generation;
    let conflict_id = predecessor.id.clone();
    if let Err(err) = execute_live_successor_pair_recovery(
        deps,
        cfg,
        LiveSuccessorPairRecovery {
            predecessor,
            predecessor_generation,
            predecessor_results,
            successor: &mut succ_cp,
            successor_generation: succ_gen,
            disposition,
            conflict_id,
        },
        history,
        observer,
        commit_history,
        pid_alive,
    ) {
        return ResumeReport::failed(error_report_disposition(&err, disposition), false, err);
    }
    deps.telemetry.emit(
        event(deps, cfg, "approval_dual_checkpoint_recovered", Level::Info)
            .attr("predecessor_id", predecessor.id.as_str())
            .attr("successor_id", succ_cp.id.as_str()),
    );
    ResumeReport::ok(
        Some(disposition),
        true,
        TurnOutcome::AwaitingApproval(Box::new(succ_cp)),
    )
}

struct DualExpiredRecovery<'a> {
    predecessor: &'a mut ApprovalCheckpoint,
    predecessor_generation: u64,
    predecessor_results: Option<Vec<ContentBlock>>,
    successor: StoredApproval,
    disposition: ApprovalDisposition,
    report_disposition: ApprovalDisposition,
    conflict_id_from_successor: bool,
}

struct DualExpiringReservation {
    succ_generation: u64,
    pred_generation: u64,
    claim_id: String,
    _claim_guard: ActiveClaimGuard,
}

struct DualExpiringTarget<'a> {
    successor: &'a mut ApprovalCheckpoint,
    succ_gen: u64,
    predecessor: &'a mut ApprovalCheckpoint,
    pred_gen: u64,
    pred_disposition: ApprovalDisposition,
    pred_results: Option<&'a [ContentBlock]>,
    conflict_id_from_successor: bool,
}

/// Checks live ownership on BOTH successor `B` and predecessor `A` (zero writes if either has
/// a live owner), then atomically reserves BOTH `(B@gen_B -> B'(Expiring(this_owner)))` AND
/// `(A@gen_A -> A'(Expiring(this_owner, preserved_disposition, preserved_results)))` in ONE
/// `compare_and_swap_many` transaction.
fn reserve_dual_expiring_ownership(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    target: DualExpiringTarget<'_>,
    now_ms: u64,
    pid_alive: PidLiveness<'_>,
) -> Result<DualExpiringReservation, TurnError> {
    let DualExpiringTarget {
        successor,
        succ_gen,
        predecessor,
        pred_gen,
        pred_disposition,
        pred_results,
        conflict_id_from_successor,
    } = target;
    let conflict_id = if conflict_id_from_successor {
        successor.id.as_str()
    } else {
        predecessor.id.as_str()
    };
    match &successor.stage {
        ApprovalStage::Pending => {
            if let Some(ref holder) = successor.pending_hold
                && is_execution_owner_live(
                    holder.owner_pid,
                    &holder.owner_host,
                    &holder.claim_id,
                    holder.lease_expires_at_ms,
                    now_ms,
                    local_host_id(),
                    pid_alive,
                )
            {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                        .attr("approval_id", successor.id.as_str())
                        .attr("owner_pid", holder.owner_pid)
                        .attr("tool", successor.tool_call.name.as_str()),
                );
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    successor.id.clone(),
                )));
            }
        }
        ApprovalStage::Expiring {
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
            preserved_disposition,
            expiring_role,
            ..
        } => {
            if preserved_disposition.is_some()
                || matches!(
                    expiring_role,
                    Some(ExpiringRole::Predecessor { .. } | ExpiringRole::Standalone)
                )
            {
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    conflict_id.to_string(),
                )));
            }
            if is_execution_owner_live(
                *owner_pid,
                owner_host,
                claim_id,
                *lease_expires_at_ms,
                now_ms,
                local_host_id(),
                pid_alive,
            ) {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_expiry_in_progress", Level::Warn)
                        .attr("approval_id", successor.id.as_str())
                        .attr("owner_pid", *owner_pid)
                        .attr("tool", successor.tool_call.name.as_str()),
                );
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    successor.id.clone(),
                )));
            }
        }
        ApprovalStage::Executing { .. } | ApprovalStage::Executed { .. } => {
            return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                successor.id.clone(),
            )));
        }
    }
    match &predecessor.stage {
        ApprovalStage::Executing {
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
            ..
        }
        | ApprovalStage::Executed {
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
            ..
        } => {
            if is_execution_owner_live(
                *owner_pid,
                owner_host,
                claim_id,
                *lease_expires_at_ms,
                now_ms,
                local_host_id(),
                pid_alive,
            ) {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                        .attr("approval_id", successor.id.as_str())
                        .attr("predecessor_id", predecessor.id.as_str())
                        .attr("owner_pid", *owner_pid)
                        .attr("tool", successor.tool_call.name.as_str()),
                );
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    conflict_id.to_string(),
                )));
            }
        }
        ApprovalStage::Expiring {
            owner_pid,
            owner_host,
            claim_id,
            lease_expires_at_ms,
            preserved_disposition,
            expiring_role,
            ..
        } => {
            if matches!(
                expiring_role,
                Some(ExpiringRole::Successor { .. } | ExpiringRole::Standalone)
            ) || (expiring_role.is_none() && preserved_disposition.is_none())
            {
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    conflict_id.to_string(),
                )));
            }
            if is_execution_owner_live(
                *owner_pid,
                owner_host,
                claim_id,
                *lease_expires_at_ms,
                now_ms,
                local_host_id(),
                pid_alive,
            ) {
                deps.telemetry.emit(
                    event(deps, cfg, "approval_execution_in_progress", Level::Warn)
                        .attr("approval_id", successor.id.as_str())
                        .attr("predecessor_id", predecessor.id.as_str())
                        .attr("owner_pid", *owner_pid)
                        .attr("tool", successor.tool_call.name.as_str()),
                );
                return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                    conflict_id.to_string(),
                )));
            }
        }
        ApprovalStage::Pending => {
            return Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
                conflict_id.to_string(),
            )));
        }
    }
    let owner_pid = std::process::id();
    let owner_host = local_host_id().to_string();
    let claim_id = next_claim_id(deps.rng);
    let lease_ms = cfg.execution_lease_ms.max(100);
    let lease_expires_at_ms = now_ms.saturating_add(lease_ms);
    let claim_guard = ActiveClaimGuard::enter(claim_id.clone(), deps.cancel);
    let next_succ_stage = ApprovalStage::expiring_successor(
        owner_pid,
        owner_host.clone(),
        claim_id.clone(),
        lease_expires_at_ms,
        predecessor.id.clone(),
    );
    let next_pred_stage = ApprovalStage::expiring_predecessor_for(
        owner_pid,
        owner_host,
        claim_id.clone(),
        lease_expires_at_ms,
        successor.id.clone(),
        pred_disposition,
        pred_results.map(ToOwned::to_owned).unwrap_or_default(),
    );
    let mut next_succ = successor.clone();
    next_succ.stage = next_succ_stage.clone();
    next_succ.pending_hold = None;
    let mut next_pred = predecessor.clone();
    next_pred.stage = next_pred_stage.clone();
    next_pred.pending_hold = None;
    match deps
        .approvals
        .compare_and_swap_many(&[(succ_gen, &next_succ), (pred_gen, &next_pred)])
    {
        Ok(true) => {
            successor.stage = next_succ_stage;
            successor.pending_hold = None;
            predecessor.stage = next_pred_stage;
            predecessor.pending_hold = None;
            Ok(DualExpiringReservation {
                succ_generation: succ_gen.saturating_add(1),
                pred_generation: pred_gen.saturating_add(1),
                claim_id,
                _claim_guard: claim_guard,
            })
        }
        Ok(false) => Err(TurnError::Approval(ApprovalError::AlreadyClaimed(
            conflict_id.to_string(),
        ))),
        Err(err) => Err(err.into()),
    }
}

fn execute_dual_expired_recovery(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    recovery: DualExpiredRecovery<'_>,
    history: &mut Vec<Message>,
    observer: &mut TurnObserver<'_>,
    commit_history: &mut Option<OnHistoryCommit<'_>>,
    pid_alive: PidLiveness<'_>,
) -> ResumeReport {
    let DualExpiredRecovery {
        predecessor,
        predecessor_generation,
        predecessor_results,
        successor,
        disposition,
        report_disposition,
        conflict_id_from_successor,
    } = recovery;
    let mut succ_cp = successor.checkpoint;
    let succ_gen = successor.generation;
    let conflict_id = if conflict_id_from_successor {
        succ_cp.id.clone()
    } else {
        predecessor.id.clone()
    };
    let expiring = match reserve_dual_expiring_ownership(
        deps,
        cfg,
        DualExpiringTarget {
            successor: &mut succ_cp,
            succ_gen,
            predecessor,
            pred_gen: predecessor_generation,
            pred_disposition: disposition,
            pred_results: predecessor_results.as_deref(),
            conflict_id_from_successor,
        },
        deps.clock.now_ms(),
        pid_alive,
    ) {
        Ok(reserved) => reserved,
        Err(err) => return ResumeReport::failed(None, false, err),
    };
    let pred_ref: &ApprovalCheckpoint = &*predecessor;
    let hcfg = DualHeartbeatConfig {
        approvals: deps.approvals,
        clock: deps.clock,
        primary: &succ_cp,
        initial_primary_gen: expiring.succ_generation,
        primary_stage_kind: FencedStageKind::Expiring,
        secondary: pred_ref,
        initial_secondary_gen: expiring.pred_generation,
        secondary_stage_kind: FencedStageKind::Expiring,
        conflict_id: &conflict_id,
        claim_id: &expiring.claim_id,
        lease_ms: cfg.execution_lease_ms,
        caller_cancel: deps.cancel,
    };
    let (commit_res, final_succ_gen, final_pred_gen, lost) =
        with_dual_checkpoint_heartbeat(hcfg, |fence| {
            fence.verify_still_owner()?;
            if let Some(results) = predecessor_results
                && !predecessor_has_tool_result_in_current_turn(history, pred_ref, &succ_cp)
                && let Ok((_, needs_restore)) = prepare_pending_calls(history, pred_ref)
            {
                if needs_restore && let Some(msg) = checkpoint_assistant_message(pred_ref) {
                    history.push(msg);
                }
                history.push(Message::user(results));
            }
            preserve_expired_checkpoint_in_history(&succ_cp, history);
            // Persist completed predecessor execution evidence FIRST; if history persistence
            // fails, retain BOTH checkpoints so no completed tool output is ever lost.
            commit_step(history, observer, commit_history, Some(fence))?;
            fence.verify_still_owner()?;
            Ok(())
        });
    if lost {
        drop(expiring);
        return ResumeReport::failed(
            None,
            false,
            TurnError::Approval(ApprovalError::AlreadyClaimed(conflict_id)),
        );
    }
    if let Err(err) = commit_res {
        drop(expiring);
        return ResumeReport::failed(
            error_report_disposition(&err, report_disposition),
            false,
            err,
        );
    }
    // Atomically write BOTH dispositions AND delete BOTH checkpoints iff EVERY checkpoint
    // still matches its post-CAS/post-heartbeat generation.
    let retired = deps.approvals.retire_many_with_dispositions(&[
        (
            succ_cp.id.as_str(),
            final_succ_gen,
            ApprovalDisposition::Expired,
        ),
        (predecessor.id.as_str(), final_pred_gen, disposition),
    ]);
    drop(expiring);
    match retired {
        Ok(true) => {}
        Ok(false) => {
            return ResumeReport::failed(
                None,
                false,
                TurnError::Approval(ApprovalError::AlreadyClaimed(conflict_id)),
            );
        }
        Err(err) => return ResumeReport::failed(Some(report_disposition), false, err.into()),
    }
    deps.telemetry.emit(
        event(
            deps,
            cfg,
            "approval_dual_checkpoint_expired_recovered",
            Level::Warn,
        )
        .attr("predecessor_id", predecessor.id.as_str())
        .attr("successor_id", succ_cp.id.as_str()),
    );
    ResumeReport::failed(
        Some(report_disposition),
        true,
        TurnError::Approval(ApprovalError::Expired),
    )
}

fn is_tool_result_message(msg: &Message) -> bool {
    msg.role == Role::User
        && msg
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}

/// Start index of the current user turn in `history` (the last non-tool-result user message,
/// or 0 when none precedes). Scoping checkpoint matching to `history[turn_start..]` prevents
/// earlier completed turns that reused response-local tool-call IDs (`call_1`, `call_2`, ...)
/// from colliding with the active turn.
fn current_turn_start(history: &[Message]) -> usize {
    history
        .iter()
        .rposition(|m| m.role == Role::User && !is_tool_result_message(m))
        .unwrap_or(0)
}

fn assistant_matches_checkpoint(msg: &Message, cp: &ApprovalCheckpoint) -> bool {
    let Ok(calls) = message_tool_calls(msg) else {
        return false;
    };
    if let Some(expected) = cp.assistant_message.as_ref()
        && let Ok(expected_calls) = message_tool_calls(expected)
    {
        return calls == expected_calls;
    }
    calls.get(cp.call_index) == Some(&cp.tool_call)
}

fn batch_has_tool_result(batch: &[Message], call_id: &str) -> bool {
    batch.iter().any(|msg| {
        msg.role == Role::User
            && msg.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == call_id
                )
            })
    })
}

fn batch_has_expired_tool_result(batch: &[Message], call_id: &str) -> bool {
    batch.iter().any(|msg| {
        msg.role == Role::User
            && msg.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error: true,
                        ..
                    } if tool_use_id == call_id && content.starts_with(EXPIRED_TOOL_RESULT_PREFIX)
                )
            })
    })
}

/// Returns the contiguous tool-result slice immediately following `assistant_idx`
/// (stopping at any non-tool-result message).
fn contiguous_result_batch(history: &[Message], assistant_idx: usize) -> &[Message] {
    let start = assistant_idx + 1;
    let mut end = start;
    while end < history.len() && is_tool_result_message(&history[end]) {
        end += 1;
    }
    &history[start..end]
}

fn batch_has_all_tool_results(assistant_msg: &Message, batch: &[Message]) -> bool {
    let Ok(calls) = message_tool_calls(assistant_msg) else {
        return false;
    };
    !calls.is_empty() && calls.iter().all(|c| batch_has_tool_result(batch, &c.id))
}

/// Resolves the originating assistant message index for a legacy pre-upgrade checkpoint
/// carrying `assistant_message_id: None` and `assistant_message_index: Some(idx)`.
///
/// Checks exact `history.get(idx)` first (rejecting entries already followed by a complete
/// batch of tool results and a later message/turn). If `idx` is absent or no longer matches
/// (for example after mid-turn prefix compaction shifted indices downward, or when Step 2
/// crashed before persisting its assistant message), falls back to a collision-safe scan over
/// `turn_start..=min(idx, len - 1)` matching ONLY a uniquely identifiable trailing uncompacted
/// assistant message whose tool calls match `cp` and which does NOT already carry a
/// non-expired tool result for `cp.tool_call.id` — regardless of `ApprovalStage` so an
/// `Executing` or `Expiring` checkpoint can never collide with an earlier completed identical
/// step.
fn legacy_indexed_assistant_index(
    history: &[Message],
    cp: &ApprovalCheckpoint,
    idx: usize,
) -> Option<usize> {
    let unexecuted = cp.stage.is_pending() || cp.stage.is_expiring();
    if let Some(msg) = history.get(idx)
        && assistant_matches_checkpoint(msg, cp)
    {
        let batch = contiguous_result_batch(history, idx);
        let batch_end = idx + 1 + batch.len();
        let full_results_then_later =
            batch_end < history.len() && batch_has_all_tool_results(msg, batch);
        let only_final_reply_follows = batch_end + 1 == history.len()
            && history
                .get(batch_end)
                .is_some_and(|m| is_completed_assistant_reply_for(m, cp));
        let has_non_expired_result = !batch.is_empty()
            && batch_has_tool_result(batch, &cp.tool_call.id)
            && !batch_has_expired_tool_result(batch, &cp.tool_call.id);
        if (!full_results_then_later || (!unexecuted && only_final_reply_follows))
            && !(unexecuted && has_non_expired_result)
        {
            return Some(idx);
        }
    }
    if history.is_empty() {
        return None;
    }
    let turn_start = current_turn_start(history);
    let upper = idx.min(history.len() - 1);
    if turn_start > upper {
        return None;
    }
    let mut matched: Option<usize> = None;
    for cand_idx in turn_start..=upper {
        let msg = &history[cand_idx];
        if !assistant_matches_checkpoint(msg, cp) {
            continue;
        }
        let batch = contiguous_result_batch(history, cand_idx);
        let batch_end = cand_idx + 1 + batch.len();
        let only_final_reply_follows = batch_end + 1 == history.len()
            && history
                .get(batch_end)
                .is_some_and(|m| is_completed_assistant_reply_for(m, cp));
        let is_executed_stage = matches!(cp.stage, ApprovalStage::Executed { .. });
        let is_trailing = if is_executed_stage {
            batch_end == history.len() || only_final_reply_follows
        } else {
            batch_end == history.len()
        };
        if !is_trailing {
            continue;
        }
        // Apply collision protection regardless of ApprovalStage: when exact `idx` did not
        // match (for example `idx >= history.len()` when Step 2 crashed before saving), an
        // earlier un-ID'd step carrying a non-expired tool result for `cp.tool_call.id` must
        // NEVER be matched!
        if !batch.is_empty()
            && batch_has_tool_result(batch, &cp.tool_call.id)
            && !batch_has_expired_tool_result(batch, &cp.tool_call.id)
        {
            continue;
        }
        if matched.is_some() {
            return None;
        }
        matched = Some(cand_idx);
    }
    matched
}

/// Locates `cp`'s originating assistant message index in `history`.
///
/// When `cp.assistant_message_id` is `Some(target_id)`, finds the exact assistant message
/// carrying `id == target_id` anywhere in `history` (surviving mid-turn prefix compaction
/// that shifts absolute indices, while never colliding with an earlier identical same-turn
/// step). Falls back to `cp.assistant_message_index` (with collision-safe compaction fallback)
/// for legacy checkpoints lacking `assistant_message_id`, and finally to current-turn backward
/// scanning when both are `None`.
fn originating_assistant_index(history: &[Message], cp: &ApprovalCheckpoint) -> Option<usize> {
    if let Some(target_id) = cp.assistant_message_id.as_deref() {
        return history.iter().rposition(|msg| {
            msg.id.as_deref() == Some(target_id) && assistant_matches_checkpoint(msg, cp)
        });
    }
    if let Some(idx) = cp.assistant_message_index {
        return legacy_indexed_assistant_index(history, cp, idx);
    }
    let unexecuted = cp.stage.is_pending() || cp.stage.is_expiring();
    let is_executed_stage = matches!(cp.stage, ApprovalStage::Executed { .. });
    let turn_start = current_turn_start(history);
    for idx in (turn_start..history.len()).rev() {
        if !assistant_matches_checkpoint(&history[idx], cp) {
            continue;
        }
        let batch = contiguous_result_batch(history, idx);
        let batch_end = idx + 1 + batch.len();
        if batch_end < history.len() && batch_has_all_tool_results(&history[idx], batch) {
            let only_final_reply_follows = batch_end + 1 == history.len()
                && is_completed_assistant_reply_for(&history[batch_end], cp);
            if unexecuted || !only_final_reply_follows {
                continue;
            }
        }
        if !is_executed_stage
            && !batch.is_empty()
            && batch_has_tool_result(batch, &cp.tool_call.id)
            && !batch_has_expired_tool_result(batch, &cp.tool_call.id)
        {
            continue;
        }
        return Some(idx);
    }
    None
}

/// Returns the contiguous tool-result batch immediately following `cp`'s UNAMBIGUOUSLY matched
/// originating assistant message inside the current turn.
///
/// Used by `ApprovalStage::Executing` crash recovery without a successor checkpoint: never
/// infers `Executed` from an earlier completed un-ID'd batch in `history` (for example Step
/// 1's succeeded batch when Step 2 crashed right after `Pending -> Executing` CAS before
/// persisting its assistant message).
fn unambiguous_completed_result_batch<'a>(
    history: &'a [Message],
    cp: &ApprovalCheckpoint,
) -> Option<&'a [Message]> {
    if let Some(target_id) = cp.assistant_message_id.as_deref() {
        let idx = history.iter().rposition(|msg| {
            msg.id.as_deref() == Some(target_id) && assistant_matches_checkpoint(msg, cp)
        })?;
        let batch = contiguous_result_batch(history, idx);
        return batch_has_tool_result(batch, &cp.tool_call.id).then_some(batch);
    }
    if let Some(idx) = cp.assistant_message_index {
        let msg = history.get(idx)?;
        if !assistant_matches_checkpoint(msg, cp) {
            return None;
        }
        let batch = contiguous_result_batch(history, idx);
        let batch_end = idx + 1 + batch.len();
        let full_results_then_later =
            batch_end < history.len() && batch_has_all_tool_results(msg, batch);
        let only_final_reply_follows = batch_end + 1 == history.len()
            && history
                .get(batch_end)
                .is_some_and(|m| is_completed_assistant_reply_for(m, cp));
        if full_results_then_later && !only_final_reply_follows {
            return None;
        }
        return batch_has_tool_result(batch, &cp.tool_call.id).then_some(batch);
    }
    None
}

/// Returns the contiguous tool-result batch immediately following `cp`'s originating assistant
/// message inside the current turn, if that assistant message is present in `history`.
fn current_turn_result_batch<'a>(
    history: &'a [Message],
    cp: &ApprovalCheckpoint,
) -> Option<&'a [Message]> {
    let idx = originating_assistant_index(history, cp)?;
    Some(contiguous_result_batch(history, idx))
}

fn current_turn_has_tool_result_for(history: &[Message], cp: &ApprovalCheckpoint) -> bool {
    current_turn_result_batch(history, cp)
        .is_some_and(|batch| batch_has_tool_result(batch, &cp.tool_call.id))
}

fn current_turn_has_assistant_for(history: &[Message], cp: &ApprovalCheckpoint) -> bool {
    originating_assistant_index(history, cp).is_some()
}

fn disposition_from_blocks(
    approved: bool,
    interrupted: bool,
    blocks: &[ContentBlock],
    call_id: &str,
) -> Option<ApprovalDisposition> {
    if !approved {
        return Some(ApprovalDisposition::Denied);
    }
    if interrupted {
        return Some(ApprovalDisposition::InterruptedUnknown);
    }
    blocks.iter().find_map(|block| match block {
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } if tool_use_id == call_id => {
            if *is_error && content.starts_with(INTERRUPTED_TOOL_RESULT_PREFIX) {
                Some(ApprovalDisposition::InterruptedUnknown)
            } else if *is_error && content == CANCELLED_TOOL_RESULT {
                Some(ApprovalDisposition::Cancelled)
            } else if *is_error && content.starts_with(HOOK_BLOCKED_TOOL_RESULT_PREFIX) {
                // `PostToolUse` overwrites model-visible output with `blocked by hook: ...`
                // and `is_error = true` after the approved tool already ran; without a stored
                // raw disposition, never misderive `Failed`.
                Some(ApprovalDisposition::InterruptedUnknown)
            } else if *is_error {
                Some(ApprovalDisposition::Failed)
            } else {
                Some(ApprovalDisposition::Executed)
            }
        }
        _ => None,
    })
}

fn disposition_from_batch(
    approved: bool,
    interrupted: bool,
    batch: &[Message],
    call_id: &str,
) -> Option<ApprovalDisposition> {
    batch.iter().find_map(|msg| {
        (msg.role == Role::User)
            .then(|| disposition_from_blocks(approved, interrupted, &msg.content, call_id))
            .flatten()
    })
}

fn derive_disposition_from_results(
    approved: bool,
    interrupted: bool,
    stage_results: &[ContentBlock],
    history: &[Message],
    cp: &ApprovalCheckpoint,
) -> ApprovalDisposition {
    if !approved {
        return ApprovalDisposition::Denied;
    }
    if interrupted {
        return ApprovalDisposition::InterruptedUnknown;
    }
    disposition_from_blocks(approved, interrupted, stage_results, &cp.tool_call.id)
        .or_else(|| {
            current_turn_result_batch(history, cp).and_then(|batch| {
                disposition_from_batch(approved, interrupted, batch, &cp.tool_call.id)
            })
        })
        .unwrap_or(ApprovalDisposition::InterruptedUnknown)
}

fn derive_successor_predecessor_disposition(
    approved: bool,
    successor: &ApprovalCheckpoint,
    history: &[Message],
    predecessor: &ApprovalCheckpoint,
) -> ApprovalDisposition {
    if !approved {
        return ApprovalDisposition::Denied;
    }
    disposition_from_blocks(
        approved,
        false,
        &successor.completed,
        &predecessor.tool_call.id,
    )
    .or_else(|| {
        predecessor_assistant_index_in_current_turn(history, predecessor, successor).and_then(
            |idx| {
                disposition_from_batch(
                    approved,
                    false,
                    contiguous_result_batch(history, idx),
                    &predecessor.tool_call.id,
                )
            },
        )
    })
    .unwrap_or(ApprovalDisposition::Executed)
}

const LEGACY_PROACTIVE_OUTBOUND_PREFIX: &str = "[you sent this via ";

fn is_legacy_proactive_outbound(msg: &Message) -> bool {
    if msg.role != Role::Assistant || msg.has_tool_use() || msg.id.is_some() {
        return false;
    }
    let text = msg.text();
    let Some(rest) = text.strip_prefix(LEGACY_PROACTIVE_OUTBOUND_PREFIX) else {
        return false;
    };
    rest.find(']').is_some_and(|end| end > 0)
}

pub(crate) fn is_proactive_outbound_message(msg: &Message) -> bool {
    msg.role == Role::Assistant
        && !msg.has_tool_use()
        && (msg.proactive_outbound || is_legacy_proactive_outbound(msg))
}

fn is_completed_assistant_reply_for(msg: &Message, checkpoint: &ApprovalCheckpoint) -> bool {
    if msg.role != Role::Assistant || msg.has_tool_use() || is_proactive_outbound_message(msg) {
        return false;
    }
    if let Some(origin_id) = checkpoint.assistant_message_id.as_deref() {
        return msg
            .id
            .as_deref()
            .is_some_and(|id| !id.is_empty() && id != origin_id);
    }
    true
}

fn has_completed_assistant_reply_for(history: &[Message], checkpoint: &ApprovalCheckpoint) -> bool {
    history
        .last()
        .is_some_and(|msg| is_completed_assistant_reply_for(msg, checkpoint))
}

fn completed_assistant_reply_for(
    history: &[Message],
    checkpoint: &ApprovalCheckpoint,
    observer: &mut TurnObserver<'_>,
) -> Option<TurnOutcome> {
    let last = history.last()?;
    if !is_completed_assistant_reply_for(last, checkpoint) {
        return None;
    }
    let text = finished_reply(history)?;
    if !text.is_empty()
        && let Some(cb) = observer.on_delta.as_deref_mut()
    {
        cb(&text);
    }
    Some(TurnOutcome::Completed {
        text,
        steps: 0,
        usage: Usage::default(),
    })
}

/// The calls in `msg`, in the order they run: `rest` ends the turn, so it goes last.
fn message_tool_calls(msg: &Message) -> Result<Vec<ToolCall>, TurnError> {
    if msg.role != Role::Assistant || !msg.has_tool_use() {
        return Err(TurnError::NotResumable(
            "history does not end in tool calls".into(),
        ));
    }
    let calls = msg
        .tool_uses_in_execution_order()
        .into_iter()
        .map(|(id, name, input)| ToolCall {
            id: id.into(),
            name: name.into(),
            input: input.clone(),
        })
        .collect();
    Ok(calls)
}

/// Consume each result once, in execution order, even when callers reuse ids.
fn paired_results<'a>(
    message: &'a Message,
    results: &'a [ContentBlock],
) -> Vec<(&'a str, Option<&'a ContentBlock>)> {
    let mut answers = HashMap::<&str, Vec<_>>::new();
    for block in results.iter().rev() {
        if let ContentBlock::ToolResult { tool_use_id, .. } = block {
            answers.entry(tool_use_id).or_default().push(block);
        }
    }
    message
        .tool_uses_in_execution_order()
        .into_iter()
        .map(|(id, name, _)| (name, answers.get_mut(id).and_then(Vec::pop)))
        .collect()
}

/// A tool installed during a pause may own the old search name. Rebind only
/// recorded searches in the request copy, never the journal or installed calls.
pub fn replay_searches<'a>(
    history: &'a [Message],
    tools: &[ToolDescriptor],
) -> std::borrow::Cow<'a, [Message]> {
    let mut replay = std::borrow::Cow::Borrowed(history);
    let Some(search) = tools.iter().find(|t| t.is_tool_search) else {
        return replay;
    };
    let marked = |block: &ContentBlock| {
        matches!(
            block,
            ContentBlock::ToolResult {
                tool_search: true,
                ..
            }
        )
    };
    for (at, pair) in history.windows(2).enumerate() {
        if pair[0].role != Role::Assistant || !pair[1].content.iter().any(marked) {
            continue;
        }
        let previous = paired_results(&pair[0], &pair[1].content)
            .into_iter()
            .find(|(_, answer)| answer.is_some_and(marked));
        if let Some((old, _)) = previous
            && old != search.name
        {
            for block in &mut replay.to_mut()[at].content {
                if let ContentBlock::ToolUse { name, .. } = block
                    && name == old
                {
                    name.clone_from(&search.name);
                }
            }
        }
    }
    replay
}

fn pending_calls(history: &[Message]) -> Result<Vec<ToolCall>, TurnError> {
    let last = history
        .last()
        .ok_or_else(|| TurnError::NotResumable("empty history".into()))?;
    message_tool_calls(last)
}

/// Validates that `checkpoint`'s tool call is resumable against `history`, returning the tool
/// call list and whether `checkpoint.assistant_message` must be appended to `history` (when a
/// crash interrupted history persistence after the checkpoint was written).
fn prepare_pending_calls(
    history: &[Message],
    checkpoint: &ApprovalCheckpoint,
) -> Result<(Vec<ToolCall>, bool), TurnError> {
    let tail_matches = if let Some(target_id) = checkpoint.assistant_message_id.as_deref() {
        history.last().is_some_and(|last| {
            last.id.as_deref() == Some(target_id)
                || (last.id.is_none() && assistant_matches_checkpoint(last, checkpoint))
        })
    } else if let Some(idx) = checkpoint.assistant_message_index {
        !history.is_empty()
            && legacy_indexed_assistant_index(history, checkpoint, idx) == Some(history.len() - 1)
    } else {
        true
    };
    if tail_matches
        && let Ok(calls) = pending_calls(history)
        && calls.get(checkpoint.call_index).map(|c| &c.id) == Some(&checkpoint.tool_call.id)
    {
        return Ok((calls, false));
    }
    if current_turn_has_tool_result_for(history, checkpoint)
        || current_turn_has_assistant_for(history, checkpoint)
    {
        return Err(TurnError::NotResumable(
            "pending call no longer matches history".into(),
        ));
    }
    let Some(assistant_msg) = checkpoint.assistant_message.as_ref() else {
        return Err(TurnError::NotResumable(
            "pending call no longer matches history".into(),
        ));
    };
    if !history.last().is_some_and(|m| m.role == Role::User) {
        return Err(TurnError::NotResumable(
            "pending call no longer matches history".into(),
        ));
    }
    let calls = message_tool_calls(assistant_msg)?;
    if calls.get(checkpoint.call_index).map(|c| &c.id) != Some(&checkpoint.tool_call.id) {
        return Err(TurnError::NotResumable(
            "checkpoint assistant message does not match pending call".into(),
        ));
    }
    Ok((calls, true))
}

fn append_uncached_system_note(system: &mut Vec<SystemBlock>, note: String) {
    if note.is_empty() {
        return;
    }
    if let Some(last) = system.last_mut()
        && last.cache_control.is_none()
    {
        if !last.text.is_empty() {
            last.text.push('\n');
        }
        last.text.push_str(&note);
        return;
    }
    system.push(SystemBlock::plain(note));
}

/// When the turn must be over, later by as long as it was paused.
fn deadline_ms(cfg: &TurnConfig, cancel: &CancelToken) -> Option<u64> {
    let paused = u64::try_from(cancel.paused_for().as_millis()).unwrap_or(u64::MAX);
    cfg.deadline_ms.map(|d| d.saturating_add(paused))
}

fn format_bound_orientation(
    cfg: &TurnConfig,
    step: u32,
    usage: &Usage,
    now_ms: u64,
    deadline_ms: Option<u64>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(budget) = cfg.step_budget {
        let left = budget.saturating_sub(step);
        parts.push(format!("step {step}/{budget} ({left} remaining)"));
    }
    if let Some(deadline) = deadline_ms {
        let secs = deadline.saturating_sub(now_ms).div_ceil(1000);
        parts.push(format!("{secs}s left"));
    }
    if let Some(budget) = cfg.token_budget {
        let used = usage.input_tokens + usage.output_tokens;
        parts.push(format!("{used}/{budget} tokens used"));
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "Run bounds: {}. Pace work and return a concise result before limits expire.",
        parts.join(", ")
    ))
}

/// Adds `blocks` to the user message `history` ends in, or to a new one.
fn push_user_blocks(history: &mut Vec<Message>, blocks: Vec<ContentBlock>) {
    if blocks.is_empty() {
        return;
    }
    match history.last_mut() {
        Some(last) if last.role == Role::User => last.content.extend(blocks),
        _ => history.push(Message::user(blocks)),
    }
}

/// Whether the whole of a step is there and something would come of it: words for somebody, or a
/// call other than `rest`.
fn says_or_does(step: &ModelResponse) -> bool {
    let calls = |b: &ContentBlock| matches!(b, ContentBlock::ToolUse { .. }) && !is_rest(b);
    !matches!(step.stop, StopReason::MaxTokens | StopReason::WroteCall)
        && (step.blocks.iter().any(calls) || !crate::is_silent_reply(&step.text()))
}

/// Whether the whole of a step is there and it chose to say no more.
fn rests(step: &ModelResponse) -> bool {
    let text = step.text();
    matches!(step.stop, StopReason::EndTurn | StopReason::ToolUse)
        && (step.blocks.iter().any(is_rest)
            || !text.trim().is_empty() && crate::is_silent_reply(&text))
}

/// Show live guidance to the news callback, but keep it queued until the step
/// succeeds. Roll back the preview if news or a fenced history commit fails.
/// Says whether there was any.
fn deliver_steering(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    dctx: &mut DriveContext<'_, '_, '_>,
    wait: &mut Option<Wait>,
    kept_back: bool,
    tool_result: bool,
) -> Result<bool, TurnError> {
    let (count, read_before, blocks) = deps.cancel.preview_guidance();
    if kept_back && deps.cancel.person_before_news(count) {
        disown_cut_reply(history);
    }
    let mut waits = *wait;
    if let Some(waits) = &mut waits {
        let now_ms = deps.clock.now_ms();
        let said = deps.cancel.said(count);
        if deps.cancel.is_unasked() && !said.is_empty() {
            // Until now it held when the news came, which nobody waited on.
            waits.since_ms = u64::MAX;
        }
        for sent_ms in said {
            // A sense that doesn't say when, or whose clock is ahead, means now.
            waits.read(if sent_ms == 0 {
                now_ms
            } else {
                sent_ms.min(now_ms)
            });
        }
    }
    let before = history.len();
    let tail = history.last().map_or(0, |m| m.content.len());
    let waited = history.last().and_then(|m| m.wait);
    let prior_clock = history.last().and_then(|m| m.turn_clock.clone());
    let mut step = NewsStep {
        guided: !blocks.is_empty(),
        tool_result,
        clock: dctx.turn_clock.clone(),
    };
    push_user_blocks(history, blocks);
    let (mut prior_ids, mut any) = (None, false);
    let result = (|| {
        let news = match dctx.observer.news.as_deref_mut() {
            Some(news) => news(history, &mut step).map_err(TurnError::HistoryPersist)?,
            None => Vec::new(),
        };
        if count == 0 && news.is_empty() {
            return Ok(());
        }
        push_user_blocks(history, news.into_iter().map(ContentBlock::text).collect());
        if let Some(opening) = history.get_mut(dctx.turn_start) {
            prior_ids = Some(std::mem::replace(
                &mut opening.read_notes,
                deps.cancel.step_note_ids(count),
            ));
        }
        if let Some(last) = history.last_mut() {
            last.wait = waits;
            if step.clock != dctx.turn_clock {
                last.turn_clock = step.clock.clone();
            }
        }
        persist_step(history, dctx.commit_history, dctx.ownership_fence)?;
        dctx.turn_clock = step.clock;
        // The host records which messages this checkpoint contains by counting
        // what remains in the mailbox. Later arrivals must still be there.
        deps.cancel.finish_guidance(count, read_before, true);
        dctx.observer.step_complete(history);
        any = true;
        Ok(())
    })();
    if let Err(error) = result {
        deps.cancel.finish_guidance(count, read_before, false);
        if let Some(ids) = prior_ids {
            history[dctx.turn_start].read_notes = ids;
        }
        history.truncate(before);
        if let Some(last) = history.last_mut() {
            last.content.truncate(tail);
            last.wait = waited;
            last.turn_clock = prior_clock;
        }
        return Err(error);
    }
    *wait = waits;
    if count > 0 {
        deps.telemetry
            .emit(event(deps, cfg, "turn_steered", Level::Info).attr("count", count));
    }
    Ok(any)
}

struct DriveContext<'a, 'b, 'c> {
    /// Where this turn began in the history: requests leave out the thinking before it.
    turn_start: usize,
    turn_clock: Option<crate::TurnClock>,
    prior_tool_effect: bool,
    refused_picture_ids: Vec<String>,
    observer: &'a mut TurnObserver<'b>,
    commit_history: &'a mut Option<OnHistoryCommit<'c>>,
    predecessor_id: Option<&'a str>,
    predecessor_disposition: Option<ApprovalDisposition>,
    ownership_fence: Option<&'a OwnershipFence<'a>>,
    suspended_successor_generation: Option<u64>,
}

/// The daemon saves data URLs as `session-media:<sha256 of bytes>` before approval.
fn picture_id(handle: &str) -> String {
    use crate::message::{MediaSource, media_source};
    use base64::Engine as _;
    if let Some(id) = handle.strip_prefix("session-media:") {
        return id.to_owned();
    }
    if let Some(MediaSource::Base64 { data, .. }) = media_source(handle, "")
        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data.trim())
    {
        return format!("{:x}", Sha256::digest(bytes));
    }
    format!("{:x}", Sha256::digest(handle))
}

// 8: tooling drain 2026-12-27, covers every subset of three pictures without an unbounded search; guess.
const MAX_PICTURE_RETRIES: usize = 8;

/// The smallest sets of `all` to leave out, each after every smaller part of it.
fn small_omissions<'a>(all: &[&'a str]) -> Vec<Vec<&'a str>> {
    // More than eight go out in groups of neighbours.
    let groups: Vec<&[&str]> = all
        .chunks(all.len().div_ceil(MAX_PICTURE_RETRIES).max(1))
        .collect();
    let mut sets = vec![Vec::new()];
    let mut next = 0;
    while next < sets.len() && sets.len() <= MAX_PICTURE_RETRIES {
        let from = sets[next].last().map_or(0, |last| last + 1);
        for i in from..groups.len() {
            let mut set = sets[next].clone();
            set.push(i);
            sets.push(set);
            if sets.len() > MAX_PICTURE_RETRIES {
                break;
            }
        }
        next += 1;
    }
    sets.into_iter()
        .skip(1)
        .map(|set| set.into_iter().flat_map(|i| groups[i].to_vec()).collect())
        .collect()
}

/// Which `pictures` (newest first) to leave out, one set a try, ending with all of them. The
/// first try the provider accepts is the step's reply, so none is paid for or told and then dropped.
fn picture_omissions(pictures: &[String]) -> Vec<Vec<&str>> {
    let all: Vec<&str> = pictures.iter().map(String::as_str).collect();
    let mut omitted = small_omissions(&all);
    // Several are bad: keep only the newest half, then the newest quarter, down to the words alone.
    let mut kept = all.len();
    while kept > 0 {
        kept /= 2;
        let rest = all[kept..].to_vec();
        if !omitted.contains(&rest) {
            omitted.push(rest);
        }
    }
    omitted
}

/// Whether the provider took the request in, even if it then wouldn't answer it.
fn took_in<T>(answer: &Result<T, TurnError>) -> bool {
    matches!(
        answer,
        Ok(_) | Err(TurnError::Model(ModelError::RefusedForNow { .. }))
    )
}

struct PendingPictureRepair {
    original: ModelRequest,
    candidate: ModelRequest,
    omitted: Vec<String>,
    failed: Vec<ModelRequest>,
}

/// The last request sent, and its answer. Only one the provider took in identifies pictures to
/// leave out of later steps.
fn retry_invalid_request<T>(
    request: &ModelRequest,
    model: &dyn ModelExecutor,
    why: &str,
    refused: &mut Vec<String>,
    failed: &[ModelRequest],
    mut send: impl FnMut(&ModelRequest) -> Result<T, TurnError>,
) -> (ModelRequest, Result<T, TurnError>) {
    // A saved picture and an inline copy reach the provider as the same bytes.
    // Identify them once, then omit all copies in the same attempt.
    let ids: HashMap<_, _> = request
        .messages
        .iter()
        .flat_map(Message::media_handles)
        .map(|handle| (handle, picture_id(handle)))
        .collect();
    let id = |handle: String| {
        let known = ids.get(handle.as_str()).cloned();
        known.unwrap_or_else(|| picture_id(&handle))
    };
    let mut seen = HashSet::new();
    let mut pictures: Vec<_> = (model.picture_handles(request).into_iter())
        .map(id)
        .filter(|id| seen.insert(id.clone()))
        .collect();
    // One held back for size wasn't in the refused request, so it is no suspect.
    let held_back: HashSet<_> = (model.held_back_pictures(request).into_iter())
        .map(id)
        .collect();
    let any = !pictures.is_empty();
    let mut waiting = pictures.clone();
    waiting.retain(|id| held_back.contains(id));
    pictures.retain(|id| !held_back.contains(id));
    if !any || why.contains("does not support image input") {
        let repaired = request.repaired();
        if failed.contains(&repaired) {
            return (repaired, Err(ModelError::InvalidRequest(why.into()).into()));
        }
        let answer = send(&repaired);
        if took_in(&answer) {
            refused.extend(pictures);
        }
        return (repaired, answer);
    }
    let repaired = request.without_thinking();
    if repaired != *request && !failed.contains(&repaired) {
        match send(&repaired) {
            Err(TurnError::Model(ModelError::InvalidRequest(_))) => {}
            other => return (repaired, other),
        }
    }
    // Leaving a suspect out can make room for one held back, which could be damaged too, so a few
    // are tried together.
    let few = !waiting.is_empty() && pictures.len() + waiting.len() <= MAX_PICTURE_RETRIES;
    let together: Vec<&str> = (pictures.iter().chain(&waiting))
        .map(String::as_str)
        .filter(|_| few)
        .collect();
    let mut tries: Vec<_> = small_omissions(&together)
        .into_iter()
        .filter(|set| set.iter().any(|id| !held_back.contains(*id)))
        .map(|set| (set, false))
        .collect();
    // Then every one held back stays out, and may go out in a later step.
    tries.extend(
        picture_omissions(&pictures)
            .into_iter()
            .map(|set| (set, true)),
    );
    if pictures.is_empty() {
        tries.push((Vec::new(), true));
    }
    let count = tries.len();
    for (i, (omitted, hold_back)) in tries.into_iter().enumerate() {
        let last = i + 1 == count;
        let mut candidate = repaired.clone();
        candidate.omit_pictures(|handle| {
            let id = ids.get(handle)?;
            if hold_back && held_back.contains(id) {
                Some("newer pictures needed the room")
            } else {
                // The last try is words alone, without even those no provider takes.
                (last || omitted.contains(&id.as_str())).then_some(PICTURE_REFUSED)
            }
        });
        if failed.contains(&candidate) {
            if last {
                return (
                    candidate,
                    Err(ModelError::InvalidRequest(why.into()).into()),
                );
            }
            continue;
        }
        match send(&candidate) {
            Err(TurnError::Model(ModelError::InvalidRequest(_))) if !last => {}
            answer => {
                if took_in(&answer) {
                    // One held back that is bad is a suspect once a later step sends it.
                    let suspects = omitted.into_iter().filter(|id| !held_back.contains(*id));
                    refused.extend(suspects.map(str::to_owned));
                }
                return (candidate, answer);
            }
        }
    }
    unreachable!("the last try leaves every picture out, and returns")
}

fn drive(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    usage: &mut Usage,
    dctx: &mut DriveContext<'_, '_, '_>,
) -> Result<TurnOutcome, TurnError> {
    let mut fallback = still_stands_in(deps, cfg, history, dctx);
    // Blocks that an earlier run of this turn has on record.
    let recorded = fallback.as_ref().map(|(to, _)| to.tried.len());
    let mut first_word = FirstWord::default();
    let outcome = std::thread::scope(|requests| {
        drive_on(
            (deps, requests),
            cfg,
            history,
            usage,
            dctx,
            &mut fallback,
            &mut first_word,
        )
    });
    first_word.record(deps, cfg, "first_word_none");
    first_word.record_beside(deps, cfg);
    record_block(deps, cfg, fallback, recorded, &outcome);
    outcome
}

/// Whoever stood in when the turn stopped goes on with it, unless the agent has another model now or
/// no longer lets that one stand in.
fn still_stands_in(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &[Message],
    dctx: &DriveContext<'_, '_, '_>,
) -> StandIn {
    let steps = crate::effort::turn_steps(history, dctx.turn_start, cfg.goes_on.as_ref());
    let last = steps.into_iter().rfind(|m| m.role == Role::Assistant)?;
    let to = last.stand_in.as_deref()?.clone();
    let to = to.going_on(&cfg.model, &cfg.never_stand_in)?;
    let blocked = Blocked {
        category: to.tried.first()?.outcome.clone(),
        at_ms: deps.clock.now_ms(),
        before: turn_so_far(deps, cfg, history, dctx.turn_start).told(false),
        restored: true,
    };
    Some((to, blocked))
}

/// What the turn has already said and done.
fn turn_so_far(deps: &TurnDeps, cfg: &TurnConfig, history: &[Message], turn_start: usize) -> SoFar {
    let steps = crate::effort::turn_steps(history, turn_start, cfg.goes_on.as_ref());
    let tools = deps.tools.descriptors();
    SoFar::of(&steps, cfg.waiting.as_ref(), |name| {
        let tool = tools.iter().find(|tool| tool.name == name);
        tool.is_none_or(|tool| tool.effect != Effect::Read)
    })
}

/// Who answers the rest of a turn whose model was blocked.
type StandIn = Option<(crate::exec::ModelFallback, Blocked)>;

/// Why a turn's model was blocked, and when.
#[derive(Clone)]
struct Blocked {
    category: String,
    at_ms: u64,
    /// What whoever took over was told of the turn so far, the same for the rest of the turn.
    before: String,
    /// Whether it stood in when the turn stopped, and hasn't answered since.
    restored: bool,
}

/// Emits how a turn's block ended, once for the turn, as of when it came. The first `recorded`
/// models are on record from before the turn stopped.
fn record_block(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    fallback: StandIn,
    recorded: Option<usize>,
    outcome: &Result<TurnOutcome, TurnError>,
) {
    let refused = match outcome {
        Err(TurnError::Model(ModelError::Refused(category))) => Some(category),
        _ => None,
    };
    let tried = fallback.as_ref().map(|(to, _)| to.tried.len());
    if refused.is_none() && (tried.is_none() || tried == recorded) {
        return;
    }
    let (fallback, blocked) = fallback.unzip();
    let by = (fallback.as_ref()).filter(|f| refused.is_none() && f.answered);
    let by = by.map(|f| f.to.clone());
    let mut tried = fallback.map(|f| f.tried).unwrap_or_default();
    if let Some(category) = refused {
        let asked = deps.cancel.models_tried();
        if asked.len() > tried.len() {
            tried = asked;
        }
        if tried.is_empty() {
            tried.push(crate::exec::TriedModel {
                model: cfg.model.clone(),
                outcome: category.to_string(),
                said: category.said().cloned(),
            });
        }
    }
    let at = blocked.map_or_else(|| deps.clock.now_ms(), |b| b.at_ms);
    deps.telemetry.emit(
        TelemetryEvent::model_blocked("engine", at, cfg.lane.as_str(), &tried, by.as_deref())
            .attr("session_id", cfg.session_id.as_str()),
    );
}

/// Runs the turn's steps. Once the model is blocked, `fallback` holds who answers the rest of the
/// turn, and the category it was for. A request that goes on beside another runs in `requests`.
fn drive_on<'scope>(
    (deps, requests): (&'scope TurnDeps, &'scope std::thread::Scope<'scope, '_>),
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    usage: &mut Usage,
    dctx: &mut DriveContext<'_, '_, '_>,
    fallback: &mut StandIn,
    first_word: &mut FirstWord,
) -> Result<TurnOutcome, TurnError> {
    let mut breaker = LoopBreaker::default();
    let mut ran_tool = dctx.prior_tool_effect;
    let mut empty_retried = false;
    // Steps in a row that wrote a call out as text.
    let mut wrote_calls = 0;
    let mut emitted_prior_step = false;
    // Who the readers of the streamed steps were last told of.
    let mut labelled_step = String::new();
    let mut sent_len = 0;
    // How long the person this turn answers (`cfg.waiting`) has waited.
    let mut wait = cfg.waiting.as_ref().map(|w| w.wait);
    // Whether words beside a `rest` were already handed back this turn ([`WORDS_NOT_SENT`]).
    let mut words_handed_back = false;
    // Whether it wrote there with `send_message`: from then on its text goes nowhere.
    let mut wrote = (cfg.waiting.as_ref()).is_some_and(|w| w.wrote || just_spoke_to(w, history));
    // A turn left behind reaches nobody, so it settles nothing for the one in its place.
    let answer_ended = |reached: crate::Reached| {
        if let Some(teller) = &cfg.on_backup
            && !deps.cancel.is_abandoned()
        {
            teller.0.answer_ended(reached);
        }
    };
    // An earlier attempt's word that its steps don't time.
    if let Some(wait) = wait.as_mut().filter(|_| wrote) {
        wait.replied |= wait.last_word_ms.is_none();
    }
    // Whether nobody has been shown the start of a reply the output limit cut: one that has read
    // news is shown whole.
    let mut kept_back = deps.cancel.read_news();
    // The step a turn that has read news was writing when somebody wrote: it is asked whether that
    // still goes. Beside it, whether a word had promised it.
    let mut in_question: Option<(ModelResponse, bool)> = None;
    // In a turn that only news opened, who writes is read at once: the request it was on is let go,
    // unless it has begun to answer.
    let opened_unasked = deps.cancel.is_unasked();
    // How many requests in a row hung while there was something to read.
    let mut gave_up: u32 = 0;
    // The request that had said nothing when a first word became due. It goes on meanwhile.
    let mut kept: Option<Running> = None;
    // Whether a provider refused a request of this turn, so that it had to be repaired.
    let mut repair = false;
    // Whether they were told of an answer whose request was let go for what there is to read first.
    let mut still_owed = false;
    // The request for that word, until the turn takes what it says.
    let mut word: Option<Word> = None;
    let bell = Bell::new();
    // Since when what it has to say is held up like that, and how many times it was asked.
    let mut held_up: Option<(u64, u32)> = None;
    // Whether they may have seen the start of an answer that a block or an error cut off.
    let mut cut_start = false;
    let mut kept_picture_repair: Option<PendingPictureRepair> = None;
    // A resumed reply is streamed again from its start.
    if let (false, Some(so_far), Some(cb)) = (
        wrote || kept_back,
        mid_reply(history).0,
        dctx.observer.on_delta.as_deref_mut(),
    ) {
        cb(&so_far);
    }
    loop {
        if wrote {
            dctx.observer.on_delta = None;
        }
        // The step before is over, and saved if it came to anything. A word that just fell due goes first.
        if kept.is_none() && word.is_none() && !first_word.let_go {
            first_word.record_beside(deps, cfg);
        }
        deps.cancel.wait_while_paused();
        if let Some(fence) = dctx.ownership_fence {
            fence.verify_still_owner()?;
        }
        if deps.cancel.is_cancelled() {
            return Ok(TurnOutcome::Cancelled);
        }
        let now_ms = deps.clock.now_ms();
        let deadline_ms = deadline_ms(cfg, deps.cancel);
        if deadline_ms.is_some_and(|d| now_ms >= d) {
            return Ok(TurnOutcome::TimedOut { usage: *usage });
        }
        if cfg
            .token_budget
            .is_some_and(|b| usage.input_tokens + usage.output_tokens >= b)
            || cfg.step_budget.is_some_and(|b| breaker.steps() >= b)
        {
            return Ok(TurnOutcome::BudgetExceeded { usage: *usage });
        }
        // A request let go so a word could go first was no step.
        if !std::mem::take(&mut first_word.let_go) {
            breaker.begin_step();
        }
        let mut timer = StepTimer {
            deps,
            cfg,
            began: Instant::now(),
            model: None,
            calls: None,
            no_step: false,
        };
        let steps_left = cfg.step_budget.is_none_or(|b| breaker.steps() < b);
        deps.cancel.set_ready(false);
        let unseen_start = kept_back && mid_reply(history).0.is_some();
        // A blank reply can resend a result already prepared.
        let tool_result =
            history.len() > sent_len && history.last().is_some_and(is_tool_result_message);
        // A line that is all there goes out before the turn reads what they wrote since.
        let all_there = (word.as_mut()).is_some_and(|word| word.is_all_there());
        if !all_there
            && deliver_steering(deps, cfg, history, dctx, &mut wait, kept_back, tool_result)?
        {
            // They were asked before they wrote this, or before there was this news.
            if let Some(mut first) = kept.take() {
                first.let_go("first_request_let_go_more_to_read");
            }
            if let Some(word) = word.take() {
                first_word.goes_without(deps, cfg, &word);
            }
        }
        // The word that this step reads, and whether a step was taken while it was written.
        let mut landed: Option<Word> = None;
        if let Some(asked) = word.as_mut().filter(|_| all_there || kept.is_some()) {
            deps.cancel.set_ready(true);
            let held = deps.cancel.read_news() && steps_left;
            let live = dctx.observer.on_delta.is_some() && streams_here(cfg, wait.as_ref());
            let unheard = waits_for_word(cfg, wait.as_ref());
            let meets = Meeting {
                deps,
                requests,
                cfg,
                history,
                bell: &bell,
                held,
                live,
                unheard,
            };
            match meets.meet(asked, kept.as_mut()) {
                Met::Word => landed = word.take(),
                Met::Step => asked.stepped = true,
                met @ (Met::NoWord | Met::Late) => {
                    let beside = kept.as_ref().map(Running::cancel);
                    if asked.running.cancel().hung() || beside.is_some_and(CancelToken::hung) {
                        gives_up_on_a_hung_request(deps, cfg, &mut gave_up);
                    }
                    if matches!(met, Met::Late) {
                        first_word.tries = WORD_TRIES;
                    }
                    if let Some(word) = word.take() {
                        first_word.goes_without(deps, cfg, &word);
                    }
                    (first_word.let_go, timer.no_step) = (true, true);
                    continue;
                }
            }
        }
        // The turn's next request, when the word is still on its way after a step.
        let mut goes_ahead = None;
        if let Some(asked) = word.as_ref().filter(|_| kept.is_none()) {
            goes_ahead = deps.cancel.first_beside(asked.running.cancel());
            if goes_ahead.is_none()
                && let Some(word) = word.take()
            {
                first_word.goes_without(deps, cfg, &word);
            }
        }
        sent_len = history.len();
        deps.cancel.beat();
        // The reply this step goes on with, when the output token limit cut it.
        let so_far = mid_reply(history).0;
        let continuing = so_far.is_some();
        kept_back &= continuing;
        if unseen_start && !continuing {
            answer_ended(crate::Reached::Nothing);
        }
        let mut tools = offered_tools(deps.tools, cfg.trust);
        sort_tool_descriptors(&mut tools);
        let mut req_messages = replay_searches(history, &tools).into_owned();
        for message in &mut req_messages {
            message.read_notes.clear();
            message.group_all_family = None;
            message.pending_trim = None;
            message.turn_clock = None;
            message.wait = None;
            message.stand_in = None;
            message.shown = false;
            for block in &mut message.content {
                if let ContentBlock::ToolResult {
                    tool_search,
                    not_run,
                    ..
                } = block
                {
                    (*tool_search, *not_run) = (false, false);
                }
            }
        }
        // A provider needs all of the running turn's thinking to go on with it. An earlier turn's
        // may be signed for another route, which refuses the request.
        for m in &mut req_messages[..dctx.turn_start] {
            m.content.retain(|b| !b.is_thinking());
        }
        apply_conversation_cache_checkpoint(&mut req_messages, 1);
        // The last step there may be writes what goes out, with what they wrote in front of it.
        in_question = in_question.filter(|_| steps_left);
        if let Some((step, _)) = &in_question {
            let (since, times) = held_up.get_or_insert((now_ms, 0));
            *times += 1;
            let waited = now_ms.saturating_sub(*since);
            let question = ContentBlock::text(still_goes(step, *times, waited));
            push_user_blocks(&mut req_messages, vec![question]);
        }
        // A streaming chat shows plain text as it is written, where the message that opened the
        // turn is, until the turn sends there. Otherwise the word is sent.
        let live = !wrote && dctx.observer.on_delta.is_some() && streams_here(cfg, wait.as_ref());
        let may_ask = steps_left
            && !continuing
            && in_question.is_none()
            && word.is_none()
            && (kept.as_ref()).is_none_or(|first| first.cancel().leaves_room())
            && cfg.rest_enabled
            && dctx.ownership_fence.is_none()
            && (live || tools.iter().any(|t| t.name == "send_message"));
        // Nobody waits for a word on news until they write.
        let owed = wait.as_ref().filter(|_| !deps.cancel.is_unasked());
        // They wrote while it was on something else, such as a slow tool.
        let waited = owed
            .filter(|_| opened_unasked)
            .map_or(0, |wait| now_ms.saturating_sub(wait.since_ms));
        let waited = Duration::from_millis(waited);
        let word_due = first_word.due(cfg.waiting.as_ref(), owed, may_ask, waited);
        let overdue = word_due.is_some_and(|due| Instant::now() >= due);
        // The step is asked for before a word that is late, so that it needn't wait for the word to
        // start. An answer to news is asked for again before it goes out, so that one waits.
        let word_step = landed.is_some()
            || overdue
                && (kept.is_some()
                    || first_word.comes_alone(waited)
                        && (!first_word.had_request || deps.cancel.read_news()));
        let gives_way = opened_unasked
            && may_ask
            && !word_step
            && cfg.waiting.as_ref().is_some_and(|w| w.who.is_some());
        // Each time takes twice as long, so a model that thinks in silence gets to its end however
        // often they write.
        let lets_go_after = (cfg.waiting.as_ref())
            .and_then(|w| w.lets_go_after)
            .map(|after| after * 2_u32.pow(gave_up.min(6)));

        let with_choice;
        let goes_on = cfg.goes_on.as_ref();
        let chosen = crate::effort::chosen_effort(history, dctx.turn_start, goes_on);
        let cfg = match first_word.effort(chosen, word_step) {
            None => cfg,
            chosen => {
                with_choice = TurnConfig {
                    effort: chosen,
                    ..cfg.clone()
                };
                &with_choice
            }
        };

        if word_step && let (Some(w), Some(wait)) = (&cfg.waiting, &wait) {
            first_word.asks(deps, cfg);
            let sent = turn_so_far(deps, cfg, history, dctx.turn_start).sent;
            let ask = w.ask(
                deps.clock.now_ms(),
                wait,
                deps.cancel.read_news(),
                kept.is_some(),
                &sent,
            );
            push_user_blocks(&mut req_messages, vec![ContentBlock::text(ask)]);
        }
        if goes_ahead.is_some()
            && let Some(w) = &cfg.waiting
        {
            push_user_blocks(
                &mut req_messages,
                vec![ContentBlock::text(w.word_to_come())],
            );
        }

        let mut system = cfg.system.clone();
        let steps = breaker.steps();
        if let Some(bounds) = format_bound_orientation(cfg, steps, usage, now_ms, deadline_ms) {
            append_uncached_system_note(&mut system, bounds);
        }

        let mut request = ModelRequest::new(&cfg.lane, &cfg.model, req_messages);
        hand_over(&mut request, &system, fallback);
        request.tools = tools;
        // The budget is looked at between steps, so one step must not write many times over it.
        let bounded = cfg.token_budget.map(|_| DEFAULT_MAX_TOKENS);
        request.max_tokens = cfg.max_tokens.or(bounded);
        request.thinking = cfg.thinking.clone();
        request.effort = cfg.effort;
        request.never_stand_in.clone_from(&cfg.never_stand_in);
        // What it says about a step in question never goes out, so it has nothing to be told for.
        request.on_backup = cfg.on_backup.clone().filter(|_| in_question.is_none());
        if word_step && kept.is_some() {
            let word = |turn| crate::BackupTeller(Arc::new(crate::exec::WordBeside(turn)));
            request.on_backup = request.on_backup.map(word);
        }
        request.silent_chat = cfg.hedge_silent_model.then(|| cfg.session_id.clone());
        request.beside_another = word_step && kept.is_some();
        // Someone waits for these words: the chat, or the parent of a sub-agent.
        let must_answer = cfg.rest_enabled && cfg.chat.is_some() || cfg.subagent_depth > 0;
        let asks_again =
            (!ran_tool || must_answer || cfg.expects_result) && !empty_retried && steps_left;
        request.ends_turn = EndsTurn {
            // A cut-off reply is then left at what it had said.
            // A word that doesn't come ends nothing.
            blank: continuing || !word_step && !wrote && !asks_again,
            cut_off: !steps_left || breaker.is_last_cut(""),
        };

        if !dctx.refused_picture_ids.is_empty() {
            request.omit_pictures(|handle| {
                (dctx.refused_picture_ids.contains(&picture_id(handle))).then_some(PICTURE_REFUSED)
            });
        }
        let timed_out = || cfg.deadline_ms.is_some_and(|d| deps.clock.now_ms() >= d);
        deps.cancel.set_ready(true);
        // A continuation streams straight on from the cut-off text, with no step separator.
        let mut separate = emitted_prior_step && (!continuing || kept_back);
        // What a turn says once it has read news is shown when nobody has written meanwhile:
        // they may have said to stop.
        let held = deps.cancel.read_news() && steps_left;
        // The start of a reply is kept until the rest of it is there, unless its readers have some
        // of it already, or it won't be gone on with.
        let keeps = |resp: &ModelResponse| {
            let text = resp.text();
            held && (!continuing || kept_back)
                && (resp.stop == StopReason::MaxTokens
                    || continuing && resp.stop == StopReason::WroteCall)
                && (word_step
                    || !(resp.blocks.iter()).any(|b| matches!(b, ContentBlock::ToolUse { .. })))
                && (continuing || text.trim().is_empty() || !crate::is_silent_reply(&text))
                && !breaker.is_last_cut(&text)
        };
        // A `rest` in answer to the request for a word: nothing beside it goes out either.
        let no_word = |resp: &ModelResponse| word_step && held && rests(resp);
        // What it says about the step in question, and whether nothing goes out yet.
        let read = |resp: &Result<ModelResponse, ModelError>| {
            let goes = match resp {
                Ok(resp) if in_question.is_some() => Some(go_ahead(resp)),
                _ => None,
            };
            let overtaken = goes == Some(StillGoes::Again)
                || held
                    && goes != Some(StillGoes::Now)
                    && deps.cancel.person_before_news(usize::MAX);
            (goes, overtaken)
        };
        let (mut goes, mut overtaken) = (None, false);
        // Counted from when it is asked for: a slow tool can have used up the time before that.
        let late_at = match &landed {
            Some(word) => word.late_at,
            None => (cfg.waiting.as_ref().filter(|_| word_step))
                .and_then(|w| w.word_late)
                .map(|late| Instant::now() + late),
        };
        let stepped = landed.as_ref().is_some_and(|word| word.stepped);
        let until = if word_step { late_at } else { word_due };
        // What a model that takes over is told of the turn so far.
        let before =
            |cut_start: bool| turn_so_far(deps, cfg, history, dctx.turn_start).told(cut_start);
        // One refused for what had to be repaired before would pass a stand-in over.
        if repair && request.is_handed_over() {
            request = request.without_thinking();
        }
        // Two of these go on at once: this step only asks, and the next reads whichever says
        // something first.
        let asks_word = word_step && kept.is_some() && landed.is_none();
        if asks_word || goes_ahead.is_some() {
            let own = match (&kept, goes_ahead) {
                (Some(first), _) => deps.cancel.word_beside(first.cancel()),
                (None, own) => own.unwrap_or_else(|| deps.cancel.first_request()),
            };
            if let Some(after) = lets_go_after {
                own.lets_go_after(after);
            }
            let reach = Reach::new(cfg.waiting.clone(), !wrote, live && !held);
            let asks = (deps.model, &request, bell.ringer());
            let running = Running::ask(requests, asks.0, asks.1, own.clone(), reach, asks.2);
            if asks_word {
                word = Some(Word {
                    running,
                    request,
                    late_at,
                    stepped: false,
                    ends: EndsWith(own),
                });
            } else {
                first_word.beside.push(running.became());
                kept = Some(running);
            }
            (first_word.let_go, first_word.had_request) = (true, true);
            timer.no_step = true;
            continue;
        }
        // Whether this is the answer that a word said was still to come.
        let mut promised;
        let mut became;
        let (mut hung, mut handed_over) = (false, false);
        let mut asked;
        // What the look-ups it asks for found, when they were made while a word was written.
        let mut ahead: Option<Ahead>;
        let response = loop {
            let mut open = Some(deps.cancel.alive_while(Alive::ModelOpen));
            // A tool's own model, such as a memory search, may have left its list there.
            deps.cancel.set_models_tried(Vec::new());
            let mut first = kept.take_if(|_| !word_step);
            ahead = (first.as_mut()).and_then(|first| first.ahead.take());
            let mut repairing =
                (kept_picture_repair.take_if(|_| !word_step)).filter(|_| first.is_some());
            if let Some(repair) = &repairing {
                request = repair.candidate.clone();
            }
            let beside = kept.is_some() || stepped;
            let asks_first = gives_way || until.is_some() || lets_go_after.is_some();
            // Asks for `request`, repaired or not, under a token of its own.
            let mut ask = |request: &ModelRequest| {
                let asking = match &kept {
                    Some(first) => deps.cancel.word_beside(first.cancel()),
                    None if word_step || asks_first => deps.cancel.first_request(),
                    None => deps.cancel.clone(),
                };
                if gives_way {
                    asking.gives_way();
                }
                if let Some(after) = lets_go_after {
                    asking.lets_go_after(after);
                }
                // A panic while this thread reads a request of its own ends that too.
                let read_here = word_step || asks_first && until.is_none();
                let ends = read_here.then(|| EndsWith(asking.clone()));
                let heard = match until {
                    _ if asking.gave_way() => Heard::Answer(Err(ModelError::Cancelled)),
                    Some(until) => {
                        let reach = Reach::new(cfg.waiting.clone(), !wrote, live && !held);
                        let (asked, ringer) = (asking.clone(), bell.ringer());
                        Running::ask(requests, deps.model, request, asked, reach, ringer)
                            .hear(Some(until))
                    }
                    None => Heard::Answer(deps.model.complete(request, &asking)),
                };
                if let Heard::Silence(first) = &heard
                    && !word_step
                {
                    first_word.beside.push(first.became());
                }
                (asking, ends, heard)
            };
            promised = first.as_ref().is_some_and(|first| first.promised);
            became = first.as_ref().map(Running::became);
            // The request whose answer this is.
            let (mut own, mut _ends, heard) = match first {
                _ if let Some(word) = landed.take() => {
                    request = word.request;
                    let own = word.running.cancel().clone();
                    (own, Some(word.ends), Heard::Answer(word.running.answer()))
                }
                Some(first) => (first.cancel().clone(), None, first.hear(until)),
                None => ask(&request),
            };
            let heard = match heard {
                // The older model gets the blocked request as it is or not at all.
                Heard::Answer(Err(ModelError::InvalidRequest(why)))
                    if !request.is_handed_over() =>
                {
                    deps.telemetry.emit(
                        event(deps, cfg, "invalid_request_repaired", Level::Warn)
                            .attr("step", breaker.steps())
                            .attr("error", why.as_str()),
                    );
                    repair = true;
                    let mut pictures = match repairing.take() {
                        Some(mut pictures) => {
                            pictures.failed.push(request.clone());
                            pictures.omitted.clear();
                            pictures
                        }
                        None => PendingPictureRepair {
                            original: request.clone(),
                            candidate: request.clone(),
                            omitted: Vec::new(),
                            failed: Vec::new(),
                        },
                    };
                    let mut failed = Vec::new();
                    let (last_sent, heard) = retry_invalid_request(
                        &pictures.original,
                        deps.model,
                        &why,
                        &mut pictures.omitted,
                        &pictures.failed,
                        |candidate| {
                            if let Some(fence) = dctx.ownership_fence {
                                fence.verify_still_owner()?;
                            }
                            if deps.cancel.is_cancelled() || timed_out() {
                                return Err(ModelError::Cancelled.into());
                            }
                            deps.cancel.beat();
                            own.take();
                            let heard;
                            (own, _ends, heard) = ask(candidate);
                            match heard {
                                Heard::Answer(Err(error)) => {
                                    failed.push(candidate.clone());
                                    Err(error.into())
                                }
                                heard => Ok(heard),
                            }
                        },
                    );
                    // Blocked next, it is this one the older model gets.
                    request = last_sent;
                    pictures.candidate = request.clone();
                    // None of them goes out again if the last one is refused later.
                    pictures.failed.append(&mut failed);
                    repairing = Some(pictures);
                    heard
                }
                heard => Ok(heard),
            };
            asked = own.clone();
            let sent = match heard {
                // A word that is late is let go, and the answer is likely as near as another would be.
                Ok(Heard::Silence(word)) if word_step => {
                    word.cancel().give_up();
                    first_word.tries = WORD_TRIES;
                    break None;
                }
                Ok(Heard::Silence(mut first)) => {
                    // A word may promise what it says.
                    deps.cancel.stays();
                    // Somebody already waited when the news came: it is asked about on its own.
                    if held && !opened_unasked {
                        first.let_go("first_request_let_go_read_news");
                    } else {
                        kept_picture_repair = repairing;
                        kept = Some(first);
                    }
                    break None;
                }
                Ok(Heard::Answer(sent)) => sent.map_err(TurnError::from),
                Err(err) => Err(err),
            };
            if took_in(&sent)
                && let Some(pictures) = repairing
            {
                dctx.refused_picture_ids.extend(pictures.omitted);
            }
            let stream = match sent {
                Ok(stream) => stream,
                Err(TurnError::Model(ModelError::Cancelled))
                    if timed_out() && !beside && !own.gave_way() =>
                {
                    return Ok(TurnOutcome::TimedOut { usage: *usage });
                }
                Err(TurnError::Model(error)) => Box::new(std::iter::once(Err(error))),
                Err(err) => return Err(err),
            };
            let stream = crate::copied_label::dropped_from(stream);
            // Alive until the reply's first words: what comes before them (usage, thinking) says
            // nothing about how long the model will think next.
            let begun = own.clone();
            let stream = Box::new(stream.map(move |event| {
                let text = matches!(event, Ok(crate::exec::ModelEvent::TextDelta(_)));
                if text {
                    drop(open.take());
                }
                let call = matches!(
                    event,
                    Ok(crate::exec::ModelEvent::Block(ContentBlock::ToolUse { .. }))
                );
                if (text || call) && !begun.begin() {
                    return Err(ModelError::Cancelled);
                }
                event
            }));
            let on_delta = dctx.observer.on_delta.as_deref_mut();
            let mut shown_some = false;
            // A chat that gets whole messages is handed the text as it is written too.
            let seen = cfg.waiting.as_ref().is_none_or(|w| w.streams);
            let response_res = match on_delta.filter(|_| live || !word_step) {
                Some(cb) => {
                    let mut emitted_this_step = false;
                    let mut pending = String::new();
                    let mut emit = |chunk: &str| {
                        // What was kept back shows even when nothing more is said.
                        if chunk.is_empty() && (emitted_this_step || !kept_back) {
                            return;
                        }
                        if !emitted_this_step {
                            if seen && !own.shows() {
                                return;
                            }
                            if separate {
                                cb("\n\n");
                            }
                            emitted_this_step = true;
                            if let Some(so_far) = so_far.as_deref().filter(|_| kept_back) {
                                cb(so_far);
                            }
                        }
                        cb(chunk);
                    };
                    // Every step may be silent, even after the chat has seen a progress update.
                    let mut checking = held || cfg.rest_enabled || continuing;
                    let resp = collect_response_streaming(stream, |chunk| {
                        if checking {
                            pending.push_str(chunk);
                            checking = held
                                || word_step && may_open_with_more(&pending)
                                || match &so_far {
                                    Some(so_far) => may_restart(so_far, &pending),
                                    None => crate::may_become_silent(&pending),
                                };
                            if !checking {
                                let more = after_more(&pending).filter(|_| word_step);
                                emit(more.unwrap_or(without_restart(so_far.as_deref(), &pending)));
                            }
                        } else {
                            emit(chunk);
                        }
                    });
                    (goes, overtaken) = read(&resp);
                    match (goes, &in_question) {
                        (Some(StillGoes::Yes | StillGoes::Now), Some((step, _))) => {
                            pending = step.text();
                        }
                        (Some(_), _) => pending.clear(),
                        (None, _) => {}
                    }
                    if checking
                        && !overtaken
                        && resp
                            .as_ref()
                            .is_ok_and(|resp| !keeps(resp) && !no_word(resp))
                        && (continuing || !crate::is_silent_reply(&pending))
                    {
                        let more = after_more(&pending).filter(|_| word_step);
                        emit(more.unwrap_or(without_restart(so_far.as_deref(), &pending)));
                    }
                    shown_some = emitted_this_step && seen;
                    if emitted_this_step {
                        match &resp {
                            Ok(_) => emitted_prior_step = true,
                            // What it had begun to say may be on screen already.
                            Err(ModelError::RefusedForNow { .. }) => {
                                separate = true;
                                emitted_prior_step = true;
                            }
                            Err(_) if request.is_handed_over() || own.gave_way() => {
                                separate = true;
                                emitted_prior_step = true;
                            }
                            Err(_) => {}
                        }
                    }
                    resp
                }
                None => {
                    let resp = collect_response(stream);
                    (goes, overtaken) = read(&resp);
                    resp
                }
            };
            own.done();
            own.take();
            cut_start |= shown_some && response_res.is_err();
            hung = own.hung();
            let goes_on = beside || own.gave_way();
            match response_res {
                // It was let go as it ended.
                Ok(_) if own.gave_way() && !shown_some => break None,
                Ok(resp) => {
                    if word_step {
                        first_word.came(deps, cfg, &resp.usage, own.first_byte());
                    }
                    break Some(resp);
                }
                Err(error) if no_word_came(&error, goes_on && !shown_some) => break None,
                Err(err @ ModelError::Refused(_)) => return Err(err.into()),
                Err(err) => {
                    if let Some(fence) = dctx.ownership_fence
                        && fence.is_lost()
                    {
                        return Err(fence.lost_error());
                    }
                    // What it had begun to say isn't kept, as the docs of a block ask.
                    after_a_stand_in(deps, cfg, fallback, &request, err, cut_start, before)?;
                    // Whoever takes over from the word or from the request beside it starts on the
                    // answer, and a word that is still due is asked for beside that.
                    if word_step || became.is_some() {
                        let pictures = kept_picture_repair.take();
                        if let Some(mut first) = kept.take() {
                            // Unless it was refused without them too, nobody will say whether
                            // these were the ones, and a stand-in is asked once.
                            if !first.was_invalid()
                                && let Some(pictures) = pictures
                            {
                                dctx.refused_picture_ids.extend(pictures.omitted);
                            }
                            first.let_go("first_request_let_go_turn_handed_over");
                        }
                        first_word.held = cfg.effort;
                        handed_over = true;
                        break None;
                    }
                    hand_over(&mut request, &system, fallback);
                    if repair {
                        request = request.without_thinking();
                    }
                    continue;
                }
            }
        };
        let Some(mut response) = response else {
            if hung {
                gives_up_on_a_hung_request(deps, cfg, &mut gave_up);
            }
            if word_step {
                // The request beside it may have been, which the turn reads next.
                let beside = kept.as_ref().map(Running::cancel);
                handed_over |= beside.is_some_and(CancelToken::was_handed_over);
                first_word.never_came(deps, cfg, &asked, !handed_over);
            }
            first_word.let_go = true;
            first_word.had_request |= word_step || word_due.is_some();
            continue;
        };
        if let Some(fence) = dctx.ownership_fence {
            fence.verify_still_owner()?;
        }
        usage.add(&response.usage);
        // A word comes from a request of its own, and says nothing about the model's pace.
        if !word_step {
            gave_up = 0;
        }
        if let Some((to, blocked)) = fallback.as_mut() {
            to.answered = true;
            blocked.restored = false;
        }
        deps.telemetry.emit(
            event(deps, cfg, "model_step", Level::Debug)
                .attr("step", breaker.steps())
                .attr("output_tokens", response.usage.output_tokens),
        );
        if let Some(became) = became.filter(|_| rests(&response) && !says_or_does(&response)) {
            became.rested();
        }
        // It didn't know of the word, so its silence doesn't say that nothing is to come. One asked
        // anew after the word is asked once more too: they still wait for what it promised.
        if (promised || std::mem::take(&mut still_owed))
            && !says_or_does(&response)
            && !matches!(response.stop, StopReason::MaxTokens | StopReason::WroteCall)
        {
            answer_ended(crate::Reached::Nothing);
            continue;
        }
        // Goes on if the word leaves the answer to it.
        let mut first = kept.take();
        let no_word = !overtaken && no_word(&response);
        if no_word {
            // Asked again, it might send what it just chose to keep to itself.
            first_word.tries = WORD_TRIES;
        } else if word_step && held && (overtaken || !says_or_does(&response)) {
            answer_ended(crate::Reached::Nothing);
            first_word.asked(&[]);
            kept = first;
            continue;
        }
        // A word's `rest` speaks for the word alone: the request beside it may have work under way.
        let speaks_alone = word_step && (first.is_some() || stepped);
        if speaks_alone && !held && rests(&response) && !says_or_does(&response) {
            first_word.tries = WORD_TRIES;
            answer_ended(crate::Reached::Nothing);
            kept = first;
            continue;
        }
        let was_kept_back = kept_back;
        kept_back = keeps(&response) || overtaken && kept_back;
        if overtaken {
            deps.telemetry
                .emit(event(deps, cfg, "news_reply_overtaken", Level::Info));
            match goes {
                Some(said @ (StillGoes::Again | StillGoes::Silence)) => {
                    in_question = None;
                    if said == StillGoes::Silence {
                        held_up = None;
                    }
                    answer_ended(crate::Reached::Nothing);
                }
                // It hasn't ended: it may still go out.
                None if !continuing && says_or_does(&response) => {
                    in_question = Some((response, promised));
                }
                // The start it went on with may still go out too.
                None if continuing => {}
                None => answer_ended(crate::Reached::Nothing),
                Some(StillGoes::Yes | StillGoes::Now) => {}
            }
            continue;
        }
        // A word on their message leaves the news as unsaid as it was.
        if !(word_step && held) {
            held_up = None;
        }
        match (goes, in_question.take()) {
            (Some(StillGoes::Yes | StillGoes::Now), Some(step)) => (response, promised) = step,
            // A `rest` may have words too, such as a call's goodbye.
            (Some(StillGoes::Silence), _) => {
                response.blocks = vec![ContentBlock::text(crate::SILENT_REPLY)];
            }
            _ => {}
        }
        crate::message::keep_only_said(&mut response.blocks, continuing);
        let more =
            word_step && (cfg.waiting.as_ref()).is_some_and(|w| w.take_more(&mut response.blocks));
        // Once that one has begun work, only the next request can tell that nothing is left to do.
        let begun = stepped || (first.as_ref()).is_some_and(|first| !first.cancel().leaves_room());
        if !no_word && (more || word_step && begun) {
            response.blocks.retain(|block| !is_rest(block));
        }
        if let Some(first) = (first.as_mut()).filter(|_| !more && says_or_does(&response)) {
            first.let_go("first_request_let_go_nothing_promised");
        }
        let opening = response.blocks.iter_mut().find_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text),
            _ => None,
        });
        if let Some(text) = opening {
            *text = without_restart(so_far.as_deref(), text).to_string();
        }
        let mut text = response.text();
        // A deliberate marker, never a blank response: that one is retried below.
        let silent = !continuing && !text.trim().is_empty() && crate::is_silent_reply(&text);
        // Text after the marker was dropped, so a silent reply cut off there isn't continued.
        let stop = if silent {
            StopReason::EndTurn
        } else {
            response.stop.clone()
        };
        let mut message = response.into_message();
        message.stand_in = (fallback.as_ref()).map(|(to, _)| Box::new(to.clone()));
        if message.id.is_none() {
            message.id = Some(format!("step_{}", random_hex(deps.rng, 8)));
        }
        let can_rest = cfg.rest_enabled;
        if can_rest && silent && message.tool_uses().is_empty() {
            message
                .content
                .retain(|b| !matches!(b, ContentBlock::Text { .. }));
            message.content.push(ContentBlock::tool_use(
                format!("rest_{}", random_hex(deps.rng, 8)),
                "rest",
                serde_json::json!({"reason":"NO_REPLY"}),
            ));
        }
        let asked = message_tool_calls(&message).unwrap_or_default();
        // How it ends on record once words reach them.
        let reached = match word_step {
            true => "first_word_from_word_step",
            false => "first_word_from_turn",
        };
        if word_step {
            first_word.asked(&asked);
        }
        // One cut off is finished as any other text is, so its start is shown after all.
        if word_step
            && !live
            && !silent
            && !kept_back
            && stop == StopReason::MaxTokens
            && !text.trim().is_empty()
            && let Some(cb) = dctx.observer.on_delta.as_deref_mut()
        {
            if separate {
                cb("\n\n");
            }
            cb(&text);
            emitted_prior_step = true;
        }
        // A word that isn't shown live is only sent, unless it was cut off.
        let on_screen = !no_word && (live || !word_step || stop == StopReason::MaxTokens);
        let shown = on_screen
            && dctx.observer.on_delta.is_some()
            && cfg.waiting.as_ref().is_some_and(|w| w.streams);
        if shown && !kept_back && !silent && !text.trim().is_empty() {
            first_word.record(deps, cfg, reached);
            message.shown = true;
        }
        // They have already read it, whatever the turn does next. A start that was kept back shows
        // with this step, even one without words.
        let start = so_far.as_deref().filter(|_| was_kept_back);
        if on_screen
            && !kept_back
            && dctx.observer.on_delta.is_some()
            && (cfg.waiting.as_ref()).is_none_or(|w| w.streams)
            && !silent
            && !(text.trim().is_empty() && start.is_none_or(|start| start.trim().is_empty()))
        {
            answer_ended(crate::Reached::Text);
        }
        if word_step
            && !no_word
            && !silent
            && !matches!(stop, StopReason::MaxTokens | StopReason::WroteCall)
        {
            if text.trim().is_empty() {
                // Nothing came of it, so the turn goes on as it was.
                if asked.is_empty() {
                    kept = first;
                    answer_ended(crate::Reached::Nothing);
                    continue;
                }
            } else if let (false, Some(w)) = (live, &cfg.waiting) {
                let sends = asked.iter().any(|call| w.reaches_them(call));
                if !sends {
                    let id = format!("word_{}", random_hex(deps.rng, 8));
                    send_text(&mut message, w.word(&text, wait.as_ref(), false), id);
                    text.clear();
                }
            } else if asked.is_empty() {
                history.push(message);
                let now = deps.clock.now_ms();
                wait.iter_mut().for_each(|wait| wait.wrote(now));
                let (Some(w), Some(waited)) = (&cfg.waiting, &wait) else {
                    continue;
                };
                let line = w.after_word(now, waited).unwrap_or_default();
                history.push(Message {
                    wait,
                    ..Message::user_text(line)
                });
                commit_step(
                    history,
                    dctx.observer,
                    dctx.commit_history,
                    dctx.ownership_fence,
                )?;
                let line = step_line(fallback.as_ref().map(|(to, _)| to), cfg, &mut labelled_step);
                dctx.observer.step_end(true, line);
                kept = first.filter(|_| more).map(Running::promise);
                continue;
            }
        }
        // The answer a word promised goes out as it is. The `rest` waits until what they wrote since
        // is read.
        if promised
            && wrote
            && !silent
            && stop == StopReason::EndTurn
            && asked.is_empty()
            && let Some(w) = &cfg.waiting
        {
            let id = format!("answer_{}", random_hex(deps.rng, 8));
            send_text(&mut message, w.word(&text, wait.as_ref(), true), id);
            let id = format!("rest_{}", random_hex(deps.rng, 8));
            let rest = ContentBlock::tool_use(id, "rest", serde_json::json!({}));
            message.content.push(rest);
            text.clear();
        }
        let line = fallback.as_ref().map(|(to, _)| to.label());
        label_sends(&mut message, line.as_deref());
        if !text.trim().is_empty()
            && let Some(by) = dctx.observer.taken_over.as_deref_mut()
        {
            *by = fallback.as_ref().map(|(to, _)| to.label());
        }
        let calls = message_tool_calls(&message).unwrap_or_default();
        timer.model = Some(timer.began.elapsed());
        if calls.is_empty() && stop == StopReason::WroteCall {
            wrote_calls += 1;
            deps.telemetry.emit(
                event(deps, cfg, "wrote_call_retry", Level::Warn).attr("step", breaker.steps()),
            );
            if wrote_calls >= WROTE_CALL_LIMIT {
                return Err(ModelError::Invalid(
                    "the model kept writing its tool calls out as text instead of making them"
                        .into(),
                )
                .into());
            }
            // A cut-off reply goes on from its cut, so these few words aren't kept between.
            if !continuing && !text.trim().is_empty() {
                history.push(message);
                if word_step && live {
                    let now = deps.clock.now_ms();
                    wait.iter_mut().for_each(|wait| wait.wrote(now));
                }
                let line = on_screen.then(|| {
                    step_line(fallback.as_ref().map(|(to, _)| to), cfg, &mut labelled_step)
                });
                dctx.observer.step_end(on_screen, line.flatten());
            }
            // The start of a cut one may still go out.
            if !continuing {
                answer_ended(crate::Reached::Nothing);
            }
            history.push(Message {
                wait,
                ..Message::user_text(WROTE_CALL_PROMPT)
            });
            commit_step(
                history,
                dctx.observer,
                dctx.commit_history,
                dctx.ownership_fence,
            )?;
            continue;
        }
        wrote_calls = 0;
        if calls.is_empty() {
            // Otherwise it wrote this before it read what they said since, so it writes it again.
            if !deps.cancel.reply_stands() {
                // The start of a cut one may still go out.
                if !continuing {
                    answer_ended(crate::Reached::Nothing);
                }
                continue;
            }
            // Explicit refusals have already ended the turn in the stream collector.
            let blank =
                text.trim().is_empty() && stop != StopReason::MaxTokens && !continuing && !wrote;
            // Out of tokens, it can't be asked again, so it fails here with its reason.
            let spent = usage.input_tokens + usage.output_tokens;
            let can_ask = !(must_answer && cfg.token_budget.is_some_and(|b| spent >= b));
            if blank && asks_again && can_ask {
                empty_retried = true;
                deps.telemetry.emit(
                    event(deps, cfg, "empty_end_turn_retry", Level::Warn)
                        .attr("step", breaker.steps()),
                );
                continue;
            }
            if blank && cfg.expects_result {
                return Err(TurnError::NoResult(stop));
            }
            // Only `rest` ends a chat's turn quietly. This fails instead, so a chat's turn is
            // recovered and a parent hears why its sub-agent said nothing.
            if blank && must_answer {
                return Err(ModelError::Invalid(format!(
                    "the model's reply was empty (it stopped with {stop:?})"
                ))
                .into());
            }
            if stop == StopReason::MaxTokens {
                let so_far = so_far.unwrap_or_default() + &text;
                let mut prompt = String::from(if text.trim().is_empty() {
                    // Thinking with nothing after it can't be sent back, so it isn't kept.
                    THOUGHT_ONLY_PROMPT
                } else {
                    history.push(message);
                    CONTINUE_PROMPT
                });
                if !so_far.trim().is_empty() {
                    let end = tail(&so_far);
                    prompt += &format!(
                        " Its last words are {end:?}. The reader already has those: start with the very next word, even in the middle of a line or sentence, and don't start that line again."
                    );
                }
                history.push(Message::user_text(&prompt));
                deps.telemetry.emit(
                    event(deps, cfg, "max_tokens_continuation", Level::Info)
                        .attr("step", breaker.steps()),
                );
                commit_step(
                    history,
                    dctx.observer,
                    dctx.commit_history,
                    dctx.ownership_fence,
                )?;
                // The same words again and again, or none, are no progress.
                if let Some(reason) = breaker.cut_off(&text) {
                    return Ok(loop_broken(deps, cfg, reason, *usage));
                }
                continue;
            }
            // Hand an unsent answer back, unless that is what it was just answering.
            let answered = mid_reply(history).1.last();
            let handed_back = answered.is_some_and(|m| m.text() == NOT_SENT);
            if wrote && !handed_back && steps_left && !crate::is_silent_reply(&text) {
                history.extend([message, Message::user_text(NOT_SENT)]);
                answer_ended(crate::Reached::Nothing);
                deps.telemetry
                    .emit(event(deps, cfg, "final_text_handed_back", Level::Info));
                commit_step(
                    history,
                    dctx.observer,
                    dctx.commit_history,
                    dctx.ownership_fence,
                )?;
                continue;
            }
            let mut text = text;
            let whole = so_far.clone().unwrap_or_default() + &text;
            if !wrote && !whole.trim().is_empty() && !crate::is_silent_reply(&whole) {
                first_word.record(deps, cfg, reached);
            }
            if let Some((to, _)) = &fallback
                && !wrote
                && !crate::is_silent_reply(&whole)
            {
                let label = format!("\n\n{}", to.label());
                if let Some(cb) = dctx.observer.on_delta.as_deref_mut() {
                    cb(&label);
                }
                if text.trim().is_empty() {
                    message
                        .content
                        .retain(|b| !matches!(b, ContentBlock::Text { .. }));
                }
                message.content.push(ContentBlock::text(label.clone()));
                text += &label;
            }
            history.push(message);
            commit_step(
                history,
                dctx.observer,
                dctx.commit_history,
                dctx.ownership_fence,
            )?;
            let text = so_far.unwrap_or_default() + &text;
            answer_ended(if wrote || crate::is_silent_reply(&text) {
                crate::Reached::Nothing
            } else {
                crate::Reached::Text
            });
            return Ok(TurnOutcome::Completed {
                text,
                steps: breaker.steps(),
                usage: *usage,
            });
        }
        let said = continuing || on_screen && !silent && !text.trim().is_empty();
        history.push(message);
        if let Some(w) = &cfg.waiting
            && w.streams
            && dctx.observer.on_delta.is_some()
            && !no_word
            && !silent
            && !text.trim().is_empty()
        {
            wait.iter_mut().for_each(|w| w.wrote(deps.clock.now_ms()));
        }
        // Saved before any call runs. A resumed approval saves under its own fence instead.
        if dctx.ownership_fence.is_none() {
            commit_step(history, dctx.observer, dctx.commit_history, None)?;
        }
        let line =
            said.then(|| step_line(fallback.as_ref().map(|(to, _)| to), cfg, &mut labelled_step));
        dctx.observer.step_end(said, line.flatten());
        let assistant_message_index = history.len() - 1;
        let assistant_message_id = history.last().and_then(|m| m.id.as_deref());
        // Handed back once, so an agent that writes a note beside every `rest` still ends its turn.
        let words = so_far.unwrap_or_default() + &text;
        let unsent = cfg.waiting.is_some()
            && !shown
            && !words.trim().is_empty()
            && !crate::is_silent_reply(&words)
            && !words_handed_back
            && steps_left;
        let to_them = |call: &ToolCall| cfg.waiting.as_ref().is_some_and(|w| w.reaches_them(call));
        // A word of its own beside its work, which would say the same again.
        let results = match calls.as_slice() {
            [word, work @ ..]
                if promised
                    && to_them(word)
                    && work
                        .iter()
                        .any(|call| call.name != "rest" && !to_them(call)) =>
            {
                vec![skip(word, TOLD_ALREADY)]
            }
            _ => Vec::new(),
        };
        let batch = CallBatch {
            calls: &calls,
            history,
            turn_start: dctx.turn_start,
            start: results.len(),
            results,
            refused_picture_ids: &dctx.refused_picture_ids,
            forced: None,
            turn_clock: dctx.turn_clock.as_ref(),
            assistant_message: history.last(),
            assistant_message_id,
            assistant_message_index: Some(assistant_message_index),
            predecessor_id: dctx.predecessor_id,
            predecessor_disposition: dctx.predecessor_disposition,
            ownership_fence: dctx.ownership_fence,
            unsent,
            no_word,
            wrote,
            ahead: ahead.map(Ahead::all).unwrap_or_default().into(),
        };
        deps.cancel.set_unheard(waits_for_word(cfg, wait.as_ref()));
        let calls_began = Instant::now();
        let mut ran = process_calls(deps, cfg, batch, &mut breaker, Some(&mut *dctx.observer)).step;
        timer.calls = Some((calls_began.elapsed(), calls.len()));
        let results = match &ran {
            Step::Done(results)
            | Step::Rested(results)
            | Step::Steered(results)
            | Step::Broken(_, results)
            | Step::Cancelled(results) => results.as_slice(),
            Step::Suspended(cp, _) => &cp.completed,
            Step::OwnershipLost(_) => &[],
        };
        let sent = (cfg.waiting.as_ref()).is_some_and(|w| spoke_to(w, &calls, results));
        // With another call beside the word, what comes next builds on its result.
        kept = first.filter(|_| more && calls.len() == 1 && to_them(&calls[0]));
        if sent {
            first_word.record(deps, cfg, reached);
            kept = kept.map(Running::promise);
        }
        answer_ended(if sent {
            crate::Reached::Message
        } else {
            crate::Reached::Nothing
        });
        if let (Step::Done(results), Some(brings), Some(w)) = (&mut ran, &cfg.brings, &cfg.waiting)
            && bring(brings.as_ref(), w, &calls, results, deps.cancel)
            && let Some(mut first) = kept.take()
        {
            // It was asked before there was this to read.
            first.let_go("first_request_let_go_more_to_read");
            still_owed = true;
        }
        match ran {
            Step::Rested(results) => {
                history.push(Message::user(results));
                commit_step(
                    history,
                    dctx.observer,
                    dctx.commit_history,
                    dctx.ownership_fence,
                )?;
                return Ok(TurnOutcome::Completed {
                    text: crate::SILENT_REPLY.into(),
                    steps: breaker.steps(),
                    usage: *usage,
                });
            }
            Step::Done(mut results) | Step::Steered(mut results) => {
                ran_tool = true;
                words_handed_back |= unsent && results.iter().any(says_unsent);
                if let (Some(w), Some(wait)) = (&cfg.waiting, &mut wait) {
                    let now = deps.clock.now_ms();
                    if sent {
                        wait.wrote(now);
                        wrote = true;
                    }
                    results.extend(w.line(now, wait, wrote).map(ContentBlock::text));
                }
                results.extend(go_on(&calls));
                history.push(Message {
                    wait,
                    ..Message::user(results)
                });
                commit_step(
                    history,
                    dctx.observer,
                    dctx.commit_history,
                    dctx.ownership_fence,
                )?;
            }
            Step::Suspended(cp, succ_generation) => {
                // A top-level turn saved the tool-call message before the batch ran. When resuming
                // a predecessor under an ownership fence, the caller commits under a
                // dual-checkpoint heartbeat covering BOTH predecessor A and held successor B
                // before atomically retiring A and clearing B's `pending_hold`.
                dctx.suspended_successor_generation = succ_generation;
                return Ok(TurnOutcome::AwaitingApproval(cp));
            }
            Step::Broken(reason, results) => {
                history.push(Message::user(results));
                commit_step(
                    history,
                    dctx.observer,
                    dctx.commit_history,
                    dctx.ownership_fence,
                )?;
                return Ok(loop_broken(deps, cfg, reason, *usage));
            }
            Step::Cancelled(results) => {
                if let Some(fence) = dctx.ownership_fence
                    && fence.is_lost()
                {
                    return Err(fence.lost_error());
                }
                history.push(Message::user(results));
                commit_step(
                    history,
                    dctx.observer,
                    dctx.commit_history,
                    dctx.ownership_fence,
                )?;
                return Ok(TurnOutcome::Cancelled);
            }
            Step::OwnershipLost(err) => return Err(err),
        }
    }
}

/// The request for a first word, while the turn goes on beside it.
struct Word {
    running: Running,
    /// What was asked, which the turn may have gone on from since.
    request: ModelRequest,
    /// When it is given up on for not having begun ([`Waiting::word_late`]).
    late_at: Option<Instant>,
    /// Whether the turn has taken a step since it was asked.
    stepped: bool,
    ends: EndsWith,
}

impl Word {
    fn is_all_there(&mut self) -> bool {
        self.running.look();
        self.running.is_all_there()
    }
}

/// What the turn does next, with a word and its own request both on their way.
enum Met {
    /// It reads the word.
    Word,
    /// It goes on with its own request, and the word stays on its way.
    Step,
    /// It goes on without the word, for now.
    NoWord,
    /// It goes on without one.
    Late,
}

/// Where a word and the turn's own request meet. Whichever lets the turn go on first is next, and
/// only the turn decides that, so they never speak at once.
struct Meeting<'a, 'scope, 'env> {
    deps: &'scope TurnDeps<'scope>,
    requests: &'scope std::thread::Scope<'scope, 'env>,
    cfg: &'a TurnConfig,
    history: &'a [Message],
    bell: &'a Bell,
    /// Whether what the turn says waits until they can't have written meanwhile.
    held: bool,
    /// Whether they read its text as it is written.
    live: bool,
    unheard: bool,
}

impl Meeting<'_, '_, '_> {
    fn meet(&self, word: &mut Word, mut first: Option<&mut Running>) -> Met {
        let _open = self.deps.cancel.alive_while(Alive::ModelOpen);
        loop {
            // The word last: it may no longer begin once the other has reached them.
            if let Some(first) = first.as_deref_mut() {
                first.look();
            }
            word.running.look();
            if word.running.lands(self.live) {
                return Met::Word;
            }
            let asked = word.running.cancel();
            if asked.is_cancelled() {
                return Met::NoWord;
            }
            let mut until = None;
            let mut may_be_late = asked.is_silent();
            if let Some(first) = first.as_deref_mut().filter(|_| !self.held) {
                // Nobody has seen any of the word yet.
                if asked.first_reaches_them() {
                    return Met::NoWord;
                }
                if let Some(ended) = first.ended() {
                    may_be_late = true;
                    match self.may_go_on(first) {
                        GoesOn::Now => return Met::Step,
                        GoesOn::WithTheWord => {}
                        // Its provider has begun on the word, so that is likely here in a moment.
                        // It may take what they wait for a word, and not more: after that it is
                        // asked for again, beside the turn's next request.
                        GoesOn::NotBeside => {
                            let within = self.cfg.waiting.as_ref().and_then(|w| w.word_within);
                            let by = ended + within.unwrap_or_default();
                            if asked.first_byte().is_none() || Instant::now() >= by {
                                return Met::NoWord;
                            }
                            until = Some(by);
                        }
                    }
                }
            }
            if let Some(late_at) = word.late_at.filter(|_| may_be_late) {
                if Instant::now() >= late_at {
                    return Met::Late;
                }
                until = Some(until.map_or(late_at, |until| late_at.min(until)));
            }
            self.bell.wait(until);
        }
    }

    /// Whether the turn may go on with `first`, which has ended, while the word is on its way. Its
    /// look-ups are made at once: if the word turns out to be the answer, they were for nothing and
    /// did no harm. Anything else it calls may not be undone.
    fn may_go_on(&self, first: &mut Running) -> GoesOn {
        if let Some(ahead) = &mut first.ahead {
            let (made, over) = ahead.look();
            // Asking somebody for an approval ends the turn's run, and with it the word.
            let asks = (made.iter()).any(|early| matches!(early.gate, Gate::Approval(_)));
            return match over && !asks {
                true => GoesOn::Now,
                false => GoesOn::WithTheWord,
            };
        }
        let said = first.said();
        let Some((said, calls)) = said.and_then(|m| message_tool_calls(&m).ok().map(|c| (m, c)))
        else {
            return GoesOn::WithTheWord;
        };
        if calls.iter().any(|call| call.name == "rest") {
            return GoesOn::WithTheWord;
        }
        let tools = self.deps.tools.descriptors();
        let looks = |call: &ToolCall| {
            let tool = tools.iter().find(|tool| tool.name == call.name);
            tool.is_some_and(|tool| tool.for_nothing && !self.must_wait(tool, call))
        };
        if !calls.iter().all(looks) {
            return GoesOn::NotBeside;
        }
        self.deps.cancel.set_unheard(self.unheard);
        first.ahead = Some(self.look_ahead(said, calls));
        GoesOn::WithTheWord
    }

    /// Whether something must be read before `call` is made, which [`process_calls`] then sees to. A
    /// web search only looks, but what it asks leaves the machine.
    fn must_wait(&self, tool: &ToolDescriptor, call: &ToolCall) -> bool {
        let remind = || {
            let seen: Vec<_> = self.history.iter().flat_map(|m| &m.content).collect();
            let remind = self.cfg.remind.as_ref();
            remind.is_some_and(|remind| remind.applies(call, &seen))
        };
        news_before(self.deps.cancel, tool, call) || tool.yields_to_warning(&call.input) && remind()
    }

    /// Makes the `calls` in `said` on a thread of their own. Whatever doesn't come back is made by
    /// the turn itself, later.
    fn look_ahead(&self, said: Message, calls: Vec<ToolCall>) -> Ahead {
        let deps = self.deps;
        let own = deps.cancel.child();
        let (out, found) = Out::new(self.bell.ringer());
        let ahead = Ahead::new(own.clone(), found);
        let (cfg, turn, told) = (self.cfg.clone(), Turn::current(), deps.cancel);
        let work = move || {
            let _turn = Turn::enter(turn);
            let deps = TurnDeps {
                cancel: &own,
                ..*deps
            };
            let made = crate::panics::catch(|| {
                own.next_reply();
                if let Some(message) = &cfg.message {
                    own.answers(Arc::clone(message));
                }
                let descriptors = deps.tools.descriptors();
                let mut results = Vec::new();
                for calls in calls.chunks(cfg.max_parallel_reads.max(1)) {
                    own.wait_while_paused();
                    let news = |call: &ToolCall| {
                        let tool = descriptors.iter().find(|tool| tool.name == call.name);
                        tool.is_some_and(|tool| news_before(told, tool, call))
                    };
                    if own.is_paused() || own.is_cancelled() || calls.iter().any(news) {
                        return;
                    }
                    let (mut group, mut approval) = (Vec::new(), None);
                    for call in calls {
                        match preflight(&deps, &cfg, &descriptors, call) {
                            Gate::Ready(prepared) => group.push(prepared),
                            gate @ Gate::Approval(_) => {
                                approval = Some((call, gate));
                                break;
                            }
                        }
                    }
                    let room = room_bytes(&deps, Some(&said), &results);
                    let Ok(ran) = execute_group(&deps, &cfg, &group, room, None) else {
                        return;
                    };
                    results.extend(ran.iter().filter_map(|(out, _)| {
                        let out = out.clone()?;
                        let (content, media) = (out.content, out.media);
                        Some(ContentBlock::tool_result_with_media(
                            "", content, false, media,
                        ))
                    }));
                    for ((call, prepared), ran) in calls.iter().zip(group).zip(ran) {
                        out.send(Early {
                            call: call.clone(),
                            gate: Gate::Ready(prepared),
                            ran,
                        });
                    }
                    if let Some((call, gate)) = approval {
                        let (call, ran) = (call.clone(), Ran::default());
                        return out.send(Early { call, gate, ran });
                    }
                }
            });
            if let Err(why) = made {
                deps.telemetry.emit(
                    event(&deps, &cfg, "look_ahead_panicked", Level::Warn).attr("error", why),
                );
            }
        };
        let helper = std::thread::Builder::new().name("ouro-tool".into());
        let _ = helper.spawn_scoped(self.requests, work);
        ahead
    }
}

/// Whether the turn has something to read before it makes `call`.
fn news_before(cancel: &CancelToken, tool: &ToolDescriptor, call: &ToolCall) -> bool {
    tool.yields_to_warning(&call.input) && (cancel.has_unread_words() || cancel.holds_changes())
}

/// Whether the turn may go on with what its own request came to, before the word is there.
enum GoesOn {
    Now,
    /// Once the word is there, or given up on.
    WithTheWord,
    /// The same, but it doesn't wait long for that.
    NotBeside,
}

/// A look-up made before the turn went on with the answer that asks for it: what its hook and the
/// policy said, and what came back.
pub(crate) struct Early {
    call: ToolCall,
    gate: Gate,
    ran: Ran,
}

/// Whether they read the turn's text as it is written: in a chat that shows that, where the message
/// that opened the turn is.
fn streams_here(cfg: &TurnConfig, wait: Option<&Wait>) -> bool {
    (cfg.waiting.as_ref()).is_some_and(|w| w.streams && w.thread.as_deref() == w.thread_now(wait))
}

/// Cancels this request once the turn is done with it.
struct EndsWith(CancelToken);

impl Drop for EndsWith {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Something hung while there was something to read, for the `times`th time in a row.
fn gives_up_on_a_hung_request(deps: &TurnDeps, cfg: &TurnConfig, times: &mut u32) {
    *times += 1;
    let silent = event(deps, cfg, "hung_request_let_go", Level::Info);
    deps.telemetry.emit(silent.attr("times", *times));
}

/// Whether a request ended with `error` and the turn `goes_on` without it: the one a word was asked
/// for beside answers instead, or the turn asks again with what they wrote. A model that blocked it
/// hands the turn on to another.
fn no_word_came(error: &ModelError, goes_on: bool) -> bool {
    goes_on && !matches!(error, ModelError::RefusedForNow { .. })
}

/// How many times a turn asks for a word before it leaves one message without it. Chosen by the
/// agent on #4434, 2026-12-31: a second time in case the send failed, and no more, so the work
/// still gets done. A guess.
const WORD_TRIES: u32 = 2;

/// The first word a turn owes the person who waits on it ([`Waiting::word_within`]).
#[derive(Default)]
struct FirstWord {
    /// When it is due, while they wait for it.
    due: Option<Instant>,
    /// The agent's last word to them when that was set.
    after: Option<u64>,
    tries: u32,
    /// Whether a request has had its own time to answer since it became due. A slow tool can use
    /// up the time, and what the model says next is then likely the answer.
    had_request: bool,
    /// Whether the last request was let go because it became due, or because they wrote.
    let_go: bool,
    /// The effort the agent chose for the step that the word went before.
    held: Option<crate::exec::Effort>,
    /// Whether a word is on record as due, and not yet how that ended.
    on_record: bool,
    /// The requests that went on beside a word, until what became of them is put down. That writes
    /// to the database, so like [`StepTimer`] it waits until the step is over.
    beside: Vec<Arc<Became>>,
    /// The rows of words that never came, which wait for the same reason.
    unsaid: Vec<TelemetryEvent>,
}

impl FirstWord {
    /// What became of those requests, which are over.
    fn record_beside(&mut self, deps: &TurnDeps, cfg: &TurnConfig) {
        for row in self.unsaid.drain(..) {
            deps.telemetry.emit(row);
        }
        for became in self.beside.drain(..) {
            for (what, at) in became.rows() {
                record_at(deps, cfg, what, at);
            }
        }
    }

    /// A word is asked for. Asked again, it is still the same one.
    fn asks(&mut self, deps: &TurnDeps, cfg: &TurnConfig) {
        if !self.on_record {
            self.on_record = true;
            record_at(deps, cfg, "first_word_due", Instant::now());
        }
    }

    /// What a request for it used, and how long that waited for its `first_byte`.
    fn came(&self, deps: &TurnDeps, cfg: &TurnConfig, used: &Usage, first_byte: Option<Duration>) {
        let row = Self::row(deps, cfg, first_byte)
            .attr("input_tokens", used.input_tokens)
            .attr("cache_read_tokens", used.cache_read_tokens)
            .attr("cache_write_tokens", used.cache_write_tokens);
        deps.telemetry.emit(row);
    }

    fn row(deps: &TurnDeps, cfg: &TurnConfig, first_byte: Option<Duration>) -> TelemetryEvent {
        let row =
            event(deps, cfg, WORD_REQUEST, Level::Info).attr("turn_id", deps.cancel.turn_id());
        match first_byte {
            Some(waited) => row.attr("first_byte_ms", ms(waited)),
            None => row,
        }
    }

    /// The request for it, `asked`, ended without one. It counts as a try if it failed or hung, and
    /// not if it was let go for what the other request says, that one's second try or being late, or
    /// unless it `may_count`, as when another model takes over.
    fn never_came(
        &mut self,
        deps: &TurnDeps,
        cfg: &TurnConfig,
        asked: &CancelToken,
        may_count: bool,
    ) {
        // Its end cancels it too, so that doesn't tell: one that failed was taken before.
        let let_go = asked.was_let_go() != Some(false) || deps.cancel.is_cancelled();
        if may_count && (!let_go || asked.hung()) {
            self.asked(&[]);
        }
        let how = if let_go {
            "let_go_after_ms"
        } else {
            "failed_after_ms"
        };
        let row = Self::row(deps, cfg, asked.first_byte());
        self.unsaid.push(row.attr(how, asked.ran().map(ms)));
    }

    /// The turn goes on without this `word`, which nobody has seen.
    fn goes_without(&mut self, deps: &TurnDeps, cfg: &TurnConfig, word: &Word) {
        let asked = word.running.cancel();
        asked.give_up();
        self.never_came(deps, cfg, asked, true);
    }

    /// How that `ended`: whose words reached them, if any did.
    fn record(&mut self, deps: &TurnDeps, cfg: &TurnConfig, ended: &str) {
        if std::mem::take(&mut self.on_record) {
            record_at(deps, cfg, ended, Instant::now());
        }
    }

    /// When the word is due, if one is owed and the turn `may_ask` for it now. Counted from the
    /// first request after they wrote, which they had then `waited` for. A message that comes after
    /// a word is owed its own.
    fn due(
        &mut self,
        w: Option<&Waiting>,
        wait: Option<&Wait>,
        may_ask: bool,
        waited: Duration,
    ) -> Option<Instant> {
        let within = w.filter(|w| w.who.is_some())?.word_within?;
        let wait = wait?;
        if wait.replied {
            return None;
        }
        if self.after != wait.last_word_ms {
            (self.due, self.tries, self.after) = (None, 0, wait.last_word_ms);
            self.had_request = false;
        }
        if !may_ask && !waited.is_zero() {
            // Set at the next request that may ask, from how long they have waited by then.
            return None;
        }
        let now = Instant::now();
        let overdue = self.due.is_some_and(|due| now >= due);
        if overdue && may_ask && self.tries == 0 && !self.had_request {
            self.had_request = true;
            self.due = Some(now + within);
        }
        let first = || now + within.saturating_sub(waited);
        let due = *self.due.get_or_insert_with(first);
        (may_ask && self.tries < WORD_TRIES).then_some(due)
    }

    /// Whether the word may be asked for with no request beside it. One that was already due for
    /// somebody who had `waited` when they were first read is asked for beside the request that
    /// answers them.
    fn comes_alone(&self, waited: Duration) -> bool {
        waited.is_zero() || self.had_request || self.tries > 0
    }

    /// The effort of the next step, when it isn't the lane's. A word is asked for at the same one,
    /// since a provider's prompt cache is lost at another (measured on #6564), and the step it went
    /// before still gets what the agent `chose` for it.
    fn effort(
        &mut self,
        chosen: Option<crate::exec::Effort>,
        word_step: bool,
    ) -> Option<crate::exec::Effort> {
        let next = self.held.take().or(chosen);
        if word_step {
            self.held = next;
        }
        next
    }

    /// The turn asked for the word, and the model made `calls` with it.
    fn asked(&mut self, calls: &[ToolCall]) {
        self.tries += 1;
        if calls.iter().any(|c| c.name == crate::effort::SET_EFFORT) {
            self.held = None;
        }
    }
}

#[cfg(test)]
mod claim_owner_tests {
    use super::*;

    #[test]
    fn a_claim_belongs_to_the_process_that_made_it_and_not_to_a_later_one_with_its_number() {
        #[cfg(unix)]
        let (program, args) = ("sleep", &["60"][..]);
        #[cfg(windows)]
        let (program, args) = ("ping", &["-n", "60", "127.0.0.1"][..]);
        let mut owner = std::process::Command::new(program)
            .args(args)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = process_start(owner.id()).unwrap();
        for (claim, live) in [
            (format!("claim-1-aa@{started}"), true),
            ("claim-1-aa@another time".into(), false),
            // Made where a process's start can't be read.
            ("claim-1-aa@".into(), true),
            // Made by a version that didn't save it.
            ("claim-1-aa".into(), true),
        ] {
            let (pid, host) = (owner.id(), local_host_id());
            for now in [999, 1_000] {
                let said =
                    is_execution_owner_live(pid, host, &claim, 1_000, now, host, &is_os_pid_alive);
                assert_eq!(said, live, "{claim} at {now}");
            }
        }
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert_eq!(process_start(owner.id()), None);
    }

    #[test]
    fn a_claim_names_when_its_process_started() {
        let started = process_start(std::process::id()).unwrap();
        let claim = next_claim_id(&crate::OsRng);
        assert!(claim.ends_with(&format!("@{started}")), "{claim}");
    }
}

#[cfg(test)]
mod first_word_tests {
    use super::*;

    #[test]
    fn a_word_that_came_leaves_the_next_message_its_whole_time() {
        let waiting = Waiting {
            who: Some("Ari".into()),
            word_within: Some(Duration::from_secs(6)),
            ..Waiting::default()
        };
        let mut word = FirstWord::default();
        let mut wait = waiting.wait;
        let first = word.due(Some(&waiting), Some(&wait), true, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(2));
        // They have waited since the first of two messages.
        wait.read(1_000);
        assert_eq!(
            word.due(Some(&waiting), Some(&wait), true, Duration::ZERO),
            first
        );
        // Both came during one step, so the turn first looks when they wait again.
        wait.wrote(2_000);
        wait.read(3_000);
        assert!(word.due(Some(&waiting), Some(&wait), true, Duration::ZERO) > first);
    }

    /// The turn was asked first whether what it had begun to say still goes.
    #[test]
    fn who_wrote_over_what_it_was_saying_is_owed_a_word_from_when_they_wrote() {
        let within = Duration::from_secs(6);
        let waiting = Waiting {
            who: Some("Ari".into()),
            word_within: Some(within),
            ..Waiting::default()
        };
        let wait = waiting.wait;
        let mut word = FirstWord::default();
        let mut due = |may_ask, waited| word.due(Some(&waiting), Some(&wait), may_ask, waited);
        assert_eq!(due(false, Duration::from_secs(1)), None);
        assert!(due(true, Duration::from_secs(5)).unwrap() <= Instant::now() + within / 6);
    }

    /// What follows a slow tool is likely the answer, so it gets its chance before a word is asked
    /// for.
    #[test]
    fn after_a_slow_tool_the_next_request_has_its_own_time_once() {
        let waiting = Waiting {
            who: Some("Ari".into()),
            word_within: Some(Duration::from_secs(600)),
            ..Waiting::default()
        };
        let wait = waiting.wait;
        let mut word = FirstWord::default();
        word.due(Some(&waiting), Some(&wait), true, Duration::ZERO);
        let used_up = Some(Instant::now());
        word.due = used_up;
        assert!(word.due(Some(&waiting), Some(&wait), true, Duration::ZERO) > used_up);
        word.due = used_up;
        assert_eq!(
            word.due(Some(&waiting), Some(&wait), true, Duration::ZERO),
            used_up
        );
    }
}

/// Makes the text of `message` the `send_message` call `input`, ahead of its other calls.
fn send_text(message: &mut Message, input: serde_json::Value, id: String) {
    let blocks = &mut message.content;
    blocks.retain(|b| !matches!(b, ContentBlock::Text { .. }));
    let first = blocks
        .iter()
        .position(|b| matches!(b, ContentBlock::ToolUse { .. }));
    let send = ContentBlock::tool_use(id, "send_message", input);
    blocks.insert(first.unwrap_or(blocks.len()), send);
}

/// Who answers after `err`. A block names them itself. When `err` came from a model asked in a
/// blocked one's place, it is the next one, or nobody, and then what stands is the block. One that
/// stood in before the turn stopped and can't be asked now gives way to the agent's own model, which
/// isn't told what came before, so not once they may have seen the start of its answer. Any other
/// error stays what it is.
fn after_a_stand_in(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    fallback: &mut StandIn,
    request: &ModelRequest,
    err: ModelError,
    cut_start: bool,
    before: impl Fn(bool) -> String,
) -> Result<(), TurnError> {
    if let ModelError::RefusedForNow {
        category,
        fallback: to,
    } = err
    {
        return take_over(deps, cfg, fallback, category, *to, before(cut_start));
    }
    let err = model_failed(deps, cfg, request, err);
    let Some((to, blocked)) = fallback.clone() else {
        return Err(err.into());
    };
    if blocked.restored && !cut_start && err.passes_over_a_stand_in() {
        *fallback = None;
        return Ok(());
    }
    let category = blocked.category;
    if !request.is_handed_over() || !err.passes_over_a_stand_in() {
        return Err(err.into());
    }
    let (tried, next) = to.passed_over();
    deps.cancel.set_models_tried(tried);
    match next {
        Some(next) => take_over(deps, cfg, fallback, category, next, before(cut_start)),
        None => Err(ModelError::Refused(category.into()).into()),
    }
}

/// Has `request` answered by whoever stands in, if anyone does, and tells them so after `system`.
fn hand_over(request: &mut ModelRequest, system: &[SystemBlock], stand_in: &StandIn) {
    request.system = system.to_vec();
    request.fallback = stand_in.as_ref().map(|(to, _)| to.clone());
    if let Some((to, blocked)) = stand_in {
        append_uncached_system_note(&mut request.system, to.note(&blocked.before));
    }
}

/// Hands the rest of a turn whose model was blocked to `to`, also when it goes on after an approval
/// or a restart ([`still_stands_in`]). It is told so in the request, with what came `before`.
fn take_over(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    fallback: &mut StandIn,
    category: String,
    to: crate::exec::ModelFallback,
    before: String,
) -> Result<(), TurnError> {
    // Each model is asked once, so this ends.
    if (fallback.as_ref()).is_some_and(|(last, _)| !to.comes_after(last)) {
        return Err(ModelError::Refused(category.into()).into());
    }
    let now = event(deps, cfg, "refusal_fallback", Level::Warn);
    let at_ms = (fallback.as_ref()).map_or(now.ts_ms, |(_, first)| first.at_ms);
    deps.telemetry.emit(
        now.attr("from", to.from.as_str())
            .attr("to", to.to.as_str())
            .attr("category", category.as_str()),
    );
    let blocked = Blocked {
        category,
        at_ms,
        before,
        restored: false,
    };
    *fallback = Some((to, blocked));
    Ok(())
}

/// The line that ends a step shown as it is written, when a stand-in wrote it. Where each step is a
/// message of its own, each has it. Where they make up one reply, only the first has, and its end.
fn step_line(
    stand_in: Option<&crate::exec::ModelFallback>,
    cfg: &TurnConfig,
    last: &mut String,
) -> Option<String> {
    let label = stand_in?.label();
    let new = std::mem::replace(last, label.clone()) != label;
    (cfg.steps_are_messages || new).then_some(label)
}

/// Ends every message that `message` sends with `label`, when a stand-in wrote it, and drops any
/// that the model wrote there itself. Each message is read by itself, so a second one without the
/// line would look like the usual model's.
fn label_sends(message: &mut Message, label: Option<&str>) {
    for block in &mut message.content {
        let ContentBlock::ToolUse { name, input, .. } = block else {
            continue;
        };
        if name != "send_message" {
            continue;
        }
        let said = crate::copied_label::without(input["text"].as_str().unwrap_or_default());
        // One that says nothing is turned away, and stays that way.
        let files = (input["attachments"].as_array()).is_some_and(|files| !files.is_empty());
        let says = !said.trim().is_empty()
            || (files
                && matches!(
                    &input["text"],
                    serde_json::Value::Null | serde_json::Value::String(_)
                ));
        if says && let Some(label) = label {
            input["text"] = format!("{said}\n\n{label}").trim_start().into();
        } else if input["text"].as_str().is_some_and(|text| text != said) {
            input["text"] = said.to_string().into();
        }
    }
}

/// A model call's failure as the turn's. A prompt that was too long is logged with its largest
/// parts, which the error names too.
fn model_failed(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    request: &ModelRequest,
    err: ModelError,
) -> ModelError {
    let err = request.explain_overflow(&request.messages, err);
    if matches!(err, ModelError::ContextOverflow(_)) {
        deps.telemetry
            .emit(event(deps, cfg, "context_overflow", Level::Warn).attr("error", err.to_string()));
    }
    err
}

fn loop_broken(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    reason: BreakReason,
    usage: Usage,
) -> TurnOutcome {
    deps.telemetry
        .emit(event(deps, cfg, "loop_broken", Level::Warn).attr("reason", reason.to_string()));
    TurnOutcome::LoopBroken { reason, usage }
}

/// The reply a saved turn ended with ([`crate::SILENT_REPLY`] when it rested), or `None` when
/// `turn`, the messages it added to history, stops before the end.
pub fn finished_reply(turn: &[Message]) -> Option<String> {
    let mut said = turn.iter().rev().filter(|m| !m.proactive_outbound);
    let last = said.next()?;
    if last.role == Role::User {
        let rested = paired_results(said.next()?, &last.content)
            .into_iter()
            .any(|pair| {
                matches!(
                    pair,
                    (
                        "rest",
                        Some(ContentBlock::ToolResult {
                            is_error: false,
                            ..
                        })
                    )
                )
            });
        return rested.then(|| crate::SILENT_REPLY.into());
    }
    if last.has_tool_use() {
        return None;
    }
    let before = turn.iter().rposition(|m| !m.proactive_outbound)?;
    Some(match mid_reply(&turn[..before]).0 {
        // How a step that had nothing more to say is saved.
        Some(so_far) if last.text() == crate::SILENT_REPLY => so_far,
        so_far => so_far.unwrap_or_default() + &last.text(),
    })
}

/// The reply `history` ends in the middle of, if the output token limit cut one, and the
/// messages before it. Guidance and news may share a message with the harness's prompt.
pub(crate) fn mid_reply(mut history: &[Message]) -> (Option<String>, &[Message]) {
    let mut reply: Option<String> = None;
    while let Some((last, before)) = history.split_last() {
        let asks = |prompt: &str| {
            let says = |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if text.starts_with(prompt));
            last.role == Role::User && last.content.iter().any(says)
        };
        history = match before.split_last() {
            Some((cut, before)) if asks(CONTINUE_PROMPT) => {
                reply = Some(cut.text() + &reply.unwrap_or_default());
                before
            }
            _ if last.proactive_outbound
                || asks(THOUGHT_ONLY_PROMPT)
                || asks(WROTE_CALL_PROMPT)
                || asks(GO_ON)
                || asks(LET_GO) =>
            {
                before
            }
            _ => break,
        };
    }
    (reply, history)
}

/// Says of the cut reply `history` ends in, if any, that nobody has seen it, where it asked for the
/// rest.
fn disown_cut_reply(history: &mut [Message]) {
    if mid_reply(history).0.is_none() {
        return;
    }
    let prompts = [CONTINUE_PROMPT, THOUGHT_ONLY_PROMPT];
    let blocks = history.iter_mut().rev().flat_map(|m| &mut m.content);
    let asks = |b: &&mut ContentBlock| matches!(b, ContentBlock::Text { text, .. } if prompts.iter().any(|p| text.starts_with(p)));
    if let Some(asked) = { blocks }.find(asks) {
        *asked = ContentBlock::text(crate::waiting::OVERTAKEN);
    }
}

/// The line and the sentence a cut reply stopped in. A model asked to go on often starts one of
/// them again. A single word is left out: going on may rightly begin with the same one.
fn unfinished(so_far: &str) -> impl Iterator<Item = &str> {
    let line = so_far.rsplit('\n').next().unwrap_or_default();
    let sentence = line.rsplit(". ").next().unwrap_or_default();
    [line, sentence]
        .into_iter()
        .filter(|part| part.trim().contains(' '))
}

/// Whether `text`, the start of a continuation, may still turn out to start that part again.
fn may_restart(so_far: &str, text: &str) -> bool {
    unfinished(so_far)
        .any(|part| part.len() > text.trim_start().len() && part.starts_with(text.trim_start()))
}

/// A continuation's `text` without the part of the reply it started again word for word.
fn without_restart<'a>(so_far: Option<&str>, text: &'a str) -> &'a str {
    so_far
        .and_then(|so_far| unfinished(so_far).find_map(|part| text.trim_start().strip_prefix(part)))
        .unwrap_or(text)
}

/// Whether one person waits on the turn and has had no word since they wrote.
fn waits_for_word(cfg: &TurnConfig, wait: Option<&Wait>) -> bool {
    let someone = cfg.waiting.as_ref().is_some_and(|w| w.who.is_some());
    someone && wait.is_some_and(|w| !w.replied)
}

/// Whether a call in this batch delivered a message to the waiting person.
fn spoke_to(w: &Waiting, calls: &[ToolCall], results: &[ContentBlock]) -> bool {
    calls.iter().filter(|c| w.reaches_them(c)).any(|c| {
        results.iter().any(|r| {
            matches!(r, ContentBlock::ToolResult { tool_use_id, is_error, .. }
                if *tool_use_id == c.id && !is_error)
        })
    })
}

/// Has the first of `results` that is of a message to them bring what there is to read. Whether it
/// did.
fn bring(
    brings: &dyn Brings,
    w: &Waiting,
    calls: &[ToolCall],
    results: &mut [ContentBlock],
    cancel: &CancelToken,
) -> bool {
    let to_them = |id: &str| calls.iter().any(|c| c.id == id && w.reaches_them(c));
    let sent = results.iter_mut().find_map(|result| match result {
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error: false,
            ..
        } if to_them(tool_use_id) => Some(content),
        _ => None,
    });
    let Some(content) = sent else {
        return false;
    };
    let Some(more) = brings.with(content, cancel) else {
        return false;
    };
    *content = more;
    true
}

/// Whether the last batch in `history`, an approved call's among them, wrote to them.
fn just_spoke_to(w: &Waiting, history: &[Message]) -> bool {
    let [.., asked, answered] = history else {
        return false;
    };
    let calls = asked.tool_uses().into_iter();
    let calls: Vec<ToolCall> = calls
        .map(|(id, name, input)| ToolCall {
            id: id.into(),
            name: name.into(),
            input: input.clone(),
        })
        .collect();
    spoke_to(w, &calls, &answered.content)
}

enum Step {
    Done(Vec<ContentBlock>),
    Rested(Vec<ContentBlock>),
    /// Guidance arrived before a consequential call ran; that call and the ones after it were
    /// skipped so the model can re-plan with the guidance.
    Steered(Vec<ContentBlock>),
    Suspended(Box<ApprovalCheckpoint>, Option<u64>),
    Broken(BreakReason, Vec<ContentBlock>),
    Cancelled(Vec<ContentBlock>),
    OwnershipLost(TurnError),
}

/// [`CUT_CALL_PROMPT`], when one of `calls` was cut.
fn go_on(calls: &[ToolCall]) -> Option<ContentBlock> {
    let cut = calls.iter().any(|c| cut_off_call(&c.input).is_some());
    cut.then(|| ContentBlock::text(CUT_CALL_PROMPT))
}

/// Why a `rest` beside other calls didn't end the turn: there is something the agent hasn't seen.
const NOT_RESTED: &str = "a call beside this one failed or waited for an approval, or a message came \
                          while they ran, so the turn goes on and you can read it. Call rest again \
                          to end it";

/// Why a `rest` beside a message didn't end the turn: the message brought back something to read.
const MORE_TO_READ: &str = "the result of the message you just sent has something you hadn't read, so \
                            the turn goes on and you can read it. Call rest again to end it";

/// Why a `rest` in answer to the request for a word didn't end a turn that has read news.
const NO_WORD: &str = "this call sent nothing and didn't end the turn: you were only asked for a \
                       word, and what another of your sessions handed you is the next thing. If \
                       they asked you not to write, or not to send it, call rest again and send \
                       nothing about it, unless somebody is in danger and doesn't know it. \
                       Otherwise go on";

/// Why a `rest` beside words for a chat didn't end the turn: resting sends nothing, so an answer
/// written there would be lost and nobody would know.
const WORDS_NOT_SENT: &str = "the words you wrote beside this call reached nobody, because rest sends \
                              nothing. If they were meant for the chat, write them again as your \
                              reply, with no rest beside them. If they were only a note to yourself, \
                              call rest again with no text";

/// The same once the turn has written there with `send_message`: only that reaches the chat now.
const NOTE_NOT_SENT: &str = "the words you wrote beside this call reached nobody, because rest sends \
                             nothing. If they say anything the chat doesn't have yet, send only that \
                             with send_message. Otherwise call rest again with no text";

/// Whether `result` handed back the words beside a `rest`.
fn says_unsent(result: &ContentBlock) -> bool {
    let told = |text: &str| {
        [WORDS_NOT_SENT, NOTE_NOT_SENT]
            .iter()
            .any(|why| text.contains(why))
    };
    matches!(result, ContentBlock::ToolResult { content, is_error: true, .. } if told(content))
}

fn skip(call: &ToolCall, why: &str) -> ContentBlock {
    let why =
        cut_off_call(&call.input).unwrap_or_else(|| format!("{SKIPPED_TOOL_RESULT_PREFIX} {why}"));
    ContentBlock::not_run(&call.id, why)
}

fn skipped(calls: &[ToolCall], from: usize, results: &mut Vec<ContentBlock>, why: &str) {
    results.extend(calls.iter().skip(from).map(|call| skip(call, why)));
}

/// Why a call may run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cleared {
    /// Its tool needed no approval when the policy looked.
    Unasked,
    /// Its tool needs approval, and a standing grant covers the call.
    Granted,
    /// Someone approved exactly this call.
    Approved,
}

/// A call after its pre-tool hook and the policy check.
struct Prepared {
    call: ToolCall,
    /// `Ok` runs the call; `Err` settles it with that error and runs nothing.
    action: Result<Cleared, String>,
    cannot_undo: bool,
    /// Context the pre-tool hooks added, delivered with the call's result.
    context: Vec<String>,
}

enum Gate {
    Ready(Prepared),
    /// Policy wants a digest-bound approval for this (hook-adjusted) call.
    Approval(ToolCall),
}

/// Runs the pre-tool hook and the policy check for one call, in that order.
fn preflight(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    descriptors: &[ToolDescriptor],
    original: &ToolCall,
) -> Gate {
    if let Some(why) = cut_off_call(&original.input) {
        return Gate::Ready(Prepared {
            call: original.clone(),
            action: Err(why),
            cannot_undo: false,
            context: Vec::new(),
        });
    }
    let mut call = original.clone();
    let pre = run_hooks(deps, cfg, HookEvent::PreToolUse, &call.name, &call.input);
    if let Some(args) = pre.args {
        call.input = args;
    }
    let context = pre.injected_context;
    if let Some(reason) = pre.blocked {
        return Gate::Ready(Prepared {
            call,
            action: Err(format!("blocked by hook: {reason}")),
            cannot_undo: false,
            context,
        });
    }
    let desc = descriptors.iter().find(|d| d.name == call.name);
    let action = match deps
        .policy
        .evaluate(desc, &call, cfg.trust, deps.clock.now_ms())
    {
        PolicyDecision::Allow if desc.is_some_and(|d| d.confirm) => Ok(Cleared::Granted),
        PolicyDecision::Allow => Ok(Cleared::Unasked),
        PolicyDecision::Deny(why) => {
            let missing = (desc.is_none() && !cfg.trust.is_guest())
                .then(|| deps.tools.why_missing(&call.name))
                .flatten();
            Err(missing.unwrap_or_else(|| format!("denied: {why}")))
        }
        PolicyDecision::RequireApproval => return Gate::Approval(call),
    };
    Gate::Ready(Prepared {
        call,
        action,
        cannot_undo: desc.is_some_and(ToolDescriptor::cannot_undo),
        context,
    })
}

/// What a call came back with, and how long it took. `None` marks one that never started because
/// the turn was cancelled first.
type Ran = (Option<ToolOutcome>, Duration);

/// The fewest bytes of text a token is taken to hold when a tool asks how much fits. Budgets count 4.
/// 2: Claude 2026-12-31, a dense 385 KB file took 139,000 tokens (2.8 each), and text that turns
/// out longer than thought gets the chat cut; one file measured, the margin a guess.
const DENSE_BYTES_PER_TOKEN: usize = 2;

/// About how many bytes of output the step's next calls can add before the chat is cut, after its
/// own `words` (the message that made the calls) and the `results` so far.
fn room_bytes(deps: &TurnDeps, words: Option<&Message>, results: &[ContentBlock]) -> Option<usize> {
    let room = deps.model.room_tokens()? * DENSE_BYTES_PER_TOKEN;
    let words = words.map_or(0, |m| estimate_tokens(std::slice::from_ref(m)));
    let results = estimate_tokens(&[Message::user(results.to_vec())]);
    // An estimated token is 4 bytes.
    Some(room.saturating_sub((words + results) * 4))
}

/// Runs a group's calls and returns one entry per member, in order: concurrently when more
/// than one can run, otherwise on this thread. When an [`OwnershipFence`] is active, EVERY individual worker
/// verifies ownership synchronously right BEFORE invoking `tools.execute_cancellable(...)`.
fn execute_group(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    group: &[Prepared],
    room_bytes: Option<usize>,
    ownership_fence: Option<&OwnershipFence<'_>>,
) -> Result<Vec<Ran>, TurnError> {
    let tools = deps.tools;
    let cancel = deps.cancel;
    cancel.asked_by(cfg.trust);
    let runnable = group.iter().filter(|m| m.action.is_ok()).count();
    let base = ToolContext {
        bundle_id: cfg.bundle_id.clone(),
        session_id: cfg.session_id.clone(),
        trust: cfg.trust,
        approved: false,
        subagent_depth: cfg.subagent_depth,
        action_key: None,
        room_bytes: room_bytes.map(|room| room / runnable.max(1)),
    };
    let run = |member: &Prepared| -> Result<Ran, TurnError> {
        let began = Instant::now();
        match &member.action {
            Err(why) => Ok((Some(ToolOutcome::not_run(why.clone())), Duration::ZERO)),
            Ok(cleared) => {
                let approved = *cleared == Cleared::Approved;
                if let Some(fence) = ownership_fence {
                    fence.verify_still_owner()?;
                }
                if cancel.is_cancelled() {
                    return Ok((None, Duration::ZERO));
                }
                let ctx = ToolContext {
                    approved,
                    trust: (cfg.approver.filter(|_| approved))
                        .map_or(cfg.trust, |a| a.max(cfg.trust)),
                    action_key: cfg
                        .cause
                        .as_ref()
                        .map(|c| c.action_key(&member.call.name, &member.call.input)),
                    ..base.clone()
                };
                cancel.beat();
                let handle = cancel.for_call(*cleared == Cleared::Granted);
                let _under_way = cancel.in_tool(&member.call, member.cannot_undo);
                let work = || tools.execute_cancellable(&member.call, &ctx, &handle);
                let out = if approved {
                    // Its panic fails the turn, and the replay says nobody knows what it did.
                    work()
                } else {
                    crate::panics::catch(work).unwrap_or_else(|said| {
                        ToolOutcome::error(format!(
                            "the tool hit a bug and stopped, maybe partway: {said}. Check what it \
                             did before you call it again."
                        ))
                    })
                };
                cancel.beat();
                Ok((Some(out), began.elapsed()))
            }
        }
    };
    if runnable < 2 {
        return group.iter().map(run).collect();
    }
    deps.telemetry
        .emit(event(deps, cfg, "tool_batch", Level::Debug).attr("calls", runnable));
    let slots: Vec<Mutex<Ran>> = group.iter().map(|_| Mutex::default()).collect();
    let fence_err: Mutex<Option<TurnError>> = Mutex::new(None);
    let next = AtomicUsize::new(0);
    let turn = Turn::current();
    let worker = || {
        let _turn = Turn::enter(turn.clone());
        loop {
            let k = next.fetch_add(1, Ordering::SeqCst);
            let (Some(member), Some(slot)) = (group.get(k), slots.get(k)) else {
                break;
            };
            match run(member) {
                Ok(out) => {
                    *slot.lock().unwrap_or_else(PoisonError::into_inner) = out;
                }
                Err(err) => {
                    let mut guard = fence_err.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.is_none() {
                        *guard = Some(err);
                    }
                    break;
                }
            }
        }
    };
    std::thread::scope(|scope| {
        // This thread works too; if a helper cannot start, the others pick up its share.
        for _ in 1..runnable {
            let helper = std::thread::Builder::new().name("ouro-tool".into());
            if helper.spawn_scoped(scope, worker).is_err() {
                break;
            }
        }
        worker();
    });
    if let Some(err) = fence_err
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
    {
        return Err(err);
    }
    if let Some(fence) = ownership_fence
        && fence.is_lost()
    {
        return Err(fence.lost_error());
    }
    Ok(slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap_or_else(PoisonError::into_inner))
        .collect())
}

/// Only a previous model step could have shown a search result. Read the paired
/// calls and answers, so an approval can resume in another process. The last
/// assistant message is the current batch; its completed calls can consume, but
/// cannot introduce, matches for their siblings.
fn untried_matches(
    history: &[Message],
    mut start: usize,
    completed: &[ContentBlock],
) -> HashSet<String> {
    // Approval recovery starts at the last user-role message. A harness
    // continuation is still part of the same turn, never a new request.
    while start > 0 && history[start].id.is_none()
        && history[start].content.iter().any(|block| matches!(block,
            ContentBlock::Text { text, .. } if [CONTINUE_PROMPT, THOUGHT_ONLY_PROMPT, GO_ON, NOT_SENT]
                .iter().any(|prefix| text.starts_with(*prefix))))
    {
        start = current_turn_start(&history[..start]);
    }
    // A restarted turn gets another opening with the same journal key. Other
    // requests in this chat can have run between its attempts.
    let mut earlier = Vec::new();
    let opening = |m: &Message| {
        m.id.as_deref()
            .is_some_and(|id| id.starts_with(crate::effort::TURN_MARK))
    };
    if opening(&history[start]) {
        let mut end = start;
        for (i, message) in history[..start].iter().enumerate().rev() {
            if opening(message) {
                if message.id == history[start].id {
                    earlier.push(i..end);
                }
                end = i;
            }
        }
    }
    let mut used = HashSet::new();
    let current = (start..history.len()).rev();
    for index in current.chain(earlier.into_iter().flat_map(|span| span.rev())) {
        let message = &history[index];
        if message.role != Role::Assistant {
            continue;
        }
        let results = history.get(index + 1).map_or(completed, |m| &m.content[..]);
        let calls = paired_results(message, results);
        if index + 1 < history.len()
            && let Some((media, failed)) = calls.iter().rev().find_map(|(_, result)| match result {
                Some(ContentBlock::ToolResult {
                    tool_search: true,
                    media,
                    is_error,
                    ..
                }) => Some((media, *is_error)),
                _ => None,
            })
        {
            if failed {
                return HashSet::new();
            }
            return media
                .iter()
                .filter_map(|part| match part {
                    ContentBlock::ToolReference { tool_name }
                        if !used.contains(tool_name.as_str()) =>
                    {
                        Some(tool_name.clone())
                    }
                    _ => None,
                })
                .collect();
        }
        for (name, result) in calls {
            if matches!(
                result,
                Some(ContentBlock::ToolResult {
                    is_error: false,
                    ..
                })
            ) {
                used.insert(name);
            }
        }
    }
    HashSet::new()
}

struct SearchMatches<'a> {
    search: Option<&'a str>,
    untried: HashSet<String>,
}

/// Redacts a finished call's output, runs the post-tool hook, records telemetry and appends
/// the result, marked when its words come from `outside` (see [`crate::outside`]), with any
/// context the call's hooks added after it.
fn settle(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    call: &ToolCall,
    (out, took): (ToolOutcome, Duration),
    pre_context: &[String],
    results: &mut Vec<ContentBlock>,
    found: &mut SearchMatches<'_>,
) {
    let out = after_tool(
        deps.redactor,
        cfg.chat.as_ref(),
        call,
        out,
        pre_context,
        |input| run_hooks(deps, cfg, HookEvent::PostToolUse, &call.name, input),
    );
    let ToolOutcome {
        content,
        is_error,
        not_run,
        media,
        ..
    } = out;
    let mut usage = event(deps, cfg, "tool_call", Level::Debug)
        .attr("tool", call.name.as_str())
        .attr("took_ms", took.as_millis() as u64)
        .attr("is_error", is_error);
    let tool_search = found.search == Some(call.name.as_str());
    if tool_search {
        usage = usage.attr("tool_search", true);
    } else if !is_error && found.untried.remove(&call.name) {
        usage = usage.attr("after_search", true);
    }
    deps.telemetry.emit(usage);
    results.push(ContentBlock::ToolResult {
        tool_use_id: call.id.clone(),
        content,
        tool_search,
        is_error,
        not_run,
        cache_control: None,
        media,
    });
}

/// What the model may read of what `call` came back with: redacted, and as the post-tool hooks,
/// which `run_hooks` runs on the input it is given, leave it. `pre_context` is what the hooks
/// before the call added.
pub fn after_tool(
    redactor: &SecretRedactor,
    chat: Option<&serde_json::Value>,
    call: &ToolCall,
    out: ToolOutcome,
    pre_context: &[String],
    run_hooks: impl FnOnce(&serde_json::Value) -> HookOutcome,
) -> ToolOutcome {
    let ToolOutcome {
        content,
        mut is_error,
        not_run,
        mut media,
        words,
    } = out;
    let mut from = words.source(None).map(|from| redactor.redact(from));
    let mut content = redactor.redact(&content);
    let mut input =
        serde_json::json!({ "args": call.input, "content": content, "is_error": is_error });
    if let Some(chat) = chat {
        input["chat"] = chat.clone();
    }
    let post = run_hooks(&input);
    if let Some(reason) = post.blocked {
        content = format!("blocked by hook: {reason}");
        is_error = true;
        media.clear();
        from = None;
    } else if let Some(replaced) = post.content {
        content = redactor.redact(&replaced);
    }
    let mut context = pre_context.to_vec();
    context.extend(post.injected_context);
    if let Some(from) = from.filter(|_| !content.trim().is_empty()) {
        content = crate::outside::mark(&from, &content);
    }
    ToolOutcome {
        content: with_hook_context(content, &context),
        is_error,
        not_run,
        media,
        words: crate::outside::Words::Own,
    }
}

/// A call that took at least this long says so in its result, so a slow one can be found later.
const SAY_TOOK: Duration = Duration::from_secs(5);

/// Says in the last of `results` how long its call took, when that was long. What a tool search
/// found has a shape of its own and is left alone.
fn say_took(took: Duration, results: &mut [ContentBlock]) {
    if took >= SAY_TOOK
        && let Some(ContentBlock::ToolResult {
            content,
            tool_search: false,
            ..
        }) = results.last_mut()
    {
        let seconds = took.as_secs();
        add_note(content, "took_seconds", seconds.into(), || {
            format!("[took {seconds} s]")
        });
    }
}

/// Adds a note to a result: under `key` inside a JSON object, so that what reads a receipt still
/// can, else as `text` below it.
fn add_note(
    content: &mut String,
    key: &str,
    value: serde_json::Value,
    text: impl FnOnce() -> String,
) {
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(content) {
        Ok(mut object) => {
            object.insert(key.into(), value);
            *content = serde_json::Value::Object(object).to_string();
        }
        Err(_) => content.push_str(&format!("\n\n{}", text())),
    }
}

/// Counts `call`, which took `took` and whose result is the last of `results`, and says there how
/// often it was made: inside a JSON object, so that what reads a receipt still can.
/// Returns why the turn has to end, if it does.
fn note_repeat(
    breaker: &mut LoopBreaker,
    call: &ToolCall,
    took: Duration,
    results: &mut [ContentBlock],
) -> Option<BreakReason> {
    // One cut call after another is no progress, wherever each was cut.
    if cut_off_call(&call.input).is_some() {
        return breaker.cut_off(&call.name);
    }
    let Some(ContentBlock::ToolResult { content, media, .. }) = results.last_mut() else {
        return None;
    };
    let shown = serde_json::json!([&*content, &*media]).to_string();
    let (note, broken) = breaker.record(&call.name, &call.input, &shown, took);
    if let Some(note) = note {
        add_note(content, "repeated", note.clone().into(), || note);
    }
    broken
}

struct CallBatch<'a> {
    calls: &'a [ToolCall],
    history: &'a [Message],
    turn_start: usize,
    refused_picture_ids: &'a [String],
    start: usize,
    results: Vec<ContentBlock>,
    forced: Option<(ToolCall, bool)>,
    turn_clock: Option<&'a crate::TurnClock>,
    assistant_message: Option<&'a Message>,
    assistant_message_id: Option<&'a str>,
    assistant_message_index: Option<usize>,
    predecessor_id: Option<&'a str>,
    predecessor_disposition: Option<ApprovalDisposition>,
    ownership_fence: Option<&'a OwnershipFence<'a>>,
    /// Whether a `rest` would lose the words beside it, which the chat was never shown.
    unsent: bool,
    /// Whether it rests in answer to the request for a word, which leaves news untold.
    no_word: bool,
    /// Whether an earlier step wrote there with `send_message`.
    wrote: bool,
    /// The first of the calls, when they were made already.
    ahead: VecDeque<Early>,
}

struct CallStep {
    step: Step,
    /// Actual disposition of the forced gated call when resuming an approval checkpoint.
    forced_disposition: Option<ApprovalDisposition>,
}

/// Executes one assistant message's tool calls and returns their results in the order they ran.
///
/// Hooks and policy run for each call in order. Consecutive read-only calls run together, up
/// to `max_parallel_reads` at a time; every other call runs alone. `forced` carries the
/// approval decision for the call at `start` when resuming: that call runs (or is refused)
/// exactly as decided, without hooks or policy. While a person's words or an urgent note wait, a
/// consequential call runs only when it says it is safe to run twice; otherwise it and the
/// calls after it are skipped so the model can re-plan. While a warning waits, so is any other
/// call that changes something.
fn process_calls(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    batch: CallBatch<'_>,
    breaker: &mut LoopBreaker,
    mut observer: Option<&mut TurnObserver<'_>>,
) -> CallStep {
    let CallBatch {
        calls,
        history,
        turn_start,
        refused_picture_ids,
        start,
        mut results,
        mut forced,
        turn_clock,
        assistant_message,
        assistant_message_id,
        assistant_message_index,
        predecessor_id,
        predecessor_disposition,
        ownership_fence,
        unsent,
        no_word,
        wrote,
        mut ahead,
    } = batch;
    deps.cancel.next_reply();
    if let Some(message) = &cfg.message {
        deps.cancel.answers(Arc::clone(message));
    }
    let descriptors = deps.tools.descriptors();
    let search = descriptors
        .iter()
        .find(|d| d.is_tool_search)
        .map(|d| d.name.as_str());
    let mut found = SearchMatches {
        search,
        untried: untried_matches(history, turn_start, &results),
    };
    // Unknown tools group with reads: policy refuses them before anything runs.
    let is_read = |name: &str| {
        descriptors
            .iter()
            .find(|d| d.name == name)
            .is_none_or(|d| d.effect == Effect::Read)
    };
    let outside = |name: &str| {
        let tool = descriptors.iter().find(|d| d.name == name)?;
        tool.outside.as_deref()
    };
    let width = cfg.max_parallel_reads.max(1);
    let is_rest = |call: &ToolCall| cfg.rest_enabled && call.name == "rest";
    // Nothing is held for a call someone approved: they, and the model, have been past it.
    let reminded = |call: &ToolCall, results: &[ContentBlock]| {
        let remind = cfg.remind.as_ref().filter(|_| !is_rest(call))?;
        let seen: Vec<&ContentBlock> = (history.iter().flat_map(|m| &m.content))
            .chain(results)
            .collect();
        let runs =
            cut_off_call(&call.input).is_none() && descriptors.iter().any(|d| d.name == call.name);
        runs.then(|| remind.before(call, &seen))?
    };
    let waited = forced.is_some();
    let mut forced_disposition: Option<ApprovalDisposition> = None;
    let mut i = start;
    while i < calls.len() {
        deps.cancel.wait_while_paused();
        // The daemon stops while the turn stands still. A wait since their yes is the newer word, and
        // their no still counts.
        let denied = matches!(forced, Some((_, false)));
        if deps.cancel.is_paused() && !deps.cancel.is_cancelled() && !denied {
            if forced.is_some() {
                forced_disposition = Some(ApprovalDisposition::Cancelled);
            }
            skipped(calls, i, &mut results, HELD_SKIP);
            return CallStep {
                step: Step::Steered(results),
                forced_disposition,
            };
        }
        if let Some(fence) = ownership_fence
            && let Err(err) = fence.verify_still_owner()
        {
            return CallStep {
                step: Step::OwnershipLost(err),
                forced_disposition,
            };
        }
        if deps.cancel.is_cancelled() {
            if let Some((_, approved)) = forced.take() {
                forced_disposition = Some(if approved {
                    ApprovalDisposition::Cancelled
                } else {
                    ApprovalDisposition::Denied
                });
            }
            skipped(calls, i, &mut results, "cancelled");
            return CallStep {
                step: Step::Cancelled(results),
                forced_disposition,
            };
        }
        // Hanging up a phone call says what `hang_up` holds and nothing else. A blank one is no
        // hanging up: some models fill in every field.
        let hangs_up = |call: &ToolCall| {
            let last_words = call.input["hang_up"].as_str().unwrap_or_default();
            !last_words.trim().is_empty() || call.input["hang_up_silently"] == true
        };
        // Before the rest runs, since one is recorded once a turn and a second would fail. And before
        // the checks below, since they may write again while this waits.
        let brought = is_rest(&calls[i])
            && !hangs_up(&calls[i])
            && matches!((&cfg.brings, &cfg.waiting), (Some(brings), Some(w))
                if bring(brings.as_ref(), w, calls, &mut results, deps.cancel));
        // A send beside it may be the answer, and then only another send reaches the chat.
        let lost_words = |results: &[ContentBlock]| {
            let sent = |w: &Waiting| spoke_to(w, calls, results);
            let wrote = wrote || cfg.waiting.as_ref().is_some_and(sent);
            unsent.then_some(if wrote { NOTE_NOT_SENT } else { WORDS_NOT_SENT })
        };
        let failed =
            |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { is_error: true, .. });
        let unread =
            waited || results.iter().any(failed) || !results.is_empty() && deps.cancel.has_unread();
        if is_rest(&calls[i]) && forced.is_none() && unread {
            let why = lost_words(&results).map_or(NOT_RESTED.into(), |words| {
                format!("{NOT_RESTED}. And {words}")
            });
            skipped(calls, i, &mut results, &why);
            break;
        }
        if is_rest(&calls[i])
            && !hangs_up(&calls[i])
            && cut_off_call(&calls[i].input).is_none()
            && let Some(why) = lost_words(&results)
        {
            skipped(calls, i, &mut results, why);
            break;
        }
        if is_rest(&calls[i]) && no_word {
            skipped(calls, i, &mut results, NO_WORD);
            break;
        }
        if brought {
            skipped(calls, i, &mut results, MORE_TO_READ);
            break;
        }
        let mut group: Vec<Prepared> = Vec::new();
        // What a group that was made already came back with.
        let mut made: Vec<Ran> = Vec::new();
        let is_made = |ahead: &VecDeque<Early>, call: &ToolCall| {
            ahead.front().is_some_and(|early| early.call == *call)
        };
        let mut approval: Option<ToolCall> = None;
        let mut group_forced: Option<bool> = None;
        if let Some((call, approved)) = forced.take() {
            group_forced = Some(approved);
            let action = if approved {
                Ok(Cleared::Approved)
            } else {
                Err("denied by the approver".to_string())
            };
            let desc = descriptors.iter().find(|d| d.name == call.name);
            group.push(Prepared {
                cannot_undo: desc.is_some_and(ToolDescriptor::cannot_undo),
                call,
                action,
                context: Vec::new(),
            });
        } else if is_read(&calls[i].name) || is_made(&ahead, &calls[i]) {
            while let Some(next) = calls.get(i + group.len()) {
                let early = is_made(&ahead, next);
                let alone = !group.is_empty() && (is_rest(next) || early == made.is_empty());
                if group.len() >= width || !(early || is_read(&next.name)) || alone {
                    break;
                }
                let early = ahead.pop_front().filter(|_| early);
                let (gate, ran) = match early {
                    Some(Early { gate, ran, .. }) => (gate, Some(ran)),
                    None => (preflight(deps, cfg, &descriptors, next), None),
                };
                match gate {
                    Gate::Ready(mut prepared) => {
                        if let Some(text) = reminded(next, &results)
                            && !group.iter().any(|member| member.context.contains(&text))
                        {
                            prepared.context.push(text);
                        }
                        group.push(prepared);
                        made.extend(ran);
                    }
                    Gate::Approval(call) => {
                        approval = Some(call);
                        break;
                    }
                }
            }
        } else {
            let tool = descriptors.iter().find(|d| d.name == calls[i].name);
            if tool.is_some_and(|d| d.yields_to_warning(&calls[i].input))
                && deps.cancel.has_unread_words()
            {
                deps.telemetry.emit(
                    event(deps, cfg, "tool_calls_preempted", Level::Info)
                        .attr("tool", calls[i].name.as_str())
                        .attr("skipped", calls.len() - i),
                );
                skipped(calls, i, &mut results, TOLD_SKIP);
                return CallStep {
                    step: Step::Steered(results),
                    forced_disposition,
                };
            }
            let yielding = tool.filter(|d| {
                d.yields_to_guidance(&calls[i].input) && deps.cancel.has_steering()
                    || d.yields_to_warning(&calls[i].input) && deps.cancel.holds_changes()
            });
            if let Some(tool) = yielding {
                deps.telemetry.emit(
                    event(deps, cfg, "tool_calls_preempted", Level::Info)
                        .attr("tool", calls[i].name.as_str())
                        .attr("skipped", calls.len() - i),
                );
                let why = if tool.takes_repeatable {
                    format!("{STEERED_SKIP}. {STEERED_FINISH}")
                } else {
                    STEERED_SKIP.into()
                };
                skipped(calls, i, &mut results, &why);
                return CallStep {
                    step: Step::Steered(results),
                    forced_disposition,
                };
            }
            if let Some(text) = reminded(&calls[i], &results) {
                results.push(skip(&calls[i], &format!("{NOT_RUN_YET}\n{text}")));
                skipped(calls, i + 1, &mut results, REMINDED_SKIP);
                return CallStep {
                    step: Step::Steered(results),
                    forced_disposition,
                };
            }
            match preflight(deps, cfg, &descriptors, &calls[i]) {
                Gate::Ready(prepared) => group.push(prepared),
                Gate::Approval(call) => approval = Some(call),
            }
        }

        if let Some(fence) = ownership_fence
            && let Err(err) = fence.verify_still_owner()
        {
            return CallStep {
                step: Step::OwnershipLost(err),
                forced_disposition,
            };
        }
        let outcomes = match made.is_empty() {
            true => {
                let room = room_bytes(deps, assistant_message, &results);
                execute_group(deps, cfg, &group, room, ownership_fence)
            }
            false => Ok(made),
        };
        let outcomes = match outcomes {
            Ok(outcomes) => outcomes,
            Err(err) => {
                return CallStep {
                    step: Step::OwnershipLost(err),
                    forced_disposition,
                };
            }
        };
        let before = results.len();
        let mut broken: Option<BreakReason> = None;
        let mut cancelled = false;
        for (idx, (member, (outcome, took))) in group.iter().zip(outcomes).enumerate() {
            let is_forced_member = idx == 0 && group_forced.is_some();
            let Some(out) = outcome else {
                cancelled = true;
                if is_forced_member && let Some(approved) = group_forced {
                    forced_disposition = Some(if approved {
                        ApprovalDisposition::Cancelled
                    } else {
                        ApprovalDisposition::Denied
                    });
                }
                results.push(skip(&member.call, "cancelled"));
                continue;
            };
            // Capture the raw tool-executor outcome BEFORE `PostToolUse` hooks can block or
            // redact model-visible output and mutate `is_error = true`: a succeeded side effect
            // whose output was redacted by a hook still executed and MUST record `Executed`.
            let raw_executor_failed = out.is_error;
            let mut out = out;
            if out.words.is_unsaid()
                && let Some(from) = outside(&member.call.name)
            {
                out.words = crate::outside::Words::From(from.into());
            }
            settle(
                deps,
                cfg,
                &member.call,
                (out, took),
                &member.context,
                &mut results,
                &mut found,
            );
            // Redacting the receipt in a post hook doesn't undo a successful rest or tapback.
            if is_rest(&member.call) && !raw_executor_failed {
                skipped(calls, i + 1, &mut results, "the turn already rested");
                return CallStep {
                    step: Step::Rested(results),
                    forced_disposition,
                };
            }
            if is_forced_member && let Some(approved) = group_forced {
                forced_disposition = Some(if !approved {
                    ApprovalDisposition::Denied
                } else if raw_executor_failed {
                    ApprovalDisposition::Failed
                } else {
                    ApprovalDisposition::Executed
                });
            }
            // Calls in the same group already ran; their real results still land in history.
            broken = broken.or(note_repeat(breaker, &member.call, took, &mut results));
            say_took(took, &mut results);
            // The calls after a word to whoever waits needn't hurry.
            if !raw_executor_failed
                && cfg
                    .waiting
                    .as_ref()
                    .is_some_and(|w| w.reaches_them(&member.call))
            {
                deps.cancel.set_unheard(false);
            }
        }
        i += group.len();
        if let Some(reason) = broken {
            skipped(calls, i, &mut results, "tool loop broken");
            return CallStep {
                step: Step::Broken(reason, results),
                forced_disposition,
            };
        }
        if cancelled {
            if let Some(fence) = ownership_fence
                && fence.is_lost()
            {
                return CallStep {
                    step: Step::OwnershipLost(fence.lost_error()),
                    forced_disposition,
                };
            }
            skipped(calls, i, &mut results, "cancelled");
            return CallStep {
                step: Step::Cancelled(results),
                forced_disposition,
            };
        }
        // After the last call its step is saved at once, with all of them, unless there may be more
        // to read with it, which takes a while.
        if (i < calls.len() || cfg.brings.is_some())
            && let Some(observer) = observer.as_deref_mut()
        {
            observer.calls_ended(&results[before..]);
        }
        let Some(call) = approval else {
            continue;
        };
        if let Some(fence) = ownership_fence
            && let Err(err) = fence.verify_still_owner()
        {
            return CallStep {
                step: Step::OwnershipLost(err),
                forced_disposition,
            };
        }
        let now_ms = deps.clock.now_ms();
        let mut cp = ApprovalCheckpoint::new(
            deps.rng,
            &cfg.bundle_id,
            &cfg.session_id,
            &call,
            now_ms,
            cfg.approval_ttl_ms,
            i,
            results.clone(),
        );
        cp.asker_trust = cfg.trust;
        cp.words_unsent = unsent;
        let teller = cfg.on_backup.as_ref();
        cp.made_by_backup = teller.and_then(|teller| teller.0.answering());
        cp.answers = cfg.message.as_ref().map(|m| m.who().clone());
        // Approved by someone with at least the trust of the turn that asked, and enough for the
        // call to run.
        let desc = descriptors.iter().find(|d| d.name == call.name);
        let needed = desc.and_then(|d| d.needed_trust(&call.input).0);
        cp.min_approver_trust = cp
            .min_approver_trust
            .max(cfg.trust)
            .max(needed.unwrap_or(cfg.trust));
        cp.assistant_message = assistant_message.cloned();
        cp.read_notes = deps.cancel.steer_notes().read;
        cp.turn_clock = turn_clock.cloned();
        if let Some(clock) = &mut cp.turn_clock {
            clock.approval_id = Some(cp.id.clone());
        }
        cp.refused_picture_ids = refused_picture_ids.to_vec();
        cp.assistant_message_id = assistant_message_id
            .map(str::to_string)
            .or_else(|| assistant_message.and_then(|m| m.id.clone()));
        cp.assistant_message_index = assistant_message_index;
        cp.predecessor_id = predecessor_id.map(str::to_string);
        cp.predecessor_disposition = forced_disposition.or(predecessor_disposition);
        if let Some(fence) = ownership_fence {
            let hold_predecessor_id = cp.predecessor_id.clone();
            cp = cp.with_pending_hold(ExecutionOwner {
                owner_pid: std::process::id(),
                owner_host: local_host_id().to_string(),
                claim_id: fence.claim_id.to_string(),
                lease_expires_at_ms: now_ms.saturating_add(cfg.execution_lease_ms.max(100)),
                predecessor_id: hold_predecessor_id,
            });
        }
        if let Err(e) = deps.approvals.put(&cp) {
            let out = ToolOutcome::error(format!("approval could not be recorded: {e}"));
            settle(
                deps,
                cfg,
                &call,
                (out, Duration::ZERO),
                &[],
                &mut results,
                &mut found,
            );
            i += 1;
            if let Some(reason) = note_repeat(breaker, &call, Duration::ZERO, &mut results) {
                skipped(calls, i, &mut results, "tool loop broken");
                return CallStep {
                    step: Step::Broken(reason, results),
                    forced_disposition,
                };
            }
            continue;
        }
        let succ_generation = if let Some(fence) = ownership_fence {
            match deps.approvals.get_with_generation(&cp.id) {
                Ok(Some(stored)) => Some(stored.generation),
                Ok(None) => {
                    return CallStep {
                        step: Step::OwnershipLost(fence.mark_lost()),
                        forced_disposition,
                    };
                }
                Err(err) => {
                    return CallStep {
                        step: Step::OwnershipLost(err.into()),
                        forced_disposition,
                    };
                }
            }
        } else {
            None
        };
        deps.telemetry.emit(
            event(deps, cfg, "approval_suspended", Level::Info)
                .attr("tool", call.name.as_str())
                .attr("approval_id", cp.id.as_str()),
        );
        return CallStep {
            step: Step::Suspended(Box::new(cp), succ_generation),
            forced_disposition,
        };
    }
    CallStep {
        step: Step::Done(results),
        forced_disposition,
    }
}

#[cfg(all(test, feature = "machine-id"))]
#[allow(clippy::unwrap_used)]
mod machine_identity_tests {
    use super::*;
    use std::fs;

    fn first_use(path: &std::path::Path) -> std::io::Result<String> {
        local_machine_id_at(
            path,
            || "unit-host",
            &crate::SeqRng::default(),
            "2026-04-12T17:40:00.123Z".parse().unwrap(),
        )
    }

    #[test]
    fn writes_the_exact_file_read_by_v1() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".ouro-cli/machine.json");
        let id = first_use(&path).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert_eq!(
            written,
            include_str!("../tests/fixtures/machine.json").replace("\r\n", "\n")
        );
        assert_eq!(id, "machine_000102030405060708090a0b0c0d0e0f");
        assert_eq!(first_use(&path).unwrap(), id);
        // The Ubuntu rust-v2 job has Node, but no npm install. Rust-only builds still check the bytes.
        if cfg!(target_os = "linux") && std::env::var_os("GITHUB_ACTIONS").is_some() {
            let status = std::process::Command::new("node")
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env_remove("NODE_OPTIONS")
                .args([
                    "--no-addons",
                    "--no-global-search-paths",
                    "tests/read-machine-identity.mjs",
                ])
                .arg(home.path())
                .arg(id)
                .status()
                .unwrap();
            assert!(status.success());
        }
        assert_eq!(fs::read_to_string(path).unwrap(), written);
    }

    #[test]
    fn keeps_partial_ids_and_never_replaces_an_unreadable_file() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("machine.json");
        for record in [
            r#"{"machineId":"machine_keep"}"#,
            r#"{"machine_id":" machine_keep "}"#,
        ] {
            fs::write(&path, record).unwrap();
            assert_eq!(first_use(&path).unwrap(), "machine_keep");
            assert_eq!(fs::read_to_string(&path).unwrap(), record);
        }
        fs::write(&path, [0xff]).unwrap();
        assert!(first_use(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), [0xff]);
        assert!(first_use(&path.join("machine.json")).is_err());
    }

    #[test]
    fn creates_an_id_for_an_empty_object_but_does_not_replace_unreadable_json() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("machine.json");
        fs::write(&path, "{}").unwrap();
        let id = first_use(&path).unwrap();
        assert_eq!(id, "machine_000102030405060708090a0b0c0d0e0f");
        assert_eq!(read_machine_file(&path).unwrap()["machineId"], id);
        fs::write(&path, r#"{"machineId":"unfinished"#).unwrap();
        assert!(first_use(&path).is_err());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            r#"{"machineId":"unfinished"#
        );
    }

    #[test]
    fn keeps_dates_and_hostname_history_when_only_the_id_is_missing() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("machine.json");
        let prior = serde_json::json!({
            "machineId": " ", "hostnameAliases": [" old ", 7, "old", "prior"],
            "createdAt": "2026-04-10T09:00:00.000Z", "updatedAt": "2026-04-11T10:00:00.000Z",
        });
        fs::write(&path, prior.to_string()).unwrap();
        let id = first_use(&path).unwrap();
        let saved = read_machine_file(&path).unwrap();
        assert_eq!(saved["machineId"], id);
        assert_eq!(saved["createdAt"], prior["createdAt"]);
        assert_eq!(saved["updatedAt"], prior["updatedAt"]);
        assert_eq!(
            saved["hostnameAliases"],
            serde_json::json!(["old", "prior", "unit-host"])
        );
    }

    #[test]
    fn fails_an_uncoordinated_repair_without_changing_the_file() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("machine.json");
        fs::write(&path, "{}").unwrap();
        fs::create_dir(home.path().join("machine.json.lock")).unwrap();
        assert!(first_use(&path).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "{}");
    }

    #[test]
    fn keeps_an_id_published_while_preparing_creation_or_repair() {
        for initial in [None, Some("{}")] {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("machine.json");
            if let Some(record) = initial {
                fs::write(&path, record).unwrap();
            }
            let winner = r#"{"machineId":"machine_first","hostnameAliases":["first-host"]}"#;
            let id = local_machine_id_at(
                &path,
                || {
                    fs::write(&path, winner).unwrap();
                    "unit-host"
                },
                &crate::SeqRng::default(),
                "2026-04-12T17:40:00.123Z".parse().unwrap(),
            )
            .unwrap();
            assert_eq!(id, "machine_first");
            assert_eq!(fs::read_to_string(path).unwrap(), winner);
        }
    }
}
