//! Native in-process sub-agents: fresh history, narrowed tools, strict budgets, and a
//! terminal result for every child, so none can look like it is running forever.

use crate::exec::given;
use crate::exec::{
    Alive, CancelToken, Clock, ModelExecutor, Rng, SpawnError, SubagentHandle, SubagentResult,
    SubagentSpawner, SubagentSpec, SubagentState, SubagentStatus, ToolCall, ToolContext,
    ToolExecutor, ToolOutcome, Trust, Usage, helper_tools,
};
use crate::hooks::Hooks;
use crate::message::{ContentBlock, Effect, Message, Role, ToolDescriptor};
use crate::policy::{MemoryApprovalStore, PolicyEngine};
use crate::redact::SecretRedactor;
use crate::telemetry::TelemetrySink;
use crate::turn::{TurnConfig, TurnDeps, TurnError, TurnObserver, TurnOutcome, run_turn_counted};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long one `subagent_wait` blocks by default, and at most.
pub const DEFAULT_SUBAGENT_WAIT_MS: u64 = 300_000;
pub const MAX_SUBAGENT_WAIT_MS: u64 = 600_000;

/// How often a blocking wait looks at the parent turn's cancel and steering signals.
const WAIT_SLICE: Duration = Duration::from_millis(100);

/// Exposes only the allowed subset of a parent's tools.
pub struct NarrowedTools {
    inner: Arc<dyn ToolExecutor>,
    allowed: Vec<String>,
}

impl NarrowedTools {
    pub fn new(inner: Arc<dyn ToolExecutor>, allowed: Vec<String>) -> Self {
        Self { inner, allowed }
    }
}

impl ToolExecutor for NarrowedTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.inner
            .descriptors()
            .into_iter()
            .filter(|d| self.allowed.contains(&d.name))
            .collect()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        if !self.allowed.contains(&call.name) {
            return ToolOutcome::error(format!(
                "tool `{}` is not available to this sub-agent",
                call.name
            ));
        }
        self.inner.execute_cancellable(call, ctx, cancel)
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        if !self.allowed.iter().any(|allowed| allowed == tool) {
            return None;
        }
        self.inner.why_missing(tool)
    }
}

pub struct SubagentRuntime {
    pub model: Arc<dyn ModelExecutor>,
    pub tools: Arc<dyn ToolExecutor>,
    pub policy: PolicyEngine,
    pub hooks: Arc<Hooks>,
    pub redactor: Arc<SecretRedactor>,
    pub clock: Arc<dyn Clock>,
    pub rng: Arc<dyn Rng>,
    pub telemetry: Arc<dyn TelemetrySink>,
    /// Template for lane, model, system prompt and trust. The child never exceeds its trust.
    pub base: TurnConfig,
    pub max_depth: u32,
}

struct Child {
    cancel: CancelToken,
    result: Option<SubagentResult>,
}

/// Every child this spawner issued, with its result once it has one.
#[derive(Default)]
struct Children {
    table: Mutex<HashMap<String, Child>>,
    finished: Condvar,
}

impl Children {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Child>> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a child's result. The first result recorded is final.
    fn finish(&self, id: &str, result: SubagentResult) {
        if let Some(child) = self.lock().get_mut(id)
            && child.result.is_none()
        {
            child.result = Some(result);
        }
        self.finished.notify_all();
    }

    fn state_of(table: &HashMap<String, Child>, id: &str) -> SubagentState {
        match table.get(id) {
            None => SubagentState::Unknown,
            Some(Child {
                result: Some(result),
                ..
            }) => SubagentState::Finished(result.clone()),
            Some(_) => SubagentState::Running,
        }
    }

    /// Blocks until `id` finishes or `timeout` passes; `None` waits as long as it takes.
    fn wait(&self, id: &str, timeout: Option<Duration>) -> SubagentState {
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        let mut table = self.lock();
        loop {
            let state = Self::state_of(&table, id);
            if !matches!(state, SubagentState::Running) {
                return state;
            }
            table = match (timeout, deadline) {
                (Some(_), Some(deadline)) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return state;
                    }
                    self.finished
                        .wait_timeout(table, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                _ => self
                    .finished
                    .wait(table)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }
}

fn ended(status: SubagentStatus, summary: impl Into<String>) -> SubagentResult {
    SubagentResult {
        status,
        summary: summary.into(),
        artifacts: Vec::new(),
        evidence_refs: Vec::new(),
        usage: Usage::default(),
    }
}

/// Runs each child on its own thread and keeps every child's result, so a finished child is
/// never reported as running. Dropping the spawner cancels children that are still running.
pub struct LoopSubagentSpawner {
    rt: Arc<SubagentRuntime>,
    seq: AtomicU64,
    children: Arc<Children>,
}

impl LoopSubagentSpawner {
    pub fn new(rt: SubagentRuntime) -> Self {
        Self {
            rt: Arc::new(rt),
            seq: AtomicU64::new(1),
            children: Arc::default(),
        }
    }

    /// Blocks until the sub-agent finishes and returns its result; `None` for an id this
    /// spawner never issued.
    pub fn wait(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        match self.children.wait(&handle.id, None) {
            SubagentState::Finished(result) => Some(result),
            SubagentState::Running | SubagentState::Unknown => None,
        }
    }
}

impl Drop for LoopSubagentSpawner {
    fn drop(&mut self) {
        for child in self.children.lock().values() {
            if child.result.is_none() {
                child.cancel.cancel();
            }
        }
    }
}

fn run_child(
    rt: &SubagentRuntime,
    spec: &SubagentSpec,
    cfg: TurnConfig,
    cancel: &CancelToken,
) -> SubagentResult {
    let approvals = MemoryApprovalStore::default();
    let child_tools = NarrowedTools::new(rt.tools.clone(), spec.allowed_tools.clone());
    let deps = TurnDeps {
        model: rt.model.as_ref(),
        tools: &child_tools,
        hooks: &rt.hooks,
        policy: &rt.policy,
        approvals: &approvals,
        telemetry: rt.telemetry.as_ref(),
        redactor: &rt.redactor,
        clock: rt.clock.as_ref(),
        rng: rt.rng.as_ref(),
        cancel,
    };
    let mut history: Vec<Message> = spec.context_slice.clone();
    let mut usage = Usage::default();
    let mut taken_over = None;
    let result = run_turn_counted(
        &deps,
        &cfg,
        &mut history,
        Message::user_text(spec.task.clone()),
        TurnObserver {
            taken_over: Some(&mut taken_over),
            ..TurnObserver::default()
        },
        &mut usage,
    );
    child_result(result, &history, taken_over, usage, cancel.is_cancelled())
}

/// What a child's parent is told of the turn it ran: `history` is the child's own,
/// `taken_over` what its [`TurnObserver`] was told, `usage` what it spent, and `cancelled` says
/// its parent stopped it.
pub fn child_result(
    ran: Result<TurnOutcome, TurnError>,
    history: &[Message],
    taken_over: Option<String>,
    usage: Usage,
    cancelled: bool,
) -> SubagentResult {
    let stopped_short = |why: &str| stopped_short(why, history, taken_over.as_deref());
    let (status, summary) = match ran {
        Ok(TurnOutcome::Completed { text, .. }) => (SubagentStatus::Completed, text),
        Ok(TurnOutcome::AwaitingApproval(cp)) => (
            SubagentStatus::BlockedOnApproval,
            format!(
                "blocked: `{}` needs an approval a sub-agent cannot give",
                cp.tool_call.name
            ),
        ),
        Ok(TurnOutcome::LoopBroken { reason, .. }) => (
            SubagentStatus::BudgetExceeded,
            stopped_short(&format!("stopped: {reason}")),
        ),
        Ok(TurnOutcome::BudgetExceeded { .. }) => (
            SubagentStatus::BudgetExceeded,
            stopped_short("step or token budget exhausted"),
        ),
        Ok(TurnOutcome::TimedOut { .. }) => (SubagentStatus::TimedOut, stopped_short("timed out")),
        Ok(TurnOutcome::Cancelled) => (SubagentStatus::Cancelled, "cancelled".into()),
        // A provider call cut short by this child's own cancel is a cancellation, not a fault.
        Err(_) if cancelled => (SubagentStatus::Cancelled, "cancelled".into()),
        Err(e) => (SubagentStatus::Failed, stopped_short(&e.to_string())),
    };
    SubagentResult {
        status,
        summary,
        artifacts: Vec::new(),
        evidence_refs: successful_tool_ids(history),
        usage,
    }
}

/// `why` a child stopped before its answer, the tools that had worked for it, in the order it
/// first used them, and the reply it was in the middle of or else the last thing it said, with
/// the label of the older model that wrote it if one did.
fn stopped_short(why: &str, history: &[Message], taken_over: Option<&str>) -> String {
    let label = taken_over.map_or_else(String::new, |label| format!("\n\n{label}"));
    let mut pending = HashMap::new();
    let mut used: Vec<(&str, usize)> = Vec::new();
    for block in history.iter().flat_map(|m| &m.content) {
        match block {
            ContentBlock::ToolUse { id, name, .. } => {
                pending.insert(id.as_str(), name.as_str());
                if !used.iter().any(|(tool, _)| *tool == name) {
                    used.push((name, 0));
                }
            }
            ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                ..
            } => {
                if let Some(name) = pending.remove(tool_use_id.as_str())
                    && !is_error
                    && let Some((_, times)) = used.iter_mut().find(|(tool, _)| *tool == name)
                {
                    *times += 1;
                }
            }
            _ => {}
        }
    }
    let used: Vec<String> = used
        .into_iter()
        .filter(|(_, times)| *times > 0)
        .map(|(tool, times)| match times {
            1 => tool.to_string(),
            _ => format!("{tool} ({times} times)"),
        })
        .collect();
    let mut told = why.to_string();
    if !used.is_empty() {
        told += &format!(", after using {}", used.join(", "));
    }
    if let Some(said) = crate::turn::mid_reply(history).0 {
        return told + &format!(", in the middle of this reply:\n\n{said}{label}");
    }
    let said = history.iter().filter(|m| m.role == Role::Assistant);
    let mut said = said.map(Message::text).filter(|t| !t.trim().is_empty());
    match said.next_back() {
        Some(said) => told + &format!(". The last thing it said:\n\n{said}{label}"),
        None => told,
    }
}

fn successful_tool_ids(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error: false,
                ..
            } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

impl SubagentSpawner for LoopSubagentSpawner {
    fn spawn(
        &self,
        spec: SubagentSpec,
        parent: &ToolContext,
    ) -> Result<SubagentHandle, SpawnError> {
        if parent.subagent_depth + 1 > self.rt.max_depth {
            return Err(SpawnError::DepthLimit);
        }
        let trust = parent.trust.min(self.rt.base.trust);
        let held: Vec<String> = helper_tools(self.rt.tools.as_ref(), trust)
            .into_iter()
            .map(|d| d.name)
            .collect();
        if let Some(missing) = spec.allowed_tools.iter().find(|t| !held.contains(t)) {
            return Err(SpawnError::CapabilityEscalation(missing.clone()));
        }
        let id = format!("sub-{}", self.seq.fetch_add(1, Ordering::SeqCst));
        let cancel = CancelToken::new();
        self.children.lock().insert(
            id.clone(),
            Child {
                cancel: cancel.clone(),
                result: None,
            },
        );

        let mut cfg = self.rt.base.clone();
        cfg.bundle_id = parent.bundle_id.clone();
        cfg.session_id = format!("{}/{id}", parent.session_id);
        cfg.trust = trust;
        cfg.subagent_depth = parent.subagent_depth + 1;
        cfg.step_budget = spec.max_steps;
        cfg.token_budget = spec.max_tokens;
        cfg.deadline_ms = spec
            .timeout_ms
            .map(|ms| self.rt.clock.now_ms().saturating_add(ms));

        let rt = self.rt.clone();
        let children = self.children.clone();
        let child_id = id.clone();
        let started = std::thread::Builder::new()
            .name(format!("ouro-{id}"))
            .spawn(move || {
                let ran = crate::panics::catch(|| run_child(&rt, &spec, cfg, &cancel));
                let result = ran.unwrap_or_else(|said| {
                    let why = format!("the sub-agent hit a bug and stopped: {said}");
                    ended(SubagentStatus::Interrupted, why)
                });
                children.finish(&child_id, result);
            });
        if let Err(e) = started {
            self.children.finish(
                &id,
                ended(
                    SubagentStatus::Failed,
                    format!("the sub-agent could not start: {e}"),
                ),
            );
        }
        Ok(SubagentHandle { id })
    }

    fn status(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        match self.state(handle) {
            SubagentState::Finished(result) => Some(result),
            SubagentState::Running | SubagentState::Unknown => None,
        }
    }

    fn cancel(&self, handle: &SubagentHandle) -> bool {
        match self.children.lock().get(&handle.id) {
            Some(child) => {
                child.cancel.cancel();
                true
            }
            None => false,
        }
    }

    fn beats(&self, handle: &SubagentHandle) -> u64 {
        let table = self.children.lock();
        table.get(&handle.id).map_or(0, |c| c.cancel.beats())
    }

    fn state(&self, handle: &SubagentHandle) -> SubagentState {
        Children::state_of(&self.children.lock(), &handle.id)
    }

    fn wait_timeout(&self, handle: &SubagentHandle, timeout: Duration) -> SubagentState {
        self.children.wait(&handle.id, Some(timeout))
    }
}

/// Adds `subagent_spawn`, `subagent_wait` and `subagent_cancel` in front of
/// a tool set.
pub struct SubagentTools {
    inner: Arc<dyn ToolExecutor>,
    spawner: Arc<dyn SubagentSpawner>,
}

impl SubagentTools {
    pub fn new(inner: Arc<dyn ToolExecutor>, spawner: Arc<dyn SubagentSpawner>) -> Self {
        Self { inner, spawner }
    }

    /// What a child gets when the call names no tools: the read-only ones a turn at `trust` holds,
    /// and its web lookups where that trust lets it use them.
    fn default_tools(&self, trust: Trust) -> Vec<String> {
        let mut names: Vec<String> = helper_tools(self.inner.as_ref(), trust)
            .into_iter()
            .filter(|d| d.effect == Effect::Read || (d.looks_up_web && trust >= Trust::Friend))
            .map(|d| d.name)
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// The tools of the wrapped set that look things up on the web.
    fn web_tools(&self) -> Vec<String> {
        let all = self.inner.descriptors().into_iter();
        all.filter(|d| d.looks_up_web).map(|d| d.name).collect()
    }

    fn spawn(&self, a: &Value, ctx: &ToolContext) -> ToolOutcome {
        let Some(task) = a.get("task").and_then(Value::as_str) else {
            return ToolOutcome::error("`task` is required");
        };
        let mut kept_back = Vec::new();
        let allowed = match a.get("allowed_tools") {
            None | Some(Value::Null) => self.default_tools(ctx.trust),
            // Some models fill every field, so a list of blanks names no tools.
            Some(Value::Array(names))
                if !names.is_empty()
                    && names
                        .iter()
                        .all(|n| n.as_str().is_some_and(|n| n.trim().is_empty())) =>
            {
                self.default_tools(ctx.trust)
            }
            Some(Value::Array(names)) => {
                let Some(mut names) = names
                    .iter()
                    .map(|n| n.as_str().map(String::from))
                    .collect::<Option<Vec<_>>>()
                else {
                    return ToolOutcome::error("`allowed_tools` must be an array of tool names");
                };
                // One that isn't there at all is still named, so the spawner refuses it.
                let all = self.inner.descriptors();
                let refused = |n: &String| {
                    all.iter().any(|d| d.name == *n)
                        && !all
                            .iter()
                            .any(|d| d.name == *n && d.held_by_helper(ctx.trust))
                };
                names.sort();
                names.dedup();
                (kept_back, names) = names.into_iter().partition(refused);
                names
            }
            Some(_) => {
                return ToolOutcome::error("`allowed_tools` must be an array of tool names");
            }
        };
        let spec = SubagentSpec {
            task: task.to_string(),
            context_slice: Vec::new(),
            allowed_tools: allowed.clone(),
            max_steps: given(a, "max_steps")
                .and_then(Value::as_u64)
                .map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
            max_tokens: given(a, "max_tokens").and_then(Value::as_u64),
            timeout_ms: given(a, "timeout_ms").and_then(Value::as_u64),
            sandbox_profile: a
                .get("sandbox_profile")
                .and_then(Value::as_str)
                .filter(|profile| !profile.trim().is_empty())
                .unwrap_or("inherit")
                .to_string(),
        };
        match self.spawner.spawn(spec, ctx) {
            Ok(h) => {
                let mut reply = json!({
                    "id": h.id,
                    "tools": allowed,
                    "next": "call subagent_wait with this id to get the result",
                });
                let mut notes = Vec::new();
                if !kept_back.is_empty() {
                    notes.push(format!(
                        "the child does not have {}: your turn's {:?} trust can't use {} either",
                        kept_back.join(" or "),
                        ctx.trust,
                        if kept_back.len() == 1 { "it" } else { "them" }
                    ));
                } else if allowed.is_empty() {
                    notes.push(
                        "`allowed_tools` was empty, so this child has no tools. If it needs any, cancel it and start it again: leave `allowed_tools` out for all your read-only tools and Friend-trusted web lookups, or name the ones it needs.".to_string()
                    );
                }
                let mut missing = self.web_tools();
                missing.retain(|t| !allowed.contains(t) && !kept_back.contains(t));
                if !missing.is_empty() && ctx.trust < Trust::Friend {
                    notes.push(
                        "the child can't search or open web pages: that needs Friend trust, in your turn too".to_string()
                    );
                } else if !missing.is_empty() {
                    notes.push(format!(
                        "the child does not have {}. If its task needs the web, cancel it and spawn it again with them in allowed_tools",
                        missing.join(" or ")
                    ));
                }
                if !notes.is_empty() {
                    reply["note"] = json!(notes.join(" "));
                }
                ToolOutcome::ok(reply.to_string())
            }
            Err(e) => ToolOutcome::error(e.to_string()),
        }
    }

    /// Blocks in short slices so a cancelled or redirected parent turn stops waiting promptly.
    fn wait(
        &self,
        handle: &SubagentHandle,
        a: &Value,
        reader: &str,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let wait_ms = given(a, "timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_SUBAGENT_WAIT_MS)
            .clamp(1, MAX_SUBAGENT_WAIT_MS);
        let limit = Duration::from_millis(wait_ms);
        let _within = cancel.within(limit, Alive::Helper);
        let deadline = Instant::now() + limit;
        let mut beats = 0;
        loop {
            let now = self.spawner.beats(handle);
            if std::mem::replace(&mut beats, now) != now {
                cancel.beat();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let state = self.spawner.wait_timeout(handle, left.min(WAIT_SLICE));
            let interrupted = if cancel.is_cancelled() {
                Some("your turn was cancelled")
            } else if cancel.has_unread() {
                Some("new guidance arrived")
            } else if self.spawner.leaving() || cancel.is_paused() && cancel.must_stop() {
                Some("the daemon is about to restart, and the sub-agent goes on after that")
            } else {
                None
            };
            match state {
                SubagentState::Running if interrupted.is_none() && !left.is_zero() => continue,
                SubagentState::Running => {
                    let note = interrupted.unwrap_or("the wait ended");
                    let stands = match self.spawner.left(handle) {
                        true => {
                            "the daemon that ran the sub-agent has stopped, and it goes on from its last saved step once one starts"
                        }
                        false => "the sub-agent is still running",
                    };
                    return ToolOutcome::ok(
                        json!({
                            "id": handle.id,
                            "status": "running",
                            "note": format!("{note}; {stands}"),
                            "next": "call subagent_wait again, or subagent_cancel to stop it",
                        })
                        .to_string(),
                    );
                }
                SubagentState::Finished(result) => {
                    crate::exec::report_read(&handle.id, reader, cancel.message().as_deref());
                    return ToolOutcome::ok(serde_json::to_string(&result).unwrap_or_default());
                }
                SubagentState::Unknown => {
                    return ToolOutcome::error(format!(
                        "no sub-agent `{}`; use an id that subagent_spawn returned",
                        handle.id
                    ));
                }
            }
        }
    }
}

impl ToolExecutor for SubagentTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let id_only = json!({
            "type": "object",
            "required": ["id"],
            "properties": {"id": {"type": "string", "description": "Id returned by subagent_spawn."}}
        });
        let web = match self.web_tools() {
            web if web.is_empty() => String::new(),
            web => format!(" and, with Friend trust or more, {}", web.join(" and ")),
        };
        let mut all = self.inner.descriptors();
        all.push(ToolDescriptor::new(
            "subagent_spawn",
            format!("Start a child agent on a self-contained task, with its own history. It runs until it is done, however long that takes, and is stopped only if it stands still or goes round in circles. It can use your read-only tools{web}, or exactly the tools allowed_tools names, which must be tools you hold. Returns the child's id at once; pass it to subagent_wait for the result."),
            json!({
                "type": "object",
                "required": ["task"],
                "properties": {
                    "task": {"type": "string", "description": "Self-contained objective for the sub-agent."},
                    "allowed_tools": {"type": "array", "items": {"type": "string"}, "description": format!("Names of your tools the child may use. Omit to grant all your read-only tools{web}; an empty list grants none.")},
                    "max_steps": {"type": "integer", "description": "Most model steps it may take. Omit for no limit."},
                    "max_tokens": {"type": "integer", "description": "Most input and output tokens it may use together. Omit for no limit."},
                    "timeout_ms": {"type": "integer", "description": "Milliseconds it may run. Omit for no limit."},
                    "sandbox_profile": {"type": "string"}
                }
            }),
        ));
        all.push(ToolDescriptor::new(
            "subagent_wait",
            "Wait for a child agent to finish and return its result: status, summary, and the ids of the tool calls that back it. Blocks for up to timeout_ms (default 300000, at most 600000), and returns early if your turn is cancelled or new guidance arrives. If the child is still running when the wait ends, it says so and you can wait again.",
            json!({
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": {"type": "string", "description": "Id returned by subagent_spawn."},
                    "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_SUBAGENT_WAIT_MS, "description": "Longest wait in milliseconds (default 300000)."}
                }
            }),
        ));
        all.push(ToolDescriptor::new(
            "subagent_cancel",
            "Cancel a running child agent when its work is no longer needed. It stops at its next step and reports a cancelled result. Returns whether the id names a child of yours.",
            id_only,
        ));
        all
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.inner.why_missing(tool)
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let handle = || {
            call.input
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .map(|id| SubagentHandle { id: id.to_string() })
                .ok_or_else(|| ToolOutcome::error("`id` (string) is required"))
        };
        match call.name.as_str() {
            "subagent_spawn" => self.spawn(&call.input, ctx),
            "subagent_wait" => match handle() {
                Ok(h) => self.wait(&h, &call.input, &ctx.session_id, cancel),
                Err(e) => e,
            },
            "subagent_cancel" => match handle() {
                Ok(h) => ToolOutcome::ok(
                    json!({ "id": h.id, "cancelled": self.spawner.cancel(&h) }).to_string(),
                ),
                Err(e) => e,
            },
            _ => self.inner.execute_cancellable(call, ctx, cancel),
        }
    }
}
