//! The one turn runner every sense shares. The pipeline hands it a normalized request; it
//! never learns which transport the words came from beyond the bound sender.

use crate::identity::{BoundSender, GroupChat};
use crate::media::StagedMedia;
use crate::presence::{self, PresenceBrief};
use ouro_core::exec::{
    CancelToken, Clock, ModelExecutor, OsRng, Rng, SystemClock, ToolExecutor, Trust,
};
use ouro_core::hooks::Hooks;
use ouro_core::message::Message;
use ouro_core::policy::{ApprovalAnswer, ApprovalError, ApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::TelemetrySink;
use ouro_core::turn::{
    ApprovalDisposition, TurnConfig, TurnDeps, TurnError, TurnObserver, TurnOutcome,
    resume_turn_durable, run_turn_streaming,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// Stable per conversation; history is keyed by it.
    pub session_id: String,
    pub text: String,
    pub sender: BoundSender,
    pub attempt: u32,
    /// The turn's control handle, shared with the host: cancelled when the person talks over
    /// the agent, and the mailbox the host steers the running turn through (see
    /// [`CancelToken::steer`]). Hand it to the turn loop as `TurnDeps::cancel` and guidance
    /// reaches the turn before its next model step and before any consequential tool call.
    pub cancel: CancelToken,
    /// Validated `vlm_safe` image attachments ready for multimodal vision encoding.
    pub media: Vec<StagedMedia>,
    /// Who else is in the conversation when the sense marked it a group.
    pub group: Option<GroupChat>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalPrompt {
    pub checkpoint_id: String,
    pub digest: String,
    pub summary: String,
    pub min_trust: Trust,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalDecision {
    pub checkpoint_id: String,
    pub digest: String,
    pub approved: bool,
    pub actor_trust: Trust,
}

/// The reply an agent gives to stay silent, for a message that needs no answer (a terminal
/// "👍" or "thanks"). It is never sent: [`TurnReply::from_text`] reads it as silence.
pub const SILENT_REPLY: &str = "NO_REPLY";

/// True when `text` is no answer at all: empty, whitespace, or [`SILENT_REPLY`] in any case.
pub fn is_silent_reply(text: &str) -> bool {
    let t = text.trim();
    t.is_empty() || t.eq_ignore_ascii_case(SILENT_REPLY)
}

/// True while streamed `text` could still turn out to be [`SILENT_REPLY`], so a streaming sense
/// holds it back instead of showing the sentinel as it is typed.
pub fn may_become_silent(text: &str) -> bool {
    let t = text.trim();
    t.len() <= SILENT_REPLY.len()
        && SILENT_REPLY
            .get(..t.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(t))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnReply {
    Text(String),
    NeedsApproval(ApprovalPrompt),
    /// Nothing to say (tool-only turn, empty, [`SILENT_REPLY`] or cancelled): never send filler.
    Silent,
    Failed {
        retryable: bool,
        outage: bool,
        detail: String,
    },
}

impl TurnReply {
    /// A finished turn's text as a reply: [`TurnReply::Silent`] when it says nothing.
    pub fn from_text(text: String) -> Self {
        if is_silent_reply(&text) {
            Self::Silent
        } else {
            Self::Text(text)
        }
    }
}

/// Result of resuming a suspended approval turn: the reply to deliver plus truthful execution
/// disposition and whether the underlying approval checkpoint was retired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeReply {
    pub reply: TurnReply,
    /// What actually happened to the gated tool call (for example `InterruptedUnknown` after
    /// recovering an `Executing` crash). `None` falls back to the recorded `approved` boolean
    /// for runners that do not report a finer disposition.
    pub disposition: Option<ApprovalDisposition>,
    /// Whether the underlying checkpoint was retired. When `false` (for example after a
    /// history-persistence failure or CAS conflict), the host retains recovery state instead
    /// of marking the approval spent.
    pub checkpoint_retired: bool,
    /// True when `resume` failed specifically with `ApprovalError::Unknown` (the checkpoint
    /// was already retired, for instance by a concurrent independent process).
    pub checkpoint_unknown: bool,
    /// True when `resume` failed specifically with `ApprovalError::AlreadyClaimed` (for
    /// example a CAS race against a concurrent independent process that either holds a live
    /// `Executing` claim or retired the checkpoint after core's pre-check read).
    pub checkpoint_already_claimed: bool,
}

impl ResumeReply {
    /// Whether this reply represents an `Unknown` or `AlreadyClaimed` approval contention
    /// error that the host must reconcile against a fresh single-transaction snapshot of
    /// `(checkpoint, shared_disposition)`.
    pub fn is_reconcilable(&self) -> bool {
        self.checkpoint_unknown
            || self.checkpoint_already_claimed
            || is_reconcilable_approval_reply(&self.reply)
    }
}

/// Whether `reply` represents a non-retryable `ApprovalError::Unknown` failure from `resume`.
pub fn is_unknown_approval_reply(reply: &TurnReply) -> bool {
    matches!(
        reply,
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail,
        } if detail.contains("unknown or already-used approval")
    )
}

/// Whether `reply` represents a non-retryable `ApprovalError::AlreadyClaimed` failure from `resume`.
pub fn is_already_claimed_approval_reply(reply: &TurnReply) -> bool {
    matches!(
        reply,
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail,
        } if detail.contains("is already claimed or in progress")
    )
}

/// Whether `reply` represents an `Unknown` or `AlreadyClaimed` approval failure that must be
/// reconciled against a fresh single-transaction snapshot of `(checkpoint, shared_disposition)`.
pub fn is_reconcilable_approval_reply(reply: &TurnReply) -> bool {
    is_unknown_approval_reply(reply) || is_already_claimed_approval_reply(reply)
}

/// Runs a turn for the host. The host steers and cancels a running turn through the
/// [`CancelToken`] it passes (`TurnRequest::cancel`, or `cancel` on resume): a runner that hands
/// that token to the turn loop gets live steering and barge-in with nothing more to do. Guidance
/// still queued on the token when the runner returns is the host's to settle; a runner leaves it
/// there.
pub trait TurnRunner: Send + Sync {
    /// `on_delta` receives text as it is produced; a runner that cannot stream just returns
    /// the final text.
    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply;
    fn resume(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> TurnReply;

    /// Writes the short reply the host sends while this runner's turn is busy (see
    /// [`crate::presence`]), typically with one quick tool-less model call through
    /// [`presence::write_with_model`]. It runs beside the turn, so it must not wait on the
    /// turn's own locks. `None`, the default, has the host send [`presence::fallback`].
    fn presence_reply(&self, _brief: &PresenceBrief, _cancel: &CancelToken) -> Option<String> {
        None
    }

    /// Resumes a suspended approval turn and reports its truthful execution disposition and
    /// whether its checkpoint was retired.
    fn resume_with_disposition(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> ResumeReply {
        let reply = self.resume(session_id, decision, cancel);
        let checkpoint_unknown = is_unknown_approval_reply(&reply);
        let checkpoint_already_claimed = is_already_claimed_approval_reply(&reply);
        ResumeReply {
            reply,
            disposition: None,
            checkpoint_retired: !(checkpoint_unknown || checkpoint_already_claimed),
            checkpoint_unknown,
            checkpoint_already_claimed,
        }
    }
}

/// Runs the `ouro_core` turn loop with per-conversation in-memory history.
pub struct CoreTurnRunner {
    pub bundle_id: String,
    pub lane: String,
    pub model_name: String,
    pub model: Arc<dyn ModelExecutor>,
    pub tools: Arc<dyn ToolExecutor>,
    pub approvals: Arc<dyn ApprovalStore>,
    pub telemetry: Arc<dyn TelemetrySink>,
    pub policy: PolicyEngine,
    pub redactor: Arc<SecretRedactor>,
    pub clock: Arc<dyn Clock>,
    pub rng: Arc<dyn Rng>,
    histories: Mutex<HashMap<String, Vec<Message>>>,
}

impl CoreTurnRunner {
    pub fn new(
        bundle_id: &str,
        lane: &str,
        model_name: &str,
        model: Arc<dyn ModelExecutor>,
        tools: Arc<dyn ToolExecutor>,
        approvals: Arc<dyn ApprovalStore>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            bundle_id: bundle_id.into(),
            lane: lane.into(),
            model_name: model_name.into(),
            model,
            tools,
            approvals,
            telemetry,
            policy: PolicyEngine::default(),
            redactor: Arc::new(SecretRedactor::new()),
            clock: Arc::new(SystemClock),
            rng: Arc::new(OsRng),
            histories: Mutex::new(HashMap::new()),
        }
    }

    fn history(&self, session: &str) -> Vec<Message> {
        self.histories
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session)
            .unwrap_or_default()
    }

    fn keep(&self, session: &str, history: Vec<Message>) {
        self.histories
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session.into(), history);
    }

    fn map_result(result: Result<TurnOutcome, TurnError>) -> TurnReply {
        match result {
            Ok(TurnOutcome::Completed { text, .. }) => TurnReply::from_text(text),
            Ok(TurnOutcome::AwaitingApproval(cp)) => TurnReply::NeedsApproval(ApprovalPrompt {
                summary: format!("Run `{}`", cp.tool_call.name),
                checkpoint_id: cp.id.clone(),
                digest: cp.digest.clone(),
                min_trust: cp.min_approver_trust,
                expires_at_ms: cp.expires_at_ms,
            }),
            Ok(TurnOutcome::Cancelled) => TurnReply::Silent,
            Ok(other) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: format!("turn ended early: {other:?}"),
            },
            Err(TurnError::Model(e)) => TurnReply::Failed {
                retryable: e.is_outage(),
                outage: e.is_outage(),
                detail: e.to_string(),
            },
            Err(TurnError::HistoryPersist(detail)) => TurnReply::Failed {
                retryable: true,
                outage: false,
                detail,
            },
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        }
    }

    fn drive(
        &self,
        session_id: &str,
        trust: Trust,
        cancel: &CancelToken,
        step: impl FnOnce(&TurnDeps, &TurnConfig, &mut Vec<Message>) -> Result<TurnOutcome, TurnError>,
    ) -> TurnReply {
        let hooks = Hooks::new(vec![], Arc::clone(&self.redactor));
        let deps = TurnDeps {
            model: self.model.as_ref(),
            tools: self.tools.as_ref(),
            hooks: &hooks,
            policy: &self.policy,
            approvals: self.approvals.as_ref(),
            telemetry: self.telemetry.as_ref(),
            redactor: &self.redactor,
            clock: self.clock.as_ref(),
            rng: self.rng.as_ref(),
            cancel,
        };
        let mut cfg = TurnConfig::new(&self.bundle_id, session_id, &self.lane, &self.model_name);
        cfg.trust = trust;
        let mut history = self.history(session_id);
        let before = history.len();
        let result = step(&deps, &cfg, &mut history);
        if matches!(result, Err(TurnError::Model(_))) {
            // A failed model call leaves no half-turn behind to replay into history.
            history.truncate(before);
        }
        let reply = Self::map_result(result);
        self.keep(session_id, history);
        reply
    }
}

impl TurnRunner for CoreTurnRunner {
    /// Written by the turn's own model. The running turn holds its session's history, so the
    /// prompt has the person's unanswered words and the step log but not earlier messages.
    fn presence_reply(&self, brief: &PresenceBrief, cancel: &CancelToken) -> Option<String> {
        presence::write_with_model(
            self.model.as_ref(),
            &self.lane,
            &self.model_name,
            brief,
            &[],
            cancel,
        )
    }

    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        let text = req.text.clone();
        self.drive(
            &req.session_id,
            req.sender.effective,
            &req.cancel,
            move |d, c, h| run_turn_streaming(d, c, h, Message::user_text(text), on_delta),
        )
    }

    fn resume(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> TurnReply {
        self.resume_with_disposition(session_id, decision, cancel)
            .reply
    }

    fn resume_with_disposition(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> ResumeReply {
        let hooks = Hooks::new(vec![], Arc::clone(&self.redactor));
        let deps = TurnDeps {
            model: self.model.as_ref(),
            tools: self.tools.as_ref(),
            hooks: &hooks,
            policy: &self.policy,
            approvals: self.approvals.as_ref(),
            telemetry: self.telemetry.as_ref(),
            redactor: &self.redactor,
            clock: self.clock.as_ref(),
            rng: self.rng.as_ref(),
            cancel,
        };
        let mut cfg = TurnConfig::new(&self.bundle_id, session_id, &self.lane, &self.model_name);
        cfg.trust = decision.actor_trust;
        let answer = ApprovalAnswer {
            checkpoint_id: decision.checkpoint_id.clone(),
            digest: decision.digest.clone(),
            approved: decision.approved,
            actor_trust: decision.actor_trust,
        };
        let mut history = self.history(session_id);
        let before = history.len();
        let report = resume_turn_durable(
            &deps,
            &cfg,
            &mut history,
            &answer,
            TurnObserver::default(),
            None,
        );
        if matches!(report.result, Err(TurnError::Model(_))) && !report.checkpoint_retired {
            history.truncate(before);
        }
        self.keep(session_id, history);
        let checkpoint_unknown = matches!(
            report.result,
            Err(TurnError::Approval(ApprovalError::Unknown(_)))
        );
        let checkpoint_already_claimed = matches!(
            report.result,
            Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
        );
        ResumeReply {
            reply: Self::map_result(report.result),
            disposition: report.disposition,
            checkpoint_retired: report.checkpoint_retired,
            checkpoint_unknown,
            checkpoint_already_claimed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_is_empty_text_or_the_sentinel_in_any_case() {
        for text in ["", "  \n", "NO_REPLY", " no_reply\n", "No_Reply"] {
            assert_eq!(
                TurnReply::from_text(text.into()),
                TurnReply::Silent,
                "{text:?}"
            );
        }
        for text in ["NO_REPLY needed", "no reply", "👍"] {
            assert_eq!(
                TurnReply::from_text(text.into()),
                TurnReply::Text(text.into())
            );
        }
    }

    #[test]
    fn streamed_text_may_become_silent_only_while_it_prefixes_the_sentinel() {
        for text in ["", " ", "N", "no_", "  NO_REPL", "NO_REPLY", "NO_REPLY\n"] {
            assert!(may_become_silent(text), "{text:?}");
        }
        for text in ["Nope", "NO_REPLY.", "NO_REPLY x", "👍", "x"] {
            assert!(!may_become_silent(text), "{text:?}");
        }
    }
}
