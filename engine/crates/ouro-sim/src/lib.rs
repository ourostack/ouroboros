//! `ouro-sim`: deterministic seeded fault-injection simulator for Ouroboros v2 (RFC 0001 §7).
//!
//! Every scenario drives the real core crates (`ouro-core`, `ouro-arc`, `ouro-mind`,
//! `ouro-sense-sdk`, `ouro-sense-host`) under injected clocks, deterministic PRNG seeds,
//! simulated mid-write/mid-send crashes, 100% provider 429 outages, notice storms,
//! adversarial plugin spoofing, and concurrent turn/sub-agent budget stress.
//!
//! Every failure prints its exact single-seed replay command:
//! `OURO_SIM_SEED=<seed> cargo test -p ouro-sim -- --nocapture`.
//!
//! One more runs only as this crate's test (`tests/host_lost`): an agent's copy whose machine
//! goes down mid-run, taken over by another copy. It drives `ouro-daemon`, which this library may
//! not depend on.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod prng;
pub mod scenarios;

use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::{Arc, Mutex};

pub const DEFAULT_SEEDS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    SqliteWalCrashRecovery,
    SideEffectCrashReconcile,
    ProviderOutagePauseTrim,
    NoticeStormDedupBackoff,
    TrustCeilingAdversarialSpoofing,
    ConcurrentTurnsSubagentBudgets,
    ApprovalCrashRestartReplay,
    ProviderFailoverMultiLane,
    SenseDisconnectReconnectQueue,
}

pub const ALL_SCENARIOS: [Scenario; 9] = [
    Scenario::SqliteWalCrashRecovery,
    Scenario::SideEffectCrashReconcile,
    Scenario::ProviderOutagePauseTrim,
    Scenario::NoticeStormDedupBackoff,
    Scenario::TrustCeilingAdversarialSpoofing,
    Scenario::ConcurrentTurnsSubagentBudgets,
    Scenario::ApprovalCrashRestartReplay,
    Scenario::ProviderFailoverMultiLane,
    Scenario::SenseDisconnectReconnectQueue,
];

impl Scenario {
    pub fn as_str(self) -> &'static str {
        match self {
            Scenario::SqliteWalCrashRecovery => "sqlite_wal_crash_recovery",
            Scenario::SideEffectCrashReconcile => "side_effect_crash_reconcile",
            Scenario::ProviderOutagePauseTrim => "provider_outage_pause_trim",
            Scenario::NoticeStormDedupBackoff => "notice_storm_dedup_backoff",
            Scenario::TrustCeilingAdversarialSpoofing => "trust_ceiling_adversarial_spoofing",
            Scenario::ConcurrentTurnsSubagentBudgets => "concurrent_turns_subagent_budgets",
            Scenario::ApprovalCrashRestartReplay => "approval_crash_restart_replay",
            Scenario::ProviderFailoverMultiLane => "provider_failover_multi_lane",
            Scenario::SenseDisconnectReconnectQueue => "sense_disconnect_reconnect_queue",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        ALL_SCENARIOS
            .iter()
            .copied()
            .find(|s| s.as_str() == name.trim())
    }
}

/// Exact command printed whenever a seed fails an invariant.
pub fn replay_command(seed: u64) -> String {
    format!("OURO_SIM_SEED={seed} cargo test -p ouro-sim -- --nocapture")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimFailure {
    pub seed: u64,
    pub scenario: String,
    pub invariant: String,
    pub detail: String,
    pub replay: String,
}

impl SimFailure {
    pub fn new(
        seed: u64,
        scenario: Scenario,
        invariant: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            seed,
            scenario: scenario.as_str().into(),
            invariant: invariant.into(),
            detail: detail.into(),
            replay: replay_command(seed),
        }
    }
}

impl fmt::Display for SimFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "simulation failure [scenario={}, seed={}]: {} — {}\nreplay: {}",
            self.scenario, self.seed, self.invariant, self.detail, self.replay
        )
    }
}

impl std::error::Error for SimFailure {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioReport {
    pub seed: u64,
    pub scenario: String,
    pub checks_passed: u64,
    pub faults_injected: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixReport {
    pub seeds_run: usize,
    pub scenarios_per_seed: usize,
    pub total_runs: usize,
    pub total_checks: u64,
    pub total_faults_injected: u64,
    pub passed: bool,
    pub failures: Vec<SimFailure>,
}

/// Resolves the seed list for test runs:
/// - `OURO_SIM_SEED=<u64>` replays that exact single seed.
/// - `OURO_SIM_SEEDS=<usize>` runs seeds `1..=count` (default `16`, full matrix `400`).
pub fn seeds_from_env() -> Vec<u64> {
    if let Ok(raw) = std::env::var("OURO_SIM_SEED")
        && let Ok(seed) = raw.trim().parse::<u64>()
    {
        return vec![seed];
    }
    let count = std::env::var("OURO_SIM_SEEDS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_SEEDS);
    (1..=count as u64).collect()
}

pub fn run_scenario(seed: u64, scenario: Scenario) -> Result<ScenarioReport, SimFailure> {
    scenarios::execute(seed, scenario)
}

pub fn run_seed(seed: u64) -> Result<Vec<ScenarioReport>, SimFailure> {
    let mut reports = Vec::with_capacity(ALL_SCENARIOS.len());
    for scenario in ALL_SCENARIOS {
        reports.push(run_scenario(seed, scenario)?);
    }
    Ok(reports)
}

/// Runs the given scenarios across every seed in `seeds`, utilizing available CPU parallelism
/// while keeping every seed's PRNG, clock, and temporary directory 100% isolated.
pub fn run_matrix(seeds: &[u64], scenarios: &[Scenario]) -> MatrixReport {
    let work: Vec<(u64, Scenario)> = seeds
        .iter()
        .copied()
        .flat_map(|seed| scenarios.iter().copied().map(move |sc| (seed, sc)))
        .collect();
    let total_runs = work.len();
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(8)
        .min(total_runs.max(1));

    let queue = Arc::new(Mutex::new(work.into_iter()));
    let reports = Arc::new(Mutex::new(Vec::<ScenarioReport>::with_capacity(total_runs)));
    let failures = Arc::new(Mutex::new(Vec::<SimFailure>::new()));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let reports = Arc::clone(&reports);
            let failures = Arc::clone(&failures);
            scope.spawn(move || {
                loop {
                    let next = {
                        let mut q = queue
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        q.next()
                    };
                    let Some((seed, scenario)) = next else {
                        break;
                    };
                    match run_scenario(seed, scenario) {
                        Ok(r) => reports
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(r),
                        Err(e) => failures
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(e),
                    }
                }
            });
        }
    });

    let reps = reports
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut fails = failures
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    fails.sort_by(|a, b| {
        a.seed
            .cmp(&b.seed)
            .then_with(|| a.scenario.cmp(&b.scenario))
    });

    let total_checks = reps.iter().map(|r| r.checks_passed).sum();
    let total_faults_injected = reps.iter().map(|r| r.faults_injected).sum();
    MatrixReport {
        seeds_run: seeds.len(),
        scenarios_per_seed: scenarios.len(),
        total_runs,
        total_checks,
        total_faults_injected,
        passed: fails.is_empty(),
        failures: fails,
    }
}
