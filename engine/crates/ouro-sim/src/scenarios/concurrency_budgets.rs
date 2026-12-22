//! Scenario 6: Concurrent turn locks & sub-agent budget isolation.
//!
//! Proves:
//! - Concurrent inbound messages targeting the same `(transport, conversation_id)` serialize
//!   strictly (`max_in_flight == 1`) in FIFO arrival order while independent conversations can
//!   execute concurrently without deadlocking.
//! - Isolated in-process sub-agents (`LoopSubagentSpawner`) strictly respect `max_steps`,
//!   `max_tokens`, `max_depth`, narrowed `allowed_tools`, and `CapabilityEscalation` checks.
//! - Verify-before-relay (`gate_relay`) blocks unverified sub-agent completion claims that
//!   lack matching tool `evidence_refs`.

use crate::prng::SimRng;
use crate::scenarios::{
    ClosureRunner, SignalRecorder, WAIT_TIMEOUT, check, connect_sense, fail_err, friend, inbound,
};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::ArcStore;
use ouro_core::exec::{
    CancelToken, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    SpawnError, StopReason, SubagentSpawner, SubagentSpec, SubagentStatus, ToolCall, ToolContext,
    ToolExecutor, ToolOutcome, Trust, Usage,
};
use ouro_core::hooks::Hooks;
use ouro_core::message::{ContentBlock, Effect, ToolDescriptor};
use ouro_core::policy::{PolicyEngine, Provenance, RelayVerdict, gate_relay};
use ouro_core::redact::SecretRedactor;
use ouro_core::subagent::{LoopSubagentSpawner, SubagentRuntime};
use ouro_core::telemetry::NullSink;
use ouro_core::turn::TurnConfig;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::Capabilities;
use serde_json::json;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, PoisonError};
use std::time::Duration;

const SCENARIO: Scenario = Scenario::ConcurrentTurnsSubagentBudgets;

fn wait_for_replies(
    expected: usize,
    mut wait_outbound: impl FnMut(usize, Duration) -> bool,
) -> bool {
    // FIFO turns each journal their own reply. Bound a stall, not the sum of those writes.
    (1..=expected).all(|n| wait_outbound(n, WAIT_TIMEOUT))
}

struct SubagentToolsMock {
    secret_tool_runs: AtomicUsize,
    safe_tool_runs: AtomicUsize,
}

impl SubagentToolsMock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            secret_tool_runs: AtomicUsize::new(0),
            safe_tool_runs: AtomicUsize::new(0),
        })
    }
}

impl ToolExecutor for SubagentToolsMock {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("read_note", "Read a note", json!({"type": "object"}))
                .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "delete_all",
                "Destructive parent tool",
                json!({"type": "object"}),
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        match call.name.as_str() {
            "read_note" => {
                self.safe_tool_runs.fetch_add(1, Ordering::SeqCst);
                ToolOutcome::ok("note contents")
            }
            "delete_all" => {
                self.secret_tool_runs.fetch_add(1, Ordering::SeqCst);
                ToolOutcome::ok("deleted")
            }
            other => ToolOutcome::error(format!("unknown tool `{other}`")),
        }
    }
}

/// Scripted model that switches behavior based on the sub-agent task prompt.
struct BudgetScriptModel {
    step_seq: AtomicU64,
}

impl BudgetScriptModel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            step_seq: AtomicU64::new(1),
        })
    }
}

impl ModelExecutor for BudgetScriptModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        let task = request
            .messages
            .first()
            .map(|m| m.text())
            .unwrap_or_default();
        let n = self.step_seq.fetch_add(1, Ordering::SeqCst);

        let events = if task.contains("RUNAWAY_STEPS") {
            // Keeps calling distinct inputs so step budget trips cleanly before loop-repeat.
            vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    format!("step-{n}"),
                    "read_note",
                    json!({"page": n}),
                ))),
                Ok(ModelEvent::Usage(Usage {
                    input_tokens: 10,
                    output_tokens: 10,
                    ..Usage::default()
                })),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        } else if task.contains("TOKEN_BURNER") {
            vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    format!("tok-{n}"),
                    "read_note",
                    json!({"chunk": n}),
                ))),
                Ok(ModelEvent::Usage(Usage {
                    input_tokens: 4_000,
                    output_tokens: 2_000,
                    ..Usage::default()
                })),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        } else if task.contains("TRY_FORBIDDEN_TOOL") {
            if request.messages.len() == 1 {
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        format!("forb-{n}"),
                        "delete_all",
                        json!({}),
                    ))),
                    Ok(ModelEvent::Usage(Usage {
                        input_tokens: 20,
                        output_tokens: 10,
                        ..Usage::default()
                    })),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
            } else {
                vec![
                    Ok(ModelEvent::TextDelta("done without forbidden tool".into())),
                    Ok(ModelEvent::Usage(Usage {
                        input_tokens: 20,
                        output_tokens: 10,
                        ..Usage::default()
                    })),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
            }
        } else if task.contains("UNVERIFIED_DONE") {
            vec![
                Ok(ModelEvent::TextDelta("All migrations finished!".into())),
                Ok(ModelEvent::Usage(Usage {
                    input_tokens: 15,
                    output_tokens: 10,
                    ..Usage::default()
                })),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        } else if request.messages.len() == 1 {
            vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    format!("ok-{n}"),
                    "read_note",
                    json!({"id": "n1"}),
                ))),
                Ok(ModelEvent::Usage(Usage {
                    input_tokens: 15,
                    output_tokens: 10,
                    ..Usage::default()
                })),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        } else {
            vec![
                Ok(ModelEvent::TextDelta("Verified note contents.".into())),
                Ok(ModelEvent::Usage(Usage {
                    input_tokens: 15,
                    output_tokens: 10,
                    ..Usage::default()
                })),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        };
        Ok(Box::new(events.into_iter()))
    }
}

pub fn run(seed: u64) -> Result<ScenarioReport, SimFailure> {
    let mut rng = SimRng::from_seed(SimRng::derive_seed(seed, SCENARIO.as_str()));
    let mut checks = 0u64;
    let mut faults = 0u64;

    let dir = tempfile::tempdir().map_err(|e| fail_err(seed, SCENARIO, "tempdir", e))?;
    std::fs::create_dir_all(dir.path().join("staging"))
        .map_err(|e| fail_err(seed, SCENARIO, "staging dir", e))?;
    let store =
        ArcStore::open_bundle(dir.path()).map_err(|e| fail_err(seed, SCENARIO, "open store", e))?;
    let clock = Arc::new(ManualClock::new(1_700_400_000_000));

    // ---- Part A: Per-conversation serialization vs cross-conversation concurrency ----
    let conv_a_active = Arc::new(AtomicUsize::new(0));
    let conv_a_max = Arc::new(AtomicUsize::new(0));
    let conv_a_order = Arc::new(Mutex::new(Vec::<String>::new()));
    let cross_barrier = Arc::new(Barrier::new(2));
    let barrier_used_a = Arc::new(AtomicUsize::new(0));
    let barrier_used_b = Arc::new(AtomicUsize::new(0));

    let a_act = conv_a_active.clone();
    let a_max = conv_a_max.clone();
    let a_ord = conv_a_order.clone();
    let bar = cross_barrier.clone();
    let ba = barrier_used_a.clone();
    let bb = barrier_used_b.clone();

    let runner = ClosureRunner::new(move |req, _| {
        if req.session_id.contains("conv-A") {
            let now_active = a_act.fetch_add(1, Ordering::SeqCst) + 1;
            a_max.fetch_max(now_active, Ordering::SeqCst);
            if ba.fetch_add(1, Ordering::SeqCst) == 0 {
                // First turn of conv-A meets first turn of conv-B on barrier: proves independent
                // conversations run concurrently while conv-A's own subsequent turns serialize!
                bar.wait();
            }
            a_ord
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(req.text.clone());
            a_act.fetch_sub(1, Ordering::SeqCst);
        } else if req.session_id.contains("conv-B") && bb.fetch_add(1, Ordering::SeqCst) == 0 {
            bar.wait();
        }
        TurnReply::Text(format!("ok:{}", req.text))
    });

    let mut cfg = HostConfig::new("sim-agent", MediaPolicy::new(&dir.path().join("staging")));
    cfg.senses = vec![SenseBinding::new(
        "chat",
        "tok-chat",
        vec![TransportBinding {
            transport: "chat-dm".into(),
            trust_ceiling: Trust::Family,
        }],
        true,
    )];
    let friends = Arc::new(StaticFriends(vec![friend(
        "owner",
        Trust::Family,
        "chat-dm",
        "owner-ext",
    )]));
    let host = Host::new(HostParts {
        config: cfg,
        store,
        friends,
        runner,
        clock: clock.clone(),
        telemetry: Arc::new(NullSink),
    });
    let rec = Arc::new(SignalRecorder::default());
    let client = connect_sense(
        &host,
        "chat",
        "tok-chat",
        Capabilities::default(),
        rec.clone(),
    );
    check(
        seed,
        SCENARIO,
        client.wait_connected(WAIT_TIMEOUT),
        "sense connected for concurrency check",
        || "timed out waiting for handshake".into(),
        &mut checks,
    )?;

    let count_a = rng.gen_range(4, 8);
    let mut expected_order = Vec::with_capacity(count_a);
    for i in 0..count_a {
        let label = format!("A-{seed}-{i}");
        expected_order.push(label.clone());
        client
            .send_inbound(&inbound(
                "chat-dm",
                "conv-A",
                "owner-ext",
                &format!("k-a-{seed}-{i}"),
                &label,
            ))
            .map_err(|e| fail_err(seed, SCENARIO, "send conv-A inbound", e))?;
        if i == 0 {
            // Fire independent conv-B concurrently while conv-A's turn 0 waits at the barrier.
            client
                .send_inbound(&inbound(
                    "chat-dm",
                    "conv-B",
                    "owner-ext",
                    &format!("k-b-{seed}-0"),
                    "B-0",
                ))
                .map_err(|e| fail_err(seed, SCENARIO, "send conv-B inbound", e))?;
        }
    }

    check(
        seed,
        SCENARIO,
        wait_for_replies(count_a + 1, |n, timeout| rec.wait_outbound(n, timeout))
            && host.wait_idle(WAIT_TIMEOUT),
        "concurrent conversations completed without deadlock",
        || {
            format!(
                "received {} of {} replies; (queued, recovering)={:?}, replies={:?}",
                rec.outbound_count(),
                count_a + 1,
                host.idle_counts(),
                rec.texts()
            )
        },
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        conv_a_max.load(Ordering::SeqCst) == 1,
        "same conversation never executes > 1 turn concurrently",
        || format!("max_in_flight={}", conv_a_max.load(Ordering::SeqCst)),
        &mut checks,
    )?;
    let actual_order = conv_a_order
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    check(
        seed,
        SCENARIO,
        actual_order == expected_order,
        "same conversation preserves exact FIFO arrival order",
        || format!("expected={expected_order:?}, actual={actual_order:?}"),
        &mut checks,
    )?;
    // B may finish anywhere among A's replies, but a duplicate cannot stand in for either.
    let mut expected_replies: Vec<_> = expected_order.iter().map(|s| format!("ok:{s}")).collect();
    expected_replies.push("ok:B-0".into());
    expected_replies.sort();
    let mut replies = rec.texts();
    replies.sort();
    check(
        seed,
        SCENARIO,
        replies == expected_replies,
        "each message receives exactly one reply",
        || format!("expected={expected_replies:?}, actual={replies:?}"),
        &mut checks,
    )?;

    client.shutdown();
    host.shutdown();

    // ---- Part B: Sub-agent step/token/depth/tool budget isolation + verify-before-relay ----
    let tools = SubagentToolsMock::new();
    let model = BudgetScriptModel::new();
    let redactor = Arc::new(SecretRedactor::new());
    let mut base = TurnConfig::new("sim-agent", "parent", "inner", "sim-model");
    base.trust = Trust::Family;
    let spawner = LoopSubagentSpawner::new(SubagentRuntime {
        model,
        tools: tools.clone(),
        policy: PolicyEngine::default(),
        hooks: Arc::new(Hooks::new(vec![], redactor.clone())),
        redactor,
        clock: clock.clone(),
        rng: Arc::new(crate::prng::SharedSimRng::from_seed(seed)),
        telemetry: Arc::new(NullSink),
        base,
        max_depth: 2,
    });
    let parent_ctx = ToolContext {
        bundle_id: "sim-agent".into(),
        session_id: format!("parent-{seed}"),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
    };

    let max_steps = rng.gen_range(2, 5) as u32;
    let max_tokens = rng.gen_range_u64(3_000, 5_500);

    // 1. Capability escalation attempt -> SpawnError::CapabilityEscalation.
    let esc = spawner.spawn(
        SubagentSpec {
            task: "escalate".into(),
            context_slice: Vec::new(),
            allowed_tools: vec!["nonexistent_root_shell".into()],
            max_steps: 4,
            max_tokens: 1_000,
            timeout_ms: 10_000,
            sandbox_profile: "strict".into(),
        },
        &parent_ctx,
    );
    faults += 1;
    check(
        seed,
        SCENARIO,
        matches!(esc, Err(SpawnError::CapabilityEscalation(_))),
        "sub-agent capability escalation rejected at spawn",
        || format!("got {esc:?}"),
        &mut checks,
    )?;

    // 2. Depth limit check -> SpawnError::DepthLimit.
    let deep_parent = ToolContext {
        subagent_depth: 2,
        ..parent_ctx.clone()
    };
    let depth_err = spawner.spawn(
        SubagentSpec {
            task: "too deep".into(),
            context_slice: Vec::new(),
            allowed_tools: vec!["read_note".into()],
            max_steps: 2,
            max_tokens: 1_000,
            timeout_ms: 10_000,
            sandbox_profile: "strict".into(),
        },
        &deep_parent,
    );
    faults += 1;
    check(
        seed,
        SCENARIO,
        matches!(depth_err, Err(SpawnError::DepthLimit)),
        "sub-agent depth limit enforced",
        || format!("got {depth_err:?}"),
        &mut checks,
    )?;

    // 3. Spawn 5 isolated sub-agents concurrently: step-capped, token-capped, forbidden-tool,
    // unverified-done, and verified-done.
    let h_steps = spawner
        .spawn(
            SubagentSpec {
                task: "RUNAWAY_STEPS".into(),
                context_slice: Vec::new(),
                allowed_tools: vec!["read_note".into()],
                max_steps,
                max_tokens: 50_000,
                timeout_ms: 60_000,
                sandbox_profile: "strict".into(),
            },
            &parent_ctx,
        )
        .map_err(|e| fail_err(seed, SCENARIO, "spawn step-capped subagent", e))?;

    let h_tokens = spawner
        .spawn(
            SubagentSpec {
                task: "TOKEN_BURNER".into(),
                context_slice: Vec::new(),
                allowed_tools: vec!["read_note".into()],
                max_steps: 20,
                max_tokens,
                timeout_ms: 60_000,
                sandbox_profile: "strict".into(),
            },
            &parent_ctx,
        )
        .map_err(|e| fail_err(seed, SCENARIO, "spawn token-capped subagent", e))?;

    let h_forbidden = spawner
        .spawn(
            SubagentSpec {
                task: "TRY_FORBIDDEN_TOOL".into(),
                context_slice: Vec::new(),
                allowed_tools: vec!["read_note".into()],
                max_steps: 4,
                max_tokens: 10_000,
                timeout_ms: 60_000,
                sandbox_profile: "strict".into(),
            },
            &parent_ctx,
        )
        .map_err(|e| fail_err(seed, SCENARIO, "spawn forbidden-tool subagent", e))?;

    let h_unverified = spawner
        .spawn(
            SubagentSpec {
                task: "UNVERIFIED_DONE".into(),
                context_slice: Vec::new(),
                allowed_tools: vec!["read_note".into()],
                max_steps: 4,
                max_tokens: 10_000,
                timeout_ms: 60_000,
                sandbox_profile: "strict".into(),
            },
            &parent_ctx,
        )
        .map_err(|e| fail_err(seed, SCENARIO, "spawn unverified subagent", e))?;

    let h_verified = spawner
        .spawn(
            SubagentSpec {
                task: "VERIFIED_DONE".into(),
                context_slice: Vec::new(),
                allowed_tools: vec!["read_note".into()],
                max_steps: 4,
                max_tokens: 10_000,
                timeout_ms: 60_000,
                sandbox_profile: "strict".into(),
            },
            &parent_ctx,
        )
        .map_err(|e| fail_err(seed, SCENARIO, "spawn verified subagent", e))?;

    let r_steps = spawner
        .wait(&h_steps)
        .ok_or_else(|| SimFailure::new(seed, SCENARIO, "wait step-capped", "missing result"))?;
    let r_tokens = spawner
        .wait(&h_tokens)
        .ok_or_else(|| SimFailure::new(seed, SCENARIO, "wait token-capped", "missing result"))?;
    let r_forbidden = spawner
        .wait(&h_forbidden)
        .ok_or_else(|| SimFailure::new(seed, SCENARIO, "wait forbidden", "missing result"))?;
    let r_unverified = spawner
        .wait(&h_unverified)
        .ok_or_else(|| SimFailure::new(seed, SCENARIO, "wait unverified", "missing result"))?;
    let r_verified = spawner
        .wait(&h_verified)
        .ok_or_else(|| SimFailure::new(seed, SCENARIO, "wait verified", "missing result"))?;
    faults += 3;

    check(
        seed,
        SCENARIO,
        r_steps.status == SubagentStatus::BudgetExceeded
            && r_steps.evidence_refs.len() <= max_steps as usize,
        "runaway sub-agent bounded by max_steps",
        || format!("max_steps={max_steps}, result={r_steps:?}"),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        r_tokens.status == SubagentStatus::BudgetExceeded
            && r_tokens.usage.input_tokens + r_tokens.usage.output_tokens <= 6_000,
        "token-burning sub-agent stopped immediately when exceeding max_tokens",
        || format!("max_tokens={max_tokens}, result={r_tokens:?}"),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        r_forbidden.status == SubagentStatus::Completed
            && tools.secret_tool_runs.load(Ordering::SeqCst) == 0,
        "narrowed sub-agent could not invoke ungranted parent tool",
        || {
            format!(
                "secret_tool_runs={}, result={r_forbidden:?}",
                tools.secret_tool_runs.load(Ordering::SeqCst)
            )
        },
        &mut checks,
    )?;

    // Verify-before-relay gate checks child results with/without tool evidence_refs.
    let v_unverified = gate_relay(
        &r_unverified.summary,
        Provenance::UnverifiedChildReport,
        &r_unverified.evidence_refs,
    );
    let v_verified = gate_relay(
        &r_verified.summary,
        Provenance::UnverifiedChildReport,
        &r_verified.evidence_refs,
    );
    check(
        seed,
        SCENARIO,
        matches!(v_unverified, RelayVerdict::TaggedUnverified(_))
            && matches!(v_verified, RelayVerdict::Verified(_)),
        "verify-before-relay tags unverified child claims and accepts tool-backed evidence",
        || format!("unverified={v_unverified:?}, verified={v_verified:?}"),
        &mut checks,
    )?;

    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_fifo_progress_is_not_a_deadlock() {
        // Seed 1 has seven replies. Replay their arrival times without sleeping.
        let replay = |arrivals: &[u64]| {
            let mut now = 0;
            let complete = wait_for_replies(7, |n, timeout| {
                let deadline = now + timeout.as_secs();
                let at = arrivals.get(n - 1).copied().unwrap_or(u64::MAX);
                now = at.min(deadline);
                at <= deadline
            });
            (complete, arrivals.partition_point(|&at| at <= now))
        };
        assert_eq!(replay(&[1, 6, 11, 16, 21, 26, 31]), (true, 7));
        assert_eq!(replay(&[1, 6, 11, 16, 21, 26]), (false, 6));
        assert_eq!(replay(&[1, 6, 11, 16, 21, 26, 57]), (false, 6));
    }
}
