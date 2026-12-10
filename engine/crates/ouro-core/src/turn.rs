//! The single unified turn loop used by every entry point, including resume after approval
//! and in-process sub-agents.

use crate::breaker::{BreakReason, BreakerConfig, LoopBreaker};
use crate::exec::{
    CancelToken, Clock, DEFAULT_MAX_TOKENS, Effort, ModelError, ModelExecutor, ModelRequest, Rng,
    StopReason, SystemBlock, ThinkingConfig, ToolCall, ToolContext, ToolExecutor, Trust, Usage,
    collect_response, collect_response_streaming,
};
use crate::hooks::{HookEvent, Hooks};
use crate::message::{
    ContentBlock, Message, apply_conversation_cache_checkpoint, sort_tool_descriptors,
};
use crate::policy::{
    ApprovalAnswer, ApprovalCheckpoint, ApprovalError, ApprovalStore, PolicyDecision, PolicyEngine,
    peek_answer,
};
use crate::redact::SecretRedactor;
use crate::telemetry::{Level, TelemetryEvent, TelemetrySink};

/// Step cap threshold at or below which a run is treated as tightly bounded and receives
/// explicit pacing orientation in the uncached trailing system block.
const BOUNDED_STEP_ORIENTATION_THRESHOLD: u32 = 24;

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
    pub breaker: BreakerConfig,
    pub approval_ttl_ms: u64,
    pub subagent_depth: u32,
    /// Hard stop once input+output tokens reach this (sub-agent budgets).
    pub token_budget: Option<u64>,
    /// Absolute `Clock` deadline in ms.
    pub deadline_ms: Option<u64>,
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
            breaker: BreakerConfig::default(),
            approval_ttl_ms: 15 * 60 * 1000,
            subagent_depth: 0,
            token_budget: None,
            deadline_ms: None,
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

#[derive(Debug, Clone, PartialEq)]
pub enum TurnOutcome {
    Completed {
        text: String,
        steps: u32,
        usage: Usage,
        truncated: bool,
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

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TurnError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Approval(#[from] ApprovalError),
    #[error("history is not resumable: {0}")]
    NotResumable(String),
}

fn event(deps: &TurnDeps, cfg: &TurnConfig, name: &str, level: Level) -> TelemetryEvent {
    TelemetryEvent::new("engine", name, level, deps.clock.now_ms())
        .attr("session_id", cfg.session_id.as_str())
        .attr("lane", cfg.lane.as_str())
}

/// Runs `sessionStart` hooks; returns context they inject.
pub fn session_start(deps: &TurnDeps, cfg: &TurnConfig) -> Vec<String> {
    let out = deps.hooks.run(
        HookEvent::SessionStart,
        &cfg.session_id,
        &serde_json::json!({}),
    );
    deps.telemetry
        .emit(event(deps, cfg, "session_start", Level::Info));
    out.injected_context
}

pub fn session_end(deps: &TurnDeps, cfg: &TurnConfig) {
    deps.hooks.run(
        HookEvent::SessionEnd,
        &cfg.session_id,
        &serde_json::json!({}),
    );
    deps.telemetry
        .emit(event(deps, cfg, "session_end", Level::Info));
}

pub fn run_turn(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    user: Message,
) -> Result<TurnOutcome, TurnError> {
    run_turn_inner(deps, cfg, history, user, None)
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
    run_turn_inner(deps, cfg, history, user, Some(on_delta))
}

fn run_turn_inner(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    user: Message,
    on_delta: Option<&mut dyn FnMut(&str)>,
) -> Result<TurnOutcome, TurnError> {
    deps.telemetry
        .emit(event(deps, cfg, "turn_start", Level::Info));
    history.push(user);
    let mut usage = Usage::default();
    let outcome = drive(deps, cfg, history, &mut usage, false, on_delta)?;
    deps.telemetry
        .emit(event(deps, cfg, "turn_end", Level::Info));
    Ok(outcome)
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
    resume_turn_inner(deps, cfg, history, answer, None)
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
    resume_turn_inner(deps, cfg, history, answer, Some(on_delta))
}

fn resume_turn_inner(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    answer: &ApprovalAnswer,
    on_delta: Option<&mut dyn FnMut(&str)>,
) -> Result<TurnOutcome, TurnError> {
    let checkpoint = peek_answer(deps.approvals, answer, deps.clock.now_ms())?;
    if checkpoint.session_id != cfg.session_id {
        return Err(TurnError::NotResumable(format!(
            "approval belongs to session `{}`, not `{}`",
            checkpoint.session_id, cfg.session_id
        )));
    }
    let calls = pending_calls(history)?;
    if calls.get(checkpoint.call_index).map(|c| &c.id) != Some(&checkpoint.tool_call.id) {
        return Err(TurnError::NotResumable(
            "pending call no longer matches history".into(),
        ));
    }
    deps.approvals.remove(&checkpoint.id)?;
    deps.telemetry.emit(
        event(deps, cfg, "approval_resolved", Level::Info)
            .attr("approved", answer.approved)
            .attr("tool", checkpoint.tool_call.name.as_str()),
    );
    let mut usage = Usage::default();
    let mut breaker = LoopBreaker::new(cfg.breaker.clone());
    let forced = Some((checkpoint.tool_call.clone(), answer.approved));
    let step = process_calls(
        deps,
        cfg,
        &calls,
        checkpoint.call_index,
        checkpoint.completed.clone(),
        forced,
        &mut breaker,
    );
    match step {
        Step::Done(results) => history.push(Message::user(results)),
        Step::Suspended(cp) => return Ok(TurnOutcome::AwaitingApproval(cp)),
        Step::Broken(reason, results) => {
            history.push(Message::user(results));
            return Ok(TurnOutcome::LoopBroken { reason, usage });
        }
        Step::Cancelled(results) => {
            history.push(Message::user(results));
            return Ok(TurnOutcome::Cancelled);
        }
    }
    drive(deps, cfg, history, &mut usage, true, on_delta)
}

fn pending_calls(history: &[Message]) -> Result<Vec<ToolCall>, TurnError> {
    let last = history
        .last()
        .ok_or_else(|| TurnError::NotResumable("empty history".into()))?;
    if last.role != crate::message::Role::Assistant || !last.has_tool_use() {
        return Err(TurnError::NotResumable(
            "history does not end in tool calls".into(),
        ));
    }
    Ok(last
        .tool_uses()
        .into_iter()
        .map(|(id, name, input)| ToolCall {
            id: id.into(),
            name: name.into(),
            input: input.clone(),
        })
        .collect())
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
    let tightly_bounded = cfg.deadline_ms.is_some()
        || cfg.token_budget.is_some()
        || cfg.breaker.max_steps <= BOUNDED_STEP_ORIENTATION_THRESHOLD;
    if !tightly_bounded {
        return None;
    }
    let remaining_steps = cfg.breaker.max_steps.saturating_sub(step);
    let mut parts = vec![format!(
        "step {step}/{} ({remaining_steps} remaining)",
        cfg.breaker.max_steps
    )];
    if let Some(deadline) = cfg.deadline_ms {
        let secs = deadline.saturating_sub(now_ms).div_ceil(1000);
        parts.push(format!("{secs}s left"));
    }
    if let Some(budget) = cfg.token_budget {
        let used = usage.input_tokens + usage.output_tokens;
        parts.push(format!("{used}/{budget} tokens used"));
    }
    Some(format!(
        "Run bounds: {}. Pace work and return a concise result before limits expire.",
        parts.join(", ")
    ))
}

fn drive(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    history: &mut Vec<Message>,
    usage: &mut Usage,
    prior_tool_effect: bool,
    mut on_delta: Option<&mut dyn FnMut(&str)>,
) -> Result<TurnOutcome, TurnError> {
    let mut breaker = LoopBreaker::new(cfg.breaker.clone());
    let mut ran_tool = prior_tool_effect;
    let mut empty_retried = false;
    let mut emitted_prior_step = false;
    loop {
        if deps.cancel.is_cancelled() {
            return Ok(TurnOutcome::Cancelled);
        }
        let now_ms = deps.clock.now_ms();
        if cfg.deadline_ms.is_some_and(|d| now_ms >= d) {
            return Ok(TurnOutcome::TimedOut { usage: *usage });
        }
        if cfg
            .token_budget
            .is_some_and(|b| usage.input_tokens + usage.output_tokens >= b)
        {
            return Ok(TurnOutcome::BudgetExceeded { usage: *usage });
        }
        if let Some(reason) = breaker.begin_step() {
            deps.telemetry.emit(
                event(deps, cfg, "loop_broken", Level::Warn).attr("reason", reason.to_string()),
            );
            return Ok(TurnOutcome::LoopBroken {
                reason,
                usage: *usage,
            });
        }
        let mut req_messages = history.clone();
        apply_conversation_cache_checkpoint(&mut req_messages, 1);
        let mut tools = deps.tools.descriptors();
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
        request.effort = cfg.effort;

        let stream = deps.model.complete(&request, deps.cancel)?;
        let response = match on_delta.as_deref_mut() {
            Some(cb) => {
                let mut emitted_this_step = false;
                let resp = collect_response_streaming(stream, |chunk| {
                    if !emitted_this_step {
                        if emitted_prior_step {
                            cb("\n\n");
                        }
                        emitted_this_step = true;
                    }
                    cb(chunk);
                })?;
                if emitted_this_step {
                    emitted_prior_step = true;
                }
                resp
            }
            None => collect_response(stream)?,
        };
        usage.add(&response.usage);
        deps.telemetry.emit(
            event(deps, cfg, "model_step", Level::Debug)
                .attr("step", breaker.steps())
                .attr("output_tokens", response.usage.output_tokens),
        );
        let stop = response.stop.clone();
        let text = response.text();
        let message = response.into_message();
        let calls: Vec<ToolCall> = message
            .tool_uses()
            .into_iter()
            .map(|(id, name, input)| ToolCall {
                id: id.into(),
                name: name.into(),
                input: input.clone(),
            })
            .collect();
        if calls.is_empty() {
            if stop == StopReason::EndTurn
                && text.trim().is_empty()
                && !ran_tool
                && !empty_retried
                && breaker.steps() < cfg.breaker.max_steps
            {
                empty_retried = true;
                deps.telemetry.emit(
                    event(deps, cfg, "empty_end_turn_retry", Level::Warn)
                        .attr("step", breaker.steps()),
                );
                continue;
            }
            history.push(message);
            return Ok(TurnOutcome::Completed {
                text,
                steps: breaker.steps(),
                usage: *usage,
                truncated: stop == StopReason::MaxTokens,
            });
        }
        history.push(message);
        match process_calls(deps, cfg, &calls, 0, Vec::new(), None, &mut breaker) {
            Step::Done(results) => {
                ran_tool = true;
                history.push(Message::user(results));
            }
            Step::Suspended(cp) => return Ok(TurnOutcome::AwaitingApproval(cp)),
            Step::Broken(reason, results) => {
                history.push(Message::user(results));
                deps.telemetry.emit(
                    event(deps, cfg, "loop_broken", Level::Warn).attr("reason", reason.to_string()),
                );
                return Ok(TurnOutcome::LoopBroken {
                    reason,
                    usage: *usage,
                });
            }
            Step::Cancelled(results) => {
                history.push(Message::user(results));
                return Ok(TurnOutcome::Cancelled);
            }
        }
    }
}

enum Step {
    Done(Vec<ContentBlock>),
    Suspended(Box<ApprovalCheckpoint>),
    Broken(BreakReason, Vec<ContentBlock>),
    Cancelled(Vec<ContentBlock>),
}

fn skipped(calls: &[ToolCall], from: usize, results: &mut Vec<ContentBlock>, why: &str) {
    for call in &calls[from..] {
        results.push(ContentBlock::tool_result(
            &call.id,
            format!("skipped: {why}"),
            true,
        ));
    }
}

/// Executes one assistant message's tool calls. `forced` carries the approval decision for the
/// call at `start` when resuming; every other call goes through hooks and policy as usual.
fn process_calls(
    deps: &TurnDeps,
    cfg: &TurnConfig,
    calls: &[ToolCall],
    start: usize,
    mut results: Vec<ContentBlock>,
    mut forced: Option<(ToolCall, bool)>,
    breaker: &mut LoopBreaker,
) -> Step {
    let descriptors = deps.tools.descriptors();
    for (i, original) in calls.iter().enumerate().skip(start) {
        if deps.cancel.is_cancelled() {
            skipped(calls, i, &mut results, "cancelled");
            return Step::Cancelled(results);
        }
        let mut call = original.clone();
        let mut approved = false;
        let mut early: Option<(String, bool)> = None;

        if let Some((approved_call, ok)) = forced.take().filter(|_| i == start) {
            call = approved_call;
            if ok {
                approved = true;
            } else {
                early = Some(("denied by the approver".into(), true));
            }
        } else {
            let pre = deps
                .hooks
                .run(HookEvent::PreToolUse, &call.name, &call.input);
            if let Some(reason) = pre.blocked {
                early = Some((format!("blocked by hook: {reason}"), true));
            }
            if let Some(args) = pre.args {
                call.input = args;
            }
            if early.is_none() {
                let desc = descriptors.iter().find(|d| d.name == call.name);
                match deps
                    .policy
                    .evaluate(desc, &call, cfg.trust, deps.clock.now_ms())
                {
                    PolicyDecision::Allow => {}
                    PolicyDecision::Deny(why) => early = Some((format!("denied: {why}"), true)),
                    PolicyDecision::RequireApproval => {
                        let cp = ApprovalCheckpoint::new(
                            deps.rng,
                            &cfg.bundle_id,
                            &cfg.session_id,
                            &call,
                            deps.clock.now_ms(),
                            cfg.approval_ttl_ms,
                            i,
                            results.clone(),
                        );
                        if let Err(e) = deps.approvals.put(&cp) {
                            early = Some((format!("approval could not be recorded: {e}"), true));
                        } else {
                            deps.telemetry.emit(
                                event(deps, cfg, "approval_suspended", Level::Info)
                                    .attr("tool", call.name.as_str())
                                    .attr("approval_id", cp.id.as_str()),
                            );
                            return Step::Suspended(Box::new(cp));
                        }
                    }
                }
            }
        }

        let (mut content, mut is_error, mut media) = match early {
            Some((text, err)) => (text, err, Vec::new()),
            None => {
                let ctx = ToolContext {
                    bundle_id: cfg.bundle_id.clone(),
                    session_id: cfg.session_id.clone(),
                    trust: cfg.trust,
                    approved,
                    subagent_depth: cfg.subagent_depth,
                };
                let out = deps.tools.execute(&call, &ctx);
                (out.content, out.is_error, out.media)
            }
        };
        content = deps.redactor.redact(&content);

        let post = deps.hooks.run(
            HookEvent::PostToolUse,
            &call.name,
            &serde_json::json!({ "args": call.input, "content": content, "is_error": is_error }),
        );
        if let Some(reason) = post.blocked {
            content = format!("blocked by hook: {reason}");
            is_error = true;
            media.clear();
        } else if let Some(replaced) = post.content {
            content = deps.redactor.redact(&replaced);
        }
        deps.telemetry.emit(
            event(deps, cfg, "tool_call", Level::Debug)
                .attr("tool", call.name.as_str())
                .attr("is_error", is_error),
        );
        results.push(ContentBlock::tool_result_with_media(
            &call.id,
            content.clone(),
            is_error,
            media,
        ));

        if let Some(reason) = breaker.record(&call.name, &call.input, &content) {
            skipped(calls, i + 1, &mut results, "tool loop broken");
            return Step::Broken(reason, results);
        }
    }
    Step::Done(results)
}
