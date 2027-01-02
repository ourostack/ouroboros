//! Digest-bound approvals, standing-authority and trust gates, verify-before-relay provenance.

use crate::exec::{Rng, ToolCall, Trust, random_hex};
use crate::message::{ContentBlock, Effect, Message, ToolDescriptor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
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
    bound_digest(
        bundle_id,
        session_id,
        tool_id,
        args,
        nonce,
        &BTreeMap::new(),
    )
}

fn bound_digest(
    bundle_id: &str,
    session_id: &str,
    tool_id: &str,
    args: &Value,
    nonce: &str,
    bindings: &BTreeMap<String, String>,
) -> String {
    let mut doc = json!({
        "bundle_id": bundle_id,
        "session_id": session_id,
        "tool_id": tool_id,
        "canonical_args": args,
        "nonce": nonce,
    });
    // Keep the original digest for checkpoints with no replaceable destinations.
    if !bindings.is_empty() {
        doc["tool_bindings"] = json!(bindings);
    }
    let digest = Sha256::digest(doc.to_string().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Default lease duration (90 seconds) for an in-flight [`ApprovalStage::Executing`] claim.
pub const DEFAULT_EXECUTION_LEASE_MS: u64 = 90_000;

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Authoritative final outcome of an approval checkpoint, persisted in shared runtime storage
/// keyed by `checkpoint_id` before any entry point retires the checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDisposition {
    /// The approved tool call ran to completion and succeeded (`is_error == false`).
    Executed,
    /// The tool call was denied by the approver and never ran.
    Denied,
    /// The approval checkpoint expired before the gated tool call ran.
    Expired,
    /// The approved tool call ran and returned a tool error or failed (`is_error == true`).
    Failed,
    /// The approved tool call was cancelled before starting and did not run.
    Cancelled,
    /// A prior attempt crashed while the approved tool was executing (or the outcome could not
    /// be confirmed); its real-world outcome is unknown and must be verified rather than assumed.
    #[serde(other)]
    InterruptedUnknown,
}

/// Cross-process lease ownership metadata used to reserve a `Pending` successor checkpoint
/// while its predecessor is completing live-successor recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionOwner {
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub owner_pid: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner_host: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub claim_id: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub lease_expires_at_ms: u64,
    /// Optional predecessor checkpoint ID whose live-successor recovery placed this hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor_id: Option<String>,
}

/// Explicit role stamped onto an [`ApprovalStage::Expiring`] checkpoint so dead-owner crash
/// recovery of dual-`Expiring` checkpoints never relies on legacy history heuristics that could
/// reverse predecessor `A` and successor `B`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum ExpiringRole {
    /// Standalone expired checkpoint with no paired predecessor or successor.
    Standalone,
    /// Retained predecessor checkpoint (`A`) reserved alongside an expired successor (`B`).
    Predecessor {
        successor_id: String,
        disposition: ApprovalDisposition,
    },
    /// Expired successor checkpoint (`B`) reserved alongside its retained predecessor (`A`).
    Successor { predecessor_id: String },
}

/// Durable progress of a suspended approval checkpoint across crash-restart boundaries.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum ApprovalStage {
    /// Waiting for an approver's answer; the gated tool has not started.
    #[default]
    Pending,
    /// Expiry ownership has been reserved via atomic CAS before persisting history and
    /// retiring the expired checkpoint (and any retained predecessor). Strictly
    /// non-executable: can never be approved or executed. Carries cross-process ownership
    /// and lease metadata so competing processes never concurrently mutate or commit
    /// session history while a live owner is finishing expiry; dead owners or expired
    /// leases can be taken over atomically via `Expiring -> Expiring` CAS. Legacy unit
    /// blobs (`{"stage":"expiring"}`) deserialize with zeros/empty strings and are treated
    /// as unowned/expired.
    Expiring {
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        owner_pid: u32,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        owner_host: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        claim_id: String,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        lease_expires_at_ms: u64,
        /// Preserved authoritative disposition when a retained predecessor checkpoint transitions
        /// into `Expiring` during atomic dual-checkpoint expiry, so crash recovery never loses
        /// the predecessor's true outcome (`Executed`, `Denied`, `Failed`, etc.).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preserved_disposition: Option<ApprovalDisposition>,
        /// Preserved completed tool results when an `Executed` predecessor transitions into
        /// `Expiring` during atomic dual-checkpoint expiry, so crash recovery before
        /// `commit_history` can still persist the predecessor's completed tool output.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        preserved_results: Vec<ContentBlock>,
        /// Explicit role stamped during expiry reservation so dead-owner recovery can never
        /// reverse predecessor `A` and successor `B`. Legacy rows deserialize as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expiring_role: Option<ExpiringRole>,
    },
    /// The approved (or denied) step is currently executing; never start it a second time.
    /// Carries cross-process ownership and lease metadata so competing processes never treat
    /// a live in-flight execution as a crash. Legacy blobs lacking lease fields deserialize
    /// with zeros/empty strings and are treated as unowned/expired.
    Executing {
        approved: bool,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        owner_pid: u32,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        owner_host: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        claim_id: String,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        lease_expires_at_ms: u64,
    },
    /// The approved (or denied) step finished and produced `results`; the post-tool reply may
    /// still need to finish before the checkpoint is removed. Carries cross-process ownership
    /// and lease metadata so competing processes never concurrently drive post-tool steps or
    /// commit competing history while a live owner is finishing the turn; dead owners or
    /// expired leases can be taken over atomically via `Executed -> Executed` CAS. Legacy
    /// blobs lacking lease fields deserialize with zeros/empty strings and are treated as
    /// unowned/expired.
    Executed {
        approved: bool,
        results: Vec<ContentBlock>,
        /// True when `results` came from recovering an `Executing` crash whose real-world
        /// tool outcome is unknown (rather than a completed tool run).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        interrupted: bool,
        /// Authoritative disposition derived from the actual outcome of the gated call.
        /// Legacy blobs lacking this field deserialize as `None` and derive disposition from
        /// `(approved, interrupted, results)`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disposition: Option<ApprovalDisposition>,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        owner_pid: u32,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        owner_host: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        claim_id: String,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        lease_expires_at_ms: u64,
    },
}

impl ApprovalStage {
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }

    pub fn is_expiring(&self) -> bool {
        matches!(self, Self::Expiring { .. })
    }

    /// Constructs an unowned/expired `Expiring` stage (matching legacy pre-owner rows).
    pub fn expiring_unowned() -> Self {
        Self::Expiring {
            owner_pid: 0,
            owner_host: String::new(),
            claim_id: String::new(),
            lease_expires_at_ms: 0,
            preserved_disposition: None,
            preserved_results: Vec::new(),
            expiring_role: None,
        }
    }

    /// Constructs a lease-owned `Expiring` stage for a live claimant process.
    pub fn expiring(
        owner_pid: u32,
        owner_host: impl Into<String>,
        claim_id: impl Into<String>,
        lease_expires_at_ms: u64,
    ) -> Self {
        Self::Expiring {
            owner_pid,
            owner_host: owner_host.into(),
            claim_id: claim_id.into(),
            lease_expires_at_ms,
            preserved_disposition: None,
            preserved_results: Vec::new(),
            expiring_role: None,
        }
    }

    /// Constructs a lease-owned standalone `Expiring` stage stamped with
    /// [`ExpiringRole::Standalone`].
    pub fn expiring_standalone(
        owner_pid: u32,
        owner_host: impl Into<String>,
        claim_id: impl Into<String>,
        lease_expires_at_ms: u64,
    ) -> Self {
        Self::Expiring {
            owner_pid,
            owner_host: owner_host.into(),
            claim_id: claim_id.into(),
            lease_expires_at_ms,
            preserved_disposition: None,
            preserved_results: Vec::new(),
            expiring_role: Some(ExpiringRole::Standalone),
        }
    }

    /// Constructs a lease-owned successor `Expiring` stage stamped with
    /// [`ExpiringRole::Successor`].
    pub fn expiring_successor(
        owner_pid: u32,
        owner_host: impl Into<String>,
        claim_id: impl Into<String>,
        lease_expires_at_ms: u64,
        predecessor_id: impl Into<String>,
    ) -> Self {
        Self::Expiring {
            owner_pid,
            owner_host: owner_host.into(),
            claim_id: claim_id.into(),
            lease_expires_at_ms,
            preserved_disposition: None,
            preserved_results: Vec::new(),
            expiring_role: Some(ExpiringRole::Successor {
                predecessor_id: predecessor_id.into(),
            }),
        }
    }

    /// Constructs a lease-owned `Expiring` stage for a retained predecessor checkpoint reserved
    /// alongside an expired successor, preserving its authoritative disposition and any
    /// uncommitted tool results across crash recovery.
    pub fn expiring_predecessor(
        owner_pid: u32,
        owner_host: impl Into<String>,
        claim_id: impl Into<String>,
        lease_expires_at_ms: u64,
        preserved_disposition: Option<ApprovalDisposition>,
        preserved_results: Vec<ContentBlock>,
    ) -> Self {
        Self::Expiring {
            owner_pid,
            owner_host: owner_host.into(),
            claim_id: claim_id.into(),
            lease_expires_at_ms,
            preserved_disposition,
            preserved_results,
            expiring_role: None,
        }
    }

    /// Constructs a lease-owned predecessor `Expiring` stage stamped with explicit
    /// [`ExpiringRole::Predecessor`] metadata so dead-owner crash recovery can never reverse
    /// predecessor `A` and successor `B`.
    #[allow(clippy::too_many_arguments)]
    pub fn expiring_predecessor_for(
        owner_pid: u32,
        owner_host: impl Into<String>,
        claim_id: impl Into<String>,
        lease_expires_at_ms: u64,
        successor_id: impl Into<String>,
        disposition: ApprovalDisposition,
        preserved_results: Vec<ContentBlock>,
    ) -> Self {
        Self::Expiring {
            owner_pid,
            owner_host: owner_host.into(),
            claim_id: claim_id.into(),
            lease_expires_at_ms,
            preserved_disposition: Some(disposition),
            preserved_results,
            expiring_role: Some(ExpiringRole::Predecessor {
                successor_id: successor_id.into(),
                disposition,
            }),
        }
    }

    /// Constructs an unowned/expired `Executing` stage (matching legacy pre-lease rows).
    pub fn executing_unowned(approved: bool) -> Self {
        Self::Executing {
            approved,
            owner_pid: 0,
            owner_host: String::new(),
            claim_id: String::new(),
            lease_expires_at_ms: 0,
        }
    }

    /// Constructs a lease-owned `Executing` stage for a live claimant process.
    pub fn executing(
        approved: bool,
        owner_pid: u32,
        owner_host: impl Into<String>,
        claim_id: impl Into<String>,
        lease_expires_at_ms: u64,
    ) -> Self {
        Self::Executing {
            approved,
            owner_pid,
            owner_host: owner_host.into(),
            claim_id: claim_id.into(),
            lease_expires_at_ms,
        }
    }

    /// Constructs an unowned/expired `Executed` stage (matching legacy pre-owner rows).
    pub fn executed_unowned(
        approved: bool,
        results: Vec<ContentBlock>,
        interrupted: bool,
        disposition: Option<ApprovalDisposition>,
    ) -> Self {
        Self::Executed {
            approved,
            results,
            interrupted,
            disposition,
            owner_pid: 0,
            owner_host: String::new(),
            claim_id: String::new(),
            lease_expires_at_ms: 0,
        }
    }

    /// Constructs a lease-owned `Executed` stage for a live claimant process.
    #[allow(clippy::too_many_arguments)]
    pub fn executed(
        approved: bool,
        results: Vec<ContentBlock>,
        interrupted: bool,
        disposition: Option<ApprovalDisposition>,
        owner_pid: u32,
        owner_host: impl Into<String>,
        claim_id: impl Into<String>,
        lease_expires_at_ms: u64,
    ) -> Self {
        Self::Executed {
            approved,
            results,
            interrupted,
            disposition,
            owner_pid,
            owner_host: owner_host.into(),
            claim_id: claim_id.into(),
            lease_expires_at_ms,
        }
    }
}

/// A suspended turn: everything needed to resume after an approval, and nothing else.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalCheckpoint {
    pub id: String,
    pub bundle_id: String,
    pub session_id: String,
    pub tool_call: ToolCall,
    /// Replaceable tools in this turn's view, including what a pending child can inherit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_bindings: BTreeMap<String, String>,
    pub nonce: String,
    pub digest: String,
    /// Creation timestamp in ms recorded alongside `expires_at_ms` for causal ordering.
    /// Legacy blobs lacking this field deserialize as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<u64>,
    pub expires_at_ms: u64,
    /// The least trust a yes needs ([`Self::answer_needs`]).
    pub min_approver_trust: Trust,
    /// The trust of the turn that asked: once the call is answered, the turn goes on with no more.
    #[serde(default = "guest")]
    pub asker_trust: Trust,
    /// The message the turn answers, which is not always the one that opened it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<crate::exec::Answers>,
    /// Index of the suspended call within the assistant message's tool uses.
    pub call_index: usize,
    /// Tool results already produced for earlier calls in the same assistant message.
    pub completed: Vec<ContentBlock>,
    /// Whether the step had words beside its calls that its chat was never shown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub words_unsent: bool,
    /// The backup model that made the step, as `provider/model`, for its calls that are left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_by_backup: Option<String>,
    /// Durable note IDs consumed before suspension. The words stay in the history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_notes: Vec<String>,
    /// The asker's last reading, even when the opening has since been trimmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_clock: Option<crate::TurnClock>,
    /// Pictures left out of this turn's requests. Never put inline image data in a checkpoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused_picture_ids: Vec<String>,
    /// Durable lifecycle stage across crash-restart boundaries.
    #[serde(default, skip_serializing_if = "ApprovalStage::is_pending")]
    pub stage: ApprovalStage,
    /// The assistant tool-call message that produced this checkpoint, carried so recovery can
    /// restore `pending_calls` idempotently if a crash interrupted session-history persistence
    /// after this checkpoint was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_message: Option<Message>,
    /// Durable step identifier matching [`Message::id`] on this checkpoint's originating
    /// assistant message, carried forward across same-batch successor checkpoints so binding
    /// survives mid-turn prefix compaction that shifts absolute array indices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_message_id: Option<String>,
    /// Zero-based index in session `history` of this checkpoint's originating assistant
    /// message (`history.len() - 1` when appended before executing its tool calls, preserved
    /// across same-assistant successor checkpoints). Retained as secondary fallback for legacy
    /// checkpoints lacking `assistant_message_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_message_index: Option<usize>,
    /// Predecessor checkpoint ID when this checkpoint was created while resuming an earlier
    /// approval in the same turn, enabling deterministic dual-checkpoint recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor_id: Option<String>,
    /// Authoritative disposition of the predecessor checkpoint (`predecessor_id`) captured
    /// from the raw tool-executor outcome before any `PostToolUse` hook mutated model-visible
    /// `is_error`, enabling truthful dual-checkpoint crash recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor_disposition: Option<ApprovalDisposition>,
    /// Optional recoverable reservation placed on a `Pending` successor checkpoint while its
    /// predecessor is completing live-successor recovery. Cleared atomically in the same
    /// transaction that retires the predecessor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_hold: Option<ExecutionOwner>,
}

/// Whose turn a checkpoint saved before `asker_trust` was counts as.
fn guest() -> Trust {
    Trust::Friend
}

/// The least trust an answer needs. A yes lends the call the trust it runs with, so it needs
/// `min_approver_trust`; a no only takes the call back, which whoever asked for it may do.
pub fn answer_needs(approved: bool, min_approver_trust: Trust, asker_trust: Trust) -> Trust {
    if approved {
        min_approver_trust
    } else {
        asker_trust.max(Trust::Friend).min(min_approver_trust)
    }
}

impl ApprovalCheckpoint {
    /// The least trust a yes (`approved`) or a no to this call needs.
    pub fn answer_needs(&self, approved: bool) -> Trust {
        answer_needs(approved, self.min_approver_trust, self.asker_trust)
    }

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
            tool_bindings: BTreeMap::new(),
            nonce,
            digest,
            created_at_ms: Some(now_ms),
            expires_at_ms: now_ms.saturating_add(ttl_ms),
            min_approver_trust: Trust::Friend,
            asker_trust: Trust::Friend,
            answers: None,
            call_index,
            completed,
            words_unsent: false,
            made_by_backup: None,
            read_notes: Vec::new(),
            turn_clock: None,
            refused_picture_ids: Vec::new(),
            stage: ApprovalStage::Pending,
            assistant_message: None,
            assistant_message_id: None,
            assistant_message_index: None,
            predecessor_id: None,
            predecessor_disposition: None,
            pending_hold: None,
        }
    }

    /// Attaches an initial recoverable [`ExecutionOwner`] hold to this checkpoint before it is
    /// persisted so no competing process can claim or expire a newly minted successor until its
    /// predecessor commits history and atomically retires.
    pub fn with_pending_hold(mut self, hold: ExecutionOwner) -> Self {
        self.pending_hold = Some(hold);
        self
    }

    /// The tool servers this approval was asked under. `None` when it names none: no server's
    /// tools were offered, or it was saved before approvals named them, so there is nothing to
    /// compare.
    pub fn bindings(&self) -> Option<&BTreeMap<String, String>> {
        (!self.tool_bindings.is_empty()).then_some(&self.tool_bindings)
    }

    pub fn recompute_digest(&self) -> String {
        bound_digest(
            &self.bundle_id,
            &self.session_id,
            &self.tool_call.name,
            &self.tool_call.input,
            &self.nonce,
            &self.tool_bindings,
        )
    }

    /// Returns the active lease `claim_id` currently owning this checkpoint, whether via an
    /// active lifecycle stage (`Executing`, `Executed`, `Expiring`) or a live-successor
    /// `pending_hold` on a `Pending` checkpoint.
    pub fn active_claim_id(&self) -> Option<&str> {
        match &self.stage {
            ApprovalStage::Executing { claim_id, .. }
            | ApprovalStage::Executed { claim_id, .. }
            | ApprovalStage::Expiring { claim_id, .. }
                if !claim_id.is_empty() =>
            {
                Some(claim_id.as_str())
            }
            ApprovalStage::Pending => self
                .pending_hold
                .as_ref()
                .filter(|h| !h.claim_id.is_empty())
                .map(|h| h.claim_id.as_str()),
            _ => None,
        }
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
    #[error("approval `{0}` is already claimed or in progress")]
    AlreadyClaimed(String),
    #[error("approval digest does not match the pending call")]
    DigestMismatch,
    #[error("approval expired")]
    Expired,
    #[error("approver trust `{0:?}` is below the required level")]
    InsufficientTrust(Trust),
    #[error("approval store failure: {0}")]
    Store(String),
}

/// An approval checkpoint alongside its monotonic store generation for compare-and-swap
/// transitions.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredApproval {
    pub checkpoint: ApprovalCheckpoint,
    pub generation: u64,
}

/// Persistence for suspended turns. `ouro-arc` provides the SQLite implementation.
pub trait ApprovalStore: Send + Sync {
    fn put(&self, checkpoint: &ApprovalCheckpoint) -> Result<(), ApprovalError>;
    fn get(&self, id: &str) -> Result<Option<ApprovalCheckpoint>, ApprovalError>;
    /// Reads the checkpoint together with its current store generation.
    fn get_with_generation(&self, id: &str) -> Result<Option<StoredApproval>, ApprovalError>;
    /// Atomically updates `updated` only if the stored row for `updated.id` is still at
    /// `expected_generation`, advancing its generation. Returns `Ok(true)` iff the swap won.
    fn compare_and_swap(
        &self,
        expected_generation: u64,
        updated: &ApprovalCheckpoint,
    ) -> Result<bool, ApprovalError>;
    /// Atomically updates EVERY listed `(expected_generation, updated)` checkpoint iff EVERY
    /// checkpoint exists and its stored generation equals `expected_generation`, advancing
    /// every updated row's generation by 1 inside a single all-or-nothing transaction (or
    /// under a single store lock).
    ///
    /// Implementations MUST guarantee all-or-nothing atomicity across all entries: if any
    /// entry is duplicated, missing, or has a generation different from `expected_generation`,
    /// no checkpoint may be mutated and the method must return `Ok(false)`.
    fn compare_and_swap_many(
        &self,
        updates: &[(u64, &ApprovalCheckpoint)],
    ) -> Result<bool, ApprovalError>;
    /// Atomically removes `id` only if its stored row is still at `expected_generation`.
    fn remove_if_generation(
        &self,
        id: &str,
        expected_generation: u64,
    ) -> Result<bool, ApprovalError>;
    /// Lists all checkpoints stored for `session_id`, ordered by expiry then id.
    fn list_session(&self, session_id: &str) -> Result<Vec<ApprovalCheckpoint>, ApprovalError>;
    /// Single use: removing is what makes a nonce unreplayable.
    fn remove(&self, id: &str) -> Result<(), ApprovalError>;

    /// Persists the authoritative final [`ApprovalDisposition`] for `checkpoint_id` in shared
    /// storage (write-once: the first recorded disposition stands).
    fn record_disposition(
        &self,
        checkpoint_id: &str,
        disposition: ApprovalDisposition,
    ) -> Result<(), ApprovalError> {
        let _ = (checkpoint_id, disposition);
        Ok(())
    }

    /// Reads the authoritative final [`ApprovalDisposition`] recorded for `checkpoint_id`, if any.
    fn disposition(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<ApprovalDisposition>, ApprovalError> {
        let _ = checkpoint_id;
        Ok(None)
    }

    /// Durably records `disposition` for `id` BEFORE retiring (deleting) the checkpoint.
    /// SQLite implementations commit both in a single atomic `IMMEDIATE` transaction.
    fn retire_with_disposition(
        &self,
        id: &str,
        disposition: ApprovalDisposition,
    ) -> Result<(), ApprovalError> {
        self.record_disposition(id, disposition)?;
        self.remove(id)
    }

    /// Conditionally deletes `id` iff its stored generation equals `expected_generation`,
    /// durably recording `disposition` iff the deletion succeeded.
    fn retire_if_generation_with_disposition(
        &self,
        id: &str,
        expected_generation: u64,
        disposition: ApprovalDisposition,
    ) -> Result<bool, ApprovalError> {
        let removed = self.remove_if_generation(id, expected_generation)?;
        if removed {
            self.record_disposition(id, disposition)?;
        }
        Ok(removed)
    }

    /// A durable store must keep the model's terminal decision alongside the tool's
    /// disposition. In-memory stores have no restart to recover.
    fn retire_refused_if_generation(
        &self,
        id: &str,
        expected_generation: u64,
        disposition: ApprovalDisposition,
        _reason: &str,
        _notes: &crate::SteerNotes,
        _now_ms: u64,
    ) -> Result<bool, ApprovalError> {
        self.retire_if_generation_with_disposition(id, expected_generation, disposition)
    }

    /// Atomically deletes every listed checkpoint iff EVERY checkpoint's stored generation
    /// equals its `expected_generation`, and persists all `(checkpoint_id, disposition)`
    /// records in a single all-or-nothing transaction (or under a single store lock) so linked
    /// multi-checkpoint retirements (such as an expired successor and its predecessor) can
    /// never clobber a concurrent claimant or leave an intermediate partial state.
    ///
    /// Implementations MUST guarantee all-or-nothing atomicity across all entries: if any
    /// checkpoint is missing, duplicated, or has a generation different from
    /// `expected_generation`, no checkpoint may be deleted and no disposition may be written,
    /// and the method must return `Ok(false)`.
    fn retire_many_with_dispositions(
        &self,
        entries: &[(&str, u64, ApprovalDisposition)],
    ) -> Result<bool, ApprovalError>;

    /// Atomically retires EVERY checkpoint in `retirements` (deleting each iff its stored
    /// generation equals `expected_generation` and recording its [`ApprovalDisposition`]) AND
    /// updates EVERY checkpoint in `updates` (swapping each iff its stored generation equals
    /// `expected_generation`, advancing its generation by 1) inside ONE single all-or-nothing
    /// transaction (or under a single store lock).
    ///
    /// Implementations MUST guarantee all-or-nothing atomicity across BOTH `retirements` and
    /// `updates`: if any checkpoint ID appears more than once (within either slice or across
    /// both), is missing, or has a generation different from `expected_generation`, ZERO
    /// checkpoints may be deleted, ZERO checkpoints may be updated, ZERO dispositions may be
    /// recorded, and the method must return `Ok(false)`.
    fn retire_and_update_atomic(
        &self,
        retirements: &[(&str, u64, ApprovalDisposition)],
        updates: &[(u64, &ApprovalCheckpoint)],
    ) -> Result<bool, ApprovalError>;
}

#[derive(Default)]
struct MemoryApprovalState {
    approvals: HashMap<String, StoredApproval>,
    dispositions: HashMap<String, ApprovalDisposition>,
}

#[derive(Default)]
pub struct MemoryApprovalStore {
    state: Mutex<MemoryApprovalState>,
}

impl ApprovalStore for MemoryApprovalStore {
    fn put(&self, c: &ApprovalCheckpoint) -> Result<(), ApprovalError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?;
        match guard.approvals.get_mut(&c.id) {
            Some(existing) => {
                existing.checkpoint = c.clone();
                existing.generation = existing.generation.saturating_add(1);
            }
            None => {
                guard.approvals.insert(
                    c.id.clone(),
                    StoredApproval {
                        checkpoint: c.clone(),
                        generation: 1,
                    },
                );
            }
        }
        Ok(())
    }

    fn get(&self, id: &str) -> Result<Option<ApprovalCheckpoint>, ApprovalError> {
        Ok(self.get_with_generation(id)?.map(|s| s.checkpoint))
    }

    fn get_with_generation(&self, id: &str) -> Result<Option<StoredApproval>, ApprovalError> {
        Ok(self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?
            .approvals
            .get(id)
            .cloned())
    }

    fn compare_and_swap(
        &self,
        expected_generation: u64,
        updated: &ApprovalCheckpoint,
    ) -> Result<bool, ApprovalError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?;
        let Some(existing) = guard.approvals.get_mut(&updated.id) else {
            return Ok(false);
        };
        if existing.generation != expected_generation {
            return Ok(false);
        }
        existing.checkpoint = updated.clone();
        existing.generation = existing.generation.saturating_add(1);
        Ok(true)
    }

    fn compare_and_swap_many(
        &self,
        updates: &[(u64, &ApprovalCheckpoint)],
    ) -> Result<bool, ApprovalError> {
        if updates.is_empty() {
            return Ok(true);
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?;
        let mut seen = HashSet::with_capacity(updates.len());
        for &(expected_generation, updated) in updates {
            if updated.id.is_empty() {
                return Err(ApprovalError::Store(
                    "checkpoint id must not be empty".into(),
                ));
            }
            if !seen.insert(updated.id.as_str()) {
                return Ok(false);
            }
            let matches = guard
                .approvals
                .get(&updated.id)
                .is_some_and(|existing| existing.generation == expected_generation);
            if !matches {
                return Ok(false);
            }
        }
        for &(_, updated) in updates {
            if let Some(existing) = guard.approvals.get_mut(&updated.id) {
                existing.checkpoint = updated.clone();
                existing.generation = existing.generation.saturating_add(1);
            }
        }
        Ok(true)
    }

    fn remove_if_generation(
        &self,
        id: &str,
        expected_generation: u64,
    ) -> Result<bool, ApprovalError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?;
        if guard
            .approvals
            .get(id)
            .is_some_and(|existing| existing.generation == expected_generation)
        {
            guard.approvals.remove(id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn list_session(&self, session_id: &str) -> Result<Vec<ApprovalCheckpoint>, ApprovalError> {
        let guard = self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?;
        let mut out: Vec<ApprovalCheckpoint> = guard
            .approvals
            .values()
            .filter(|s| s.checkpoint.session_id == session_id)
            .map(|s| s.checkpoint.clone())
            .collect();
        out.sort_by(|a, b| (a.expires_at_ms, &a.id).cmp(&(b.expires_at_ms, &b.id)));
        Ok(out)
    }

    fn remove(&self, id: &str) -> Result<(), ApprovalError> {
        self.state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?
            .approvals
            .remove(id);
        Ok(())
    }

    fn record_disposition(
        &self,
        checkpoint_id: &str,
        disposition: ApprovalDisposition,
    ) -> Result<(), ApprovalError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?;
        guard
            .dispositions
            .entry(checkpoint_id.to_string())
            .or_insert(disposition);
        Ok(())
    }

    fn disposition(
        &self,
        checkpoint_id: &str,
    ) -> Result<Option<ApprovalDisposition>, ApprovalError> {
        Ok(self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?
            .dispositions
            .get(checkpoint_id)
            .copied())
    }

    fn retire_with_disposition(
        &self,
        id: &str,
        disposition: ApprovalDisposition,
    ) -> Result<(), ApprovalError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?;
        guard
            .dispositions
            .entry(id.to_string())
            .or_insert(disposition);
        guard.approvals.remove(id);
        Ok(())
    }

    fn retire_if_generation_with_disposition(
        &self,
        id: &str,
        expected_generation: u64,
        disposition: ApprovalDisposition,
    ) -> Result<bool, ApprovalError> {
        self.retire_many_with_dispositions(&[(id, expected_generation, disposition)])
    }

    fn retire_many_with_dispositions(
        &self,
        entries: &[(&str, u64, ApprovalDisposition)],
    ) -> Result<bool, ApprovalError> {
        self.retire_and_update_atomic(entries, &[])
    }

    fn retire_and_update_atomic(
        &self,
        retirements: &[(&str, u64, ApprovalDisposition)],
        updates: &[(u64, &ApprovalCheckpoint)],
    ) -> Result<bool, ApprovalError> {
        if retirements.is_empty() && updates.is_empty() {
            return Ok(true);
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|e| ApprovalError::Store(e.to_string()))?;
        let mut seen = HashSet::with_capacity(retirements.len() + updates.len());
        for &(id, expected_generation, _) in retirements {
            if id.is_empty() {
                return Err(ApprovalError::Store(
                    "checkpoint id must not be empty".into(),
                ));
            }
            if !seen.insert(id) {
                return Ok(false);
            }
            let matches = guard
                .approvals
                .get(id)
                .is_some_and(|existing| existing.generation == expected_generation);
            if !matches {
                return Ok(false);
            }
        }
        for &(expected_generation, updated) in updates {
            if updated.id.is_empty() {
                return Err(ApprovalError::Store(
                    "checkpoint id must not be empty".into(),
                ));
            }
            if !seen.insert(updated.id.as_str()) {
                return Ok(false);
            }
            let matches = guard
                .approvals
                .get(&updated.id)
                .is_some_and(|existing| existing.generation == expected_generation);
            if !matches {
                return Ok(false);
            }
        }
        for &(id, _, disposition) in retirements {
            guard.approvals.remove(id);
            guard
                .dispositions
                .entry(id.to_string())
                .or_insert(disposition);
        }
        for &(_, updated) in updates {
            if let Some(existing) = guard.approvals.get_mut(&updated.id) {
                existing.checkpoint = updated.clone();
                existing.generation = existing.generation.saturating_add(1);
            }
        }
        Ok(true)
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

/// Validates exact digest and approver trust against `checkpoint` without touching the store.
pub fn validate_answer_against_checkpoint(
    answer: &ApprovalAnswer,
    checkpoint: &ApprovalCheckpoint,
) -> Result<(), ApprovalError> {
    let recomputed = checkpoint.recompute_digest();
    if !ct_eq(answer.digest.as_bytes(), checkpoint.digest.as_bytes())
        || !ct_eq(recomputed.as_bytes(), checkpoint.digest.as_bytes())
    {
        return Err(ApprovalError::DigestMismatch);
    }
    if answer.actor_trust < checkpoint.answer_needs(answer.approved) {
        return Err(ApprovalError::InsufficientTrust(answer.actor_trust));
    }
    Ok(())
}

/// Validates exact digest, expiry and approver trust without consuming the checkpoint, returning
/// both the checkpoint and its store generation for atomic CAS transitions (expired pending
/// checkpoints are retired conditionally on the observed generation with
/// [`ApprovalDisposition::Expired`]). Once a checkpoint has moved past
/// [`ApprovalStage::Pending`], recovery may resume it even after `expires_at_ms` without
/// losing the already-resolved step.
pub fn peek_answer_with_generation(
    store: &dyn ApprovalStore,
    answer: &ApprovalAnswer,
    now_ms: u64,
) -> Result<StoredApproval, ApprovalError> {
    let stored = store
        .get_with_generation(&answer.checkpoint_id)?
        .ok_or_else(|| ApprovalError::Unknown(answer.checkpoint_id.clone()))?;
    let checkpoint = &stored.checkpoint;
    if checkpoint.stage.is_expiring() {
        return Err(ApprovalError::Expired);
    }
    if checkpoint.stage.is_pending() && checkpoint.pending_hold.is_some() {
        return Err(ApprovalError::AlreadyClaimed(checkpoint.id.clone()));
    }
    if checkpoint.stage.is_pending() && now_ms >= checkpoint.expires_at_ms {
        let removed = store.retire_if_generation_with_disposition(
            &checkpoint.id,
            stored.generation,
            ApprovalDisposition::Expired,
        )?;
        return if removed {
            Err(ApprovalError::Expired)
        } else {
            Err(ApprovalError::AlreadyClaimed(checkpoint.id.clone()))
        };
    }
    validate_answer_against_checkpoint(answer, checkpoint)?;
    Ok(stored)
}

/// Validates exact digest, expiry and approver trust without consuming the checkpoint
/// (expired pending checkpoints are still removed). Once a checkpoint has moved past
/// [`ApprovalStage::Pending`], recovery may resume it even after `expires_at_ms` without
/// losing the already-resolved step. Callers that need extra precondition checks before
/// consuming call this, then update or remove `cp.id`.
pub fn peek_answer(
    store: &dyn ApprovalStore,
    answer: &ApprovalAnswer,
    now_ms: u64,
) -> Result<ApprovalCheckpoint, ApprovalError> {
    peek_answer_with_generation(store, answer, now_ms).map(|s| s.checkpoint)
}

/// Verifies exact digest, single-use, expiry and approver trust; consumes the checkpoint
/// atomically only when the answer is valid. A bad answer never burns a pending approval.
pub fn verify_answer(
    store: &dyn ApprovalStore,
    answer: &ApprovalAnswer,
    now_ms: u64,
) -> Result<ApprovalCheckpoint, ApprovalError> {
    let stored = peek_answer_with_generation(store, answer, now_ms)?;
    if !store.remove_if_generation(&stored.checkpoint.id, stored.generation)? {
        return Err(ApprovalError::AlreadyClaimed(stored.checkpoint.id));
    }
    Ok(stored.checkpoint)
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
        if desc.effect != Effect::Read && !desc.checks_trust && trust < Trust::Friend {
            let (needed, with) = desc.needed_trust(&call.input);
            let needed = needed.unwrap_or(Trust::Friend).max(Trust::Friend);
            let with = with.map(|name| format!(" with `{name}`"));
            let more: String = desc
                .needs_for
                .iter()
                .filter(|(_, trust)| *trust > needed)
                .map(|(what, trust)| format!(", and {} for {what}", trust.at_least()))
                .collect();
            return PolicyDecision::Deny(format!(
                "`{}`{} needs {}{more}; this turn has {trust:?} trust",
                desc.name,
                with.unwrap_or_default(),
                needed.at_least(),
            ));
        }
        if desc.refuses_strangers(trust) {
            return PolicyDecision::Deny(format!(
                "`{}` isn't for a turn whose words come from a stranger; it has only what it was given",
                desc.name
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
