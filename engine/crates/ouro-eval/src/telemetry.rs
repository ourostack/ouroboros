//! Counts-only telemetry healing schema (RFC 0001 §4.9).
//!
//! Signature-only failure counting with ZERO message text, ZERO PII, and ZERO secrets by
//! construction. Drives deterministic backoff, circuit breaking, and `ouro doctor` repair
//! suggestions without spending any model tokens.

use ouro_arc::{ArcError, ArcStore};
use ouro_core::redact::SecretRedactor;
use serde::{Deserialize, Serialize};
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
        repair_code: String,
        actor: String,
    },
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
            let (repair_code, actor) = match bucket.signature.domain {
                FailureDomain::Provider => ("check_provider_quota", "human_choice"),
                FailureDomain::Sandbox => ("probe_sandbox_capabilities", "agent_runnable"),
                FailureDomain::Storage => ("inspect_arc_quarantine", "agent_runnable"),
                _ => ("run_ouro_doctor", "agent_runnable"),
            };
            HealingAction::SuggestDoctorRepair {
                signature_key: key.to_string(),
                repair_code: repair_code.into(),
                actor: actor.into(),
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
        }
    }
}
