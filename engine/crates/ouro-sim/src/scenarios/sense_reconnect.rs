//! Scenario 9: Sense disconnect/reconnect during active conversation queue.
//!
//! Proves:
//! - While an ordered batch of inbound messages is actively draining on a single conversation
//!   queue, injecting an abrupt sense disconnect leaves the in-flight and queued turns safely
//!   journaled in SQLite (`side_effect_journal` / `turn_attempts`) instead of dropping them.
//! - Reconnecting the sense triggers `Host` crash/reconnect recovery (`plan_resends`, `plan_turns`,
//!   `resend` and `replay_recovered`), delivering every pre-disconnect message without loss or duplication
//!   at an idempotent sense target, in strict FIFO arrival order.
//! - Subsequent post-reconnect messages continue appending and delivering in exact order with
//!   every turn reaching `TurnStatus::Completed` and zero `turn_abandoned` alerts.

use crate::prng::SimRng;
use crate::scenarios::{
    ClosureRunner, WAIT_TIMEOUT, check, connect_sense, fail_err, friend, inbound, wait_for_replies,
};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::{ArcStore, TurnStatus};
use ouro_core::exec::{ManualClock, Trust};
use ouro_core::telemetry::NullSink;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::{Capabilities, DeliveryReceipt, OutboundParams, RpcError, SenseHandler, code};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

const SCENARIO: Scenario = Scenario::SenseDisconnectReconnectQueue;

/// Synchronized gate that pauses the turn worker right at `drop_at` until all pre-disconnect
/// messages are journaled and the sense link is severed (zero wall-clock sleeps).
struct DropGate {
    target_text: String,
    state: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Default)]
struct GateState {
    reached: bool,
    released: bool,
}

impl DropGate {
    fn new(target_text: String) -> Arc<Self> {
        Arc::new(Self {
            target_text,
            state: Mutex::new(GateState::default()),
            cv: Condvar::new(),
        })
    }

    fn pause_if_target(&self, text: &str) {
        if text != self.target_text {
            return;
        }
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if g.released {
            return;
        }
        g.reached = true;
        self.cv.notify_all();
        while !g.released {
            g = self.cv.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn wait_reached(&self) -> bool {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !g.reached {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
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

    fn release(&self) {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        g.released = true;
        self.cv.notify_all();
    }
}

/// Idempotent sense target recording unique deliveries in arrival order and allowing injected
/// outbound failure right when the link is severed.
struct OrderedIdempotentTarget {
    fail_outbound: AtomicBool,
    state: Mutex<TargetState>,
    cv: Condvar,
}

#[derive(Default)]
struct TargetState {
    seen_keys: BTreeSet<String>,
    ordered_texts: Vec<String>,
    raw_ok_calls: usize,
}

impl OrderedIdempotentTarget {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            fail_outbound: AtomicBool::new(false),
            state: Mutex::new(TargetState::default()),
            cv: Condvar::new(),
        })
    }

    fn set_fail_outbound(&self, fail: bool) {
        self.fail_outbound.store(fail, Ordering::SeqCst);
    }

    fn record(&self, key: String, text: String) -> usize {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        g.raw_ok_calls += 1;
        if g.seen_keys.insert(key) {
            g.ordered_texts.push(text);
            self.cv.notify_all();
        }
        g.raw_ok_calls
    }

    fn delivered_exactly(&self, expected: &[String]) -> bool {
        let g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        g.ordered_texts == expected && g.raw_ok_calls == expected.len()
    }

    fn unique_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ordered_texts
            .len()
    }

    fn raw_ok_calls(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .raw_ok_calls
    }

    fn ordered_texts(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ordered_texts
            .clone()
    }

    fn wait_unique(&self, target: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while g.ordered_texts.len() < target {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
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

impl SenseHandler for OrderedIdempotentTarget {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if self.fail_outbound.load(Ordering::SeqCst) {
            return Err(RpcError::new(
                code::INTERNAL_ERROR,
                "injected link drop during outbound",
            ));
        }
        let call = self.record(params.idempotency_key, params.text);
        Ok(DeliveryReceipt {
            external_message_id: format!("ext-{call}"),
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
}

fn wait_disconnected(host: &Host, sense_id: &str) -> bool {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while host.is_connected(sense_id) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
    true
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
    let clock = Arc::new(ManualClock::new(1_700_700_000_000));

    let n_pre = rng.gen_range(4, 8);
    let n_post = rng.gen_range(2, 5);
    let drop_at = rng.gen_range(0, n_pre - 1);
    let drop_text = format!("seq-{drop_at}");

    let gate = DropGate::new(drop_text);
    let gate_runner = gate.clone();
    let runner = ClosureRunner::new(move |req, _| {
        gate_runner.pause_if_target(&req.text);
        TurnReply::Text(format!("reply:{}", req.text))
    });

    let mut cfg = HostConfig::new("sim-agent", MediaPolicy::new(&dir.path().join("staging")));
    cfg.max_turn_attempts = 5;
    cfg.senses = vec![SenseBinding::new(
        "queue-sense",
        "tok-queue",
        vec![TransportBinding {
            transport: "queue-chat".into(),
            trust_ceiling: Trust::Family,
        }],
        true,
    )];
    let friends = StaticFriends(vec![friend(
        "owner",
        Trust::Family,
        "queue-chat",
        "owner-ext",
    )]);
    let host = Host::new(HostParts {
        config: cfg,
        store: store.clone(),
        friends: Arc::new(friends),
        runner,
        clock,
        telemetry: Arc::new(NullSink),
    });

    let target = OrderedIdempotentTarget::new();
    let c1 = connect_sense(
        &host,
        "queue-sense",
        "tok-queue",
        Capabilities::default(),
        target.clone(),
    );
    check(
        seed,
        SCENARIO,
        c1.wait_connected(WAIT_TIMEOUT),
        "sense connected before queue burst",
        || "timed out waiting for initial handshake".into(),
        &mut checks,
    )?;

    // Enqueue `n_pre` ordered messages onto a single conversation `conv-ordered`.
    let mut all_keys = Vec::with_capacity(n_pre + n_post);
    let mut expected_replies = Vec::with_capacity(n_pre + n_post);
    for i in 0..n_pre {
        let key = format!("q-{seed}-{i}");
        let body = format!("seq-{i}");
        let ack = c1
            .send_inbound(&inbound(
                "queue-chat",
                "conv-ordered",
                "owner-ext",
                &key,
                &body,
            ))
            .map_err(|e| fail_err(seed, SCENARIO, "send pre-disconnect message", e))?;
        check(
            seed,
            SCENARIO,
            ack.accepted && !ack.duplicate,
            "pre-disconnect message accepted and journaled",
            || format!("i={i}, ack={ack:?}"),
            &mut checks,
        )?;
        all_keys.push(format!("queue-sense:queue-chat:{key}"));
        expected_replies.push(format!("reply:{body}"));
    }

    // Wait until turn `drop_at` reaches the drop gate (all prior turns 0..drop_at delivered).
    check(
        seed,
        SCENARIO,
        gate.wait_reached() && target.wait_unique(drop_at, WAIT_TIMEOUT),
        "active conversation queue reached disconnect injection point",
        || {
            format!(
                "drop_at={drop_at}, delivered_so_far={}",
                target.unique_count()
            )
        },
        &mut checks,
    )?;

    // ---- Fault: Sever sense connection right in the middle of the active queue ----
    target.set_fail_outbound(true);
    c1.shutdown();
    faults += 1;
    check(
        seed,
        SCENARIO,
        wait_disconnected(&host, "queue-sense"),
        "host observed sense disconnect",
        || "timed out waiting for host disconnect cleanup".into(),
        &mut checks,
    )?;

    // Release the held turn and let the remaining queued turns fail cleanly onto SQLite recovery.
    gate.release();
    check(
        seed,
        SCENARIO,
        host.wait_idle(WAIT_TIMEOUT),
        "disconnected queue drained safely to idle without dropping journal entries",
        || "host did not settle after disconnect".into(),
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        target.unique_count() == drop_at,
        "disconnect halted outbound delivery at exact drop_at boundary",
        || format!("expected {drop_at}, delivered {}", target.unique_count()),
        &mut checks,
    )?;

    // ---- Recovery: Reconnect sense and verify full ordered recovery of remaining pre-disconnect turns ----
    target.set_fail_outbound(false);
    let c2 = connect_sense(
        &host,
        "queue-sense",
        "tok-queue",
        Capabilities::default(),
        target.clone(),
    );
    check(
        seed,
        SCENARIO,
        c2.wait_connected(WAIT_TIMEOUT),
        "sense reconnected cleanly",
        || "timed out reconnecting sense".into(),
        &mut checks,
    )?;
    let wait_for_queue = |count| {
        wait_for_replies(count, |n, timeout| target.wait_unique(n, timeout))
            && host.wait_idle(WAIT_TIMEOUT)
    };
    check(
        seed,
        SCENARIO,
        wait_for_queue(n_pre) && target.delivered_exactly(&expected_replies),
        "all pre-disconnect queued messages recovered and delivered after reconnect",
        || {
            format!(
                "expected {n_pre}, got {} ({:?}), raw_ok={}, (queued, recovering)={:?}",
                target.unique_count(),
                target.ordered_texts(),
                target.raw_ok_calls(),
                host.idle_counts()
            )
        },
        &mut checks,
    )?;

    // Send `n_post` additional ordered messages after reconnect.
    for i in n_pre..(n_pre + n_post) {
        let key = format!("q-{seed}-{i}");
        let body = format!("seq-{i}");
        let ack = c2
            .send_inbound(&inbound(
                "queue-chat",
                "conv-ordered",
                "owner-ext",
                &key,
                &body,
            ))
            .map_err(|e| fail_err(seed, SCENARIO, "send post-reconnect message", e))?;
        check(
            seed,
            SCENARIO,
            ack.accepted && !ack.duplicate,
            "post-reconnect message accepted",
            || format!("i={i}, ack={ack:?}"),
            &mut checks,
        )?;
        all_keys.push(format!("queue-sense:queue-chat:{key}"));
        expected_replies.push(format!("reply:{body}"));
    }

    check(
        seed,
        SCENARIO,
        wait_for_queue(n_pre + n_post),
        "all post-reconnect messages delivered",
        || format!("expected {}, got {}", n_pre + n_post, target.unique_count()),
        &mut checks,
    )?;

    // Verify exact FIFO ordering, zero lost messages, zero duplicates, all turns Completed, zero abandoned alerts.
    check(
        seed,
        SCENARIO,
        target.delivered_exactly(&expected_replies),
        "ordered FIFO delivery preserved across disconnect/reconnect with zero lost or duplicate messages",
        || {
            format!(
                "expected={expected_replies:?}, actual={:?}, raw_ok={}",
                target.ordered_texts(),
                target.raw_ok_calls()
            )
        },
        &mut checks,
    )?;

    let all_completed = all_keys.iter().all(|k| {
        store
            .turn_attempt(k)
            .ok()
            .flatten()
            .is_some_and(|t| t.status == TurnStatus::Completed)
    });
    let alerts = host.take_alerts();
    check(
        seed,
        SCENARIO,
        all_completed && !alerts.iter().any(|a| a.kind == "turn_abandoned"),
        "every turn settled Completed in SQLite with zero turn_abandoned alerts",
        || format!("all_completed={all_completed}, alerts={alerts:?}"),
        &mut checks,
    )?;

    c2.shutdown();
    host.shutdown();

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
    fn reconnect_requires_every_reply_in_order_even_when_recovery_is_slow() {
        // Seeds 1 and 2 deliver one reply before disconnect and recover four.
        let expected = (0..5).map(|i| format!("reply:seq-{i}")).collect::<Vec<_>>();
        let replay = |arrivals: &[(u64, usize)]| {
            let target = OrderedIdempotentTarget::new();
            target.record("key-0".into(), "reply:seq-0".into());
            let mut arrivals = arrivals.iter().copied();
            let mut now = 0;
            let complete = wait_for_replies(expected.len(), |n, timeout| {
                let deadline = now + timeout.as_secs();
                while target.unique_count() < n {
                    let Some((at, seq)) = arrivals.next() else {
                        return false;
                    };
                    if at > deadline {
                        return false;
                    }
                    now = at;
                    target.record(format!("key-{seq}"), format!("reply:seq-{seq}"));
                }
                true
            });
            complete && target.delivered_exactly(&expected)
        };
        assert!(replay(&[(8, 1), (16, 2), (24, 3), (32, 4)]));
        assert!(replay(&[(11, 1), (22, 2), (33, 3), (44, 4)]));
        assert!(!replay(&[(8, 1), (16, 2), (24, 3)]));
        assert!(!replay(&[(8, 1), (16, 2), (24, 3), (55, 4)]));
        assert!(!replay(&[(8, 1), (16, 3), (24, 2), (32, 4)]));
        assert!(!replay(&[(8, 1), (16, 2), (24, 2), (32, 3), (40, 4)]));
    }
}
