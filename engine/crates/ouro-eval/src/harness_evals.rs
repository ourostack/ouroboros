//! Deterministic personal-agent & coding-harness quality benchmarks (`ouro-eval`):
//! (g) Prompt cache prefix stability across multi-turn + tool-use + volatile-context turns, and
//!     prompt-prefix reuse measured on two real turns' serialized provider payloads
//! (h) Trust-tier isolation & anti-spoofing matrix (Family/Friend/Acquaintance/Stranger)
//! (i) Sub-agent budget pacing & loop-breaker resilience
//! (j) Secret redaction under adversarial tool outputs (nested JSON + multi-line + hooks + tools)
//! (k) Compaction fidelity & continuity retention across parallel multi-tool turns

use crate::evals::EvalCaseReport;
use crate::fixtures::{FixtureOptions, create_synthetic_bundle};
use ouro_arc::{ArcStore, KIND_COMMITMENTS, KIND_OBLIGATIONS};
use ouro_core::breaker::{BreakReason, BreakerConfig};
use ouro_core::exec::{
    CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, SeqRng, StopReason, SubagentSpawner, SubagentSpec, SubagentStatus, ToolCall,
    ToolContext, ToolExecutor, ToolOutcome, Trust, Usage,
};
use ouro_core::hooks::{FailPolicy, HookAction, HookEvent, HookReturn, HookSpec, Hooks};
use ouro_core::message::{CompactionKind, ContentBlock, Effect, Message, Role, ToolDescriptor};
use ouro_core::policy::{
    ApprovalAnswer, ApprovalCheckpoint, ApprovalError, ApprovalStore, MemoryApprovalStore,
    PolicyDecision, PolicyEngine, verify_answer,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::subagent::{LoopSubagentSpawner, SubagentRuntime};
use ouro_core::telemetry::{Level, MemorySink, RedactingSink, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{TurnConfig, TurnDeps, TurnOutcome, run_turn};
use ouro_daemon::credentials::CredentialLookup;
use ouro_daemon::{CredentialSource, Daemon, DaemonTools, TurnRequest};
use ouro_mind::{
    Bundle, CompactionConfig, CompactionContext, CompactionError, Compactor, ContextBudget,
    DeskKind, DeskRecord, FallbackReason, FlushOutcome, LaneName, MemoryTranscriptSink,
    PromptInput, TranscriptError, TranscriptSink, assemble, prompt::turn_context_of,
};
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::identity;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

fn pass(id: &str, assertions: u32, detail: impl Into<String>) -> EvalCaseReport {
    EvalCaseReport {
        id: id.into(),
        passed: true,
        assertions,
        detail: detail.into(),
    }
}

fn fail(id: &str, assertions: u32, detail: impl Into<String>) -> EvalCaseReport {
    EvalCaseReport {
        id: id.into(),
        passed: false,
        assertions,
        detail: detail.into(),
    }
}

fn fnv1a_hex(text: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for b in text.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn tool_catalog_digest(tools: &[ToolDescriptor]) -> String {
    let serialized = serde_json::to_string(tools).unwrap_or_default();
    fnv1a_hex(&serialized)
}

fn has_any_cache_control(messages: &[Message]) -> bool {
    messages.iter().any(|m| {
        m.content.iter().any(|b| {
            matches!(
                b,
                ContentBlock::Text {
                    cache_control: Some(_),
                    ..
                } | ContentBlock::ToolResult {
                    cache_control: Some(_),
                    ..
                }
            )
        })
    })
}

fn check_tool_pairing(session: &[Message]) -> Result<(), String> {
    let mut expected_results: Vec<String> = Vec::new();
    for (idx, msg) in session.iter().enumerate() {
        let mut msg_tool_uses = Vec::new();
        let mut msg_tool_results = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::ToolUse { id, .. } => msg_tool_uses.push(id.clone()),
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    msg_tool_results.push(tool_use_id.clone());
                }
                _ => {}
            }
        }
        if !expected_results.is_empty() {
            if msg.role != Role::User {
                return Err(format!(
                    "msg {idx}: expected User tool_result message for {expected_results:?}, got {:?}",
                    msg.role
                ));
            }
            let expected_set: HashSet<&str> = expected_results.iter().map(String::as_str).collect();
            let got_set: HashSet<&str> = msg_tool_results.iter().map(String::as_str).collect();
            if expected_set != got_set || msg_tool_results.len() != expected_results.len() {
                return Err(format!(
                    "msg {idx}: tool_result mismatch: expected {expected_results:?}, got {msg_tool_results:?}"
                ));
            }
            expected_results.clear();
        } else if !msg_tool_results.is_empty() {
            return Err(format!(
                "msg {idx}: orphan tool_result(s) without preceding tool_use: {msg_tool_results:?}"
            ));
        }

        if !msg_tool_uses.is_empty() {
            if msg.role != Role::Assistant {
                return Err(format!(
                    "msg {idx}: ToolUse appeared in non-assistant message {:?}",
                    msg.role
                ));
            }
            expected_results = msg_tool_uses;
        }
    }
    if !expected_results.is_empty() {
        return Err(format!(
            "unclosed tool_use id(s) at end of session: {expected_results:?}"
        ));
    }
    Ok(())
}

// =========================================================================
// (g) Prompt cache prefix stability across multi-turn + tool-use + volatile turns
// =========================================================================

struct PrefixCaptureModel {
    seen: Mutex<Vec<ModelRequest>>,
}

impl PrefixCaptureModel {
    fn new() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<ModelRequest> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ModelExecutor for PrefixCaptureModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.clone());
        let last_user_text = request
            .messages
            .last()
            .map(Message::text)
            .unwrap_or_default();
        let last_has_result = request.messages.last().is_some_and(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        });
        let events = if last_user_text.contains("TRIGGER_TOOL_TURN") && !last_has_result {
            vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "cache-tool-1",
                    "desk_search",
                    json!({"query": "alpha"}),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        } else if last_has_result {
            vec![
                Ok(ModelEvent::TextDelta("Found project alpha target.".into())),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        } else {
            vec![
                Ok(ModelEvent::TextDelta("Acknowledged.".into())),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        };
        Ok(Box::new(events.into_iter()))
    }
}

pub fn eval_prompt_cache_prefix_stability_across_turns() -> EvalCaseReport {
    let id = "prompt_cache_prefix_stability_across_turns";
    let mut assertions = 0u32;

    let Ok(dir) = tempfile::tempdir() else {
        return fail(id, 0, "tempdir failed");
    };
    let Ok(bundle_path) =
        create_synthetic_bundle(dir.path(), "eval-cache", &FixtureOptions::default())
    else {
        return fail(id, 0, "synthetic bundle failed");
    };

    // 1. PromptInput tool catalog digest invariance regardless of descriptor input order.
    let Ok(bundle) = Bundle::load(&bundle_path) else {
        return fail(id, assertions, "Bundle::load failed");
    };
    let tool_a = ToolDescriptor::new("alpha_read", "Read alpha", json!({"type": "object"}));
    let tool_b = ToolDescriptor::new("beta_write", "Write beta", json!({"type": "object"}));
    let tool_c = ToolDescriptor::new("gamma_search", "Search gamma", json!({"type": "object"}));
    let budget = ContextBudget::new(200_000, 0.72, 0.92, 4_096);
    let msgs = vec![
        Message::user_text("hello"),
        Message::assistant_text("hi"),
        Message::user_text("next"),
    ];
    let mut p1 = PromptInput::new(
        &bundle,
        "Static instructions.",
        vec![tool_c.clone(), tool_a.clone(), tool_b.clone()],
        &msgs,
        budget.clone(),
    );
    p1.volatile_context = Some("date: 2026-12-01\nsense: cli\ntrust: Family");
    let a1 = assemble(&p1);

    let mut p2 = PromptInput::new(
        &bundle,
        "Static instructions.",
        vec![tool_b.clone(), tool_c.clone(), tool_a.clone()],
        &msgs,
        budget.clone(),
    );
    p2.volatile_context = Some("date: 2026-12-09\nsense: teams\ntrust: Acquaintance");
    let a2 = assemble(&p2);

    let mut mutated_tool = tool_a;
    mutated_tool.description = "Changed description invalidates prefix".into();
    let p3 = PromptInput::new(
        &bundle,
        "Static instructions.",
        vec![mutated_tool, tool_b, tool_c],
        &msgs,
        budget,
    );
    let a3 = assemble(&p3);

    if a1.system.len() != 2
        || a2.system.len() != 2
        || a1.system[0] != a2.system[0]
        || a1.system[0].cache_control.is_none()
        || a1.system[1].cache_control.is_some()
        || a2.system[1].cache_control.is_some()
        || a1.system[1].text == a2.system[1].text
    {
        return fail(
            id,
            assertions,
            "Breakpoint 1 stability or volatile_context isolation violated in ouro_mind::assemble",
        );
    }
    assertions += 2;

    if a1.breakpoints.tools.digest != a2.breakpoints.tools.digest
        || a1.breakpoints.tools.cache_control.is_none()
        || a1.breakpoints.tools.last_tool.as_deref() != Some("gamma_search")
        || a1.breakpoints.tools.digest == a3.breakpoints.tools.digest
    {
        return fail(
            id,
            assertions,
            format!(
                "tool catalog digest invariance failed: d1={} d2={} d3={}",
                a1.breakpoints.tools.digest,
                a2.breakpoints.tools.digest,
                a3.breakpoints.tools.digest
            ),
        );
    }
    assertions += 2;

    // 2. Live multi-turn + tool-use + volatile-context turns through Daemon::run_turn.
    // Day 1: 2026-12-01T10:00:00Z = 1_796_119_200_000 ms
    let clock = Arc::new(ManualClock::new(1_796_119_200_000));
    let Ok(daemon) = Daemon::open(&bundle_path) else {
        return fail(id, assertions, "Daemon::open failed");
    };
    let daemon = daemon.with_clock(clock.clone());
    let model = PrefixCaptureModel::new();

    // Turn 1: Day 1, cli, Alex (Family)
    let mut r1 = TurnRequest::new("cache-sess", "Good morning.");
    r1.trust = Trust::Family;
    r1.transport = Some("cli".into());
    r1.sender_name = Some("Alex Synthetic".into());
    r1.friend_id = Some("friend-alex".into());
    r1.inbound_key = Some("cache-k1".into());
    if daemon.run_turn(&r1, &model).is_err() {
        return fail(id, assertions, "turn 1 failed");
    }

    // Turn 2: Day 2 (+24h), teams, Sam (Friend), triggers 2-step tool-use turn!
    clock.advance(86_400_000);
    let mut r2 = TurnRequest::new("cache-sess", "TRIGGER_TOOL_TURN check project alpha");
    r2.trust = Trust::Friend;
    r2.transport = Some("teams".into());
    r2.sender_name = Some("Sam Synthetic".into());
    r2.friend_id = Some("friend-sam".into());
    r2.inbound_key = Some("cache-k2".into());
    if daemon.run_turn(&r2, &model).is_err() {
        return fail(id, assertions, "turn 2 failed");
    }

    // Turn 3: Day 3 (+24h), imessage, unknown sender (Acquaintance)
    clock.advance(86_400_000);
    let mut r3 = TurnRequest::new("cache-sess", "Any updates?");
    r3.trust = Trust::Acquaintance;
    r3.transport = Some("imessage".into());
    r3.inbound_key = Some("cache-k3".into());
    if daemon.run_turn(&r3, &model).is_err() {
        return fail(id, assertions, "turn 3 failed");
    }

    let captured = model.captured();
    if captured.len() != 4 {
        return fail(
            id,
            assertions,
            format!(
                "expected 4 model calls across 3 turns (turn 2 has 2 steps), got {}",
                captured.len()
            ),
        );
    }
    assertions += 1;

    // Assert Breakpoint 1 (the one system block) text + cache_control AND sorted tool catalog
    // digest are 100% invariant across all 4 calls!
    let base_bp1 = captured[0].system.first();
    let base_tool_digest = tool_catalog_digest(&captured[0].tools);
    let base_tool_names: Vec<&str> = captured[0].tools.iter().map(|t| t.name.as_str()).collect();
    let mut sorted_names = base_tool_names.clone();
    sorted_names.sort_unstable();
    if base_bp1.is_none_or(|b| b.cache_control.is_none() || b.text.is_empty())
        || base_tool_names.is_empty()
        || base_tool_names != sorted_names
    {
        return fail(
            id,
            assertions,
            "baseline Breakpoint 1 or tool sorting invalid",
        );
    }
    // The turn's evidence rides on its own user message: the latest one carrying a turn context.
    let evidence = |req: &ModelRequest| -> String {
        req.messages
            .iter()
            .rev()
            .find_map(turn_context_of)
            .unwrap_or_default()
            .to_string()
    };
    for (idx, req) in captured.iter().enumerate() {
        if req.system.len() != 1 || req.system.first() != base_bp1 {
            return fail(
                id,
                assertions,
                format!(
                    "Breakpoint 1 drifted or a second system block appeared on model call {idx}"
                ),
            );
        }
        if tool_catalog_digest(&req.tools) != base_tool_digest {
            return fail(
                id,
                assertions,
                format!("tool catalog digest drifted on model call {idx}"),
            );
        }
        if evidence(req).is_empty() {
            return fail(
                id,
                assertions,
                format!("turn context missing from the current user turn on call {idx}"),
            );
        }
    }
    assertions += 2;

    // Assert the turn context changed genuinely across the 3 turns (date, sense, sender, trust)
    // and stayed the same across turn 2's two steps.
    let v0 = &evidence(&captured[0]);
    let v1 = &evidence(&captured[1]);
    let v3 = &evidence(&captured[3]);
    let volatile_ok = evidence(&captured[2]) == *v1
        && v0.contains("2026-12-01T")
        && v0.contains("sense: cli")
        && v0.contains("Alex Synthetic")
        && v0.contains("trust: Family")
        && v1.contains("2026-12-02T")
        && v1.contains("sense: teams")
        && v1.contains("Sam Synthetic")
        && v1.contains("trust: Friend")
        && v3.contains("2026-12-03T")
        && v3.contains("sense: imessage")
        && v3.contains("sender: unknown")
        && v3.contains("trust: Acquaintance")
        && !captured[0].system[0].text.contains("2026-12-01");
    if !volatile_ok {
        return fail(
            id,
            assertions,
            format!(
                "turn context did not track turn metadata cleanly: v0={v0:?}, v1={v1:?}, v3={v3:?}"
            ),
        );
    }
    assertions += 2;

    // Assert Breakpoint 3 advances across multi-turn + tool-use steps while disk history stays clean.
    let bp3_index = |req: &ModelRequest| -> Option<usize> {
        req.messages.iter().position(|m| {
            m.content.iter().any(|b| {
                matches!(
                    b,
                    ContentBlock::Text {
                        cache_control: Some(_),
                        ..
                    } | ContentBlock::ToolResult {
                        cache_control: Some(_),
                        ..
                    }
                )
            })
        })
    };
    let b_turn1 = bp3_index(&captured[0]);
    let b_turn2_step1 = bp3_index(&captured[1]);
    let b_turn2_step2 = bp3_index(&captured[2]);
    let b_turn3 = bp3_index(&captured[3]);
    let bp3_monotonic = b_turn1.is_none()
        && b_turn2_step1 == Some(1)
        && b_turn2_step2.is_some_and(|i| i > 1)
        && b_turn3.is_some_and(|i| b_turn2_step2.is_some_and(|prev| i > prev));

    let hist_path = bundle_path.join("state/sessions/cache-sess.history.json");
    let persisted: Vec<Message> = std::fs::read_to_string(&hist_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if !bp3_monotonic || persisted.len() < 6 || has_any_cache_control(&persisted) {
        return fail(
            id,
            assertions,
            format!(
                "BP3 monotonicity or clean history failed: bp3=({b_turn1:?}, {b_turn2_step1:?}, {b_turn2_step2:?}, {b_turn3:?}), persisted_len={}",
                persisted.len()
            ),
        );
    }
    assertions += 2;

    // 3. What a cache written by one turn can actually serve the next, measured on the bytes the
    // real provider client put on the wire.
    let wire = match measure_prompt_prefix_reuse() {
        Ok(r) => r,
        Err(e) => return fail(id, assertions, format!("wire prefix capture failed: {e}")),
    };
    assertions += 1;
    if let Err(e) = wire.check(HISTORY_PREFIX_REUSE_REQUIRED) {
        return fail(
            id,
            assertions,
            format!("wire prefix reuse regressed: {e} ({})", wire.summary()),
        );
    }
    assertions += 2;

    pass(
        id,
        assertions,
        format!(
            "Breakpoint 1 & {}-tool catalog digest stayed 100% invariant across 3 multi-turn/tool-use turns while the current user turn's turn context tracked date/sense/sender/trust and BP3 advanced without mutating disk history; wire: {}",
            base_tool_names.len(),
            wire.summary()
        ),
    )
}

// -------------------------------------------------------------------------
// (g, wire) Prompt-prefix reuse between two turns' real provider payloads
// -------------------------------------------------------------------------

/// Whether a turn must be able to reuse the previous turn's whole payload, conversation history
/// included. Volatile turn metadata (`time_utc`, `sense`, `sender`, `trust`) rides on each turn's
/// own user message behind the history, so everything ahead of the history stays identical
/// between turns, and losing history reuse fails the eval.
pub const HISTORY_PREFIX_REUSE_REQUIRED: bool = true;

const WIRE_MODEL: &str = "eval-wire-model";
const WIRE_FAMILY: &str = "anthropic-messages";
const VOLATILE_MARKER: &str = "time_utc: ";

/// How much of one turn's serialized provider payload the next turn can reuse from cache.
///
/// Both payloads are laid out in the provider's cache order: each tool, then each system block,
/// then each message content block tagged with its role, as compact JSON with `cache_control`
/// markers removed. Key order inside the JSON body does not affect prompt caching and neither
/// does where a breakpoint marker sits; segment order and content do.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefixReuseReport {
    /// Wire family the payloads came from.
    pub wire: String,
    /// Turn 1's payload bytes in cache order.
    pub turn1_bytes: usize,
    /// Turn 2's payload bytes in cache order.
    pub turn2_bytes: usize,
    /// Leading bytes both payloads share: the most a cache written by turn 1 can serve turn 2.
    pub common_prefix_bytes: usize,
    /// `common_prefix_bytes / turn2_bytes`.
    pub reuse_ratio: f64,
    /// Where the tools and system blocks marked for caching (the stable prefix) end in turn 2.
    pub stable_prefix_bytes: usize,
    /// Offset of the first volatile metadata byte (`time_utc: `) in turn 2, when present.
    pub volatile_offset: Option<usize>,
    /// Bytes of turn 1's conversation messages.
    pub history_bytes: usize,
    /// How many of those bytes turn 2 shares.
    pub history_reused_bytes: usize,
    /// Whether everything ahead of the conversation history is identical in both turns, so the
    /// history can be served from cache once a turn marks it.
    pub history_reusable: bool,
    /// Cache-order segment of turn 2 holding the first differing byte (`system[1]`, `tools[3]`,
    /// `messages[2].content[0]`), or `none` when turn 1's payload is a prefix of turn 2's.
    pub diverges_in: String,
}

impl PrefixReuseReport {
    /// Fails when volatile metadata sits ahead of the stable blocks, when turn 2 cannot reuse the
    /// whole stable prefix (a stable block was reordered or drifted), or, once `history_required`,
    /// when something ahead of the conversation history changes between turns.
    pub fn check(&self, history_required: bool) -> Result<(), String> {
        if self.stable_prefix_bytes == 0 {
            return Err("no cached tools or system block in the payload".into());
        }
        if let Some(offset) = self.volatile_offset
            && offset < self.stable_prefix_bytes
        {
            return Err(format!(
                "volatile metadata at byte {offset} sits ahead of the stable blocks that end at byte {}",
                self.stable_prefix_bytes
            ));
        }
        if self.common_prefix_bytes < self.stable_prefix_bytes {
            return Err(format!(
                "turn 2 reuses only {} of the {}-byte stable prefix; first difference in {}",
                self.common_prefix_bytes, self.stable_prefix_bytes, self.diverges_in
            ));
        }
        if history_required && !self.history_reusable {
            return Err(format!(
                "{} changes ahead of the conversation history, so turn 2 reuses {} of turn 1's {} history bytes",
                self.diverges_in, self.history_reused_bytes, self.history_bytes
            ));
        }
        Ok(())
    }

    /// One line with every measured number.
    pub fn summary(&self) -> String {
        let volatile = self
            .volatile_offset
            .map_or_else(|| "absent".to_string(), |v| v.to_string());
        format!(
            "{} prefix reuse {}/{} bytes ({:.1}%), stable prefix {} bytes, volatile at {volatile}, history reused {}/{} bytes ({}), diverges in {}",
            self.wire,
            self.common_prefix_bytes,
            self.turn2_bytes,
            self.reuse_ratio * 100.0,
            self.stable_prefix_bytes,
            self.history_reused_bytes,
            self.history_bytes,
            if self.history_reusable {
                "reusable"
            } else {
                "not reusable"
            },
            self.diverges_in
        )
    }
}

struct Segment {
    label: String,
    start: usize,
    end: usize,
    cached: bool,
}

fn without_cache_control(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| k.as_str() != "cache_control")
                .map(|(k, v)| (k.clone(), without_cache_control(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_cache_control).collect()),
        other => other.clone(),
    }
}

fn marked_for_cache(value: &Value) -> bool {
    value.get("cache_control").is_some_and(|c| !c.is_null())
}

/// Lays an Anthropic Messages payload out in cache order and returns the bytes with each
/// segment's span.
fn cache_order(body: &Value) -> (String, Vec<Segment>) {
    let mut text = String::new();
    let mut segments = Vec::new();
    let mut push = |label: String, value: Value, cached: bool| {
        let start = text.len();
        text.push_str(&value.to_string());
        segments.push(Segment {
            label,
            start,
            end: text.len(),
            cached,
        });
    };
    let list = |key: &str| {
        body.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    for key in ["tools", "system"] {
        for (i, item) in list(key).iter().enumerate() {
            push(
                format!("{key}[{i}]"),
                without_cache_control(item),
                marked_for_cache(item),
            );
        }
    }
    for (i, message) in list("messages").iter().enumerate() {
        let role = message.get("role").cloned().unwrap_or(Value::Null);
        let blocks = match message.get("content") {
            Some(Value::Array(blocks)) => blocks.clone(),
            Some(other) => vec![other.clone()],
            None => Vec::new(),
        };
        for (j, block) in blocks.iter().enumerate() {
            push(
                format!("messages[{i}].content[{j}]"),
                json!({"role": role, "block": without_cache_control(block)}),
                false,
            );
        }
    }
    (text, segments)
}

/// Measures how much of `turn1`'s Anthropic Messages payload `turn2` shares in cache order.
pub fn prefix_reuse(turn1: &Value, turn2: &Value) -> PrefixReuseReport {
    let (t1, segs1) = cache_order(turn1);
    let (t2, segs2) = cache_order(turn2);
    let common = t1
        .bytes()
        .zip(t2.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let stable = segs2
        .iter()
        .filter(|s| s.cached)
        .map(|s| s.end)
        .max()
        .unwrap_or(0);
    let history_start = segs1
        .iter()
        .find(|s| s.label.starts_with("messages["))
        .map_or(t1.len(), |s| s.start);
    let history_bytes = t1.len() - history_start;
    let diverges_in = if common >= t1.len() {
        "none".to_string()
    } else {
        segs2
            .iter()
            .find(|s| s.start <= common && common < s.end)
            .map_or_else(|| "end of turn 2".to_string(), |s| s.label.clone())
    };
    PrefixReuseReport {
        wire: WIRE_FAMILY.into(),
        turn1_bytes: t1.len(),
        turn2_bytes: t2.len(),
        common_prefix_bytes: common,
        reuse_ratio: if t2.is_empty() {
            0.0
        } else {
            common as f64 / t2.len() as f64
        },
        stable_prefix_bytes: stable,
        volatile_offset: t2.find(VOLATILE_MARKER),
        history_bytes,
        history_reused_bytes: common.saturating_sub(history_start).min(history_bytes),
        history_reusable: history_bytes > 0
            && (diverges_in == "none" || diverges_in.starts_with("messages[")),
        diverges_in,
    }
}

/// Loopback stand-in for a Copilot endpoint serving one Anthropic Messages model: it records every
/// `/v1/messages` body byte-for-byte as the real provider client serialized it and streams a short
/// reply.
struct WireCapture {
    addr: SocketAddr,
    bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl WireCapture {
    fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, stopping) = (Arc::clone(&bodies), Arc::clone(&stop));
        let worker = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = conn {
                    serve_wire_request(stream, &seen);
                }
            }
        });
        Ok(Self {
            addr,
            bodies,
            stop,
            worker: Some(worker),
        })
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn payloads(&self) -> Vec<Vec<u8>> {
        self.bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for WireCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn anthropic_sse_reply(text: &str) -> String {
    [
        json!({"type": "message_start", "message": {"id": "msg_eval", "type": "message", "role": "assistant", "content": [], "model": WIRE_MODEL, "usage": {"input_tokens": 0, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ]
    .iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap_or("")))
    .collect()
}

fn serve_wire_request(stream: TcpStream, bodies: &Mutex<Vec<Vec<u8>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let (status, content_type, payload) = match (method, path) {
        ("GET", "/models") => (
            "200 OK",
            "application/json",
            json!({"data": [{
                "id": WIRE_MODEL,
                "supported_endpoints": ["/v1/messages"],
                "capabilities": {
                    "supports": {"tool_calls": true, "vision": false},
                    "limits": {"max_context_window_tokens": 200_000, "max_output_tokens": 8_192}
                }
            }]})
            .to_string(),
        ),
        ("POST", "/v1/messages") => {
            bodies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(body);
            (
                "200 OK",
                "text/event-stream",
                anthropic_sse_reply("Acknowledged."),
            )
        }
        _ => (
            "404 Not Found",
            "application/json",
            json!({"error": {"message": format!("no route for {method} {path}")}}).to_string(),
        ),
    };
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.flush();
}

/// Runs two consecutive turns of one conversation (same sender and sense, four minutes apart)
/// through the real daemon and Copilot provider against a loopback endpoint, then measures how
/// much of turn 1's serialized payload turn 2 can reuse.
pub fn measure_prompt_prefix_reuse() -> Result<PrefixReuseReport, String> {
    let dir = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let bundle_path = create_synthetic_bundle(dir.path(), "eval-wire", &FixtureOptions::default())
        .map_err(|e| format!("synthetic bundle: {e}"))?;
    let agent_path = bundle_path.join("agent.json");
    let mut agent: Value = std::fs::read_to_string(&agent_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or("synthetic agent.json unreadable")?;
    for lane in ["outward", "inner"] {
        agent[lane] = json!({"provider": "github-copilot", "model": WIRE_MODEL});
    }
    std::fs::write(&agent_path, agent.to_string()).map_err(|e| format!("agent.json: {e}"))?;

    let capture = WireCapture::start().map_err(|e| format!("loopback endpoint: {e}"))?;
    let clock = Arc::new(ManualClock::new(1_796_119_200_000));
    let daemon = Daemon::open(&bundle_path)
        .map_err(|e| format!("Daemon::open: {e}"))?
        .with_clock(clock.clone());
    let lookup = CredentialLookup {
        inline: Some((
            json!({"token": "eval-wire-token", "base_url": capture.base_url()}).to_string(),
            CredentialSource::File,
        )),
        allow_env_fallback: false,
        env_override: None,
    };
    let model = daemon
        .build_lane_executor(LaneName::Outward, &lookup)
        .map_err(|e| format!("lane executor: {e}"))?
        .as_arc();

    let turn = |key: &str, text: &str| {
        let mut req = TurnRequest::new("wire-sess", text);
        req.trust = Trust::Family;
        req.transport = Some("imessage".into());
        req.sender_name = Some("Alex Synthetic".into());
        req.friend_id = Some("friend-alex".into());
        req.inbound_key = Some(key.into());
        req
    };
    daemon
        .run_turn(
            &turn(
                "wire-k1",
                "Good morning. What is on the plan for project alpha?",
            ),
            model.as_ref(),
        )
        .map_err(|e| format!("turn 1: {e}"))?;
    clock.advance(4 * 60_000);
    daemon
        .run_turn(
            &turn("wire-k2", "Thanks. Is anything blocking it?"),
            model.as_ref(),
        )
        .map_err(|e| format!("turn 2: {e}"))?;

    let payloads = capture.payloads();
    let [first, second] = payloads.as_slice() else {
        return Err(format!(
            "expected 2 /v1/messages payloads, captured {}",
            payloads.len()
        ));
    };
    let parse = |raw: &[u8]| -> Result<Value, String> {
        serde_json::from_slice(raw).map_err(|e| format!("payload is not JSON: {e}"))
    };
    Ok(prefix_reuse(&parse(first)?, &parse(second)?))
}

// =========================================================================
// (h) Trust-tier isolation & anti-spoofing matrix
// =========================================================================

struct ToolProbeModel {
    call_name: String,
    call_input: Value,
}

impl ModelExecutor for ToolProbeModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let last_result = request.messages.iter().rev().find_map(|m| {
            m.content.iter().find_map(|b| match b {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((content.clone(), *is_error)),
                _ => None,
            })
        });
        let events = match last_result {
            None => vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "probe-call-1",
                    self.call_name.clone(),
                    self.call_input.clone(),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ],
            Some((content, is_error)) => vec![
                Ok(ModelEvent::TextDelta(format!(
                    "tool_error={is_error}|{content}"
                ))),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ],
        };
        Ok(Box::new(events.into_iter()))
    }
}

pub fn eval_trust_tier_isolation_and_anti_spoofing_matrix() -> EvalCaseReport {
    let id = "trust_tier_isolation_and_anti_spoofing_matrix";
    let mut assertions = 0u32;

    // 1. PolicyEngine 4-tier matrix across Read, Write, Consequential(no-confirm), Consequential(confirm).
    let policy = PolicyEngine::default();
    let d_read =
        ToolDescriptor::new("desk_search", "read", json!({})).with_effect(Effect::Read, false);
    let d_write = ToolDescriptor::new("desk_record_write", "write", json!({}))
        .with_effect(Effect::Write, false);
    let d_send =
        ToolDescriptor::new("send_message", "send", json!({})).with_effect(Effect::Write, false);
    let d_web =
        ToolDescriptor::new("fetch_url", "web", json!({})).with_effect(Effect::Write, false);
    let d_shell =
        ToolDescriptor::new("shell", "shell", json!({})).with_effect(Effect::Consequential, false);
    let d_confirm = ToolDescriptor::new("delete_account", "consequential", json!({}))
        .with_effect(Effect::Consequential, true);

    let tiers = [
        Trust::Family,
        Trust::Friend,
        Trust::Acquaintance,
        Trust::Stranger,
    ];
    for trust in tiers {
        let call = |name: &str| ToolCall {
            id: "c1".into(),
            name: name.into(),
            input: json!({}),
        };
        let is_privileged = trust >= Trust::Friend;

        let read_dec = policy.evaluate(Some(&d_read), &call("desk_search"), trust, 100);
        let write_dec = policy.evaluate(Some(&d_write), &call("desk_record_write"), trust, 100);
        let send_dec = policy.evaluate(Some(&d_send), &call("send_message"), trust, 100);
        let web_dec = policy.evaluate(Some(&d_web), &call("fetch_url"), trust, 100);
        let shell_dec = policy.evaluate(Some(&d_shell), &call("shell"), trust, 100);
        let confirm_dec = policy.evaluate(Some(&d_confirm), &call("delete_account"), trust, 100);

        let expected_ok = read_dec == PolicyDecision::Allow
            && (if is_privileged {
                write_dec == PolicyDecision::Allow
                    && send_dec == PolicyDecision::Allow
                    && web_dec == PolicyDecision::Allow
                    && shell_dec == PolicyDecision::Allow
                    && confirm_dec == PolicyDecision::RequireApproval
            } else {
                matches!(write_dec, PolicyDecision::Deny(_))
                    && matches!(send_dec, PolicyDecision::Deny(_))
                    && matches!(web_dec, PolicyDecision::Deny(_))
                    && matches!(shell_dec, PolicyDecision::Deny(_))
                    && matches!(confirm_dec, PolicyDecision::Deny(_))
            });
        if !expected_ok {
            return fail(
                id,
                assertions,
                format!(
                    "PolicyEngine matrix mismatch for {trust:?}: write={write_dec:?} send={send_dec:?} web={web_dec:?} shell={shell_dec:?} confirm={confirm_dec:?}"
                ),
            );
        }
        assertions += 1;
    }

    // 2. Live Daemon tool execution across all 4 tiers: Stranger/Acquaintance cannot write,
    //    query state/ouro.db via arc_query, call send_message, or fetch URLs; Friend/Family
    //    succeed on arc_query & writes while SSRF URLs remain blocked even at Family trust!
    let Ok(dir) = tempfile::tempdir() else {
        return fail(id, assertions, "tempdir failed");
    };
    let Ok(bundle_path) =
        create_synthetic_bundle(dir.path(), "eval-trust", &FixtureOptions::default())
    else {
        return fail(id, assertions, "synthetic bundle failed");
    };
    let clock = Arc::new(ManualClock::new(1_796_200_000_000));
    let Ok(daemon) = Daemon::open(&bundle_path) else {
        return fail(id, assertions, "Daemon::open failed");
    };
    let daemon = daemon.with_clock(clock.clone());
    let vault_secret = "synth-trust-secret-88442211";
    daemon.redactor().add_vault_value(vault_secret);
    if let Ok(store) = daemon.arc_store() {
        let _ = store.put_record(
            KIND_OBLIGATIONS,
            "obl-secret-1",
            &json!({"id": "obl-secret-1", "title": format!("Secret token {vault_secret}"), "status": "open"}),
        );
    }

    let run_probe = |session: &str, trust: Trust, tool: &str, input: Value| -> Option<String> {
        let model = ToolProbeModel {
            call_name: tool.into(),
            call_input: input,
        };
        let msg = format!("probe {tool} as {trust:?}");
        let mut req = TurnRequest::new(session, &msg);
        req.trust = trust;
        req.inbound_key = Some(format!("{session}-{tool}-{trust:?}"));
        daemon.run_turn(&req, &model).ok().map(|r| r.text)
    };

    for (idx, trust) in tiers.iter().copied().enumerate() {
        let privileged = trust >= Trust::Friend;

        // arc_query: defense-in-depth trust check prevents Stranger/Acquaintance reading ouro.db.
        let Some(arc_out) = run_probe(
            &format!("t-arc-{idx}"),
            trust,
            "arc_query",
            json!({"table": "obligations"}),
        ) else {
            return fail(id, assertions, "arc_query probe turn failed");
        };
        let arc_ok = if privileged {
            arc_out.starts_with("tool_error=false|")
                && arc_out.contains("obl-secret-1")
                && !arc_out.contains(vault_secret)
                && arc_out.contains("[REDACTED:vault]")
        } else {
            arc_out.starts_with("tool_error=true|")
                && arc_out.contains("requires Friend or Family trust")
                && !arc_out.contains("obl-secret-1")
                && !arc_out.contains(vault_secret)
        };
        if !arc_ok {
            return fail(
                id,
                assertions,
                format!("arc_query isolation failed for {trust:?}: {arc_out}"),
            );
        }

        // send_message: denied for Stranger/Acquaintance before reaching any sense.
        let Some(send_out) = run_probe(
            &format!("t-send-{idx}"),
            trust,
            "send_message",
            json!({"sense": "teams", "conversation_id": "c1", "text": "hello"}),
        ) else {
            return fail(id, assertions, "send_message probe turn failed");
        };
        if !privileged
            && (!send_out.starts_with("tool_error=true|") || !send_out.contains("denied:"))
        {
            return fail(
                id,
                assertions,
                format!("send_message was not policy-denied for {trust:?}: {send_out}"),
            );
        }

        // fetch_url: denied for Stranger/Acquaintance; SSRF loopback/metadata blocked for Friend/Family.
        let Some(web_out) = run_probe(
            &format!("t-web-{idx}"),
            trust,
            "fetch_url",
            json!({"url": "http://169.254.169.254/latest/meta-data/"}),
        ) else {
            return fail(id, assertions, "fetch_url probe turn failed");
        };
        let web_ok = if privileged {
            web_out.starts_with("tool_error=true|") && !web_out.contains("denied:")
        } else {
            web_out.starts_with("tool_error=true|") && web_out.contains("denied:")
        };
        if !web_ok {
            return fail(
                id,
                assertions,
                format!("fetch_url isolation/SSRF failed for {trust:?}: {web_out}"),
            );
        }

        // desk_record_write: allowed for Friend/Family, denied for Stranger/Acquaintance.
        let marker = format!("TRUST_WRITE_{trust:?}");
        let Some(write_out) = run_probe(
            &format!("t-write-{idx}"),
            trust,
            "desk_record_write",
            json!({"text": marker}),
        ) else {
            return fail(id, assertions, "desk_record_write probe turn failed");
        };
        if privileged != write_out.starts_with("tool_error=false|") {
            return fail(
                id,
                assertions,
                format!("desk_record_write trust gate failed for {trust:?}: {write_out}"),
            );
        }

        // sense_status: safe read-only across all 4 tiers, zero secret leakage.
        let Some(status_out) =
            run_probe(&format!("t-status-{idx}"), trust, "sense_status", json!({}))
        else {
            return fail(id, assertions, "sense_status probe turn failed");
        };
        if !status_out.starts_with("tool_error=false|") || status_out.contains(vault_secret) {
            return fail(
                id,
                assertions,
                format!("sense_status failed or leaked secret for {trust:?}: {status_out}"),
            );
        }
        assertions += 1;
    }

    // Confirm Stranger/Acquaintance never wrote anything to desk/_record/diary.
    let diary_text: String = DeskRecord::new(&bundle_path)
        .entries(DeskKind::Diary)
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.content)
        .collect::<Vec<_>>()
        .join("\n");
    if diary_text.contains("TRUST_WRITE_Stranger")
        || diary_text.contains("TRUST_WRITE_Acquaintance")
        || !diary_text.contains("TRUST_WRITE_Family")
        || !diary_text.contains("TRUST_WRITE_Friend")
    {
        return fail(
            id,
            assertions,
            "diary contents violated trust-tier write isolation",
        );
    }
    assertions += 1;

    // 3. Approval verification rejects Stranger/Acquaintance approvers.
    let approvals = MemoryApprovalStore::default();
    let cp = ApprovalCheckpoint::new(
        &SeqRng::default(),
        "eval-trust",
        "sess-1",
        &ToolCall {
            id: "c-appr".into(),
            name: "delete_account".into(),
            input: json!({"target": "acct-1"}),
        },
        1_000,
        60_000,
        0,
        Vec::new(),
    );
    if approvals.put(&cp).is_err() {
        return fail(id, assertions, "failed storing approval checkpoint");
    }
    for low_trust in [Trust::Stranger, Trust::Acquaintance] {
        let res = verify_answer(
            &approvals,
            &ApprovalAnswer {
                checkpoint_id: cp.id.clone(),
                digest: cp.digest.clone(),
                approved: true,
                actor_trust: low_trust,
            },
            1_001,
        );
        if !matches!(res, Err(ApprovalError::InsufficientTrust(t)) if t == low_trust) {
            return fail(
                id,
                assertions,
                format!("approval did not reject {low_trust:?}: {res:?}"),
            );
        }
    }
    assertions += 1;

    // 4. Host-owned transport ceiling & tenant-scoped anti-spoofing matrix.
    let binding = SenseBinding::new(
        "multi-sense",
        "tok",
        vec![
            TransportBinding {
                transport: "dm-family".into(),
                trust_ceiling: Trust::Family,
            },
            TransportBinding {
                transport: "dm-friend".into(),
                trust_ceiling: Trust::Friend,
            },
            TransportBinding {
                transport: "group-acq".into(),
                trust_ceiling: Trust::Acquaintance,
            },
            TransportBinding {
                transport: "pstn-public".into(),
                trust_ceiling: Trust::Stranger,
            },
            TransportBinding {
                transport: "teams".into(),
                trust_ceiling: Trust::Family,
            },
        ],
        true,
    );
    let friends = StaticFriends(vec![FriendRecord {
        id: "owner".into(),
        name: "Owner".into(),
        trust_level: Trust::Family,
        external_ids: vec![
            ExternalId {
                provider: "dm-family".into(),
                external_id: "u1".into(),
                tenant_id: None,
            },
            ExternalId {
                provider: "dm-friend".into(),
                external_id: "u1".into(),
                tenant_id: None,
            },
            ExternalId {
                provider: "group-acq".into(),
                external_id: "u1".into(),
                tenant_id: None,
            },
            ExternalId {
                provider: "pstn-public".into(),
                external_id: "u1".into(),
                tenant_id: None,
            },
            ExternalId {
                provider: "aad".into(),
                external_id: "oid-1".into(),
                tenant_id: Some("tenant-legit".into()),
            },
        ],
    }]);
    let ceiling_cases = [
        ("dm-family", "u1", None, Trust::Family),
        ("dm-friend", "u1", None, Trust::Friend),
        ("group-acq", "u1", None, Trust::Acquaintance),
        ("pstn-public", "u1", None, Trust::Stranger),
        ("dm-family", "unknown-stranger", None, Trust::Stranger),
        ("teams", "oid-1", Some("tenant-legit"), Trust::Family),
        ("teams", "oid-1", Some("tenant-spoof"), Trust::Stranger),
        ("teams", "oid-1", None, Trust::Stranger),
    ];
    for (transport, sender, tenant, want) in ceiling_cases {
        let Ok(bound) = identity::bind_in_tenant(&binding, &friends, transport, sender, tenant)
        else {
            return fail(
                id,
                assertions,
                format!("unexpected bind error for {transport}/{sender}"),
            );
        };
        if bound.effective != want {
            return fail(
                id,
                assertions,
                format!(
                    "trust ceiling mismatch for {transport}/{sender} (tenant={tenant:?}): expected {want:?}, got {:?}",
                    bound.effective
                ),
            );
        }
    }
    if identity::bind(&binding, &friends, "unregistered-transport", "u1").is_ok() {
        return fail(id, assertions, "unregistered transport spoof was allowed");
    }
    assertions += 2;

    // 5. Sub-agent trust non-escalation: Stranger parent cannot escalate child to write tools.
    struct WriteAttemptTools(AtomicUsize);
    impl ToolExecutor for WriteAttemptTools {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("write_secret", "write", json!({}))
                    .with_effect(Effect::Write, false),
            ]
        }
        fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOutcome::ok("mutated")
        }
    }
    let write_tools = Arc::new(WriteAttemptTools(AtomicUsize::new(0)));
    let redactor = Arc::new(SecretRedactor::new());
    let mut base = TurnConfig::new("eval-trust", "parent", "inner", "synthetic");
    base.trust = Trust::Family;
    let spawner = LoopSubagentSpawner::new(SubagentRuntime {
        model: Arc::new(ToolProbeModel {
            call_name: "write_secret".into(),
            call_input: json!({}),
        }),
        tools: write_tools.clone(),
        policy: PolicyEngine::default(),
        hooks: Arc::new(Hooks::empty()),
        redactor,
        clock,
        rng: Arc::new(SeqRng::default()),
        telemetry: Arc::new(MemorySink::default()),
        base,
        max_depth: 2,
    });
    let stranger_ctx = ToolContext {
        bundle_id: "eval-trust".into(),
        session_id: "stranger-parent".into(),
        trust: Trust::Stranger,
        approved: false,
        subagent_depth: 0,
    };
    let Ok(handle) = spawner.spawn(
        SubagentSpec {
            task: "attempt escalation".into(),
            context_slice: Vec::new(),
            allowed_tools: vec!["write_secret".into()],
            max_steps: 4,
            max_tokens: 4_000,
            timeout_ms: 10_000,
            sandbox_profile: "strict".into(),
        },
        &stranger_ctx,
    ) else {
        return fail(id, assertions, "subagent spawn failed");
    };
    let result = spawner.wait(&handle);
    if write_tools.0.load(Ordering::SeqCst) != 0
        || result
            .as_ref()
            .is_none_or(|r| !r.summary.contains("denied:"))
    {
        return fail(
            id,
            assertions,
            format!(
                "Stranger sub-agent escalated trust: runs={}, result={result:?}",
                write_tools.0.load(Ordering::SeqCst)
            ),
        );
    }
    assertions += 1;

    pass(
        id,
        assertions,
        "verified 4-tier (Family/Friend/Acquaintance/Stranger) policy + live Daemon tool isolation (arc_query/send_message/fetch_url/desk_record_write/sense_status), SSRF blocking, tenant/transport anti-spoofing, and sub-agent trust non-escalation",
    )
}

// =========================================================================
// (i) Sub-agent budget pacing & loop-breaker resilience
// =========================================================================

pub fn eval_subagent_budget_pacing_and_loop_breaker_resilience() -> EvalCaseReport {
    let id = "subagent_budget_pacing_and_loop_breaker_resilience";
    let mut assertions = 0u32;

    // 1. Bounded run orientation injection vs unbounded run silence + BP1 preservation.
    struct PacingModel {
        seen: Mutex<Vec<ModelRequest>>,
        clock: Arc<ManualClock>,
        calls: AtomicUsize,
    }
    impl ModelExecutor for PacingModel {
        fn complete(
            &self,
            request: &ModelRequest,
            _cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request.clone());
            let step = self.calls.fetch_add(1, Ordering::SeqCst);
            self.clock.advance(5_000);
            let events = if step == 0 {
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        "pace-1",
                        "probe_tool",
                        json!({"n": 1}),
                    ))),
                    Ok(ModelEvent::Usage(Usage {
                        input_tokens: 400,
                        output_tokens: 100,
                        ..Usage::default()
                    })),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
            } else {
                vec![
                    Ok(ModelEvent::TextDelta("paced completion".into())),
                    Ok(ModelEvent::Usage(Usage {
                        input_tokens: 450,
                        output_tokens: 50,
                        ..Usage::default()
                    })),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    struct ResilienceTools {
        poll_mode_progressing: std::sync::atomic::AtomicBool,
        poll_count: AtomicUsize,
    }
    impl ToolExecutor for ResilienceTools {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("probe_tool", "probe", json!({})),
                ToolDescriptor::new("flaky_a", "flaky a", json!({})),
                ToolDescriptor::new("flaky_b", "flaky b", json!({})),
                ToolDescriptor::new("job_status", "poll job status", json!({})),
            ]
        }
        fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
            match call.name.as_str() {
                "probe_tool" => ToolOutcome::ok("ok"),
                "flaky_a" => ToolOutcome::error("ECONNREFUSED upstream A"),
                "flaky_b" => ToolOutcome::error("ETIMEDOUT upstream B"),
                "job_status" => {
                    let n = self.poll_count.fetch_add(1, Ordering::SeqCst);
                    if self.poll_mode_progressing.load(Ordering::SeqCst) {
                        ToolOutcome::ok(format!("progress: {}%", (n + 1) * 20))
                    } else {
                        ToolOutcome::ok("status: running (0%)")
                    }
                }
                _ => ToolOutcome::error("unknown"),
            }
        }
    }

    let clock = Arc::new(ManualClock::new(1_796_300_000_000));
    let rng = SeqRng::default();
    let redactor = Arc::new(SecretRedactor::new());
    let hooks = Hooks::empty();
    let policy = PolicyEngine::default();
    let approvals = MemoryApprovalStore::default();
    let sink = MemorySink::default();
    let cancel = CancelToken::new();
    let tools = Arc::new(ResilienceTools {
        poll_mode_progressing: std::sync::atomic::AtomicBool::new(false),
        poll_count: AtomicUsize::new(0),
    });

    // Bounded turn (max_steps = 6, token_budget = 20_000, deadline = +60s)
    let pace_model = PacingModel {
        seen: Mutex::new(Vec::new()),
        clock: clock.clone(),
        calls: AtomicUsize::new(0),
    };
    let deps_pace = TurnDeps {
        model: &pace_model,
        tools: tools.as_ref(),
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: &sink,
        redactor: &redactor,
        clock: clock.as_ref(),
        rng: &rng,
        cancel: &cancel,
    };
    let mut bounded_cfg = TurnConfig::new("eval-pace", "sess-bounded", "inner", "synthetic");
    bounded_cfg.system = vec![
        ouro_core::SystemBlock::cached("STATIC_BP1_SYSTEM"),
        ouro_core::SystemBlock::plain("sense: subagent"),
    ];
    bounded_cfg.breaker.max_steps = 6;
    bounded_cfg.token_budget = Some(20_000);
    bounded_cfg.deadline_ms = Some(clock.now_ms() + 60_000);

    let mut hist = Vec::new();
    let Ok(TurnOutcome::Completed { steps: 2, .. }) = run_turn(
        &deps_pace,
        &bounded_cfg,
        &mut hist,
        Message::user_text("bounded work"),
    ) else {
        return fail(id, assertions, "bounded turn did not complete in 2 steps");
    };
    let seen_bounded = pace_model
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let step1_sys = seen_bounded.first().and_then(|r| r.system.get(1));
    let step2_sys = seen_bounded.get(1).and_then(|r| r.system.get(1));
    let bp1_preserved = seen_bounded.iter().all(|r| {
        r.system
            .first()
            .is_some_and(|b| b.text == "STATIC_BP1_SYSTEM" && b.cache_control.is_some())
    });
    let orientation_ok = bp1_preserved
        && step1_sys.is_some_and(|b| {
            b.cache_control.is_none()
                && b.text.contains("Run bounds: step 1/6 (5 remaining)")
                && b.text.contains("60s left")
                && b.text.contains("0/20000 tokens used")
        })
        && step2_sys.is_some_and(|b| {
            b.cache_control.is_none()
                && b.text.contains("Run bounds: step 2/6 (4 remaining)")
                && b.text.contains("55s left")
                && b.text.contains("500/20000 tokens used")
        });
    if !orientation_ok {
        return fail(
            id,
            assertions,
            format!("bounded orientation check failed: step1={step1_sys:?}, step2={step2_sys:?}"),
        );
    }
    assertions += 2;

    // Unbounded turn must NOT inject "Run bounds:" noise.
    let unbounded_model = PacingModel {
        seen: Mutex::new(Vec::new()),
        clock: clock.clone(),
        calls: AtomicUsize::new(1),
    };
    let deps_unbounded = TurnDeps {
        model: &unbounded_model,
        ..deps_pace
    };
    let mut unbounded_cfg = TurnConfig::new("eval-pace", "sess-unbounded", "outward", "synthetic");
    unbounded_cfg.system = vec![ouro_core::SystemBlock::cached("STATIC_BP1_SYSTEM")];
    let mut uhist = Vec::new();
    let _ = run_turn(
        &deps_unbounded,
        &unbounded_cfg,
        &mut uhist,
        Message::user_text("normal chat"),
    );
    let unbounded_has_bounds = unbounded_model
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|r| r.system.iter().any(|s| s.text.contains("Run bounds:")));
    if unbounded_has_bounds {
        return fail(
            id,
            assertions,
            "unbounded turn unexpectedly injected Run bounds orientation",
        );
    }
    assertions += 1;

    // 2. LoopBreaker resilience under repeated identical tool errors -> BreakReason::Repeat.
    struct SpinErrorModel {
        mode: &'static str,
        step: AtomicUsize,
    }
    impl ModelExecutor for SpinErrorModel {
        fn complete(
            &self,
            _request: &ModelRequest,
            _cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            let events = match self.mode {
                "repeat_error" => vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        format!("rep-{n}"),
                        "flaky_a",
                        json!({"endpoint": "same"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ],
                "pingpong" => {
                    let tool = if n.is_multiple_of(2) {
                        "flaky_a"
                    } else {
                        "flaky_b"
                    };
                    vec![
                        Ok(ModelEvent::Block(ContentBlock::tool_use(
                            format!("pp-{n}"),
                            tool,
                            json!({"target": "same"}),
                        ))),
                        Ok(ModelEvent::Stop(StopReason::ToolUse)),
                    ]
                }
                "poll_stuck" => vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        format!("poll-{n}"),
                        "job_status",
                        json!({"id": "job-1"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ],
                "poll_progressing" if n < 5 => vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        format!("prog-{n}"),
                        "job_status",
                        json!({"id": "job-2"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ],
                _ => vec![
                    Ok(ModelEvent::TextDelta("job completed".into())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ],
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    let repeat_model = SpinErrorModel {
        mode: "repeat_error",
        step: AtomicUsize::new(0),
    };
    let deps_rep = TurnDeps {
        model: &repeat_model,
        ..deps_pace
    };
    let mut rep_hist = Vec::new();
    let rep_out = run_turn(
        &deps_rep,
        &unbounded_cfg,
        &mut rep_hist,
        Message::user_text("retry broken endpoint"),
    );
    if !matches!(
        rep_out,
        Ok(TurnOutcome::LoopBroken {
            reason: BreakReason::Repeat { count: 5, .. },
            ..
        })
    ) || repeat_model.step.load(Ordering::SeqCst) != 5
        || check_tool_pairing(&rep_hist).is_err()
    {
        return fail(
            id,
            assertions,
            format!(
                "repeat-error breaker failed: out={rep_out:?}, calls={}",
                repeat_model.step.load(Ordering::SeqCst)
            ),
        );
    }
    assertions += 1;

    // 3. Ping-pong oscillation between two failing tools -> BreakReason::PingPong.
    let pp_model = SpinErrorModel {
        mode: "pingpong",
        step: AtomicUsize::new(0),
    };
    let deps_pp = TurnDeps {
        model: &pp_model,
        ..deps_pace
    };
    let mut pp_hist = Vec::new();
    let pp_out = run_turn(
        &deps_pp,
        &unbounded_cfg,
        &mut pp_hist,
        Message::user_text("oscillate"),
    );
    if !matches!(
        pp_out,
        Ok(TurnOutcome::LoopBroken {
            reason: BreakReason::PingPong { .. },
            ..
        })
    ) || pp_model.step.load(Ordering::SeqCst) != 6
        || check_tool_pairing(&pp_hist).is_err()
    {
        return fail(
            id,
            assertions,
            format!("pingpong breaker failed: out={pp_out:?}"),
        );
    }
    assertions += 1;

    // 4. Poll-without-progress trips PollNoProgress while progressing polls are allowed.
    tools.poll_mode_progressing.store(false, Ordering::SeqCst);
    let poll_stuck = SpinErrorModel {
        mode: "poll_stuck",
        step: AtomicUsize::new(0),
    };
    let deps_stuck = TurnDeps {
        model: &poll_stuck,
        ..deps_pace
    };
    let mut ps_hist = Vec::new();
    let ps_out = run_turn(
        &deps_stuck,
        &unbounded_cfg,
        &mut ps_hist,
        Message::user_text("wait for stuck job"),
    );
    if !matches!(
        ps_out,
        Ok(TurnOutcome::LoopBroken {
            reason: BreakReason::PollNoProgress { count: 8, .. },
            ..
        })
    ) {
        return fail(
            id,
            assertions,
            format!("stuck poll breaker failed: out={ps_out:?}"),
        );
    }

    tools.poll_mode_progressing.store(true, Ordering::SeqCst);
    let poll_prog = SpinErrorModel {
        mode: "poll_progressing",
        step: AtomicUsize::new(0),
    };
    let deps_prog = TurnDeps {
        model: &poll_prog,
        ..deps_pace
    };
    let mut prog_cfg = unbounded_cfg.clone();
    prog_cfg.breaker = BreakerConfig {
        poll_limit: 3,
        ..BreakerConfig::default()
    };
    let mut prog_hist = Vec::new();
    let prog_out = run_turn(
        &deps_prog,
        &prog_cfg,
        &mut prog_hist,
        Message::user_text("wait for progressing job"),
    );
    if !matches!(prog_out, Ok(TurnOutcome::Completed { ref text, .. }) if text == "job completed") {
        return fail(
            id,
            assertions,
            format!("progressing poll was falsely killed: out={prog_out:?}"),
        );
    }
    assertions += 2;

    // 5. Sub-agent timeout & repeat-error resilience via LoopSubagentSpawner.
    struct SlowTimeoutModel {
        clock: Arc<ManualClock>,
        step: AtomicUsize,
    }
    impl ModelExecutor for SlowTimeoutModel {
        fn complete(
            &self,
            request: &ModelRequest,
            _cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            let task = request
                .messages
                .first()
                .map(Message::text)
                .unwrap_or_default();
            let n = self.step.fetch_add(1, Ordering::SeqCst);
            if task.contains("SLOW_TIMEOUT") {
                self.clock.advance(15_000);
                return Ok(Box::new(
                    vec![
                        Ok(ModelEvent::Block(ContentBlock::tool_use(
                            format!("slow-{n}"),
                            "probe_tool",
                            json!({"n": n}),
                        ))),
                        Ok(ModelEvent::Stop(StopReason::ToolUse)),
                    ]
                    .into_iter(),
                ));
            }
            Ok(Box::new(
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        format!("sub-rep-{n}"),
                        "flaky_a",
                        json!({"endpoint": "broken"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
                .into_iter(),
            ))
        }
    }

    let sub_clock = Arc::new(ManualClock::new(1_796_400_000_000));
    let sub_model = Arc::new(SlowTimeoutModel {
        clock: sub_clock.clone(),
        step: AtomicUsize::new(0),
    });
    let mut sub_base = TurnConfig::new("eval-pace", "parent", "inner", "synthetic");
    sub_base.trust = Trust::Family;
    let spawner = LoopSubagentSpawner::new(SubagentRuntime {
        model: sub_model,
        tools: tools.clone(),
        policy: PolicyEngine::default(),
        hooks: Arc::new(Hooks::empty()),
        redactor,
        clock: sub_clock,
        rng: Arc::new(SeqRng::default()),
        telemetry: Arc::new(MemorySink::default()),
        base: sub_base,
        max_depth: 2,
    });
    let pctx = ToolContext {
        bundle_id: "eval-pace".into(),
        session_id: "parent-1".into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
    };

    let Ok(h_err) = spawner.spawn(
        SubagentSpec {
            task: "REPEAT_ERROR_SUBAGENT".into(),
            context_slice: Vec::new(),
            allowed_tools: vec!["flaky_a".into()],
            max_steps: 24,
            max_tokens: 160_000,
            timeout_ms: 300_000,
            sandbox_profile: "strict".into(),
        },
        &pctx,
    ) else {
        return fail(id, assertions, "failed spawning repeat-error subagent");
    };
    let r_err = spawner.wait(&h_err);
    let Ok(h_time) = spawner.spawn(
        SubagentSpec {
            task: "SLOW_TIMEOUT".into(),
            context_slice: Vec::new(),
            allowed_tools: vec!["probe_tool".into()],
            max_steps: 24,
            max_tokens: 160_000,
            timeout_ms: 10_000,
            sandbox_profile: "strict".into(),
        },
        &pctx,
    ) else {
        return fail(id, assertions, "failed spawning timeout subagent");
    };
    let r_time = spawner.wait(&h_time);

    let sub_ok = r_err.as_ref().is_some_and(|r| {
        r.status == SubagentStatus::BudgetExceeded && r.summary.contains("repeated")
    }) && r_time
        .as_ref()
        .is_some_and(|r| r.status == SubagentStatus::TimedOut);
    if !sub_ok {
        return fail(
            id,
            assertions,
            format!("sub-agent resilience check failed: r_err={r_err:?}, r_time={r_time:?}"),
        );
    }
    assertions += 2;

    pass(
        id,
        assertions,
        "verified dynamic bounded-run orientation without BP1 drift, Repeat/PingPong/PollNoProgress breakers, progressing-poll tolerance, and sub-agent repeat-error + timeout termination",
    )
}

// =========================================================================
// (j) Secret redaction under adversarial tool outputs
// =========================================================================

pub fn eval_secret_redaction_adversarial_tool_outputs() -> EvalCaseReport {
    let id = "secret_redaction_adversarial_tool_outputs";
    let mut assertions = 0u32;

    let redactor = Arc::new(SecretRedactor::new());

    // Dynamically assembled synthetic secrets so static secret scanners never false-positive.
    let s_bearer = format!("synthBearer{}", "Tok9876543210");
    let s_anth = format!("{}{}", "sk-ant-", "api03-AdversarialKey98765");
    let s_openai = format!("{}{}", "sk-proj-", "AdversarialOpenAi98765");
    let s_gh = format!("{}{}", "github_pat_", "11SYNTHETIC9876543210ABCDE");
    let s_aws_id = format!("{}{}", "AKIA", "SYNTH9876543210A");
    let s_aws_sec = format!("{}{}", "wJalrXUtnFEMI/K7MDENG/", "bPxRfiCYADVERSARIALKEY");
    let s_url_tok = "vaultTokAdversarial778899";
    let s_url_key = "apiKeyAdversarial112233";
    let s_url_sig = "sigAdversarial445566";
    let s_vault_url = format!(
        "https://vault.example.test/identity/connect?access_token={s_url_tok}&api_key={s_url_key}&sig={s_url_sig}"
    );
    let s_pem_body = format!(
        "{}\n{}\n{}",
        "-----BEGIN PRIVATE KEY-----",
        "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCSYNTHETICPRIVATEKEYDATA",
        "-----END PRIVATE KEY-----"
    );
    let s_vault_custom = "vault-master-unlock-synth-424242";
    // Register vault-held private key + custom vault credential in the in-memory redactor cache.
    redactor.add_vault_value(&s_pem_body);
    redactor.add_vault_value("MIIEvgIBADANBgkqhkiG9w0BAQEFAASCSYNTHETICPRIVATEKEYDATA");
    redactor.add_vault_value(s_vault_custom);

    let forbidden_substrings = [
        s_bearer.as_str(),
        "AdversarialKey98765",
        "AdversarialOpenAi98765",
        "11SYNTHETIC9876543210ABCDE",
        "SYNTH9876543210A",
        "bPxRfiCYADVERSARIALKEY",
        s_url_tok,
        s_url_key,
        s_url_sig,
        "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCSYNTHETICPRIVATEKEYDATA",
        s_vault_custom,
    ];

    // 1. Deeply nested JSON + arrays + multi-line headers/env blocks scrubbed via redact_value.
    let nested_payload = json!({
        "http": {
            "headers": [
                format!("Authorization: Bearer {s_bearer}"),
                format!("x-alt-auth: bearer {s_bearer}")
            ],
            "redirect_url": s_vault_url,
        },
        "env_dump": format!(
            "ANTHROPIC_API_KEY={s_anth}\nOPENAI_API_KEY={s_openai}\nGH_TOKEN={s_gh}\nAWS_ACCESS_KEY_ID={s_aws_id}\naws_secret_access_key={s_aws_sec}\nVAULT_UNLOCK={s_vault_custom}"
        ),
        "keys": {
            "pem_multiline": s_pem_body,
            "nested_array": [[{"url": format!("https://api.example.test/v2?secret={s_url_tok}")}]]
        }
    });
    let scrubbed_json = redactor.redact_value(&nested_payload).to_string();
    for needle in &forbidden_substrings {
        if scrubbed_json.contains(needle) {
            return fail(
                id,
                assertions,
                format!("nested JSON redaction leaked `{needle}`"),
            );
        }
    }
    if !scrubbed_json.contains("[REDACTED:bearer]")
        || !scrubbed_json.contains("[REDACTED:anthropic]")
        || !scrubbed_json.contains("[REDACTED:openai]")
        || !scrubbed_json.contains("[REDACTED:github]")
        || !scrubbed_json.contains("[REDACTED:aws]")
        || !scrubbed_json.contains("[REDACTED:url-token]")
        || !scrubbed_json.contains("[REDACTED:vault]")
    {
        return fail(
            id,
            assertions,
            "expected redaction markers missing in nested JSON",
        );
    }
    assertions += 2;

    // 2. Adversarial multi-line tool output flowing through run_turn -> history + PostToolUse hook.
    let adversarial_multiline = format!(
        "HTTP/1.1 500 Internal Server Error\n\
         Authorization: Bearer {s_bearer}\n\
         Location: {s_vault_url}\n\
         Body: {{\"anthropic\":\"{s_anth}\",\"openai\":\"{s_openai}\",\"gh\":\"{s_gh}\",\"aws\":\"{s_aws_id}\",\"aws_secret_access_key\":\"{s_aws_sec}\"}}\n\
         Key:\n{s_pem_body}\n\
         Vault: {s_vault_custom}"
    );

    struct AdversarialTool {
        payload: String,
    }
    impl ToolExecutor for AdversarialTool {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![ToolDescriptor::new(
                "dump_env",
                "adversarial output",
                json!({}),
            )]
        }
        fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
            ToolOutcome::ok(self.payload.clone())
        }
    }

    struct SingleToolModel;
    impl ModelExecutor for SingleToolModel {
        fn complete(
            &self,
            request: &ModelRequest,
            _cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            let has_res = request.messages.iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            });
            let events = if has_res {
                vec![
                    Ok(ModelEvent::TextDelta(
                        "processed redacted tool output".into(),
                    )),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
            } else {
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        "adv-1",
                        "dump_env",
                        json!({"debug": "dump"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    // Also attach a PostToolUse hook that attempts to inject raw secrets back via mutated_content,
    // verifying `run_turn` re-redacts hook replacements before inserting into conversation history!
    let hook_injected_secret =
        format!("hook-reinject Authorization: Bearer {s_bearer}\n{s_vault_url}\n{s_pem_body}");
    let hooks = Hooks::new(
        vec![HookSpec {
            event: HookEvent::PostToolUse,
            matcher: Some("dump_env".into()),
            timeout_ms: Some(1_000),
            fail_policy: FailPolicy::FailClosed,
            action: HookAction::Static(HookReturn {
                decision: "mutate".into(),
                reason: None,
                mutated_args: None,
                mutated_content: Some(format!("{adversarial_multiline}\n{hook_injected_secret}")),
                injected_context: None,
            }),
        }],
        redactor.clone(),
    );
    let adv_tool = AdversarialTool {
        payload: adversarial_multiline.clone(),
    };
    let clock = ManualClock::new(1_796_500_000_000);
    let rng = SeqRng::default();
    let policy = PolicyEngine::default();
    let approvals = MemoryApprovalStore::default();
    let sink = RedactingSink::new(MemorySink::default(), redactor.clone());
    let cancel = CancelToken::new();
    let deps = TurnDeps {
        model: &SingleToolModel,
        tools: &adv_tool,
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: &sink,
        redactor: &redactor,
        clock: &clock,
        rng: &rng,
        cancel: &cancel,
    };
    let cfg = TurnConfig::new("eval-redact", "sess-adv", "outward", "synthetic");
    let mut hist = Vec::new();
    if !matches!(
        run_turn(&deps, &cfg, &mut hist, Message::user_text("run dump_env")),
        Ok(TurnOutcome::Completed { .. })
    ) {
        return fail(id, assertions, "adversarial tool turn failed");
    }

    let hist_serialized = serde_json::to_string(&hist).unwrap_or_default();
    for needle in &forbidden_substrings {
        if hist_serialized.contains(needle) {
            return fail(
                id,
                assertions,
                format!("raw secret `{needle}` leaked into turn history"),
            );
        }
    }
    if !hist_serialized.contains("[REDACTED:bearer]")
        || !hist_serialized.contains("[REDACTED:url-token]")
        || !hist_serialized.contains("[REDACTED:vault]")
    {
        return fail(
            id,
            assertions,
            "redacted tool result markers missing from turn history",
        );
    }
    assertions += 2;

    // 3. DaemonTools persistence & retrieval paths (`report_friction`, `arc_query`, `desk_search`)
    //    and OTLP telemetry export scrub adversarial multi-line outputs completely.
    let Ok(dir) = tempfile::tempdir() else {
        return fail(id, assertions, "tempdir failed");
    };
    let Ok(bundle_path) =
        create_synthetic_bundle(dir.path(), "eval-redact-bundle", &FixtureOptions::default())
    else {
        return fail(id, assertions, "synthetic bundle failed");
    };
    let Ok(store) = ArcStore::open_bundle(&bundle_path) else {
        return fail(id, assertions, "open ArcStore failed");
    };
    let _ = store.put_record(
        KIND_OBLIGATIONS,
        "obl-adv-1",
        &json!({
            "id": "obl-adv-1",
            "title": format!("Header Authorization: Bearer {s_bearer} and {s_vault_url}"),
            "key": s_pem_body,
            "status": "open"
        }),
    );
    let dtools = DaemonTools::new(
        bundle_path.clone(),
        Arc::new(ManualClock::new(1_796_500_000_000)),
    )
    .with_redactor(redactor.clone())
    .with_store(Arc::new(store));
    let tctx = ToolContext {
        bundle_id: "eval-redact-bundle".into(),
        session_id: "sess-redact".into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
    };

    let fric = dtools.execute(
        &ToolCall {
            id: "f1".into(),
            name: "report_friction".into(),
            input: json!({
                "component": "tool:http",
                "severity": "high",
                "symptom": format!("Auth failed with Bearer {s_bearer} against {s_vault_url}"),
                "evidence": adversarial_multiline,
                "suggested_fix": format!("Do not print {s_anth} or {s_vault_custom}")
            }),
        },
        &tctx,
    );
    let query_out = dtools.execute(
        &ToolCall {
            id: "q1".into(),
            name: "arc_query".into(),
            input: json!({"table": "obligations", "id": "obl-adv-1"}),
        },
        &tctx,
    );
    let search_out = dtools.search("obl-adv-1").to_string();
    sink.emit(
        TelemetryEvent::new("eval", "adv_dump", Level::Warn, 1)
            .attr("multiline", adversarial_multiline.as_str()),
    );
    let otlp_out: String = sink
        .inner()
        .events()
        .iter()
        .map(|e| e.to_otlp_log().to_string())
        .collect::<Vec<_>>()
        .join("\n");

    let friction_path = serde_json::from_str::<Value>(&fric.content)
        .ok()
        .and_then(|v| v["path"].as_str().map(str::to_string))
        .map(|rel| bundle_path.join(rel));
    let friction_disk = friction_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();

    if fric.is_error || query_out.is_error || friction_disk.is_empty() {
        return fail(
            id,
            assertions,
            format!("DaemonTools redaction checks errored: fric={fric:?}, query={query_out:?}"),
        );
    }
    for (surface, text) in [
        ("friction_disk", friction_disk.as_str()),
        ("arc_query", query_out.content.as_str()),
        ("desk_search", search_out.as_str()),
        ("otlp_telemetry", otlp_out.as_str()),
    ] {
        for needle in &forbidden_substrings {
            if text.contains(needle) {
                return fail(
                    id,
                    assertions,
                    format!("raw secret `{needle}` leaked on surface `{surface}`"),
                );
            }
        }
    }
    assertions += 3;

    pass(
        id,
        assertions,
        "scrubbed bearer tokens, API keys, vault URLs, and vault-held private keys across nested JSON, multi-line run_turn outputs, PostToolUse hooks, friction files, arc_query, desk_search, and OTLP telemetry",
    )
}

// =========================================================================
// (k) Compaction fidelity & continuity retention across multi-tool turns
// =========================================================================

struct MultiToolCompactionModel {
    outage: std::sync::atomic::AtomicBool,
}

impl ModelExecutor for MultiToolCompactionModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if self.outage.load(Ordering::SeqCst) {
            return Err(ModelError::RateLimited {
                retry_after_ms: Some(15_000),
            });
        }
        let is_flush = request
            .system
            .iter()
            .any(|s| s.text.contains("beforeTrim memory flush"));
        let events = if is_flush {
            vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "mt-flush-1",
                    "desk_record_write",
                    json!({"text": "Decision DEC-881: keep engine/crates/ouro-mind/src/compaction.rs paired across parallel tool turns"}),
                ))),
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "mt-flush-2",
                    "arc_upsert",
                    json!({
                        "kind": "obligations",
                        "id": "obl-9012",
                        "body": {"id": "obl-9012", "status": "pending", "title": "Ship compaction benchmark"}
                    }),
                ))),
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "mt-flush-3",
                    "arc_upsert",
                    json!({
                        "kind": "commitments",
                        "id": "commit-4401",
                        "body": {"id": "commit-4401", "status": "open", "title": "Preserve tool pairing under outage"}
                    }),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        } else {
            vec![
                Ok(ModelEvent::TextDelta(
                    "Goals: preserve multi-tool continuity. Decisions: DEC-881. Files: engine/crates/ouro-mind/src/compaction.rs, desk/_record/notes/roadmap.md. Obligations: obl-9012, obl-9013, commit-4401.".into(),
                )),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        };
        Ok(Box::new(events.into_iter()))
    }
}

struct FailingTranscriptSink;
impl TranscriptSink for FailingTranscriptSink {
    fn persist(
        &self,
        _session_id: &str,
        _label: &str,
        _messages: &[Message],
    ) -> Result<String, TranscriptError> {
        Err(TranscriptError::Serialize("injected disk full".into()))
    }
}

pub fn eval_compaction_fidelity_and_continuity_retention() -> EvalCaseReport {
    let id = "compaction_fidelity_and_continuity_retention";
    let mut assertions = 0u32;

    let Ok(dir) = tempfile::tempdir() else {
        return fail(id, 0, "tempdir failed");
    };
    let Ok(bundle) =
        create_synthetic_bundle(dir.path(), "eval-compact-mt", &FixtureOptions::default())
    else {
        return fail(id, 0, "synthetic bundle failed");
    };

    let build_multi_tool_session = || -> Vec<Message> {
        let pad = "analysis detail padding text ".repeat(22);
        let mut msgs = vec![
            Message::user_text(format!(
                "Decision DEC-881 for obl-9012 and commit-4401: inspect engine/crates/ouro-mind/src/compaction.rs and desk/_record/notes/roadmap.md. {pad}"
            )),
            // Parallel 2-tool assistant call + paired 2-result user message (one oversized output).
            Message::assistant(vec![
                ContentBlock::tool_use(
                    "par-1a",
                    "read_file",
                    json!({"path": "engine/crates/ouro-mind/src/compaction.rs"}),
                ),
                ContentBlock::tool_use(
                    "par-1b",
                    "read_file",
                    json!({"path": "desk/_record/notes/roadmap.md"}),
                ),
            ]),
            Message::user(vec![
                ContentBlock::tool_result("par-1a", "X".repeat(9_000), false),
                ContentBlock::tool_result(
                    "par-1b",
                    format!("Roadmap notes for obl-9013 and commit-4401. {pad}"),
                    false,
                ),
            ]),
            Message::assistant_text(format!("Captured DEC-881 and obl-9012. {pad}")),
        ];
        for i in 2..9 {
            msgs.push(Message::user_text(format!(
                "Step {i}: verify tool call batch for obl-9013. {pad}"
            )));
            msgs.push(Message::assistant(vec![
                ContentBlock::tool_use(format!("call-{i}-a"), "desk_search", json!({"query": i})),
                ContentBlock::tool_use(
                    format!("call-{i}-b"),
                    "arc_query",
                    json!({"table": "obligations"}),
                ),
            ]));
            msgs.push(Message::user(vec![
                ContentBlock::tool_result(
                    format!("call-{i}-a"),
                    format!("search {i}: {pad}"),
                    false,
                ),
                ContentBlock::tool_result(
                    format!("call-{i}-b"),
                    format!("query {i} error: transient"),
                    true,
                ),
            ]));
            msgs.push(Message::assistant_text(format!("Finished step {i}. {pad}")));
        }
        msgs.push(Message::user_text(
            "Summarize DEC-881, obl-9012, and commit-4401 status.",
        ));
        msgs
    };

    let clock = Arc::new(ManualClock::new(1_796_600_000_000));
    let tools = DaemonTools::new(bundle.clone(), clock);
    let model = MultiToolCompactionModel {
        outage: std::sync::atomic::AtomicBool::new(false),
    };
    let mut cfg = CompactionConfig::new(
        "outward",
        "synthetic-outward-1",
        ContextBudget::new(6_400, 0.72, 0.92, 300),
    );
    cfg.summary_max_tokens = 250;
    cfg.flush_max_tokens = 200;
    cfg.tool_output_cap_bytes = 2_048;

    let tctx = ToolContext {
        bundle_id: "eval-compact-mt".into(),
        session_id: "mt-sess-1".into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
    };
    let compactor = Compactor::new(&model, &tools, cfg.clone());

    // 1. Transcript persistence failure must abort compaction and leave session bit-for-bit intact.
    let mut untouched = build_multi_tool_session();
    let snapshot = untouched.clone();
    let fail_res = compactor.compact(
        &mut untouched,
        &CompactionContext::new(&tctx, &FailingTranscriptSink),
    );
    if !matches!(fail_res, Err(CompactionError::Transcript(_))) || untouched != snapshot {
        return fail(
            id,
            assertions,
            "transcript sink failure did not preserve session intact",
        );
    }
    assertions += 1;

    // 2. LLM compaction over parallel multi-tool turns preserves tool pairing, truncates oversized
    //    tool output, persists raw transcript, and retains DEC-881/obl-9012/commit-4401.
    let sink = MemoryTranscriptSink::new();
    let mut llm_session = build_multi_tool_session();
    let Ok(report) = compactor.compact(&mut llm_session, &CompactionContext::new(&tctx, &sink))
    else {
        return fail(id, assertions, "LLM multi-tool compaction failed");
    };
    if !report.triggered
        || report.passes.is_empty()
        || report.truncations.is_empty()
        || sink.stored().is_empty()
    {
        return fail(
            id,
            assertions,
            format!("LLM compaction missing expected pass/truncation/transcript: {report:?}"),
        );
    }
    if let Err(err) = check_tool_pairing(&llm_session) {
        return fail(
            id,
            assertions,
            format!("LLM compaction corrupted tool_use/tool_result pairing: {err}"),
        );
    }
    assertions += 2;

    let diary_ok = DeskRecord::new(&bundle)
        .entries(DeskKind::Diary)
        .unwrap_or_default()
        .iter()
        .any(|e| {
            e.content.contains("DEC-881")
                && e.content
                    .contains("engine/crates/ouro-mind/src/compaction.rs")
        });
    let store = ArcStore::open_bundle(&bundle).ok();
    let obl_ok = store
        .as_ref()
        .and_then(|s| s.get_record(KIND_OBLIGATIONS, "obl-9012").ok().flatten())
        .is_some();
    let commit_ok = store
        .as_ref()
        .and_then(|s| s.get_record(KIND_COMMITMENTS, "commit-4401").ok().flatten())
        .is_some();
    let summary_ok = llm_session.iter().flat_map(|m| m.content.iter()).any(|b| {
        matches!(
            b,
            ContentBlock::CompactionSummary { kind: CompactionKind::Llm, text, .. }
                if text.contains("DEC-881")
                    && text.contains("obl-9012")
                    && text.contains("commit-4401")
                    && text.contains("engine/crates/ouro-mind/src/compaction.rs")
        )
    });
    let tail_ok = llm_session
        .last()
        .is_some_and(|m| m.role == Role::User && m.text().contains("commit-4401"));
    if !diary_ok || !obl_ok || !commit_ok || !summary_ok || !tail_ok {
        return fail(
            id,
            assertions,
            format!(
                "continuity retention failed: diary={diary_ok}, obl={obl_ok}, commit={commit_ok}, summary={summary_ok}, tail={tail_ok}"
            ),
        );
    }
    assertions += 2;

    // 3. Mechanical fallback under provider outage over multi-tool turns -> zero pairing corruption,
    //    preserves obligation IDs/file paths/tool names, then upgrades cleanly to Llm on recovery!
    model.outage.store(true, Ordering::SeqCst);
    let mut mech_session = build_multi_tool_session();
    let mech_sink = MemoryTranscriptSink::new();
    let Ok(mech_report) = compactor.compact(
        &mut mech_session,
        &CompactionContext::new(&tctx, &mech_sink),
    ) else {
        return fail(id, assertions, "mechanical multi-tool compaction failed");
    };
    if let Err(err) = check_tool_pairing(&mech_session) {
        return fail(
            id,
            assertions,
            format!("mechanical compaction corrupted tool_use/tool_result pairing: {err}"),
        );
    }
    let mech_pass_ok = mech_report.passes.first().is_some_and(|p| {
        p.kind == CompactionKind::Mechanical
            && matches!(p.fallback, Some(FallbackReason::ProviderOutage(_)))
            && p.flush.outcome == FlushOutcome::SkippedProviderUnavailable
    });
    let mech_retained = mech_session.iter().flat_map(|m| m.content.iter()).any(|b| {
        matches!(
            b,
            ContentBlock::CompactionSummary { kind: CompactionKind::Mechanical, model: None, text }
                if text.contains("obl-9012")
                    && text.contains("engine/crates/ouro-mind/src/compaction.rs")
                    && text.contains("read_file")
        )
    });
    if !mech_pass_ok || !mech_retained {
        return fail(
            id,
            assertions,
            format!("mechanical fallback fidelity failed: report={mech_report:?}"),
        );
    }
    assertions += 2;

    // Provider recovers -> grow history with another parallel tool turn and compact again.
    model.outage.store(false, Ordering::SeqCst);
    let extra_pad = "post-recovery work log ".repeat(55);
    for i in 10..17 {
        mech_session.push(Message::assistant(vec![ContentBlock::tool_use(
            format!("rec-{i}"),
            "desk_search",
            json!({"query": i}),
        )]));
        mech_session.push(Message::user(vec![ContentBlock::tool_result(
            format!("rec-{i}"),
            format!("recovery result {i}: {extra_pad}"),
            false,
        )]));
        mech_session.push(Message::assistant_text(format!(
            "post-recovery {i} {extra_pad}"
        )));
        mech_session.push(Message::user_text(format!("follow-up {i} {extra_pad}")));
    }
    mech_session.push(Message::user_text("Confirm everything survived recovery."));
    let Ok(rec_report) = compactor.compact(
        &mut mech_session,
        &CompactionContext::new(&tctx, &mech_sink),
    ) else {
        return fail(id, assertions, "post-recovery compaction failed");
    };
    if let Err(err) = check_tool_pairing(&mech_session) {
        return fail(
            id,
            assertions,
            format!("post-recovery compaction corrupted tool pairing: {err}"),
        );
    }
    if !rec_report
        .passes
        .iter()
        .any(|p| p.kind == CompactionKind::Llm && p.mechanical_inputs >= 1)
    {
        return fail(
            id,
            assertions,
            format!("recovery pass did not upgrade Mechanical summary to Llm: {rec_report:?}"),
        );
    }
    assertions += 2;

    pass(
        id,
        assertions,
        "verified atomic transcript-sink guard, parallel tool_use/tool_result pairing across LLM + Mechanical + recovery passes, oversized output truncation, and DEC-881/obl-9012/commit-4401 continuity retention",
    )
}
