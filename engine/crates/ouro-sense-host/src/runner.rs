//! The one turn runner every sense shares. The pipeline hands it a normalized request; it
//! never learns which transport the words came from beyond the bound sender.

use crate::host::{Host, Said};
use crate::identity::{BoundSender, GroupChat};
use crate::media::StagedMedia;
use crate::relay::{About, Handed};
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
    /// The inbound journal keys of the messages whose requests this turn carries on, its own first
    /// and then those still owed an answer. The first differs from `inbound_key` when that is the
    /// reply that approved, or the key an owed or handed back message came in again under.
    pub answers: Vec<String>,
    /// Who wrote those, by their ids on the sense, when that is several people.
    pub askers: Vec<String>,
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
    /// The turn ended with no words (empty, or cancelled): never send filler. It doesn't say that
    /// the agent chose that.
    Silent,
    /// The agent chose to say nothing: it called `rest` or answered [`SILENT_REPLY`].
    Rested,
    /// The turn answered with `send_message` to its own chat, so its final text is not sent.
    Sent,
    /// Shutdown interrupted a wait for an earlier send. The saved step is still pending.
    Deferred,
    Refused {
        reason: ouro_core::Refusal,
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

/// What someone is told when the model refused the turn their message started. The turn may already
/// have written to them or started something, and what set the refusal off may not be their words, so
/// it claims neither.
pub const REFUSAL_REPLY: &str = "The AI model I run on refused to continue, so I stopped before finishing with your message, and I won’t try it again by myself. Anything I’d already said, done or started still stands.";

/// [`REFUSAL_REPLY`], with what each model `asked` answered when any of them gave its own reason.
pub fn refusal_reply(asked: Option<&str>) -> String {
    with_reasons(REFUSAL_REPLY.to_string(), asked)
}

/// How [`news_refusal_reply`] starts.
const NEWS_REFUSAL_REPLY: &str = "The AI model I run on refused to continue, so I couldn’t ";

/// What a chat is told when no model would tell it the news another session had for it. `about` is
/// the job or reminder the news is of, and `begun` whether they had got something of it. Nobody here
/// wrote it, so it speaks of no message of theirs.
pub(crate) fn news_refusal_reply(
    about: Option<About>,
    begun: bool,
    now_ms: u64,
    asked: Option<&str>,
) -> String {
    let missed = if begun { "finish with" } else { "pass on" };
    let (what, state) = match about {
        Some(About {
            asked_ms,
            repeats: true,
            ..
        }) => {
            let line = format!(
                "{NEWS_REFUSAL_REPLY}{missed} what I do here regularly, which I set up {}. I’ll try it again \
                 at its next time, and I won’t tell you each time it is blocked. Anything already \
                 done still stands.",
                how_long_ago(now_ms, asked_ms)
            );
            return with_reasons(line, asked);
        }
        Some(About {
            asked_ms,
            reminder: true,
            ..
        }) => (
            format!("a reminder I set up {}", how_long_ago(now_ms, asked_ms)),
            "",
        ),
        Some(About {
            asked_ms, stopped, ..
        }) => (
            format!(
                "news of the job I started {}",
                how_long_ago(now_ms, asked_ms)
            ),
            match stopped {
                true => " That job stopped before it was done.",
                false => "",
            },
        ),
        None => ("something I had for this chat".to_string(), ""),
    };
    let line = format!(
        "{NEWS_REFUSAL_REPLY}{missed} {what}.{state} I won’t try to tell you again by myself. Anything already \
         done still stands, so check what was before asking for it again."
    );
    with_reasons(line, asked)
}

fn with_reasons(line: String, asked: Option<&str>) -> String {
    match asked {
        Some(asked) => format!("{line}\n\n{asked}"),
        None => line,
    }
}

/// Such as `8 hours ago`. It is right for somebody whose time zone isn't known, as a date isn't.
fn how_long_ago(now_ms: u64, at_ms: u64) -> String {
    let (n, unit) = match now_ms.saturating_sub(at_ms) / 60_000 {
        0 => return "just now".to_string(),
        m if m < 60 => (m, "minute"),
        m if m < 48 * 60 => (m / 60, "hour"),
        m => (m / (24 * 60), "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// Said after a line about a failed turn that had news of jobs which stopped, handed off at
/// `asked_ms`: those are over, and only telling of them is tried again. `i` is who started them.
pub(crate) fn stopped_jobs(i: &str, asked_ms: &[u64], now_ms: u64) -> String {
    match asked_ms {
        [] => String::new(),
        [at] => format!(
            " The job {i} started {} isn't running any more: it stopped before it was done.",
            how_long_ago(now_ms, *at)
        ),
        many => format!(
            " {} jobs {i} started aren't running any more: they stopped before they were done.",
            many.len()
        ),
    }
}

/// What older builds say, which another agent may still run.
const OLD_REFUSAL_REPLY: &str = "Your message was received, but the model refused the turn. The turn ended before completion. Don’t send it again.";

/// Whether `text` is an agent's own notice of a refusal, which wants no answer.
pub(crate) fn is_refusal_reply(text: &str) -> bool {
    text.starts_with(REFUSAL_REPLY)
        || text.starts_with(NEWS_REFUSAL_REPLY)
        || text == OLD_REFUSAL_REPLY
}

/// One message a turn sent to its chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrote {
    /// The inbound key of the turn that sent it.
    pub by: String,
    /// Its words, empty when it was only files.
    pub text: String,
    /// False when its service hasn't said it arrived.
    pub confirmed: bool,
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
        format!("The model refused {channel} message `{message}` from {who}. The turn ended before completion. Account for confirmed actions and identify what you still owe the sender. Do not repeat, reword or retry the request. This is a private notice; do not send another reply automatically."),
        &format!("{trust:?}").to_ascii_lowercase(),
        now,
    ))
}

impl TurnReply {
    /// A finished turn's text as a reply: [`TurnReply::Silent`] when it is empty, and
    /// [`TurnReply::Rested`] when it is [`SILENT_REPLY`].
    pub fn from_text(text: String) -> Self {
        if text.trim().is_empty() {
            Self::Silent
        } else if is_silent_reply(&text) {
            Self::Rested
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

/// Someone no person has vouched for, who wrote and may be known all the same.
#[derive(Debug, Clone, Copy)]
pub struct Unplaced<'a> {
    pub sense: &'a str,
    pub conversation_id: &'a str,
    /// The session `peek_session` shows their message in.
    pub session: &'a str,
    /// The number or email they wrote from.
    pub address: &'a str,
    /// What the family member's contacts say of it.
    pub saved: Option<&'a str>,
    /// The friend record that has it, which says nothing of who they are.
    pub record: Option<&'a str>,
    /// Whether that record was only made from being in a group together.
    pub from_a_group: bool,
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

/// Where a new message was written, for [`TurnRunner::hears`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hears {
    pub in_group: bool,
    /// It mentions the agent in a way its text doesn't show: Teams takes that out.
    pub to_me: bool,
    /// It answers something the host asked there.
    pub answers: bool,
    /// Its place in the journal: of two that come at once, the older can be heard last.
    pub seq: u64,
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

    /// `text` is all that a new message in `session` says. Called before any turn can read it, so
    /// it mustn't wait on one.
    fn hears(&self, _session: &str, _text: &str, _from: &BoundSender, _at: Hears) {}

    /// The message at `seq` in the journal said yes to what `checkpoint_id` asks. Called as it
    /// comes in, and like [`Self::hears`] it mustn't wait on a turn.
    fn hears_yes(&self, _checkpoint_id: &str, _seq: u64) {}

    /// The same for a sense that hasn't connected since this host started, from
    /// [`Host::expect`].
    fn recover_missing(&self, _host: &Host, _sense: &str, _cancel: std::sync::mpsc::Receiver<()>) {}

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

    /// Whether the turn for `key` would go on from what an earlier attempt saved, without being
    /// shown its message again or what the host puts before it.
    fn goes_on(&self, _session: &str, _key: &str) -> Result<bool, String> {
        Ok(false)
    }

    /// Whether the model's provider refused the agent's sign-in when a turn last asked it, so
    /// messages go unanswered. Senses are told with each heartbeat.
    fn model_refused(&self) -> bool {
        false
    }

    /// False when a turn started now is known to have to wait. Answers at once.
    fn is_ready(&self) -> bool {
        true
    }

    /// A durable runner can confirm a prior send when a restart separated the turn's
    /// last model step from delivery of its receipt.
    fn already_sent(&self, _session: &str, _key: &str, _to: &ReplyTo) -> Result<bool, String> {
        Ok(false)
    }

    /// What every try at the message `message` of `session` sent to the chat `to` with
    /// `send_message`, whichever build ran it, oldest first.
    fn wrote(&self, _session: &str, _message: &str, _to: &ReplyTo) -> Vec<Wrote> {
        Vec::new()
    }

    /// The host committed the refusal. A durable runner can now put independent
    /// sends back in the chat without relying on the refused turn's guidance.
    fn refusal_settled(&self, _session: &str) {}

    /// `on_delta` receives text as it is produced; a runner that cannot stream just returns
    /// the final text. Once it is ready to ask its model it calls [`CancelToken::may_ask`], and
    /// returns [`TurnReply::Silent`] when it may not: the person may still be writing.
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
    /// What the agent is to read in a second look at what `sender` wrote in `session` since its last
    /// one, or since the message `after` when it had none. `None` when nothing calls for one.
    fn second_look(
        &self,
        _session: &str,
        _sense: &str,
        _sender: &BoundSender,
        _after: &str,
    ) -> Option<String> {
        None
    }
    /// The tool calls the side turn `key`, from a version that ran those, made in `session`, for
    /// whoever takes over what it left. `None` when that can't be known.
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

    /// `said`, the words a turn ended with, reached the chat at `to`. Called once a receipt says
    /// so, which can be after a restart, and never for words that were dropped or never confirmed.
    /// When the chat has had messages since that the turn hadn't read, `read` has the ids of those
    /// it had.
    fn arrived(
        &self,
        _to: &ReplyTo,
        _group: Option<&GroupChat>,
        _said: &Said,
        _read: Option<&[String]>,
    ) {
    }

    /// A whole final reply was definitely refused, not merely unconfirmed or partly visible.
    /// The key identifies the exact outbound, including after recovery.
    fn reply_not_sent(&self, _key: &str) -> Result<(), String> {
        Ok(())
    }

    /// A receipt confirms that this turn's streamed words were actually visible.
    fn reply_visible(&self, _turn: &str, _bytes: usize) -> Result<(), String> {
        Ok(())
    }

    /// The host obtained a receipt after the sending turn had already ended.
    fn peer_delivered(
        &self,
        _host: &Host,
        _key: &str,
        _message_id: &str,
        _text: &str,
        _from_session: Option<&str>,
    ) {
    }

    /// Sends a message another session handed to a chat whose turn ended without saying it. A
    /// runner that keeps histories records it there too.
    fn send_handed(
        &self,
        host: &Host,
        sense: &str,
        conversation_id: &str,
        handed: &Handed<'_>,
    ) -> Result<(), String> {
        if sense == "a2a" {
            let delivery = host.send_peer_message(
                conversation_id,
                handed.in_reply_to,
                handed.text,
                handed.key,
                Some(crate::host::PeerSender {
                    session: handed.from,
                    turn: None,
                }),
            )?;
            return match delivery {
                crate::host::PeerDelivery::Delivered { .. } => {
                    host.pass_on(sense, conversation_id, handed);
                    Ok(())
                }
                crate::host::PeerDelivery::Retrying { .. } => {
                    Err("the message is waiting for its busy peer; don't resend it".into())
                }
            };
        }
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

    /// Someone wrote and got no turn, though the agent's family member may well know them. Called
    /// for each of their messages: a runner that can wakes the agent once for each person, to ask
    /// who they are.
    fn unplaced(&self, _who: &Unplaced<'_>) -> Result<(), String> {
        Ok(())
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
        if !req.cancel.may_ask() {
            return TurnReply::Silent;
        }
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
        for text in ["", "  \n"] {
            assert_eq!(TurnReply::from_text(text.into()), TurnReply::Silent);
        }
        for text in [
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
                TurnReply::Rested,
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
