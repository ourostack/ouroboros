//! The single unified turn loop used by every entry point, including resume after approval
//! and in-process sub-agents.
//!
//! Each step sends history to the model and runs the tool calls it asks for. Consecutive
//! read-only calls run at the same time; every other call runs alone. Results land in
//! history in the order the calls ran: as the model asked for them, with `rest` last. A host
//! steers a running turn through its [`CancelToken`] and watches it through a [`TurnObserver`].

use crate::breaker::{BreakReason, LoopBreaker};
use crate::exec::{
    Alive, CancelToken, Clock, DEFAULT_MAX_TOKENS, Effort, ModelError, ModelExecutor, ModelRequest,
    Rng, StopReason, SystemBlock, ThinkingConfig, ToolCall, ToolContext, ToolExecutor, ToolOutcome,
    Trust, Usage, collect_response, collect_response_streaming, offered_tools, random_hex,
};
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
use crate::telemetry::{Level, TelemetryEvent, TelemetrySink};
use crate::waiting::{LOOK_AGAIN, NOT_SENT, Wait, Waiting};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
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

/// How the id of a turn's opening message starts; the rest names the turn. One that goes on after
/// it was cut off opens again with the same id.
pub const TURN_MARK: &str = "turn:";

/// Opens the message that has a turn go on after the daemon restarted or the model failed.
pub const GO_ON: &str = "[You were cut off before you finished. The steps you completed are saved above. Go on from there without repeating them, until they have the reply you owe.]";

/// Result text for calls skipped because guidance arrived before a consequential call ran.
const STEERED_SKIP: &str = "new guidance arrived before this ran; re-plan with it";

/// Added when the skipped call could have said it is safe to finish first.
const STEERED_FINISH: &str = "If it still stands, run it now; with `repeatable: true` a call that is safe to run twice is finished before new guidance is read";

/// Prefix and text recorded when an approved tool call was interrupted mid-flight by a crash.
const INTERRUPTED_TOOL_RESULT_PREFIX: &str = "interrupted:";
const INTERRUPTED_TOOL_RESULT: &str = "interrupted: the process crashed while this approved tool \
    call was executing; its outcome is unknown — verify state before retrying";

/// Result text recorded when a tool call was skipped because the turn was cancelled before start.
const CANCELLED_TOOL_RESULT: &str = "skipped: cancelled";

/// Prefix and text recorded when an approval checkpoint expired before the gated tool ran.
const EXPIRED_TOOL_RESULT_PREFIX: &str = "expired:";
const EXPIRED_TOOL_RESULT: &str = "expired: approval timed out before this tool call was approved";

/// Prefix recorded when a `PostToolUse` hook replaces model-visible output with a block notice.
const HOOK_BLOCKED_TOOL_RESULT_PREFIX: &str = "blocked by hook:";

#[derive(Debug, Clone)]
pub struct TurnConfig {
    pub bundle_id: String,
    pub session_id: String,
    pub lane: String,
    pub model: String,
    pub system: Vec<SystemBlock>,
    pub max_tokens: u32,
    pub thinking: Option<ThinkingConfig>,
    pub effort: Option<Effort>,
    pub trust: Trust,
    /// Who approved the call this turn resumes with. Only that call runs with their trust.
    pub approver: Option<Trust>,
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
    /// Only a host providing the built-in terminal action opts in to silent completion.
    pub rest_enabled: bool,
    /// What the turn answers, which its calls' [`ToolContext::action_key`]s come from.
    pub cause: Option<Arc<Cause>>,
}

/// The message or occurrence a turn answers, and how often it has made each call.
#[derive(Debug)]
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
    fn action_key(&self, tool: &str, input: &serde_json::Value) -> String {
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
            max_tokens: DEFAULT_MAX_TOKENS,
            thinking: None,
            effort: None,
            trust: Trust::Friend,
            approver: None,
            approval_ttl_ms: 15 * 60 * 1000,
            execution_lease_ms: DEFAULT_EXECUTION_LEASE_MS,
            subagent_depth: 0,
            token_budget: None,
            step_budget: None,
            deadline_ms: None,
            max_parallel_reads: DEFAULT_MAX_PARALLEL_READS,
            waiting: None,
            chat: None,
            rest_enabled: false,
            cause: None,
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
type News<'a> = &'a mut dyn FnMut(&[Message]) -> Result<Vec<String>, String>;
type TheirWords<'a> = &'a dyn Fn(&[Message]) -> Vec<String>;

/// Optional callbacks into a running turn; all default to none.
#[derive(Default)]
pub struct TurnObserver<'a> {
    /// Receives assistant text as it streams, with [`STEP_END`] as a piece of its own.
    pub on_delta: Option<OnDelta<'a>>,
    /// Receives the whole history each time the turn adds to it: tool calls about to run, their
    /// results, delivered guidance, a continuation request, or the final reply. A host that saves
    /// history here knows, after a crash, which calls may have run without a result.
    pub on_step_complete: Option<OnStep<'a>>,
    /// Asked before each model step, with the history the step goes on from, for what the turn
    /// should know that happened since the last one. It joins the history with the step's results; it never skips a tool call or waits.
    pub news: Option<News<'a>>,
    /// Asked, with the history, as a turn that answers one person (`TurnConfig::waiting`) would
    /// end: what they wrote that it hasn't been shown again. When that is nothing, it just ends.
    pub their_words: Option<TheirWords<'a>>,
}

impl TurnObserver<'_> {
    /// Marks the end of a step that calls tools, if it `said` anything.
    fn step_end(&mut self, said: bool) {
        if said && let Some(cb) = self.on_delta.as_deref_mut() {
            cb(STEP_END);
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
pub fn local_machine_id() -> std::io::Result<String> {
    let path = machine_file().ok_or(std::io::ErrorKind::NotFound)?;
    local_machine_id_at(&path, local_host_id, &crate::OsRng, jiff::Timestamp::now())
}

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
    if let Ok(out) = std::process::Command::new("hostname").output()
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
    if let Ok(out) = std::process::Command::new("hostname").output()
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
            .output()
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

/// The claims turns in this process hold: how many times over, and the turn that holds each.
type ActiveClaims = Mutex<HashMap<String, (usize, CancelToken)>>;

fn active_claims() -> &'static ActiveClaims {
    static CLAIMS: OnceLock<ActiveClaims> = OnceLock::new();
    CLAIMS.get_or_init(Mutex::default)
}

fn next_claim_id(rng: &dyn Rng) -> String {
    static NEXT_CLAIM_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_CLAIM_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("claim-{seq}-{}", random_hex(rng, 8))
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
        return pid_alive(owner_pid);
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

// Pair overlapping turns without putting a session identifier in the diagnostic store.
fn begin_turn_trace(deps: &TurnDeps, cfg: &TurnConfig) -> i64 {
    let mut bytes = [0; 8];
    crate::OsRng.fill(&mut bytes);
    let id = i64::from_ne_bytes(bytes);
    deps.telemetry
        .emit(event(deps, cfg, "turn_start", Level::Info).attr("turn_id", id));
    id
}

fn end_turn_trace(deps: &TurnDeps, cfg: &TurnConfig, id: i64, failed: bool) {
    let level = if failed { Level::Warn } else { Level::Info };
    deps.telemetry
        .emit(event(deps, cfg, "turn_end", level).attr("turn_id", id));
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
    let out = deps
        .hooks
        .run_in_session(&cfg.session_id, cfg.trust, event, subject, input);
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
    mut observer: TurnObserver<'_>,
) -> Result<TurnOutcome, TurnError> {
    let trace = begin_turn_trace(deps, cfg);
    let turn_start = history.len();
    history.push(user);
    let mut usage = Usage::default();
    let mut no_commit: Option<OnHistoryCommit<'_>> = None;
    let mut dctx = DriveContext {
        turn_start,
        prior_tool_effect: false,
        observer: &mut observer,
        commit_history: &mut no_commit,
        predecessor_id: None,
        predecessor_disposition: None,
        ownership_fence: None,
        suspended_successor_generation: None,
    };
    let outcome = drive(deps, cfg, history, &mut usage, &mut dctx);
    end_turn_trace(deps, cfg, trace, outcome.is_err());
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
    let trace = begin_turn_trace(deps, cfg);
    let report = resume_turn_durable_with_liveness(
        deps,
        cfg,
        history,
        answer,
        observer,
        commit_history,
        &is_os_pid_alive,
    );
    end_turn_trace(deps, cfg, trace, report.result.is_err());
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
                        start: checkpoint.call_index,
                        results: checkpoint.completed.clone(),
                        forced: Some((checkpoint.tool_call.clone(), answer.approved)),
                        assistant_message: history.last(),
                        assistant_message_id,
                        assistant_message_index,
                        predecessor_id: Some(checkpoint.id.as_str()),
                        predecessor_disposition: None,
                        ownership_fence: Some(fence),
                        before_rest: None,
                        replied: false,
                    };
                    let step = process_calls(&fenced_deps, cfg, batch, &mut breaker);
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
                let note = if approved {
                    INTERRUPTED_TOOL_RESULT
                } else {
                    "denied by the approver"
                };
                results.push(ContentBlock::tool_result(
                    &checkpoint.tool_call.id,
                    note,
                    true,
                ));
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
            if let TurnError::Model(ModelError::Refused(reason)) = &err {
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
            history.push(Message::user(init.results));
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
        let mut dctx = DriveContext {
            turn_start: current_turn_start(history),
            prior_tool_effect: true,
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
                results.push(ContentBlock::tool_result(
                    &expired.tool_call.id,
                    EXPIRED_TOOL_RESULT,
                    true,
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
    desired.push(ContentBlock::tool_result(
        &expired.tool_call.id,
        EXPIRED_TOOL_RESULT,
        true,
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
    let mut calls: Vec<ToolCall> = msg
        .tool_uses()
        .into_iter()
        .map(|(id, name, input)| ToolCall {
            id: id.into(),
            name: name.into(),
            input: input.clone(),
        })
        .collect();
    calls.sort_by_key(|call| call.name == "rest");
    Ok(calls)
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

fn format_bound_orientation(
    cfg: &TurnConfig,
    step: u32,
    usage: &Usage,
    now_ms: u64,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(budget) = cfg.step_budget {
        let left = budget.saturating_sub(step);
        parts.push(format!("step {step}/{budget} ({left} remaining)"));
    }
    if let Some(deadline) = cfg.deadline_ms {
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

/// Show live guidance to the news callback, but keep it queued until the step
/// succeeds. Roll back the preview if news or a fenced history commit fails.
fn deliver_steering(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    dctx: &mut DriveContext<'_, '_, '_>,
    wait: &mut Option<Wait>,
) -> Result<(), TurnError> {
    let (count, read_before, blocks) = deps.cancel.preview_guidance();
    let mut waits = *wait;
    if let Some(waits) = &mut waits {
        let now_ms = deps.clock.now_ms();
        for sent_ms in deps.cancel.said(count) {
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
    push_user_blocks(history, blocks);
    let mut prior_ids = None;
    let result = (|| {
        let news = match dctx.observer.news.as_deref_mut() {
            Some(news) => news(history).map_err(TurnError::HistoryPersist)?,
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
        }
        persist_step(history, dctx.commit_history, dctx.ownership_fence)?;
        // The host records which messages this checkpoint contains by counting
        // what remains in the mailbox. Later arrivals must still be there.
        deps.cancel.finish_guidance(count, read_before, true);
        dctx.observer.step_complete(history);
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
        }
        return Err(error);
    }
    *wait = waits;
    if count > 0 {
        deps.telemetry
            .emit(event(deps, cfg, "turn_steered", Level::Info).attr("count", count));
    }
    Ok(())
}

struct DriveContext<'a, 'b, 'c> {
    /// Where this turn began in the history: requests leave out the thinking before it.
    turn_start: usize,
    prior_tool_effect: bool,
    observer: &'a mut TurnObserver<'b>,
    commit_history: &'a mut Option<OnHistoryCommit<'c>>,
    predecessor_id: Option<&'a str>,
    predecessor_disposition: Option<ApprovalDisposition>,
    ownership_fence: Option<&'a OwnershipFence<'a>>,
    suspended_successor_generation: Option<u64>,
}

/// Runs the turn's steps. A second look that added nothing leaves nothing in the history.
fn drive(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    usage: &mut Usage,
    dctx: &mut DriveContext<'_, '_, '_>,
) -> Result<TurnOutcome, TurnError> {
    let outcome = drive_to_end(deps, cfg, history, usage, dctx)?;
    if let TurnOutcome::Completed { text, .. } = &outcome
        && forget_quiet_look(history, text)
    {
        persist_step(history, dctx.commit_history, dctx.ownership_fence)?;
    }
    Ok(outcome)
}

/// When a second look fails or runs out of time or budget, the turn still ends the way it was
/// about to: its reply goes out, or the `rest` that waited runs.
fn drive_to_end(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    usage: &mut Usage,
    dctx: &mut DriveContext<'_, '_, '_>,
) -> Result<TurnOutcome, TurnError> {
    let mut breaker = LoopBreaker::default();
    let outcome = drive_steps(deps, cfg, history, usage, dctx, &mut breaker);
    let cut_short = match &outcome {
        Err(TurnError::Model(ModelError::Cancelled)) => return outcome,
        Err(TurnError::Model(error)) => error.to_string(),
        Ok(TurnOutcome::BudgetExceeded { .. }) => "budget exceeded".into(),
        Ok(TurnOutcome::TimedOut { .. }) => "timed out".into(),
        Ok(TurnOutcome::LoopBroken { reason, .. }) => reason.to_string(),
        _ => return outcome,
    };
    // Someone it read since the look is still owed an answer, so the turn is recovered. A held
    // reply goes out before any such message is read.
    let unread = |theirs: TheirWords<'_>| !theirs(history).is_empty();
    let text = match held_reply(history) {
        Some(text) => text,
        None if dctx.observer.their_words.is_some_and(unread) => return outcome,
        None if rested_anyway(deps, cfg, history, dctx, &mut breaker)? => {
            crate::SILENT_REPLY.into()
        }
        None => return outcome,
    };
    deps.telemetry
        .emit(event(deps, cfg, "second_look_failed", Level::Warn).attr("error", cut_short));
    Ok(TurnOutcome::Completed {
        text,
        steps: breaker.steps(),
        usage: *usage,
    })
}

/// Runs the `rest` a second look put off, heart and all. False when none waits.
fn rested_anyway(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    dctx: &mut DriveContext<'_, '_, '_>,
    breaker: &mut LoopBreaker,
) -> Result<bool, TurnError> {
    let Some(input) = put_off_rest(history) else {
        return Ok(false);
    };
    let call = ToolCall {
        id: format!("rest_{}", random_hex(deps.rng, 8)),
        name: "rest".into(),
        input,
    };
    let asked = Message::assistant(vec![ContentBlock::tool_use(
        &call.id,
        "rest",
        call.input.clone(),
    )]);
    let batch = CallBatch {
        before_rest: None,
        replied: false,
        calls: std::slice::from_ref(&call),
        start: 0,
        results: Vec::new(),
        forced: None,
        assistant_message: Some(&asked),
        assistant_message_id: None,
        assistant_message_index: None,
        predecessor_id: dctx.predecessor_id,
        predecessor_disposition: dctx.predecessor_disposition,
        ownership_fence: dctx.ownership_fence,
    };
    let Step::Rested(mut results) = process_calls(deps, cfg, batch, breaker).step else {
        return Ok(false);
    };
    results.extend(take_unread_news(history));
    history.extend([asked, Message::user(results)]);
    commit_step(
        history,
        dctx.observer,
        dctx.commit_history,
        dctx.ownership_fence,
    )?;
    Ok(true)
}

/// Takes out what came in after the prompt or results `history` ends in. No model has answered it,
/// so it mustn't stand before a `rest` the model didn't ask for: whoever sent it would read that as
/// its answer.
fn take_unread_news(history: &mut [Message]) -> Vec<ContentBlock> {
    let Some(last) = history.last_mut().filter(|m| m.role == Role::User) else {
        return Vec::new();
    };
    let ours = |b: &ContentBlock| match b {
        ContentBlock::Text { text, .. } => {
            let mut prompts = SAME_STEP.iter().chain([&NOT_SENT]);
            crate::waiting::is_line(text) || prompts.any(|p| text.starts_with(p))
        }
        _ => true,
    };
    match last.content.iter().rposition(ours) {
        Some(at) => last.content.split_off(at + 1),
        None => Vec::new(),
    }
}

fn drive_steps(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    usage: &mut Usage,
    dctx: &mut DriveContext<'_, '_, '_>,
    breaker: &mut LoopBreaker,
) -> Result<TurnOutcome, TurnError> {
    let mut ran_tool = dctx.prior_tool_effect;
    let mut empty_retried = false;
    let mut emitted_prior_step = false;
    // How long the person this turn answers (`cfg.waiting`) has waited.
    let mut wait = cfg.waiting.as_ref().map(|w| w.wait);
    // Whether it wrote there with `send_message`: from then on its text goes nowhere.
    // A reply held for a second look came first, and goes out whatever was sent since.
    let mut wrote = held_reply(history).is_none()
        && (cfg.waiting.as_ref()).is_some_and(|w| w.wrote || just_spoke_to(w, history));
    // An earlier attempt's word that its steps don't time.
    if let Some(wait) = wait.as_mut().filter(|_| wrote) {
        wait.replied |= wait.last_word_ms.is_none();
    }
    // A resumed reply is streamed again from its start.
    if let (false, Some(so_far), Some(cb)) = (
        wrote,
        held_reply(history).or_else(|| mid_reply(history).0),
        dctx.observer.on_delta.as_deref_mut(),
    ) {
        cb(&so_far);
    }
    loop {
        // The reply it wrote before a second look. What is added to it shows with the whole.
        let held = held_reply(history);
        if wrote || held.is_some() {
            dctx.observer.on_delta = None;
        }
        if let Some(fence) = dctx.ownership_fence {
            fence.verify_still_owner()?;
        }
        if deps.cancel.is_cancelled() {
            return Ok(TurnOutcome::Cancelled);
        }
        // Someone who wrote again gets the finished reply first, and then a turn of their own, so
        // nothing new is read while a reply is held. The look still has its one step, and
        // finishes an answer the output limit cut.
        let looking = history.last().is_some_and(|m| has_text(m, LOOK_AGAIN));
        if let Some(reply) = &held
            && !looking
            && mid_reply(history).0.is_none()
            && deps.cancel.has_steering()
        {
            return Ok(TurnOutcome::Completed {
                text: reply.clone(),
                steps: breaker.steps(),
                usage: *usage,
            });
        }
        let now_ms = deps.clock.now_ms();
        if cfg.deadline_ms.is_some_and(|d| now_ms >= d) {
            return Ok(TurnOutcome::TimedOut { usage: *usage });
        }
        if cfg
            .token_budget
            .is_some_and(|b| usage.input_tokens + usage.output_tokens >= b)
            || cfg.step_budget.is_some_and(|b| breaker.steps() >= b)
        {
            return Ok(TurnOutcome::BudgetExceeded { usage: *usage });
        }
        breaker.begin_step();
        let steps_left = cfg.step_budget.is_none_or(|b| breaker.steps() < b);
        if held.is_none() {
            deliver_steering(deps, cfg, history, dctx, &mut wait)?;
        }
        // The reply this step goes on with, when the output token limit cut it.
        let so_far = mid_reply(history).0;
        let continuing = so_far.is_some();
        let mut req_messages = history.clone();
        for message in &mut req_messages {
            message.read_notes.clear();
            message.group_all_family = None;
            message.pending_trim = None;
            message.wait = None;
        }
        // A provider needs all of the running turn's thinking to go on with it. An earlier turn's
        // may be signed for another route, which refuses the request.
        for m in &mut req_messages[..dctx.turn_start] {
            m.content.retain(|b| !b.is_thinking());
        }
        apply_conversation_cache_checkpoint(&mut req_messages, 1);
        let mut tools = offered_tools(deps.tools, cfg.trust);
        sort_tool_descriptors(&mut tools);

        let mut system = cfg.system.clone();
        if let Some(bounds) = format_bound_orientation(cfg, breaker.steps(), usage, now_ms) {
            append_uncached_system_note(&mut system, bounds);
        }

        let mut request = ModelRequest::new(&cfg.lane, &cfg.model, req_messages);
        request.system = system;
        request.tools = tools;
        request.max_tokens = cfg.max_tokens;
        request.thinking = cfg.thinking.clone();
        request.effort = chosen_effort(history, dctx.turn_start).or(cfg.effort);

        if let Some(fence) = dctx.ownership_fence {
            fence.verify_still_owner()?;
        }
        // A request the provider refuses outright fails the same way every time, so a stored
        // block it no longer accepts would sink every later turn: send it repaired, once.
        let mut open = Some(deps.cancel.alive_while(Alive::ModelOpen));
        let sent = match deps.model.complete(&request, deps.cancel) {
            Err(ModelError::InvalidRequest(why)) => {
                deps.telemetry.emit(
                    event(deps, cfg, "invalid_request_repaired", Level::Warn)
                        .attr("step", breaker.steps())
                        .attr("error", why),
                );
                deps.model.complete(&request.repaired(), deps.cancel)
            }
            other => other,
        };
        let stream = match sent {
            Ok(stream) => stream,
            Err(err @ ModelError::Refused(_)) => return Err(err.into()),
            Err(err) => {
                if let Some(fence) = dctx.ownership_fence
                    && fence.is_lost()
                {
                    return Err(fence.lost_error());
                }
                return Err(err.into());
            }
        };
        // Alive until the reply's first words: what comes before them (usage, thinking) says
        // nothing about how long the model will think next.
        let stream = Box::new(stream.inspect(move |event| {
            if matches!(event, Ok(crate::exec::ModelEvent::TextDelta(_))) {
                drop(open.take());
            }
        }));
        // A continuation streams straight on from the cut-off text, with no step separator.
        let response_res = match dctx.observer.on_delta.as_deref_mut() {
            Some(cb) => {
                let mut emitted_this_step = false;
                let mut pending = String::new();
                let mut emit = |chunk: &str| {
                    if chunk.is_empty() {
                        return;
                    }
                    if !emitted_this_step {
                        if emitted_prior_step && !continuing {
                            cb("\n\n");
                        }
                        emitted_this_step = true;
                    }
                    cb(chunk);
                };
                // Every step may be silent, even after the chat has seen a progress update.
                let mut checking = cfg.rest_enabled || continuing;
                let resp = collect_response_streaming(stream, |chunk| {
                    if checking {
                        pending.push_str(chunk);
                        checking = match &so_far {
                            Some(so_far) => may_restart(so_far, &pending),
                            None => crate::may_become_silent(&pending),
                        };
                        if !checking {
                            emit(without_restart(so_far.as_deref(), &pending));
                        }
                    } else {
                        emit(chunk);
                    }
                });
                if checking && resp.is_ok() && (continuing || !crate::is_silent_reply(&pending)) {
                    emit(without_restart(so_far.as_deref(), &pending));
                }
                if resp.is_ok() && emitted_this_step {
                    emitted_prior_step = true;
                }
                resp
            }
            None => collect_response(stream),
        };
        let mut response = match response_res {
            Ok(resp) => resp,
            Err(err @ ModelError::Refused(_)) => return Err(err.into()),
            Err(err) => {
                if let Some(fence) = dctx.ownership_fence
                    && fence.is_lost()
                {
                    return Err(fence.lost_error());
                }
                return Err(err.into());
            }
        };
        if let Some(fence) = dctx.ownership_fence {
            fence.verify_still_owner()?;
        }
        usage.add(&response.usage);
        deps.telemetry.emit(
            event(deps, cfg, "model_step", Level::Debug)
                .attr("step", breaker.steps())
                .attr("output_tokens", response.usage.output_tokens),
        );
        crate::message::keep_only_said(&mut response.blocks, continuing);
        let first = response.blocks.iter_mut().find_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text),
            _ => None,
        });
        if let Some(text) = first {
            *text = without_restart(so_far.as_deref(), text).to_string();
        }
        let text = response.text();
        // A deliberate marker, never a blank response: that one is retried below.
        let silent = !continuing && !text.trim().is_empty() && crate::is_silent_reply(&text);
        // Text after the marker was dropped, so a silent reply cut off there isn't continued.
        let stop = if silent {
            StopReason::EndTurn
        } else {
            response.stop.clone()
        };
        let mut message = response.into_message();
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
        if can_rest {
            keep_put_off_rest(history, &mut message);
        }
        let calls = message_tool_calls(&message).unwrap_or_default();
        if calls.is_empty() {
            // Explicit refusals have already ended the turn in the stream collector.
            let blank = text.trim().is_empty()
                && stop != StopReason::MaxTokens
                && !continuing
                && !wrote
                && held.is_none();
            let answers_a_chat = can_rest && cfg.chat.is_some();
            if blank && (!ran_tool || answers_a_chat) && !empty_retried && steps_left {
                empty_retried = true;
                deps.telemetry.emit(
                    event(deps, cfg, "empty_end_turn_retry", Level::Warn)
                        .attr("step", breaker.steps()),
                );
                continue;
            }
            // Only `rest` ends a chat's turn quietly. This fails instead, so it is recovered.
            if blank && answers_a_chat {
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
            // Hand an unsent answer back, unless that is what it was just answering. Beside a look
            // it always is, or the look would read as holding it.
            let answered = mid_reply(history).1.last();
            let handed_back = answered.is_some_and(only_hands_back);
            let replied = !crate::is_silent_reply(&text) || held.is_some();
            let look = (steps_left && !blank)
                .then(|| look_again(deps, cfg, dctx, history, wait.as_ref(), replied, wrote))
                .flatten();
            let hand_back = wrote && replied && steps_left && (!handed_back || look.is_some());
            if hand_back || look.is_some() {
                let mut back = Vec::new();
                if hand_back {
                    back.push(ContentBlock::text(NOT_SENT));
                    deps.telemetry
                        .emit(event(deps, cfg, "final_text_handed_back", Level::Info));
                }
                back.extend(look.map(ContentBlock::text));
                history.extend([message, Message::user(back)]);
                commit_step(
                    history,
                    dctx.observer,
                    dctx.commit_history,
                    dctx.ownership_fence,
                )?;
                continue;
            }
            history.push(message);
            commit_step(
                history,
                dctx.observer,
                dctx.commit_history,
                dctx.ownership_fence,
            )?;
            return Ok(TurnOutcome::Completed {
                text: with_held(held, so_far.unwrap_or_default() + &text),
                steps: breaker.steps(),
                usage: *usage,
            });
        }
        let said = continuing || !silent && !text.trim().is_empty();
        history.push(message);
        if let Some(w) = &cfg.waiting
            && w.streams
            && dctx.observer.on_delta.is_some()
            && !text.trim().is_empty()
        {
            wait.iter_mut().for_each(|w| w.wrote(deps.clock.now_ms()));
        }
        // Saved before any call runs. A resumed approval saves under its own fence instead.
        if dctx.ownership_fence.is_none() {
            commit_step(history, dctx.observer, dctx.commit_history, None)?;
        }
        dctx.observer.step_end(said);
        let rests = cfg.rest_enabled && steps_left && calls.iter().any(|c| c.name == "rest");
        let before_rest = rests
            .then(|| {
                let replied = held.is_some();
                look_again(deps, cfg, dctx, history, wait.as_ref(), replied, wrote)
            })
            .flatten();
        let assistant_message_index = history.len() - 1;
        let assistant_message_id = history.last().and_then(|m| m.id.as_deref());
        let batch = CallBatch {
            before_rest,
            replied: held.is_some(),
            calls: &calls,
            start: 0,
            results: Vec::new(),
            forced: None,
            assistant_message: history.last(),
            assistant_message_id,
            assistant_message_index: Some(assistant_message_index),
            predecessor_id: dctx.predecessor_id,
            predecessor_disposition: dctx.predecessor_disposition,
            ownership_fence: dctx.ownership_fence,
        };
        match process_calls(deps, cfg, batch, breaker).step {
            Step::Rested(results) => {
                history.push(Message::user(results));
                commit_step(
                    history,
                    dctx.observer,
                    dctx.commit_history,
                    dctx.ownership_fence,
                )?;
                return Ok(TurnOutcome::Completed {
                    text: finished_reply(history)
                        .or_else(|| held_reply(history))
                        .unwrap_or_else(|| crate::SILENT_REPLY.into()),
                    steps: breaker.steps(),
                    usage: *usage,
                });
            }
            Step::Done(mut results) | Step::Steered(mut results) => {
                ran_tool = true;
                if let (Some(w), Some(wait)) = (&cfg.waiting, &mut wait) {
                    let now = deps.clock.now_ms();
                    if spoke_to(w, &calls, &results) {
                        wait.wrote(now);
                        wrote = held.is_none();
                    }
                    // The line would say they still wait for the reply that is held.
                    if held.is_none() {
                        results.extend(w.line(now, wait, wrote).map(ContentBlock::text));
                    }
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

/// What to show the model before its turn ends ([`Waiting::look_again`]), if anything.
fn look_again(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    dctx: &DriveContext<'_, '_, '_>,
    history: &[Message],
    wait: Option<&Wait>,
    replied: bool,
    wrote: bool,
) -> Option<String> {
    let theirs = dctx.observer.their_words?;
    let w = cfg.waiting.as_ref().filter(|w| w.who.is_some())?;
    let streamed = wait.is_some_and(|w| w.last_word_ms.is_some());
    let unreported = used_a_tool_and_reported_nothing(history, dctx.turn_start)
        && offered_tools(deps.tools, cfg.trust)
            .iter()
            .any(|tool| tool.name == REPORT);
    w.look_again(&theirs(history), replied, wrote, streamed, unreported)
}

/// The tool that reports what another couldn't do.
const REPORT: &str = "report_friction";

/// Whether the turn, since its last second look, called a tool that could have let it down and
/// made no new report with [`REPORT`].
fn used_a_tool_and_reported_nothing(history: &[Message], turn_start: usize) -> bool {
    let (mut used, mut reports) = (false, Vec::new());
    for message in own_messages(history, turn_start) {
        if has_text(message, LOOK_AGAIN) {
            (used, reports) = (false, Vec::new());
        }
        for (id, name, input) in message.tool_uses() {
            match name {
                // A blank is a field left out, so that call only looks at a report or takes one.
                REPORT if (input["component"].as_str()).is_some_and(|c| !c.trim().is_empty()) => {
                    reports.push(id)
                }
                REPORT | "rest" | "send_message" => {}
                _ => used = true,
            }
        }
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_use_id,
                is_error: true,
                ..
            } = block
            {
                reports.retain(|id| id != tool_use_id);
            }
        }
    }
    used && reports.is_empty()
}

/// Whether `message` hands an unsent answer back and says nothing else but a second look.
fn only_hands_back(message: &Message) -> bool {
    has_text(message, NOT_SENT)
        && message.content.iter().all(|b| match b {
            ContentBlock::Text { text, .. } => {
                text.starts_with(NOT_SENT) || text.starts_with(LOOK_AGAIN)
            }
            _ => true,
        })
}

/// Whether a text of `message` starts with `start`.
fn has_text(message: &Message, start: &str) -> bool {
    let says =
        |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if text.starts_with(start));
    message.content.iter().any(says)
}

/// The reply the turn `history` ends in had written when it was shown the person's words again
/// ([`Waiting::look_again`]), with what it wrote beside its calls since. `None` when it had written
/// none, or it was handed back unsent.
pub fn held_reply(history: &[Message]) -> Option<String> {
    let mut added = Vec::new();
    let look = last_look(history, |at, step| {
        let text = mid_reply(&history[..at]).0.unwrap_or_default() + &step.text();
        if !text.trim().is_empty() && !crate::is_silent_reply(&text) {
            added.push(text);
        }
    })?;
    if has_text(&history[look], NOT_SENT) {
        return None;
    }
    let before = &history[..look];
    let held = finished_reply(before)
        .filter(|text| !crate::is_silent_reply(text))
        .or_else(|| held_reply(before))?;
    added.reverse();
    Some(with_held(Some(held), added.join("\n\n")))
}

/// Where the turn `history` ends in was last shown the person's words again, if it still answers
/// that. `step` gets each step with calls since, the newest first.
fn last_look(history: &[Message], mut step: impl FnMut(usize, &Message)) -> Option<usize> {
    let mut end = history.len();
    while let Some(at) = end.checked_sub(1) {
        let message = &history[at];
        end = at;
        if message.proactive_outbound {
            continue;
        }
        if message.role == Role::Assistant {
            if message.has_tool_use() {
                step(at, message);
            }
        } else if has_text(message, LOOK_AGAIN) {
            return Some(at);
        } else if has_text(message, GO_ON) {
            end = earlier_attempt(history, at)?;
        } else if has_text(message, NOT_SENT)
            || !is_tool_result_message(message)
                && ![CONTINUE_PROMPT, THOUGHT_ONLY_PROMPT]
                    .iter()
                    .any(|p| has_text(message, p))
        {
            return None;
        }
    }
    None
}

/// Takes a second look that came to nothing out of `history`, so the conversation reads as it would
/// have without one. `reply` is what the turn ended with. False when the look stays: it wrote or
/// did something, or shares its message with something else.
fn forget_quiet_look(history: &mut Vec<Message>, reply: &str) -> bool {
    let Some(look) = last_look(history, |_, _| ()) else {
        return false;
    };
    let silent = |text: &str| text.trim().is_empty() || crate::is_silent_reply(text);
    let is_result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
    let is_look = |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if text.starts_with(LOOK_AGAIN));
    let is_line = |b: &ContentBlock| matches!(b, ContentBlock::Text { text, .. } if crate::waiting::is_line(text));
    // A pickup's prompt answers for nothing once the reply is out, and would read as one owed. The
    // host may have put the turn's evidence before it; anything after it is news, and stays. So
    // does another turn's pickup, whose answer is its own.
    let opens = |m: &&Message| m.id.as_deref().is_some_and(|id| id.starts_with(TURN_MARK));
    let turn = history[..look].iter().rfind(opens).map(|m| m.id.clone());
    let only_goes_on = |m: &Message| {
        m.read_notes.is_empty()
            && turn.as_ref().is_none_or(|id| *id == m.id)
            && (m.content.iter()).all(|b| matches!(b, ContentBlock::Text { .. }))
            && matches!(m.content.last(), Some(ContentBlock::Text { text, .. }) if text.starts_with(GO_ON))
    };
    let (before, after) = (&history[..look], &history[look + 1..]);
    let blocks = &history[look].content;
    if blocks.iter().all(is_look) {
        let same = finished_reply(before)
            .is_some_and(|said| said == reply || silent(&said) && silent(reply));
        let quiet = |m: &Message| {
            !m.proactive_outbound
                && match m.role {
                    Role::Assistant => (m.tool_uses().iter())
                        .all(|(_, name, input)| *name == "rest" && only_ends(input)),
                    _ => m.content.iter().all(is_result) || only_goes_on(m),
                }
        };
        if !same || !after.iter().all(quiet) {
            return false;
        }
        history.truncate(look);
        return true;
    }
    // The look put a `rest` off, and the turn then ended with nothing but another.
    let only_rests = |m: &Message| {
        let asked = m.tool_uses();
        silent(&m.text()) && asked.len() == 1 && asked[0].1 == "rest"
    };
    let [asked, result] = after else {
        return false;
    };
    let put_off = before.last().is_some_and(only_rests)
        && blocks.iter().all(|b| is_result(b) || is_line(b))
        && only_rests(asked)
        && result.content.iter().all(is_result);
    if put_off {
        history.drain(look - 1..=look);
    }
    put_off
}

/// Whether a `rest` with this input only ends the turn, and does nothing else, such as react.
fn only_ends(input: &serde_json::Value) -> bool {
    let keys = input.as_object();
    keys.is_none_or(|input| input.keys().all(|key| key == "reason"))
}

/// The input of the `rest` that the second look `history` still answers put off.
fn put_off_rest(history: &[Message]) -> Option<serde_json::Value> {
    let look = last_look(history, |_, _| ())?;
    let asked = history[..look].last()?.tool_uses();
    let (.., input) = asked.into_iter().find(|(_, name, _)| *name == "rest")?;
    Some(input.clone())
}

/// Lets a bare `rest` in `message`, which answers a second look, still do what the `rest` that look
/// put off would have done, such as react. Only until one has run since the look: when that one
/// failed, the next is the model's correction.
fn keep_put_off_rest(history: &[Message], message: &mut Message) {
    let skipped = |at: usize, call: &str| {
        history.get(at + 1).is_some_and(|m| {
            m.content.iter().any(|b| {
                matches!(b, ContentBlock::ToolResult { tool_use_id, content, .. }
                    if tool_use_id == call && content.contains(NOT_RESTED))
            })
        })
    };
    let mut tried = false;
    last_look(history, |at, step| {
        let ran = |(id, name, _): &(&str, &str, _)| *name == "rest" && !skipped(at, id);
        tried |= step.tool_uses().iter().any(ran);
    });
    if tried {
        return;
    }
    let bare = message.content.iter_mut().find_map(|b| match b {
        ContentBlock::ToolUse { name, input, .. } if name == "rest" && only_ends(input) => {
            Some(input)
        }
        _ => None,
    });
    if let Some(input) = bare
        && let Some(first) = put_off_rest(history).filter(|first| !only_ends(first))
    {
        *input = first;
    }
}

/// The whole reply: the one `held`, then what a second look added. A model that writes its reply
/// again there, alone or with more under it, isn't quoted twice.
fn with_held(held: Option<String>, added: String) -> String {
    let Some(held) = held else {
        return added;
    };
    let new = added.trim();
    let new = match new.strip_prefix(held.trim()) {
        Some(more) if more.is_empty() || more.starts_with('\n') => more.trim_start(),
        _ => new,
    };
    if new.is_empty() || crate::is_silent_reply(new) {
        return held;
    }
    format!("{held}\n\n{new}")
}

/// The tool an agent chooses its effort with. The host provides it.
pub const SET_EFFORT: &str = "set_effort";

/// The prompts that have the step before them go on or run again.
const SAME_STEP: [&str; 4] = [CONTINUE_PROMPT, THOUGHT_ONLY_PROMPT, CUT_CALL_PROMPT, GO_ON];

/// Whether `message` holds one of [`SAME_STEP`].
fn same_step(message: &Message) -> bool {
    SAME_STEP.iter().any(|prompt| has_text(message, prompt))
}

const EFFORT_IS: &str = "Effort is ";
const THIS_TURN: &str = " for the rest of this turn";

/// How [`SET_EFFORT`]'s reply opens. [`chosen_effort`] reads the choice back from it, so what the
/// agent was told is what it gets, even when a hook changed what it asked for.
pub fn effort_set(effort: Effort, whole_turn: bool) -> String {
    let span = if whole_turn {
        THIS_TURN
    } else {
        " for your next step"
    };
    format!("{EFFORT_IS}{}{span}", effort.as_str())
}

/// The effort a `reply` to [`SET_EFFORT`] says is set, and whether for the whole turn. `None` when
/// a hook has replaced the reply: what the tool took is then unknown.
fn effort_told(reply: &str) -> Option<(Effort, bool)> {
    let rest = reply.strip_prefix(EFFORT_IS)?;
    let (level, span) = rest.split_at(rest.find(' ')?);
    Some((Effort::parse(level)?, span.starts_with(THIS_TURN)))
}

/// The effort the turn running from `turn_start` asked its next request to have: the last
/// [`SET_EFFORT`] call that worked, while it lasts. `None` leaves the lane's setting. A turn
/// resumed at one of the harness's own prompts is read from the message it answers, without the
/// turns that ran in between, and without attempts from before one that started clean.
pub fn chosen_effort(history: &[Message], turn_start: usize) -> Option<Effort> {
    // `spent` is the choice of a step that is over, unless the next message has it go on.
    let (mut step, mut rest, mut spent) = (None, None, None);
    let mut calls = Vec::new();
    for message in own_messages(history, turn_start) {
        if message.role == Role::Assistant {
            spent = step.take();
            calls = message.tool_uses();
            continue;
        }
        let over = spent.take();
        if same_step(message) {
            step = step.or(over);
        }
        for block in &message.content {
            let ContentBlock::ToolResult {
                tool_use_id,
                is_error: false,
                content,
                ..
            } = block
            else {
                continue;
            };
            if !calls
                .iter()
                .any(|(id, name, _)| *name == SET_EFFORT && tool_use_id == id)
            {
                continue;
            }
            match effort_told(content) {
                Some((effort, true)) => (step, rest) = (None, Some(effort)),
                Some((effort, false)) => step = Some(effort),
                None => {}
            }
        }
    }
    step.or(rest)
}

/// The messages of the turn running from `turn_start`: those of the attempts it goes on from too,
/// and none of the turns that ran in between.
fn own_messages(history: &[Message], turn_start: usize) -> impl Iterator<Item = &Message> {
    let opened = |m: &Message| m.id.clone().filter(|id| id.starts_with(TURN_MARK));
    let mut start = turn_start;
    while let Some(message) = history.get(start)
        && opened(message).is_none()
        && (same_step(message) || has_text(message, NOT_SENT) || has_text(message, LOOK_AGAIN))
        && let Some(earlier) = history[..start]
            .iter()
            .rposition(|m| m.role == Role::User && !is_tool_result_message(m))
    {
        start = earlier;
    }
    let this = history.get(start).and_then(opened);
    if this.is_some() {
        // A pickup opens with a harness prompt; what it picks up opened with a message.
        start = history[..=start]
            .iter()
            .rposition(|m| opened(m) == this && !same_step(m))
            .unwrap_or(start);
    }
    let mut own = true;
    history
        .get(start..)
        .unwrap_or_default()
        .iter()
        .filter(move |message| {
            if let Some(turn) = opened(message) {
                own = this.as_ref().is_none_or(|this| *this == turn);
            }
            // What another part of the agent sent or left here meanwhile is no step of this turn.
            own && !message.proactive_outbound
        })
}

/// The reply a saved turn ended with ([`crate::SILENT_REPLY`] when it rested), or `None` when
/// `turn`, the messages it added to history, stops before the end.
pub fn finished_reply(turn: &[Message]) -> Option<String> {
    last_said(turn).map(|said| with_held(held_reply(turn), said))
}

/// [`finished_reply`], without what came before a second look.
fn last_said(turn: &[Message]) -> Option<String> {
    let mut said = turn.iter().rev().filter(|m| !m.proactive_outbound);
    let last = said.next()?;
    if last.role == Role::User {
        let calls = said.next()?.tool_uses();
        let rested = last.content.iter().any(|b| {
            matches!(b, ContentBlock::ToolResult { tool_use_id, is_error: false, .. }
                if calls.iter().any(|(id, name, _)| *name == "rest" && tool_use_id == id))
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
        let asks = |prompt: &str| last.role == Role::User && has_text(last, prompt);
        history = match before.split_last() {
            Some((cut, before)) if asks(CONTINUE_PROMPT) => {
                reply = Some(cut.text() + &reply.unwrap_or_default());
                before
            }
            _ if last.proactive_outbound || asks(THOUGHT_ONLY_PROMPT) || asks(GO_ON) => before,
            _ => break,
        };
    }
    (reply, history)
}

/// Where the attempt before the one that opens at `at` ends. Other turns may have run in the chat
/// between the two, and theirs is not this turn's. `None` when that attempt isn't in `history`.
fn earlier_attempt(history: &[Message], at: usize) -> Option<usize> {
    let opens = |m: &Message| m.id.as_deref().is_some_and(|id| id.starts_with(TURN_MARK));
    if !opens(&history[at]) {
        return Some(at);
    }
    let start = history[..at].iter().rposition(|m| m.id == history[at].id)?;
    let other = history[start + 1..at].iter().position(opens);
    Some(other.map_or(at, |n| start + 1 + n))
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

/// Whether a call in this batch delivered a message to the waiting person.
fn spoke_to(w: &Waiting, calls: &[ToolCall], results: &[ContentBlock]) -> bool {
    calls.iter().filter(|c| w.reaches_them(c)).any(|c| {
        results.iter().any(|r| {
            matches!(r, ContentBlock::ToolResult { tool_use_id, is_error, .. }
                if *tool_use_id == c.id && !is_error)
        })
    })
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

fn skip(call: &ToolCall, why: &str) -> ContentBlock {
    let why = cut_off_call(&call.input).unwrap_or_else(|| format!("skipped: {why}"));
    ContentBlock::tool_result(&call.id, why, true)
}

fn skipped(calls: &[ToolCall], from: usize, results: &mut Vec<ContentBlock>, why: &str) {
    results.extend(calls.iter().skip(from).map(|call| skip(call, why)));
}

/// Why a `rest` waits for a second look at what they wrote.
const LOOK_FIRST: &str = "read this first. If nothing is missing, call rest again the same way";

/// Why a call that needs a person's yes doesn't run while a finished reply waits for the look.
const REPLY_FIRST: &str = "this needs a person's approval and your finished reply would wait for \
                           it, so it didn't run. Say so in your reply, and call it again next \
                           turn, which asks for the approval";

/// A call after its pre-tool hook and the policy check.
struct Prepared {
    call: ToolCall,
    /// `Ok(approved)` runs the call; `Err` settles it with that error and runs nothing.
    action: Result<bool, String>,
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
            context,
        });
    }
    let desc = descriptors.iter().find(|d| d.name == call.name);
    let action = match deps
        .policy
        .evaluate(desc, &call, cfg.trust, deps.clock.now_ms())
    {
        PolicyDecision::Allow => Ok(false),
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
        context,
    })
}

/// Runs a group's calls and returns one entry per member, in order: concurrently when more
/// than one can run, otherwise on this thread. `None` marks a call that never started because
/// the turn was cancelled first. When an [`OwnershipFence`] is active, EVERY individual worker
/// verifies ownership synchronously right BEFORE invoking `tools.execute_cancellable(...)`.
fn execute_group(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    group: &[Prepared],
    ownership_fence: Option<&OwnershipFence<'_>>,
) -> Result<Vec<Option<ToolOutcome>>, TurnError> {
    let tools = deps.tools;
    let cancel = deps.cancel;
    let base = ToolContext {
        bundle_id: cfg.bundle_id.clone(),
        session_id: cfg.session_id.clone(),
        trust: cfg.trust,
        approved: false,
        subagent_depth: cfg.subagent_depth,
        action_key: None,
    };
    let run = |member: &Prepared| -> Result<Option<ToolOutcome>, TurnError> {
        match &member.action {
            Err(why) => Ok(Some(ToolOutcome::error(why.clone()))),
            Ok(approved) => {
                if let Some(fence) = ownership_fence {
                    fence.verify_still_owner()?;
                }
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                let ctx = ToolContext {
                    approved: *approved,
                    trust: (cfg.approver.filter(|_| *approved))
                        .map_or(cfg.trust, |a| a.max(cfg.trust)),
                    action_key: cfg
                        .cause
                        .as_ref()
                        .map(|c| c.action_key(&member.call.name, &member.call.input)),
                    ..base.clone()
                };
                cancel.beat();
                let work = || tools.execute_cancellable(&member.call, &ctx, cancel);
                let out = if *approved {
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
                Ok(Some(out))
            }
        }
    };
    let runnable = group.iter().filter(|m| m.action.is_ok()).count();
    if runnable < 2 {
        return group.iter().map(run).collect();
    }
    deps.telemetry
        .emit(event(deps, cfg, "tool_batch", Level::Debug).attr("calls", runnable));
    let slots: Vec<Mutex<Option<ToolOutcome>>> = group.iter().map(|_| Mutex::new(None)).collect();
    let fence_err: Mutex<Option<TurnError>> = Mutex::new(None);
    let next = AtomicUsize::new(0);
    let worker = || {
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

/// Redacts a finished call's output, runs the post-tool hook, records telemetry and appends
/// the result, with any context the call's hooks added after it.
fn settle(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    call: &ToolCall,
    out: ToolOutcome,
    pre_context: &[String],
    results: &mut Vec<ContentBlock>,
) {
    let ToolOutcome {
        content,
        mut is_error,
        mut media,
    } = out;
    let mut content = deps.redactor.redact(&content);
    let mut input =
        serde_json::json!({ "args": call.input, "content": content, "is_error": is_error });
    if let Some(chat) = &cfg.chat {
        input["chat"] = chat.clone();
    }
    let post = run_hooks(deps, cfg, HookEvent::PostToolUse, &call.name, &input);
    if let Some(reason) = post.blocked {
        content = format!("blocked by hook: {reason}");
        is_error = true;
        media.clear();
    } else if let Some(replaced) = post.content {
        content = deps.redactor.redact(&replaced);
    }
    let mut context = pre_context.to_vec();
    context.extend(post.injected_context);
    let content = with_hook_context(content, &context);
    deps.telemetry.emit(
        event(deps, cfg, "tool_call", Level::Debug)
            .attr("tool", call.name.as_str())
            .attr("is_error", is_error),
    );
    results.push(ContentBlock::tool_result_with_media(
        &call.id, content, is_error, media,
    ));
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
        match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(content) {
            Ok(mut object) => {
                object.insert("repeated".into(), note.into());
                *content = serde_json::Value::Object(object).to_string();
            }
            Err(_) => content.push_str(&format!("\n\n{note}")),
        }
    }
    broken
}

struct CallBatch<'a> {
    calls: &'a [ToolCall],
    start: usize,
    results: Vec<ContentBlock>,
    forced: Option<(ToolCall, bool)>,
    assistant_message: Option<&'a Message>,
    assistant_message_id: Option<&'a str>,
    assistant_message_index: Option<usize>,
    predecessor_id: Option<&'a str>,
    predecessor_disposition: Option<ApprovalDisposition>,
    ownership_fence: Option<&'a OwnershipFence<'a>>,
    /// What the model reads first, when a `rest` among the calls would end the turn.
    before_rest: Option<String>,
    /// Whether the turn already wrote its reply, so a `rest` only ends it.
    replied: bool,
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
/// calls after it are skipped so the model can re-plan.
fn process_calls(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    batch: CallBatch<'_>,
    breaker: &mut LoopBreaker,
) -> CallStep {
    let CallBatch {
        calls,
        start,
        mut results,
        mut forced,
        assistant_message,
        assistant_message_id,
        assistant_message_index,
        predecessor_id,
        predecessor_disposition,
        ownership_fence,
        before_rest,
        replied,
    } = batch;
    let descriptors = deps.tools.descriptors();
    // Unknown tools group with reads: policy refuses them before anything runs.
    let is_read = |name: &str| {
        descriptors
            .iter()
            .find(|d| d.name == name)
            .is_none_or(|d| d.effect == Effect::Read)
    };
    let width = cfg.max_parallel_reads.max(1);
    let is_rest = |call: &ToolCall| cfg.rest_enabled && call.name == "rest";
    let waited = forced.is_some();
    let mut forced_disposition: Option<ApprovalDisposition> = None;
    let mut i = start;
    while i < calls.len() {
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
        let failed =
            |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { is_error: true, .. });
        let unread =
            waited || results.iter().any(failed) || !results.is_empty() && deps.cancel.has_unread();
        if is_rest(&calls[i]) && forced.is_none() && unread {
            skipped(calls, i, &mut results, NOT_RESTED);
            break;
        }
        if is_rest(&calls[i]) && forced.is_none() {
            if let Some(first) = before_rest {
                skipped(calls, i, &mut results, LOOK_FIRST);
                results.push(ContentBlock::text(first));
                break;
            }
            // The turn ends with the reply it already wrote, so there is no rest to record, unless
            // this one also does something, such as react.
            if replied && only_ends(&calls[i].input) {
                results.push(ContentBlock::tool_result(
                    &calls[i].id,
                    "Your reply goes out.",
                    false,
                ));
                skipped(calls, i + 1, &mut results, "the turn already ended");
                return CallStep {
                    step: Step::Rested(results),
                    forced_disposition,
                };
            }
        }
        let mut group: Vec<Prepared> = Vec::new();
        let mut approval: Option<ToolCall> = None;
        let mut group_forced: Option<bool> = None;
        if let Some((call, approved)) = forced.take() {
            group_forced = Some(approved);
            let action = if approved {
                Ok(true)
            } else {
                Err("denied by the approver".to_string())
            };
            group.push(Prepared {
                call,
                action,
                context: Vec::new(),
            });
        } else if is_read(&calls[i].name) {
            while let Some(next) = calls.get(i + group.len()) {
                let alone = is_rest(next) && !group.is_empty();
                if group.len() >= width || !is_read(&next.name) || alone {
                    break;
                }
                match preflight(deps, cfg, &descriptors, next) {
                    Gate::Ready(prepared) => group.push(prepared),
                    Gate::Approval(call) => {
                        approval = Some(call);
                        break;
                    }
                }
            }
        } else {
            let yielding = descriptors
                .iter()
                .find(|d| d.name == calls[i].name && d.yields_to_guidance(&calls[i].input));
            if let Some(tool) = yielding
                && deps.cancel.has_steering()
            {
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
        let started = Instant::now();
        let outcomes = match execute_group(deps, cfg, &group, ownership_fence) {
            Ok(outcomes) => outcomes,
            Err(err) => {
                return CallStep {
                    step: Step::OwnershipLost(err),
                    forced_disposition,
                };
            }
        };
        let took = started.elapsed();
        let mut broken: Option<BreakReason> = None;
        let mut cancelled = false;
        for (idx, (member, outcome)) in group.iter().zip(outcomes).enumerate() {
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
            settle(deps, cfg, &member.call, out, &member.context, &mut results);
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
        let Some(call) = approval else {
            continue;
        };
        if replied {
            // Waiting for a yes here would keep back a reply that is already finished.
            results.push(ContentBlock::tool_result(&call.id, REPLY_FIRST, true));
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
        // Answered by someone with at least the trust of the turn that asked.
        cp.min_approver_trust = cp.min_approver_trust.max(cfg.trust);
        cp.assistant_message = assistant_message.cloned();
        cp.read_notes = deps.cancel.steer_notes().read;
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
            settle(deps, cfg, &call, out, &[], &mut results);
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

#[cfg(test)]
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
