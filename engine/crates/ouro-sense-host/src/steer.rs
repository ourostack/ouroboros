//! Live steering: a follow-up from the person a turn is answering reaches that turn while it
//! runs, before its next model step and before any consequential tool call, instead of waiting
//! behind it in the conversation's queue.
//!
//! A turn's [`CancelToken`](ouro_core::exec::CancelToken) is its mailbox: the host queues
//! guidance on it with `steer`, and the turn loop delivers that guidance as the person's words
//! (see `ouro_core::turn`). The host owns everything around it:
//!
//! * A follow-up steers by default: a sense needs to set nothing, so a person's next message on
//!   Teams, iMessage or any other chat reaches the turn still working on their last one. A
//!   sense keeps a message out of the running turn with `transport_meta.mode = "queue"`
//!   ([`QUEUE_MODE`]), as sense-ahp does for messages its client queued rather than sent as
//!   steering; `"steer"` ([`STEER_MODE`]) asks for the default outright. The host steers only
//!   with words and files ([`guidance`]) from the same person, through the same sense, in the same
//!   session as the running turn, and only when nothing else from them is still waiting: a
//!   person's messages are never reordered, so a follow-up always steers the turn answering
//!   their latest message. A message with files joins once they are read (a voice note is
//!   transcribed), and what they sent after it follows. A
//!   bare reaction doesn't steer, and holds up nothing sent after it. Anything else waits its turn as before.
//! * A host caller steers with [`crate::host::Host::steer_active_turn`].
//! * Guidance a turn never saw is not lost. A message runs next, as its own turn; guidance a
//!   host caller sent is reported as `steer_undelivered`.
//! * A barge-in cancels the running turn and closes its mailbox at once: the turn's reply is
//!   never delivered, and the next message starts a fresh turn.
//!
//! [`crate::host::Host::active_turns_snapshot`] shows each conversation's turn in progress.

use crate::control;
use ouro_sense_sdk::{ContentBlock, InboundParams};
use serde::Serialize;
use serde_json::Value;

/// The `transport_meta.mode` a sense sets to ask outright that an inbound message steer the turn
/// already running in its conversation, rather than wait behind it. A message with no mode
/// steers the same way.
pub const STEER_MODE: &str = "steer";

/// The `transport_meta.mode` a sense sets to keep an inbound message out of the running turn:
/// it waits behind that turn and runs as a turn of its own.
pub const QUEUE_MODE: &str = "queue";

/// The words an inbound message steers with, when its sense lets it (no mode, or
/// [`STEER_MODE`]; [`QUEUE_MODE`] or any other mode waits) and its content can steer: text that
/// is not a control phrase, blank only beside a file, and no reactions or approval answers
/// (those have their own handling and need a turn of their own). `None` means the message runs
/// as its own turn. Whether a running turn takes it is decided when it arrives.
pub fn guidance(p: &InboundParams) -> Option<String> {
    let may_steer = match p.transport_meta.get("mode") {
        None | Some(Value::Null) => true,
        Some(mode) => mode.as_str() == Some(STEER_MODE),
    };
    if !may_steer {
        return None;
    }
    // A file its sense could not fetch is still something they sent.
    let lost = p.transport_meta.get("attachment_errors");
    let files = !p.attachments.is_empty()
        || lost
            .and_then(Value::as_array)
            .is_some_and(|lost| !lost.is_empty());
    let mut lines = Vec::with_capacity(p.content_blocks.len());
    for block in &p.content_blocks {
        match block {
            ContentBlock::Text { text } => lines.push(text.as_str()),
            ContentBlock::Reaction { .. } | ContentBlock::ApprovalAnswer { .. } => return None,
        }
    }
    let text = lines.join("\n");
    if text.trim().is_empty() {
        return files.then(String::new);
    }
    control::classify(&text).is_none().then_some(text)
}

/// One conversation the host is working in, as status surfaces show it. A conversation is
/// listed from the moment its turn is taken up until the last message queued behind it is done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveTurn {
    pub transport: String,
    pub conversation_id: String,
    /// The session the turn in progress belongs to: the conversation, or one of its threads on
    /// transports that keep a session per thread.
    pub session_id: String,
    /// The turn's attempt, counting from 1; `None` while the host is still starting it.
    pub attempt: Option<u32>,
    /// When the host took the turn up (host clock, milliseconds since the Unix epoch).
    pub started_ms: u64,
    /// How long it has stood still ([`ouro_core::CancelToken::still`]); before its model loop
    /// runs, how long ago the host took it up.
    pub still_ms: u64,
    /// How long ago it last made progress, whatever a tool call under way said it may take;
    /// before its model loop runs, how long ago the host took it up.
    pub since_progress_ms: u64,
    /// Whether it only waits for something outside it, such as a refused sign-in
    /// ([`ouro_core::CancelToken::waits`]). It isn't at work then, though it hasn't stood still.
    pub waits: bool,
    /// Journal keys explicitly given to the recovery model loop. Empty on an ordinary turn;
    /// the journal's failed status alone cannot say whether a recovery is still working on it.
    pub recovery_reads: Vec<String>,
    /// Messages waiting behind the turn in progress, with those it was given and hasn't read. They
    /// are answered next if it is stopped.
    pub queued_count: usize,
    /// Whether guidance reaches the turn now: true while its model loop runs and it has not
    /// been cancelled.
    pub steerable: bool,
}

/// What [`crate::host::Host::stop_turn`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedTurn {
    /// The turn, with what waits behind it now.
    pub turn: ActiveTurn,
    /// It ends at its current step. `false` when it has its answer and only hands it over.
    pub cancelled: bool,
}

/// What [`crate::host::Host::steer_active_turn`] did with the guidance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerReceipt {
    /// The session of the running turn the guidance joined. The turn sees it before its next
    /// model step or consequential tool call; if it ends first, the guidance is reported as
    /// `steer_undelivered`, not run.
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SteerError {
    #[error("the guidance is blank")]
    Blank,
    #[error(
        "no turn in `{0}` can take guidance now (none is running, or it is starting, finishing \
         or cancelled); send it as a message instead"
    )]
    NotSteerable(String),
}

/// Splits guidance queued on a turn, oldest first, into what the turn took and what it never
/// saw, given how many pieces were still queued when its mailbox closed. Guidance is taken in
/// arrival order, so what is left is always the newest.
pub(crate) fn split_unseen<T>(mut queued: Vec<T>, unseen: usize) -> (Vec<T>, Vec<T>) {
    let seen = queued.len().saturating_sub(unseen);
    let rest = queued.split_off(seen);
    (queued, rest)
}
