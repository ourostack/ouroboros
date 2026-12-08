//! Digest-bound approvals, standing-authority and trust gates, verify-before-relay provenance.

use crate::exec::{Rng, ToolCall, Trust, random_hex};
use crate::message::{ContentBlock, Effect, ToolDescriptor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;

/// `SHA-256(canonical_json({bundle_id, session_id, tool_id, canonical_args, nonce}))`.
/// `serde_json::Value` objects are key-sorted, so the serialization is canonical.
pub fn approval_digest(
    bundle_id: &str,
    session_id: &str,
    tool_id: &str,
    args: &Value,
    nonce: &str,
) -> String {
    let doc = json!({
        "bundle_id": bundle_id,
        "session_id": session_id,
        "tool_id": tool_id,
        "canonical_args": args,
        "nonce": nonce,
    });
    let digest = Sha256::digest(doc.to_string().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// A suspended turn: everything needed to resume after an approval, and nothing else.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalCheckpoint {
    pub id: String,
    pub bundle_id: String,
    pub session_id: String,
    pub tool_call: ToolCall,
    pub nonce: String,
    pub digest: String,
    pub expires_at_ms: u64,
    pub min_approver_trust: Trust,
    /// Index of the suspended call within the assistant message's tool uses.
    pub call_index: usize,
    /// Tool results already produced for earlier calls in the same assistant message.
    pub completed: Vec<ContentBlock>,
}

impl ApprovalCheckpoint {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        rng: &dyn Rng,
        bundle_id: &str,
        session_id: &str,
        call: &ToolCall,
        now_ms: u64,
        ttl_ms: u64,
        call_index: usize,
        completed: Vec<ContentBlock>,
    ) -> Self {
        let nonce = random_hex(rng, 16);
        let digest = approval_digest(bundle_id, session_id, &call.name, &call.input, &nonce);
        Self {
            id: format!("appr-{}", random_hex(rng, 8)),
            bundle_id: bundle_id.into(),
            session_id: session_id.into(),
            tool_call: call.clone(),
            nonce,
            digest,
            expires_at_ms: now_ms + ttl_ms,
            min_approver_trust: Trust::Friend,
            call_index,
            completed,
        }
    }

    pub fn recompute_digest(&self) -> String {
        approval_digest(
            &self.bundle_id,
            &self.session_id,
            &self.tool_call.name,
            &self.tool_call.input,
            &self.nonce,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalAnswer {
    pub checkpoint_id: String,
    pub digest: String,
    pub approved: bool,
    pub actor_trust: Trust,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalError {
    #[error("unknown or already-used approval `{0}`")]
    Unknown(String),
    #[error("approval digest does not match the pending call")]
    DigestMismatch,
    #[error("approval expired")]
    Expired,
    #[error("approver trust `{0:?}` is below the required level")]
    InsufficientTrust(Trust),
    #[error("approval store failure: {0}")]
    Store(String),
}

/// Persistence for suspended turns. `ouro-arc` provides the SQLite implementation.
pub trait ApprovalStore: Send + Sync {
    fn put(&self, checkpoint: &ApprovalCheckpoint) -> Result<(), ApprovalError>;
    fn get(&self, id: &str) -> Result<Option<ApprovalCheckpoint>, ApprovalError>;
    /// Single use: removing is what makes a nonce unreplayable.
    fn remove(&self, id: &str) -> Result<(), ApprovalError>;
}

#[derive(Default)]
pub struct MemoryApprovalStore(Mutex<HashMap<String, ApprovalCheckpoint>>);

impl ApprovalStore for MemoryApprovalStore {
    fn put(&self, c: &ApprovalCheckpoint) -> Result<(), ApprovalError> {
        self.0
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?
            .insert(c.id.clone(), c.clone());
        Ok(())
    }

    fn get(&self, id: &str) -> Result<Option<ApprovalCheckpoint>, ApprovalError> {
        Ok(self
            .0
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?
            .get(id)
            .cloned())
    }

    fn remove(&self, id: &str) -> Result<(), ApprovalError> {
        self.0
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?
            .remove(id);
        Ok(())
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Validates exact digest, expiry and approver trust without consuming the checkpoint
/// (expired checkpoints are still removed). Callers that need extra precondition checks
/// before consuming call this, then `store.remove(&cp.id)`.
pub fn peek_answer(
    store: &dyn ApprovalStore,
    answer: &ApprovalAnswer,
    now_ms: u64,
) -> Result<ApprovalCheckpoint, ApprovalError> {
    let checkpoint = store
        .get(&answer.checkpoint_id)?
        .ok_or_else(|| ApprovalError::Unknown(answer.checkpoint_id.clone()))?;
    if now_ms >= checkpoint.expires_at_ms {
        store.remove(&checkpoint.id)?;
        return Err(ApprovalError::Expired);
    }
    let recomputed = checkpoint.recompute_digest();
    if !ct_eq(answer.digest.as_bytes(), checkpoint.digest.as_bytes())
        || !ct_eq(recomputed.as_bytes(), checkpoint.digest.as_bytes())
    {
        return Err(ApprovalError::DigestMismatch);
    }
    if answer.actor_trust < checkpoint.min_approver_trust {
        return Err(ApprovalError::InsufficientTrust(answer.actor_trust));
    }
    Ok(checkpoint)
}

/// Verifies exact digest, single-use, expiry and approver trust; consumes the checkpoint
/// only when the answer is valid. A bad answer never burns a pending approval.
pub fn verify_answer(
    store: &dyn ApprovalStore,
    answer: &ApprovalAnswer,
    now_ms: u64,
) -> Result<ApprovalCheckpoint, ApprovalError> {
    let checkpoint = peek_answer(store, answer, now_ms)?;
    store.remove(&checkpoint.id)?;
    Ok(checkpoint)
}

/// Deterministic standing authority: scoped by tool, class, repository, host and expiry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StandingGrant {
    pub tool: Option<String>,
    pub tool_class: Option<Effect>,
    pub repository: Option<String>,
    pub host: Option<String>,
    pub expires_at_ms: u64,
}

impl StandingGrant {
    fn covers(&self, desc: &ToolDescriptor, call: &ToolCall, now_ms: u64) -> bool {
        if now_ms >= self.expires_at_ms {
            return false;
        }
        if self.tool.is_none() && self.tool_class.is_none() {
            return false;
        }
        if self.tool.as_deref().is_some_and(|t| t != desc.name) {
            return false;
        }
        if self.tool_class.is_some_and(|c| c != desc.effect) {
            return false;
        }
        let scope_ok = |want: &Option<String>, key: &str| {
            want.as_deref()
                .is_none_or(|w| call.input.get(key).and_then(Value::as_str) == Some(w))
        };
        scope_ok(&self.repository, "repository") && scope_ok(&self.host, "host")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    RequireApproval,
    Deny(String),
}

#[derive(Debug, Clone, Default)]
pub struct PolicyEngine {
    pub grants: Vec<StandingGrant>,
}

impl PolicyEngine {
    pub fn evaluate(
        &self,
        desc: Option<&ToolDescriptor>,
        call: &ToolCall,
        trust: Trust,
        now_ms: u64,
    ) -> PolicyDecision {
        let Some(desc) = desc else {
            return PolicyDecision::Deny(format!("unknown tool `{}`", call.name));
        };
        if desc.effect != Effect::Read && trust < Trust::Friend {
            return PolicyDecision::Deny(format!(
                "`{}` changes things and needs friend trust; effective trust is {:?}",
                desc.name, trust
            ));
        }
        if desc.effect == Effect::Consequential && desc.confirm {
            if self.grants.iter().any(|g| g.covers(desc, call, now_ms)) {
                return PolicyDecision::Allow;
            }
            return PolicyDecision::RequireApproval;
        }
        PolicyDecision::Allow
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Provenance {
    VerifiedByTool,
    DirectObservation,
    UnverifiedChildReport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayVerdict {
    Verified(String),
    /// The claim is relayed but visibly tagged; the caller may also run a verification probe.
    TaggedUnverified(String),
}

/// Verify-before-relay: an unverified child "done" never reaches a person as verified.
pub fn gate_relay(claim: &str, provenance: Provenance, evidence_refs: &[String]) -> RelayVerdict {
    match provenance {
        Provenance::VerifiedByTool | Provenance::DirectObservation => {
            RelayVerdict::Verified(claim.to_string())
        }
        Provenance::UnverifiedChildReport if !evidence_refs.is_empty() => {
            RelayVerdict::Verified(claim.to_string())
        }
        Provenance::UnverifiedChildReport => RelayVerdict::TaggedUnverified(format!(
            "[unverified: no matching tool evidence] {claim}"
        )),
    }
}
