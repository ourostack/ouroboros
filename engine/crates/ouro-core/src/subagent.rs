//! Native in-process sub-agents: fresh history, narrowed tools, strict budgets.

use crate::exec::{
    CancelToken, Clock, ModelExecutor, Rng, SpawnError, SubagentHandle, SubagentResult,
    SubagentSpawner, SubagentSpec, SubagentStatus, ToolCall, ToolContext, ToolExecutor,
    ToolOutcome, Usage,
};
use crate::hooks::Hooks;
use crate::message::{ContentBlock, Message, ToolDescriptor};
use crate::policy::{MemoryApprovalStore, PolicyEngine};
use crate::redact::SecretRedactor;
use crate::telemetry::TelemetrySink;
use crate::turn::{TurnConfig, TurnDeps, TurnOutcome, run_turn};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Sensible default sub-agent budgets for modern long-horizon tasks.
pub const DEFAULT_SUBAGENT_MAX_STEPS: u32 = 24;
pub const DEFAULT_SUBAGENT_MAX_TOKENS: u64 = 160_000;
pub const DEFAULT_SUBAGENT_TIMEOUT_MS: u64 = 300_000;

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
        if !self.allowed.contains(&call.name) {
            return ToolOutcome::error(format!(
                "tool `{}` is not available to this sub-agent",
                call.name
            ));
        }
        self.inner.execute(call, ctx)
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

pub struct LoopSubagentSpawner {
    rt: Arc<SubagentRuntime>,
    seq: AtomicU64,
    running: Mutex<HashMap<String, JoinHandle<SubagentResult>>>,
    done: Mutex<HashMap<String, SubagentResult>>,
    cancels: Mutex<HashMap<String, CancelToken>>,
}

impl LoopSubagentSpawner {
    pub fn new(rt: SubagentRuntime) -> Self {
        Self {
            rt: Arc::new(rt),
            seq: AtomicU64::new(1),
            running: Mutex::default(),
            done: Mutex::default(),
            cancels: Mutex::default(),
        }
    }

    /// Blocks until the sub-agent finishes and returns its persisted result.
    pub fn wait(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        let join = self.running.lock().ok()?.remove(&handle.id);
        if let Some(join) = join {
            let result = join.join().ok()?;
            self.done.lock().ok()?.insert(handle.id.clone(), result);
        }
        self.done.lock().ok()?.get(&handle.id).cloned()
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
    let result = run_turn(
        &deps,
        &cfg,
        &mut history,
        Message::user_text(spec.task.clone()),
    );
    let evidence_refs = successful_tool_ids(&history);
    let (status, summary, usage) = match result {
        Ok(TurnOutcome::Completed { text, usage, .. }) => (SubagentStatus::Completed, text, usage),
        Ok(TurnOutcome::AwaitingApproval(cp)) => (
            SubagentStatus::BlockedOnApproval,
            format!(
                "blocked: `{}` needs an approval a sub-agent cannot give",
                cp.tool_call.name
            ),
            Usage::default(),
        ),
        Ok(TurnOutcome::LoopBroken { reason, usage }) => (
            SubagentStatus::BudgetExceeded,
            format!("stopped: {reason}"),
            usage,
        ),
        Ok(TurnOutcome::BudgetExceeded { usage }) => (
            SubagentStatus::BudgetExceeded,
            "token budget exhausted".into(),
            usage,
        ),
        Ok(TurnOutcome::TimedOut { usage }) => {
            (SubagentStatus::TimedOut, "timed out".into(), usage)
        }
        Ok(TurnOutcome::Cancelled) => (
            SubagentStatus::Cancelled,
            "cancelled".into(),
            Usage::default(),
        ),
        Err(e) => (SubagentStatus::Failed, e.to_string(), Usage::default()),
    };
    SubagentResult {
        status,
        summary,
        artifacts: Vec::new(),
        evidence_refs,
        usage,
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
        let held: Vec<String> = self
            .rt
            .tools
            .descriptors()
            .into_iter()
            .map(|d| d.name)
            .collect();
        if let Some(missing) = spec.allowed_tools.iter().find(|t| !held.contains(t)) {
            return Err(SpawnError::CapabilityEscalation(missing.clone()));
        }
        let id = format!("sub-{}", self.seq.fetch_add(1, Ordering::SeqCst));
        let cancel = CancelToken::new();
        if let Ok(mut c) = self.cancels.lock() {
            c.insert(id.clone(), cancel.clone());
        }

        let mut cfg = self.rt.base.clone();
        cfg.bundle_id = parent.bundle_id.clone();
        cfg.session_id = format!("{}/{id}", parent.session_id);
        cfg.trust = parent.trust.min(self.rt.base.trust);
        cfg.subagent_depth = parent.subagent_depth + 1;
        cfg.breaker.max_steps = spec.max_steps;
        cfg.token_budget = Some(spec.max_tokens);
        cfg.deadline_ms = Some(self.rt.clock.now_ms().saturating_add(spec.timeout_ms));

        let rt = self.rt.clone();
        let join = std::thread::spawn(move || run_child(&rt, &spec, cfg, &cancel));
        if let Ok(mut r) = self.running.lock() {
            r.insert(id.clone(), join);
        }
        Ok(SubagentHandle { id })
    }

    fn status(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        if let Ok(mut running) = self.running.lock()
            && running.get(&handle.id).is_some_and(|j| j.is_finished())
            && let Some(join) = running.remove(&handle.id)
            && let (Ok(result), Ok(mut done)) = (join.join(), self.done.lock())
        {
            done.insert(handle.id.clone(), result);
        }
        self.done.lock().ok()?.get(&handle.id).cloned()
    }

    fn cancel(&self, handle: &SubagentHandle) -> bool {
        match self
            .cancels
            .lock()
            .ok()
            .and_then(|c| c.get(&handle.id).cloned())
        {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }
}

/// Adds `subagent_spawn`, `subagent_status` and `subagent_cancel` in front of a tool set.
pub struct SubagentTools {
    inner: Arc<dyn ToolExecutor>,
    spawner: Arc<dyn SubagentSpawner>,
}

impl SubagentTools {
    pub fn new(inner: Arc<dyn ToolExecutor>, spawner: Arc<dyn SubagentSpawner>) -> Self {
        Self { inner, spawner }
    }
}

impl ToolExecutor for SubagentTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut all = self.inner.descriptors();
        all.push(ToolDescriptor::new(
            "subagent_spawn",
            "Run a child agent with its own history, a narrowed subset of your tools, and bounded step/token/time budgets (defaults: 24 steps, 160000 tokens, 300000 ms).",
            json!({
                "type": "object",
                "required": ["task"],
                "properties": {
                    "task": {"type": "string", "description": "Self-contained objective for the sub-agent."},
                    "allowed_tools": {"type": "array", "items": {"type": "string"}, "description": "Subset of parent tool names granted to the child."},
                    "max_steps": {"type": "integer", "description": "Maximum model steps (default 24)."},
                    "max_tokens": {"type": "integer", "description": "Maximum combined input+output tokens (default 160000)."},
                    "timeout_ms": {"type": "integer", "description": "Wall-clock timeout in milliseconds (default 300000)."},
                    "sandbox_profile": {"type": "string"}
                }
            }),
        ));
        for (name, text) in [
            (
                "subagent_status",
                "Report a sub-agent's typed result, or that it is still running.",
            ),
            ("subagent_cancel", "Cancel a running sub-agent."),
        ] {
            all.push(ToolDescriptor::new(
                name,
                text,
                json!({"type": "object", "required": ["id"], "properties": {"id": {"type": "string"}}}),
            ));
        }
        all
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let id = || SubagentHandle {
            id: call
                .input
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        };
        match call.name.as_str() {
            "subagent_spawn" => {
                let a = &call.input;
                let Some(task) = a.get("task").and_then(Value::as_str) else {
                    return ToolOutcome::error("`task` is required");
                };
                let allowed = a
                    .get("allowed_tools")
                    .and_then(Value::as_array)
                    .map(|v| {
                        v.iter()
                            .filter_map(|s| s.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let spec = SubagentSpec {
                    task: task.to_string(),
                    context_slice: Vec::new(),
                    allowed_tools: allowed,
                    max_steps: a
                        .get("max_steps")
                        .and_then(Value::as_u64)
                        .unwrap_or(u64::from(DEFAULT_SUBAGENT_MAX_STEPS))
                        as u32,
                    max_tokens: a
                        .get("max_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(DEFAULT_SUBAGENT_MAX_TOKENS),
                    timeout_ms: a
                        .get("timeout_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(DEFAULT_SUBAGENT_TIMEOUT_MS),
                    sandbox_profile: a
                        .get("sandbox_profile")
                        .and_then(Value::as_str)
                        .unwrap_or("inherit")
                        .to_string(),
                };
                match self.spawner.spawn(spec, ctx) {
                    Ok(h) => ToolOutcome::ok(json!({ "id": h.id }).to_string()),
                    Err(e) => ToolOutcome::error(e.to_string()),
                }
            }
            "subagent_status" => match self.spawner.status(&id()) {
                Some(r) => ToolOutcome::ok(serde_json::to_string(&r).unwrap_or_default()),
                None => ToolOutcome::ok(json!({ "status": "running" }).to_string()),
            },
            "subagent_cancel" => {
                ToolOutcome::ok(json!({ "cancelled": self.spawner.cancel(&id()) }).to_string())
            }
            _ => self.inner.execute(call, ctx),
        }
    }
}
