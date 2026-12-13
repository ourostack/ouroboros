//! The one turn runner every sense shares. The pipeline hands it a normalized request; it
//! never learns which transport the words came from beyond the bound sender.

use crate::identity::BoundSender;
use crate::media::StagedMedia;
use ouro_core::exec::{
    CancelToken, Clock, ModelExecutor, OsRng, Rng, SystemClock, ToolExecutor, Trust,
};
use ouro_core::hooks::Hooks;
use ouro_core::message::Message;
use ouro_core::policy::{ApprovalAnswer, ApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::TelemetrySink;
use ouro_core::turn::{
    TurnConfig, TurnDeps, TurnError, TurnOutcome, resume_turn, run_turn_streaming,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnReply {
    Text(String),
    NeedsApproval(ApprovalPrompt),
    /// Nothing to say (tool-only turn, empty or cancelled): never send filler.
    Silent,
    Failed {
        retryable: bool,
        outage: bool,
        detail: String,
    },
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
        let reply = match result {
            Ok(TurnOutcome::Completed { text, .. }) if !text.trim().is_empty() => {
                TurnReply::Text(text)
            }
            Ok(TurnOutcome::AwaitingApproval(cp)) => TurnReply::NeedsApproval(ApprovalPrompt {
                summary: format!("Run `{}`", cp.tool_call.name),
                checkpoint_id: cp.id.clone(),
                digest: cp.digest.clone(),
                min_trust: cp.min_approver_trust,
                expires_at_ms: cp.expires_at_ms,
            }),
            Ok(TurnOutcome::Completed { .. } | TurnOutcome::Cancelled) => TurnReply::Silent,
            Ok(other) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: format!("turn ended early: {other:?}"),
            },
            Err(TurnError::Model(e)) => {
                // A failed model call leaves no half-turn behind to replay into history.
                history.truncate(before);
                TurnReply::Failed {
                    retryable: e.is_outage(),
                    outage: e.is_outage(),
                    detail: e.to_string(),
                }
            }
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        };
        self.keep(session_id, history);
        reply
    }
}

impl TurnRunner for CoreTurnRunner {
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
        let answer = ApprovalAnswer {
            checkpoint_id: decision.checkpoint_id.clone(),
            digest: decision.digest.clone(),
            approved: decision.approved,
            actor_trust: decision.actor_trust,
        };
        self.drive(session_id, decision.actor_trust, cancel, move |d, c, h| {
            resume_turn(d, c, h, &answer)
        })
    }
}
