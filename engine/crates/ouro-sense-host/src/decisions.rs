//! The host's decisions, kept in the store: each pending approval, and what each turn that
//! answered one decided. A restarted host opens again the cards still open,
//! and a replayed turn applies the decision its first attempt recorded instead of deciding
//! again, so neither a provider outage nor a crash between an answer and its reply loses the
//! answer or runs an approved step twice.
//!
//! All of it is machine-local runtime state, like the outbound journal it sits beside:
//! write-once facts in `side_effect_payloads` under `decisions:` keys, numbered by a store
//! counter. Never arc records, which the bundle export copies into git.

use super::{OwnerCopy, PendingApproval};
use crate::runner::ApprovalPrompt;
use ouro_arc::{ArcStore, Result, StoredSideEffectPayload};
use ouro_core::exec::Trust;
use ouro_core::turn::ApprovalDisposition;
use ouro_sense_sdk::{ComposedUi, InboundParams, OutboundParams};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fmt::Display;

/// Exact approval card identity carried across outbound journaling, delivery confirmation,
/// and restart restoration so a receipt for card A can never mark replacement card B delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ApprovalIdentity {
    pub checkpoint_id: String,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DeliveredRecord {
    #[serde(default)]
    delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
}

fn delivered_record_matches(rec: &DeliveredRecord, checkpoint_id: &str, digest: &str) -> bool {
    !checkpoint_id.is_empty()
        && !digest.is_empty()
        && rec.delivered
        && rec.checkpoint_id.as_deref() == Some(checkpoint_id)
        && rec.digest.as_deref().is_some_and(|d| ct_eq_str(d, digest))
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Extracts the approval digest carried on an outbound approval card payload, if all its
/// approval actions carry the same digest.
pub(super) fn approval_digest_in_params(params: &OutboundParams) -> Option<String> {
    let ui = params.composed_ui.as_ref()?;
    let mut digests = ui
        .actions
        .iter()
        .filter_map(|a| a.approval_digest.as_deref());
    let first = digests.next()?;
    if digests.all(|d| ct_eq_str(d, first)) {
        Some(first.to_string())
    } else {
        None
    }
}

/// Whether a stored outbound payload carries any `approval_digest` on its composed UI actions.
pub(super) fn payload_carries_approval_digest(payload: &serde_json::Value) -> bool {
    let Ok(params) = serde_json::from_value::<OutboundParams>(payload.clone()) else {
        return false;
    };
    params.composed_ui.as_ref().is_some_and(|ui| {
        ui.actions
            .iter()
            .any(|action| action.approval_digest.is_some())
    })
}

/// Whether `stored` is atomically paired write-once with exact `(checkpoint_id, digest)` AND
/// parses as a valid `OutboundParams` whose composed UI approval digest (if any) matches
/// `digest`. Legacy/non-approval/corrupt rows always fail closed (`false`).
pub(super) fn stored_payload_matches_approval(
    stored: &StoredSideEffectPayload,
    checkpoint_id: &str,
    digest: &str,
) -> bool {
    if checkpoint_id.is_empty() || digest.is_empty() {
        return false;
    }
    let Some(bound) = stored.approval() else {
        return false;
    };
    if bound.checkpoint_id != checkpoint_id || !ct_eq_str(&bound.digest, digest) {
        return false;
    }
    let Ok(params) = serde_json::from_value::<OutboundParams>(stored.payload.clone()) else {
        return false;
    };
    match params.composed_ui.as_ref() {
        None => true,
        Some(_) => approval_digest_in_params(&params)
            .as_deref()
            .is_some_and(|d| ct_eq_str(d, digest)),
    }
}

/// Numbers every card the host opens, from 1.
const OPENED: &str = "decisions:opened";

/// Every card numbered at or below this one is settled: a restore reads only the cards after it.
const SETTLED: &str = "decisions:settled";

/// The key of one fact: `decisions:card:7`, `decisions:turn:<turn key>`.
fn fact(name: &str, id: impl Display) -> String {
    format!("decisions:{name}:{id}")
}

/// A card the host opened in a conversation, as the store keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Card {
    Approval {
        conversation: String,
        session_id: String,
        out_key: String,
        #[serde(default)]
        origin: Option<ApprovalOrigin>,
        checkpoint_id: String,
        digest: String,
        summary: String,
        min_trust: Trust,
        expires_at_ms: u64,
        ui: ComposedUi,
        #[serde(default = "first_reply")]
        first: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<Box<OwnerCopy>>,
    },
}

/// The number a card's replies start at when none was kept.
pub(super) fn first_reply() -> usize {
    1
}

/// Approval changes who can authorize the tool, not whose message the turn answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ApprovalOrigin {
    pub key: String,
    pub friend_id: Option<String>,
    pub trust: Trust,
}

/// What a turn decided when it answered a card, recorded before the card is let go.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Decided {
    /// It answered the pending approval: the decision its session resumes with.
    Approval(Approved),
    /// The owner answered, in their own chat, a request made in another one: what goes to that
    /// chat is kept as [`Passed`], under the request's checkpoint.
    Passed { checkpoint_id: String },
}

/// The owner's answer on its way to the chat that asked. The first one stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Passed {
    /// The turn that answered.
    pub turn: String,
    /// The message the owner answered with, without its words: whose answer it is.
    pub by_sense: String,
    pub by: InboundParams,
    /// The answer as the asking chat takes it in.
    pub sense_id: String,
    pub to: InboundParams,
    /// What the owner is told.
    pub told: String,
}

/// An answer to a pending approval, as the session resumes with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Approved {
    #[serde(default)]
    pub origin: Option<ApprovalOrigin>,
    pub session_id: String,
    pub checkpoint_id: String,
    pub digest: String,
    pub approved: bool,
    pub actor_trust: Trust,
    /// What the card asked, as it said it.
    pub summary: String,
}

impl Approved {
    /// The trust its turn goes on with once `answerer` has answered: the asker's, if on record.
    pub fn trust(&self, answerer: Trust) -> Trust {
        let asker = self.origin.as_ref().map_or(Trust::Stranger, |o| o.trust);
        asker.min(answerer)
    }
}

/// Durable in-flight marker recorded before `runner.resume` runs for an approval decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Resuming {
    /// Whether the answered checkpoint lived in the host's own `ArcStore` approvals table
    /// before the first resume attempt began.
    pub checkpoint_in_store: bool,
    /// Checkpoint IDs already present in `ArcStore` for this session before resume began, so
    /// recovery can distinguish a follow-up checkpoint created during resume from an older
    /// replaced one.
    #[serde(default)]
    pub prior_approvals: Vec<String>,
}

/// Truthful outcome of resuming a spent approval checkpoint, persisted in `decisions:resumed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ResumedDisposition {
    Executed,
    Denied,
    Expired,
    Failed,
    Cancelled,
    #[serde(other)]
    InterruptedUnknown,
}

impl From<ApprovalDisposition> for ResumedDisposition {
    fn from(value: ApprovalDisposition) -> Self {
        match value {
            ApprovalDisposition::Executed => Self::Executed,
            ApprovalDisposition::Denied => Self::Denied,
            ApprovalDisposition::InterruptedUnknown => Self::InterruptedUnknown,
            ApprovalDisposition::Expired => Self::Expired,
            ApprovalDisposition::Failed => Self::Failed,
            ApprovalDisposition::Cancelled => Self::Cancelled,
        }
    }
}

/// Persisted record for `decisions:resumed:<turn_key>`. Legacy `{}` rows deserialize with
/// `disposition: None`, which NEVER infers `Executed` for an approved step (fails safe to
/// `InterruptedUnknown`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub(super) struct ResumedRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<ResumedDisposition>,
}

impl ResumedRecord {
    pub fn from_disposition(approved: bool, disposition: Option<ApprovalDisposition>) -> Self {
        let resolved = disposition
            .map(ResumedDisposition::from)
            .unwrap_or(if approved {
                ResumedDisposition::InterruptedUnknown
            } else {
                ResumedDisposition::Denied
            });
        Self {
            disposition: Some(resolved),
        }
    }
}

/// The cards still open when a host starts, oldest first, each with its conversation.
#[derive(Default)]
pub(super) struct Restored {
    pub approvals: Vec<(String, PendingApproval)>,
    /// Cards found expired, replaced or unreadable, and settled now.
    pub settled: usize,
}

/// The decision facts in a store.
pub(super) struct Decisions<'a>(pub &'a ArcStore);

impl Decisions<'_> {
    /// Keeps `pending` open in `conversation` and gives it its number.
    pub fn open_approval(&self, conversation: &str, pending: &mut PendingApproval) -> Result<()> {
        let p = &pending.prompt;
        pending.id = self.open(&Card::Approval {
            conversation: conversation.into(),
            session_id: pending.session_id.clone(),
            out_key: pending.out_key.clone(),
            origin: pending.origin.clone(),
            checkpoint_id: p.checkpoint_id.clone(),
            digest: p.digest.clone(),
            summary: p.summary.clone(),
            min_trust: p.min_trust,
            expires_at_ms: p.expires_at_ms,
            ui: pending.ui.clone(),
            first: pending.first,
            owner: pending.owner.clone(),
        })?;
        Ok(())
    }

    fn open(&self, card: &Card) -> Result<u64> {
        let id = self.0.incr_counter(OPENED, 1)?;
        self.0
            .save_side_effect_payload(&fact("card", id), &serde_json::to_value(card)?)?;
        Ok(id)
    }

    /// Settles card `id`: answered, expired, replaced, trimmed or never sent. The first reason
    /// stands.
    pub fn close(&self, id: u64, reason: &str) -> Result<()> {
        self.0
            .save_side_effect_payload(&fact("closed", id), &json!({ "reason": reason }))
    }

    /// Records confirmed outbound delivery bound strictly to `(checkpoint_id, digest)` so typed
    /// replies may bind only to that exact card (including across restarts). `card` is the
    /// checkpoint, or the outbound key of the owner's copy, which arrives on its own.
    pub fn mark_delivered(&self, card: &str, checkpoint_id: &str, digest: &str) -> Result<()> {
        self.0.save_side_effect_payload(
            &fact("delivered", card),
            &json!({
                "delivered": true,
                "checkpoint_id": checkpoint_id,
                "digest": digest,
            }),
        )
    }

    /// Whether outbound delivery of exact `(checkpoint_id, digest)` was durably confirmed.
    /// Never matches another checkpoint merely because they share an `out_key`, fails closed
    /// on any legacy `decisions:delivered` record missing `checkpoint_id` or `digest`, and
    /// requires the receipt fallback's journal digest to match the stored approval payload's
    /// canonical SHA-256 digest.
    pub fn is_delivered(
        &self,
        card_id: Option<u64>,
        checkpoint_id: &str,
        digest: &str,
        out_key: &str,
    ) -> Result<bool> {
        // The owner's copy has no number of its own, and is recorded under its outbound key.
        let card = card_id.map_or(out_key, |_| checkpoint_id);
        // 1. Authoritative `(checkpoint_id, digest)`-bound delivery record.
        if let Some(raw) = self.0.side_effect_payload(&fact("delivered", card))?
            && let Ok(rec) = serde_json::from_value::<DeliveredRecord>(raw)
            && delivered_record_matches(&rec, checkpoint_id, digest)
        {
            return Ok(true);
        }
        // 2. Card-id delivery record (`decisions:delivered:<card_id>`): fail closed — require
        //    BOTH `checkpoint_id` and `digest` to be present and match the restored pending
        //    card exactly (rejecting legacy records missing either field).
        if let Some(card_id) = card_id
            && let Some(raw) = self.0.side_effect_payload(&fact("delivered", card_id))?
            && let Ok(rec) = serde_json::from_value::<DeliveredRecord>(raw)
            && delivered_record_matches(&rec, checkpoint_id, digest)
        {
            return Ok(true);
        }
        // 3. Fallback to an outbound side-effect receipt ONLY when:
        //    - the single-snapshot read observes BOTH a receipted journal row (with a
        //      non-empty payload digest) AND an atomically paired stored approval payload,
        //    - the stored payload conclusively matches this exact `(checkpoint_id, digest)`,
        //    - AND the journal receipt's payload digest matches `digest_of(&stored.payload)`.
        let (Some(rec), Some(stored)) = self.0.get_side_effect_and_payload(out_key)? else {
            return Ok(false);
        };
        if rec.receipt.is_none() || rec.digest.is_empty() {
            return Ok(false);
        }
        if !stored_payload_matches_approval(&stored, checkpoint_id, digest) {
            return Ok(false);
        }
        let expected_payload_digest = super::digest_of(&stored.payload);
        Ok(ct_eq_str(&rec.digest, &expected_payload_digest))
    }

    /// Records what the turn `turn_key` decided. The first record stands, so every replay of
    /// the turn reads the same.
    pub fn decide(&self, turn_key: &str, decided: &Decided) -> Result<()> {
        self.0
            .save_side_effect_payload(&fact("turn", turn_key), &serde_json::to_value(decided)?)
    }

    /// What the turn `turn_key` decided on an earlier attempt, when it answered a card.
    pub fn decided(&self, turn_key: &str) -> Result<Option<Decided>> {
        let Some(raw) = self.0.side_effect_payload(&fact("turn", turn_key))? else {
            return Ok(None);
        };
        // A pick on a choice card, recorded before choice cards were removed, decides nothing.
        if raw["kind"] == "choice" {
            return Ok(None);
        }
        Ok(Some(serde_json::from_value(raw)?))
    }

    /// Keeps the owner's answer to `checkpoint_id` before it goes to the chat that asked, and
    /// returns the one that stands: the first.
    pub fn pass(&self, checkpoint_id: &str, passed: &Passed) -> Result<Option<Passed>> {
        self.0.save_side_effect_payload(
            &fact("passed", checkpoint_id),
            &serde_json::to_value(passed)?,
        )?;
        self.passed(checkpoint_id)
    }

    pub fn passed(&self, checkpoint_id: &str) -> Result<Option<Passed>> {
        let raw = self.0.side_effect_payload(&fact("passed", checkpoint_id))?;
        Ok(raw.map(serde_json::from_value).transpose()?)
    }

    /// Records that the turn `turn_key` is about to invoke `runner.resume` for its approval.
    /// Written before `runner.resume` runs so a crash between checkpoint consumption and
    /// [`Self::resumed`] is distinguishable on recovery. The first record stands.
    pub fn mark_resuming(&self, turn_key: &str, resuming: &Resuming) -> Result<()> {
        self.0.save_side_effect_payload(
            &fact("resuming", turn_key),
            &serde_json::to_value(resuming)?,
        )
    }

    /// The in-flight resume marker recorded before `turn_key` first invoked `runner.resume`.
    pub fn resuming(&self, turn_key: &str) -> Result<Option<Resuming>> {
        let Some(raw) = self.0.side_effect_payload(&fact("resuming", turn_key))? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_value(raw)?))
    }

    /// This answer must not resume or carry on. It says nothing about which
    /// owner won the checkpoint or what the tool did.
    pub fn refused_answer_stopped(&self, turn_key: &str) -> Result<bool> {
        Ok(self
            .0
            .side_effect_payload(&fact("refusal_stop", turn_key))?
            .is_some())
    }

    /// Records that the turn `turn_key` is recovering an approval whose prior attempt crashed
    /// while executing, so even a second crash before `decisions:resumed` preserves
    /// `InterruptedUnknown` on replay.
    pub fn mark_interrupted(&self, turn_key: &str) -> Result<()> {
        self.0.save_side_effect_payload(
            &fact("interrupted", turn_key),
            &json!({ "interrupted": true }),
        )
    }

    /// Whether `turn_key` was observed recovering an interrupted `Executing` checkpoint.
    pub fn was_interrupted(&self, turn_key: &str) -> Result<bool> {
        Ok(self
            .0
            .side_effect_payload(&fact("interrupted", turn_key))?
            .is_some())
    }

    /// Records that the turn `turn_key` resumed its session with its decision and truthful
    /// disposition: the approval is spent, and resuming again would find it gone.
    pub fn resumed(&self, turn_key: &str, record: &ResumedRecord) -> Result<()> {
        self.0
            .save_side_effect_payload(&fact("resumed", turn_key), &serde_json::to_value(record)?)
    }

    /// The persisted resume record for `turn_key`, if it already retired its checkpoint on an
    /// earlier attempt. Legacy `{}` records deserialize with `disposition: None`.
    pub fn resumed_record(&self, turn_key: &str) -> Result<Option<ResumedRecord>> {
        let Some(raw) = self.0.side_effect_payload(&fact("resumed", turn_key))? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_value(raw)?))
    }

    /// The cards still open at `now_ms`, read from the first card not yet settled. On the way,
    /// it settles the cards that expired, an approval a newer card in its conversation replaced,
    /// and any card that no longer reads back, then moves the settled mark up to the first card
    /// still open.
    pub fn restore(&self, now_ms: u64) -> Result<Restored> {
        let last = self.0.counter(OPENED)?;
        let settled = self.0.counter(SETTLED)?;
        let mut approvals: Vec<(String, PendingApproval)> = Vec::new();
        let mut stale = Vec::new();
        for id in settled.saturating_add(1)..=last {
            if self.0.side_effect_payload(&fact("closed", id))?.is_some() {
                continue;
            }
            // A number given out to a card that was never written holds nothing to restore.
            let Some(raw) = self.0.side_effect_payload(&fact("card", id))? else {
                continue;
            };
            match serde_json::from_value::<Card>(raw) {
                Ok(Card::Approval {
                    conversation,
                    session_id,
                    out_key,
                    origin,
                    checkpoint_id,
                    digest,
                    summary,
                    min_trust,
                    expires_at_ms,
                    ui,
                    first,
                    mut owner,
                }) if expires_at_ms > now_ms => {
                    let delivered =
                        self.is_delivered(Some(id), &checkpoint_id, &digest, &out_key)?;
                    if let Some(copy) = &mut owner {
                        copy.delivered =
                            self.is_delivered(None, &checkpoint_id, &digest, &copy.out_key)?;
                    }
                    let pending = PendingApproval {
                        id,
                        session_id,
                        origin,
                        out_key,
                        prompt: ApprovalPrompt {
                            checkpoint_id,
                            digest,
                            summary,
                            min_trust,
                            expires_at_ms,
                        },
                        ui,
                        first,
                        delivered,
                        owner,
                        in_owner_chat: false,
                    };
                    approvals.retain(|(chat, older)| {
                        let copied = pending.owner.as_ref().map(|copy| &copy.chat);
                        let replaced =
                            [Some(&conversation), copied]
                                .into_iter()
                                .flatten()
                                .any(|ck| {
                                    let new = pending.seen_in(&conversation, ck);
                                    let old = older.seen_in(chat, ck);
                                    new.zip(old).is_some_and(|(new, old)| {
                                        new.replaces(&old) || new.shares_numbers(&old)
                                    })
                                });
                        if replaced {
                            stale.push((older.id, "replaced"));
                        }
                        !replaced
                    });
                    approvals.push((conversation, pending));
                }
                Ok(_) => stale.push((id, "expired")),
                Err(_) => stale.push((id, "unreadable")),
            }
        }
        for (id, reason) in &stale {
            self.close(*id, reason)?;
        }
        let first_open = approvals.first().map(|(_, p)| p.id);
        let now_settled = first_open.map_or(last, |id| id.saturating_sub(1));
        if now_settled > settled {
            self.0.incr_counter(SETTLED, now_settled - settled)?;
        }
        Ok(Restored {
            approvals,
            settled: stale.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answered_card_goes_on_with_the_trust_on_its_record() {
        let mut card = Approved {
            origin: None,
            session_id: "s".into(),
            checkpoint_id: "c".into(),
            digest: "d".into(),
            approved: true,
            actor_trust: Trust::Family,
            summary: "Run it".into(),
        };
        assert_eq!(card.trust(Trust::Family), Trust::Stranger);
        for trust in Trust::ALL {
            card.origin = Some(ApprovalOrigin {
                key: "k".into(),
                friend_id: None,
                trust,
            });
            assert_eq!(card.trust(Trust::Family), trust);
            assert_eq!(card.trust(Trust::Stranger), Trust::Stranger);
        }
    }
}
