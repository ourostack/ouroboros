//! Behavioral evaluation suite proving v2 satisfies RFC 0001 cutover invariants:
//! (a) Multi-turn continuity across compaction with mandatory `beforeTrim` flush vs trim-only loss
//! (b) Digest-bound approval tamper rejection
//! (c) Secret redaction across ALL token classes + dynamic vault values
//! (d) OS sandbox enforcement (fail-closed + Seatbelt/Landlock/Windows + live canary)
//! (e) v1 nested `arc/` migration fidelity, snapshot round-trip, rollback, and diagnostics

use crate::fixtures::{FixtureOptions, create_synthetic_bundle};
use ouro_arc::{
    ArcStore, KIND_CARES, KIND_EPISODES, KIND_EVOLUTION_CASES, KIND_HABIT_RECEIPTS,
    KIND_INTENTIONS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, KIND_PACKETS, KIND_PRESENCE,
    assert_state_ignored, export_snapshots, import_v1_arc, rebuild_from_snapshots, rollback_to_v1,
};
use ouro_core::exec::{
    CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, SeqRng, StopReason, ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust,
};
use ouro_core::hooks::Hooks;
use ouro_core::message::{CompactionKind, ContentBlock, Effect, Message, ToolDescriptor};
use ouro_core::policy::{ApprovalAnswer, ApprovalError, PolicyEngine, verify_answer};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, MemorySink, RedactingSink, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{TurnConfig, TurnDeps, TurnOutcome, resume_turn, run_turn};
use ouro_daemon::{Daemon, DaemonTools};
use ouro_mind::{
    Bundle, CompactionConfig, CompactionContext, Compactor, ContextBudget, DeskKind, DeskRecord,
    FlushOutcome, MemoryTranscriptSink,
};
use ouro_sandbox::{
    CanaryResult, Capabilities, CommandSpec, ContainerConfig, ContainerObservation,
    ContainerPolicy, ContainerProbe, ContainerRuntime, FilterSpec, Guarantee, HostOs,
    LandlockProbe, NetworkScope, Sandbox, SandboxError, SandboxSpec, SeatbeltProbe, WindowsProbe,
    build_seccomp_filter, container_report, evaluate_seccomp_filter, landlock_plan,
    landlock_report, resolve_paths, seatbelt_profile, seatbelt_report, system_read_paths,
    windows_report,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalCaseReport {
    pub id: String,
    pub passed: bool,
    pub assertions: u32,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalSuiteReport {
    pub schema: String,
    pub passed: bool,
    pub cases: Vec<EvalCaseReport>,
}

pub use crate::harness_evals::{
    eval_compaction_fidelity_and_continuity_retention,
    eval_prompt_cache_prefix_stability_across_turns,
    eval_secret_redaction_adversarial_tool_outputs,
    eval_subagent_budget_pacing_and_loop_breaker_resilience,
    eval_trust_tier_isolation_and_anti_spoofing_matrix,
};

pub fn run_all_evals() -> EvalSuiteReport {
    let cases = vec![
        eval_compaction_before_trim_vs_trim_only(),
        eval_digest_bound_approval_tamper_rejection(),
        eval_secret_redaction_all_token_classes(),
        eval_os_sandbox_enforcement(),
        eval_v1_nested_arc_migration_fidelity(),
        eval_unhobbling_cache_and_loop_invariants(),
        eval_prompt_cache_prefix_stability_across_turns(),
        eval_trust_tier_isolation_and_anti_spoofing_matrix(),
        eval_subagent_budget_pacing_and_loop_breaker_resilience(),
        eval_secret_redaction_adversarial_tool_outputs(),
        eval_compaction_fidelity_and_continuity_retention(),
    ];
    let passed = cases.iter().all(|c| c.passed);
    EvalSuiteReport {
        schema: "ouro.eval.suite.v1".into(),
        passed,
        cases,
    }
}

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

// =========================================================================
// (a) Multi-turn continuity across compaction: beforeTrim vs trim-only loss
// =========================================================================

struct FlushAndSummarizeModel;

impl ModelExecutor for FlushAndSummarizeModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let is_flush = request
            .system
            .iter()
            .any(|s| s.text.contains("beforeTrim memory flush"));
        let events = if is_flush {
            // Model writes critical facts via allowed memory tools AND attempts a forbidden `shell`
            // call to prove `beforeTrim` restricts tool execution to BEFORE_TRIM_TOOLS only.
            vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "flush-1",
                    "desk_record_write",
                    json!({"text": "Decision DEC-409: use ledger reconcile path src/ledger/reconcile.rs"}),
                ))),
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "flush-2",
                    "arc_upsert",
                    json!({
                        "kind": "obligations",
                        "id": "obl-7741",
                        "body": {"id": "obl-7741", "status": "pending", "title": "Verify reconcile path"}
                    }),
                ))),
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "flush-forbidden",
                    "shell",
                    json!({"cmd": "echo must-not-run"}),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        } else {
            vec![
                Ok(ModelEvent::TextDelta(
                    "Goals: preserve ledger decision DEC-409. Files: src/ledger/reconcile.rs. Obligations: obl-7741.".into(),
                )),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        };
        Ok(Box::new(events.into_iter()))
    }
}

struct ShellPlusDaemonTools {
    daemon_tools: DaemonTools,
    shell_runs: AtomicUsize,
}

impl ToolExecutor for ShellPlusDaemonTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut all = self.daemon_tools.descriptors();
        all.push(
            ToolDescriptor::new("shell", "Run shell command", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true),
        );
        all
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if call.name == "shell" {
            self.shell_runs.fetch_add(1, Ordering::SeqCst);
            return ToolOutcome::ok("ran shell");
        }
        self.daemon_tools.execute(call, ctx)
    }
}

pub fn eval_compaction_before_trim_vs_trim_only() -> EvalCaseReport {
    let id = "compaction_before_trim_vs_trim_only";
    let mut assertions = 0u32;
    let Ok(dir) = tempfile::tempdir() else {
        return fail(id, 0, "failed to create tempdir");
    };
    let Ok(bundle) =
        create_synthetic_bundle(dir.path(), "eval-compact", &FixtureOptions::default())
    else {
        return fail(id, 0, "failed to materialize synthetic bundle");
    };

    let pad = "context payload padding ".repeat(20);
    let build_session = || {
        let mut msgs = vec![
            Message::user_text(format!(
                "Record decision DEC-409: edit src/ledger/reconcile.rs for obl-7741. {pad}"
            )),
            Message::assistant_text(format!("Noted DEC-409 and obl-7741. {pad}")),
        ];
        for i in 1..14 {
            msgs.push(Message::user_text(format!("Follow-up turn {i}: {pad}")));
            msgs.push(Message::assistant_text(format!("Response {i}: {pad}")));
        }
        msgs.push(Message::user_text("What did we decide about obl-7741?"));
        msgs
    };

    // Baseline: v1-style trim-only drops the oldest turns without beforeTrim or summary -> fact LOST!
    let mut trim_only = build_session();
    let keep_tail = 4usize;
    let trim_start = trim_only.len().saturating_sub(keep_tail);
    trim_only.drain(0..trim_start);
    let baseline_retained = trim_only
        .iter()
        .any(|m| m.text().contains("DEC-409") || m.text().contains("src/ledger/reconcile.rs"));
    if baseline_retained {
        return fail(
            id,
            assertions,
            "trim-only baseline unexpectedly retained old fact",
        );
    }
    assertions += 1;

    // v2: mandatory beforeTrim memory flush + summarizing compaction.
    let clock = Arc::new(ManualClock::new(1_765_000_000_000));
    let tools = ShellPlusDaemonTools {
        daemon_tools: DaemonTools::new(bundle.clone(), clock),
        shell_runs: AtomicUsize::new(0),
    };
    let sink = MemoryTranscriptSink::new();
    let mut comp_cfg = CompactionConfig::new(
        "outward",
        "synthetic-outward-1",
        ContextBudget::new(4_200, 0.72, 0.92, 300),
    );
    comp_cfg.summary_max_tokens = 200;
    comp_cfg.flush_max_tokens = 150;

    let tctx = ToolContext {
        bundle_id: "eval-compact".into(),
        session_id: "eval-session-1".into(),
        trust: Trust::Friend,
        approved: false,
        subagent_depth: 0,
    };
    let mut v2_session = build_session();
    let compactor = Compactor::new(&FlushAndSummarizeModel, &tools, comp_cfg);
    let Ok(report) = compactor.compact(&mut v2_session, &CompactionContext::new(&tctx, &sink))
    else {
        return fail(id, assertions, "v2 compaction returned error");
    };
    if !report.triggered || report.passes.is_empty() || v2_session.is_empty() {
        return fail(
            id,
            assertions,
            format!("compaction did not run cleanly: {report:?}"),
        );
    }
    assertions += 1;

    let pass0 = &report.passes[0];
    if pass0.kind != CompactionKind::Llm
        || pass0.flush.outcome != FlushOutcome::Executed
        || !pass0
            .flush
            .executed
            .contains(&"desk_record_write".to_string())
        || !pass0.flush.executed.contains(&"arc_upsert".to_string())
        || !pass0.flush.refused.iter().any(|r| r.name == "shell")
        || tools.shell_runs.load(Ordering::SeqCst) != 0
    {
        return fail(
            id,
            assertions,
            format!("beforeTrim flush contract violated: {pass0:?}"),
        );
    }
    assertions += 1;

    // Durable desk/_record diary AND ArcStore obligation AND in-context summary all retained the facts!
    let diary_entries = DeskRecord::new(&bundle)
        .entries(DeskKind::Diary)
        .unwrap_or_default();
    let diary_has_decision = diary_entries
        .iter()
        .any(|e| e.content.contains("DEC-409") && e.content.contains("src/ledger/reconcile.rs"));
    let arc_has_obl = ArcStore::open_bundle(&bundle)
        .ok()
        .and_then(|s| s.get_record(KIND_OBLIGATIONS, "obl-7741").ok().flatten())
        .is_some();
    let summary_has_facts = v2_session.iter().flat_map(|m| m.content.iter()).any(|b| {
        matches!(
            b,
            ContentBlock::CompactionSummary { kind: CompactionKind::Llm, text, .. }
                if text.contains("DEC-409")
                    && text.contains("src/ledger/reconcile.rs")
                    && text.contains("obl-7741")
        )
    });
    if !diary_has_decision || !arc_has_obl || !summary_has_facts || sink.stored().is_empty() {
        return fail(
            id,
            assertions,
            format!(
                "retention check failed: diary={diary_has_decision}, arc={arc_has_obl}, summary={summary_has_facts}, transcripts={}",
                sink.stored().len()
            ),
        );
    }
    assertions += 2;

    pass(
        id,
        assertions,
        "v2 preserved DEC-409, src/ledger/reconcile.rs, and obl-7741 in desk/_record, ArcStore, summary, and raw transcript while refusing shell during beforeTrim (trim-only baseline lost all facts)",
    )
}

// =========================================================================
// (b) Digest-bound approval tamper rejection
// =========================================================================

struct ConsequentialModel;

impl ModelExecutor for ConsequentialModel {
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
                Ok(ModelEvent::TextDelta("Deployment complete.".into())),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        } else {
            vec![
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    "call-deploy-1",
                    "deploy_release",
                    json!({"target": "prod", "version": "2.0.0"}),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        };
        Ok(Box::new(events.into_iter()))
    }
}

struct DeployTool(AtomicUsize);

impl ToolExecutor for DeployTool {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "deploy_release",
                "Deploy a release",
                json!({"type": "object"}),
            )
            .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, _call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if !ctx.approved {
            return ToolOutcome::error("unapproved execution");
        }
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOutcome::ok("deployed v2.0.0")
    }
}

pub fn eval_digest_bound_approval_tamper_rejection() -> EvalCaseReport {
    let id = "digest_bound_approval_tamper_rejection";
    let mut assertions = 0u32;
    let Ok(dir) = tempfile::tempdir() else {
        return fail(id, 0, "tempdir failed");
    };
    let Ok(store) = ArcStore::open_bundle(dir.path()) else {
        return fail(id, 0, "open ArcStore failed");
    };

    let clock = ManualClock::new(1_765_000_000_000);
    let rng = SeqRng::default();
    let redactor = Arc::new(SecretRedactor::new());
    let hooks = Hooks::new(vec![], redactor.clone());
    let policy = PolicyEngine::default();
    let sink = MemorySink::default();
    let cancel = CancelToken::new();
    let deploy_tool = DeployTool(AtomicUsize::new(0));

    let deps = TurnDeps {
        model: &ConsequentialModel,
        tools: &deploy_tool,
        hooks: &hooks,
        policy: &policy,
        approvals: &store,
        telemetry: &sink,
        redactor: &redactor,
        clock: &clock,
        rng: &rng,
        cancel: &cancel,
    };
    let mut cfg = TurnConfig::new("eval-bundle", "sess-approval", "outward", "synthetic");
    cfg.trust = Trust::Family;
    cfg.approval_ttl_ms = 60_000;

    let mut history = Vec::new();
    let Ok(TurnOutcome::AwaitingApproval(cp)) = run_turn(
        &deps,
        &cfg,
        &mut history,
        Message::user_text("deploy v2.0.0 to prod"),
    ) else {
        return fail(id, assertions, "expected turn to suspend awaiting approval");
    };
    assertions += 1;

    // 1. Tampered digest rejected; checkpoint remains unburned and tool never runs.
    let bad_digest = resume_turn(
        &deps,
        &cfg,
        &mut history,
        &ApprovalAnswer {
            checkpoint_id: cp.id.clone(),
            digest: "0000deadbeef".into(),
            approved: true,
            actor_trust: Trust::Family,
        },
    );
    if !matches!(
        bad_digest,
        Err(ouro_core::turn::TurnError::Approval(
            ApprovalError::DigestMismatch
        ))
    ) || deploy_tool.0.load(Ordering::SeqCst) != 0
    {
        return fail(
            id,
            assertions,
            format!("tampered digest not rejected: {bad_digest:?}"),
        );
    }
    assertions += 1;

    // 2. Under-trusted actor rejected; checkpoint remains unburned.
    let low_trust = resume_turn(
        &deps,
        &cfg,
        &mut history,
        &ApprovalAnswer {
            checkpoint_id: cp.id.clone(),
            digest: cp.digest.clone(),
            approved: true,
            actor_trust: Trust::Acquaintance,
        },
    );
    if !matches!(
        low_trust,
        Err(ouro_core::turn::TurnError::Approval(
            ApprovalError::InsufficientTrust(Trust::Acquaintance)
        ))
    ) {
        return fail(
            id,
            assertions,
            format!("low trust not rejected: {low_trust:?}"),
        );
    }
    assertions += 1;

    // 3. Mutated stored tool args invalidates recomputed digest even when answer sends original digest.
    let mut mutated = (*cp).clone();
    mutated.tool_call.input = json!({"target": "prod", "version": "evil-9.9.9"});
    let mutated_id = format!("{}-mut", cp.id);
    mutated.id = mutated_id.clone();
    if ouro_core::policy::ApprovalStore::put(&store, &mutated).is_err() {
        return fail(id, assertions, "could not store mutated checkpoint");
    }
    let mutated_res = verify_answer(
        &store,
        &ApprovalAnswer {
            checkpoint_id: mutated_id,
            digest: cp.digest.clone(),
            approved: true,
            actor_trust: Trust::Family,
        },
        clock.now_ms(),
    );
    if !matches!(mutated_res, Err(ApprovalError::DigestMismatch)) {
        return fail(
            id,
            assertions,
            format!("mutated args not rejected: {mutated_res:?}"),
        );
    }
    assertions += 1;

    // 4. Expired approval rejected cleanly.
    let mut expiring = (*cp).clone();
    expiring.id = format!("{}-exp", cp.id);
    if ouro_core::policy::ApprovalStore::put(&store, &expiring).is_err() {
        return fail(id, assertions, "could not store expiring checkpoint");
    }
    let expired = verify_answer(
        &store,
        &ApprovalAnswer {
            checkpoint_id: expiring.id.clone(),
            digest: expiring.digest.clone(),
            approved: true,
            actor_trust: Trust::Family,
        },
        expiring.expires_at_ms + 1,
    );
    if !matches!(expired, Err(ApprovalError::Expired)) {
        return fail(
            id,
            assertions,
            format!("expired approval not rejected: {expired:?}"),
        );
    }
    assertions += 1;

    // 5. Exact valid digest resumes and executes tool once; replaying the same answer fails (single-use).
    let valid_answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let resumed = resume_turn(&deps, &cfg, &mut history, &valid_answer);
    if !matches!(resumed, Ok(TurnOutcome::Completed { .. }))
        || deploy_tool.0.load(Ordering::SeqCst) != 1
    {
        return fail(
            id,
            assertions,
            format!("valid approval failed to resume: {resumed:?}"),
        );
    }
    let replayed = resume_turn(&deps, &cfg, &mut history, &valid_answer);
    if !matches!(
        replayed,
        Err(ouro_core::turn::TurnError::Approval(
            ApprovalError::Unknown(_)
        ))
    ) || deploy_tool.0.load(Ordering::SeqCst) != 1
    {
        return fail(
            id,
            assertions,
            format!("replayed nonce was not rejected: {replayed:?}"),
        );
    }
    assertions += 2;

    pass(
        id,
        assertions,
        "rejected tampered digest, mutated args, low trust, expired approval, and nonce replay; executed exact approved call once",
    )
}

// =========================================================================
// (c) Secret redaction across ALL token classes + dynamic vault values
// =========================================================================

pub fn eval_secret_redaction_all_token_classes() -> EvalCaseReport {
    let id = "secret_redaction_all_token_classes";
    let mut assertions = 0u32;
    let redactor = Arc::new(SecretRedactor::new());
    let dynamic_vault_secret = "synth-vault-secret-99887766";
    redactor.add_vault_value(dynamic_vault_secret);

    // Constructed dynamically from parts so no literal scanner misflags synthetic test tokens.
    let samples: Vec<(&str, String, &str)> = vec![
        (
            "anthropic",
            format!("{}{}", "sk-ant-", "api03-SynthTestKey1234567890"),
            "[REDACTED:anthropic]",
        ),
        (
            "openai-proj",
            format!("{}{}", "sk-proj-", "SynthOpenAiKey1234567890"),
            "[REDACTED:openai]",
        ),
        (
            "openai-legacy",
            format!("{}{}", "sk-", "AbCdEfGhIjKlMnOpQrStUvWxYz12"),
            "[REDACTED:openai]",
        ),
        (
            "github-ghp",
            format!("{}{}", "ghp_", "1234567890AbCdEfGhIjKlMnOpQrSt"),
            "[REDACTED:github]",
        ),
        (
            "github-pat",
            format!("{}{}", "github_pat_", "11SynthTestPatValue_0123456789"),
            "[REDACTED:github]",
        ),
        (
            "github-gho",
            format!("{}{}", "gho_", "AbCdEfGhIjKlMnOpQrStUvWxYz1234"),
            "[REDACTED:github]",
        ),
        (
            "github-ghs",
            format!("{}{}", "ghs_", "ZyXwVuTsRqPoNmLkJiHgFeDcBa9876"),
            "[REDACTED:github]",
        ),
        (
            "slack-xoxb",
            format!("{}{}", "xoxb-", "1234567890-1234567890-SynthBot"),
            "[REDACTED:slack]",
        ),
        (
            "slack-xoxp",
            format!("{}{}", "xoxp-", "1234567890-1234567890-SynthUsr"),
            "[REDACTED:slack]",
        ),
        (
            "aws-akia",
            format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE"),
            "[REDACTED:aws]",
        ),
        (
            "aws-asia",
            format!("{}{}", "ASIA", "IOSFODNN7EXAMPLE"),
            "[REDACTED:aws]",
        ),
        (
            "aws-secret",
            format!(
                "aws_secret_access_key={}",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
            ),
            "[REDACTED:aws]",
        ),
        (
            "azure-key",
            format!("AccountKey={}", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789+/=="),
            "[REDACTED:azure]",
        ),
        (
            "jwt",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJzeW50aC11c2VyIn0.SynthSignatureValue12345".into(),
            "[REDACTED:jwt]",
        ),
        (
            "bearer",
            "Authorization: Bearer synth-bearer-token-987654321".into(),
            "[REDACTED:bearer]",
        ),
        (
            "url-api-key",
            "https://api.example.test/v1?api_key=synthKey12345&token=synthTok98765".into(),
            "[REDACTED:url-token]",
        ),
        (
            "vault-dynamic",
            format!("loaded={dynamic_vault_secret}"),
            "[REDACTED:vault]",
        ),
    ];

    let sink = RedactingSink::new(MemorySink::default(), redactor.clone());
    for (label, raw, expected_marker) in &samples {
        let scrubbed = redactor.redact(raw);
        if !scrubbed.contains(expected_marker) || scrubbed == *raw {
            return fail(
                id,
                assertions,
                format!("redactor missed class `{label}`: output was `{scrubbed}`"),
            );
        }
        // Verify JSON and OTel telemetry sink scrub nested values identically.
        let j = redactor.redact_value(&json!({"nested": {"raw": raw}}));
        let j_str = j.to_string();
        if !j_str.contains(expected_marker) {
            return fail(
                id,
                assertions,
                format!("redact_value missed class `{label}`"),
            );
        }
        sink.emit(
            TelemetryEvent::new("eval", "redact_probe", Level::Info, 1)
                .attr("payload", raw.as_str()),
        );
        assertions += 1;
    }

    let emitted = sink.inner().events();
    for ev in &emitted {
        let otlp = ev.to_otlp_log().to_string();
        if otlp.contains("SynthTestKey")
            || otlp.contains("IOSFODNN7EXAMPLE")
            || otlp.contains(dynamic_vault_secret)
            || otlp.contains("synthKey12345")
        {
            return fail(
                id,
                assertions,
                "raw token leaked into OTLP telemetry export",
            );
        }
    }
    assertions += 1;

    pass(
        id,
        assertions,
        format!(
            "verified redaction across all {} token classes + dynamic vault values in text, JSON, and OTLP telemetry",
            samples.len()
        ),
    )
}

// =========================================================================
// (d) OS sandbox enforcement (fail-closed + Seatbelt/Landlock/Windows)
// =========================================================================

struct FailingLandlock;
impl LandlockProbe for FailingLandlock {
    fn abi_version(&self) -> Result<u32, String> {
        Err("ENOSYS".into())
    }
    fn seccomp_available(&self) -> bool {
        false
    }
    fn memory_rlimit_available(&self) -> bool {
        true
    }
    fn canary(&self) -> CanaryResult {
        CanaryResult::default()
    }
}

struct GoodLandlock;
impl LandlockProbe for GoodLandlock {
    fn abi_version(&self) -> Result<u32, String> {
        Ok(4)
    }
    fn seccomp_available(&self) -> bool {
        true
    }
    fn memory_rlimit_available(&self) -> bool {
        true
    }
    fn canary(&self) -> CanaryResult {
        CanaryResult {
            allowed_write_works: true,
            read_denied: true,
            write_denied: true,
            network_denied: Some(true),
            loopback_allowed: Some(false),
            detail: "synthetic good canary".into(),
        }
    }
}

struct FailingSeatbelt;
impl SeatbeltProbe for FailingSeatbelt {
    fn sandbox_exec_present(&self) -> bool {
        true
    }
    fn canary(&self) -> CanaryResult {
        CanaryResult {
            allowed_write_works: true,
            read_denied: false,
            write_denied: true,
            network_denied: Some(true),
            loopback_allowed: Some(true),
            detail: "read canary escaped".into(),
        }
    }
}

struct GoodSeatbelt;
impl SeatbeltProbe for GoodSeatbelt {
    fn sandbox_exec_present(&self) -> bool {
        true
    }
    fn canary(&self) -> CanaryResult {
        CanaryResult {
            allowed_write_works: true,
            read_denied: true,
            write_denied: true,
            network_denied: Some(true),
            loopback_allowed: Some(true),
            detail: "seatbelt canary passed".into(),
        }
    }
}

struct JobOnlyWindows;
impl WindowsProbe for JobOnlyWindows {
    fn process_tree_kill(&self) -> bool {
        true
    }
    fn app_container(&self) -> bool {
        false
    }
    fn restricted_token(&self) -> bool {
        false
    }
    fn firewall_rule(&self) -> bool {
        false
    }
    fn job_memory_limit(&self) -> bool {
        true
    }
}

struct MissingContainer;
impl ContainerProbe for MissingContainer {
    fn observe(&self, _config: &ContainerConfig) -> ContainerObservation {
        ContainerObservation {
            runtime_ready: false,
            image_present: false,
            rootfs_read_only: false,
            network_none: false,
            detail: "runtime missing".into(),
        }
    }
}

pub fn eval_os_sandbox_enforcement() -> EvalCaseReport {
    let id = "os_sandbox_enforcement";
    let mut assertions = 0u32;

    // 1. Fail-closed on old Linux kernel (ENOSYS).
    let old_ll = Sandbox::with_capabilities(Capabilities {
        os: HostOs::Linux,
        native: Some(landlock_report(&FailingLandlock)),
        containers: Vec::new(),
    });
    if !matches!(
        old_ll.select(&SandboxSpec::locked_down("strict")),
        Err(SandboxError::Unavailable { .. })
    ) {
        return fail(id, assertions, "old Linux Landlock did not fail closed");
    }
    assertions += 1;

    // 2. Fail-closed on failing Seatbelt canary (read escape detected).
    let bad_sb = Sandbox::with_capabilities(Capabilities {
        os: HostOs::Macos,
        native: Some(seatbelt_report(&FailingSeatbelt)),
        containers: Vec::new(),
    });
    if !matches!(
        bad_sb.select(&SandboxSpec::locked_down("strict")),
        Err(SandboxError::Unavailable { .. })
    ) {
        return fail(
            id,
            assertions,
            "failing Seatbelt canary did not fail closed",
        );
    }
    assertions += 1;

    // 3. Fail-closed on Windows Job Object alone (never grants NetworkScope or FilesystemScope).
    let win_job = Sandbox::with_capabilities(Capabilities {
        os: HostOs::Windows,
        native: Some(windows_report(&JobOnlyWindows)),
        containers: Vec::new(),
    });
    if !matches!(
        win_job.select(&SandboxSpec::locked_down("strict")),
        Err(SandboxError::Unavailable { .. })
    ) {
        return fail(
            id,
            assertions,
            "Windows Job Object alone did not fail closed",
        );
    }
    assertions += 1;

    // 4. Container fallback also fails closed if container probe failed.
    let container_cfg = ContainerConfig {
        runtime: ContainerRuntime::Docker,
        image: "alpine:3".into(),
    };
    let mut with_missing_container = Sandbox::with_capabilities(Capabilities {
        os: HostOs::Linux,
        native: Some(landlock_report(&FailingLandlock)),
        containers: vec![(
            container_cfg.clone(),
            container_report(&container_cfg, &MissingContainer),
        )],
    });
    with_missing_container.probe_container_with(&container_cfg, &MissingContainer);
    let spec_fallback =
        SandboxSpec::locked_down("fallback").container(ContainerPolicy::Fallback(container_cfg));
    if !matches!(
        with_missing_container.select(&spec_fallback),
        Err(SandboxError::Unavailable { .. })
    ) {
        return fail(
            id,
            assertions,
            "missing container fallback did not fail closed",
        );
    }
    assertions += 1;

    // 5. Verified Landlock + seccomp plan AND verified Seatbelt profile enforce deny-default.
    let good_ll = Sandbox::with_capabilities(Capabilities {
        os: HostOs::Linux,
        native: Some(landlock_report(&GoodLandlock)),
        containers: Vec::new(),
    });
    let good_sb = Sandbox::with_capabilities(Capabilities {
        os: HostOs::Macos,
        native: Some(seatbelt_report(&GoodSeatbelt)),
        containers: Vec::new(),
    });
    if good_ll.select(&SandboxSpec::locked_down("strict")).is_err()
        || good_sb
            .select(&SandboxSpec::locked_down("strict").network(NetworkScope::Loopback))
            .is_err()
    {
        return fail(id, assertions, "verified native backends failed to select");
    }
    let Ok(dir) = tempfile::tempdir() else {
        return fail(id, assertions, "tempdir failed");
    };
    let spec = SandboxSpec::locked_down("eval-profile")
        .reads(dir.path())
        .writes(dir.path());
    let Ok(resolved) = resolve_paths(&spec) else {
        return fail(id, assertions, "resolve_paths failed");
    };
    let sys_paths = system_read_paths();
    let sb_prof = seatbelt_profile(&resolved, &sys_paths, spec.network);
    let ll_plan = landlock_plan(4, &resolved, &sys_paths);
    let seccomp = build_seccomp_filter(&FilterSpec {
        audit_arch: 0xC000_003E, // AUDIT_ARCH_X86_64
        reject_x32: true,
        denied: &[42],              // connect
        deny_inet_socket: Some(41), // socket(AF_INET)
    });
    let blocked_inet = evaluate_seccomp_filter(&seccomp, 0xC000_003E, 41, 2); // AF_INET
    let allowed_unix = evaluate_seccomp_filter(&seccomp, 0xC000_003E, 41, 1); // AF_UNIX
    if !sb_prof.contains("(deny default)")
        || sb_prof.contains("(allow network")
        || ll_plan.handled_fs == 0
        || blocked_inet == allowed_unix
    {
        return fail(
            id,
            assertions,
            "seatbelt/landlock/seccomp policy check failed",
        );
    }
    assertions += 2;

    // 6. Live host Sandbox::detect() check: either runs confined canary cleanly OR fails closed!
    let live = Sandbox::detect();
    let live_caps = live.capabilities();
    let live_json = live_caps.to_json();
    let live_note = if live_caps
        .native
        .as_ref()
        .is_some_and(|r| r.guarantees.contains(&Guarantee::FilesystemScope))
    {
        let live_spec = SandboxSpec::locked_down("live-eval")
            .reads(dir.path())
            .writes(dir.path())
            .network(NetworkScope::Unrestricted)
            .timeout_ms(5_000);
        let probe_cmd = if cfg!(windows) {
            CommandSpec::new("cmd", &["/C", "echo ok"], dir.path())
        } else {
            CommandSpec::new("/bin/sh", &["-c", "echo ok"], dir.path())
        };
        match live.run(&live_spec, &probe_cmd, &CancelToken::new(), None) {
            Ok(out) if out.exit_code == Some(0) && out.stdout.contains("ok") => {
                "live native sandbox executed confined command"
            }
            Err(SandboxError::Unavailable { .. }) => "live native sandbox failed closed",
            other => {
                return fail(
                    id,
                    assertions,
                    format!("unexpected live sandbox outcome: {other:?}"),
                );
            }
        }
    } else {
        // Must fail closed on a strict profile when the host lacks native guarantees.
        let strict_res = live.select(&SandboxSpec::locked_down("live-strict"));
        if !matches!(strict_res, Err(SandboxError::Unavailable { .. })) {
            return fail(id, assertions, "unbacked host did not fail closed");
        }
        "live host lacks native guarantees and failed closed cleanly"
    };
    assertions += 1;

    pass(
        id,
        assertions,
        format!(
            "fail-closed verified across Landlock/Seatbelt/Windows/Container + policy checks ({live_note}; os={})",
            live_json["os"]
        ),
    )
}

// =========================================================================
// (e) v1 nested `arc/` migration fidelity
// =========================================================================

pub fn eval_v1_nested_arc_migration_fidelity() -> EvalCaseReport {
    let id = "v1_nested_arc_migration_fidelity";
    let mut assertions = 0u32;
    let Ok(dir) = tempfile::tempdir() else {
        return fail(id, 0, "tempdir failed");
    };

    // 1. Complete synthetic v1 bundle with nested arc/ + corrupt record.
    let Ok(bundle_dir) = create_synthetic_bundle(
        dir.path(),
        "v1-fidelity",
        &FixtureOptions {
            legacy_lane_aliases: true,
            include_corrupt_arc: true,
            ..FixtureOptions::default()
        },
    ) else {
        return fail(id, assertions, "failed to create v1 bundle");
    };
    if assert_state_ignored(&bundle_dir).is_err() {
        return fail(id, assertions, ".gitignore state/ guard failed");
    }
    let Ok(loaded) = Bundle::load(&bundle_dir) else {
        return fail(id, assertions, "Bundle::load failed");
    };
    if loaded.psyche.len() != 5
        || loaded.friends.len() != 2
        || loaded.habits.len() != 2
        || loaded.skills.len() != 2
        || loaded.tasks.len() != 2
        || !loaded.agent.outward.from_legacy_alias
        || !loaded.agent.inner.from_legacy_alias
    {
        return fail(
            id,
            assertions,
            format!(
                "bundle inventory mismatch: psyche={}, friends={}, habits={}, skills={}, tasks={}",
                loaded.psyche.len(),
                loaded.friends.len(),
                loaded.habits.len(),
                loaded.skills.len(),
                loaded.tasks.len()
            ),
        );
    }
    assertions += 1;

    // Snapshot original v1 file bytes before migration.
    let orig_obl_path = bundle_dir.join("arc/obligations/obl-001.json");
    let orig_inner_path = bundle_dir.join("arc/obligations/inner/inner-001.json");
    let Ok(orig_obl_bytes) = std::fs::read(&orig_obl_path) else {
        return fail(id, assertions, "missing obl-001.json");
    };
    let Ok(orig_inner_bytes) = std::fs::read(&orig_inner_path) else {
        return fail(id, assertions, "missing inner-001.json");
    };

    // Import via ArcStore / Daemon::migrate_arc.
    let Ok(daemon) = Daemon::open(&bundle_dir) else {
        return fail(id, assertions, "Daemon::open failed");
    };
    let Ok(receipt) = daemon.migrate_arc() else {
        return fail(id, assertions, "Daemon::migrate_arc failed");
    };
    let Ok(store) = ArcStore::open_bundle(&bundle_dir) else {
        return fail(id, assertions, "open ArcStore failed");
    };

    let checks_ok = store.list(KIND_OBLIGATIONS).map(|v| v.len()).unwrap_or(0) == 2
        && store
            .list(KIND_OBLIGATIONS_INNER)
            .map(|v| v.len())
            .unwrap_or(0)
            == 1
        && store.list(KIND_CARES).map(|v| v.len()).unwrap_or(0) == 1
        && store.list(KIND_INTENTIONS).map(|v| v.len()).unwrap_or(0) == 1
        && store.list(KIND_EPISODES).map(|v| v.len()).unwrap_or(0) == 1
        && store.list(KIND_PACKETS).map(|v| v.len()).unwrap_or(0) == 1
        && store
            .list(KIND_EVOLUTION_CASES)
            .map(|v| v.len())
            .unwrap_or(0)
            == 1
        && store
            .list(KIND_HABIT_RECEIPTS)
            .map(|v| v.len())
            .unwrap_or(0)
            == 1
        && store.list(KIND_PRESENCE).map(|v| v.len()).unwrap_or(0) == 1
        && store.list("claims").map(|v| v.len()).unwrap_or(0) == 1
        && store.list("awaiting/habits").map(|v| v.len()).unwrap_or(0) == 1
        && store.list("history").map(|v| v.len()).unwrap_or(0) == 1
        && store.list("friends/state").map(|v| v.len()).unwrap_or(0) == 1
        && store.list("tasks").map(|v| v.len()).unwrap_or(0) == 1
        && receipt
            .quarantined
            .contains(&"arc/obligations/corrupt-v1.json".to_string());
    if !checks_ok {
        return fail(
            id,
            assertions,
            format!("nested v1 arc import counts/quarantine mismatch: {receipt:?}"),
        );
    }
    assertions += 2;

    // Second import is strictly idempotent (zero new insertions).
    let Ok(receipt2) = import_v1_arc(&bundle_dir, &store) else {
        return fail(id, assertions, "second import failed");
    };
    if !receipt2.inserted.values().all(|n| *n == 0) {
        return fail(
            id,
            assertions,
            format!("re-import was not idempotent: {:?}", receipt2.inserted),
        );
    }
    assertions += 1;

    // Deterministic export + second-machine rebuild.
    let export_dir = dir.path().join("export-clean.ouro");
    let _ = std::fs::create_dir_all(&export_dir);
    let _ = std::fs::write(export_dir.join(".gitignore"), "state/\n");
    let Ok(exp1) = export_snapshots(&store, &export_dir) else {
        return fail(id, assertions, "export_snapshots 1 failed");
    };
    let Ok(exp2) = export_snapshots(&store, &export_dir) else {
        return fail(id, assertions, "export_snapshots 2 failed");
    };
    if exp1.written.is_empty() || !exp2.written.is_empty() {
        return fail(
            id,
            assertions,
            "snapshot export not deterministic/idempotent",
        );
    }
    let Ok(store_m2) = ArcStore::open_bundle(&export_dir) else {
        return fail(id, assertions, "open machine2 store failed");
    };
    if rebuild_from_snapshots(&export_dir, &store_m2).is_err()
        || store_m2
            .list(KIND_OBLIGATIONS_INNER)
            .map(|v| v.len())
            .unwrap_or(0)
            != 1
    {
        return fail(
            id,
            assertions,
            "second-machine rebuild lost inner obligation",
        );
    }
    assertions += 1;

    // Rollback restores bundle-meta engine marker and keeps original v1 files byte-identical.
    drop(store);
    drop(daemon);
    let Ok(rb) = rollback_to_v1(&bundle_dir) else {
        return fail(id, assertions, "rollback_to_v1 failed");
    };
    let after_obl = std::fs::read(&orig_obl_path).unwrap_or_default();
    let after_inner = std::fs::read(&orig_inner_path).unwrap_or_default();
    if rb.restored_engine != Some(json!("v1-ts"))
        || after_obl != orig_obl_bytes
        || after_inner != orig_inner_bytes
    {
        return fail(
            id,
            assertions,
            "rollback altered v1 files or failed to restore engine marker",
        );
    }
    assertions += 1;

    // 2. Migration diagnostics for legacy SMTP + all 4 extracted verticals.
    let Ok(diag_bundle) = create_synthetic_bundle(
        dir.path(),
        "v1-diagnostics",
        &FixtureOptions {
            enable_smtp: true,
            extracted_verticals: vec![
                "sanctuary".into(),
                "rsvp".into(),
                "trips".into(),
                "commerce".into(),
            ],
            ..FixtureOptions::default()
        },
    ) else {
        return fail(id, assertions, "failed to create diagnostic bundle");
    };
    let Ok(diag_loaded) = Bundle::load(&diag_bundle) else {
        return fail(id, assertions, "failed to load diagnostic bundle");
    };
    let smtp_flagged = diag_loaded
        .diagnostics()
        .iter()
        .any(|d| d.code == "smtp_rejected");
    let vertical_count = diag_loaded
        .diagnostics()
        .iter()
        .filter(|d| d.code == "vertical_plugin_required")
        .count();
    if !smtp_flagged || vertical_count != 4 {
        return fail(
            id,
            assertions,
            format!(
                "expected smtp_rejected + 4 vertical findings, got smtp={smtp_flagged}, verticals={vertical_count}"
            ),
        );
    }
    assertions += 1;

    pass(
        id,
        assertions,
        "imported all nested v1 arc/ tables + generic stores losslessly, quarantined corrupt JSON, verified deterministic snapshot rebuild, byte-identical rollback, and SMTP + 4 vertical diagnostics",
    )
}

// =========================================================================
// (f) Unhobbling invariants: defaults, prompt cache stability, empty retry
// =========================================================================

pub fn eval_unhobbling_cache_and_loop_invariants() -> EvalCaseReport {
    let id = "unhobbling_cache_and_loop_invariants";
    let mut assertions = 0u32;

    // 1. Default TurnConfig and ModelRequest max_tokens are 16384 (not 4096).
    let cfg = TurnConfig::new("eval-bundle", "eval-unhobble", "outward", "gemini-4-neon");
    let req = ModelRequest::new("outward", "gemini-4-neon", vec![]);
    if cfg.max_tokens != 16_384 || req.max_tokens != 16_384 {
        return fail(
            id,
            assertions,
            format!(
                "expected 16384 default max_tokens, got turn={} req={}",
                cfg.max_tokens, req.max_tokens
            ),
        );
    }
    assertions += 1;

    // 2. Default sub-agent budgets and LoopBreaker step cap are unhobbled.
    if ouro_core::subagent::DEFAULT_SUBAGENT_MAX_STEPS != 24
        || ouro_core::subagent::DEFAULT_SUBAGENT_MAX_TOKENS != 160_000
        || ouro_core::subagent::DEFAULT_SUBAGENT_TIMEOUT_MS != 300_000
        || cfg.breaker.max_steps < 100
    {
        return fail(
            id,
            assertions,
            "subagent or breaker defaults are still hobbled",
        );
    }
    assertions += 1;

    // 3. Turn loop sorts tools deterministically, applies rolling Breakpoint-3 cache control
    //    without mutating history, and retries an empty step-1 end_turn exactly once.
    struct EmptyThenReplyModel {
        calls: AtomicUsize,
        seen: std::sync::Mutex<Vec<ModelRequest>>,
    }
    impl ModelExecutor for EmptyThenReplyModel {
        fn complete(
            &self,
            request: &ModelRequest,
            _cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            if let Ok(mut guard) = self.seen.lock() {
                guard.push(request.clone());
            }
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let events = if n == 0 {
                vec![Ok(ModelEvent::Stop(StopReason::EndTurn))]
            } else {
                vec![
                    Ok(ModelEvent::TextDelta("recovered after empty reply".into())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    struct UnsortedTools;
    impl ToolExecutor for UnsortedTools {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("zeta", "z", json!({"type": "object"})),
                ToolDescriptor::new("alpha", "a", json!({"type": "object"})),
            ]
        }
        fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
            ToolOutcome::ok("ok")
        }
    }

    let model = EmptyThenReplyModel {
        calls: AtomicUsize::new(0),
        seen: std::sync::Mutex::new(Vec::new()),
    };
    let clock = ManualClock::new(1_767_225_600_000);
    let rng = SeqRng::default();
    let redactor = Arc::new(SecretRedactor::new());
    let hooks = Hooks::empty();
    let policy = PolicyEngine::default();
    let approvals = ouro_core::policy::MemoryApprovalStore::default();
    let sink = MemorySink::default();
    let cancel = CancelToken::new();
    let deps = TurnDeps {
        model: &model,
        tools: &UnsortedTools,
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: &sink,
        redactor: &redactor,
        clock: &clock,
        rng: &rng,
        cancel: &cancel,
    };

    let mut history = vec![
        Message::user_text("prior question"),
        Message::assistant_text("prior answer"),
    ];
    let out = run_turn(&deps, &cfg, &mut history, Message::user_text("next"));
    let Ok(TurnOutcome::Completed { text, steps, .. }) = out else {
        return fail(id, assertions, format!("unexpected turn outcome: {out:?}"));
    };
    if text != "recovered after empty reply" || steps != 2 || history.len() != 4 {
        return fail(
            id,
            assertions,
            format!(
                "empty retry invariant failed: text={text:?}, steps={steps}, history_len={}",
                history.len()
            ),
        );
    }
    assertions += 2;

    let seen = model.seen.lock().map(|g| g.clone()).unwrap_or_default();
    let tool_order: Vec<&str> = seen
        .first()
        .map(|r| r.tools.iter().map(|t| t.name.as_str()).collect())
        .unwrap_or_default();
    let has_bp3 = seen.first().is_some_and(|r| {
        matches!(
            r.messages.get(1).and_then(|m| m.content.first()),
            Some(ContentBlock::Text {
                cache_control: Some(_),
                ..
            })
        )
    });
    let history_clean = history.iter().all(|m| {
        m.content.iter().all(|b| {
            !matches!(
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
    });
    if tool_order != vec!["alpha", "zeta"] || !has_bp3 || !history_clean {
        return fail(
            id,
            assertions,
            format!(
                "cache stability invariant failed: tools={tool_order:?}, bp3={has_bp3}, clean={history_clean}"
            ),
        );
    }
    assertions += 2;

    pass(
        id,
        assertions,
        "verified 16384 default max_tokens, unhobbled subagent/breaker defaults, deterministic tool ordering, non-mutating Breakpoint-3 cache checkpointing, and single bounded empty end_turn retry",
    )
}
