#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_sim::prng::SimRng;
use ouro_sim::{ALL_SCENARIOS, Scenario, replay_command, run_matrix, seeds_from_env};

fn run_for_scenario(scenario: Scenario) {
    let seeds = seeds_from_env();
    let report = run_matrix(&seeds, &[scenario]);
    if !report.passed {
        let mut msg = String::new();
        for f in &report.failures {
            msg.push_str(&format!("{f}\n"));
        }
        panic!(
            "ouro-sim scenario `{}` failed on {}/{} seeds:\n{msg}",
            scenario.as_str(),
            report.failures.len(),
            report.seeds_run
        );
    }
    assert_eq!(report.total_runs, seeds.len());
    assert!(report.total_checks > 0);
    assert!(report.total_faults_injected > 0);
}

#[test]
fn prng_is_purely_deterministic_and_replay_command_is_exact() {
    let mut a = SimRng::from_seed(42);
    let mut b = SimRng::from_seed(42);
    let seq_a: Vec<u64> = (0..64).map(|_| a.next_u64()).collect();
    let seq_b: Vec<u64> = (0..64).map(|_| b.next_u64()).collect();
    assert_eq!(seq_a, seq_b);

    let mut c = SimRng::from_seed(43);
    let seq_c: Vec<u64> = (0..64).map(|_| c.next_u64()).collect();
    assert_ne!(seq_a, seq_c);

    assert_eq!(
        replay_command(1337),
        "OURO_SIM_SEED=1337 cargo test -p ouro-sim -- --nocapture"
    );
    assert_eq!(ALL_SCENARIOS.len(), 10);
}

#[test]
fn sim_sqlite_wal_and_snapshot_crash_recovery() {
    run_for_scenario(Scenario::SqliteWalCrashRecovery);
}

#[test]
fn sim_side_effect_crash_and_stop_and_reconcile() {
    run_for_scenario(Scenario::SideEffectCrashReconcile);
}

#[test]
fn sim_provider_429_outage_pause_and_compaction_fallback() {
    run_for_scenario(Scenario::ProviderOutagePauseCompaction);
}

#[test]
fn sim_notice_storm_dedup_and_backoff() {
    run_for_scenario(Scenario::NoticeStormDedupBackoff);
}

#[test]
fn sim_trust_ceiling_and_adversarial_plugin_spoofing() {
    run_for_scenario(Scenario::TrustCeilingAdversarialSpoofing);
}

#[test]
fn sim_concurrent_turn_locks_and_subagent_budget_isolation() {
    run_for_scenario(Scenario::ConcurrentTurnsSubagentBudgets);
}

#[test]
fn sim_approval_crash_restart_and_duplicate_webhook_replay() {
    run_for_scenario(Scenario::ApprovalCrashRestartReplay);
}

#[test]
fn sim_provider_429_503_outage_failover_across_lanes() {
    run_for_scenario(Scenario::ProviderFailoverMultiLane);
}

#[test]
fn sim_sense_disconnect_reconnect_ordered_queue() {
    run_for_scenario(Scenario::SenseDisconnectReconnectQueue);
}

#[test]
fn sim_a_person_hears_back_while_a_tool_call_blocks_for_minutes() {
    run_for_scenario(Scenario::PresenceDuringLongTool);
}
