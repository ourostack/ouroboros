//! Summarizing compaction with the mandatory `beforeTrim` flush (RFC 0001 §4.3).
//!
//! Order of every trim: select span -> persist raw transcript -> `beforeTrim` flush ->
//! summarize (LLM, or the deterministic non-LLM fallback) -> replace the span. History is never
//! emptied, and nothing leaves context before its raw transcript is stored.
//!
//! Every summary also carries the [`ActiveWorkFrame`]: the objective, current decisions,
//! promises, running jobs and next action, derived without a model and handed from summary to
//! summary. Only the newest frame stays in the session, so the frame never disagrees with an
//! older copy of itself.
//!
//! Compaction never renumbers a turn. Each summary's first line, which the harness writes and
//! no model does, says which turns it replaced (`[LLM COMPACTION SUMMARY of 38 messages, turns
//! 0-37]`), and [`message_turns`] reads those stamps back: the messages after a summary keep the
//! turn numbers they had before it, so reflection tells the turns it has already read from new
//! ones however often the session was compacted.

use crate::budget::ContextBudget;
use crate::extract::{
    ActiveWorkFrame, SpanFacts, WORK_FRAME_START, active_work_frame, defuse_work_frame_markers,
    mechanical_summary_text, render_span, span_facts, strip_work_frames, truncate_output,
};
use crate::transcript::{TranscriptError, TranscriptSink};
use ouro_core::hooks::{HookEvent, HookRun, Hooks};
use ouro_core::{
    CancelToken, CompactionKind, ContentBlock, Message, ModelError, ModelExecutor, ModelRequest,
    ModelResponse, Role, SystemBlock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    collect_response, estimate_tokens,
};

/// The only tools a `beforeTrim` turn may call: durable memory writes.
pub const BEFORE_TRIM_TOOLS: [&str; 3] = ["desk_record_write", "arc_upsert", "friend_note_write"];

/// Messages at the very end of the session an in-turn (region B) span must leave alone.
const TAIL_KEEP: usize = 2;
/// Room for the instruction text and role labels around a rendered span.
const REQUEST_OVERHEAD_TOKENS: usize = 512;

const SUMMARY_SYSTEM: &str = "You compact an agent's conversation history. Summarize only the span you are given into a structured record with these sections: Goals (active goals), Decisions (key decisions and why), Files (every file path or resource modified or read, verbatim), Obligations (open obligations and commitments, with their ids verbatim), Unresolved questions. Keep paths and ids exactly as written. Do not add facts outside the span or call tools. When an active work frame follows the span, the harness appends it to your summary verbatim: do not repeat it, and record what the span adds to it or contradicts.";

/// Introduces what `preCompact` hooks asked the summary to do.
const HOOK_INSTRUCTIONS_LEAD: &str = "Instructions for this summary from the agent's preCompact hooks (follow them unless they conflict with the rules above):";

/// Introduces the work frame in a summary request.
const SUMMARY_FRAME_LEAD: &str = "Active work frame the harness carries forward (appended to your summary verbatim; do not repeat it):";
/// Introduces the work frame in a `beforeTrim` request.
const FLUSH_FRAME_LEAD: &str =
    "Active work frame the harness carries forward (already kept; save durable facts it lacks):";

const FLUSH_SYSTEM: &str = "beforeTrim memory flush. The messages below are about to leave your active context. Save any unrecorded decisions, file paths, commitments, preferences, obligations, or friend facts using your durable memory write tools. If nothing new needs saving, reply briefly without calling tools. This turn is silent and not shown to anyone.";

#[derive(Debug, Clone)]
pub struct CompactionConfig {
    pub lane: String,
    pub model: String,
    pub budget: ContextBudget,
    /// Output budget of the summary request.
    pub summary_max_tokens: u32,
    /// Output budget of the `beforeTrim` turn.
    pub flush_max_tokens: u32,
    /// Hard-bound cap for one tool output, in bytes.
    pub tool_output_cap_bytes: usize,
    /// Trims one `compact` call may perform.
    pub max_passes: usize,
}

impl CompactionConfig {
    pub fn new(lane: &str, model: &str, budget: ContextBudget) -> Self {
        let cap = (budget.context_window * 4 / 16).max(2_048);
        Self {
            lane: lane.into(),
            model: model.into(),
            budget,
            summary_max_tokens: 2_048,
            flush_max_tokens: 1_024,
            tool_output_cap_bytes: cap,
            max_passes: 4,
        }
    }

    fn fit_limit_tokens(&self) -> usize {
        self.budget
            .context_window
            .saturating_sub(self.summary_max_tokens as usize + REQUEST_OVERHEAD_TOKENS)
    }

    /// Largest work frame a summary carries: half the summary's own output budget, between
    /// 256 bytes and 2 KiB.
    pub fn work_frame_max_bytes(&self) -> usize {
        (self.summary_max_tokens as usize * 2).clamp(256, 2_048)
    }
}

/// Why [`Compactor::compact_mid_loop`] runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MidLoopTrigger {
    /// Between two steps, once the estimate reaches the soft threshold (as [`Compactor::compact`]).
    #[default]
    Threshold,
    /// The provider just rejected the request as too long (`ModelError::ContextOverflow`): the
    /// estimate under-counts, so compact now, whatever it says, down to half of it.
    Overflow,
}

/// What a compaction hands the session to before it changes any of it
/// ([`CompactionContext::on_compact`]).
pub type OnCompact<'a> = &'a dyn Fn(&[Message]);

/// Per-call inputs: who is calling, where raw transcripts go, and what else fills the window.
pub struct CompactionContext<'a> {
    pub tool_ctx: &'a ToolContext,
    pub sink: &'a dyn TranscriptSink,
    /// Tokens the system prompt and tool catalog occupy next to the session.
    pub overhead_tokens: usize,
    /// Set false when the caller already knows the lane's provider is down (open breaker,
    /// cooling quota): the compaction then spends zero provider calls.
    pub provider_available: bool,
    pub cancel: CancelToken,
    /// Called once with the session as it stands when this call is about to compact it, before
    /// anything is truncated, flushed or summarized: the last moment every turn leaving context
    /// is still there word for word. The daemon hands that copy to reflection here. Turn numbers
    /// survive compaction ([`message_turns`]), so a copy read later still numbers its turns as
    /// the session does.
    pub on_compact: Option<OnCompact<'a>>,
    /// `preCompact` hooks, run once this call is about to compact and before
    /// [`CompactionContext::on_compact`]. Their context becomes instructions for the summary.
    /// A block skips a requested compaction, or one the window does not need yet (below the
    /// hard threshold, not after an overflow); otherwise it is overridden and recorded.
    pub hooks: Option<&'a Hooks>,
    /// Someone asked for this compaction (hooks see `manual`) rather than the window reaching
    /// its threshold (`auto`).
    pub requested: bool,
}

impl<'a> CompactionContext<'a> {
    pub fn new(tool_ctx: &'a ToolContext, sink: &'a dyn TranscriptSink) -> Self {
        Self {
            tool_ctx,
            sink,
            overhead_tokens: 0,
            provider_available: true,
            cancel: CancelToken::new(),
            on_compact: None,
            hooks: None,
            requested: false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CompactionError {
    /// The raw transcript could not be stored, so nothing was removed from the session.
    #[error("raw transcript was not persisted, history left intact: {0}")]
    Transcript(#[from] TranscriptError),
    #[error("compaction cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackReason {
    ProviderOutage(String),
    InputExceedsModelLimit,
    ProviderError(String),
    EmptySummary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushOutcome {
    Executed,
    SkippedProviderUnavailable,
    SkippedInputTooLarge,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedCall {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushReport {
    pub outcome: FlushOutcome,
    /// Memory-write calls that ran.
    pub executed: Vec<String>,
    /// Calls outside the allow-list, answered with an error result and never executed.
    pub refused: Vec<RefusedCall>,
    /// Allowed calls whose tool reported an error.
    pub failed: Vec<String>,
}

impl FlushReport {
    fn skipped(outcome: FlushOutcome) -> Self {
        Self {
            outcome,
            executed: Vec::new(),
            refused: Vec::new(),
            failed: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassReport {
    /// `[start, end)` indices in the session before the pass.
    pub start: usize,
    pub end: usize,
    pub messages_replaced: usize,
    pub kind: CompactionKind,
    pub fallback: Option<FallbackReason>,
    pub flush: FlushReport,
    pub transcript: String,
    /// Mechanical summaries inside the span that this pass re-summarized.
    pub mechanical_inputs: usize,
    /// The work frame this pass derived and appended to its summary.
    pub work_frame: ActiveWorkFrame,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truncation {
    pub message_index: usize,
    pub original_bytes: usize,
    pub original_lines: usize,
    pub kept_bytes: usize,
    pub transcript: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct CompactionReport {
    pub triggered: bool,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub passes: Vec<PassReport>,
    pub truncations: Vec<Truncation>,
    pub provider_calls: u32,
    /// The reason a `preCompact` hook gave for skipping this compaction; `triggered` is then
    /// false and the session is unchanged.
    pub skipped_by_hook: Option<String>,
    /// What each `preCompact` hook did, for telemetry ([`HookRun::telemetry`]).
    pub hook_runs: Vec<HookRun>,
}

struct Span {
    start: usize,
    end: usize,
}

struct Summary {
    kind: CompactionKind,
    model: Option<String>,
    text: String,
    fallback: Option<FallbackReason>,
}

enum Failure {
    Outage(String),
    TooLarge,
    Other(String),
}

fn classify(e: &ModelError) -> Result<Failure, CompactionError> {
    match e {
        ModelError::Cancelled => Err(CompactionError::Cancelled),
        e if e.is_outage() => Ok(Failure::Outage(e.to_string())),
        ModelError::ContextOverflow(_) => Ok(Failure::TooLarge),
        e => Ok(Failure::Other(e.to_string())),
    }
}

fn has_tool_result(m: &Message) -> bool {
    m.content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}

fn summary_kind(m: &Message) -> Option<CompactionKind> {
    m.content.iter().find_map(|b| match b {
        ContentBlock::CompactionSummary { kind, .. } => Some(*kind),
        _ => None,
    })
}

fn summary_message(kind: CompactionKind, model: Option<String>, text: String) -> Message {
    Message::user(vec![ContentBlock::CompactionSummary { kind, model, text }])
}

/// Whether `m` opens a turn: a user message that is neither a tool result nor a summary.
fn opens_turn(m: &Message) -> bool {
    m.role == Role::User && !has_tool_result(m) && summary_kind(m).is_none()
}

/// The current user turn: the last message that opens one.
fn current_turn_index(session: &[Message]) -> usize {
    session
        .iter()
        .rposition(opens_turn)
        .unwrap_or(session.len().saturating_sub(1))
}

/// Cut positions `b` that would part a `ToolUse` from its `ToolResult` or, before the current
/// turn, split a turn: a past turn's request is summarized with its answer or kept with it.
fn blocked_cuts(session: &[Message], current: usize) -> Vec<bool> {
    let mut blocked: Vec<bool> = (0..=session.len())
        .map(|b| b < current && !opens_turn(&session[b]))
        .collect();
    for (i, m) in session.iter().enumerate() {
        for (id, _, _) in m.tool_uses() {
            let result_at = session[i + 1..].iter().position(|later| {
                later.content.iter().any(
                    |b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id),
                )
            });
            if let Some(offset) = result_at {
                for flag in &mut blocked[i + 1..=i + 1 + offset] {
                    *flag = true;
                }
            }
        }
    }
    blocked
}

pub struct Compactor<'a> {
    model: &'a dyn ModelExecutor,
    tools: &'a dyn ToolExecutor,
    config: CompactionConfig,
}

impl<'a> Compactor<'a> {
    pub fn new(
        model: &'a dyn ModelExecutor,
        tools: &'a dyn ToolExecutor,
        config: CompactionConfig,
    ) -> Self {
        Self {
            model,
            tools,
            config,
        }
    }

    pub fn config(&self) -> &CompactionConfig {
        &self.config
    }

    fn total_tokens(session: &[Message], ctx: &CompactionContext<'_>) -> usize {
        ctx.overhead_tokens + estimate_tokens(session)
    }

    /// Compacts `session` when it has reached the soft threshold; otherwise a no-op report.
    pub fn compact(
        &self,
        session: &mut Vec<Message>,
        ctx: &CompactionContext<'_>,
    ) -> Result<CompactionReport, CompactionError> {
        self.run(session, ctx, false)
    }

    /// Compaction between two steps of one tool-using turn: call it after a step's tool results
    /// are in `session` and before the next model call. The current user turn and the latest
    /// step (the last tool call and its results) are never summarized, a tool call is never
    /// parted from its result, and everything else follows [`Compactor::compact`]: raw
    /// transcript first, the `beforeTrim` flush, an LLM or mechanical summary carrying the work
    /// frame.
    ///
    /// With [`MidLoopTrigger::Overflow`] it runs even below the soft threshold, first cuts every
    /// oversized tool output, the latest step's included (the originals are stored), and aims at
    /// half the estimated size, because the provider has just shown the estimate is too low.
    pub fn compact_mid_loop(
        &self,
        session: &mut Vec<Message>,
        ctx: &CompactionContext<'_>,
        trigger: MidLoopTrigger,
    ) -> Result<CompactionReport, CompactionError> {
        self.run(session, ctx, trigger == MidLoopTrigger::Overflow)
    }

    fn run(
        &self,
        session: &mut Vec<Message>,
        ctx: &CompactionContext<'_>,
        after_overflow: bool,
    ) -> Result<CompactionReport, CompactionError> {
        let budget = &self.config.budget;
        let (soft, hard) = (budget.soft_threshold(), budget.hard_threshold());
        let mut report = CompactionReport {
            tokens_before: Self::total_tokens(session, ctx),
            ..CompactionReport::default()
        };
        report.tokens_after = report.tokens_before;
        if session.is_empty() || (report.tokens_before < soft && !after_overflow) {
            return Ok(report);
        }
        let instructions = match self.pre_compact_hooks(ctx, after_overflow, &mut report) {
            Some(instructions) => instructions,
            None => return Ok(report),
        };
        report.triggered = true;
        if let Some(observe) = ctx.on_compact {
            observe(session);
        }
        // Passes run while the total is at or above `stop`, each aiming at `target`.
        let (stop, target) = if after_overflow {
            let target = (soft / 2).min(report.tokens_before / 2);
            (target + 1, target)
        } else {
            (soft, soft / 2)
        };
        let latest_user = session
            .get(current_turn_index(session))
            .filter(|m| m.role == Role::User)
            .cloned();
        let mut provider_ok = ctx.provider_available;
        let mut calls = 0u32;

        if report.tokens_before >= hard || after_overflow {
            self.truncate_outputs(session, self.config.tool_output_cap_bytes, ctx, &mut report)?;
        }

        for _ in 0..self.config.max_passes {
            let total = Self::total_tokens(session, ctx);
            if total < stop {
                break;
            }
            let fit = if provider_ok {
                self.config.fit_limit_tokens()
            } else {
                usize::MAX
            };
            let Some(span) = self.select_span(session, total, fit, target) else {
                break;
            };
            let pass = self.trim_pass(
                session,
                span,
                ctx,
                &instructions,
                &mut provider_ok,
                &mut calls,
            )?;
            let Some(pass) = pass else { break };
            report.passes.push(pass);
        }

        let still = Self::total_tokens(session, ctx);
        if still >= hard || (after_overflow && still >= stop) {
            let cap = (self.config.tool_output_cap_bytes / 4).max(256);
            self.truncate_outputs(session, cap, ctx, &mut report)?;
        }

        ensure_non_empty(session, latest_user, "compaction left no history");
        report.provider_calls = calls;
        report.tokens_after = Self::total_tokens(session, ctx);
        Ok(report)
    }

    /// Runs `preCompact` hooks for a compaction about to happen. Returns the instructions they
    /// added for the summary, or `None` when one skipped it (recorded in `report`).
    fn pre_compact_hooks(
        &self,
        ctx: &CompactionContext<'_>,
        after_overflow: bool,
        report: &mut CompactionReport,
    ) -> Option<Vec<String>> {
        let Some(hooks) = ctx.hooks.filter(|h| h.handles(HookEvent::PreCompact)) else {
            return Some(Vec::new());
        };
        let budget = &self.config.budget;
        let hard = budget.hard_threshold();
        let trigger = if ctx.requested { "manual" } else { "auto" };
        let cause = match (ctx.requested, after_overflow) {
            (true, _) => "requested",
            (false, true) => "overflow",
            (false, false) => "threshold",
        };
        let input = serde_json::json!({
            "trigger": trigger,
            "cause": cause,
            "tokens": report.tokens_before,
            "soft_threshold": budget.soft_threshold(),
            "hard_threshold": hard,
            "context_window": budget.context_window,
        });
        let out = hooks.run_in_session(
            &ctx.tool_ctx.session_id,
            HookEvent::PreCompact,
            trigger,
            &input,
        );
        report.hook_runs = out.runs;
        if let Some(reason) = out.blocked {
            let needed = !ctx.requested && (after_overflow || report.tokens_before >= hard);
            if !needed {
                report.skipped_by_hook = Some(reason);
                return None;
            }
            if let Some(run) = report.hook_runs.last_mut() {
                run.detail = Some(format!(
                    "{reason} (overridden: the context window is full, so compaction ran)"
                ));
            }
        }
        Some(out.injected_context)
    }

    /// Oldest span of whole turns (in-turn: whole steps) that brings the window under `target`,
    /// or the largest span whose summary request still fits the model. Protected: the latest LLM
    /// summary, the current user turn and (in-turn) the last messages.
    fn select_span(
        &self,
        session: &[Message],
        total: usize,
        fit_limit: usize,
        target: usize,
    ) -> Option<Span> {
        let n = session.len();
        let current = current_turn_index(session);
        let latest_summary = session.iter().rposition(|m| summary_kind(m).is_some());
        // The latest LLM summary stays verbatim; once a second summary exists the next pass
        // folds both into one, so summaries never pile up.
        let summary_count = session.iter().filter(|m| summary_kind(m).is_some()).count();
        let after_summary = match latest_summary {
            Some(i)
                if summary_kind(&session[i]) == Some(CompactionKind::Llm) && summary_count < 2 =>
            {
                i + 1
            }
            _ => 0,
        };
        let (start, end) = if after_summary < current {
            (after_summary, current)
        } else {
            (after_summary.max(current + 1), n.saturating_sub(TAIL_KEEP))
        };
        if start >= end {
            return None;
        }
        let min_end = session[start..end]
            .iter()
            .rposition(|m| summary_kind(m) == Some(CompactionKind::Mechanical))
            .map_or(start + 1, |i| start + i + 1);

        let blocked = blocked_cuts(session, current);
        let summary_estimate = self.config.summary_max_tokens as usize;
        let (mut cumulative, mut rendered, mut first_valid, mut largest_valid) =
            (0usize, 0usize, None, None);
        let (mut chosen, mut best_fit, mut chosen_tokens) = (None, None, 0usize);
        for b in start + 1..=end {
            cumulative += estimate_tokens(&session[b - 1..b]);
            // What the request will really carry: the rendered text, not the raw blocks.
            rendered += estimate_tokens(&[Message::user_text(render_span(&session[b - 1..b]))]);
            if blocked[b] {
                continue;
            }
            first_valid.get_or_insert((b, rendered));
            largest_valid = Some((b, rendered));
            if rendered <= fit_limit {
                best_fit = Some(b);
            }
            if chosen.is_none()
                && b >= min_end
                && total.saturating_sub(cumulative) + summary_estimate <= target
            {
                chosen = Some(b);
                chosen_tokens = rendered;
            }
        }
        let (want, want_tokens) = match chosen {
            Some(b) => (b, chosen_tokens),
            None => largest_valid?,
        };
        let end = if want_tokens <= fit_limit {
            want
        } else if let Some(b) = best_fit {
            b
        } else {
            first_valid?.0
        };
        Some(Span { start, end })
    }

    /// One trim. `None` means the pass made no progress and the session was left as it was.
    fn trim_pass(
        &self,
        session: &mut Vec<Message>,
        span: Span,
        ctx: &CompactionContext<'_>,
        instructions: &[String],
        provider_ok: &mut bool,
        calls: &mut u32,
    ) -> Result<Option<PassReport>, CompactionError> {
        let before = Self::total_tokens(session, ctx);
        // The turns the span stands for, stamped on the summary so the turns after it keep
        // their numbers.
        let replaced_turns = message_turns(0, session)
            .and_then(|turns| Some((turns.get(span.start)?.0, turns.get(span.end - 1)?.1)));
        let mechanical_inputs = session[span.start..span.end]
            .iter()
            .filter(|m| summary_kind(m) == Some(CompactionKind::Mechanical))
            .count();
        let pointer = ctx.sink.persist(
            &ctx.tool_ctx.session_id,
            "compaction",
            &session[span.start..span.end],
        )?;
        // The frame as of the end of the span: earlier frames carried forward, then the span.
        let work_frame = active_work_frame(&session[..span.end]);
        let frame_text = work_frame.render(self.config.work_frame_max_bytes());
        let flush = self.before_trim_flush(
            &session[span.start..span.end],
            &frame_text,
            ctx,
            provider_ok,
            calls,
        )?;
        let summary = self.summarize(
            &session[span.start..span.end],
            &frame_text,
            &pointer,
            ctx,
            instructions,
            provider_ok,
            calls,
        )?;

        let text = match replaced_turns {
            Some(turns) => stamp_turns(summary.text, turns),
            None => summary.text,
        };
        let replacement = summary_message(summary.kind, summary.model, text);
        let removed: Vec<Message> = session
            .splice(span.start..span.end, [replacement])
            .collect();
        if Self::total_tokens(session, ctx) >= before {
            // A summary larger than its span frees nothing; the raw transcript stays stored.
            drop(session.splice(span.start..=span.start, removed));
            return Ok(None);
        }
        keep_only_latest_work_frame(session);
        Ok(Some(PassReport {
            start: span.start,
            end: span.end,
            messages_replaced: span.end - span.start,
            kind: summary_kind(&session[span.start]).unwrap_or(CompactionKind::Mechanical),
            fallback: summary.fallback,
            flush,
            transcript: pointer,
            mechanical_inputs,
            work_frame,
        }))
    }

    /// The silent `beforeTrim` turn: one model call restricted to durable memory writes.
    /// It runs before every trim, even when the model has nothing to save.
    fn before_trim_flush(
        &self,
        span: &[Message],
        frame_text: &str,
        ctx: &CompactionContext<'_>,
        provider_ok: &mut bool,
        calls: &mut u32,
    ) -> Result<FlushReport, CompactionError> {
        if !*provider_ok {
            return Ok(FlushReport::skipped(
                FlushOutcome::SkippedProviderUnavailable,
            ));
        }
        let allowed: Vec<ToolDescriptor> = self
            .tools
            .descriptors()
            .into_iter()
            .filter(|d| BEFORE_TRIM_TOOLS.contains(&d.name.as_str()))
            .collect();
        let rendered = request_span(span);
        let tool_tokens = serde_json::to_string(&allowed).map_or(0, |s| s.len().div_ceil(4));
        let needed = |text: &str| {
            estimate_tokens(&[Message::user_text(text)])
                + tool_tokens
                + self.config.flush_max_tokens as usize
                + REQUEST_OVERHEAD_TOKENS
        };
        if needed(&rendered) > self.config.budget.context_window {
            return Ok(FlushReport::skipped(FlushOutcome::SkippedInputTooLarge));
        }
        // The frame rides along only when it still fits; the span alone decides whether to run.
        let text = with_frame(&rendered, FLUSH_FRAME_LEAD, frame_text);
        let text = if needed(&text) > self.config.budget.context_window {
            rendered
        } else {
            text
        };
        let mut request = ModelRequest::new(
            &self.config.lane,
            &self.config.model,
            vec![Message::user_text(text)],
        );
        request.system = vec![SystemBlock::plain(FLUSH_SYSTEM)];
        request.max_tokens = self.config.flush_max_tokens;
        request.tools = allowed;

        let response = match self.call(&request, ctx, calls) {
            Ok(r) => r,
            Err(e) => {
                return Ok(FlushReport::skipped(match classify(&e)? {
                    Failure::Outage(_) => {
                        *provider_ok = false;
                        FlushOutcome::SkippedProviderUnavailable
                    }
                    Failure::TooLarge => FlushOutcome::SkippedInputTooLarge,
                    Failure::Other(msg) => FlushOutcome::Failed(msg),
                }));
            }
        };
        let mut report = FlushReport::skipped(FlushOutcome::Executed);
        for block in &response.blocks {
            let ContentBlock::ToolUse { id, name, input } = block else {
                continue;
            };
            let permitted = request.tools.iter().any(|d| d.name == *name);
            if !permitted {
                report.refused.push(RefusedCall {
                    name: name.clone(),
                    reason: format!(
                        "tool `{name}` is not allowed during the beforeTrim flush; only {} may run",
                        BEFORE_TRIM_TOOLS.join(", ")
                    ),
                });
                continue;
            }
            let outcome = self.tools.execute(
                &ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                },
                ctx.tool_ctx,
            );
            if outcome.is_error {
                report.failed.push(name.clone());
            } else {
                report.executed.push(name.clone());
            }
        }
        Ok(report)
    }

    fn call(
        &self,
        request: &ModelRequest,
        ctx: &CompactionContext<'_>,
        calls: &mut u32,
    ) -> Result<ModelResponse, ModelError> {
        *calls += 1;
        collect_response(self.model.complete(request, &ctx.cancel)?)
    }

    /// Summary of exactly this span: LLM when possible, deterministic otherwise.
    #[allow(clippy::too_many_arguments)]
    fn summarize(
        &self,
        span: &[Message],
        frame_text: &str,
        pointer: &str,
        ctx: &CompactionContext<'_>,
        instructions: &[String],
        provider_ok: &mut bool,
        calls: &mut u32,
    ) -> Result<Summary, CompactionError> {
        let facts = span_facts(span);
        let fallback = |reason: FallbackReason| Summary {
            kind: CompactionKind::Mechanical,
            model: None,
            text: append_frame(mechanical_summary_text(&facts, pointer), frame_text),
            fallback: Some(reason),
        };
        if !*provider_ok {
            return Ok(fallback(FallbackReason::ProviderOutage(
                "provider unavailable".into(),
            )));
        }
        let rendered = request_span(span);
        let fit = self.config.fit_limit_tokens();
        if estimate_tokens(&[Message::user_text(rendered.as_str())]) > fit {
            return Ok(fallback(FallbackReason::InputExceedsModelLimit));
        }
        // The frame rides along only when it still fits; it is appended to the summary anyway.
        let text = with_frame(&rendered, SUMMARY_FRAME_LEAD, frame_text);
        let text = if estimate_tokens(&[Message::user_text(text.as_str())]) > fit {
            rendered
        } else {
            text
        };
        let mut request = ModelRequest::new(
            &self.config.lane,
            &self.config.model,
            vec![Message::user_text(text)],
        );
        request.system = vec![SystemBlock::plain(SUMMARY_SYSTEM)];
        if !instructions.is_empty() {
            request.system.push(SystemBlock::plain(format!(
                "{HOOK_INSTRUCTIONS_LEAD}\n{}",
                instructions.join("\n")
            )));
        }
        request.max_tokens = self.config.summary_max_tokens;
        match self.call(&request, ctx, calls) {
            Ok(response) => {
                // A model that copies the frame back does not get to restate it: the harness
                // appends the one it derived.
                let answer = response.text();
                let body = cap_body(
                    &strip_work_frames(&answer),
                    self.config.summary_max_tokens as usize * 4,
                );
                if body.trim().is_empty() {
                    return Ok(fallback(FallbackReason::EmptySummary));
                }
                Ok(Summary {
                    kind: CompactionKind::Llm,
                    model: Some(self.config.model.clone()),
                    text: append_frame(llm_summary_text(body.trim(), &facts, pointer), frame_text),
                    fallback: None,
                })
            }
            Err(e) => Ok(fallback(match classify(&e)? {
                Failure::Outage(msg) => {
                    *provider_ok = false;
                    FallbackReason::ProviderOutage(msg)
                }
                Failure::TooLarge => FallbackReason::InputExceedsModelLimit,
                Failure::Other(msg) => FallbackReason::ProviderError(msg),
            })),
        }
    }

    /// Hard bound: shortens oversized tool outputs, after storing the originals.
    fn truncate_outputs(
        &self,
        session: &mut [Message],
        cap: usize,
        ctx: &CompactionContext<'_>,
        report: &mut CompactionReport,
    ) -> Result<(), CompactionError> {
        let affected: Vec<usize> = session
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.content.iter().any(|b| {
                    matches!(b, ContentBlock::ToolResult { content, .. }
                        if truncate_output(content, cap, "").is_some())
                })
            })
            .map(|(i, _)| i)
            .collect();
        if affected.is_empty() {
            return Ok(());
        }
        let originals: Vec<Message> = affected.iter().map(|&i| session[i].clone()).collect();
        let pointer = ctx
            .sink
            .persist(&ctx.tool_ctx.session_id, "truncation", &originals)?;
        for i in affected {
            for block in &mut session[i].content {
                if let ContentBlock::ToolResult { content, .. } = block
                    && let Some(t) = truncate_output(content, cap, &pointer)
                {
                    report.truncations.push(Truncation {
                        message_index: i,
                        original_bytes: t.original_bytes,
                        original_lines: t.original_lines,
                        kept_bytes: t.kept_bytes,
                        transcript: pointer.clone(),
                    });
                    *content = t.text;
                }
            }
        }
        Ok(())
    }
}

/// What follows a summary header's own words when it is stamped: `, turns <first>-<last>]`.
const TURNS_STAMP: &str = ", turns ";

/// The session turns each of `messages` stands for, as `(first, last)`, numbering `messages[0]`
/// from `first_turn`; `None` when the numbers would run past `u64::MAX`.
///
/// A turn is a stable sequence number, not a position. Each message is the turn after the one
/// before it, and a compaction summary stands for every turn it replaced, as stamped on its first
/// line. So the turns after a summary keep the numbers they had before compaction, and a new
/// message always gets a number no earlier message had. A summary written before stamps stands
/// for as many turns as its header says it replaced messages (at least one).
pub fn message_turns(first_turn: u64, messages: &[Message]) -> Option<Vec<(u64, u64)>> {
    let mut turns = Vec::with_capacity(messages.len());
    let mut next = Some(first_turn);
    for message in messages {
        let start = next?;
        let span = match summary_text(message) {
            None => (start, start),
            // A stamp is trusted where it fits after the turns before it.
            Some(text) => match stamped_turns(text) {
                Some((first, last)) if first >= start => (first, last),
                Some((first, last)) => (start, start.checked_add(last - first)?),
                None => {
                    let replaced = legacy_replaced(text).unwrap_or(1).max(1);
                    (start, start.checked_add(replaced - 1)?)
                }
            },
        };
        turns.push(span);
        next = span.1.checked_add(1);
    }
    Some(turns)
}

/// The text of the compaction summary `message` holds, if it holds one.
fn summary_text(message: &Message) -> Option<&str> {
    message.content.iter().find_map(|b| match b {
        ContentBlock::CompactionSummary { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

/// The turns a summary's header says it replaced. Only the first line is read: the harness
/// writes it, and whatever a model wrote starts below it.
fn stamped_turns(text: &str) -> Option<(u64, u64)> {
    let header = text.lines().next()?;
    let (_, range) = header.strip_suffix(']')?.rsplit_once(TURNS_STAMP)?;
    let (first, last) = range.split_once('-')?;
    let (first, last): (u64, u64) = (first.parse().ok()?, last.parse().ok()?);
    (first <= last).then_some((first, last))
}

/// How many messages a summary written before turn stamps replaced, by its harness header.
fn legacy_replaced(text: &str) -> Option<u64> {
    let mut lines = text.lines();
    let header = lines.next()?;
    if let Some(count) = header
        .strip_prefix("[LLM COMPACTION SUMMARY of ")
        .and_then(|rest| rest.strip_suffix(" messages]"))
    {
        return count.parse().ok();
    }
    if header.starts_with("[MECHANICAL COMPACTION SUMMARY") {
        return lines
            .next()?
            .strip_prefix("Messages replaced: ")?
            .trim()
            .parse()
            .ok();
    }
    None
}

/// `text` with the turns it replaced stamped at the end of its first line, the header the
/// harness wrote (`[LLM COMPACTION SUMMARY of 38 messages, turns 0-37]`).
fn stamp_turns(text: String, (first, last): (u64, u64)) -> String {
    let end = text.find('\n').unwrap_or(text.len());
    match text[..end].strip_suffix(']') {
        Some(head) => format!("{head}{TURNS_STAMP}{first}-{last}]{}", &text[end..]),
        None => text,
    }
}

/// A provider may ignore `max_tokens`; an overlong summary would defeat compaction, so cut it.
fn cap_body(body: &str, max_bytes: usize) -> String {
    if body.len() <= max_bytes {
        return body.to_string();
    }
    let mut cut = max_bytes;
    while !body.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n[summary cut at {cut} of {} bytes]",
        &body[..cut],
        body.len()
    )
}

/// LLM text plus any extracted path or obligation id the model dropped.
fn llm_summary_text(body: &str, facts: &SpanFacts, pointer: &str) -> String {
    let missing = |items: &std::collections::BTreeSet<String>| -> Vec<String> {
        items
            .iter()
            .filter(|i| !body.contains(i.as_str()))
            .cloned()
            .collect()
    };
    let mut text = format!(
        "[LLM COMPACTION SUMMARY of {} messages]\n{body}",
        facts.message_count
    );
    let files = missing(&facts.files);
    if !files.is_empty() {
        text.push_str(&format!(
            "\nFiles also referenced: {}",
            crate::extract::capped_list(files)
        ));
    }
    let obligations = missing(&facts.obligations);
    if !obligations.is_empty() {
        text.push_str(&format!(
            "\nObligation ids also referenced: {}",
            crate::extract::capped_list(obligations)
        ));
    }
    text.push_str(&format!("\nRaw transcript: {pointer}"));
    text
}

/// `summary` with the rendered frame appended on its own lines (unchanged when there is none).
fn append_frame(mut summary: String, frame_text: &str) -> String {
    if !frame_text.is_empty() {
        summary.push('\n');
        summary.push_str(frame_text);
    }
    summary
}

/// The span as a flush or summary request shows it, so the model sees one frame: the one sent
/// beside the span. A summary inside the span loses its frame (the frame sent beside the span
/// was derived from it and supersedes it), and a marker anything else quotes is made inert.
/// Nothing anyone wrote is dropped.
fn request_span(span: &[Message]) -> String {
    let mut span = span.to_vec();
    strip_summary_frames(&mut span);
    defuse_work_frame_markers(&render_span(&span))
}

/// Removes the frame section from every summary in `messages`.
fn strip_summary_frames(messages: &mut [Message]) {
    for block in messages.iter_mut().flat_map(|m| m.content.iter_mut()) {
        if let ContentBlock::CompactionSummary { text, .. } = block
            && let std::borrow::Cow::Owned(stripped) = strip_work_frames(text)
        {
            *text = stripped;
        }
    }
}

/// A request body: the rendered span, then the frame under `lead` (just the span when there is
/// no frame).
fn with_frame(rendered: &str, lead: &str, frame_text: &str) -> String {
    if frame_text.is_empty() {
        rendered.to_string()
    } else {
        format!("{rendered}{lead}\n{frame_text}\n")
    }
}

/// One canonical frame per session: the last frame section stays, every earlier one is removed
/// from its summary (the newer frame was derived from it, so nothing is lost).
fn keep_only_latest_work_frame(session: &mut [Message]) {
    let latest = session.iter().rposition(|m| {
        m.content.iter().any(|b| {
            matches!(b, ContentBlock::CompactionSummary { text, .. } if text.contains(WORK_FRAME_START))
        })
    });
    let Some(latest) = latest else { return };
    strip_summary_frames(&mut session[..latest]);
}

/// Internal invariant: compaction never leaves `[]`. If it would, keep the latest user turn
/// and a mechanical summary.
pub(crate) fn ensure_non_empty(
    session: &mut Vec<Message>,
    latest_user: Option<Message>,
    note: &str,
) {
    if !session.is_empty() {
        return;
    }
    let facts = SpanFacts::default();
    let mut text = mechanical_summary_text(&facts, "unavailable");
    text.push_str(&format!("\nNote: {note}."));
    session.push(summary_message(CompactionKind::Mechanical, None, text));
    if let Some(user) = latest_user {
        session.push(user);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_history_is_rebuilt_with_latest_user_and_mechanical_summary() {
        let mut session = Vec::new();
        ensure_non_empty(&mut session, Some(Message::user_text("hello")), "test");
        assert_eq!(session.len(), 2);
        assert_eq!(summary_kind(&session[0]), Some(CompactionKind::Mechanical));
        assert_eq!(session[1].text(), "hello");
    }

    #[test]
    fn non_empty_history_is_untouched() {
        let mut session = vec![Message::user_text("a")];
        ensure_non_empty(&mut session, None, "test");
        assert_eq!(session.len(), 1);
    }

    #[test]
    fn cuts_never_split_tool_use_from_result() {
        let session = vec![
            Message::user_text("q"),
            Message::assistant(vec![ContentBlock::tool_use(
                "t1",
                "read",
                serde_json::json!({}),
            )]),
            Message::user(vec![ContentBlock::tool_result("t1", "ok", false)]),
            Message::assistant_text("done"),
        ];
        // Inside the current turn, any step boundary is a cut.
        assert_eq!(
            blocked_cuts(&session, 0),
            vec![false, false, true, false, false]
        );
        // Once the turn is past, only the next turn's start is.
        let mut session = session;
        session.push(Message::user_text("next"));
        let blocked = blocked_cuts(&session, 4);
        assert_eq!(blocked, vec![false, true, true, true, false, false]);
    }

    fn summary(kind: CompactionKind, text: &str) -> Message {
        summary_message(kind, None, text.to_string())
    }

    #[test]
    fn a_stamp_goes_on_the_harness_header_and_reads_back() {
        let llm = stamp_turns(
            "[LLM COMPACTION SUMMARY of 3 messages]\nbody\n[ACTIVE WORK FRAME]".into(),
            (4, 9),
        );
        assert_eq!(
            llm,
            "[LLM COMPACTION SUMMARY of 3 messages, turns 4-9]\nbody\n[ACTIVE WORK FRAME]"
        );
        assert_eq!(stamped_turns(&llm), Some((4, 9)));
        let mechanical = stamp_turns(mechanical_summary_text(&SpanFacts::default(), "p"), (0, 2));
        assert!(mechanical.starts_with(
            "[MECHANICAL COMPACTION SUMMARY: no model wrote this, turns 0-2]\nMessages replaced:"
        ));
        assert_eq!(stamped_turns(&mechanical), Some((0, 2)));
        // A header that does not end its line in `]` is left alone, and only the first line
        // counts: a model's words below it cannot claim turns.
        assert_eq!(stamp_turns("no header".into(), (1, 2)), "no header");
        assert_eq!(
            stamped_turns("[LLM COMPACTION SUMMARY of 2 messages]\nwhat, turns 5-90]"),
            None
        );
        assert_eq!(stamped_turns("[x, turns 9-3]"), None);
        assert_eq!(stamped_turns("[x, turns a-3]"), None);
    }

    #[test]
    fn turns_count_on_past_every_summary_and_never_overflow() {
        let session = vec![
            summary(
                CompactionKind::Llm,
                "[LLM COMPACTION SUMMARY of 5 messages, turns 0-9]",
            ),
            Message::user_text("a"),
            summary(
                CompactionKind::Llm,
                "[LLM COMPACTION SUMMARY of 4 messages]\nold",
            ),
            summary(
                CompactionKind::Mechanical,
                "[MECHANICAL COMPACTION SUMMARY: no model wrote this]\nMessages replaced: 3",
            ),
            summary(CompactionKind::Mechanical, "earlier turns"),
            // A stamp that claims turns already numbered counts as many turns, after them.
            summary(
                CompactionKind::Llm,
                "[LLM COMPACTION SUMMARY of 2 messages, turns 1-2]",
            ),
            // A stamp past the turns before it is kept as it is.
            summary(
                CompactionKind::Llm,
                "[LLM COMPACTION SUMMARY of 2 messages, turns 40-41]",
            ),
            Message::assistant_text("b"),
        ];
        assert_eq!(
            message_turns(0, &session),
            Some(vec![
                (0, 9),
                (10, 10),
                (11, 14),
                (15, 17),
                (18, 18),
                (19, 20),
                (40, 41),
                (42, 42),
            ])
        );
        assert_eq!(message_turns(7, &[]), Some(vec![]));
        let two = [Message::user_text("a"), Message::user_text("b")];
        assert_eq!(
            message_turns(u64::MAX - 1, &two),
            Some(vec![(u64::MAX - 1, u64::MAX - 1), (u64::MAX, u64::MAX)])
        );
        assert_eq!(message_turns(u64::MAX, &two), None);
        let wide = [summary(
            CompactionKind::Llm,
            "[LLM COMPACTION SUMMARY of 9 messages]",
        )];
        assert_eq!(message_turns(u64::MAX - 1, &wide), None);
        let stamped = [summary(
            CompactionKind::Llm,
            "[LLM COMPACTION SUMMARY of 9 messages, turns 0-8]",
        )];
        assert_eq!(message_turns(u64::MAX - 1, &stamped), None);
        let legacy_bad = [summary(
            CompactionKind::Llm,
            "[LLM COMPACTION SUMMARY of many messages]",
        )];
        assert_eq!(message_turns(3, &legacy_bad), Some(vec![(3, 3)]));
        let mechanical_bad = [summary(
            CompactionKind::Mechanical,
            "[MECHANICAL COMPACTION SUMMARY: no model wrote this]",
        )];
        assert_eq!(message_turns(3, &mechanical_bad), Some(vec![(3, 3)]));
    }
}
