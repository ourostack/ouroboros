pub mod approval_crash;
pub mod concurrency_budgets;
pub mod notice_storm;
pub mod presence_long_tool;
pub mod provider_failover;
pub mod provider_outage;
pub mod sense_reconnect;
pub mod side_effect;
pub mod sqlite_wal;
pub mod trust_spoofing;

use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_core::exec::{CancelToken, Trust};
use ouro_core::telemetry::NullSink;
use ouro_sense_host::friends::{ExternalId, FriendRecord};
use ouro_sense_host::host::Host;
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock, DeliveryReceipt, InboundParams, OutboundParams,
    ReconnectPolicy, RpcError, SenseClient, SenseHandler,
};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub fn execute(seed: u64, scenario: Scenario) -> Result<ScenarioReport, SimFailure> {
    match scenario {
        Scenario::SqliteWalCrashRecovery => sqlite_wal::run(seed),
        Scenario::SideEffectCrashReconcile => side_effect::run(seed),
        Scenario::ProviderOutagePauseCompaction => provider_outage::run(seed),
        Scenario::NoticeStormDedupBackoff => notice_storm::run(seed),
        Scenario::TrustCeilingAdversarialSpoofing => trust_spoofing::run(seed),
        Scenario::ConcurrentTurnsSubagentBudgets => concurrency_budgets::run(seed),
        Scenario::ApprovalCrashRestartReplay => approval_crash::run(seed),
        Scenario::ProviderFailoverMultiLane => provider_failover::run(seed),
        Scenario::SenseDisconnectReconnectQueue => sense_reconnect::run(seed),
        Scenario::PresenceDuringLongTool => presence_long_tool::run(seed),
    }
}

pub fn check(
    seed: u64,
    scenario: Scenario,
    cond: bool,
    invariant: &str,
    detail: impl FnOnce() -> String,
    checks: &mut u64,
) -> Result<(), SimFailure> {
    if cond {
        *checks += 1;
        Ok(())
    } else {
        Err(SimFailure::new(seed, scenario, invariant, detail()))
    }
}

pub fn fail_err<E: std::fmt::Display>(
    seed: u64,
    scenario: Scenario,
    invariant: &str,
    err: E,
) -> SimFailure {
    SimFailure::new(seed, scenario, invariant, err.to_string())
}

pub fn friend(id: &str, trust: Trust, transport: &str, ext: &str) -> FriendRecord {
    FriendRecord {
        id: id.into(),
        name: id.into(),
        trust_level: trust,
        external_ids: vec![ExternalId {
            provider: transport.into(),
            external_id: ext.into(),
            tenant_id: None,
        }],
    }
}

pub fn inbound(transport: &str, conv: &str, sender: &str, key: &str, text: &str) -> InboundParams {
    InboundParams {
        idempotency_key: key.into(),
        transport: transport.into(),
        conversation_id: conv.into(),
        thread_id: None,
        sender_external_id: sender.into(),
        sent_at: 1,
        content_blocks: vec![ContentBlock::Text { text: text.into() }],
        attachments: Vec::new(),
        transport_meta: serde_json::Value::Null,
    }
}

/// Event-driven recorder using a `Condvar` (zero wall-clock polling sleeps).
#[derive(Default)]
pub struct SignalRecorder {
    state: Mutex<Recorded>,
    cv: Condvar,
}

#[derive(Default)]
struct Recorded {
    outbound: Vec<OutboundParams>,
    paused: Vec<bool>,
}

impl SignalRecorder {
    pub fn outbound_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .outbound
            .len()
    }

    pub fn texts(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .outbound
            .iter()
            .map(|o| o.text.clone())
            .collect()
    }

    pub fn keys(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .outbound
            .iter()
            .map(|o| o.idempotency_key.clone())
            .collect()
    }

    pub fn paused_events(&self) -> Vec<bool> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .paused
            .clone()
    }

    pub fn wait_outbound(&self, min_count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while guard.outbound.len() < min_count {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            guard = self
                .cv
                .wait_timeout(guard, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    pub fn wait_paused(&self, expected: bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !guard.paused.contains(&expected) {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            guard = self
                .cv
                .wait_timeout(guard, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

impl SenseHandler for SignalRecorder {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let id = format!("ext-{}", guard.outbound.len() + 1);
        guard.outbound.push(params);
        self.cv.notify_all();
        Ok(DeliveryReceipt {
            external_message_id: id,
            delivered_at: 1,
        })
    }

    fn pause(&self, paused: bool) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.paused.push(paused);
        self.cv.notify_all();
    }
}

pub fn connect_sense<H: SenseHandler>(
    host: &Host,
    sense_id: &str,
    token: &str,
    caps: Capabilities,
    handler: Arc<H>,
) -> SenseClient {
    let h = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let h = h.clone();
        std::thread::spawn(move || h.serve_connection(host_end));
        Ok(plugin_end)
    };
    let mut cfg = ClientConfig::new(sense_id, token, caps);
    cfg.reconnect = ReconnectPolicy {
        base: Duration::from_millis(5),
        max: Duration::from_millis(25),
    };
    cfg.request_timeout = Duration::from_secs(15);
    SenseClient::start(cfg, Arc::new(connector), handler, Arc::new(NullSink))
}

type RunFn = dyn Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync;

pub struct ClosureRunner {
    run: Box<RunFn>,
}

impl ClosureRunner {
    pub fn new(
        run: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self { run: Box::new(run) })
    }
}

impl TurnRunner for ClosureRunner {
    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        (self.run)(req, on_delta)
    }

    fn resume(&self, _session_id: &str, _d: &ApprovalDecision, _c: &CancelToken) -> TurnReply {
        TurnReply::Silent
    }
}
