//! Counts-only telemetry healing schema (RFC 0001 §4.9).
//!
//! Signature-only failure counting with ZERO message text, ZERO PII, and ZERO secrets by
//! construction. Drives deterministic backoff, circuit breaking, and `ouro doctor` repair
//! suggestions without spending any model tokens.
//!
//! The runtime self-healing counters `ouro-v2 doctor` and `ouro-v2 status` report (stuck sense
//! turns, outbound sends with no receipt, habits failing repeatedly, and the live senses'
//! rejected webhooks, send failures and refused frames) count here under fixed signatures
//! ([`runtime_signature`]). A doctor repair suggested for one of them names the doctor code
//! itself and the same [`RepairActor`] doctor names, so the suggestion and the diagnostic agree
//! on what to do and who does it.

use ouro_arc::{ArcError, ArcStore};
use ouro_core::redact::SecretRedactor;
use ouro_daemon::nerves::imessage_health::{SelfHealingScorecard, codes};
use ouro_daemon::nerves::sense_checks::codes as sense_codes;
use ouro_mind::RepairActor;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const SCHEMA_VERSION: &str = "ouro.telemetry.counts.v1";
const MAX_SLUG_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureDomain {
    Provider,
    Compaction,
    Sense,
    Sandbox,
    Storage,
    Approval,
    Tool,
    Notice,
    Subagent,
    /// Turns that do not complete.
    Turn,
    /// Habit runs that fail.
    Habit,
}

impl FailureDomain {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureDomain::Provider => "provider",
            FailureDomain::Compaction => "compaction",
            FailureDomain::Sense => "sense",
            FailureDomain::Sandbox => "sandbox",
            FailureDomain::Storage => "storage",
            FailureDomain::Approval => "approval",
            FailureDomain::Tool => "tool",
            FailureDomain::Notice => "notice",
            FailureDomain::Subagent => "subagent",
            FailureDomain::Turn => "turn",
            FailureDomain::Habit => "habit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    #[error("telemetry signature slug `{0}` is empty or exceeds {MAX_SLUG_LEN} chars")]
    InvalidLength(String),
    #[error(
        "telemetry signature slug `{0}` contains forbidden characters (only [a-z0-9._:-] allowed; no whitespace, PII, or message text)"
    )]
    ForbiddenCharacters(String),
    #[error("telemetry signature slug matched secret pattern and was rejected")]
    SecretDetected,
}

fn validate_slug(raw: &str) -> Result<String, SignatureError> {
    if raw.is_empty() || raw.len() > MAX_SLUG_LEN {
        return Err(SignatureError::InvalidLength(raw.into()));
    }
    let bytes = raw.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err(SignatureError::ForbiddenCharacters(raw.into()));
    }
    if !bytes.iter().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-' | b':')
    }) {
        return Err(SignatureError::ForbiddenCharacters(raw.into()));
    }
    // Defense-in-depth: even lowercase secret-looking tokens (sk-ant-..., ghp_..., etc.) are rejected.
    let redactor = SecretRedactor::new();
    if redactor.redact(raw) != raw {
        return Err(SignatureError::SecretDetected);
    }
    Ok(raw.to_string())
}

/// Canonical, content-free failure signature. Never holds freeform errors, messages, or sender IDs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FailureSignature {
    pub domain: FailureDomain,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_class: Option<String>,
}

impl FailureSignature {
    pub fn new(
        domain: FailureDomain,
        code: &str,
        transport_class: Option<&str>,
    ) -> Result<Self, SignatureError> {
        let code = validate_slug(code)?;
        let transport_class = transport_class.map(validate_slug).transpose()?;
        Ok(Self {
            domain,
            code,
            transport_class,
        })
    }

    /// Canonical counter key compatible with `ArcStore::incr_counter`.
    pub fn counter_key(&self) -> String {
        match &self.transport_class {
            Some(tc) => format!("heal:{}:{}:{}", self.domain.as_str(), self.code, tc),
            None => format!("heal:{}:{}", self.domain.as_str(), self.code),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureBucket {
    pub signature: FailureSignature,
    pub total_count: u64,
    pub window_count: u64,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HealingAction {
    Healthy,
    EngageBackoff {
        signature_key: String,
        retry_after_ms: u64,
    },
    OpenCircuitBreaker {
        domain: FailureDomain,
        signature_key: String,
        cooldown_ms: u64,
    },
    SuggestDoctorRepair {
        signature_key: String,
        /// The repair to make: for a runtime self-healing signature, the doctor code whose
        /// diagnostic says how.
        repair_code: String,
        /// Who makes it, spelled as doctor spells it (`agent-runnable`, `human-choice`, ...).
        actor: RepairActor,
    },
}

impl HealingAction {
    /// The counter key the action is about; `None` for `Healthy`.
    pub fn signature_key(&self) -> Option<&str> {
        match self {
            HealingAction::Healthy => None,
            HealingAction::EngageBackoff { signature_key, .. }
            | HealingAction::OpenCircuitBreaker { signature_key, .. }
            | HealingAction::SuggestDoctorRepair { signature_key, .. } => Some(signature_key),
        }
    }
}

/// The doctor codes the runtime self-healing checks raise at `Warning`, and the signature each
/// counts under.
const RUNTIME_SIGNATURES: &[(&str, FailureDomain, Option<&str>)] = &[
    (codes::TURN_STUCK, FailureDomain::Turn, None),
    (codes::OUTBOUND_SEND_UNRESOLVED, FailureDomain::Sense, None),
    (codes::HABIT_FAILING_REPEATEDLY, FailureDomain::Habit, None),
    (
        codes::RUNTIME_STATE_UNREADABLE,
        FailureDomain::Storage,
        None,
    ),
    (
        codes::IMESSAGE_WEBHOOK_REJECTED,
        FailureDomain::Sense,
        Some("imessage"),
    ),
    (
        codes::IMESSAGE_SEND_FAILING,
        FailureDomain::Sense,
        Some("imessage"),
    ),
    (
        codes::IMESSAGE_PUSH_RETRYING,
        FailureDomain::Sense,
        Some("imessage"),
    ),
    (sense_codes::DAEMON_NOT_RUNNING, FailureDomain::Sense, None),
    (
        sense_codes::DAEMON_NOT_ANSWERING,
        FailureDomain::Sense,
        None,
    ),
    (sense_codes::SENSE_PAUSED, FailureDomain::Sense, None),
    (sense_codes::SENSE_DISCONNECTED, FailureDomain::Sense, None),
    (
        sense_codes::DAEMON_HAS_NO_SENSE_SOCKET,
        FailureDomain::Sense,
        None,
    ),
    (sense_codes::SENSE_REPORTS_ERROR, FailureDomain::Sense, None),
    (
        sense_codes::SENSE_MODEL_REJECTED,
        FailureDomain::Sense,
        None,
    ),
    (
        sense_codes::SENSE_SENDS_UNCONFIRMED,
        FailureDomain::Sense,
        None,
    ),
    (
        sense_codes::SENSE_MESSAGE_UNANSWERED,
        FailureDomain::Sense,
        None,
    ),
    (sense_codes::SENSE_ANSWERS_SLOW, FailureDomain::Sense, None),
];

/// The signature a runtime self-healing doctor code counts under: `turn_stuck` under `turn`,
/// `habit_failing_repeatedly` under `habit`, `runtime_state_unreadable` under `storage`, and the
/// send and live-sense codes under `sense` (with `imessage` as the transport class for its probe).
/// `None` for any other code.
pub fn runtime_signature(code: &str) -> Option<FailureSignature> {
    RUNTIME_SIGNATURES
        .iter()
        .find(|(known, _, _)| *known == code)
        .and_then(|(known, domain, transport)| {
            FailureSignature::new(*domain, known, *transport).ok()
        })
}

/// One doctor repair per breach on a self-healing scorecard, naming the breach's doctor code and
/// the actor doctor named for it.
pub fn runtime_healing_actions(scorecard: &SelfHealingScorecard) -> Vec<HealingAction> {
    scorecard
        .breaches
        .iter()
        .filter_map(|breach| {
            let signature = runtime_signature(&breach.code)?;
            Some(HealingAction::SuggestDoctorRepair {
                signature_key: signature.counter_key(),
                repair_code: breach.code.clone(),
                actor: breach.actor,
            })
        })
        .collect()
}

/// The repair a signature past the doctor threshold points at, and who makes it. A runtime
/// self-healing code points at its own doctor diagnostic.
fn doctor_repair(signature: &FailureSignature) -> (&str, RepairActor) {
    if RUNTIME_SIGNATURES
        .iter()
        .any(|(code, _, _)| *code == signature.code)
    {
        return (&signature.code, RepairActor::AgentRunnable);
    }
    match signature.domain {
        FailureDomain::Provider => ("check_provider_quota", RepairActor::HumanChoice),
        FailureDomain::Sandbox => ("probe_sandbox_capabilities", RepairActor::AgentRunnable),
        FailureDomain::Storage => ("inspect_arc_quarantine", RepairActor::AgentRunnable),
        FailureDomain::Turn => (codes::TURN_STUCK, RepairActor::AgentRunnable),
        FailureDomain::Habit => (codes::HABIT_FAILING_REPEATEDLY, RepairActor::AgentRunnable),
        _ => ("run_ouro_doctor", RepairActor::AgentRunnable),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealingPolicy {
    pub window_ms: u64,
    pub backoff_threshold: u64,
    pub breaker_threshold: u64,
    pub doctor_threshold: u64,
    pub base_backoff_ms: u64,
    pub breaker_cooldown_ms: u64,
}

impl Default for HealingPolicy {
    fn default() -> Self {
        Self {
            window_ms: 5 * 60 * 1_000,
            backoff_threshold: 3,
            breaker_threshold: 10,
            doctor_threshold: 25,
            base_backoff_ms: 30_000,
            breaker_cooldown_ms: 300_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryExport {
    pub schema: String,
    pub contains_message_text: bool,
    pub contains_pii: bool,
    pub contains_secrets: bool,
    pub exported_at_ms: u64,
    pub buckets: Vec<SignatureBucket>,
    pub healing_actions: Vec<HealingAction>,
    /// The runtime self-healing scorecard (`ouro.self_healing.v1`, numbers and codes only) when
    /// exported with [`CountsOnlyLedger::export_with_runtime`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<Value>,
}

/// Rolling counts-only ledger; optionally mirrors increments into `ArcStore::incr_counter`.
#[derive(Debug, Default)]
pub struct CountsOnlyLedger {
    policy: HealingPolicy,
    buckets: BTreeMap<String, SignatureBucket>,
}

impl CountsOnlyLedger {
    pub fn new(policy: HealingPolicy) -> Self {
        Self {
            policy,
            buckets: BTreeMap::new(),
        }
    }

    pub fn record(
        &mut self,
        sig: &FailureSignature,
        now_ms: u64,
        arc: Option<&ArcStore>,
    ) -> Result<HealingAction, ArcError> {
        let key = sig.counter_key();
        if let Some(store) = arc {
            store.incr_counter(&key, 1)?;
        }
        let snapshot = {
            let entry = self
                .buckets
                .entry(key.clone())
                .or_insert_with(|| SignatureBucket {
                    signature: sig.clone(),
                    total_count: 0,
                    window_count: 0,
                    first_seen_ms: now_ms,
                    last_seen_ms: now_ms,
                });
            if now_ms.saturating_sub(entry.last_seen_ms) > self.policy.window_ms {
                entry.window_count = 0;
            }
            entry.total_count = entry.total_count.saturating_add(1);
            entry.window_count = entry.window_count.saturating_add(1);
            entry.last_seen_ms = now_ms;
            entry.clone()
        };
        Ok(self.evaluate_bucket(&key, &snapshot))
    }

    pub fn evaluate(&self, sig: &FailureSignature) -> HealingAction {
        let key = sig.counter_key();
        match self.buckets.get(&key) {
            Some(bucket) => self.evaluate_bucket(&key, bucket),
            None => HealingAction::Healthy,
        }
    }

    fn evaluate_bucket(&self, key: &str, bucket: &SignatureBucket) -> HealingAction {
        if bucket.window_count >= self.policy.doctor_threshold {
            let (repair_code, actor) = doctor_repair(&bucket.signature);
            HealingAction::SuggestDoctorRepair {
                signature_key: key.to_string(),
                repair_code: repair_code.into(),
                actor,
            }
        } else if bucket.window_count >= self.policy.breaker_threshold {
            HealingAction::OpenCircuitBreaker {
                domain: bucket.signature.domain,
                signature_key: key.to_string(),
                cooldown_ms: self.policy.breaker_cooldown_ms,
            }
        } else if bucket.window_count >= self.policy.backoff_threshold {
            let exponent = (bucket.window_count - self.policy.backoff_threshold).min(6) as u32;
            let delay = self
                .policy
                .base_backoff_ms
                .saturating_mul(1u64 << exponent)
                .min(self.policy.breaker_cooldown_ms);
            HealingAction::EngageBackoff {
                signature_key: key.to_string(),
                retry_after_ms: delay,
            }
        } else {
            HealingAction::Healthy
        }
    }

    pub fn export(&self, now_ms: u64) -> TelemetryExport {
        let buckets: Vec<SignatureBucket> = self.buckets.values().cloned().collect();
        let healing_actions: Vec<HealingAction> = self
            .buckets
            .iter()
            .map(|(k, b)| self.evaluate_bucket(k, b))
            .filter(|a| !matches!(a, HealingAction::Healthy))
            .collect();
        TelemetryExport {
            schema: SCHEMA_VERSION.into(),
            contains_message_text: false,
            contains_pii: false,
            contains_secrets: false,
            exported_at_ms: now_ms,
            buckets,
            healing_actions,
            runtime: None,
        }
    }

    /// [`Self::export`] with a runtime self-healing scorecard: its counts under `runtime`, and a
    /// doctor repair per breach in `healing_actions`, which takes the place of whatever the
    /// ledger suggests for the same signature.
    pub fn export_with_runtime(
        &self,
        now_ms: u64,
        scorecard: &SelfHealingScorecard,
    ) -> TelemetryExport {
        let mut export = self.export(now_ms);
        for action in runtime_healing_actions(scorecard) {
            let key = action.signature_key();
            export
                .healing_actions
                .retain(|existing| existing.signature_key() != key);
            export.healing_actions.push(action);
        }
        export.runtime = Some(scorecard.to_json());
        export
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_daemon::nerves::imessage_health::{
        IMessageLive, RuntimeCounters, SelfHealingThresholds, SendCounters, SenseCheck, StateDb,
        TurnCounters,
    };
    use ouro_mind::{Diagnostic, Severity};
    use serde_json::json;

    const NOW: u64 = 1_800_000_000_000;
    const PLANTED: &str = "PLANTED-PRIVATE-TEXT";

    fn policy() -> HealingPolicy {
        HealingPolicy {
            window_ms: 60_000,
            backoff_threshold: 2,
            breaker_threshold: 3,
            doctor_threshold: 4,
            base_backoff_ms: 1_000,
            breaker_cooldown_ms: 30_000,
        }
    }

    fn warning(code: &str, actor: RepairActor) -> Diagnostic {
        Diagnostic::new(
            Severity::Warning,
            code,
            format!("{PLANTED} message"),
            actor,
            format!("{PLANTED} repair"),
        )
    }

    /// A scorecard with two stuck sense turns, one stuck send and a failing iMessage sense,
    /// built without touching a store or the network.
    fn breached_scorecard() -> SelfHealingScorecard {
        let runtime = RuntimeCounters {
            state_db: StateDb::Present,
            turns: TurnCounters {
                incomplete: 3,
                from_senses: 2,
                stuck: 2,
                abandoned: 1,
                oldest_received_ms: Some(NOW - 3_600_000),
                oldest_sense_received_ms: Some(NOW - 1_800_000),
            },
            sends: SendCounters {
                unresolved: 1,
                stuck: 1,
                oldest_attempted_ms: Some(NOW - 600_000),
                unconfirmed: 0,
            },
            ..RuntimeCounters::default()
        };
        let diagnostics = [
            warning(codes::IMESSAGE_SEND_FAILING, RepairActor::AgentRunnable),
            warning(codes::TURN_STUCK, RepairActor::AgentRunnable),
            warning(codes::OUTBOUND_SEND_UNRESOLVED, RepairActor::AgentRunnable),
        ];
        SelfHealingScorecard::new(
            NOW,
            SelfHealingThresholds::default(),
            runtime,
            SenseCheck::Live(IMessageLive {
                ok: false,
                rejected_webhooks: 0,
                consecutive_send_failures: 4,
                unanswered_sends: 0,
                unproven_since_ms: None,
                apple_push: None,
            }),
            Vec::new(),
            &diagnostics,
        )
    }

    #[test]
    fn every_runtime_code_counts_under_a_valid_signature() {
        let keys: Vec<String> = RUNTIME_SIGNATURES
            .iter()
            .map(|(code, _, _)| runtime_signature(code).unwrap().counter_key())
            .collect();
        assert_eq!(
            keys,
            [
                "heal:turn:turn_stuck",
                "heal:sense:outbound_send_unresolved",
                "heal:habit:habit_failing_repeatedly",
                "heal:storage:runtime_state_unreadable",
                "heal:sense:imessage_webhook_rejected:imessage",
                "heal:sense:imessage_send_failing:imessage",
                "heal:sense:imessage_push_retrying:imessage",
                "heal:sense:daemon_not_running",
                "heal:sense:daemon_not_answering",
                "heal:sense:sense_paused",
                "heal:sense:sense_disconnected",
                "heal:sense:daemon_has_no_sense_socket",
                "heal:sense:sense_reports_error",
                "heal:sense:sense_model_rejected",
                "heal:sense:sense_sends_unconfirmed",
                "heal:sense:sense_message_unanswered",
                "heal:sense:sense_answers_slow",
            ]
        );
        assert_eq!(runtime_signature("http_429"), None);
        assert_eq!(FailureDomain::Turn.as_str(), "turn");
        assert_eq!(json!(FailureDomain::Habit), json!("habit"));
    }

    #[test]
    fn a_runtime_signature_past_the_doctor_threshold_points_at_its_doctor_code() {
        let mut ledger = CountsOnlyLedger::new(policy());
        let stuck = runtime_signature(codes::TURN_STUCK).unwrap();
        let actions: Vec<HealingAction> = (0..4)
            .map(|i| ledger.record(&stuck, NOW + i, None).unwrap())
            .collect();
        assert_eq!(actions[0], HealingAction::Healthy);
        assert!(matches!(actions[1], HealingAction::EngageBackoff { .. }));
        assert!(matches!(
            actions[2],
            HealingAction::OpenCircuitBreaker { .. }
        ));
        assert_eq!(
            actions[3],
            HealingAction::SuggestDoctorRepair {
                signature_key: "heal:turn:turn_stuck".into(),
                repair_code: codes::TURN_STUCK.into(),
                actor: RepairActor::AgentRunnable,
            }
        );

        // Other turn and habit failures point at the same doctor checks.
        let mut ledger = CountsOnlyLedger::new(policy());
        let timeout = FailureSignature::new(FailureDomain::Habit, "run_timeout", None).unwrap();
        for i in 0..4 {
            ledger.record(&timeout, NOW + i, None).unwrap();
        }
        assert!(matches!(
            ledger.evaluate(&timeout),
            HealingAction::SuggestDoctorRepair { repair_code, .. }
                if repair_code == codes::HABIT_FAILING_REPEATEDLY
        ));
    }

    #[test]
    fn repair_actors_are_spelled_as_doctor_spells_them() {
        let mut ledger = CountsOnlyLedger::new(policy());
        let quota = FailureSignature::new(FailureDomain::Provider, "http_429", None).unwrap();
        for i in 0..4 {
            ledger.record(&quota, NOW + i, None).unwrap();
        }
        let action = ledger.evaluate(&quota);
        assert_eq!(
            serde_json::to_value(&action).unwrap(),
            json!({
                "action": "suggest_doctor_repair",
                "signature_key": "heal:provider:http_429",
                "repair_code": "check_provider_quota",
                "actor": "human-choice",
            })
        );
        assert_eq!(action.signature_key(), Some("heal:provider:http_429"));
        assert_eq!(HealingAction::Healthy.signature_key(), None);
    }

    #[test]
    fn each_breach_on_the_scorecard_becomes_one_doctor_repair() {
        let actions = runtime_healing_actions(&breached_scorecard());
        let repairs: Vec<(&str, &str)> = actions
            .iter()
            .map(|a| match a {
                HealingAction::SuggestDoctorRepair {
                    signature_key,
                    repair_code,
                    actor,
                } => {
                    assert_eq!(*actor, RepairActor::AgentRunnable);
                    (signature_key.as_str(), repair_code.as_str())
                }
                other => panic!("expected a doctor repair, got {other:?}"),
            })
            .collect();
        assert_eq!(
            repairs,
            [
                (
                    "heal:sense:imessage_send_failing:imessage",
                    codes::IMESSAGE_SEND_FAILING
                ),
                ("heal:turn:turn_stuck", codes::TURN_STUCK),
                (
                    "heal:sense:outbound_send_unresolved",
                    codes::OUTBOUND_SEND_UNRESOLVED
                ),
            ]
        );

        let healthy = SelfHealingScorecard::new(
            NOW,
            SelfHealingThresholds::default(),
            RuntimeCounters::default(),
            SenseCheck::Off,
            Vec::new(),
            &[],
        );
        assert!(runtime_healing_actions(&healthy).is_empty());
    }

    #[test]
    fn the_export_carries_runtime_counts_and_no_text() {
        let mut ledger = CountsOnlyLedger::new(policy());
        // The ledger has backed off on stuck turns; the scorecard's breach supersedes that.
        let stuck = runtime_signature(codes::TURN_STUCK).unwrap();
        ledger.record(&stuck, NOW - 2, None).unwrap();
        ledger.record(&stuck, NOW - 1, None).unwrap();
        // An unrelated signature keeps its own action.
        let sandbox = FailureSignature::new(FailureDomain::Sandbox, "exec_denied", None).unwrap();
        ledger.record(&sandbox, NOW - 2, None).unwrap();
        ledger.record(&sandbox, NOW - 1, None).unwrap();

        let plain = ledger.export(NOW);
        assert_eq!(plain.runtime, None);
        assert!(
            serde_json::to_value(&plain)
                .unwrap()
                .get("runtime")
                .is_none(),
            "an export without a scorecard keeps its earlier shape"
        );

        let export = ledger.export_with_runtime(NOW, &breached_scorecard());
        assert!(!export.contains_message_text && !export.contains_pii && !export.contains_secrets);
        let keyed: Vec<(&str, &str)> = export
            .healing_actions
            .iter()
            .map(|a| {
                let kind = match a {
                    HealingAction::Healthy => "healthy",
                    HealingAction::EngageBackoff { .. } => "backoff",
                    HealingAction::OpenCircuitBreaker { .. } => "breaker",
                    HealingAction::SuggestDoctorRepair { .. } => "doctor",
                };
                (a.signature_key().unwrap(), kind)
            })
            .collect();
        assert_eq!(
            keyed,
            [
                ("heal:sandbox:exec_denied", "backoff"),
                ("heal:sense:imessage_send_failing:imessage", "doctor"),
                ("heal:turn:turn_stuck", "doctor"),
                ("heal:sense:outbound_send_unresolved", "doctor"),
            ]
        );

        let runtime = export.runtime.as_ref().unwrap();
        assert_eq!(runtime["schema"], "ouro.self_healing.v1");
        assert_eq!(runtime["incomplete_turns"]["count"], 3);
        assert_eq!(runtime["incomplete_turns"]["stuck"], 2);
        assert_eq!(runtime["incomplete_turns"]["oldest_age_ms"], 3_600_000);
        assert_eq!(runtime["unresolved_outbound_sends"]["stuck"], 1);
        assert_eq!(runtime["consecutive_send_failures"], 4);

        let text = serde_json::to_string(&export).unwrap();
        assert!(!text.contains(PLANTED), "{text}");
        let back: TelemetryExport = serde_json::from_str(&text).unwrap();
        assert_eq!(back, export);
    }
}
