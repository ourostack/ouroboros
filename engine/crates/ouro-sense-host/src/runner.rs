//! The one turn runner every sense shares. The pipeline hands it a normalized request; it
//! never learns which transport the words came from beyond the bound sender.

use crate::host::Host;
use crate::identity::{BoundSender, GroupChat};
use crate::media::StagedMedia;
use crate::relay::Handed;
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
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
    /// The `send_message` arguments that reach this conversation mid-turn, set only when a send
    /// there lands in this same session (not a thread of it, not through another transport).
    pub reply_to: Option<ReplyTo>,
    /// Run without the conversation's stored history, appending what the turn says to it: a
    /// recovery turn after a failure starts clean in case something stored caused it.
    pub clean_context: bool,
    /// The inbound journal key of the message this turn answers, so the turn can tell what came
    /// before it (`None` for a turn no journaled message started).
    pub inbound_key: Option<String>,
}

/// Where `send_message` reaches a turn's own conversation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReplyTo {
    pub sense: String,
    pub conversation_id: String,
    /// The platform id of the message the turn answers (the sense's `transport_meta.message_id`),
    /// which `in_reply_to` takes to answer it inline.
    pub message_id: Option<String>,
    /// That id again when all the turn opens with was written in one reply thread. Otherwise
    /// `None`: an id would start a thread, or answer someone in another's.
    pub in_reply_to: Option<String>,
}

impl ReplyTo {
    /// The exact `send_message` arguments for a word there.
    pub fn arguments(&self) -> Value {
        let mut args = json!({"sense": self.sense, "conversation_id": self.conversation_id});
        if let Some(id) = &self.in_reply_to {
            args["in_reply_to"] = json!(id);
        }
        args
    }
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
    /// Who answered, for friends alone: the turn keeps the trust and the view it asked with.
    pub sender: Option<BoundSender>,
    /// As [`TurnRequest::group`], for friends alone too.
    pub group: Option<GroupChat>,
    /// As [`TurnRequest::reply_to`].
    pub reply_to: Option<ReplyTo>,
}

pub use ouro_core::{SILENT_REPLY, is_silent_reply, may_become_silent};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnReply {
    Text(String),
    NeedsApproval(ApprovalPrompt),
    /// Nothing to say (tool-only turn, empty, [`SILENT_REPLY`] or cancelled): never send filler.
    Silent,
    /// The turn answered with `send_message` to its own chat, so its final text is not sent.
    Sent,
    /// Shutdown interrupted a wait for an earlier send. The saved step is still pending.
    Deferred,
    Refused {
        reason: String,
        already_sent: bool,
    },
    /// The model refused, but this approval owner did not commit that decision.
    RefusalUnconfirmed,
    Failed {
        retryable: bool,
        outage: bool,
        detail: String,
    },
}

pub const REFUSAL_REPLY: &str = "Your message was received, but the model refused the turn. The turn ended before completion. Don’t send it again.";

pub fn refusal_reply(
    store: &ouro_arc::ArcStore,
    key: &str,
    redactor: &SecretRedactor,
    now: u64,
) -> ouro_arc::Result<String> {
    let payload = store.find_payload(
        "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1",
        &[key],
    )?;
    let params = payload.as_ref().map(|payload| &payload["params"]);
    let Some(sent_at) = params
        .and_then(|params| params["sent_at"].as_u64())
        .filter(|sent_at| *sent_at > 0)
    else {
        return Ok(REFUSAL_REPLY.to_string());
    };
    let sequence = store.inbound_sequence(key)?;
    let request = params
        .and_then(|params| params["content_blocks"].as_array())
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let mut details = format!("This concerns only request journal #{sequence}");
    if let Some(text) = (!request.trim().is_empty()).then_some(request.as_str()) {
        let redacted = redactor.redact(text);
        let one_line = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
        // Chosen 2026-12-29 for #5007's requested short quote; 160 characters preserves
        // useful identifying context without turning a refusal notice into a second prompt.
        let mut excerpt: String = one_line.chars().take(160).collect();
        if one_line.chars().count() > 160 {
            excerpt.push('…');
        }
        details.push_str(&format!(" (“{excerpt}”)"));
    }
    let seconds = now.saturating_sub(sent_at) / 1_000;
    let elapsed = if seconds < 60 {
        "just now".to_string()
    } else if seconds < 3_600 {
        format!(
            "{} minute{} ago",
            seconds / 60,
            if seconds / 60 == 1 { "" } else { "s" }
        )
    } else if seconds < 86_400 {
        format!(
            "{} hour{} ago",
            seconds / 3_600,
            if seconds / 3_600 == 1 { "" } else { "s" }
        )
    } else {
        format!(
            "{} day{} ago",
            seconds / 86_400,
            if seconds / 86_400 == 1 { "" } else { "s" }
        )
    };
    details.push_str(&format!(", sent {elapsed}"));
    Ok(format!(
        "{REFUSAL_REPLY} {details}. Later messages are unaffected."
    ))
}

/// A task's prompt is visible in listings. Only name the local journal sequence and
/// a safe label from a bound identity, never a session key or provider explanation.
pub fn refusal_notice(
    store: &ouro_arc::ArcStore,
    key: &str,
    transport: &str,
    sender: Option<(&str, &str)>,
    trust: Trust,
    redactor: &SecretRedactor,
    now: u64,
) -> ouro_arc::Result<ouro_arc::ScheduledTask> {
    let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
    let safe = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
            && redactor.redact(s) == s
    };
    let channel = match transport {
        "mcp" => "MCP",
        "a2a" => "A2A",
        "imessage" | "teams" | "telegram" | "mail" | "cli" => transport,
        _ => "chat",
    };
    let sender = sender.and_then(|(name, id)| [name, id].into_iter().find(|s| safe(s)));
    let who = sender.unwrap_or(if channel == "MCP" {
        "the local MCP client"
    } else {
        "an unidentified sender"
    });
    let message = format!("journal #{}", store.inbound_sequence(key)?);
    Ok(store.wake_task(
        format!("refusal-{digest}"),
        "A model refused a turn".into(),
        format!("The model refused {channel} message `{message}` from {who}. The turn ended before completion. Account for confirmed actions and identify what you still owe the sender. Do not fetch, repeat, reword or retry the request. This is a private notice; do not send another reply automatically."),
        &format!("{trust:?}").to_ascii_lowercase(),
        now,
    ))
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

/// Something the harness noticed and records in the agent's friction queue on its own, such as
/// a chat whose turns keep failing. Its text is already scrubbed of secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrictionNote {
    /// The session the friction happened in.
    pub session_id: String,
    pub component: String,
    pub symptom: String,
    /// Same fingerprint, same record: a repeat adds an occurrence.
    pub fingerprint: String,
    pub evidence: String,
}

/// The busy turn that [`TurnRunner::run_beside`] answers for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Beside {
    /// Its session.
    pub chat: String,
    /// Whether it has read none of the messages, so what they ask may be done here. Otherwise
    /// this turn only looks things up.
    pub takes: bool,
}

/// The chat's replies since this particular line was handed over, oldest first.
pub struct Omission<'a> {
    pub line: Handed<'a>,
    pub got: &'a [String],
}

/// A runner that can durably record one wake for several lines or fail the whole group.
pub trait OmissionBatcher {
    fn left_out_together(
        &self,
        sense: &str,
        conversation_id: &str,
        lines: &[Omission<'_>],
        trust: Trust,
    ) -> Result<(), String>;
}

/// Runs a turn for the host. The host steers and cancels a running turn through the
/// [`CancelToken`] it passes (`TurnRequest::cancel`, or `cancel` on resume): a runner that hands
/// that token to the turn loop gets live steering and barge-in with nothing more to do. Guidance
/// still queued on the token when the runner returns is the host's to settle; a runner leaves it
/// there.
pub trait TurnRunner: Send + Sync {
    /// Runs on the expired heartbeat watch, never on ordinary disconnect. A successful
    /// handshake for this sense, or shutdown, disconnects `cancel` even during backoff.
    fn recover_silent(&self, _host: &Host, _sense: &str, _cancel: std::sync::mpsc::Receiver<()>) {}

    /// Waits for the old Windows foreground tree before taking another attempt.
    /// False only when the server is shutting down.
    #[cfg(windows)]
    fn wait_for_foreground(&self, _session: &str) -> bool {
        true
    }

    /// Waits until a turn can start, as while the model's credential can't be read yet. False
    /// when the runner stops first, which leaves the turn for the next start.
    fn wait_ready(&self) -> bool {
        true
    }

    /// A durable runner can confirm a prior send when a restart separated the turn's
    /// last model step from delivery of its receipt.
    fn already_sent(&self, _session: &str, _key: &str, _to: &ReplyTo) -> Result<bool, String> {
        Ok(false)
    }

    /// The host committed the refusal. A durable runner can now put independent
    /// sends back in the chat without relying on the refused turn's guidance.
    fn refusal_settled(&self, _session: &str) {}

    /// `on_delta` receives text as it is produced; a runner that cannot stream just returns
    /// the final text.
    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply;
    /// The journal key ties decisions and optional side effects to this inbound across retries.
    fn run_inbound(
        &self,
        req: &TurnRequest,
        _key: &str,
        on_delta: &mut dyn FnMut(&str),
    ) -> TurnReply {
        self.run(req, on_delta)
    }
    /// Answers a person whose chat's own turn is busy or stuck, beside that turn. Only its reply
    /// goes out: it shows nothing while it runs, and can't ask for an approval.
    fn run_beside(&self, req: &TurnRequest, _beside: &Beside) -> TurnReply {
        self.run(req, &mut |_| {})
    }
    /// The tool calls the side turn `key` made in `session`, for whoever takes over what it left.
    /// `None` when that can't be known.
    fn did_beside(&self, _session: &str, _key: &str) -> Option<Vec<String>> {
        None
    }
    fn resume(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> TurnReply;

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

    /// The host walked away from the turn it had running in `session`, which may never end. The
    /// runner keeps whatever that turn still does out of the session's history, and lets the
    /// next one start without waiting for it.
    fn abandon(&self, _session: &str) {}

    /// `sense` is about to be handed a message to send; what goes with it can be readied here.
    fn sending(&self, _sense: &str) {}

    /// Sends a message another session handed to a chat whose turn ended without saying it. A
    /// runner that keeps histories records it there too.
    fn send_handed(
        &self,
        host: &Host,
        sense: &str,
        conversation_id: &str,
        handed: &Handed<'_>,
    ) -> Result<(), String> {
        host.send_proactive_with_attachments(
            sense,
            conversation_id,
            handed.in_reply_to,
            handed.text,
            &[],
            handed.key,
        )
        .map(|_| host.pass_on(sense, conversation_id, handed))
    }

    /// Gives a handed message back to the agent to judge: the turn in its chat read it, and the
    /// person has since got `got`, oldest first, which doesn't hold its words. When `unsure`, a
    /// message that may not have arrived does, and won't be sent again. It was written by a
    /// session of `trust`, so the turn it starts has that and no more, and only Family is shown
    /// `got`. An error has the host try again later.
    fn left_out(
        &self,
        _sense: &str,
        _conversation_id: &str,
        _handed: &Handed<'_>,
        _trust: Trust,
        _got: &[String],
        _unsure: bool,
    ) -> Result<(), String> {
        Err("this runner has no agent to wake".into())
    }

    /// Other runners keep their independent per-line outcomes, including retries.
    fn omission_batcher(&self) -> Option<&dyn OmissionBatcher> {
        None
    }

    /// Records `note` where the agent's `report_friction` tool writes. A runner with no friction
    /// queue drops it.
    fn report_friction(&self, _note: &FrictionNote) {}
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
            Err(TurnError::Model(ouro_core::ModelError::Refused(reason))) => TurnReply::Refused {
                reason,
                already_sent: false,
            },
            Err(TurnError::RefusalRetirement(_)) => TurnReply::RefusalUnconfirmed,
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
        for text in [
            "",
            "  \n",
            "NO_REPLY",
            " no_reply\n",
            "No_Reply",
            "NO_REPLY.",
            "NO_REPLY x",
            "NO_REPLY needed",
            "no_reply - nothing to add",
            "NO_REPLY\n\n(thumbs up)",
        ] {
            assert_eq!(
                TurnReply::from_text(text.into()),
                TurnReply::Silent,
                "{text:?}"
            );
        }
        for text in [
            "NO_REPLYING",
            "NO_REPLY_X",
            "NO_REPLY2",
            "no reply",
            "👍",
            "Ok NO_REPLY",
        ] {
            assert_eq!(
                TurnReply::from_text(text.into()),
                TurnReply::Text(text.into())
            );
        }
    }

    #[test]
    fn streamed_text_is_held_back_while_it_prefixes_the_sentinel_or_is_already_silent() {
        for text in [
            "",
            " ",
            "N",
            "no_",
            "  NO_REPL",
            "NO_REPLY",
            "NO_REPLY\n",
            "NO_REPLY.",
            "NO_REPLY x",
            "NO_REPLY needed",
        ] {
            assert!(may_become_silent(text), "{text:?}");
        }
        for text in ["Nope", "NO_REPLYING", "NO_REPLY_", "👍", "x"] {
            assert!(!may_become_silent(text), "{text:?}");
        }
    }
}
