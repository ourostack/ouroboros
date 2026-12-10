//! Scenario 7: Crash-restart mid-turn with pending digest-bound approval + duplicate inbound
//! webhook replay.
//!
//! Proves:
//! - A consequential turn suspends on a digest-bound `ApprovalCheckpoint` persisted in SQLite
//!   `ArcStore` (`approvals` table) alongside durable session history, delivering exactly 1
//!   approval card outbound while executing the consequential tool 0 times.
//! - After an abrupt host crash and full restart over the same SQLite database, a burst of
//!   duplicate inbound webhook replays with the original idempotency key is 100% deduplicated
//!   at intake (`duplicate: true`), producing strictly 0 duplicate outbound sends and leaving
//!   the pending approval checkpoint intact and unburned.
//! - Post-restart tampered digest and under-trusted approval attempts fail closed without
//!   burning the checkpoint or executing the tool.
//! - Exact digest-bound approval resumption after restart executes the consequential tool
//!   strictly once, delivers strictly 1 completion reply, and rejects subsequent replays of
//!   either the approval answer (single-use nonce) or the completion outbound key.

use crate::prng::{SharedSimRng, SimRng};
use crate::scenarios::{
    SignalRecorder, WAIT_TIMEOUT, check, connect_sense, fail_err, friend, inbound,
};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::ArcStore;
use ouro_core::exec::{
    CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust,
};
use ouro_core::hooks::Hooks;
use ouro_core::message::{ContentBlock, Effect, Message, ToolDescriptor};
use ouro_core::policy::{ApprovalAnswer, ApprovalError, ApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::NullSink;
use ouro_core::turn::{TurnConfig, TurnDeps, TurnError, TurnOutcome, resume_turn, run_turn};
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::{
    ApprovalDecision, ApprovalPrompt, TurnReply, TurnRequest, TurnRunner,
};
use ouro_sense_sdk::Capabilities;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const SCENARIO: Scenario = Scenario::ApprovalCrashRestartReplay;

struct ConsequentialDeployModel {
    release_tag: String,
}

impl ModelExecutor for ConsequentialDeployModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let has_result = request.messages.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        });
        let events = if has_result {
            vec![
                Ok(ModelEvent::TextDelta(format!(
                    "Release {} deployed after approval.",
                    self.release_tag
                ))),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        } else {
            vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "call-deploy-sim",
                    "deploy_release",
                    json!({"target": "prod", "release": self.release_tag}),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        };
        Ok(Box::new(events.into_iter()))
    }
}

struct CountingDeployTool {
    executions: AtomicUsize,
}

impl CountingDeployTool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            executions: AtomicUsize::new(0),
        })
    }

    fn count(&self) -> usize {
        self.executions.load(Ordering::SeqCst)
    }
}

impl ToolExecutor for CountingDeployTool {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "deploy_release",
                "Deploy a production release",
                json!({"type": "object"}),
            )
            .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if !ctx.approved {
            return ToolOutcome::error("refused unapproved consequential tool execution");
        }
        self.executions.fetch_add(1, Ordering::SeqCst);
        let release = call.input["release"].as_str().unwrap_or("unknown");
        ToolOutcome::ok(format!("deployed:{release}"))
    }
}

/// Persistent-history `TurnRunner` backed by disk session JSON + SQLite `ArcStore` approvals,
/// mirroring `ouro-daemon`'s crash-resumable approval boundary.
struct PersistentApprovalRunner {
    sessions_dir: PathBuf,
    store: ArcStore,
    model: Arc<dyn ModelExecutor>,
    tools: Arc<dyn ToolExecutor>,
    clock: Arc<ManualClock>,
    rng: Arc<SharedSimRng>,
    turn_invocations: Arc<AtomicUsize>,
}

impl PersistentApprovalRunner {
    fn history_path(&self, session_id: &str) -> PathBuf {
        let safe: String = session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.sessions_dir.join(format!("{safe}.history.json"))
    }

    fn load_history(&self, session_id: &str) -> Vec<Message> {
        std::fs::read_to_string(self.history_path(session_id))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save_history(&self, session_id: &str, history: &[Message]) {
        let _ = std::fs::create_dir_all(&self.sessions_dir);
        if let Ok(text) = serde_json::to_string(history) {
            let _ = std::fs::write(self.history_path(session_id), text);
        }
    }

    fn make_cfg(&self, session_id: &str, trust: Trust) -> TurnConfig {
        let mut cfg = TurnConfig::new("sim-agent", session_id, "outward", "sim-model");
        cfg.trust = trust;
        cfg.approval_ttl_ms = 120_000;
        cfg
    }

    fn resume_raw(
        &self,
        session_id: &str,
        answer: &ApprovalAnswer,
    ) -> Result<TurnOutcome, TurnError> {
        let redactor = SecretRedactor::new();
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let sink = NullSink;
        let cancel = CancelToken::new();
        let deps = TurnDeps {
            model: self.model.as_ref(),
            tools: self.tools.as_ref(),
            hooks: &hooks,
            policy: &policy,
            approvals: &self.store,
            telemetry: &sink,
            redactor: &redactor,
            clock: self.clock.as_ref(),
            rng: self.rng.as_ref(),
            cancel: &cancel,
        };
        let cfg = self.make_cfg(session_id, answer.actor_trust);
        let mut history = self.load_history(session_id);
        let out = resume_turn(&deps, &cfg, &mut history, answer)?;
        self.save_history(session_id, &history);
        Ok(out)
    }
}

impl TurnRunner for PersistentApprovalRunner {
    fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        self.turn_invocations.fetch_add(1, Ordering::SeqCst);
        let redactor = SecretRedactor::new();
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let sink = NullSink;
        let deps = TurnDeps {
            model: self.model.as_ref(),
            tools: self.tools.as_ref(),
            hooks: &hooks,
            policy: &policy,
            approvals: &self.store,
            telemetry: &sink,
            redactor: &redactor,
            clock: self.clock.as_ref(),
            rng: self.rng.as_ref(),
            cancel: &req.cancel,
        };
        let cfg = self.make_cfg(&req.session_id, req.sender.effective);
        let mut history = self.load_history(&req.session_id);
        let out = run_turn(&deps, &cfg, &mut history, Message::user_text(&req.text));
        self.save_history(&req.session_id, &history);
        match out {
            Ok(TurnOutcome::Completed { text, .. }) => TurnReply::Text(text),
            Ok(TurnOutcome::AwaitingApproval(cp)) => TurnReply::NeedsApproval(ApprovalPrompt {
                checkpoint_id: cp.id,
                digest: cp.digest,
                summary: format!("Run `{}`", cp.tool_call.name),
                min_trust: cp.min_approver_trust,
                expires_at_ms: cp.expires_at_ms,
            }),
            Ok(_) => TurnReply::Silent,
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        }
    }

    fn resume(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        _cancel: &CancelToken,
    ) -> TurnReply {
        let answer = ApprovalAnswer {
            checkpoint_id: decision.checkpoint_id.clone(),
            digest: decision.digest.clone(),
            approved: decision.approved,
            actor_trust: decision.actor_trust,
        };
        match self.resume_raw(session_id, &answer) {
            Ok(TurnOutcome::Completed { text, .. }) => TurnReply::Text(text),
            Ok(_) => TurnReply::Silent,
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        }
    }
}

fn build_host(
    dir: &Path,
    store: ArcStore,
    clock: Arc<ManualClock>,
    runner: Arc<PersistentApprovalRunner>,
) -> Host {
    let mut cfg = HostConfig::new("sim-agent", MediaPolicy::new(&dir.join("staging")));
    cfg.senses = vec![SenseBinding::new(
        "webhook-sense",
        "tok-webhook",
        vec![TransportBinding {
            transport: "webhook-chat".into(),
            trust_ceiling: Trust::Family,
        }],
        true,
    )];
    let friends = StaticFriends(vec![friend(
        "owner",
        Trust::Family,
        "webhook-chat",
        "owner-ext",
    )]);
    Host::new(HostParts {
        config: cfg,
        store,
        friends: Arc::new(friends),
        runner,
        clock,
        telemetry: Arc::new(NullSink),
    })
}

pub fn run(seed: u64) -> Result<ScenarioReport, SimFailure> {
    let mut rng = SimRng::from_seed(SimRng::derive_seed(seed, SCENARIO.as_str()));
    let mut checks = 0u64;
    let mut faults = 0u64;

    let dir = tempfile::tempdir().map_err(|e| fail_err(seed, SCENARIO, "tempdir", e))?;
    std::fs::create_dir_all(dir.path().join("staging"))
        .map_err(|e| fail_err(seed, SCENARIO, "staging dir", e))?;
    let sessions_dir = dir.path().join("state/sessions");
    let clock = Arc::new(ManualClock::new(
        1_700_500_000_000 + rng.gen_range_u64(0, 60_000),
    ));
    let release_tag = format!("v2.0.{}-seed{seed}", rng.gen_range(1, 99));
    let model: Arc<dyn ModelExecutor> = Arc::new(ConsequentialDeployModel {
        release_tag: release_tag.clone(),
    });
    let deploy_tool = CountingDeployTool::new();
    let turn_invocations = Arc::new(AtomicUsize::new(0));
    let shared_rng = Arc::new(SharedSimRng::from_seed(seed));
    let webhook_key = format!("wh-deploy-{seed}");

    // ---- Phase 1: Pre-crash turn suspends awaiting digest-bound approval ----
    let store1 = ArcStore::open_bundle(dir.path())
        .map_err(|e| fail_err(seed, SCENARIO, "open store1", e))?;
    let runner1 = Arc::new(PersistentApprovalRunner {
        sessions_dir: sessions_dir.clone(),
        store: store1.clone(),
        model: model.clone(),
        tools: deploy_tool.clone(),
        clock: clock.clone(),
        rng: shared_rng.clone(),
        turn_invocations: turn_invocations.clone(),
    });
    let host1 = build_host(dir.path(), store1.clone(), clock.clone(), runner1);
    let rec = Arc::new(SignalRecorder::default());
    let c1 = connect_sense(
        &host1,
        "webhook-sense",
        "tok-webhook",
        Capabilities::default(),
        rec.clone(),
    );
    check(
        seed,
        SCENARIO,
        c1.wait_connected(WAIT_TIMEOUT),
        "sense connected pre-crash",
        || "timed out waiting for pre-crash handshake".into(),
        &mut checks,
    )?;

    let inbound_msg = inbound(
        "webhook-chat",
        "conv-deploy",
        "owner-ext",
        &webhook_key,
        &format!("deploy {release_tag} to prod"),
    );
    let ack1 = c1
        .send_inbound(&inbound_msg)
        .map_err(|e| fail_err(seed, SCENARIO, "send initial webhook", e))?;
    check(
        seed,
        SCENARIO,
        ack1.accepted && !ack1.duplicate,
        "initial webhook accepted as fresh",
        || format!("got {ack1:?}"),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        rec.wait_outbound(1, WAIT_TIMEOUT) && host1.wait_idle(WAIT_TIMEOUT),
        "approval card delivered before crash",
        || format!("outbound_count={}", rec.outbound_count()),
        &mut checks,
    )?;

    let pending_pre = store1
        .list_approvals(Some(clock.now_ms()))
        .map_err(|e| fail_err(seed, SCENARIO, "list approvals pre-crash", e))?;
    check(
        seed,
        SCENARIO,
        pending_pre.len() == 1 && deploy_tool.count() == 0 && rec.outbound_count() == 1,
        "checkpoint persisted in SQLite with 0 tool executions and 1 approval card",
        || {
            format!(
                "pending={}, tool_runs={}, outbound={}",
                pending_pre.len(),
                deploy_tool.count(),
                rec.outbound_count()
            )
        },
        &mut checks,
    )?;

    // ---- Fault 1: Abrupt mid-turn crash & full host/store restart ----
    c1.shutdown();
    host1.shutdown();
    drop(host1);
    drop(store1);
    faults += 1;

    clock.advance(rng.gen_range_u64(1_000, 15_000));

    let store2 = ArcStore::open_bundle(dir.path())
        .map_err(|e| fail_err(seed, SCENARIO, "reopen store2", e))?;
    let runner2 = Arc::new(PersistentApprovalRunner {
        sessions_dir,
        store: store2.clone(),
        model,
        tools: deploy_tool.clone(),
        clock: clock.clone(),
        rng: shared_rng,
        turn_invocations: turn_invocations.clone(),
    });
    let host2 = build_host(dir.path(), store2.clone(), clock.clone(), runner2.clone());
    let c2 = connect_sense(
        &host2,
        "webhook-sense",
        "tok-webhook",
        Capabilities::default(),
        rec.clone(),
    );
    check(
        seed,
        SCENARIO,
        c2.wait_connected(WAIT_TIMEOUT),
        "sense reconnected post-restart",
        || "timed out waiting for post-restart handshake".into(),
        &mut checks,
    )?;

    // ---- Fault 2: Burst of duplicate inbound webhook replays after restart ----
    let replay_count = rng.gen_range(3, 8);
    let mut dups = 0usize;
    for _ in 0..replay_count {
        let ack = c2
            .send_inbound(&inbound_msg)
            .map_err(|e| fail_err(seed, SCENARIO, "replay inbound webhook", e))?;
        if ack.duplicate {
            dups += 1;
        }
    }
    faults += replay_count as u64;
    check(
        seed,
        SCENARIO,
        dups == replay_count
            && host2.wait_idle(WAIT_TIMEOUT)
            && rec.outbound_count() == 1
            && turn_invocations.load(Ordering::SeqCst) == 1,
        "duplicate post-restart webhook replays deduplicated with zero duplicate outbound sends",
        || {
            format!(
                "dups={dups}/{replay_count}, outbound={}, turns={}",
                rec.outbound_count(),
                turn_invocations.load(Ordering::SeqCst)
            )
        },
        &mut checks,
    )?;

    // Confirm the exact digest-bound checkpoint survived crash-restart in SQLite.
    let pending_post = store2
        .list_approvals(Some(clock.now_ms()))
        .map_err(|e| fail_err(seed, SCENARIO, "list approvals post-restart", e))?;
    check(
        seed,
        SCENARIO,
        pending_post.len() == 1
            && pending_post[0].id == pending_pre[0].id
            && pending_post[0].digest == pending_pre[0].digest,
        "pending ApprovalCheckpoint survived crash-restart with identical id and digest",
        || format!("pre={pending_pre:?}, post={pending_post:?}"),
        &mut checks,
    )?;
    let cp = pending_post[0].clone();

    // ---- Fault 3: Tampered digest & under-trusted approval attempts post-restart ----
    let tampered = runner2.resume_raw(
        &cp.session_id,
        &ApprovalAnswer {
            checkpoint_id: cp.id.clone(),
            digest: format!("tampered-digest-{seed}"),
            approved: true,
            actor_trust: Trust::Family,
        },
    );
    faults += 1;
    check(
        seed,
        SCENARIO,
        matches!(
            tampered,
            Err(TurnError::Approval(ApprovalError::DigestMismatch))
        ) && deploy_tool.count() == 0,
        "tampered digest rejected post-restart without executing tool",
        || format!("got {tampered:?}, tool_runs={}", deploy_tool.count()),
        &mut checks,
    )?;

    let low_trust = if rng.gen_bool(1, 2) {
        Trust::Stranger
    } else {
        Trust::Acquaintance
    };
    let low_res = runner2.resume_raw(
        &cp.session_id,
        &ApprovalAnswer {
            checkpoint_id: cp.id.clone(),
            digest: cp.digest.clone(),
            approved: true,
            actor_trust: low_trust,
        },
    );
    faults += 1;
    check(
        seed,
        SCENARIO,
        matches!(low_res, Err(TurnError::Approval(ApprovalError::InsufficientTrust(t))) if t == low_trust)
            && deploy_tool.count() == 0
            && store2.get(&cp.id).ok().flatten().is_some(),
        "under-trusted approver rejected post-restart without burning checkpoint",
        || format!("got {low_res:?}"),
        &mut checks,
    )?;

    // ---- Phase 2: Exact valid digest approval resumes cleanly and delivers strictly once ----
    let valid_answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let resumed = runner2.resume_raw(&cp.session_id, &valid_answer);
    let completion_text = match resumed {
        Ok(TurnOutcome::Completed { text, .. }) => text,
        other => {
            return Err(SimFailure::new(
                seed,
                SCENARIO,
                "exact approval resumption post-restart",
                format!("expected Completed, got {other:?}"),
            ));
        }
    };
    check(
        seed,
        SCENARIO,
        deploy_tool.count() == 1 && completion_text.contains(&release_tag),
        "exact post-restart approval resumed history and executed consequential tool strictly once",
        || {
            format!(
                "tool_runs={}, text={completion_text:?}",
                deploy_tool.count()
            )
        },
        &mut checks,
    )?;

    let completion_out_key = format!("approval-complete:{}", cp.id);
    let msg_id1 = host2
        .send_proactive(
            "webhook-sense",
            "conv-deploy",
            &completion_text,
            &completion_out_key,
        )
        .map_err(|e| fail_err(seed, SCENARIO, "deliver resumed completion", e))?;
    check(
        seed,
        SCENARIO,
        rec.wait_outbound(2, WAIT_TIMEOUT) && rec.outbound_count() == 2 && !msg_id1.is_empty(),
        "completion outbound delivered exactly once",
        || format!("outbound_count={}", rec.outbound_count()),
        &mut checks,
    )?;

    // ---- Fault 4: Replay of approval answer & completion send after settlement ----
    let replayed_approval = runner2.resume_raw(&cp.session_id, &valid_answer);
    let replayed_send = host2
        .send_proactive(
            "webhook-sense",
            "conv-deploy",
            &completion_text,
            &completion_out_key,
        )
        .map_err(|e| fail_err(seed, SCENARIO, "idempotent replay of completion send", e))?;
    faults += 2;
    check(
        seed,
        SCENARIO,
        matches!(
            replayed_approval,
            Err(TurnError::Approval(ApprovalError::Unknown(_)))
        ) && deploy_tool.count() == 1
            && rec.outbound_count() == 2
            && replayed_send == msg_id1,
        "single-use approval nonce and idempotent completion send prevent any duplicate execution or send",
        || {
            format!(
                "replayed_approval={replayed_approval:?}, tool_runs={}, outbound={}, id1={msg_id1}, id2={replayed_send}",
                deploy_tool.count(),
                rec.outbound_count()
            )
        },
        &mut checks,
    )?;

    c2.shutdown();
    host2.shutdown();

    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}
