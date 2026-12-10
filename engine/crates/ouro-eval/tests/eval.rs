#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::ArcStore;
use ouro_eval::bench::{parse_linux_vm_rss_bytes, read_process_rss_bytes};
use ouro_eval::evals::{
    eval_compaction_before_trim_vs_trim_only, eval_compaction_fidelity_and_continuity_retention,
    eval_digest_bound_approval_tamper_rejection, eval_os_sandbox_enforcement,
    eval_prompt_cache_prefix_stability_across_turns,
    eval_secret_redaction_adversarial_tool_outputs, eval_secret_redaction_all_token_classes,
    eval_subagent_budget_pacing_and_loop_breaker_resilience,
    eval_trust_tier_isolation_and_anti_spoofing_matrix, eval_unhobbling_cache_and_loop_invariants,
    eval_v1_nested_arc_migration_fidelity, run_all_evals,
};
use ouro_eval::fixtures::{FixtureOptions, create_synthetic_bundle};
use ouro_eval::telemetry::{
    CountsOnlyLedger, FailureDomain, FailureSignature, HealingAction, HealingPolicy,
    SCHEMA_VERSION, SignatureError,
};

#[test]
fn eval_a_compaction_before_trim_vs_trim_only() {
    let r = eval_compaction_before_trim_vs_trim_only();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 5);
}

#[test]
fn eval_b_digest_bound_approval_tamper_rejection() {
    let r = eval_digest_bound_approval_tamper_rejection();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 6);
}

#[test]
fn eval_c_secret_redaction_all_token_classes() {
    let r = eval_secret_redaction_all_token_classes();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 17);
}

#[test]
fn eval_d_os_sandbox_enforcement() {
    let r = eval_os_sandbox_enforcement();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 7);
}

#[test]
fn eval_e_v1_nested_arc_migration_fidelity() {
    let r = eval_v1_nested_arc_migration_fidelity();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 7);
}

#[test]
fn eval_f_unhobbling_cache_and_loop_invariants() {
    let r = eval_unhobbling_cache_and_loop_invariants();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 6);
}

#[test]
fn eval_g_prompt_cache_prefix_stability_across_turns() {
    let r = eval_prompt_cache_prefix_stability_across_turns();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 11);
}

#[test]
fn eval_h_trust_tier_isolation_and_anti_spoofing_matrix() {
    let r = eval_trust_tier_isolation_and_anti_spoofing_matrix();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 13);
}

#[test]
fn eval_i_subagent_budget_pacing_and_loop_breaker_resilience() {
    let r = eval_subagent_budget_pacing_and_loop_breaker_resilience();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 9);
}

#[test]
fn eval_j_secret_redaction_adversarial_tool_outputs() {
    let r = eval_secret_redaction_adversarial_tool_outputs();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 7);
}

#[test]
fn eval_k_compaction_fidelity_and_continuity_retention() {
    let r = eval_compaction_fidelity_and_continuity_retention();
    assert!(r.passed, "{}: {}", r.id, r.detail);
    assert!(r.assertions >= 9);
}

#[test]
fn full_eval_suite_passes_and_serializes_cleanly() {
    let suite = run_all_evals();
    assert!(suite.passed, "failed cases: {:?}", suite.cases);
    assert_eq!(suite.cases.len(), 11);
    let json = serde_json::to_string(&suite).unwrap();
    assert!(json.contains("ouro.eval.suite.v1"));
}

#[test]
fn synthetic_bundle_fixture_has_complete_layout_and_zero_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let root =
        create_synthetic_bundle(dir.path(), "clean-synth", &FixtureOptions::default()).unwrap();
    let redactor = ouro_core::redact::SecretRedactor::new();
    let agent_text = std::fs::read_to_string(root.join("agent.json")).unwrap();
    assert_eq!(redactor.redact(&agent_text), agent_text);
    assert!(root.join("psyche/SOUL.md").is_file());
    assert!(root.join("friends/friend-alex.json").is_file());
    assert!(root.join("habits/morning-brief.md").is_file());
    assert!(root.join("skills/research-notes/SKILL.md").is_file());
    assert!(root.join("tasks/one-shot/triage-backlog.md").is_file());
    assert!(root.join("arc/obligations/inner/inner-001.json").is_file());
}

#[test]
fn counts_only_telemetry_rejects_message_text_pii_and_secrets() {
    // Rejects freeform message text / whitespace.
    assert!(matches!(
        FailureSignature::new(FailureDomain::Provider, "user said hello world", None),
        Err(SignatureError::ForbiddenCharacters(_))
    ));
    // Rejects emails / PII.
    assert!(matches!(
        FailureSignature::new(FailureDomain::Sense, "person@example.com", None),
        Err(SignatureError::ForbiddenCharacters(_))
    ));
    // Rejects URL query / paths.
    assert!(matches!(
        FailureSignature::new(FailureDomain::Tool, "api?token=abc", None),
        Err(SignatureError::ForbiddenCharacters(_))
    ));
    // Rejects secret patterns even when slug-shaped.
    let fake_anth = format!("{}{}", "sk-ant-", "lowercase12345678");
    assert!(matches!(
        FailureSignature::new(FailureDomain::Provider, &fake_anth, None),
        Err(SignatureError::SecretDetected)
    ));
    // Rejects oversized strings.
    let too_long = "a".repeat(65);
    assert!(matches!(
        FailureSignature::new(FailureDomain::Provider, &too_long, None),
        Err(SignatureError::InvalidLength(_))
    ));
}

#[test]
fn counts_only_telemetry_healing_triggers_backoff_breaker_and_doctor_with_sqlite_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let sig = FailureSignature::new(FailureDomain::Provider, "http_429", Some("chat")).unwrap();
    let policy = HealingPolicy {
        window_ms: 60_000,
        backoff_threshold: 2,
        breaker_threshold: 4,
        doctor_threshold: 6,
        base_backoff_ms: 1_000,
        breaker_cooldown_ms: 30_000,
    };
    let mut ledger = CountsOnlyLedger::new(policy);

    assert_eq!(
        ledger.record(&sig, 1_000, Some(&store)).unwrap(),
        HealingAction::Healthy
    );
    assert!(matches!(
        ledger.record(&sig, 2_000, Some(&store)).unwrap(),
        HealingAction::EngageBackoff {
            retry_after_ms: 1_000,
            ..
        }
    ));
    assert!(matches!(
        ledger.record(&sig, 3_000, Some(&store)).unwrap(),
        HealingAction::EngageBackoff {
            retry_after_ms: 2_000,
            ..
        }
    ));
    assert!(matches!(
        ledger.record(&sig, 4_000, Some(&store)).unwrap(),
        HealingAction::OpenCircuitBreaker {
            domain: FailureDomain::Provider,
            ..
        }
    ));
    let _ = ledger.record(&sig, 5_000, Some(&store)).unwrap();
    assert!(matches!(
        ledger.record(&sig, 6_000, Some(&store)).unwrap(),
        HealingAction::SuggestDoctorRepair { repair_code, .. } if repair_code == "check_provider_quota"
    ));

    // Verified persisted counter in ArcStore matches exact count (6) with zero content.
    assert_eq!(store.counter(&sig.counter_key()).unwrap(), 6);

    let export = ledger.export(6_000);
    assert_eq!(export.schema, SCHEMA_VERSION);
    assert!(!export.contains_message_text);
    assert!(!export.contains_pii);
    assert!(!export.contains_secrets);
    assert_eq!(export.buckets.len(), 1);
    assert_eq!(export.buckets[0].total_count, 6);

    // Window rollover resets rolling window_count while retaining total_count.
    assert_eq!(
        ledger.record(&sig, 100_000, Some(&store)).unwrap(),
        HealingAction::Healthy
    );
    assert_eq!(ledger.evaluate(&sig), HealingAction::Healthy);
}

#[test]
fn rss_parser_and_self_rss_measurement_work_on_current_os() {
    let sample = "Name:\touro-eval\nVmPeak:\t   50000 kB\nVmRSS:\t   12345 kB\nThreads:\t1\n";
    assert_eq!(parse_linux_vm_rss_bytes(sample), Some(12_345 * 1024));

    let self_rss = read_process_rss_bytes(std::process::id()).unwrap();
    assert!(self_rss > 0, "expected non-zero RSS for current process");
}
