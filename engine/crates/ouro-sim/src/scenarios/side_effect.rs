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

struct TurnCounter {
    count: Mutex<usize>,
    cv: Condvar,
}

impl TurnCounter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            count: Mutex::new(0),
            cv: Condvar::new(),
        })
    }

    fn bump(&self) {
        let mut g = self.count.lock().unwrap_or_else(PoisonError::into_inner);
        *g += 1;
        self.cv.notify_all();
    }

    fn count(&self) -> usize {
        *self.count.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_at_least(&self, target: usize) -> bool {
        let deadline = std::time::Instant::now() + WAIT_TIMEOUT;
        let mut g = self.count.lock().unwrap_or_else(PoisonError::into_inner);
        while *g < target {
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
        turn_runs.bump();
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
            .send_inbound(&inbound("idemp-chat", "c1", "owner-1", &k_idemp, "ship it"))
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
        .send_inbound(&inbound("legacy-sms", "c2", "owner-1", &k_unsafe, "notify"))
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
    // again; only the non-idempotent turn (its send parked `unknown`) is replayed.
    let idemp_turn_key = format!("idemp-sense:idemp-chat:{k_idemp}");
    check(
        seed,
        SCENARIO,
        idemp_target.wait_calls(2)
            && wait_turn_completed(&store, &idemp_turn_key)
            && turn_runs.wait_at_least(3)
            && host2.wait_idle(WAIT_TIMEOUT),
        "idempotent recovery retried and non-idempotent recovery settled",
        || "recovery did not complete in time".into(),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        turn_runs.count() == 3,
        "a turn answered through the same-key retry is completed, never run again",
        || format!("turn runs={}", turn_runs.count()),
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

    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}
