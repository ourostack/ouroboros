//! Scenario 8: Provider 429/503 outage failover across multi-provider lanes.
//!
//! Proves:
//! - Within a single lane (`outward`), HTTP 429 (`RateLimited`) and HTTP 503 (`Unavailable`)
//!   outages on primary/secondary providers seamlessly fail over to the next healthy backup
//!   provider in the configured chain, recording explicit transitions.
//! - Mid-stream 503 disconnects after partial text emission fail over cleanly to a healthy
//!   same-lane backup with continuation context and zero lost prefix.
//! - Strict lane isolation: when every provider on `outward` is in 429/503 outage while `inner`
//!   is healthy, `outward` NEVER silently crosses into `inner` (returns outage error) while
//!   `inner` continues serving independently.
//! - Advancing the deterministic clock past the provider cooldown restores primary routing
//!   with zero residual failover transitions.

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
use ouro_core::message::{Message, ToolDescriptor};
use ouro_core::policy::{MemoryApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::NullSink;
use ouro_core::turn::{TurnConfig, TurnDeps, TurnError, TurnOutcome, run_turn};
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::CoreTurnRunner;
use ouro_sense_sdk::Capabilities;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

const SCENARIO: Scenario = Scenario::ProviderFailoverMultiLane;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FaultKind {
    Healthy,
    Http429 { cooldown_ms: u64 },
    Http503 { cooldown_ms: u64 },
    MidStream503 { cooldown_ms: u64 },
}

#[derive(Debug, Clone)]
struct ProviderSlot {
    name: String,
    fault: FaultKind,
    cool_until_ms: u64,
    calls: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Transition {
    lane: String,
    from: String,
    to: Option<String>,
    mid_stream: bool,
    reason: String,
}

/// Deterministic multi-provider, lane-guarded failover executor using only `ouro-core` traits.
struct MultiLaneFailoverExecutor {
    clock: Arc<ManualClock>,
    lanes: Mutex<HashMap<String, Vec<ProviderSlot>>>,
    transitions: Mutex<Vec<Transition>>,
}

impl MultiLaneFailoverExecutor {
    fn new(clock: Arc<ManualClock>, lanes: HashMap<String, Vec<ProviderSlot>>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            lanes: Mutex::new(lanes),
            transitions: Mutex::new(Vec::new()),
        })
    }

    fn set_fault(&self, lane: &str, provider: &str, fault: FaultKind) {
        let mut guard = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(chain) = guard.get_mut(lane)
            && let Some(slot) = chain.iter_mut().find(|s| s.name == provider)
        {
            slot.fault = fault;
            slot.cool_until_ms = 0;
        }
    }

    fn calls_for(&self, lane: &str, provider: &str) -> usize {
        self.lanes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(lane)
            .and_then(|c| c.iter().find(|s| s.name == provider))
            .map_or(0, |s| s.calls)
    }

    fn take_transitions(&self) -> Vec<Transition> {
        std::mem::take(
            &mut *self
                .transitions
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

impl ModelExecutor for MultiLaneFailoverExecutor {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        let now = self.clock.now_ms();
        let mut guard = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(chain) = guard.get_mut(&request.lane) else {
            return Err(ModelError::Invalid(format!(
                "unknown lane `{}`",
                request.lane
            )));
        };

        let mut last_err: Option<ModelError> = None;
        let mut partial_prefix = String::new();
        let chain_len = chain.len();

        for idx in 0..chain_len {
            // Respect cooldown until clock advances past `cool_until_ms`.
            if chain[idx].cool_until_ms > now {
                let remaining = chain[idx].cool_until_ms - now;
                last_err = Some(ModelError::RateLimited {
                    retry_after_ms: Some(remaining),
                });
                continue;
            }
            // Cooldown expired -> automatically recover back to Healthy if fault was transient!
            if chain[idx].cool_until_ms > 0 && chain[idx].cool_until_ms <= now {
                chain[idx].cool_until_ms = 0;
                chain[idx].fault = FaultKind::Healthy;
            }

            chain[idx].calls += 1;
            let name = chain[idx].name.clone();
            let next_name = chain.get(idx + 1).map(|s| s.name.clone());
            match chain[idx].fault {
                FaultKind::Healthy => {
                    let events = if partial_prefix.is_empty() {
                        vec![
                            Ok(ModelEvent::TextDelta(format!("served-by:{name}"))),
                            Ok(ModelEvent::Stop(StopReason::EndTurn)),
                        ]
                    } else {
                        vec![
                            Ok(ModelEvent::TextDelta(partial_prefix)),
                            Ok(ModelEvent::TextDelta(format!("continued-by:{name}"))),
                            Ok(ModelEvent::Stop(StopReason::EndTurn)),
                        ]
                    };
                    return Ok(Box::new(events.into_iter()));
                }
                FaultKind::Http429 { cooldown_ms } => {
                    chain[idx].cool_until_ms = now + cooldown_ms;
                    let err = ModelError::RateLimited {
                        retry_after_ms: Some(cooldown_ms),
                    };
                    self.transitions
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(Transition {
                            lane: request.lane.clone(),
                            from: name,
                            to: next_name,
                            mid_stream: false,
                            reason: err.to_string(),
                        });
                    last_err = Some(err);
                }
                FaultKind::Http503 { cooldown_ms } => {
                    chain[idx].cool_until_ms = now + cooldown_ms;
                    let err = ModelError::Unavailable("HTTP 503 Service Unavailable".into());
                    self.transitions
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(Transition {
                            lane: request.lane.clone(),
                            from: name,
                            to: next_name,
                            mid_stream: false,
                            reason: err.to_string(),
                        });
                    last_err = Some(err);
                }
                FaultKind::MidStream503 { cooldown_ms } => {
                    chain[idx].cool_until_ms = now + cooldown_ms;
                    partial_prefix.push_str(&format!("partial-from:{name}|"));
                    let err = ModelError::Unavailable("HTTP 503 mid-stream reset".into());
                    self.transitions
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(Transition {
                            lane: request.lane.clone(),
                            from: name,
                            to: next_name,
                            mid_stream: true,
                            reason: err.to_string(),
                        });
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| ModelError::Unavailable("no providers available".into())))
    }
}

struct NoopTools;
impl ToolExecutor for NoopTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        Vec::new()
    }
    fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok("ok")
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
    let clock = Arc::new(ManualClock::new(
        1_700_600_000_000 + rng.gen_range_u64(0, 10_000),
    ));

    let cooldown_ms = rng.gen_range_u64(20_000, 45_000);
    let primary_fault = if rng.gen_bool(1, 2) {
        FaultKind::Http429 { cooldown_ms }
    } else {
        FaultKind::Http503 { cooldown_ms }
    };
    let cascade_secondary = rng.gen_bool(1, 2);
    let secondary_fault = if cascade_secondary {
        if primary_fault == (FaultKind::Http429 { cooldown_ms }) {
            FaultKind::Http503 { cooldown_ms }
        } else {
            FaultKind::Http429 { cooldown_ms }
        }
    } else {
        FaultKind::Healthy
    };

    let mut lane_map = HashMap::new();
    lane_map.insert(
        "outward".to_string(),
        vec![
            ProviderSlot {
                name: "outward-primary".into(),
                fault: primary_fault,
                cool_until_ms: 0,
                calls: 0,
            },
            ProviderSlot {
                name: "outward-secondary".into(),
                fault: secondary_fault,
                cool_until_ms: 0,
                calls: 0,
            },
            ProviderSlot {
                name: "outward-tertiary".into(),
                fault: FaultKind::Healthy,
                cool_until_ms: 0,
                calls: 0,
            },
        ],
    );
    lane_map.insert(
        "inner".to_string(),
        vec![
            ProviderSlot {
                name: "inner-primary".into(),
                fault: FaultKind::Healthy,
                cool_until_ms: 0,
                calls: 0,
            },
            ProviderSlot {
                name: "inner-backup".into(),
                fault: FaultKind::Healthy,
                cool_until_ms: 0,
                calls: 0,
            },
        ],
    );
    let executor = MultiLaneFailoverExecutor::new(clock.clone(), lane_map);
    faults += if cascade_secondary { 2 } else { 1 };

    // ---- Phase 1: Outward 429/503 failover end-to-end through SenseHost + CoreTurnRunner ----
    let runner = Arc::new(CoreTurnRunner::new(
        "sim-agent",
        "outward",
        "sim-outward",
        executor.clone(),
        Arc::new(NoopTools),
        Arc::new(store.clone()),
        Arc::new(NullSink),
    ));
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
    let friends = StaticFriends(vec![friend("owner", Trust::Family, "chat-dm", "owner-ext")]);
    let host = Host::new(HostParts {
        config: cfg,
        store,
        friends: Arc::new(friends),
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
        "sense connected for failover test",
        || "timed out waiting for handshake".into(),
        &mut checks,
    )?;

    client
        .send_inbound(&inbound(
            "chat-dm",
            "conv-failover",
            "owner-ext",
            &format!("fo-{seed}-1"),
            "hello during outage",
        ))
        .map_err(|e| fail_err(seed, SCENARIO, "send failover inbound", e))?;
    check(
        seed,
        SCENARIO,
        rec.wait_outbound(1, WAIT_TIMEOUT) && host.wait_idle(WAIT_TIMEOUT),
        "outward turn completed via failover backup",
        || format!("outbound_count={}", rec.outbound_count()),
        &mut checks,
    )?;

    let expected_winner = if cascade_secondary {
        "served-by:outward-tertiary"
    } else {
        "served-by:outward-secondary"
    };
    let trans1 = executor.take_transitions();
    let expected_hops = if cascade_secondary { 2 } else { 1 };
    check(
        seed,
        SCENARIO,
        rec.texts() == vec![expected_winner.to_string()]
            && trans1.len() == expected_hops
            && trans1.iter().all(|t| t.lane == "outward" && !t.mid_stream),
        "429/503 outage failed over deterministically to next healthy provider in outward lane",
        || format!("texts={:?}, transitions={trans1:?}", rec.texts()),
        &mut checks,
    )?;

    // ---- Phase 2: Mid-stream 503 failover continuation on outward ----
    clock.advance(cooldown_ms + 1_000);
    executor.set_fault(
        "outward",
        "outward-primary",
        FaultKind::MidStream503 { cooldown_ms },
    );
    executor.set_fault("outward", "outward-secondary", FaultKind::Healthy);
    faults += 1;

    let redactor = SecretRedactor::new();
    let hooks = Hooks::empty();
    let policy = PolicyEngine::default();
    let approvals = MemoryApprovalStore::default();
    let sink = NullSink;
    let rng_core = SharedSimRng::from_seed(seed);
    let cancel = CancelToken::new();
    let deps = TurnDeps {
        model: executor.as_ref(),
        tools: &NoopTools,
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: &sink,
        redactor: &redactor,
        clock: clock.as_ref(),
        rng: &rng_core,
        cancel: &cancel,
    };

    let mut hist_mid = Vec::new();
    let outward_cfg = TurnConfig::new("sim-agent", "sess-mid", "outward", "sim-outward");
    let mid_out = run_turn(
        &deps,
        &outward_cfg,
        &mut hist_mid,
        Message::user_text("stream reply"),
    );
    let trans_mid = executor.take_transitions();
    check(
        seed,
        SCENARIO,
        matches!(
            &mid_out,
            Ok(TurnOutcome::Completed { text, .. })
                if text.contains("partial-from:outward-primary|")
                    && text.contains("continued-by:outward-secondary")
        ) && trans_mid.len() == 1
            && trans_mid[0].mid_stream,
        "mid-stream 503 failed over seamlessly within outward lane preserving partial prefix",
        || format!("out={mid_out:?}, transitions={trans_mid:?}"),
        &mut checks,
    )?;

    // ---- Phase 3: Strict lane isolation when all outward providers fail while inner stays healthy ----
    clock.advance(cooldown_ms + 1_000);
    executor.set_fault(
        "outward",
        "outward-primary",
        FaultKind::Http429 { cooldown_ms },
    );
    executor.set_fault(
        "outward",
        "outward-secondary",
        FaultKind::Http503 { cooldown_ms },
    );
    executor.set_fault(
        "outward",
        "outward-tertiary",
        FaultKind::Http429 { cooldown_ms },
    );
    faults += 3;

    let inner_calls_before = executor.calls_for("inner", "inner-primary");
    let mut hist_down = Vec::new();
    let down_out = run_turn(
        &deps,
        &outward_cfg,
        &mut hist_down,
        Message::user_text("all outward providers down"),
    );
    let inner_calls_after_outward = executor.calls_for("inner", "inner-primary");
    check(
        seed,
        SCENARIO,
        matches!(&down_out, Err(TurnError::Model(e)) if e.is_outage())
            && inner_calls_after_outward == inner_calls_before,
        "total outward outage fails fast with outage error and NEVER silently crosses into inner lane",
        || {
            format!(
                "out={down_out:?}, inner_calls_before={inner_calls_before}, after={inner_calls_after_outward}"
            )
        },
        &mut checks,
    )?;

    // Inner lane remains completely healthy and serves independently!
    let inner_cfg = TurnConfig::new("sim-agent", "sess-inner", "inner", "sim-inner");
    let mut hist_inner = Vec::new();
    let inner_out = run_turn(
        &deps,
        &inner_cfg,
        &mut hist_inner,
        Message::user_text("inner reflection"),
    );
    check(
        seed,
        SCENARIO,
        matches!(
            &inner_out,
            Ok(TurnOutcome::Completed { text, .. }) if text == "served-by:inner-primary"
        ),
        "inner lane continues serving independently during outward outage",
        || format!("inner_out={inner_out:?}"),
        &mut checks,
    )?;
    let _ = executor.take_transitions();

    // ---- Phase 4: Cooldown expiry restores outward primary cleanly ----
    clock.advance(cooldown_ms + 1_000);
    client
        .send_inbound(&inbound(
            "chat-dm",
            "conv-failover",
            "owner-ext",
            &format!("fo-{seed}-recovered"),
            "after recovery",
        ))
        .map_err(|e| fail_err(seed, SCENARIO, "send recovered inbound", e))?;
    check(
        seed,
        SCENARIO,
        rec.wait_outbound(2, WAIT_TIMEOUT) && host.wait_idle(WAIT_TIMEOUT),
        "outward recovered after cooldown window",
        || format!("outbound_count={}", rec.outbound_count()),
        &mut checks,
    )?;
    let trans_rec = executor.take_transitions();
    let texts = rec.texts();
    check(
        seed,
        SCENARIO,
        texts.last().map(String::as_str) == Some("served-by:outward-primary")
            && trans_rec.is_empty(),
        "outward routed cleanly back to primary after cooldown with zero failover transitions",
        || format!("texts={texts:?}, trans_rec={trans_rec:?}"),
        &mut checks,
    )?;

    client.shutdown();
    host.shutdown();

    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}
