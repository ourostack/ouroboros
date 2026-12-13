//! Scenario 2: Side-effect crash & stop-and-reconcile (RFC 0001 §§6-7).
//!
//! Injects a crash AFTER the `attempted` pre-write mark is durably journaled AND the external
//! side effect has executed on the target, BEFORE the receipt returns to the host — proving:
//! - Idempotent targets retry with the identical idempotency key so the target deduplicates
//!   to exactly 1 external delivery and the host persists the receipt; the turn that answer
//!   belongs to is then complete and never runs the model again.
//! - Non-idempotent targets STOP and surface `outbound_unknown` instead of blindly resending
//!   (strictly 0 duplicate sends!).
//! - Reconcilable targets resolve cleanly via `Found` / `NotFound` / `Inconclusive` and
//!   operator resolution, digest mutations fail with `DigestMismatch`, and duplicate inbound
//!   bursts execute strictly once.
//!
//! Model runs and deliveries are counted apart, per crashed turn ([`RecoveryLedger`]). What
//! recovery does with each turn's inference is pinned by [`RECOVERY`], so a change to it shows
//! up as a deliberate flip of one constant, never as a silently different run count.

use crate::prng::SimRng;
use crate::scenarios::{
    ClosureRunner, WAIT_TIMEOUT, check, connect_sense, fail_err, friend, inbound,
};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::{
    ArcError, ArcStore, AttemptOutcome, OperatorResolution, ReconcileResult, RecoveryDecision,
    SideEffectAttempt, SideEffectStatus, TurnStatus,
};
use ouro_core::exec::{Clock, ManualClock, Trust};
use ouro_core::telemetry::NullSink;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::{Capabilities, DeliveryReceipt, OutboundParams, RpcError, SenseHandler, code};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

const SCENARIO: Scenario = Scenario::SideEffectCrashReconcile;

/// What Part A's two crashed turns say: one answer bound for the idempotent target, one for the
/// non-idempotent target. The turn runner sees these texts, so model runs are counted per turn.
const IDEMP_TEXT: &str = "ship it";
const UNSAFE_TEXT: &str = "notify";

/// What crash recovery does with the inference of a turn whose outbound send was journaled
/// `attempted` before the crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryInference {
    /// Recovery replays the turn, so the model runs a second time; the send is still retried by
    /// key or parked `Unknown`, never resent blindly.
    ReplaysInference,
    /// Recovery completes the turn from its journaled answer without asking the model again.
    ReusesJournaledReply,
}

impl RecoveryInference {
    /// Model runs one crashed turn takes across the crash and recovery.
    pub const fn model_runs(self) -> usize {
        match self {
            Self::ReplaysInference => 2,
            Self::ReusesJournaledReply => 1,
        }
    }
}

/// Recovery behaviour for each of Part A's crashed turns, by the target its answer was bound for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedRecovery {
    /// The idempotent target's turn, whose answer lands through the same-key retry.
    pub idempotent: RecoveryInference,
    /// The non-idempotent target's turn, whose send is parked `Unknown` and never resent.
    pub non_idempotent: RecoveryInference,
}

impl PinnedRecovery {
    /// Model runs Part A observes across both crashed turns.
    pub const fn expected_model_runs(self) -> usize {
        self.idempotent.model_runs() + self.non_idempotent.model_runs()
    }
}

/// The recovery behaviour this scenario pins. An answer that reached its recipient through the
/// same-key retry completes its turn without the model; a turn whose send is parked `Unknown` is
/// replayed, inference included. A change that stops that replay flips `non_idempotent` to
/// [`RecoveryInference::ReusesJournaledReply`]; replaying the idempotent turn fails as a regression.
pub const RECOVERY: PinnedRecovery = PinnedRecovery {
    idempotent: RecoveryInference::ReusesJournaledReply,
    non_idempotent: RecoveryInference::ReplaysInference,
};

/// Part A's accounting once recovery settles: how often the model ran for each crashed turn
/// against how often each target was called and actually delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryLedger {
    /// Model runs for the idempotent target's turn, across the crash and recovery.
    pub idempotent_model_runs: usize,
    /// Model runs for the non-idempotent target's turn, across the crash and recovery.
    pub non_idempotent_model_runs: usize,
    /// Calls the idempotent target received: the crashed send plus same-key retries.
    pub idempotent_target_calls: usize,
    /// Distinct deliveries the idempotent target performed after deduplicating keys.
    pub idempotent_deliveries: usize,
    /// Calls the non-idempotent target received; each one is a delivery.
    pub non_idempotent_deliveries: usize,
}

impl RecoveryLedger {
    /// Model runs across both crashed turns.
    pub fn model_runs(&self) -> usize {
        self.idempotent_model_runs + self.non_idempotent_model_runs
    }

    /// Model runs beyond one per crashed turn: the inference recovery repeated.
    pub fn inference_replays(&self) -> usize {
        self.idempotent_model_runs.saturating_sub(1)
            + self.non_idempotent_model_runs.saturating_sub(1)
    }

    /// Each crashed turn ran the model as `pinned` says; the error names the turn and, when
    /// recovery has improved, the one-line flip.
    pub fn check_inference(&self, pinned: PinnedRecovery) -> Result<(), String> {
        let turns = [
            (
                "idempotent",
                "idempotent",
                self.idempotent_model_runs,
                pinned.idempotent,
            ),
            (
                "non-idempotent",
                "non_idempotent",
                self.non_idempotent_model_runs,
                pinned.non_idempotent,
            ),
        ];
        let mut problems = Vec::new();
        for (turn, field, runs, pin) in turns {
            if runs == pin.model_runs() {
                continue;
            }
            problems.push(match pin {
                RecoveryInference::ReplaysInference if runs == 1 => format!(
                    "recovery no longer re-runs the {turn} turn's inference; set \
                     RECOVERY.{field} to RecoveryInference::ReusesJournaledReply so this \
                     scenario guards it"
                ),
                RecoveryInference::ReusesJournaledReply if runs > 1 => format!(
                    "recovery re-ran the {turn} turn's inference {} extra time(s); it must \
                     complete the turn from its journaled answer",
                    runs - 1
                ),
                _ => format!(
                    "the {turn} turn ran the model {runs} time(s); {pin:?} expects {}",
                    pin.model_runs()
                ),
            });
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(format!("{} ({self})", problems.join("; ")))
        }
    }
}

impl std::fmt::Display for RecoveryLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "idempotent_model_runs={} non_idempotent_model_runs={} inference_replays={} \
             idempotent_target_calls={} idempotent_deliveries={} non_idempotent_deliveries={}",
            self.idempotent_model_runs,
            self.non_idempotent_model_runs,
            self.inference_replays(),
            self.idempotent_target_calls,
            self.idempotent_deliveries,
            self.non_idempotent_deliveries
        )
    }
}

/// External target mock that optionally crashes AFTER performing the external effect,
/// BEFORE returning a receipt to the host.
struct CrashableTarget {
    crash_first: AtomicBool,
    dedup_keys: bool,
    raw_calls: AtomicUsize,
    seen_keys: Mutex<BTreeSet<String>>,
    cv: Condvar,
}

impl CrashableTarget {
    fn new(dedup_keys: bool) -> Arc<Self> {
        Arc::new(Self {
            crash_first: AtomicBool::new(true),
            dedup_keys,
            raw_calls: AtomicUsize::new(0),
            seen_keys: Mutex::new(BTreeSet::new()),
            cv: Condvar::new(),
        })
    }

    fn raw_calls(&self) -> usize {
        self.raw_calls.load(Ordering::SeqCst)
    }

    fn effective_deliveries(&self) -> usize {
        if self.dedup_keys {
            self.seen_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len()
        } else {
            self.raw_calls.load(Ordering::SeqCst)
        }
    }

    fn wait_calls(&self, min: usize) -> bool {
        let deadline = std::time::Instant::now() + WAIT_TIMEOUT;
        let mut g = self
            .seen_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while self.raw_calls.load(Ordering::SeqCst) < min {
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            g = self
                .cv
                .wait_timeout(g, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

impl SenseHandler for CrashableTarget {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        // The external side effect executes FIRST.
        let n = self.raw_calls.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut keys = self
                .seen_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            keys.insert(params.idempotency_key.clone());
            self.cv.notify_all();
        }
        // Then simulate crash / link drop BEFORE the receipt can be returned and persisted!
        if self.crash_first.swap(false, Ordering::SeqCst) {
            return Err(RpcError::new(
                code::INTERNAL_ERROR,
                "injected crash after external effect before receipt",
            ));
        }
        Ok(DeliveryReceipt {
            external_message_id: format!("ext-{n}"),
            delivered_at: 2,
        })
    }
}

/// Every model run the turn runner made, by the turn text it answered.
struct TurnCounter {
    runs: Mutex<Vec<String>>,
    cv: Condvar,
}

impl TurnCounter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            runs: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        })
    }

    fn bump(&self, text: &str) {
        let mut g = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        g.push(text.to_string());
        self.cv.notify_all();
    }

    fn count(&self) -> usize {
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Model runs that answered `text`.
    fn count_for(&self, text: &str) -> usize {
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|t| t.as_str() == text)
            .count()
    }

    fn wait_at_least(&self, target: usize) -> bool {
        let deadline = std::time::Instant::now() + WAIT_TIMEOUT;
        let mut g = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        while g.len() < target {
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            g = self
                .cv
                .wait_timeout(g, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

fn wait_turn_completed(store: &ArcStore, key: &str) -> bool {
    let deadline = std::time::Instant::now() + WAIT_TIMEOUT;
    while std::time::Instant::now() < deadline {
        let status = store.turn_attempt(key).ok().flatten().map(|t| t.status);
        if status == Some(TurnStatus::Completed) {
            return true;
        }
        std::thread::yield_now();
    }
    false
}

fn build_host(
    bundle: &std::path::Path,
    store: ArcStore,
    clock: Arc<ManualClock>,
    turn_runs: Arc<TurnCounter>,
) -> Host {
    let mut cfg = HostConfig::new("sim-agent", MediaPolicy::new(&bundle.join("staging")));
    cfg.senses = vec![
        SenseBinding::new(
            "idemp-sense",
            "tok-idemp",
            vec![TransportBinding {
                transport: "idemp-chat".into(),
                trust_ceiling: Trust::Family,
            }],
            true,
        ),
        SenseBinding::new(
            "unsafe-sense",
            "tok-unsafe",
            vec![TransportBinding {
                transport: "legacy-sms".into(),
                trust_ceiling: Trust::Family,
            }],
            false,
        ),
    ];
    let friends = StaticFriends(vec![
        friend("owner", Trust::Family, "idemp-chat", "owner-1"),
        friend("owner", Trust::Family, "legacy-sms", "owner-1"),
    ]);
    let runner = ClosureRunner::new(move |req, _| {
        turn_runs.bump(&req.text);
        TurnReply::Text(format!("ack: {}", req.text))
    });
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
    run_with_ledger(seed).map(|(report, _)| report)
}

/// Runs the scenario and also returns Part A's [`RecoveryLedger`] (model runs versus deliveries).
pub fn run_with_ledger(seed: u64) -> Result<(ScenarioReport, RecoveryLedger), SimFailure> {
    let mut rng = SimRng::from_seed(SimRng::derive_seed(seed, SCENARIO.as_str()));
    let mut checks = 0u64;
    let mut faults = 0u64;

    let dir = tempfile::tempdir().map_err(|e| fail_err(seed, SCENARIO, "tempdir", e))?;
    let staging = dir.path().join("staging");
    std::fs::create_dir_all(&staging).map_err(|e| fail_err(seed, SCENARIO, "staging dir", e))?;
    let store =
        ArcStore::open_bundle(dir.path()).map_err(|e| fail_err(seed, SCENARIO, "open store", e))?;
    let clock = Arc::new(ManualClock::new(
        1_700_000_000_000 + rng.gen_range_u64(0, 100_000),
    ));
    let turn_runs = TurnCounter::new();

    // ---- Part A: End-to-end Host + Sense crash between `attempted` and receipt ----
    let idemp_target = CrashableTarget::new(true);
    let unsafe_target = CrashableTarget::new(false);

    let host1 = build_host(dir.path(), store.clone(), clock.clone(), turn_runs.clone());
    let c_idemp = connect_sense(
        &host1,
        "idemp-sense",
        "tok-idemp",
        Capabilities::default(),
        idemp_target.clone(),
    );
    let c_unsafe = connect_sense(
        &host1,
        "unsafe-sense",
        "tok-unsafe",
        Capabilities::default(),
        unsafe_target.clone(),
    );
    check(
        seed,
        SCENARIO,
        c_idemp.wait_connected(WAIT_TIMEOUT) && c_unsafe.wait_connected(WAIT_TIMEOUT),
        "senses connected before crash",
        || "timed out waiting for sense handshake".into(),
        &mut checks,
    )?;

    let k_idemp = format!("msg-idemp-{seed}");
    let k_unsafe = format!("msg-unsafe-{seed}");

    // Duplicate inbound burst (10x same idempotency key): only first is fresh.
    let mut fresh_count = 0usize;
    let mut dup_count = 0usize;
    for _ in 0..10 {
        let ack = c_idemp
            .send_inbound(&inbound(
                "idemp-chat",
                "c1",
                "owner-1",
                &k_idemp,
                IDEMP_TEXT,
            ))
            .map_err(|e| fail_err(seed, SCENARIO, "send idemp inbound", e))?;
        if ack.duplicate {
            dup_count += 1;
        } else {
            fresh_count += 1;
        }
    }
    check(
        seed,
        SCENARIO,
        fresh_count == 1 && dup_count == 9,
        "duplicate inbound burst deduplicated at intake",
        || format!("fresh={fresh_count}, dup={dup_count}"),
        &mut checks,
    )?;

    c_unsafe
        .send_inbound(&inbound(
            "legacy-sms",
            "c2",
            "owner-1",
            &k_unsafe,
            UNSAFE_TEXT,
        ))
        .map_err(|e| fail_err(seed, SCENARIO, "send unsafe inbound", e))?;

    check(
        seed,
        SCENARIO,
        idemp_target.wait_calls(1) && unsafe_target.wait_calls(1) && host1.wait_idle(WAIT_TIMEOUT),
        "both targets hit crash point after attempted mark",
        || "timed out waiting for initial crashed sends".into(),
        &mut checks,
    )?;
    faults += 2;

    // Crash host1 and disconnect senses before receipts exist.
    c_idemp.shutdown();
    c_unsafe.shutdown();
    host1.shutdown();

    let idemp_out_key = format!("out:idemp-sense:idemp-chat:{k_idemp}:1");
    let unsafe_out_key = format!("out:unsafe-sense:legacy-sms:{k_unsafe}:1");

    let pre_idemp = store
        .get_side_effect(&idemp_out_key)
        .map_err(|e| fail_err(seed, SCENARIO, "read idemp pre-restart", e))?;
    let pre_unsafe = store
        .get_side_effect(&unsafe_out_key)
        .map_err(|e| fail_err(seed, SCENARIO, "read unsafe pre-restart", e))?;
    check(
        seed,
        SCENARIO,
        pre_idemp
            .as_ref()
            .is_some_and(|r| r.status == SideEffectStatus::Attempted && r.receipt.is_none())
            && pre_unsafe
                .as_ref()
                .is_some_and(|r| r.status == SideEffectStatus::Attempted && r.receipt.is_none()),
        "both crashed writes persisted as Attempted without receipt",
        || format!("idemp={pre_idemp:?}, unsafe={pre_unsafe:?}"),
        &mut checks,
    )?;

    // Restart fresh Host over the same ArcStore; reconnect senses so `recover_for` runs!
    clock.advance(5_000);
    let host2 = build_host(dir.path(), store.clone(), clock.clone(), turn_runs.clone());
    let c_idemp2 = connect_sense(
        &host2,
        "idemp-sense",
        "tok-idemp",
        Capabilities::default(),
        idemp_target.clone(),
    );
    let c_unsafe2 = connect_sense(
        &host2,
        "unsafe-sense",
        "tok-unsafe",
        Capabilities::default(),
        unsafe_target.clone(),
    );
    check(
        seed,
        SCENARIO,
        c_idemp2.wait_connected(WAIT_TIMEOUT) && c_unsafe2.wait_connected(WAIT_TIMEOUT),
        "senses reconnected after restart",
        || "timed out reconnecting senses".into(),
        &mut checks,
    )?;

    // Wait for BOTH senses' recovery threads to settle. The idempotent turn's answer lands
    // through the same-key retry, so recovery completes that turn without running the model
    // again; only the non-idempotent turn (its send parked `unknown`) is replayed. The run count
    // comes from `RECOVERY`, so a change to recovery flips one constant, not this barrier.
    let idemp_turn_key = format!("idemp-sense:idemp-chat:{k_idemp}");
    let expected_runs = RECOVERY.expected_model_runs();
    check(
        seed,
        SCENARIO,
        idemp_target.wait_calls(2)
            && wait_turn_completed(&store, &idemp_turn_key)
            && turn_runs.wait_at_least(expected_runs)
            && host2.wait_idle(WAIT_TIMEOUT),
        "idempotent recovery retried and non-idempotent recovery settled",
        || {
            format!(
                "recovery did not settle in time: {} model runs (expected {expected_runs} under \
                 {RECOVERY:?}), idempotent target calls={}",
                turn_runs.count(),
                idemp_target.raw_calls()
            )
        },
        &mut checks,
    )?;
    let ledger = RecoveryLedger {
        idempotent_model_runs: turn_runs.count_for(IDEMP_TEXT),
        non_idempotent_model_runs: turn_runs.count_for(UNSAFE_TEXT),
        idempotent_target_calls: idemp_target.raw_calls(),
        idempotent_deliveries: idemp_target.effective_deliveries(),
        non_idempotent_deliveries: unsafe_target.effective_deliveries(),
    };
    let inference = ledger.check_inference(RECOVERY);
    check(
        seed,
        SCENARIO,
        inference.is_ok() && ledger.model_runs() == turn_runs.count(),
        "each crashed turn ran the model as pinned: a turn answered through the same-key retry is \
         completed, never run again",
        || match &inference {
            Err(e) => e.clone(),
            Ok(()) => format!(
                "{} model runs answered neither crashed turn ({ledger})",
                turn_runs.count().saturating_sub(ledger.model_runs())
            ),
        },
        &mut checks,
    )?;

    // Give the non-idempotent recovery thread deterministic synchronization via wait_idle + alerts check.
    let post_idemp = store
        .get_side_effect(&idemp_out_key)
        .map_err(|e| fail_err(seed, SCENARIO, "read idemp post-restart", e))?;
    let post_unsafe = store
        .get_side_effect(&unsafe_out_key)
        .map_err(|e| fail_err(seed, SCENARIO, "read unsafe post-restart", e))?;

    check(
        seed,
        SCENARIO,
        idemp_target.effective_deliveries() == 1
            && post_idemp
                .as_ref()
                .is_some_and(|r| r.status == SideEffectStatus::Receipt && r.receipt.is_some()),
        "idempotent target deduplicated same-key retry to 1 delivery and persisted receipt",
        || {
            format!(
                "effective_deliveries={}, record={post_idemp:?}",
                idemp_target.effective_deliveries()
            )
        },
        &mut checks,
    )?;

    check(
        seed,
        SCENARIO,
        unsafe_target.effective_deliveries() == 1
            && post_unsafe
                .as_ref()
                .is_some_and(|r| r.status == SideEffectStatus::Unknown),
        "non-idempotent target NEVER blindly resent on restart (strictly 1 delivery, parked Unknown)",
        || {
            format!(
                "unsafe deliveries={}, record={post_unsafe:?}",
                unsafe_target.effective_deliveries()
            )
        },
        &mut checks,
    )?;

    let alerts = host2.take_alerts();
    check(
        seed,
        SCENARIO,
        alerts
            .iter()
            .any(|a| a.kind == "outbound_unknown" && a.key == unsafe_out_key),
        "host surfaced outbound_unknown alert for operator reconciliation",
        || format!("alerts={alerts:?}"),
        &mut checks,
    )?;

    c_idemp2.shutdown();
    c_unsafe2.shutdown();
    host2.shutdown();

    // ---- Part B: Reconcilable side-effects & operator resolution state machine ----
    let mode = rng.gen_range(0, 3);
    let rec_key = format!("api-write-{seed}");
    let rec_digest = format!("sha256-digest-{seed}");
    let started = store
        .begin_side_effect(
            &SideEffectAttempt {
                idempotency_key: &rec_key,
                action: "external.post",
                digest: &rec_digest,
                supports_idempotency: false,
                can_reconcile: true,
            },
            clock.now_ms(),
        )
        .map_err(|e| fail_err(seed, SCENARIO, "begin reconcilable side effect", e))?;
    check(
        seed,
        SCENARIO,
        matches!(started, AttemptOutcome::Started { attempt: 1 }),
        "reconcilable side effect started",
        || format!("got {started:?}"),
        &mut checks,
    )?;

    // Digest mismatch on same key must be rejected immediately.
    let mismatch = store.begin_side_effect(
        &SideEffectAttempt {
            idempotency_key: &rec_key,
            action: "external.post",
            digest: "mutated-digest",
            supports_idempotency: false,
            can_reconcile: true,
        },
        clock.now_ms(),
    );
    faults += 1;
    check(
        seed,
        SCENARIO,
        matches!(mismatch, Err(ArcError::DigestMismatch { .. })),
        "mutated digest rejected on existing idempotency key",
        || format!("got {mismatch:?}"),
        &mut checks,
    )?;

    // Crash before receipt -> recover_side_effects reports NeedsReconcile (never blind retry).
    let recovered = store
        .recover_side_effects(clock.now_ms())
        .map_err(|e| fail_err(seed, SCENARIO, "recover reconcilable", e))?;
    check(
        seed,
        SCENARIO,
        recovered.iter().any(|r| {
            r.idempotency_key == rec_key && r.decision == RecoveryDecision::NeedsReconcile
        }),
        "reconcilable crash returns NeedsReconcile",
        || format!("recovered={recovered:?}"),
        &mut checks,
    )?;

    // Randomized seed path through Found / NotFound->Cleared->Retry / Inconclusive->Operator.
    clock.advance(1_000);
    match mode {
        0 => {
            let st = store
                .reconcile(
                    &rec_key,
                    ReconcileResult::Found(json!({"remote_id": "ok-1"})),
                    clock.now_ms(),
                )
                .map_err(|e| fail_err(seed, SCENARIO, "reconcile found", e))?;
            check(
                seed,
                SCENARIO,
                st == SideEffectStatus::Receipt,
                "reconcile Found transitions to Receipt without resending",
                || format!("got {st:?}"),
                &mut checks,
            )?;
        }
        1 => {
            let st = store
                .reconcile(&rec_key, ReconcileResult::NotFound, clock.now_ms())
                .map_err(|e| fail_err(seed, SCENARIO, "reconcile not found", e))?;
            check(
                seed,
                SCENARIO,
                st == SideEffectStatus::Cleared,
                "reconcile NotFound transitions to Cleared",
                || format!("got {st:?}"),
                &mut checks,
            )?;
            let retry = store
                .begin_side_effect(
                    &SideEffectAttempt {
                        idempotency_key: &rec_key,
                        action: "external.post",
                        digest: &rec_digest,
                        supports_idempotency: false,
                        can_reconcile: true,
                    },
                    clock.now_ms(),
                )
                .map_err(|e| fail_err(seed, SCENARIO, "re-attempt after cleared", e))?;
            check(
                seed,
                SCENARIO,
                matches!(retry, AttemptOutcome::Started { attempt: 2 }),
                "cleared side effect safely re-attempts as attempt 2",
                || format!("got {retry:?}"),
                &mut checks,
            )?;
        }
        _ => {
            let st = store
                .reconcile(&rec_key, ReconcileResult::Inconclusive, clock.now_ms())
                .map_err(|e| fail_err(seed, SCENARIO, "reconcile inconclusive", e))?;
            check(
                seed,
                SCENARIO,
                st == SideEffectStatus::Unknown,
                "reconcile Inconclusive parks as Unknown",
                || format!("got {st:?}"),
                &mut checks,
            )?;
            let op = if rng.gen_bool(1, 2) {
                OperatorResolution::Delivered(json!({"confirmed_by": "operator"}))
            } else {
                OperatorResolution::NotDelivered
            };
            let resolved = store
                .resolve_unknown(&rec_key, op.clone(), clock.now_ms())
                .map_err(|e| fail_err(seed, SCENARIO, "operator resolve unknown", e))?;
            let expected_status = match op {
                OperatorResolution::Delivered(_) => SideEffectStatus::Receipt,
                OperatorResolution::NotDelivered => SideEffectStatus::Cleared,
            };
            check(
                seed,
                SCENARIO,
                resolved == expected_status,
                "operator resolution settles Unknown side effect cleanly",
                || format!("expected {expected_status:?}, got {resolved:?}"),
                &mut checks,
            )?;
        }
    }

    Ok((
        ScenarioReport {
            seed,
            scenario: SCENARIO.as_str().into(),
            checks_passed: checks,
            faults_injected: faults,
        },
        ledger,
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn ledger(idempotent_model_runs: usize, non_idempotent_model_runs: usize) -> RecoveryLedger {
        RecoveryLedger {
            idempotent_model_runs,
            non_idempotent_model_runs,
            idempotent_target_calls: 2,
            idempotent_deliveries: 1,
            non_idempotent_deliveries: 1,
        }
    }

    #[test]
    fn expected_model_runs_follow_the_pinned_behaviour() {
        assert_eq!(RecoveryInference::ReplaysInference.model_runs(), 2);
        assert_eq!(RecoveryInference::ReusesJournaledReply.model_runs(), 1);
        assert_eq!(RECOVERY.expected_model_runs(), 3);
        let replays_both = PinnedRecovery {
            idempotent: RecoveryInference::ReplaysInference,
            non_idempotent: RecoveryInference::ReplaysInference,
        };
        assert_eq!(replays_both.expected_model_runs(), 4);
    }

    #[test]
    fn scenario_reports_the_pinned_ledger() {
        let (report, ledger) = run_with_ledger(7).unwrap();
        assert_eq!(report.scenario, SCENARIO.as_str());
        assert_eq!(
            ledger.idempotent_model_runs,
            RECOVERY.idempotent.model_runs()
        );
        assert_eq!(
            ledger.non_idempotent_model_runs,
            RECOVERY.non_idempotent.model_runs()
        );
        assert_eq!(ledger.idempotent_deliveries, 1);
        assert_eq!(ledger.non_idempotent_deliveries, 1);
        assert_eq!(ledger.check_inference(RECOVERY), Ok(()));
    }

    #[test]
    fn inference_check_names_the_flip_and_the_regression() {
        assert_eq!(ledger(1, 2).check_inference(RECOVERY), Ok(()));
        assert_eq!(ledger(1, 2).model_runs(), 3);
        assert_eq!(ledger(1, 2).inference_replays(), 1);

        let flipped = ledger(1, 1).check_inference(RECOVERY).unwrap_err();
        assert!(
            flipped.contains("RECOVERY.non_idempotent") && flipped.contains("ReusesJournaledReply"),
            "{flipped}"
        );
        let regressed = ledger(2, 2).check_inference(RECOVERY).unwrap_err();
        assert!(
            regressed.contains("re-ran the idempotent turn's inference 1 extra time"),
            "{regressed}"
        );
        assert!(!regressed.contains("non-idempotent"), "{regressed}");
        let odd = ledger(1, 3).check_inference(RECOVERY).unwrap_err();
        assert!(
            odd.contains("the non-idempotent turn ran the model 3 time(s)")
                && odd.contains("expects 2"),
            "{odd}"
        );
        let both = ledger(2, 1).check_inference(RECOVERY).unwrap_err();
        assert!(both.contains("; "), "{both}");
    }

    #[test]
    fn ledger_display_lists_every_metric() {
        let text = ledger(1, 2).to_string();
        for needle in [
            "idempotent_model_runs=1",
            "non_idempotent_model_runs=2",
            "inference_replays=1",
            "idempotent_target_calls=2",
            "idempotent_deliveries=1",
            "non_idempotent_deliveries=1",
        ] {
            assert!(text.contains(needle), "{text}");
        }
    }
}
