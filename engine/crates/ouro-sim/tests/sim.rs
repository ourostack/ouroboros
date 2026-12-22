#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod host_lost;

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
    assert_eq!(ALL_SCENARIOS.len(), 9);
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
fn sim_provider_429_outage_pause_and_trim_without_the_model() {
    run_for_scenario(Scenario::ProviderOutagePauseTrim);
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

/// A copy's machine goes down mid-run, or the copy is slow but gets on: the other finishes the
/// run within the engine README's bound with one effect, or leaves it be (`host_lost`).
#[test]
fn sim_host_lost_mid_run_is_finished_once_by_another_copy() {
    // 32 seeds: 2997 worker 12-22, each runs about 70 real git pushes and fetches, and 32 cover
    // every mix of lost or slow, one machine or two, and either copy first many times over;
    // guess, not measured.
    let seeds: Vec<u64> = seeds_from_env().into_iter().take(32).collect();
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().min(8));
    let next = std::sync::Mutex::new(seeds.iter().copied());
    let proofs = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    // Taken alone, so the lock is let go before the seed runs.
                    let seed = next.lock().unwrap().next();
                    let Some(seed) = seed else { break };
                    let proof = host_lost::run(seed);
                    proofs.lock().unwrap().push((seed, proof));
                }
            });
        }
    });
    let proofs = proofs.into_inner().unwrap();
    let failed: Vec<&String> = proofs
        .iter()
        .filter_map(|(_, p)| p.as_ref().err())
        .collect();
    assert!(
        failed.is_empty(),
        "{}",
        failed
            .iter()
            .map(|f| f.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let proofs: Vec<&host_lost::Proof> =
        proofs.iter().filter_map(|(_, p)| p.as_ref().ok()).collect();
    let lost = proofs.iter().filter(|p| p.lost).count();
    let shared = proofs.iter().filter(|p| p.same_host).count();
    let finished = proofs.iter().filter_map(|p| p.finished_after_ms).max();
    let taken = proofs.iter().filter_map(|p| p.taken_over_after_ms).min();
    let slow = proofs.iter().filter_map(|p| p.slow_run_ms).max();
    println!(
        "host lost: {} seeds, {lost} lost and {} slow, {shared} on one machine; the slowest \
         finish {finished:?} ms after the loss, the earliest takeover {taken:?} ms after the \
         first copy began, the longest slow run left alone {slow:?} ms",
        proofs.len(),
        proofs.len() - lost
    );
    assert!(
        seeds.len() < 2 || (lost > 0 && lost < proofs.len()),
        "both kinds ran"
    );
}

/// The host-lost checks bite: a takeover that finishes past the bound fails, and so does a run
/// done twice, by two copies that can't read each other's notes.
#[test]
fn sim_host_lost_fails_a_late_finish_and_a_repeated_effect() {
    let late = host_lost::run_with(1, host_lost::Control::LateFinish).unwrap_err();
    assert!(late.contains("past the bound"), "{late}");
    let repeat = host_lost::run_with(2, host_lost::Control::Blind).unwrap_err();
    assert!(repeat.contains("the tool ran 2 time(s)"), "{repeat}");
}
