//! Calls one of the agent's machines makes on another: a message or a phone call for a sense only
//! that one has, an end to a watch whose job runs there, or a text to the agent that hasn't come
//! there.
//!
//! The sending copy names the machine that has the sense and leaves the call for it on the
//! bundle's git remote, sealed like the notes. That machine makes the call as its own daemon
//! would, under the call's id, so making it twice sends once, and leaves the answer the same
//! way. Nothing is reserved. Both sides go by the time the call was left: after [`SILENT`] the
//! other machine refuses it, and soon after that the sender stops waiting and says what it
//! doesn't know. The machines' clocks must agree to well within that.
//!
//! Files, a message's or a chat's, go first, sealed, at a ref of their own, so a large one never
//! holds up another call.

use super::*;
use crate::hands::tools::{
    ALREADY_HANDED, TAPBACK_UNCONFIRMED, Tapback, Tried, destination, handed_over, is_same_message,
    key_is_of, phone_key, phoned_by, replayed_elsewhere, said_receipt, says_the_same, sent_key,
    tapback, text_receipt, text_was_handed, unconfirmed_text,
};
use crate::heart::monitors::ANOTHER_MACHINE;
use crate::heart::scheduler::is_occurrence;
use ouro_arc::{SENT_ELSEWHERE, SideEffectRecord, SideEffectStatus};
use ouro_core::{Alive, CancelToken, OsRng, Trust, random_hex};
use ouro_sense_host::host::Host;
use ouro_sense_host::media::OutboundMedia;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Calls for a machine are at `<CALLS><machine>/<id>`, answers for it at `<ANSWERS><machine>/<id>`.
const CALLS: &str = "refs/ouro/calls/";
const ANSWERS: &str = "refs/ouro/answers/";
/// A withdrawn message may have arrived. Keep only its [`Call::route`], outside the inbox any copy
/// reads.
const UNCONFIRMED: &str = "refs/ouro/unconfirmed/";
/// The files of a call are at `<FILES><machine>/<id>`, each named by its place among them.
const FILES: &str = "refs/ouro/files/";
/// How long a call's files may take to go up, and to come down.
/// 3 min: Claude 12-23, the other machine refuses a call and its files after that; derived from
/// [`SILENT`], no real upload was timed.
const FILES_LIMIT: Duration = Duration::from_millis(SILENT);
/// The most that the files of one answer may hold.
/// 74 MiB: Claude 12-24, GitHub refuses a file over 100 MB, and sealing adds a third; derived
const LARGEST: u64 = 74 * 1024 * 1024;
/// The calls this copy hasn't had an answer to.
const KIND_CALLS: &str = "calls_to_copies";
/// The sends this copy said may have gone out, as it couldn't see whether another had made them.
const KIND_DOUBTS: &str = "sends_in_doubt";
/// How often a copy looks for calls: a person is waiting, and a look is one small fetch. Chosen by
/// the agent that wrote this, 2026-12-23, by judgement.
const LOOK_FOR_CALLS: Duration = Duration::from_secs(10);
/// How often a sender looks for its answer. Chosen the same way.
const LOOK_FOR_ANSWER: Duration = Duration::from_secs(2);
/// How long a sender waits: until the other machine refuses the call, and [`BEAT`] for its answer.
const WAIT: u64 = SILENT + BEAT;
/// The same words from the same session mean the same call while it has no receipt. After a day
/// they are new, as an owed message is stale. Chosen by the agent that wrote this, 2026-12-23, by
/// judgement: long enough for an agent to come back to it, short of tomorrow's "good morning".
const SAME_CALL: u64 = 20 * 60 * MINUTE;

/// Why a receipt can't answer for a request: it was for another.
pub(crate) const FOR_ANOTHER: &str = "this key was used for a different message or call";

/// A call for another machine to make.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    #[serde(default)]
    pub tool: For,
    /// The machine that makes it, and what people call it.
    to: String,
    to_name: String,
    from: String,
    /// The session that sends, as [`abroad`] names it.
    pub session: String,
    pub trust: Trust,
    pub input: Value,
    /// The digest of the input, in a [`Self::route`], which has no input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
    /// What its first try was sent under here.
    key: String,
    /// The occurrence asking for this text, before its session is named abroad.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reminder: Option<String>,
    /// The run of a habit or scheduled task that asks. Older builds don't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wake: Option<String>,
    at_ms: u64,
    /// When it was last left for the other machine.
    left_ms: u64,
    /// Its tapback may already be on, so only its text goes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_back: bool,
}

impl Call {
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    fn request_ref(&self) -> String {
        format!("{CALLS}{}/{}", self.to, self.id)
    }

    fn route_ref(&self) -> String {
        format!("{UNCONFIRMED}{}/{}", self.to, self.id)
    }

    /// What stays on the remote once this is taken back: enough to know the same send by, without
    /// what it says.
    fn route(&self) -> Self {
        Self {
            input: Value::Null,
            digest: Some(digest_of(&self.input)),
            ..self.clone()
        }
    }

    fn asks(&self, input: &Value) -> bool {
        match &self.digest {
            Some(digest) => *digest == digest_of(input),
            None => asked(&self.input) == asked(input),
        }
    }

    /// Whether a send of `input` from `session` under `key`, in the run `wake` if it is one, is
    /// this call made again.
    fn is_for(
        &self,
        (session, wake): (&str, Option<&str>),
        key: &str,
        input: &Value,
        now: u64,
    ) -> Result<bool, String> {
        let same = self.session == session && self.asks(input);
        if self.key == key {
            return match same {
                true => Ok(true),
                false => Err("the same key is waiting for an answer to a different call".into()),
            };
        }
        // The window tells when the same words under a NEW key are a new message.
        // It never settles the original call, which a restart may still ask about.
        // Separate wakes can ask for the same words in the same session.
        if !same || self.reminder.is_some() || now.saturating_sub(self.at_ms) >= SAME_CALL {
            return Ok(false);
        }
        match (self.wake.as_deref(), wake) {
            (Some(its), Some(wake)) => Ok(its == wake),
            (None, None) if !has_runs(session) => Ok(true),
            // An older build didn't say, but this run was due only after that one asked.
            (None, Some(wake)) if due(wake).is_some_and(|due| self.at_ms < due) => Ok(false),
            _ => Err("whether an earlier run already sent this can't be told".into()),
        }
    }
}

/// What the receipt of a send or call made under another key says: it was done once, not again for
/// this key, though maybe only when asked about now. It is settled by then, so making the same call
/// again is a new one, unless the caller chose its key. A saved receipt is known by these words, so
/// a build that changes them must still know the old ones.
const OF_AN_EARLIER: &str = "the same one asked for earlier, which had no answer until now. \
     It was done once in all, maybe only just now. To do it again anyway, make the same \
     call again, with a new key if you gave it one.";

/// When the run `wake` of a habit or scheduled task was due.
fn due(wake: &str) -> Option<u64> {
    is_occurrence(wake).then(|| wake.rsplit(':').next()?.parse().ok())?
}

/// Whether each run of a habit or scheduled task is a turn of `session`. A sub-agent of one has a
/// session no other run shares.
fn has_runs(session: &str) -> bool {
    is_occurrence(session) && !session.contains("/sub-")
}

/// Whether another machine may go on with a turn of `session`. One that starts on a machine's own
/// command line, MCP server or Control API stays there, though each machine has one of that name.
fn moves(session: &str) -> bool {
    let kind = session.split(':').next().unwrap_or(session);
    !["api", "cli", "mcp"].contains(&kind)
}

/// The tools one machine can use on another. A call for any other can't be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum For {
    #[default]
    SendMessage,
    VoiceCall,
    CancelScheduledTask,
    TuneHabit,
    PeekSession,
    SteerSession,
    Whereabouts,
    ReadChat,
    ListScheduledTasks,
    SentMessageStatus,
    /// Looks up a previous tapback on its executor. Never a request to send.
    TapbackReceipt,
    /// No tool: [`texts`] answers it.
    TakeText,
    /// No tool: the host asks who is in a chat ([`crate::hands::contacts`]).
    ContactCards,
}

impl For {
    pub fn tool(self) -> &'static str {
        match self {
            Self::SendMessage => "send_message",
            Self::VoiceCall => "voice_call",
            Self::CancelScheduledTask => "cancel_scheduled_task",
            Self::TuneHabit => "tune_habit",
            Self::PeekSession => "peek_session",
            Self::SteerSession => "steer_session",
            Self::Whereabouts => "whereabouts",
            Self::ReadChat => "read_chat",
            Self::ListScheduledTasks => "list_scheduled_tasks",
            Self::SentMessageStatus => "sent_message_status",
            Self::TapbackReceipt => "tapback_receipt",
            Self::TakeText => "take_text",
            Self::ContactCards => "contact_cards",
        }
    }

    /// Whether making the same call twice does no more than making it once, whatever senses are up.
    fn is_safe_again(self) -> bool {
        !matches!(self, Self::SendMessage | Self::VoiceCall)
    }

    /// Whether it can take a minute (a phone rings, Find My opens, a chat is long), which no other
    /// call waits for.
    fn is_slow(self) -> bool {
        matches!(
            self,
            Self::VoiceCall | Self::Whereabouts | Self::ReadChat | Self::ContactCards
        )
    }

    /// That it certainly didn't happen, and why.
    fn undone(self, why: impl std::fmt::Display) -> NoReceipt {
        let nothing = match self {
            Self::VoiceCall => "Nobody was called",
            Self::TuneHabit => "No habit was changed",
            _ => "Nothing was sent",
        };
        NoReceipt {
            why: format!("{why}. {nothing}."),
            never_sent: true,
        }
    }

    fn unknown(self, why: impl std::fmt::Display) -> NoReceipt {
        let rest = match self {
            Self::VoiceCall => {
                "so the phone may have rung. Making the same call again from this session, with the \
                 same number and purpose, asks about this one and doesn't ring twice; anything else \
                 is a new call."
            }
            Self::TuneHabit => {
                "so the habit's status may have changed there. Repeating the same `tune_habit` \
                 status is safe."
            }
            _ => {
                "so it may have gone out. Sending the same message again from this session, with the \
                 same files if it had any, asks about this one and doesn't send a second; anything \
                 else is a new message."
            }
        };
        NoReceipt {
            why: format!("{why}, {rest}"),
            never_sent: false,
        }
    }

    pub(crate) fn blocked(self, why: String) -> NoReceipt {
        let check = match self {
            Self::VoiceCall => "check before calling again",
            Self::TuneHabit => "retry the same `tune_habit` status there",
            _ => "check the chat with `peek_session` before sending again",
        };
        NoReceipt {
            why: format!("Stopped: {why}; {check}."),
            never_sent: false,
        }
    }

    fn did_it(self) -> &'static str {
        match self {
            Self::VoiceCall => "made this call",
            Self::TuneHabit => "changed this habit",
            _ => "sent this",
        }
    }
}

/// How a call that was left for another machine ended.
enum End {
    Said(Result<String, NoReceipt>),
    /// This try never got there, and why.
    Never(String),
    /// A message was taken back, for this machine sends none now.
    Paused,
    Silent,
}

/// A watch another machine keeps.
pub struct Watch {
    /// The machine, as people call it.
    pub on: String,
    /// Whether it is still kept there, including a paused watch.
    pub runs: Option<bool>,
    pub paused: bool,
    /// It was cancelled while its machine couldn't be heard, and nothing says it has stopped.
    pub cancelled: bool,
    pub expires_at_ms: Option<u64>,
    /// Its machine can be heard, and has or may have a wake that it works on past the expiry.
    pub waking: bool,
    /// Its machine's id, whether or not it can be asked.
    home: String,
    /// That machine's build is known to read a cancel left in the notes.
    reads_cancels: bool,
    /// Whether the watch is known to be that machine's.
    known: bool,
    /// It is up, but its build takes no call to end a watch.
    too_old: bool,
    /// Its id, when it can be asked.
    machine: Option<String>,
}

/// Why a watch wasn't cancelled on its machine.
pub struct NotCancelled {
    pub why: String,
    /// That machine couldn't be heard, so the cancel can still be left for it. One that is up
    /// must be known to read it.
    pub unheard: bool,
}

impl Watch {
    fn on(peer: &Peer, id: &str, now: u64, cancelled: &BTreeSet<String>) -> Self {
        let (up, takes) = (peer.alive(now), peer.note.watches.is_some());
        let watched = peer.note.watching.iter().find(|w| w.id == id);
        let runs = (up && takes).then(|| peer.keeps(id));
        // One that runs on under a build that reads no cancels isn't said to be cancelled.
        let goes_on = runs == Some(true) && !peer.note.takes_cancels;
        Self {
            on: peer.note.name.clone(),
            runs,
            paused: up && watched.is_some_and(|w| w.paused),
            cancelled: cancelled.contains(id) && !goes_on && runs != Some(false),
            expires_at_ms: watched.and_then(|w| w.ends_at_ms.or(w.expires_at_ms)),
            waking: up && watched.is_none_or(|w| w.expires_at_ms.is_none()),
            home: peer.note.machine.clone(),
            reads_cancels: peer.note.takes_cancels,
            known: true,
            too_old: up && !takes,
            machine: (up && takes).then(|| peer.note.machine.clone()),
        }
    }
}

impl Watch {
    /// What is known of the job of one cancelled while its machine couldn't be heard.
    pub fn unconfirmed(&self) -> String {
        format!(
            "not confirmed stopped: {} hasn't said that it stopped it.",
            self.on
        )
    }
}

impl Peer {
    /// Whether its note lists watch `id`.
    pub(super) fn keeps(&self, id: &str) -> bool {
        self.note.watches.iter().flatten().any(|w| w == id)
    }
}

/// Another of the agent's machines, as one that looks for a session needs to know it.
pub struct SessionMachine {
    pub machine: String,
    /// As people call it.
    pub name: String,
    /// Why it can't be asked now.
    pub cant: Option<String>,
}

/// Why another machine didn't do what it was asked.
pub struct NotThere {
    pub why: String,
    /// It answered, and that is what it said.
    pub said: bool,
}

/// Why one machine had no answer.
#[derive(Debug, Clone)]
pub(crate) struct Unanswered {
    /// Its id; `None` when what can't be read doesn't say whose it is.
    pub machine: Option<String>,
    pub name: String,
    pub why: String,
    /// It answered, and that is what it said.
    pub said: bool,
}

/// Whether `input`, a call's, sends files.
fn has_files(input: &Value) -> bool {
    input["attachments"]
        .as_array()
        .is_some_and(|files| !files.is_empty())
}

/// Ends why a machine that was asked isn't known to have answered.
pub(crate) const NO_ANSWER: &str = " didn't answer";

/// Begins why the files of an answer that came couldn't be brought here.
pub(crate) const NO_FILES: &str = "the answer came, but not its files";

/// Whether `call`'s answer has files, a chat's.
fn wants_files(tool: For, input: &Value) -> bool {
    tool == For::ReadChat && input["files"].is_string()
}

/// `session` as another machine knows it, never taken for one of its own.
const ABROAD: &str = " on another machine";

pub(crate) fn abroad(session: &str) -> String {
    format!("{session}{ABROAD}")
}

/// The session of another machine that `session` is ([`abroad`]), as that machine knows it.
pub(crate) fn from_abroad(session: &str) -> Option<&str> {
    session.strip_suffix(ABROAD)
}

/// Whether a call in `session` was made here for another machine.
pub(crate) fn is_abroad(session: &str) -> bool {
    session.ends_with(ABROAD)
}

/// The same whichever machine asks, even after a different one takes over the turn.
pub(crate) fn dispatch_id(session: &str, key: &str) -> String {
    let id = Sha256::digest(format!("{session}\n{key}"));
    id[..16].iter().map(|b| format!("{b:02x}")).collect()
}

fn is_tapback_send(key: &str, input: &Value) -> bool {
    !matches!(tapback(input), Ok(None))
        || (key.starts_with("tool:send_message:") || key.starts_with("tool:react:"))
            && key.ends_with(Tapback::KEY_SUFFIX)
}

/// What became of a call with a tapback when another machine started the turn first.
pub(crate) enum Takeover {
    /// None did.
    Ours,
    /// It says what came of the call, or why it can't tell whether the text went.
    Did(Result<String, String>),
    /// It has no record of the call, or can't be asked.
    Unknown,
}

/// A machine's answer when it has no record of the call it was asked about.
const NO_RECORD: &str = "null";

/// Why there is no receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoReceipt {
    pub why: String,
    /// The message certainly didn't go out, or nobody's phone rang.
    pub never_sent: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Answer {
    id: String,
    /// Which time it was asked: one that failed then says nothing of a later try.
    left_ms: u64,
    said: Result<String, NoReceipt>,
}

/// What this copy knows of calls.
#[derive(Default)]
pub(super) struct Calls {
    makes: std::sync::OnceLock<std::sync::Weak<Daemon>>,
    /// Its own, since the notes clear theirs to say goodbye.
    stop: AtomicBool,
    /// One read of this machine's answers serves every caller already waiting for it.
    reading: Mutex<Option<Arc<AnswerRead>>>,
    /// The answers given since this daemon started and whether they were left, by the call's id
    /// and when it was left: one left again after its answer was dropped is answered again.
    answers: Mutex<HashMap<(String, u64), (Answer, bool)>>,
    /// The files of the calls to make, by the call's id: `None` while they come down.
    files: Mutex<HashMap<String, Option<Files>>>,
    /// Slow calls by id and forwarded reminders by send key. Only a live dispatch
    /// can still enqueue a relay after the admission deadline.
    in_flight: Mutex<HashSet<String>>,
    /// Why a send can't go out here yet, by its key, for [`Copies::send_through_another`] to say:
    /// a second look could find that it may.
    held: Mutex<HashMap<String, String>>,
    /// When a look at the calls on the remote last failed.
    look_failed: Mutex<Option<(u64, String)>>,
    /// No send that is over is known to be on the remote still ([`Copies::take_back_finished`]).
    tidied: AtomicBool,
    /// Some files came down, or a slow call has its answer, since the last look.
    look_now: AtomicBool,
    /// The waits for an answer going on now, for [`Copies::looked_for_answers`].
    waits: Mutex<Vec<std::sync::Weak<AtomicU64>>>,
}

/// A call's files, for as long as their folder is kept, and its input, which names them.
type Files = (tempfile::TempDir, Value);

#[derive(Default)]
struct AnswerRead {
    result: Mutex<Option<Result<Vec<Answer>, String>>>,
    ready: Condvar,
}

impl Calls {
    /// A wait for an answer, over once this is dropped. It holds when its last whole look began.
    fn wait(&self) -> Arc<AtomicU64> {
        let wait = Arc::default();
        let mut waits = lock(&self.waits);
        waits.retain(|w| w.strong_count() > 0);
        waits.push(Arc::downgrade(&wait));
        wait
    }

    pub(super) fn sending(&self, key: &str) -> bool {
        lock(&self.in_flight).contains(key)
    }

    /// Whether this copy makes other copies' calls.
    pub(super) fn made_here(&self) -> bool {
        self.makes.get().is_some()
    }

    pub(super) fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// The daemon this copy is of, which a thread of its own keeps.
    pub(super) fn daemon(&self) -> Option<Arc<Daemon>> {
        self.makes.get()?.upgrade()
    }
}

impl Copies {
    /// Ask only the copy named by a recorded send, never broadcast the receipt.
    pub(crate) fn sent_message_status(
        &self,
        receipt: &Value,
        session: &str,
        trust: Trust,
        input: &Value,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let id = receipt["via_machine"].as_str().ok_or(
            "This older receipt does not identify the sending copy. Look it up from its original sending machine.",
        )?;
        let machine = self
            .session_machines()
            .into_iter()
            .find(|machine| machine.machine == id)
            .ok_or("The copy that sent this message cannot be reached.")?;
        let state = lock(&self.state);
        let peer = state
            .peers
            .get(&machine.machine)
            .ok_or("The copy that sent this message is not reachable.")?;
        if let Some(why) = peer.quiet(self.clock.now_ms()) {
            return Err(format!("{} cannot be reached: {why}", machine.name));
        }
        if !peer.note.answers.as_ref().is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool == For::SentMessageStatus.tool())
        }) {
            return Err(format!(
                "{} does not support this status lookup. Update that copy to check the message.",
                machine.name
            ));
        }
        drop(state);
        self.ask_there(
            For::SentMessageStatus,
            (&machine.machine, &machine.name),
            "",
            session,
            trust,
            input,
            cancel,
        )
        .map_err(|why| why.why)
    }

    /// Ends the waits for other machines' answers, and making their calls.
    pub(crate) fn stop_calls(&self) {
        self.calls.stop.store(true, Ordering::SeqCst);
        if let Some(read) = lock(&self.calls.reading).as_ref() {
            read.ready.notify_all();
        }
    }

    /// Has `daemon` make the calls other copies leave for this machine.
    pub fn make_calls_with(&self, daemon: &Arc<Daemon>) {
        let _ = self.calls.makes.set(Arc::downgrade(daemon));
    }

    /// The machines, by name, where each sense of the agent is connected now, other than here.
    pub fn senses_elsewhere(&self) -> BTreeMap<String, Vec<String>> {
        let now = self.clock.now_ms();
        let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for peer in lock(&self.state).peers.values().filter(|p| p.alive(now)) {
            for sense in &peer.note.senses {
                let on = found.entry(sense.clone()).or_default();
                on.push(peer.note.name.clone());
            }
        }
        found
    }

    /// Whether the chats of `sense` go on without this machine: it isn't connected here, and
    /// another machine had it when it was last heard.
    pub fn is_elsewhere(&self, host: Option<&Host>, sense: &str) -> bool {
        let now = self.clock.now_ms();
        let had = |p: &Peer| {
            let listed = p.senses.get(sense);
            now.saturating_sub(p.moved_ms) < FORGOTTEN
                && listed.is_some_and(|at| p.moved_ms.saturating_sub(*at) < SILENT)
        };
        host.is_none_or(|h| !h.is_connected(sense)) && lock(&self.state).peers.values().any(had)
    }

    /// `peek_session` or `steer_session` with `input`, on the machine that has `sense`, or why
    /// there is no word of it.
    pub fn in_chat_there(
        &self,
        tool: For,
        sense: &str,
        session: &str,
        trust: Trust,
        input: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, String> {
        let (to, on) = self.who_has(tool, sense, false, self.clock.now_ms())?;
        let has = format!(" has `{sense}` and");
        self.in_session_on(tool, (&to, &on), &has, session, trust, input, cancel)
            .map_err(|e| e.why)
    }

    /// The same on the machine `to`, an id and a name. `has` is what it is said to have.
    #[allow(clippy::too_many_arguments)]
    pub fn in_session_on(
        &self,
        tool: For,
        to: (&str, &str),
        has: &str,
        session: &str,
        trust: Trust,
        input: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, NotThere> {
        let said = self.ask_there(tool, to, has, session, trust, input, cancel)?;
        let mut said: Value = serde_json::from_str(&said).map_err(|e| NotThere {
            why: e.to_string(),
            said: true,
        })?;
        said["on"] = json!(to.1);
        Ok(said)
    }

    /// What `tool` says on the machine `to`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ask_there(
        &self,
        tool: For,
        to: (&str, &str),
        has: &str,
        session: &str,
        trust: Trust,
        input: &Value,
        cancel: &CancelToken,
    ) -> Result<String, NotThere> {
        let on = to.1;
        let why = match self.ask_once(tool, to, session, trust, input, cancel) {
            End::Said(Ok(said)) => return Ok(said),
            End::Said(Err(e)) => {
                return Err(NotThere {
                    why: format!("{on}{has} said: {}", e.why),
                    said: true,
                });
            }
            End::Never(why) => format!("{on}{has} couldn't be asked ({why})"),
            End::Paused | End::Silent if tool == For::SteerSession => format!(
                "{on}{has} hasn't said whether it passed this on, so it may have. Look with \
                 `peek_session` before you steer again: once {on} answers, it lists the note if it \
                 got there"
            ),
            End::Paused | End::Silent => format!("{on}{has}{NO_ANSWER}"),
        };
        Err(NotThere { why, said: false })
    }

    /// What `tool` says on another machine that has what it reads, and that machine's name; or
    /// why none did, which is empty when none has it.
    pub fn ask_elsewhere(
        &self,
        tool: For,
        session: &str,
        trust: Trust,
        input: &Value,
        cancel: &CancelToken,
    ) -> Result<(String, String), String> {
        self.ask_the_rest(tool, session, trust, input, &mut BTreeMap::new(), cancel)
            .map(|((_, name), said)| (name, said))
            .map_err(|there| {
                let why: Vec<_> = there.into_iter().map(|u| u.why).collect();
                why.join("; ")
            })
    }

    /// The same, without asking the machines in `told` again. It holds why each that answered had
    /// nothing, by the machine's id, and those that answer so now are added. The one that has it is
    /// given by its id and name.
    pub(crate) fn ask_the_rest(
        &self,
        tool: For,
        session: &str,
        trust: Trust,
        input: &Value,
        told: &mut BTreeMap<String, String>,
        cancel: &CancelToken,
    ) -> Result<((String, String), String), Vec<Unanswered>> {
        let (mut able, mut why) = (Vec::new(), Vec::new());
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let recent = |p: &&Peer| now.saturating_sub(p.moved_ms) < FORGOTTEN;
        // Only the one that lists it, when one does.
        let keeps = |p: &Peer| input["id"].as_str().is_some_and(|id| p.keeps(id));
        let kept = state.peers.values().filter(recent).any(keeps);
        // Only the one `read_chat` was told to read from.
        let from = input["from"]
            .as_str()
            .map(|from| from.trim().to_lowercase());
        let from = from.filter(|from| tool == For::ReadChat && !from.is_empty());
        let meant = |p: &Peer| {
            let name = p.note.name.to_lowercase();
            (from.as_ref()).is_none_or(|f| *f == name || f.ends_with(&format!(" on {name}")))
        };
        let peers = state.peers.values().filter(recent);
        for p in peers.filter(|p| (!kept || keeps(p)) && meant(p)) {
            let name = &p.note.name;
            let has = p.note.answers.as_ref();
            let mut cannot = |said, reason| {
                why.push(Unanswered {
                    machine: Some(p.note.machine.clone()),
                    name: name.clone(),
                    why: reason,
                    said,
                });
            };
            if let Some(told) = told.get(&p.note.machine) {
                cannot(true, told.clone());
            } else if has.is_some_and(|tools| !tools.iter().any(|t| t == tool.tool())) {
                // Its iMessage sense is what looks in Find My.
                if tool == For::Whereabouts && p.senses.contains_key("imessage") {
                    cannot(
                        false,
                        format!("{name}'s iMessage sense can't look in Find My now"),
                    );
                } else if tool == For::ListScheduledTasks {
                    cannot(
                        false,
                        format!("{name}'s Ouro is too old to show its tasks here; update it there"),
                    );
                }
            } else if let Some(quiet) = p.quiet(now) {
                cannot(false, format!("{name} can't be asked: {quiet}"));
            } else if has.is_none() {
                cannot(
                    false,
                    format!(
                        "{name}'s Ouro is too old to say whether it can answer; update it there"
                    ),
                );
            } else {
                able.push((p.note.machine.clone(), name.clone()));
            }
        }
        why.extend(state.cant_tell(now).map(|unread| Unanswered {
            machine: None,
            name: String::new(),
            why: format!("what another of your machines says can't be read here ({unread})"),
            said: false,
        }));
        drop(state);
        for (id, name) in able {
            if cancel.is_cancelled() {
                break;
            }
            match self.ask_there(tool, (&id, &name), "", session, trust, input, cancel) {
                Ok(said) => return Ok(((id, name), said)),
                Err(e) => {
                    if e.said {
                        told.insert(id.clone(), e.why.clone());
                    }
                    why.push(Unanswered {
                        machine: Some(id),
                        name,
                        why: e.why,
                        said: e.said,
                    });
                }
            }
        }
        Err(why)
    }

    /// Applies a habit status change to every recent copy that can receive calls. The operation
    /// is safe to repeat, so a missing receipt is reported for that copy without undoing changes
    /// already acknowledged by the others.
    pub fn tune_habit_on_others(
        &self,
        session: &str,
        input: &Value,
        trust: Trust,
        cancel: &CancelToken,
    ) -> Result<Vec<String>, String> {
        let now = self.clock.now_ms();
        let (targets, mut failures) = {
            let state = lock(&self.state);
            let mut targets = Vec::new();
            let mut failures = state
                .cant_tell(now)
                .map(|why| vec![format!("another copy can't be reached ({why})")])
                .unwrap_or_default();

            for peer in state
                .peers
                .values()
                .filter(|peer| now.saturating_sub(peer.moved_ms) < FORGOTTEN)
            {
                if !peer.alive(now) {
                    failures.push(format!(
                        "{} can't be reached and may still run this habit",
                        peer.note.name
                    ));
                } else if !peer.note.takes_calls
                    || !peer.note.answers.as_ref().is_some_and(|answers| {
                        answers.iter().any(|tool| tool == For::TuneHabit.tool())
                    })
                {
                    failures.push(format!(
                        "{} can't receive habit changes from this Ouro; update it there",
                        peer.note.name
                    ));
                } else {
                    targets.push((peer.note.machine.clone(), peer.note.name.clone()));
                }
            }
            (targets, failures)
        };

        let results = std::thread::scope(|scope| {
            targets
                .iter()
                .map(|(machine, name)| {
                    scope.spawn(move || {
                        self.in_session_on(
                            For::TuneHabit,
                            (machine, name),
                            "",
                            session,
                            trust,
                            input,
                            cancel,
                        )
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .zip(targets.iter())
                .map(|(call, (_, name))| (name.clone(), call.join()))
                .collect::<Vec<_>>()
        });

        let mut changed_on = Vec::new();
        for (name, result) in results {
            match result {
                Ok(Ok(result))
                    if input["status"] == "paused"
                        && result["status"] == "paused"
                        && result[crate::heart::schedule_tools::HABIT_STATUS_REVISION]
                            != input[crate::heart::schedule_tools::HABIT_STATUS_REVISION] =>
                {
                    failures.push(format!(
                        "{name} did not confirm this pause's reason and end"
                    ));
                }
                Ok(Ok(result))
                    if result["status"]
                        .as_str()
                        .zip(input["status"].as_str())
                        .is_some_and(|(actual, requested)| {
                            actual.eq_ignore_ascii_case(requested)
                        }) =>
                {
                    changed_on.push(name)
                }
                Ok(Ok(result)) => failures.push(format!(
                    "{name} retained status `{}` instead of `{}`",
                    result["status"].as_str().unwrap_or("unknown"),
                    input["status"].as_str().unwrap_or("requested")
                )),
                Ok(Err(error)) => failures.push(format!("{name}: {}", error.why)),
                Err(_) => failures.push(format!("{name} did not finish the habit change")),
            }
        }
        if failures.is_empty() {
            Ok(changed_on)
        } else {
            Err(format!(
                "This copy's habit status changed, but not every other copy confirmed it: {}. \
                 A copy that didn't confirm may still run the habit; retry the same `tune_habit` \
                 status on each named copy.",
                failures.join("; ")
            ))
        }
    }

    /// The agent's other machines, and whether each can be asked about its sessions.
    pub fn session_machines(&self) -> Vec<SessionMachine> {
        let (state, now) = (lock(&self.state), self.clock.now_ms());
        let peers = state.peers.values();
        peers
            .filter(|p| now.saturating_sub(p.moved_ms) < FORGOTTEN)
            .map(|p| SessionMachine {
                machine: p.note.machine.clone(),
                name: p.note.name.clone(),
                cant: p.quiet(now).or_else(|| {
                    let old = "its Ouro is too old to read or steer a session for another machine";
                    (!p.note.takes_session_calls).then(|| old.into())
                }),
            })
            .collect()
    }

    /// When this machine last began a turn of one of `sessions`, and when each other machine did,
    /// by its id, as its last note tells it. A turn both have the same record of came with a
    /// copied database, and says nothing of where the session went on.
    pub fn last_ran(&self, sessions: &[&str]) -> (u64, HashMap<String, u64>) {
        let ran = |t: &&RecentTurn| sessions.contains(&t.chat.as_str());
        let theirs: Vec<(String, RecentTurn)> = lock(&self.state)
            .peers
            .values()
            .flat_map(|p| p.note.turns.iter().map(move |t| (p, t)))
            .filter(|(_, t)| ran(t))
            .map(|(p, t)| (p.note.machine.clone(), t.clone()))
            .collect();
        if theirs.is_empty() {
            return (0, HashMap::new());
        }
        // As far back as the oldest note still heard goes.
        let since = self.clock.now_ms().saturating_sub(FORGOTTEN + NOTE_WINDOW);
        let ours = self.store.recent_turns(since, u32::MAX).unwrap_or_default();
        let ours: HashMap<&str, u64> = ours
            .iter()
            .filter(ran)
            .map(|t| (t.key.as_str(), t.started_ms.unwrap_or(0)))
            .collect();
        let mut last = HashMap::new();
        for (machine, turn) in &theirs {
            let began = turn.started_ms.unwrap_or(0);
            if ours.get(turn.key.as_str()) != Some(&began) {
                let at = last.entry(machine.clone()).or_insert(0);
                *at = began.max(*at);
            }
        }
        (ours.into_values().max().unwrap_or(0), last)
    }

    /// What people call this machine.
    pub fn name(&self) -> &str {
        &self.place.name
    }

    /// Whether people call this machine `on`, or that is its id.
    pub fn is_here(&self, on: &str) -> bool {
        self.place.machine == on || self.place.name.eq_ignore_ascii_case(on)
    }

    /// Whether the call made under `key` was already left for another machine, or may have been.
    pub fn left_already(&self, session: &str, key: &str, input: &Value) -> bool {
        !matches!(self.unanswered(&abroad(session), key, input), Ok(None))
    }

    /// Whether this send may have gone out already for a machine whose turn this one took over.
    pub(crate) fn may_be_out(&self, session: &str, key: &str, input: &Value) -> bool {
        lock(&self.calls.held).contains_key(key)
            || self.left_already(session, key, input)
            || !matches!(self.as_receiver(session, key, input), Ok(None))
    }

    /// Whether to consult [`Self::send_through_another`]: the sense isn't connected here,
    /// or a previous call must be accounted for before either machine can send.
    pub fn carries(&self, connected: bool, session: &str, key: &str, input: &Value) -> bool {
        // One a warning stopped before it was read says nothing of this try.
        lock(&self.calls.held).remove(key);
        // Keep a pending call on its original path. send_through_another checks both keys
        // before leaving anything, and reports a call record it cannot read.
        if self.left_already(session, key, input) {
            return true;
        }
        let (others, unheard) = {
            let state = lock(&self.state);
            let others = !state.peers.is_empty() || !state.unread.is_empty();
            (others, state.cant_tell(self.clock.now_ms()).is_some())
        };
        match self.store.get_side_effect(key) {
            Ok(Some(t)) if t.action == SENT_ELSEWHERE => true,
            Ok(None) if !matches!(self.as_receiver(session, key, input), Ok(None)) => true,
            // The sense may have come here since the machine that had this turn asked another.
            Ok(None)
                if connected
                    && (others || unheard || !self.doubts(session, key, input).is_empty()) =>
            {
                match self.left_by_another(session, key, input, false, &CancelToken::new()) {
                    Ok(left) => left.is_some(),
                    Err(why) => {
                        lock(&self.calls.held).insert(key.into(), why);
                        true
                    }
                }
            }
            Ok(tried) => others && !connected && tried.is_none_or(|t| t.receipt.is_some()),
            // Stay on the same key: the local journal refuses an unreadable row, and says
            // whether a cleared one may start again.
            Err(_) => false,
        }
    }

    /// Only a missing message permits a handoff. Even `cleared` can be a terminal refusal
    /// or an old unconfirmed send; a peer would try it under a different key. A receipt
    /// answers only the request it was for, since a caller may use a key again.
    fn before_handoff(
        &self,
        tool: For,
        key: &str,
        input: &Value,
    ) -> Result<Option<String>, String> {
        let (row, sent) =
            (self.store.get_side_effect_and_payload(key)).map_err(|e| e.to_string())?;
        let Some(row) = row else {
            if tool == For::SendMessage
                && !self.store.send_never_left(key).map_err(|e| e.to_string())?
            {
                return Err("an earlier send has delivery evidence outside the journal".into());
            }
            return Ok(None);
        };
        if tool == For::VoiceCall && row.status == SideEffectStatus::Cleared {
            return Ok(None);
        }
        let receipt = (row.receipt.as_ref()).ok_or("an earlier attempt here has no receipt")?;
        // `None` when it can't be told.
        let (same, said) = match (tool, row.action.as_str()) {
            (For::SendMessage, ouro_sense_sdk::method::OUTBOUND) => (
                // A key made from the message settles what the row can't: its sense or chat may
                // have moved since.
                match sent.and_then(|sent| self.is_of(&row, &sent.payload, input)) {
                    Some(false) => Some(false),
                    known => key_is_of(key, input).or(known),
                },
                said_receipt(input, receipt).to_string(),
            ),
            (For::SendMessage, SENT_ELSEWHERE) => {
                // Its digest is the receipt's own, which names the chat but not the words: those
                // are in the key, unless a caller chose it.
                let chat = |v| destination(v).map(|to| (to.sense, to.conversation_id));
                let chats = chat(input).ok().zip(chat(receipt).ok());
                let same = chats.map(|(asked, went)| asked == went);
                let (of, mut said) = (key_is_of(key, input), receipt.clone());
                if of.is_none() {
                    let first = "the first message sent with this key, whose words aren't kept \
                                 here; if yours differ, they weren't sent, so use a new key";
                    said["receipt_of"] = match said["receipt_of"].as_str() {
                        // Another machine's may say the first already.
                        Some(note) if note.ends_with(OF_AN_EARLIER) => {
                            json!(format!("{first}. It got the receipt of {OF_AN_EARLIER}"))
                        }
                        _ => json!(first),
                    };
                }
                (
                    of.filter(|of| !of).or(same),
                    replayed_elsewhere(said).to_string(),
                )
            }
            (For::VoiceCall, "voice_call") => {
                let digest = Sha256::digest(phoned_by(input));
                (
                    Some(row.digest == format!("{digest:x}")),
                    receipt.to_string(),
                )
            }
            // A phone call's key is made from the number and the purpose.
            (_, SENT_ELSEWHERE) => (Some(true), receipt.to_string()),
            _ => return Err("this key belongs to a different action".into()),
        };
        match same {
            Some(true) => Ok(Some(said)),
            Some(false) => Err(FOR_ANOTHER.into()),
            None => {
                Err("nothing says whether an earlier message with this key was this one".into())
            }
        }
    }

    /// Whether `row`, which journaled `payload`, is of the message `input` sends, whose files are
    /// named by what they hold. `None` when only where it went, or the row, is in question: a
    /// sense's transport or an agent's address may have changed since.
    fn is_of(&self, row: &SideEffectRecord, payload: &Value, input: &Value) -> Option<bool> {
        let to = destination(input).ok()?;
        let host = self.calls.daemon().and_then(|d| d.sense_host());
        let address = host.map_or_else(
            || (to.sense.into(), to.conversation_id.into()),
            |h| h.goes_to(to.sense, to.conversation_id),
        );
        let list = |v: &Value| v["attachments"].as_array().cloned().unwrap_or_default();
        let (went, asked) = (list(payload), list(input));
        let same_file = |(went, asked): (&Value, &Value)| {
            let handle = asked["sha256"].as_str().and_then(OutboundMedia::handle_of);
            handle.is_some_and(|h| went["handle"] == h) && went["name"] == asked["name"]
        };
        let same_files = went.len() == asked.len() && went.iter().zip(&asked).all(same_file);
        if !same_files || !says_the_same(payload, &to, input) {
            return Some(false);
        }
        if is_same_message(row, payload, &to, &address, input) {
            return Some(true);
        }
        let moved = payload["transport"] != address.0 || address.0 == "a2a";
        let chat = payload["conversation_id"].as_str().unwrap_or_default();
        (!moved && ![to.conversation_id, &address.1].contains(&chat)).then_some(false)
    }

    /// This machine may have made the call for a peer before taking over its turn.
    fn as_receiver(
        &self,
        session: &str,
        key: &str,
        input: &Value,
    ) -> Result<Option<String>, String> {
        let id = dispatch_id(session, key);
        let Some(derived) = sent_key(&abroad(session), &id, input) else {
            // A phone call names a number and no chat.
            let phoned = phone_key(&abroad(session), &id, input);
            return self.before_handoff(For::VoiceCall, &phoned, input);
        };
        let sense = input["sense"].as_str().unwrap_or_default().trim();
        if let Some(host) = self.calls.daemon().and_then(|d| d.sense_host())
            && host
                .was_handed(sense, &derived)
                .map_err(|e| e.to_string())?
        {
            return Err("the turn in that chat was already given this message".into());
        }
        self.before_handoff(For::SendMessage, &derived, input)
    }

    /// Makes the call of `tool` with `input` on the machine that has the `sense` it names, and
    /// returns what it said. `key` is the same for the same call made again.
    #[allow(clippy::too_many_arguments)]
    pub fn send_through_another(
        &self,
        tool: For,
        session: &str,
        trust: Trust,
        key: &str,
        input: &Value,
        files: &[OutboundMedia],
        keep_back: bool,
        cancel: &CancelToken,
    ) -> Result<String, NoReceipt> {
        let going_up = FILES_LIMIT * u32::from(!files.is_empty());
        let limit = going_up + Duration::from_millis(WAIT) + GIT_LIMIT;
        let _within = cancel.within(limit, Alive::WaitingFor("another machine"));
        let reacting = tool == For::SendMessage && is_tapback_send(key, input);
        if reacting {
            if let Some(receipt) = self
                .previous_tapback(session, key, input)
                .map_err(|why| tool.blocked(why))?
            {
                return Ok(receipt);
            }
        } else {
            if let Some(receipt) = self
                .before_handoff(tool, key, input)
                .map_err(|why| tool.blocked(why))?
            {
                return Ok(receipt);
            }
            if let Some(receipt) = self
                .as_receiver(session, key, input)
                .map_err(|why| tool.blocked(why))?
            {
                self.settle_own(key, &receipt);
                return Ok(receipt);
            }
        }
        let previous = |key: &str| {
            if tool == For::SendMessage && is_tapback_send(key, input) {
                return self.previous_tapback(session, key, input);
            }
            let prior = self.before_handoff(tool, key, input)?;
            prior.map_or_else(|| self.as_receiver(session, key, input), |r| Ok(Some(r)))
        };
        let sense = input["sense"].as_str().unwrap_or_default().trim();
        let mut waiting = self
            .unanswered(&abroad(session), key, input)
            .map_err(|why| tool.blocked(why))?;
        if waiting.is_none() {
            if let Some(why) = lock(&self.calls.held).remove(key) {
                return Err(tool.unknown(why));
            }
            let now = self.clock.now_ms();
            let goes = !self.paused(tool, sense)
                && self.who_has(tool, sense, has_files(input), now).is_ok();
            waiting = self
                .left_by_another(session, key, input, goes, cancel)
                .map_err(|why| tool.unknown(why))?;
        }
        if let Some(call) = &waiting
            && call.key != key
            && let Some(receipt) = previous(&call.key).map_err(|why| tool.blocked(why))?
        {
            // It is over, so the same words said later are a new message.
            let receipt = serde_json::from_str(&receipt).unwrap_or_else(|_| json!({}));
            return Ok(self.settle(call, key, receipt));
        }
        let mut asked = waiting.is_some();
        if self.paused(tool, sense) {
            let why = "outbound messaging is paused";
            // A turn resumed here can have left its call from another machine.
            let earlier = asked
                || !matches!(
                    self.left_before(&dispatch_id(session, key), false, cancel),
                    Ok(None)
                );
            return Err(if earlier {
                tool.unknown(format!("{why}, and an earlier handoff can't be ruled out"))
            } else {
                self.refused_before_handoff(tool, sense, key, why)
            });
        }
        let now = self.clock.now_ms();
        let mut call = match waiting {
            Some(call) => call,
            None => {
                let (mut call, left_before) =
                    self.new_call(tool, sense, session, trust, key, input, now, cancel)?;
                call.keep_back = keep_back;
                asked = left_before;
                let not_saved = |why: String| {
                    if asked {
                        tool.unknown(why)
                    } else {
                        tool.undone(why)
                    }
                };
                let body = serde_json::to_value(&call).map_err(|e| not_saved(e.to_string()))?;
                self.store
                    .put_record(KIND_CALLS, &call.id, &body)
                    .map_err(|e| not_saved(e.to_string()))?;
                call
            }
        };
        call.trust = call.trust.min(trust);
        call.keep_back |= keep_back;
        // An earlier try may have left them.
        let at = format!("{FILES}{}/{}", call.to, call.id);
        let there = match files {
            [] => Ok(true),
            _ => (self.calls_git(&["ls-remote", &self.place.remote, &at])).map(|r| !r.is_empty()),
        };
        let paths: Vec<_> = files.iter().map(|file| file.staged.as_path()).collect();
        let left = there
            .and_then(|there| match there {
                true => Ok(()),
                false => self.leave_files(&call, &paths),
            })
            .map_err(|why| format!("the files couldn't be handed to {} ({why})", call.to_name));
        // It may have been stopped while they went up.
        let left = left.and_then(|()| match files {
            [_, ..] if self.paused(tool, sense) => Err("outbound messaging is paused".into()),
            [_, ..] if self.ends(cancel) => Err("it was stopped".into()),
            _ => Ok(()),
        });
        if let Err(why) = left {
            if asked {
                let why = format!("{why}, and an earlier try has no receipt");
                return Err(tool.unknown(why));
            }
            // The call itself was never left.
            self.forget(&call);
            return Err(self.refused_before_handoff(tool, sense, key, &why));
        }
        match self.ask(&mut call, cancel) {
            End::Said(Ok(receipt)) => self.keep_receipt(&call, key, &receipt),
            // Only once that machine can't find it again.
            End::Said(Err(e)) if e.never_sent && self.withdraw(&call) => Err(e),
            End::Said(Err(e)) if e.never_sent => Err(tool.unknown(format!(
                "could not withdraw the request from {}",
                call.to_name
            ))),
            End::Said(Err(e)) => Err(e),
            End::Never(why) if !asked && self.withdraw(&call) => Err(self.refused_before_handoff(
                tool,
                sense,
                key,
                &format!(
                    "{} has `{sense}`, but this couldn't be handed to it ({why})",
                    call.to_name
                ),
            )),
            End::Paused => Err(tool.unknown(format!(
                "outbound messaging is paused, and {} hasn't said whether it {}",
                call.to_name,
                tool.did_it()
            ))),
            End::Never(_) | End::Silent => Err(tool.unknown(format!(
                "{} has `{sense}` and hasn't said whether it {}",
                call.to_name,
                tool.did_it()
            ))),
        }
    }

    /// Where watch `id`, which `machine` keeps and which was made at `made_ms`, is, and whether it
    /// still runs. A watch may have been copied before it said whose it is, so the machine that
    /// lists it is the one, or else the only other there is.
    pub fn watch(&self, machine: &str, id: &str, made_ms: Option<u64>) -> Watch {
        let cancelled = self.cancelled_unheard();
        let (state, now) = (lock(&self.state), self.clock.now_ms());
        let up = |p: &&Peer| p.alive(now);
        let running = state.peers.values().filter(up).find(|p| p.keeps(id));
        // Only when every other copy is known is the one there is the one it must be.
        let only = machine == ANOTHER_MACHINE && state.peers.len() == 1 && state.unread.is_empty();
        let only = state.peers.values().next().filter(|_| only);
        let named = running.or_else(|| state.peers.get(machine));
        let Some(peer) = named.or(only) else {
            return Watch {
                on: machine.into(),
                runs: None,
                paused: false,
                cancelled: cancelled.contains(id),
                expires_at_ms: None,
                waking: false,
                home: machine.into(),
                reads_cancels: false,
                known: true,
                too_old: false,
                machine: None,
            };
        };
        let mut watch = Watch::on(peer, id, now, &cancelled);
        if machine == ANOTHER_MACHINE && !peer.keeps(id) {
            // It is only a guess, so its silence about the watch settles nothing.
            watch.home = machine.into();
        }
        // A note from before the watch was made can't say that it ended.
        let told = made_ms.is_none_or(|made| peer.note.at_ms > made.saturating_add(BEAT));
        watch.runs = watch.runs.filter(|runs| *runs || told);
        watch
    }

    /// Whether another machine's note can't be read here.
    pub fn misses_a_note(&self) -> bool {
        !lock(&self.state).unread.is_empty()
    }

    /// Every watch the other machines last listed, each with its id and what it is for.
    pub fn watches_elsewhere(&self) -> Vec<(String, String, Watch)> {
        let cancelled = &self.cancelled_unheard();
        let (state, now) = (lock(&self.state), self.clock.now_ms());
        let heard = |p: &&Peer| now.saturating_sub(p.moved_ms) < FORGOTTEN;
        let peers = state.peers.values().filter(heard);
        peers
            .flat_map(|p| {
                p.note.watches.iter().flatten().map(move |id| {
                    let watched = p.note.watching.iter().find(|w| w.id == *id);
                    let what = watched.map_or(id, |w| &w.what);
                    (id.clone(), what.clone(), Watch::on(p, id, now, cancelled))
                })
            })
            .collect()
    }

    /// Has the machine that keeps task `id`, which this one has no record of, cancel it: the one
    /// that lists it as a watch, or else each other in turn, for it may be newer than their notes.
    pub fn cancel_unknown(
        &self,
        id: &str,
        session: &str,
        trust: Trust,
        cancel: &CancelToken,
    ) -> Result<Value, String> {
        let cancelled = self.cancelled_unheard();
        let mut asked: Vec<Watch> = {
            let (state, now) = (lock(&self.state), self.clock.now_ms());
            let heard = |p: &&Peer| now.saturating_sub(p.moved_ms) < FORGOTTEN;
            let peers = state.peers.values().filter(heard);
            peers
                .map(|p| Watch {
                    known: p.keeps(id),
                    ..Watch::on(p, id, now, &cancelled)
                })
                .collect()
        };
        if asked.iter().any(|w| w.known) {
            asked.retain(|w| w.known);
        }
        let mut why = Vec::new();
        for watch in &asked {
            if cancel.is_cancelled() {
                break;
            }
            match self.cancel_watch(watch, id, session, trust, cancel) {
                Ok(done) => return Ok(done),
                Err(e) if e.unheard && watch.known => {
                    let job = self.cancel_unheard(watch, id)?;
                    return Ok(json!({"cancelled": true, "id": id, "job": job}));
                }
                Err(e) => why.push(e.why),
            }
        }
        if !lock(&self.state).unread.is_empty() {
            why.push(format!(
                "Not cancelled. What another of your machines says can't be read here, so \
                 whether it has `{id}` isn't known."
            ));
        }
        if why.is_empty() {
            why.push(format!("scheduled_tasks/{id} not found"));
        }
        Err(why.join("\n"))
    }

    /// Leaves the cancel of `watch` for its machine to read once it can, and returns what is known
    /// of its job.
    pub fn cancel_unheard(&self, watch: &Watch, id: &str) -> Result<String, String> {
        self.cancel_later(id, &watch.home)?;
        let once = if watch.reads_cancels {
            "once it hears of it"
        } else {
            "once it hears of it on this version of Ouro or a newer one"
        };
        Ok(format!(
            "{} The cancel is saved, and that machine stops the watch and its job {once}. \
             For matched lines you hadn't had, cancel it again after that.",
            watch.unconfirmed()
        ))
    }

    /// Has the machine that keeps `watch` cancel it, which ends its job too, and returns its
    /// answer, whose `job` says how the job ended and where. Asking again is safe.
    pub fn cancel_watch(
        &self,
        watch: &Watch,
        id: &str,
        session: &str,
        trust: Trust,
        cancel: &CancelToken,
    ) -> Result<Value, NotCancelled> {
        let not = |why: String, unheard| Err(NotCancelled { why, unheard });
        let on = &watch.on;
        let whose = if watch.known {
            format!("This watch belongs to {on}, and that machine")
        } else {
            format!("`{id}` isn't on this machine, and {on}")
        };
        let maybe = if watch.known && watch.runs == Some(false) {
            "so any matched lines you hadn't had are still there"
        } else if watch.known {
            "so its job may still be running there"
        } else {
            "so it may be there"
        };
        let again = "To try again, cancel it again.";
        if watch.too_old {
            return not(
                format!(
                    "Not cancelled. {whose} has an Ouro too old to end it for another machine, \
                     {maybe}. Update Ouro there."
                ),
                false,
            );
        }
        let Some(to) = &watch.machine else {
            return not(
                format!("Not cancelled. {whose} can't be reached now, {maybe}. {again}"),
                true,
            );
        };
        let (tool, input) = (For::CancelScheduledTask, json!({"id": id}));
        match self.ask_once(tool, (to, on), session, trust, &input, cancel) {
            End::Said(Ok(said)) => {
                // Its next note says so too.
                let mut state = lock(&self.state);
                if let Some(peer) = state.peers.get_mut(to) {
                    peer.note.watching.retain(|w| w.id != id);
                    if let Some(watches) = &mut peer.note.watches {
                        watches.retain(|w| w != id);
                    }
                }
                let mut said: Value = serde_json::from_str(&said).unwrap_or_else(|_| json!({}));
                // An older build doesn't say how a watch's job ended.
                let job = said["job"].as_str().or(watch.known.then_some("is over"));
                if let Some(job) = job {
                    said["job"] = json!(format!("{job} on {on}"));
                } else {
                    said["machine"] = json!(on);
                }
                Ok(said)
            }
            End::Said(Err(e)) => not(format!("Not cancelled. {whose} said: {}", e.why), false),
            End::Never(why) => not(
                format!("Not cancelled. {whose} couldn't be told ({why}), {maybe}. {again}"),
                watch.reads_cancels,
            ),
            End::Paused | End::Silent => not(
                format!("Not known to be cancelled. {whose} hasn't answered, {maybe}. {again}"),
                watch.reads_cancels,
            ),
        }
    }

    /// Has the machine `to`, an id and a name, make a call that is safe to make again, so nothing
    /// is kept of it.
    fn ask_once(
        &self,
        tool: For,
        to: (&str, &str),
        session: &str,
        trust: Trust,
        input: &Value,
        cancel: &CancelToken,
    ) -> End {
        let coming_down = FILES_LIMIT * u32::from(wants_files(tool, input));
        let limit = coming_down + Duration::from_millis(WAIT) + GIT_LIMIT;
        let _within = cancel.within(limit, Alive::WaitingFor("another machine"));
        let now = self.clock.now_ms();
        let mut call = Call {
            id: random_hex(&OsRng, 16),
            tool,
            to: to.0.into(),
            to_name: to.1.into(),
            from: self.place.machine.clone(),
            session: abroad(session),
            trust,
            input: input.clone(),
            digest: None,
            key: String::new(),
            reminder: None,
            wake: None,
            at_ms: now,
            left_ms: now,
            keep_back: false,
        };
        let mut end = self.ask(&mut call, cancel);
        // A build too old to hand files over answers in words.
        if wants_files(tool, input)
            && let End::Said(Ok(said)) = &mut end
            && let Ok(found) = serde_json::from_str(said)
        {
            match self.bring_files(&call, found) {
                Ok((folder, found)) => {
                    // The system clears it out in time, as it does all its temporary files.
                    let _ = folder.keep();
                    *said = found.to_string();
                }
                Err(why) => {
                    end = End::Never(format!("{NO_FILES}: {why}"));
                }
            }
        }
        self.forget(&call);
        end
    }

    /// Leaves `call` for its machine and waits for how it ends.
    fn ask(&self, call: &mut Call, cancel: &CancelToken) -> End {
        call.left_ms = self.clock.now_ms();
        // Recovery and the receiver must use the very same last possible start.
        if call.reminder.is_some() {
            let save = || -> ouro_arc::Result<()> {
                let rec = self
                    .store
                    .get_record(KIND_CALLS, &call.id)?
                    .ok_or_else(|| ouro_arc::ArcError::NotFound {
                        kind: KIND_CALLS.into(),
                        id: call.id.clone(),
                    })?;
                self.store.cas_update(
                    KIND_CALLS,
                    &call.id,
                    rec.generation,
                    &serde_json::to_value(&*call)?,
                )?;
                Ok(())
            };
            if let Err(e) = save() {
                return End::Never(e.to_string());
            }
        }
        let mut left = Err(String::new());
        let began = std::time::Instant::now();
        let looked = self.calls.wait();
        loop {
            let from = self.clock.now_ms();
            if left.is_err() {
                left = self.leave_call(call);
            }
            if let Some(said) = self.answer_to_until(call, cancel) {
                return End::Said(said);
            }
            let late = self.waited(call.left_ms, began);
            let sense = call.input["sense"].as_str().unwrap_or_default().trim();
            let paused = self.paused(call.tool, sense);
            if late || paused || self.ends(cancel) {
                // Another machine takes one off only later than this, unless it asked about the
                // same message meanwhile, so one that isn't there never was.
                let at = call.request_ref();
                let seen = self.calls_git(&["ls-remote", &self.place.remote, &at]);
                let soon = self.clock.now_ms().saturating_sub(call.left_ms) < 2 * WAIT - MINUTE;
                let never = soon && seen.is_ok_and(|refs| refs.is_empty());
                self.take_back(&at);
                return match left {
                    // One still on its way would be refused by now.
                    Err(why) if late && never => End::Never(why),
                    _ if paused => End::Paused,
                    _ => End::Silent,
                };
            }
            looked.store(from, Ordering::SeqCst);
            std::thread::sleep(LOOK_FOR_ANSWER);
        }
    }

    /// When the wait here that is furthest behind began its last whole look for its answer, by this
    /// copy's clock: 0 before it has ended one, and `None` when nothing waits. For tests that move
    /// the clock by hand: what waits looks again in real time, so the clock could pass the end of
    /// the wait before it has looked.
    pub fn looked_for_answers(&self) -> Option<u64> {
        let waits = lock(&self.calls.waits);
        let looked = waits.iter().filter_map(std::sync::Weak::upgrade);
        looked.map(|at| at.load(Ordering::SeqCst)).min()
    }

    /// When the caller stopped before it heard back, the durable request still names
    /// the exact send to ask about. Never make another call to find out.
    pub(crate) fn recover_forwarded_reminder(&self, run: &str) -> ouro_arc::Result<()> {
        for rec in self.store.list(KIND_CALLS)? {
            if rec.body["reminder"] != run {
                continue;
            }
            let call: Call = serde_json::from_value(rec.body)?;
            if let Some(send) = sent_key(&call.session, &call.id, &call.input) {
                self.store.forward_reminder(
                    run,
                    &call.to,
                    &send,
                    Some(call.left_ms.saturating_add(SILENT)),
                )?;
            }
        }
        Ok(())
    }

    /// Keeps the receipt another machine gave for `call`, as [`Self::settle`] does.
    fn keep_receipt(&self, call: &Call, key: &str, receipt: &str) -> Result<String, NoReceipt> {
        let mut receipt: Value = serde_json::from_str(receipt).unwrap_or_else(|_| json!({}));
        crate::hands::outbound_record::report_a2a_submission(&mut receipt);
        if receipt["handed"] == true
            && let Some(run) = &call.reminder
        {
            let send = sent_key(&call.session, &call.id, &call.input)
                .ok_or_else(|| call.tool.unknown("could not identify the handed message"))?;
            self.store
                .forward_reminder(run, &call.to, &send, None)
                .map_err(|e| call.tool.unknown(e))?;
        }
        let first = receipt["via"].is_null();
        if first {
            receipt["via"] = json!(call.to_name);
        }
        if receipt["sense"] == "a2a" && first && receipt["via_machine"].is_null() {
            receipt["via_machine"] = json!(call.to);
        }
        // A busy peer's queue is not a final receipt. Keep the call so an exact retry asks
        // the same executor for its updated journal, without making another send.
        if call.tool == For::SendMessage
            && is_tapback_send(&call.key, &call.input)
            && receipt["queued"] == true
        {
            if call.key != key {
                receipt["receipt_of"] = json!(OF_AN_EARLIER);
            }
            if let Some(fields) = receipt.as_object_mut() {
                fields.remove("via_machine");
            }
            return Ok(receipt.to_string());
        }
        Ok(self.settle(call, key, receipt))
    }

    /// Keeps `receipt`, of `call`, as this machine's own send under the first try's key, and under
    /// `key`, so a turn that a restart starts over finds it. Under another key than the first try's
    /// it is [`OF_AN_EARLIER`], and is kept so, since the turn may only hear it after a restart.
    fn settle(&self, call: &Call, key: &str, mut receipt: Value) -> String {
        let now = self.clock.now_ms();
        let keep = |key: &str, receipt: &Value| {
            let mut kept = receipt.clone();
            // As a sense's own receipt names it.
            kept["external_message_id"] = receipt["message_id"].clone();
            // Who was in the chat then is not who is there when this is read again.
            if let Some(kept) = kept.as_object_mut() {
                kept.remove("people");
            }
            self.store.record_sent_elsewhere(key, &kept, now).is_ok()
                || matches!(self.store.get_side_effect(key), Ok(Some(row)) if row.receipt.is_some())
        };
        let mut over = keep(&call.key, &receipt);
        if call.key != key {
            receipt["receipt_of"] = json!(OF_AN_EARLIER);
            self.was_earlier(key, &call.key);
            over = keep(key, &receipt) && over;
        }
        if over {
            self.forget(call);
        }
        if let Some(fields) = receipt.as_object_mut() {
            fields.remove("via_machine");
        }
        receipt.to_string()
    }

    /// Forgets `call` once the other machine can't find it any more. Whether it can't.
    fn withdraw(&self, call: &Call) -> bool {
        let gone = self.take_back(&call.request_ref());
        if gone {
            self.forget(call);
        }
        gone
    }

    /// Whether no message goes out through `sense` now, or that can't be read. A pause stops
    /// messages alone, here as there.
    fn paused(&self, tool: For, sense: &str) -> bool {
        tool == For::SendMessage
            && ["paused", &format!("paused:{sense}")]
                .iter()
                .any(|flag| self.store.flag(flag).unwrap_or(true))
    }

    /// The call made under `key`, or with the same words, still awaiting a receipt.
    /// `session` is already in the form used on the other machine.
    fn unanswered(&self, session: &str, key: &str, input: &Value) -> Result<Option<Call>, String> {
        let wake = self.wake_of(session.strip_suffix(ABROAD).unwrap_or(session));
        self.unanswered_in((session, wake.as_deref()), key, input)
    }

    /// [`Self::unanswered`], for the run `wake` of a habit or scheduled task.
    fn unanswered_in(
        &self,
        from: (&str, Option<&str>),
        key: &str,
        input: &Value,
    ) -> Result<Option<Call>, String> {
        let now = self.clock.now_ms();
        let mut found = Vec::new();
        for record in self.store.list(KIND_CALLS).map_err(|e| e.to_string())? {
            let ours = record.body["key"] == key || asked(&record.body["input"]) == asked(input);
            let call: Call = match serde_json::from_value(record.body) {
                Ok(call) => call,
                Err(e) if ours => return Err(e.to_string()),
                Err(_) => continue,
            };
            if call.is_for(from, key, input, now)? {
                if call.key == key {
                    return Ok(Some(call));
                }
                found.push(call);
            }
        }
        match found.len() {
            0 | 1 => Ok(found.pop()),
            _ => Err("more than one earlier call is waiting for an answer".into()),
        }
    }

    /// The call for this same send that another machine left before this one took over its turn.
    /// It is kept here from then on, so it is asked about under its own key and not made anew.
    ///
    /// When the remote can't be asked, this tries for as long as a call waits if it is to
    /// `insist`. Otherwise that fails it only when a turn in `session` was cut off elsewhere, or
    /// this same send may be out already, as another copy's note can say: any other message is taken
    /// for a new one, and goes out here without the remote.
    fn left_by_another(
        &self,
        session: &str,
        key: &str,
        input: &Value,
        insist: bool,
        cancel: &CancelToken,
    ) -> Result<Option<Call>, String> {
        let doubts = self.doubts(session, key, input);
        let (wake, now) = (self.wake_of(session), self.clock.now_ms());
        let cut_off = !doubts.is_empty()
            || self.leaves_open(key)
            || self.was_cut_off_elsewhere(session, wake.as_deref(), now);
        let found = match self.look_for_left(cut_off, insist, cancel) {
            Ok(Some(left)) => self.pick_left((session, wake.as_deref()), key, input, left),
            Ok(None) => return Ok(None),
            // Nothing says another machine had this to send, so the same words said next are new.
            Err(why) if !cut_off => return Err(why),
            Err(why) => Err(why),
        };
        if found.is_ok() {
            for (id, generation) in doubts {
                let _ = self.store.delete_record(KIND_DOUBTS, &id, generation);
            }
        } else if doubts.is_empty() {
            // The turn that hears this may end here, and then nothing else says that the same
            // words said next may be out already.
            let doubt = json!({
                "session": session, "wake": wake, "key": key, "input": input, "at_ms": now,
            });
            self.store
                .put_record(KIND_DOUBTS, &dispatch_id(session, key), &doubt)
                .map_err(|e| e.to_string())?;
        }
        found
    }

    /// The records that this same send may have gone out from another machine. Drops the old ones.
    fn doubts(&self, session: &str, key: &str, input: &Value) -> Vec<(String, u64)> {
        let (wake, now) = (json!(self.wake_of(session)), self.clock.now_ms());
        let mut kept = self.store.list(KIND_DOUBTS).unwrap_or_default();
        kept.retain(|doubt| {
            let of = &doubt.body;
            if now.saturating_sub(of["at_ms"].as_u64().unwrap_or_default()) >= SAME_CALL {
                let _ = (self.store).delete_record(KIND_DOUBTS, &doubt.id, doubt.generation);
                return false;
            }
            of["session"] == session
                && asked(&of["input"]) == asked(input)
                && (of["key"] == key || (moves(session) && of["wake"] == wake))
        });
        kept.into_iter().map(|d| (d.id, d.generation)).collect()
    }

    /// Every call on the remote. When it can't be asked, that is an error if this send may have
    /// been `cut_off` elsewhere or this is to `insist`, and otherwise `None`.
    #[allow(clippy::type_complexity)]
    fn look_for_left(
        &self,
        cut_off: bool,
        insist: bool,
        cancel: &CancelToken,
    ) -> Result<Option<Vec<(String, Option<Call>)>>, String> {
        let (from, began) = (self.clock.now_ms(), std::time::Instant::now());
        let cant = |why: &str| match insist || cut_off {
            true => Err(format!(
                "The git remote can't be reached to see whether another machine left this already \
                 ({why})"
            )),
            false => Ok(None),
        };
        // Don't hold up one message after another for a remote that doesn't answer.
        let failed = lock(&self.calls.look_failed).clone();
        if !insist
            && let Some((at, why)) = failed
            && from.abs_diff(at) < BEAT
        {
            return cant(&why);
        }
        loop {
            match self.calls_left() {
                Ok(left) => {
                    *lock(&self.calls.look_failed) = None;
                    return Ok(Some(left));
                }
                Err(_) if insist && !self.waited(from, began) && !self.ends(cancel) => {
                    std::thread::sleep(LOOK_FOR_ANSWER);
                }
                Err(why) => {
                    let said = cant(&why);
                    *lock(&self.calls.look_failed) = Some((self.clock.now_ms(), why));
                    return said;
                }
            }
        }
    }

    /// The one of `left` that is this same send, kept here from now on.
    fn pick_left(
        &self,
        (session, wake): (&str, Option<&str>),
        key: &str,
        input: &Value,
        left: Vec<(String, Option<Call>)>,
    ) -> Result<Option<Call>, String> {
        let (here, now) = (&self.place.machine, self.clock.now_ms());
        let id = dispatch_id(session, key);
        let mut found = Vec::new();
        for (left_as, call) in left {
            let Some(mut call) = call else {
                if left_as == id {
                    return Err("another machine left this already, and it can't be read".into());
                }
                continue;
            };
            // This machine's own are in its store until they are over.
            if call.from == *here
                || (call.key != key && !moves(session))
                || call.session != abroad(session)
                || !call.is_for((&call.session, wake), key, input, now)?
            {
                continue;
            }
            if call.digest.take().is_some() {
                call.input = input.clone();
            }
            // Its turn has its receipt here, so it is over and these words are new.
            let settled = (self.store.get_side_effect(&call.key)).map_err(|e| e.to_string())?;
            if call.key != key && settled.is_some_and(|row| row.receipt.is_some()) {
                continue;
            }
            if call.key != key && self.may_wait(&call, now) {
                return Err("another machine is sending the same now".into());
            }
            if call.to == *here && !self.took(session, &call, now)? {
                continue;
            }
            found.push(call);
        }
        if found.iter().any(|call| call.key == key) {
            found.retain(|call| call.key == key);
        }
        if found.len() > 1 {
            return Err("another machine left this more than once".into());
        }
        let Some(mut call) = found.pop() else {
            return Ok(None);
        };
        call.from.clone_from(here);
        let body = serde_json::to_value(&call).map_err(|e| e.to_string())?;
        self.store
            .put_record(KIND_CALLS, &call.id, &body)
            .map_err(|e| e.to_string())?;
        Ok(Some(call))
    }

    /// Whether this machine did what `call`, left for it by another, asks. It fails while it still
    /// may, or when it can't be told.
    fn took(&self, session: &str, call: &Call, now: u64) -> Result<bool, String> {
        match self.as_receiver(session, &call.key, &call.input)? {
            Some(_) => Ok(true),
            // `make` takes none this old.
            None if now.saturating_sub(call.left_ms) >= WAIT => Ok(false),
            None => Err("another machine asked this one to do it".into()),
        }
    }

    /// Whether the machine that left `call` may still wait for its answer.
    fn may_wait(&self, call: &Call, now: u64) -> bool {
        let state = lock(&self.state);
        let up = state.peers.get(&call.from).is_none_or(|p| p.alive(now));
        // As in [`Self::make_calls`], its sender went away after that.
        up && now.saturating_sub(call.left_ms) < 2 * WAIT
    }

    /// Whether another machine was last heard with a turn of `session` begun and not finished, and
    /// nobody has finished it since. Another run than `wake`, of a habit or task, sends its own.
    fn was_cut_off_elsewhere(&self, session: &str, wake: Option<&str>, now: u64) -> bool {
        if !moves(session) {
            return false;
        }
        let since = now.saturating_sub(NOTE_WINDOW);
        let own = (self.store.recent_turns(since, NOTE_TURNS)).unwrap_or_default();
        let state = lock(&self.state);
        let finished = |key: &str| {
            let here = |t: &RecentTurn| t.state == "done" && answers(&t.key) == answers(key);
            own.iter().any(here) || state.any_says(key, |_, t| t.state == "done")
        };
        let mut turns = state.peers.values().flat_map(|p| &p.note.turns);
        turns.any(|t| {
            same_chat(&t.chat) == same_chat(session)
                && matches!(t.state.as_str(), "running" | "open")
                && t.started_ms
                    .is_none_or(|at| now.saturating_sub(at) < SAME_CALL)
                && wake.is_none_or(|wake| answers(&t.key) == wake)
                && !finished(&t.key)
        })
    }

    /// The machine a call with this `id` was left for before, by a machine whose turn this one
    /// has taken over. Fails when the remote can't be asked, once or, to `insist`, for as
    /// long as a call waits.
    fn left_before(
        &self,
        id: &str,
        insist: bool,
        cancel: &CancelToken,
    ) -> Result<Option<(String, String)>, String> {
        let any = format!("{CALLS}*/{id}");
        let withdrawn = format!("{UNCONFIRMED}*/{id}");
        let (from, began) = (self.clock.now_ms(), std::time::Instant::now());
        let seen = loop {
            match self.calls_git(&["ls-remote", &self.place.remote, &any, &withdrawn]) {
                Ok(seen) => break seen,
                Err(why) if !insist || self.waited(from, began) || self.ends(cancel) => {
                    return Err(why);
                }
                Err(_) => std::thread::sleep(LOOK_FOR_ANSWER),
            }
        };
        let mut routes = seen.lines().filter_map(|line| {
            let (_, at) = line.split_once('\t')?;
            at.strip_prefix(CALLS)
                .or_else(|| at.strip_prefix(UNCONFIRMED))?
                .split_once('/')
                .map(|(machine, _)| machine)
        });
        let machine = routes.next();
        if routes.any(|other| Some(other) != machine) {
            return Err("more than one machine may have received this request".into());
        }
        Ok(machine.map(|machine| {
            let peers = &lock(&self.state).peers;
            let name = peers.get(machine).map_or(machine, |p| &p.note.name);
            (machine.to_string(), name.to_string())
        }))
    }

    /// Whether making this send brings the receipt of one that another machine left, or that this
    /// one made for it. Fails when one may be out and the remote can't be asked; to `insist`, it
    /// tries that for as long as a call waits.
    pub(crate) fn was_left(
        &self,
        session: &str,
        key: &str,
        input: &Value,
        insist: bool,
        cancel: &CancelToken,
    ) -> Result<bool, String> {
        let unknown = |why: String| For::SendMessage.unknown(why).why;
        if let Some(why) = lock(&self.calls.held).remove(key) {
            return Err(unknown(why));
        }
        if self.left_already(session, key, input)
            || matches!(self.as_receiver(session, key, input), Ok(Some(_)))
        {
            return Ok(true);
        }
        let limit = Duration::from_millis(WAIT) + GIT_LIMIT;
        let _within = cancel.within(limit, Alive::WaitingFor("another machine"));
        let left = self.left_by_another(session, key, input, insist, cancel);
        if left.map_err(unknown)?.is_some() {
            return Ok(true);
        }
        // One taken back before its answer came is no longer among the calls.
        let withdrawn = match insist {
            true => self.left_before(&dispatch_id(session, key), true, cancel),
            false => Ok(None),
        };
        Ok(withdrawn.map_err(unknown)?.is_some())
    }

    /// Whether a call waited as long as one does. The clock may be set back meanwhile.
    fn waited(&self, from: u64, began: std::time::Instant) -> bool {
        self.clock.now_ms().saturating_sub(from) >= WAIT
            || began.elapsed() >= Duration::from_millis(WAIT)
    }

    /// Keeps `receipt`, of a call this machine made for another whose turn it then took over, for
    /// that turn. The same words are a new message after that, once the call is off the remote.
    fn settle_own(&self, key: &str, receipt: &str) {
        let mut kept: Value = serde_json::from_str(receipt).unwrap_or_else(|_| json!({}));
        kept["external_message_id"] = kept["message_id"].clone();
        let now = self.clock.now_ms();
        if self.store.record_sent_elsewhere(key, &kept, now).is_ok() {
            self.calls.tidied.store(false, Ordering::SeqCst);
        }
    }

    /// Takes off the remote each send that is over and is still there, so no other machine takes it
    /// for one that waits. This machine's own has a record until it is over. Another's is over once
    /// its turn has the receipt here, but its sender may still wait to hear so. Whether none is
    /// left.
    fn take_back_finished(&self) -> bool {
        let Ok(left) = self.calls_left() else {
            return false;
        };
        let now = self.clock.now_ms();
        let mut none = true;
        for call in left.iter().filter_map(|(_, call)| call.as_ref()) {
            let over = if call.tool.is_safe_again() {
                false
            } else if call.from == self.place.machine {
                matches!(self.store.get_record(KIND_CALLS, &call.id), Ok(None))
            } else {
                let row = self.store.get_side_effect(&call.key).ok().flatten();
                row.is_some_and(|row| row.receipt.is_some())
            };
            let waits =
                call.from != self.place.machine && now.saturating_sub(call.left_ms) < 2 * WAIT;
            if over && (waits || !self.take_back_all(call)) {
                none = false;
            }
        }
        none
    }

    /// The run of a habit or scheduled task that is under way in `session`, here.
    fn wake_of(&self, session: &str) -> Option<String> {
        if !has_runs(session) {
            return None;
        }
        let since = self.clock.now_ms().saturating_sub(NOTE_WINDOW);
        let turns = self.store.recent_turns(since, NOTE_TURNS).ok()?;
        let mut running = turns.iter().filter(|t| t.state == "running");
        running
            .find(|t| t.chat == session)
            .map(|t| answers(&t.key).to_string())
    }

    /// Whether whoever waits is to stop now.
    fn ends(&self, cancel: &CancelToken) -> bool {
        cancel.is_cancelled() || self.calls.stop.load(Ordering::SeqCst)
    }

    fn refused_before_handoff(&self, tool: For, sense: &str, key: &str, why: &str) -> NoReceipt {
        if tool == For::SendMessage
            && let Some(host) = self.calls.daemon().and_then(|daemon| daemon.sense_host())
        {
            if !matches!(host.was_handed(sense, key), Ok(false)) {
                return tool.unknown(format!(
                    "{why}, and a turn here may already have the message"
                ));
            }
            return match host.record_preflight_refusal(key, why) {
                Ok(reason) => tool.undone(reason),
                Err(reason) => tool.blocked(reason),
            };
        }
        tool.undone(why)
    }

    /// What the machine that started `turn` before this one says of its call under `key`. It is
    /// asked for a receipt and never to send, for a second tapback could take the first one off.
    pub(crate) fn tapback_on_takeover(
        &self,
        turn: &str,
        ctx: &ouro_core::ToolContext,
        key: &str,
        input: &Value,
        cancel: &CancelToken,
    ) -> Takeover {
        let state = lock(&self.state);
        let started = |t: &RecentTurn| answers(&t.key) == answers(turn) && t.started_ms.is_some();
        let mut before = state
            .peers
            .values()
            .filter(|p| p.note.turns.iter().any(started));
        let Some(peer) = before.next() else {
            if !state.unread.is_empty() || state.misses_word(self.clock.now_ms()) {
                return Takeover::Unknown;
            }
            // Turn lists are bounded. Their silence isn't proof that no earlier copy reacted.
            let mut peers = Vec::new();
            for peer in state.peers.values() {
                if !peer.alive(self.clock.now_ms())
                    || !peer.note.answers.as_ref().is_some_and(|tools| {
                        tools.iter().any(|tool| tool == For::TapbackReceipt.tool())
                    })
                {
                    return Takeover::Unknown;
                }
                peers.push((peer.note.machine.clone(), peer.note.name.clone()));
            }
            drop(state);
            let query = json!({"key": key, "request": input});
            for (machine, name) in peers {
                match self.ask_once(
                    For::TapbackReceipt,
                    (&machine, &name),
                    &ctx.session_id,
                    ctx.trust,
                    &query,
                    cancel,
                ) {
                    End::Said(Ok(said)) if said == NO_RECORD => {}
                    End::Said(said) => return Takeover::Did(said.map_err(|e| e.why)),
                    _ => return Takeover::Unknown,
                }
            }
            return Takeover::Ours;
        };
        let can_say = |tools: &Vec<String>| tools.iter().any(|t| t == For::TapbackReceipt.tool());
        if before.next().is_some()
            || !peer.alive(self.clock.now_ms())
            || !peer.note.answers.as_ref().is_some_and(can_say)
        {
            return Takeover::Unknown;
        }
        let to = (peer.note.machine.clone(), peer.note.name.clone());
        drop(state);
        let query = json!({"key": key, "request": input});
        match self.ask_once(
            For::TapbackReceipt,
            (&to.0, &to.1),
            &ctx.session_id,
            ctx.trust,
            &query,
            cancel,
        ) {
            End::Said(Ok(said)) if said == NO_RECORD => Takeover::Unknown,
            End::Said(said) => Takeover::Did(said.map_err(|e| e.why)),
            _ => Takeover::Unknown,
        }
    }

    /// The call to leave, and whether another machine had left it before.
    #[allow(clippy::too_many_arguments)]
    fn new_call(
        &self,
        tool: For,
        sense: &str,
        session: &str,
        trust: Trust,
        key: &str,
        input: &Value,
        now: u64,
        cancel: &CancelToken,
    ) -> Result<(Call, bool), NoReceipt> {
        let id = dispatch_id(session, key);
        let has = self.who_has(tool, sense, has_files(input), now);
        let before = match self.left_before(&id, has.is_ok(), cancel) {
            Ok(before) => before,
            Err(why) => {
                let reason = match has {
                    Err(reason) if tool != For::SendMessage => return Err(tool.undone(reason)),
                    Err(reason) => format!("{reason}. Could not verify earlier handoffs ({why})"),
                    Ok(_) => format!("Could not verify earlier handoffs ({why})"),
                };
                return Err(tool.unknown(reason));
            }
        };
        let left_before = before.is_some();
        let (to, to_name) = before
            .map_or(has, Ok)
            .map_err(|why| self.refused_before_handoff(tool, sense, key, &why))?;
        let mut reminder = None;
        if tool == For::SendMessage
            && !has_files(input)
            && input["text"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
            && let Some(task) = session.strip_prefix("scheduled:")
            && let Some(rec) = self
                .store
                .get_scheduled_task(task)
                .map_err(|e| tool.undone(e))?
            && rec.body.status == "running"
            && let Some(due) = rec.body.next_run_ms
            && let Some((target, chat)) = crate::heart::scheduler::reminder_target(&rec.body)
            && let Ok(dest) = crate::hands::tools::destination(input)
            && (dest.sense, dest.conversation_id) == (target, chat)
        {
            reminder = Some(task_run(task, due));
        }
        let call = Call {
            id,
            tool,
            to,
            to_name,
            from: self.place.machine.clone(),
            session: abroad(session),
            trust,
            input: input.clone(),
            digest: None,
            key: key.into(),
            reminder,
            wake: self.wake_of(session),
            at_ms: now,
            left_ms: now,
            keep_back: false,
        };
        Ok((call, left_before))
    }

    /// The machine to send through, or why there is none.
    fn who_has(
        &self,
        tool: For,
        sense: &str,
        files: bool,
        now: u64,
    ) -> Result<(String, String), String> {
        let state = lock(&self.state);
        let cant_tell = state.cant_tell(now);
        let has = |p: &&Peer| p.note.senses.iter().any(|s| s == sense);
        let up = state.peers.values().filter(has).filter(|p| p.alive(now));
        let (able, old): (Vec<_>, Vec<_>) = up.partition(|p| {
            if matches!(tool, For::PeekSession | For::SteerSession) {
                p.note.takes_session_calls
            } else if tool == For::VoiceCall {
                p.note.takes_phone_calls
            } else if files {
                p.note.takes_files
            } else {
                p.note.takes_calls
            }
        });
        if let Some(peer) = able
            .iter()
            .min_by_key(|p| place_in_line(&p.note.machine, sense))
        {
            return Ok((peer.note.machine.clone(), peer.note.name.clone()));
        }
        let here = match tool {
            For::VoiceCall => "this machine can't phone anyone".to_string(),
            _ => format!("sense `{sense}` isn't connected on this machine"),
        };
        Err(if let Some(peer) = old.first() {
            let name = &peer.note.name;
            match tool {
                For::VoiceCall => format!(
                    "{here}. {name} has the voice sense, but it isn't set up to place calls, or its \
                     Ouro is too old to phone for another machine"
                ),
                For::PeekSession | For::SteerSession => format!(
                    "{here}. {name} has it, but its Ouro is too old to read or steer a session for \
                     another machine; update it"
                ),
                _ => format!(
                    "{here}. {name} has it, but its Ouro is too old to send {}for another machine; \
                     update it",
                    if files { "files " } else { "" }
                ),
            }
        } else if let Some(why) = cant_tell {
            format!("{here}, and whether another of your machines has it can't be told: {why}")
        } else if let Some(peer) = state.peers.values().filter(has).max_by_key(|p| p.moved_ms) {
            format!(
                "{here}. {} had it and was last heard {} minutes ago",
                peer.note.name,
                now.saturating_sub(peer.moved_ms) / MINUTE
            )
        } else {
            format!("{here} or on any other of your machines")
        })
    }

    /// Makes each call left for this machine, and leaves its answer.
    pub fn make_calls(&self) {
        let Some(daemon) = self.calls.daemon() else {
            return;
        };
        // One left while it looks isn't lost: that sets this again.
        if !self.calls.tidied.swap(true, Ordering::SeqCst) && !self.take_back_finished() {
            self.calls.tidied.store(false, Ordering::SeqCst);
        }
        let Some(calls) = self.fetch::<Call>(&format!("{CALLS}{}/", self.place.machine)) else {
            return;
        };
        lock(&self.calls.answers).retain(|(id, _), _| calls.iter().any(|c| c.id == *id));
        lock(&self.calls.files).retain(|id, _| calls.iter().any(|c| c.id == *id));
        for call in calls {
            let age = self.clock.now_ms().saturating_sub(call.left_ms);
            if call.tool.is_safe_again() && age >= 2 * WAIT {
                // Its sender went away, and nobody else takes it and its files off.
                self.forget(&call);
                continue;
            }
            let this = (call.id.clone(), call.left_ms);
            let given = lock(&self.calls.answers).get(&this).cloned();
            let answer = match given {
                Some((_, true)) => continue,
                Some((answer, false)) => answer,
                None if call.tool.is_slow() => {
                    let begun = lock(&self.calls.in_flight).insert(call.id.clone());
                    // One may have ended since the look above, and said nobody was called.
                    if begun && lock(&self.calls.answers).contains_key(&this) {
                        lock(&self.calls.in_flight).remove(&this.0);
                    } else if begun {
                        let daemon = Arc::clone(&daemon);
                        std::thread::spawn(move || {
                            let Some(copies) = daemon.copies() else {
                                return;
                            };
                            if let Some(answer) = copies.make(&daemon, call) {
                                lock(&copies.calls.answers).insert(this.clone(), (answer, false));
                                copies.calls.look_now.store(true, Ordering::SeqCst);
                            }
                            lock(&copies.calls.in_flight).remove(&this.0);
                        });
                    }
                    continue;
                }
                None => {
                    let send = call
                        .reminder
                        .as_ref()
                        .and_then(|_| sent_key(&call.session, &call.id, &call.input));
                    if let Some(key) = &send
                        && !lock(&self.calls.in_flight).insert(key.clone())
                    {
                        continue;
                    }
                    let answer = self.make(&daemon, call.clone());
                    if let Some(key) = &send {
                        lock(&self.calls.in_flight).remove(key);
                    }
                    let Some(answer) = answer else { continue };
                    answer
                }
            };
            let at = format!("{ANSWERS}{}/{}", call.from, call.id);
            let left = self.leave(&at, &answer, None).is_ok();
            lock(&self.calls.answers).insert(this, (answer, left));
        }
    }

    /// Makes `call` and returns its answer, or `None` when it can't be made yet, or has none.
    fn make(&self, daemon: &Arc<Daemon>, mut call: Call) -> Option<Answer> {
        let sense = call.input["sense"].as_str().unwrap_or_default();
        let sense = &sense.trim().to_string();
        let host = daemon.sense_host();
        let connected = host.as_ref().is_some_and(|h| h.is_connected(sense));
        let forwarded = call
            .reminder
            .as_ref()
            .and_then(|run| sent_key(&call.session, &call.id, &call.input).map(|send| (run, send)));
        if connected
            && let Some((run, send)) = &forwarded
            && let Err(e) = self.store.expect_forwarded_reminder(run, &call.from, send)
        {
            return Some(Answer {
                id: call.id,
                left_ms: call.left_ms,
                said: Err(call.tool.unknown(e)),
            });
        }
        let too_old = |call: &Call| self.clock.now_ms().saturating_sub(call.left_ms) >= SILENT;
        let made_before = self.made_before(host.as_ref(), sense, &call);
        // Kept until the message has gone.
        let mut files = None;
        if connected && made_before.is_none() && has_files(&call.input) && !too_old(&call) {
            let (folder, input) = self.files_of(daemon, &call)?;
            files = Some(folder);
            call.input = input;
        }
        let again = call.tool.is_safe_again();
        let said = if too_old(&call) {
            if again {
                // Its sender can't tell whether an earlier try did it.
                return None;
            }
            Err(format!("{} didn't get to this in time", self.place.name))
        } else if let Some(said) = made_before.clone() {
            said
        } else if call.tool == For::TapbackReceipt {
            let session = call.session.strip_suffix(" on another machine")?;
            let (key, request) = (call.input["key"].as_str()?, &call.input["request"]);
            self.tapback_here(session, &call.session, key, request)
                .map_err(|why| For::SendMessage.blocked(why).why)
                .map(|said| said.unwrap_or_else(|| NO_RECORD.into()))
        } else if call.tool == For::TakeText && (connected || call.input["words"].is_null()) {
            self.take_text(host.as_ref(), &call.from, &call.input)
        } else if call.tool != For::TakeText && (again || connected) {
            let said = daemon.call_for_another(&call);
            match wants_files(call.tool, &call.input) {
                true => said.and_then(|said| self.hand_over(&call, &said)),
                false => said,
            }
        } else {
            // It may only be connecting again.
            return None;
        };
        drop(files);
        // The journal outlives a restart, so it knows of every try, and of every hand-over to a
        // turn running in that chat.
        let for_another = matches!(&made_before, Some(Err(why)) if why == FOR_ANOTHER);
        let untried = || {
            if made_before.is_some() && !for_another {
                return Some(false);
            }
            if call.tool == For::VoiceCall {
                let key = phone_key(&call.session, &call.id, &call.input);
                let row = self.store.get_side_effect(&key).ok()?;
                return Some(row.is_none_or(|row| row.status == SideEffectStatus::Cleared));
            }
            let key = sent_key(&call.session, &call.id, &call.input)?;
            let was_handed = host.as_ref()?.was_handed(sense, &key).ok()?;
            Some(!was_handed && self.store.send_never_left(&key).ok()?)
        };
        let said = if said.is_err()
            && call.tool == For::SendMessage
            && !ouro_core::waiting::sends_message(&call.input)
            && let Ok(Some(tap)) = tapback(&call.input)
            && matches!(tap.tried(&self.store, &call.id), Ok(Some(Tried::Refused)))
        {
            let mut receipt = json!({
                "sense": call.input["sense"],
                "conversation_id": call.input["conversation_id"],
            });
            tap.note(
                &mut receipt,
                Err(ouro_sense_host::host::NO_REACTIONS.into()),
            );
            Ok(receipt.to_string())
        } else {
            said
        };
        let said = match said {
            Err(why)
                if call.tool == For::SendMessage
                    && let Ok(Some(tap)) = tapback(&call.input)
                    && serde_json::from_str::<Value>(&why)
                        .is_ok_and(|receipt| receipt["text_error"].is_string()) =>
            {
                tap.recovered(&call.input, &why)
            }
            said => said,
        };
        let said = said
            .and_then(|said| {
                if call.tool == For::SendMessage
                    && let Ok(mut receipt) = serde_json::from_str::<Value>(&said)
                    && receipt["sense"] == "a2a"
                    && let Some(id) = receipt["message_id"].as_str()
                    && let Some(session) = from_abroad(&call.session)
                    && let Some(saved) = self
                        .store
                        .a2a_sent_elsewhere(session, id)
                        .map_err(|e| format!("could not read the sending copy's receipt: {e}"))?
                {
                    receipt["via_machine"] = saved["via_machine"].clone();
                    return Ok(receipt.to_string());
                }
                Ok(said)
            })
            .map_err(|why| {
                if again {
                    return NoReceipt {
                        why,
                        never_sent: false,
                    };
                }
                let why = why.trim_end_matches('.');
                if call.tool == For::SendMessage
                    && !ouro_core::waiting::sends_message(&call.input)
                    && let Ok(Some(tap)) = tapback(&call.input)
                {
                    return if made_before.is_none()
                        && matches!(
                            tap.tried(&self.store, &call.id),
                            Ok(None | Some(Tried::Refused))
                        ) {
                        call.tool.undone(why)
                    } else {
                        NoReceipt {
                            why: TAPBACK_UNCONFIRMED.into(),
                            never_sent: false,
                        }
                    };
                }
                if untried() == Some(true) {
                    // Its sender takes it back, so the key still finds the message it was for.
                    call.tool.undone(why)
                } else if made_before.is_some() && call.tool == For::SendMessage {
                    call.tool.blocked(why.into())
                } else {
                    call.tool.unknown(why)
                }
            });
        if let Some((_, send)) = forwarded
            && said.as_ref().is_err_and(|error| error.never_sent)
            && let Err(e) = self.store.set_flag(
                &format!("reminder-unsent:{send}"),
                true,
                self.clock.now_ms(),
            )
        {
            self.log.emit(
                TelemetryEvent::new(
                    "copies",
                    "reminder_refusal_not_saved",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("error", e.to_string()),
            );
        }
        Some(Answer {
            id: call.id,
            left_ms: call.left_ms,
            said,
        })
    }

    /// What came of a call with a tapback that this machine made before, for a turn of its own or
    /// for another machine. The text is settled as any message is, and the tapback by its own row.
    pub(crate) fn previous_tapback(
        &self,
        session: &str,
        key: &str,
        input: &Value,
    ) -> Result<Option<String>, String> {
        // Such a key is always made from the whole call, so a different chat, message, tapback or
        // words, or no tapback at all, never finds this call's receipt.
        let own = key
            .rsplit(':')
            .nth(1)
            .and_then(|id| sent_key(session, id, input));
        let tap = tapback(input)?.filter(|_| own.as_deref() == Some(key));
        let tap = tap.ok_or(FOR_ANOTHER)?;
        let to = destination(input)?;
        let dispatch = dispatch_id(session, key);
        let tried = tap
            .tried(&self.store, &dispatch)
            .map_err(|e| e.to_string())?;
        let message = ouro_core::waiting::sends_message(input);
        let host = self.calls.daemon().and_then(|d| d.sense_host());
        // The receipt names the chat itself, though the call may name its session.
        let mut bare = input.clone();
        bare["sense"] = json!(to.sense);
        bare["conversation_id"] = json!(to.conversation_id);
        // Made for another machine, it was journaled under that machine's session and this id.
        let forwarded = sent_key(&abroad(session), &dispatch, input);
        // A build from before tapbacks sent only the text, under the key of the text alone.
        let mut words = bare.clone();
        if let Some(words) = words.as_object_mut() {
            words.remove("react");
            words.remove("react_to");
        }
        let before = sent_key(&abroad(session), &dispatch, &words).filter(|_| message);
        let made = [
            (Some(key), &bare),
            (forwarded.as_deref(), &bare),
            (before.as_deref(), &words),
        ];
        for (made, asked) in made {
            let Some(made) = made else { continue };
            if message
                && let Some(said) = text_receipt(&self.store, asked, &to, None, Some(made))
                    .map_err(|e| e.to_string())?
            {
                return tap.recall(&bare, said.to_string(), tried).map(Some);
            }
            if message
                && (host
                    .as_ref()
                    .map(|host| host.was_handed(to.sense, made))
                    .transpose()
                    .map_err(|e| e.to_string())?
                    == Some(true)
                    || text_was_handed(&self.store, session, made, &to)
                        .map_err(|e| e.to_string())?
                    || text_was_handed(&self.store, &abroad(session), made, &to)
                        .map_err(|e| e.to_string())?)
            {
                let handed = handed_over(to.sense, to.conversation_id, ALREADY_HANDED);
                return tap.recall(&bare, handed.to_string(), tried).map(Some);
            }
            if let Some(said) = self.before_handoff(For::SendMessage, made, asked)? {
                return tap.recall(&bare, said, tried).map(Some);
            }
        }
        match tried {
            None => Ok(None),
            Some(_) if message => {
                let mut receipt = unconfirmed_text(&to);
                tap.replay(&mut receipt, tried);
                Ok(Some(receipt.to_string()))
            }
            Some(Tried::On | Tried::Refused) => {
                let mut receipt = json!({"sense": to.sense, "conversation_id": to.conversation_id});
                tap.replay(&mut receipt, tried);
                Ok(Some(receipt.to_string()))
            }
            Some(Tried::Unsure) => Err("tapback unconfirmed".into()),
        }
    }

    /// [`Self::previous_tapback`], for a machine that asks: it is no answer that this one asked a
    /// third, which hasn't said. `from` is `session` as the third knows it.
    fn tapback_here(
        &self,
        session: &str,
        from: &str,
        key: &str,
        input: &Value,
    ) -> Result<Option<String>, String> {
        let said = self.previous_tapback(session, key, input)?;
        if said.is_none() {
            self.not_asked(from, key, input)?;
        }
        Ok(said)
    }

    /// Fails when another machine was asked to make the call and hasn't said what came of it.
    fn not_asked(&self, session: &str, key: &str, input: &Value) -> Result<(), String> {
        match self.unanswered(session, key, input)? {
            Some(_) => Err("another machine was already asked".into()),
            None => Ok(()),
        }
    }

    /// What came of `call` when this machine made it for a turn of its own, which the machine that
    /// asks has taken over since.
    fn made_before(
        &self,
        host: Option<&Host>,
        sense: &str,
        call: &Call,
    ) -> Option<Result<String, String>> {
        if call.tool.is_safe_again() {
            return None;
        }
        if call.tool == For::SendMessage && is_tapback_send(&call.key, &call.input) {
            let session = call
                .session
                .strip_suffix(" on another machine")
                .unwrap_or(&call.session);
            return self
                .tapback_here(session, &call.session, &call.key, &call.input)
                .transpose();
        }
        if call.tool == For::SendMessage
            && ouro_core::waiting::sends_message(&call.input)
            && host.is_some_and(|h| h.was_handed(sense, &call.key).unwrap_or(true))
        {
            return Some(Err(
                "it was tried here before, and nothing says how it ended".into(),
            ));
        }
        if let Some(prior) = self
            .before_handoff(call.tool, &call.key, &call.input)
            .transpose()
        {
            return Some(prior);
        }
        if call.tool == For::SendMessage {
            // The turn may have asked a third copy, or made this call here for a peer.
            let from = (call.session.as_str(), call.wake.as_deref());
            match self.unanswered_in(from, &call.key, &call.input) {
                Ok(Some(_)) => return Some(Err("another machine was already asked".into())),
                Err(e) => return Some(Err(e)),
                Ok(None) => {}
            }
            let key = sent_key(&call.session, &call.id, &call.input)?;
            return self
                .before_handoff(call.tool, &key, &call.input)
                .transpose();
        }
        None
    }

    #[cfg(test)]
    fn answer_to(&self, call: &Call) -> Option<Result<String, NoReceipt>> {
        self.answer_to_until(call, &CancelToken::new())
    }

    fn answer_to_until(
        &self,
        call: &Call,
        cancel: &CancelToken,
    ) -> Option<Result<String, NoReceipt>> {
        if self.ends(cancel) {
            return None;
        }
        let (read, first) = {
            let mut reading = lock(&self.calls.reading);
            match reading.as_ref() {
                Some(read) => (Arc::clone(read), false),
                None => {
                    let read = Arc::new(AnswerRead::default());
                    *reading = Some(Arc::clone(&read));
                    (read, true)
                }
            }
        };
        if first {
            // A caller's cancellation must not cancel the read shared by the other callers.
            let result = self.fetch_result::<Answer>(&format!("{ANSWERS}{}/", self.place.machine));
            if let Err(why) = &result {
                self.log.emit(
                    TelemetryEvent::new(
                        "copies",
                        "answer_read_failed",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("why", why.as_str()),
                );
            }
            let mut reading = lock(&self.calls.reading);
            let mut given = lock(&read.result);
            *given = Some(result);
            // Future readers start afresh; existing waiters keep this immutable result.
            *reading = None;
            read.ready.notify_all();
        }
        let mut given = lock(&read.result);
        while given.is_none() && !self.ends(cancel) {
            let (next, _) = read
                .ready
                .wait_timeout(given, LOOK_FOR_ANSWER)
                .unwrap_or_else(PoisonError::into_inner);
            given = next;
        }
        // An answer already read remains true if its waiter was cancelled meanwhile.
        let answers = given.as_ref()?.as_ref().ok()?;
        let ours = |a: &Answer| {
            let queued = call.tool == For::SendMessage
                && is_tapback_send(&call.key, &call.input)
                && a.said.as_ref().is_ok_and(|said| {
                    serde_json::from_str::<Value>(said).is_ok_and(|r| r["queued"] == true)
                });
            a.id == call.id && (a.left_ms == call.left_ms || a.said.is_ok() && !queued)
        };
        answers.iter().find(|a| ours(a)).map(|a| a.said.clone())
    }

    /// Drops a call that is over, and its answer.
    fn forget(&self, call: &Call) {
        if let Ok(Some(kept)) = self.store.get_record(KIND_CALLS, &call.id) {
            let _ = self
                .store
                .delete_record(KIND_CALLS, &call.id, kept.generation);
        }
        if has_files(&call.input) || wants_files(call.tool, &call.input) {
            self.take_back(&format!("{FILES}{}/{}", call.to, call.id));
        }
        self.take_back(&format!("{ANSWERS}{}/{}", call.from, call.id));
        self.take_back_all(call);
    }

    /// Takes `call` and its route off the remote. Whether both are off.
    fn take_back_all(&self, call: &Call) -> bool {
        let (request, route) = (call.request_ref(), call.route_ref());
        match call.tool {
            // Together, since either alone would answer for the same words said later.
            For::SendMessage => self.take_back_each(&[&request, &route]),
            _ => self.take_back(&request),
        }
    }

    /// Takes the ref `at` off the remote. Whether it is off.
    fn take_back(&self, at: &str) -> bool {
        self.take_back_each(&[at])
    }

    fn take_back_each(&self, refs: &[&str]) -> bool {
        let remote = self.place.remote.as_str();
        let off: Vec<_> = refs.iter().map(|at| format!(":{at}")).collect();
        let mut push = vec!["push", "-q", remote];
        push.extend(off.iter().map(String::as_str));
        let mut list = vec!["ls-remote", remote];
        list.extend(refs);
        let gone = self.calls_git(&push).is_ok()
            || self.calls_git(&list).is_ok_and(|refs| refs.is_empty());
        if !gone {
            self.calls.tidied.store(false, Ordering::SeqCst);
        }
        gone
    }

    fn leave_call(&self, call: &Call) -> Result<(), String> {
        let route = (call.tool == For::SendMessage).then(|| (call.route_ref(), call.route()));
        self.leave(&call.request_ref(), call, route)
    }

    /// Leaves `what` on the remote, sealed, at the ref `at`.
    fn leave(
        &self,
        at: &str,
        what: &impl Serialize,
        route: Option<(String, Call)>,
    ) -> Result<(), String> {
        let key = key(&self.place.bundle).ok_or("state/copies.key can't be read")?;
        let text = seal(what, &key).ok_or("it can't be encrypted")?;
        let repo = self.calls_repo()?;
        let repo = repo.path();
        let tree = self.git_at(repo, &["mktree"], Some(""), &self.calls.stop)?;
        let commit = self.git_at(
            repo,
            &["commit-tree", &tree, "-F", "-"],
            Some(&text),
            &self.calls.stop,
        )?;
        let to = format!("+{commit}:{at}");
        // A pause can take the request back immediately after another copy sends it.
        // Publish its non-dispatchable route in the same push, without the message.
        // Each is sealed on its own, so that no two are the same commit: calls left in one second would
        // all push the same object, and on Windows git refuses a push that loses that race (#5660).
        if let Some((at, route)) = route {
            let text = seal(&route, &key).ok_or("it can't be encrypted")?;
            let route = self.git_at(
                repo,
                &["commit-tree", &tree, "-F", "-"],
                Some(&text),
                &self.calls.stop,
            )?;
            let marker = format!("+{route}:{at}");
            self.git_at(
                repo,
                &["push", "-q", "--atomic", &self.place.remote, &to, &marker],
                None,
                &self.calls.stop,
            )?;
        } else {
            self.git_at(
                repo,
                &["push", "-q", &self.place.remote, &to],
                None,
                &self.calls.stop,
            )?;
        }
        Ok(())
    }

    /// Leaves the files that `said`, the answer to `call`, names for the machine that asked, and
    /// returns the answer.
    fn hand_over(&self, call: &Call, said: &str) -> Result<String, String> {
        let Ok(mut said) = serde_json::from_str::<Value>(said) else {
            return Ok(said.into());
        };
        let (mut paths, mut room) = (Vec::new(), LARGEST);
        for file in said["attachments"].as_array_mut().into_iter().flatten() {
            let Some(path) = file["path"].as_str().map(PathBuf::from) else {
                continue;
            };
            let size = std::fs::metadata(&path).map_or(0, |m| m.len());
            if let Some(left) = room.checked_sub(size) {
                room = left;
                paths.push(path);
            } else {
                let why = format!(
                    "too large to bring over in one go, 74 MiB at most (a smaller `limit` brings fewer files); on {} it is {}",
                    self.place.name,
                    path.display()
                );
                (file["path"], file["why"]) = (Value::Null, json!(why));
            }
        }
        let paths: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
        self.leave_files(call, &paths)
            .map_err(|why| format!("the files couldn't be handed over ({why})"))?;
        let asked = call.request_ref();
        let asked = self.calls_git(&["ls-remote", &self.place.remote, &asked]);
        if asked.is_ok_and(|refs| refs.is_empty()) {
            // The other stopped waiting, so nobody else would take them off.
            self.take_back(&format!("{FILES}{}/{}", call.to, call.id));
        }
        Ok(said.to_string())
    }

    /// Leaves `files` beside `call`.
    fn leave_files(&self, call: &Call, files: &[&Path]) -> Result<(), String> {
        if files.is_empty() {
            return Ok(());
        }
        let at = format!("{FILES}{}/{}", call.to, call.id);
        let remote = &self.place.remote;
        let key = key(&self.place.bundle).ok_or("state/copies.key can't be read")?;
        // One of their own, gone afterwards, so that nothing waits for them.
        let repo = tempfile::tempdir().map_err(|e| e.to_string())?;
        let git = |args: &[&str], stdin: Option<&str>| {
            self.git_for(FILES_LIMIT, repo.path(), args, stdin, &self.calls.stop)
        };
        git(&["init", "-q", "--bare"], None)?;
        let mut tree = String::new();
        for (n, file) in files.iter().enumerate() {
            let bytes = std::fs::read(file).map_err(|e| e.to_string())?;
            let sealed = seal_bytes(&bytes, &key).ok_or("they can't be encrypted")?;
            let blob = git(&["hash-object", "-w", "--stdin"], Some(&sealed))?;
            tree.push_str(&format!("100644 blob {blob}\t{n}\n"));
        }
        let tree = git(&["mktree"], Some(&tree))?;
        let commit = git(&["commit-tree", &tree, "-m", "files"], None)?;
        git(&["push", "-q", remote, &format!("+{commit}:{at}")], None)?;
        Ok(())
    }

    /// The files of `call` once they are here. They come down on a thread of their own, so no
    /// other call waits for them; a failed try starts again at the next look.
    fn files_of(&self, daemon: &Arc<Daemon>, call: &Call) -> Option<Files> {
        let mut files = lock(&self.calls.files);
        if let Some(here) = files.get_mut(&call.id) {
            let here = here.take()?;
            files.remove(&call.id);
            return Some(here);
        }
        files.insert(call.id.clone(), None);
        let (daemon, call) = (Arc::clone(daemon), call.clone());
        std::thread::spawn(move || {
            let Some(copies) = daemon.copies() else {
                return;
            };
            let here = copies.bring_files(&call, call.input.clone());
            let mut files = lock(&copies.calls.files);
            if let Ok(here) = here {
                files.insert(call.id, Some(here));
                copies.calls.look_now.store(true, Ordering::SeqCst);
            } else {
                files.remove(&call.id);
            }
        });
        None
    }

    /// The files beside `call`, and `named`, which names them, with the path each has here.
    fn bring_files(&self, call: &Call, mut named: Value) -> Result<Files, String> {
        let key = key(&self.place.bundle).ok_or("state/copies.key can't be read")?;
        let temp = || tempfile::tempdir().map_err(|e| e.to_string());
        let (repo, dir) = (temp()?, temp()?);
        let git =
            |args: &[&str]| self.git_for(FILES_LIMIT, repo.path(), args, None, &self.calls.stop);
        let files = named["attachments"].as_array_mut().into_iter().flatten();
        // One that is gone has no path; a message's own have none yet.
        let files: Vec<_> = files
            .filter(|f| f.get("path") != Some(&Value::Null))
            .collect();
        if !files.is_empty() {
            let at = format!("{FILES}{}/{}", call.to, call.id);
            git(&["init", "-q", "--bare"])?;
            git(&["fetch", "-q", "--no-tags", &self.place.remote, &at])?;
        }
        for (n, file) in files.into_iter().enumerate() {
            let sealed = git(&["cat-file", "blob", &format!("FETCH_HEAD:{n}")])?;
            let bytes = unseal_bytes(&sealed, &key).ok_or("a file can't be read")?;
            let name = file["path"].as_str().and_then(|p| Path::new(p).file_name());
            let name = name.unwrap_or_default().to_string_lossy();
            let path = dir.path().join(format!("{n}-{name}").trim_end_matches('-'));
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            file["path"] = json!(path);
        }
        Ok((dir, named))
    }

    /// What is on the remote under `prefix`, as far as it can be read.
    fn fetch<T: serde::de::DeserializeOwned>(&self, prefix: &str) -> Option<Vec<T>> {
        self.fetch_result(prefix).ok()
    }

    fn fetch_result<T: serde::de::DeserializeOwned>(&self, prefix: &str) -> Result<Vec<T>, String> {
        let listed = self.fetch_listed(&[prefix], "%(contents:subject)")?;
        let key = key(&self.place.bundle).ok_or("state/copies.key can't be read")?;
        Ok(listed.lines().filter_map(|l| unseal(l, &key)).collect())
    }

    /// Every call on the remote, whoever it is for, by its id, and the route of each that was taken
    /// back. `None` is one that can't be read, as an older build's route can't: it says nothing but
    /// its id.
    fn calls_left(&self) -> Result<Vec<(String, Option<Call>)>, String> {
        let listed = self.fetch_listed(&[CALLS, UNCONFIRMED], "%(refname) %(contents:subject)")?;
        let key = key(&self.place.bundle).ok_or("state/copies.key can't be read")?;
        let (mut calls, mut routes) = (Vec::new(), Vec::new());
        for (at, sealed) in listed.lines().filter_map(|line| line.split_once(' ')) {
            let id = at.rsplit('/').next().unwrap_or(at).to_string();
            let call: Option<Call> = unseal(sealed, &key);
            if at.starts_with(CALLS) {
                calls.push((id, call));
            } else {
                routes.push((id, call));
            }
        }
        routes.retain(|(id, _)| calls.iter().all(|(call, _)| call != id));
        calls.append(&mut routes);
        Ok(calls)
    }

    /// The refs on the remote under `prefixes`, a line each as `format` says. The fetch and the list
    /// share one repository, which is gone afterwards.
    fn fetch_listed(&self, prefixes: &[&str], format: &str) -> Result<String, String> {
        let repo = self.calls_repo()?;
        let git = |args: &[&str]| self.git_at(repo.path(), args, None, &self.calls.stop);
        let refs: Vec<_> = prefixes.iter().map(|p| format!("+{p}*:{p}*")).collect();
        let mut fetch = vec!["fetch", "-q", "--prune", "--no-tags", &self.place.remote];
        fetch.extend(refs.iter().map(String::as_str));
        git(&fetch)?;
        let format = format!("--format={format}");
        let mut list = vec!["for-each-ref", &format];
        list.extend(prefixes);
        git(&list)
    }

    fn calls_git(&self, args: &[&str]) -> Result<String, String> {
        let repo = self.calls_repo()?;
        self.git_at(repo.path(), args, None, &self.calls.stop)
    }

    /// Each operation owns its refs and objects, so neither network waits nor tidy-ups contend.
    fn calls_repo(&self) -> Result<tempfile::TempDir, String> {
        let state = self.place.bundle.join("state");
        std::fs::create_dir_all(&state).map_err(|e| e.to_string())?;
        let repo = tempfile::Builder::new()
            .prefix("calls-")
            .tempdir_in(state)
            .map_err(|e| e.to_string())?;
        self.git_at(
            repo.path(),
            &["init", "-q", "--bare"],
            None,
            &self.calls.stop,
        )?;
        Ok(repo)
    }

    /// Looks for calls until the copy stops.
    pub(super) fn look_for_calls(&self) {
        while !self.calls.stop.load(Ordering::SeqCst) {
            if !self.alone() {
                self.make_calls();
            }
            let looked = std::time::Instant::now();
            while looked.elapsed() < LOOK_FOR_CALLS
                && !self.calls.stop.load(Ordering::SeqCst)
                && !self.calls.look_now.swap(false, Ordering::SeqCst)
            {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// What `input` asks for. A phone call is the same one however its first words and its person are
/// put, and an older machine gives neither. A message is the same one however its chat is named.
fn asked(input: &Value) -> Value {
    let mut asked = input.clone();
    if let Some(asked) = asked.as_object_mut() {
        asked.remove("opening");
        asked.remove("for");
        if let Ok(to) = destination(input) {
            asked.insert("sense".into(), json!(to.sense));
            asked.insert("conversation_id".into(), json!(to.conversation_id));
            asked.insert("in_reply_to".into(), json!(to.in_reply_to));
        }
    }
    asked
}

fn digest_of(input: &Value) -> String {
    let asked = ouro_sense_sdk::canonical_json(&asked(input));
    format!("{:x}", Sha256::digest(asked.as_bytes()))
}

#[cfg(test)]
mod contention;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ouro_arc::{SideEffectAttempt, SideEffectWithPayloadOutcome};
    use ouro_core::{ManualClock, telemetry::NullSink};

    fn copy(root: &Path) -> Copies {
        Copies::new(
            Place {
                bundle: root.into(),
                remote: String::new(),
                machine: "here".into(),
                name: "here".into(),
                host: String::new(),
                vault: None,
            },
            ArcStore::open(&root.join("sends.db")).unwrap(),
            Arc::new(ManualClock::new(20)),
            Box::new(Here::default),
            Arc::new(NullSink),
        )
    }

    fn message() -> Call {
        let input = json!({"sense":"teams","conversation_id":"test-chat","text":"synthetic"});
        let key = sent_key("cli:test", "local-id", &input).unwrap();
        Call {
            id: dispatch_id("cli:test", &key),
            tool: For::SendMessage,
            to: "there".into(),
            to_name: "there".into(),
            from: "here".into(),
            session: abroad("cli:test"),
            trust: Trust::Family,
            key,
            reminder: None,
            wake: None,
            input,
            digest: None,
            at_ms: 10,
            left_ms: 10,
            keep_back: false,
        }
    }

    fn begin(copy: &Copies, key: &str) -> SideEffectWithPayloadOutcome {
        let mut sent = message().input;
        sent["transport"] = sent["sense"].take();
        sent["idempotency_key"] = json!(key);
        journal(copy, key, &sent)
    }

    fn journal(copy: &Copies, key: &str, sent: &Value) -> SideEffectWithPayloadOutcome {
        let digest = Sha256::digest(ouro_sense_sdk::canonical_json(sent));
        copy.store
            .begin_side_effect_with_payload(
                &SideEffectAttempt {
                    idempotency_key: key,
                    action: "sense.outbound",
                    digest: &format!("{digest:x}"),
                    supports_idempotency: false,
                    can_reconcile: false,
                },
                sent,
                None,
                10,
            )
            .unwrap()
    }

    fn ask(copy: &Copies, key: &str, input: &Value) -> Result<String, NoReceipt> {
        ask_from(copy, "cli:test", key, input)
    }

    fn ask_from(
        copy: &Copies,
        session: &str,
        key: &str,
        input: &Value,
    ) -> Result<String, NoReceipt> {
        // Even a broken guard must not reach a transport in this test.
        copy.store.set_flag("paused", true, 12).unwrap();
        copy.send_through_another(
            For::SendMessage,
            session,
            Trust::Family,
            key,
            input,
            &[],
            false,
            &CancelToken::new(),
        )
    }

    #[test]
    fn a_refused_message_stays_refused_under_either_machine_key_after_restart() {
        let call = message();
        let derived = sent_key(&call.session, &call.id, &call.input).unwrap();
        assert_ne!(call.key, derived);
        for key in [&call.key, &derived] {
            let dir = tempfile::tempdir().unwrap();
            let first = copy(dir.path());
            assert!(first.made_before(None, "teams", &call).is_none());
            begin(&first, key);
            first.store.record_refusal(key, None, 11).unwrap();
            drop(first);
            let next = copy(dir.path());
            assert!(matches!(
                begin(&next, key),
                SideEffectWithPayloadOutcome::Existing { .. }
            ));
            assert!(
                matches!(next.made_before(None, "teams", &call), Some(Err(_))),
                "{key}"
            );
            // Under its own key the local journal settles it, refusing as above.
            assert_eq!(
                next.carries(true, "cli:test", &call.key, &call.input),
                *key == derived
            );
            let held = ask(&next, &call.key, &call.input).unwrap_err();
            assert!(
                !held.never_sent && held.why.contains("check the chat"),
                "{held:?}"
            );
        }
    }

    #[test]
    fn an_outstanding_call_cannot_bypass_a_local_attempt_or_its_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        let store = &copy.store;
        store
            .put_record(KIND_CALLS, &call.id, &json!(call))
            .unwrap();
        let send = |key| ask(&copy, key, &call.input);
        assert!(send(&call.key).unwrap_err().why.contains("paused"));
        let mut alias = call.clone();
        alias.key = "same-words-new-key".into();
        alias.id = dispatch_id("cli:test", &alias.key);
        assert!(matches!(
            copy.made_before(None, "teams", &alias),
            Some(Err(_))
        ));
        begin(&copy, &call.key);
        for refused in [false, true] {
            if refused {
                store.record_refusal(&call.key, None, 11).unwrap();
            }
            for key in [&*call.key, "same-words-new-key"] {
                let blocked = send(key).unwrap_err();
                assert!(
                    !blocked.never_sent && blocked.why.contains("check the chat"),
                    "{blocked:?}"
                );
            }
            assert!(matches!(
                copy.made_before(None, "teams", &call),
                Some(Err(_))
            ));
        }
        assert!(store.get_record(KIND_CALLS, &call.id).unwrap().is_some());
    }

    #[test]
    fn who_was_in_the_chat_is_told_once_and_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        let receipt = json!({"message_id": "m1", "people": ["Pat"]}).to_string();
        let told = copy.keep_receipt(&call, "key", &receipt).unwrap();
        assert!(told.contains("Pat"), "{told}");
        let kept = copy.store.get_side_effect("key").unwrap().unwrap();
        let kept = kept.receipt.unwrap();
        assert_eq!(kept["message_id"], "m1");
        assert!(kept.get("people").is_none(), "{kept}");
    }

    #[test]
    fn a_lost_reply_does_not_authorize_another_copy_to_send_even_once_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        let derived = sent_key(&call.session, &call.id, &call.input).unwrap();
        begin(&copy, &derived);
        copy.store.quarantine_side_effect(&derived, 11).unwrap();
        for cleared in [false, true] {
            if cleared {
                copy.store.clear_side_effect(&derived, 13).unwrap();
            }
            assert!(copy.carries(true, "cli:test", &call.key, &call.input));
            assert!(matches!(
                copy.made_before(None, "teams", &call),
                Some(Err(_))
            ));
            assert!(!ask(&copy, &call.key, &call.input).unwrap_err().never_sent);
        }
    }

    #[test]
    fn an_old_call_still_belongs_to_its_key_when_the_same_words_would_be_new() {
        let dir = tempfile::tempdir().unwrap();
        let mut copy = copy(dir.path());
        let call = message();
        copy.store
            .put_record(KIND_CALLS, &call.id, &json!(call))
            .unwrap();
        copy.clock = Arc::new(ManualClock::new(call.at_ms + SAME_CALL));
        assert!(!copy.carries(true, "cli:test", "new", &call.input));
        assert!(copy.carries(true, "cli:test", &call.key, &call.input));
        assert!(matches!(
            copy.made_before(None, "teams", &call),
            Some(Err(_))
        ));
    }

    #[test]
    fn a_delivery_is_replayed_but_a_handoff_is_not_claimed_as_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let mut call = message();
        let derived = sent_key(&call.session, &call.id, &call.input).unwrap();
        begin(&copy, &derived);
        copy.store
            .record_receipt(&derived, &json!({"external_message_id":"test-id"}), 11)
            .unwrap();
        let replay = |call: &Call| {
            let said = copy.made_before(None, "teams", call).unwrap().unwrap();
            serde_json::from_str::<Value>(&said).unwrap()
        };
        let delivered = replay(&call);
        assert_eq!(delivered["delivered"], true);
        assert_eq!(delivered["message_id"], "test-id");
        assert_eq!(
            ask(&copy, &call.key, &call.input).unwrap(),
            delivered.to_string()
        );
        call.key = "another-call".into();
        call.id = dispatch_id("cli:test", &call.key);
        let handed = json!({"handed":true,"sense":"teams","conversation_id":"test-chat","note":"Don't resend it","via":"other"});
        copy.store
            .record_sent_elsewhere(&call.key, &handed, 12)
            .unwrap();
        let said = replay(&call);
        assert_eq!(
            (&said["handed"], &said["note"]),
            (&handed["handed"], &handed["note"])
        );
        assert!(
            said["delivered"].is_null() && said["replayed"].is_null(),
            "{said}"
        );
        call.input["conversation_id"] = json!("other-chat");
        assert!(matches!(
            copy.made_before(None, "teams", &call),
            Some(Err(_))
        ));
    }

    #[test]
    fn old_relay_receipts_are_submissions_on_first_read_and_keep_the_actual_sending_copy() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let mut call = message();
        call.input["sense"] = json!("a2a");
        std::fs::write(
            dir.path().join("agent.json"),
            json!({
                "name":"synthetic",
                "outward":{"provider":"synthetic","model":"fixture"},
                "inner":{"provider":"synthetic","model":"fixture"},
            })
            .to_string(),
        )
        .unwrap();
        let daemon = Arc::new(Daemon::open(dir.path()).unwrap());
        for owner in [None, Some("third-copy")] {
            let key = sent_key("cli:test", owner.unwrap_or("first-copy"), &call.input).unwrap();
            call.key = key.clone();
            call.id = dispatch_id("cli:test", &key);
            let id = format!("relay:{key}");
            let mut receipt = json!({
                "sense":"a2a", "conversation_id":"test-chat", "delivered":true, "message_id":id,
            });
            if let Some(owner) = owner {
                receipt["via"] = json!("Third copy");
                receipt["via_machine"] = json!(owner);
            }
            let out: Value = serde_json::from_str(
                &copy
                    .keep_receipt(&call, &key, &receipt.to_string())
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(out["submission"], "relay_queued");
            assert!(out["delivered"].is_null());
            assert!(out["via_machine"].is_null());
            let saved = copy
                .store
                .get_side_effect(&key)
                .unwrap()
                .unwrap()
                .receipt
                .unwrap();
            assert_eq!(saved["via_machine"], owner.unwrap_or(&call.to));
            let replay = copy.make(&daemon, call.clone()).unwrap().said.unwrap();
            let replay: Value = serde_json::from_str(&replay).unwrap();
            assert_eq!(replay["via_machine"], saved["via_machine"]);
            assert_eq!(replay["message_id"], id);
        }
    }

    #[test]
    fn a_kept_receipt_says_when_it_cannot_vouch_for_the_words() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        let mut other = call.input.clone();
        other["text"] = json!("other words");
        let receipt = json!({"delivered":true,"sense":"teams","conversation_id":"test-chat"});
        for key in [&*call.key, "chosen"] {
            copy.store.record_sent_elsewhere(key, &receipt, 11).unwrap();
        }
        let said = |key: &str, input: &Value| {
            ask(&copy, key, input).map(|said| serde_json::from_str::<Value>(&said).unwrap())
        };
        let same = said(&call.key, &call.input).unwrap();
        assert!(
            same["replayed"] == true && same["receipt_of"].is_null(),
            "{same}"
        );
        assert!(said(&call.key, &other).is_err());
        let mut notes = Vec::new();
        for input in [&call.input, &other] {
            let said = said("chosen", input).unwrap();
            let note = said["receipt_of"].to_string();
            assert!(note.contains("they weren't sent"), "{note}");
            notes.push((said, note));
        }
        // Passed on by another machine, it still says so once, and is of no earlier message.
        let (passed_on, note) = notes.remove(0);
        copy.store
            .record_sent_elsewhere("daily", &passed_on, 12)
            .unwrap();
        let again = said("daily", &call.input).unwrap();
        assert_eq!(again["receipt_of"].to_string(), note);
    }

    #[test]
    fn an_earlier_sends_receipt_says_so_again_after_a_restart_and_then_a_new_one_goes() {
        let phone = json!({"to": "+15550142", "purpose": "to say it's ready"});
        for (tool, input) in [(For::SendMessage, message().input), (For::VoiceCall, phone)] {
            let dir = tempfile::tempdir().unwrap();
            let first = copy(dir.path());
            let key_of = |id: &str| match tool {
                For::VoiceCall => crate::hands::tools::phone_key("cli:test", id, &input),
                _ => sent_key("cli:test", id, &input).unwrap(),
            };
            let mut call = message();
            (call.tool, call.key, call.input) = (tool, key_of("turn-1"), input.clone());
            call.id = dispatch_id("cli:test", &call.key);
            // It has its receipt, and the daemon stopped before it forgot the call.
            let receipt = json!({
                "delivered": true, "sense": "teams", "conversation_id": "test-chat",
                "message_id": "m1", "via": "there",
            });
            first
                .store
                .record_sent_elsewhere(&call.key, &receipt, 11)
                .unwrap();
            let left = json!(call);
            first.store.set_flag("paused", true, 12).unwrap();
            let said = |copy: &Copies, key: &str| {
                let (family, cancel) = (Trust::Family, CancelToken::new());
                copy.send_through_another(
                    tool,
                    "cli:test",
                    family,
                    key,
                    &input,
                    &[],
                    false,
                    &cancel,
                )
                .map(|said| serde_json::from_str::<Value>(&said).unwrap())
            };
            let note = |said: &Value| said["receipt_of"].as_str().unwrap_or_default().to_string();
            for key in [&*key_of("turn-3"), "chosen"] {
                first.store.put_record(KIND_CALLS, &call.id, &left).unwrap();
                let told = said(&first, key).unwrap();
                assert_eq!(
                    (&told["via"], &told["message_id"]),
                    (&json!("there"), &json!("m1"))
                );
                assert_eq!(note(&told), OF_AN_EARLIER);
                let kept = first.store.get_record(KIND_CALLS, &call.id).unwrap();
                assert!(kept.is_none(), "it is over");
            }
            drop(first);
            let next = copy(dir.path());
            for key in [&*key_of("turn-3"), "chosen"] {
                let told = said(&next, key).unwrap();
                assert!(note(&told).ends_with(OF_AN_EARLIER), "{told}");
            }
            // The first try's own receipt is of nothing else.
            assert_eq!(note(&said(&next, &call.key).unwrap()), "");
            if tool == For::SendMessage {
                let resumed = crate::hands::tools::sent_receipt(
                    &next.store,
                    "cli:test",
                    "turn",
                    None,
                    "turn-3",
                    &input,
                );
                let resumed: Value = serde_json::from_str(&resumed.unwrap().unwrap()).unwrap();
                assert_eq!(note(&resumed), OF_AN_EARLIER);
                // Asked again it is a new message, which the pause holds here. No remote can say
                // that another machine never left it.
                let new = said(&next, &key_of("turn-4")).unwrap_err();
                assert!(!new.never_sent && new.why.contains("paused"), "{new:?}");
            }
        }
    }

    #[test]
    fn a_message_whose_sense_moved_is_never_called_unsent() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        for key in [&*call.key, "chosen"] {
            let mut sent = call.input.clone();
            sent.as_object_mut().unwrap().remove("sense");
            sent["transport"] = json!("teams-before");
            sent["idempotency_key"] = json!(key);
            journal(&copy, key, &sent);
            let receipt = json!({"external_message_id":"test-id"});
            copy.store.record_receipt(key, &receipt, 11).unwrap();
        }
        // A key made from the message still finds its receipt; a chosen one says it can't tell.
        assert!(
            ask(&copy, &call.key, &call.input)
                .unwrap()
                .contains("test-id")
        );
        let held = ask(&copy, "chosen", &call.input).unwrap_err();
        assert!(
            !held.never_sent && !held.why.contains(FOR_ANOTHER),
            "{held:?}"
        );
    }

    #[test]
    fn a_key_that_names_other_words_does_not_vouch_for_them() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        let mut other = call.input.clone();
        other["text"] = json!("other words");
        // The key of the other message, on a row that holds this one.
        let forged = sent_key("cli:test", "local-id", &other).unwrap();
        begin(&copy, &forged);
        let receipt = json!({"external_message_id":"test-id"});
        copy.store.record_receipt(&forged, &receipt, 11).unwrap();
        assert!(
            ask(&copy, &forged, &other)
                .unwrap_err()
                .why
                .contains(FOR_ANOTHER)
        );
        // The parts of these two run together into the same key.
        let one = json!({"sense":"teams","conversation_id":"a","text":"b\0c"});
        let two = json!({"sense":"teams","conversation_id":"a\0b","text":"c"});
        let key = sent_key("cli:test", "id", &one).unwrap();
        assert_eq!(Some(&key), sent_key("cli:test", "id", &two).as_ref());
        assert_eq!((key_is_of(&key, &one), key_is_of(&key, &two)), (None, None));
    }

    #[test]
    fn only_a_send_that_never_happened_may_start_again_here() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        begin(&copy, &call.key);
        copy.store.quarantine_side_effect(&call.key, 11).unwrap();
        assert!(matches!(
            begin(&copy, &call.key),
            SideEffectWithPayloadOutcome::Existing { .. }
        ));
        copy.store.clear_side_effect(&call.key, 13).unwrap();
        assert!(!copy.carries(true, "cli:test", &call.key, &call.input));
        assert!(matches!(
            begin(&copy, &call.key),
            SideEffectWithPayloadOutcome::Started { .. }
        ));
    }

    #[test]
    fn a_pending_reminder_cannot_answer_the_same_words_at_a_later_wake() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let mut call = message();
        call.session = abroad("scheduled:train");
        call.reminder = Some("scheduled:train:10".into());
        copy.store
            .put_record(KIND_CALLS, &call.id, &json!(call))
            .unwrap();
        assert_eq!(
            copy.unanswered(&call.session, &call.key, &call.input)
                .unwrap(),
            Some(call.clone())
        );
        assert_eq!(
            copy.unanswered(&call.session, "next-wake", &call.input)
                .unwrap(),
            None
        );
        let mut changed = call.input.clone();
        changed["text"] = json!("other words");
        assert!(copy.unanswered(&call.session, &call.key, &changed).is_err());
    }

    #[test]
    fn a_call_record_that_cannot_be_read_holds_up_only_its_own_message() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        let unread = json!({"key": call.key});
        copy.store.put_record(KIND_CALLS, "bad", &unread).unwrap();
        assert!(copy.carries(true, "cli:test", &call.key, &call.input));
        assert!(!copy.carries(true, "cli:test", "another", &call.input));
        copy.recover_forwarded_reminder("scheduled:unrelated:10")
            .unwrap();
    }

    #[test]
    fn a_receipt_answers_only_the_message_it_was_for() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        begin(&copy, "chosen");
        copy.store
            .record_receipt("chosen", &json!({"external_message_id":"test-id"}), 11)
            .unwrap();
        assert!(ask(&copy, "chosen", &call.input).is_ok());
        let file = json!([{"name":"a.png","mime":"image/png","sha256":"ab".repeat(32)}]);
        for (field, other) in [
            ("sense", json!("imessage")),
            ("conversation_id", json!("other-chat")),
            ("text", json!("other words")),
            ("in_reply_to", json!("m1")),
            ("attachments", file),
        ] {
            let mut call = call.clone();
            call.key = "chosen".into();
            call.input[field] = other;
            let held = ask(&copy, "chosen", &call.input).unwrap_err();
            // Another sense may be the same one, renamed, so that isn't called a different message.
            let differs = held.why.contains("a different message");
            assert_eq!(differs, field != "sense", "{held:?}");
            assert!(!held.never_sent, "{held:?}");
            // The same when another copy asks this one.
            let said = copy.made_before(None, "teams", &call);
            assert!(matches!(said, Some(Err(_))), "{field}: {said:?}");
        }
    }

    #[test]
    fn an_unreadable_send_is_not_a_missing_send() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let call = message();
        lock(&copy.state).unread.push(("there".into(), 10));
        let routes = || copy.carries(false, "cli:test", &call.key, &call.input);
        assert!(routes());
        begin(&copy, &call.key);
        rusqlite::Connection::open(dir.path().join("sends.db"))
            .unwrap()
            .execute(
                "UPDATE side_effect_journal SET attempts = ?1",
                [u64::from(u32::MAX) + 1],
            )
            .unwrap();
        assert!(copy.store.get_side_effect(&call.key).is_err());
        assert!(!routes());
        assert!(!ask(&copy, &call.key, &call.input).unwrap_err().never_sent);
        assert!(matches!(
            copy.made_before(None, "teams", &call),
            Some(Err(_))
        ));
    }

    /// The machine `here` with a remote, which `studio` left `calls` on.
    fn asked_by_studio(dir: &Path, calls: &[Call]) -> Copies {
        let mut here = copy(dir);
        let remote = dir.join("remote.git");
        let made = std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&remote)
            .status();
        assert!(made.unwrap().success());
        here.place.remote = remote.to_str().unwrap().into();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        make_key(dir).unwrap();
        hear(
            &here,
            json!({"machine": "studio", "name": "studio", "at_ms": 10, "senses": [], "stopped": true}),
        );
        for call in calls {
            put(&here, &format!("{CALLS}{}/{}", call.to, call.id), call);
        }
        here
    }

    /// Leaves `what`, sealed, on the remote at `at`.
    fn put(here: &Copies, at: &str, what: &impl Serialize) {
        let text = seal(what, &key(&here.place.bundle).unwrap()).unwrap();
        let repo = here.calls_repo().unwrap();
        let git = |args: &[&str], input: &str| {
            here.git_at(repo.path(), args, Some(input), &here.calls.stop)
                .unwrap()
        };
        let tree = git(&["mktree"], "");
        let commit = git(&["commit-tree", &tree, "-F", "-"], &text);
        let to = format!("{commit}:{at}");
        git(&["push", "-q", "-f", &here.place.remote, &to], "");
    }

    fn hear(here: &Copies, note: Value) {
        let peer = Peer::new(serde_json::from_value(note).unwrap(), 10, None);
        lock(&here.state).peers.insert("studio".into(), peer);
    }

    fn from_studio(to: &str) -> Call {
        let mut call = message();
        (call.from, call.to) = ("studio".into(), to.into());
        call.session = abroad("teams:test");
        call.id = dispatch_id("teams:test", &call.key);
        call
    }

    fn look(here: &Copies, key: &str, input: &Value) -> Result<Option<Call>, String> {
        here.left_by_another("teams:test", key, input, false, &CancelToken::new())
    }

    #[test]
    fn only_the_same_send_is_taken_for_one_that_another_machine_left() {
        let call = from_studio("there");
        let dir = tempfile::tempdir().unwrap();
        let here = asked_by_studio(dir.path(), std::slice::from_ref(&call));
        let mut chat = call.input.clone();
        chat["conversation_id"] = json!("another-chat");
        assert_eq!(look(&here, "new", &chat), Ok(None));
        let cancel = CancelToken::new();
        let elsewhere = here.left_by_another("teams:other", "new", &call.input, false, &cancel);
        assert_eq!(elsewhere, Ok(None));
        for key in [&call.key, "new"] {
            let dir = tempfile::tempdir().unwrap();
            let here = asked_by_studio(dir.path(), std::slice::from_ref(&call));
            let found = look(&here, key, &call.input).unwrap().unwrap();
            assert_eq!((&found.key, &found.id), (&call.key, &call.id));
            assert_eq!(found.from, "here", "the answer comes to this machine");
        }

        // While its sender may wait for the answer, it is that machine's.
        let note = json!({"machine": "studio", "name": "studio", "at_ms": 10, "senses": []});
        hear(&here, note);
        lock(&here.state).read_ms = 10;
        assert!(look(&here, "new", &call.input).is_err());

        // A later wake that says the same, and the same words a day later, are new.
        let mut reminder = call.clone();
        reminder.reminder = Some("scheduled:train:10".into());
        for (call, now) in [(reminder, 20), (call, SAME_CALL + 10)] {
            let dir = tempfile::tempdir().unwrap();
            let mut here = asked_by_studio(dir.path(), std::slice::from_ref(&call));
            here.clock = Arc::new(ManualClock::new(now));
            lock(&here.state).read_ms = now;
            assert_eq!(look(&here, "new", &call.input), Ok(None));
            assert!(look(&here, &call.key, &call.input).unwrap().is_some());
        }
    }

    #[test]
    fn a_send_that_was_taken_back_is_known_by_its_words_and_does_not_keep_them() {
        let call = from_studio("there");
        assert!(!json!(call.route()).to_string().contains("synthetic"));
        let mut spelled = call.input.clone();
        spelled["conversation_id"] = json!("teams:test-chat");
        spelled["in_reply_to"] = json!(" ");
        assert!(call.route().asks(&spelled));
        for key in [&call.key, "new"] {
            let dir = tempfile::tempdir().unwrap();
            let mut here = asked_by_studio(dir.path(), &[]);
            put(&here, &call.route_ref(), &call.route());
            let mut other = call.input.clone();
            other["text"] = json!("something else");
            assert_eq!(look(&here, "other", &other), Ok(None));
            let mut same = call.clone();
            same.from = "here".into();
            assert_eq!(look(&here, key, &call.input), Ok(Some(same)));

            // Once its turn has the receipt here, the same words are new to every machine.
            let receipt = json!({"external_message_id": "test-id"});
            here.store
                .record_sent_elsewhere(&call.key, &receipt, 11)
                .unwrap();
            here.clock = Arc::new(ManualClock::new(2 * WAIT + 10));
            assert!(here.take_back_finished());
            assert_eq!(here.calls_left(), Ok(vec![]));
        }

        // An older build's route says only which machine was asked.
        let dir = tempfile::tempdir().unwrap();
        let here = asked_by_studio(dir.path(), &[]);
        put(&here, &call.route_ref(), &"unconfirmed");
        let unreadable = look(&here, &call.key, &call.input).unwrap_err();
        assert!(unreadable.contains("can't be read"), "{unreadable}");
        assert_eq!(look(&here, "new", &call.input), Ok(None));
        let before = here.left_before(&call.id, false, &CancelToken::new());
        assert_eq!(before.unwrap().unwrap().0, "there");
    }

    #[test]
    fn what_this_machine_is_done_with_is_taken_off_the_remote_later() {
        let mut calls = [
            from_studio("there"),
            from_studio("there"),
            message(),
            from_studio("here"),
        ];
        for (n, call) in calls.iter_mut().enumerate() {
            call.id = format!("call-{n}");
        }
        calls[1].from = "here".into();
        // Its turn went on here and has its receipt.
        calls[3].key = "taken-over".into();
        let dir = tempfile::tempdir().unwrap();
        let mut here = asked_by_studio(dir.path(), &calls);
        // The last still waits for its receipt.
        here.store
            .put_record(KIND_CALLS, "call-2", &json!(calls[2]))
            .unwrap();
        let remote = std::mem::replace(&mut here.place.remote, "/nowhere".into());
        assert!(!here.take_back_finished());
        here.place.remote = remote;
        let receipt = json!({"external_message_id": "test-id"});
        here.store
            .record_sent_elsewhere("taken-over", &receipt, 11)
            .unwrap();
        // The machine that asked may still wait to hear of the last.
        assert!(!here.take_back_finished());
        let left = |here: &Copies| -> Vec<String> {
            let mut left: Vec<_> = here
                .calls_left()
                .unwrap()
                .into_iter()
                .map(|c| c.0)
                .collect();
            left.sort();
            left
        };
        assert_eq!(left(&here), ["call-0", "call-2", "call-3"]);
        here.clock = Arc::new(ManualClock::new(2 * WAIT + 10));
        assert!(here.take_back_finished());
        assert_eq!(left(&here), ["call-0", "call-2"]);
    }

    #[test]
    fn each_run_of_a_habit_or_task_sends_its_own_message() {
        let mut call = message();
        call.wake = Some("habit:pulse:10".into());
        let is_for = |wake| {
            let from = (call.session.as_str(), wake);
            call.is_for(from, "new", &call.input, 20)
        };
        assert_eq!(is_for(Some("habit:pulse:10")), Ok(true));
        assert_eq!(is_for(Some("habit:pulse:20")), Ok(false));
        let mut helper = message();
        helper.session = abroad("habit:pulse/sub-1");
        let its = (helper.session.as_str(), None);
        assert_eq!(helper.is_for(its, "new", &helper.input, 20), Ok(true));
        // Not known to be another run's, and not said to be this one's.
        let habit = abroad("habit:pulse");
        call.session.clone_from(&habit);
        assert!(call.is_for((&habit, None), "new", &call.input, 20).is_err());
        call.wake = None;
        let is_for = |wake| {
            let from = (call.session.as_str(), Some(wake));
            call.is_for(from, "new", &call.input, 20)
        };
        // As an older build leaves it, at 10.
        assert_eq!(is_for("habit:pulse:11"), Ok(false));
        assert!(is_for("habit:pulse:10").is_err());
        assert!(is_for("habit-manual:pulse:11").is_err());
    }

    #[test]
    fn a_send_left_twice_or_unreadable_is_not_made_anew() {
        let calls = [from_studio("there"), from_studio("elsewhere")];
        let dir = tempfile::tempdir().unwrap();
        let here = asked_by_studio(dir.path(), &calls);
        assert!(here.carries(true, "teams:test", &calls[0].key, &calls[0].input));
        assert!(look(&here, &calls[0].key, &calls[0].input).is_err());

        let dir = tempfile::tempdir().unwrap();
        let here = asked_by_studio(dir.path(), &[]);
        let at = format!("{CALLS}there/{}", calls[0].id);
        put(&here, &at, &json!("not a call"));
        assert!(look(&here, &calls[0].key, &calls[0].input).is_err());
        assert_eq!(look(&here, "new", &calls[0].input), Ok(None));
    }

    #[test]
    fn a_send_left_for_this_machine_is_made_here_once() {
        let call = from_studio("here");
        let dir = tempfile::tempdir().unwrap();
        let mut here = asked_by_studio(dir.path(), std::slice::from_ref(&call));
        // It hasn't, and may be making it now.
        assert!(look(&here, "new", &call.input).is_err());
        here.clock = Arc::new(ManualClock::new(WAIT + 10));
        lock(&here.state).read_ms = WAIT + 10;
        assert_eq!(look(&here, "new", &call.input), Ok(None));

        // It made it, and the machine that asked died before it took it back.
        let sent = sent_key(&call.session, &call.id, &call.input).unwrap();
        begin(&here, &sent);
        here.store
            .record_receipt(&sent, &json!({"external_message_id": "test-id"}), 11)
            .unwrap();
        assert!(here.carries(true, "teams:test", "new", &call.input));
        let said = ask_from(&here, "teams:test", "new", &call.input).unwrap();
        assert!(said.contains("test-id"), "{said}");
        // That one is over, and its receipt is kept for the turn that asked.
        let again = ask_from(&here, "teams:test", "new", &call.input).unwrap();
        assert!(again.contains("test-id"), "{again}");
        assert!(!here.carries(true, "teams:test", "later", &call.input));
    }

    #[test]
    fn a_phone_call_with_its_first_words_put_another_way_is_the_same_call() {
        let call = from_studio("there");
        let (from, now) = ((call.session.as_str(), call.wake.as_deref()), call.at_ms);
        let mut input = call.input.clone();
        input["opening"] = json!("Hi!");
        assert_eq!(call.is_for(from, &call.key, &input, now), Ok(true));
        assert_eq!(call.is_for(from, "new", &input, now), Ok(true));
        input["conversation_id"] = json!("other-chat");
        assert!(call.is_for(from, &call.key, &input, now).is_err());
        assert_eq!(call.is_for(from, "new", &input, now), Ok(false));
    }

    #[test]
    fn a_send_in_doubt_stays_so_past_its_turn_and_a_restart_until_the_remote_is_seen() {
        let input = message().input;
        let dir = tempfile::tempdir().unwrap();
        let here = asked_by_studio(dir.path(), &[]);
        let (remote, away) = (dir.path().join("remote.git"), dir.path().join("away"));
        std::fs::rename(&remote, &away).unwrap();
        let turn = json!({"key": "turn", "chat": "teams:test", "started_ms": 5, "state": "open"});
        let mut note = json!({"machine": "studio", "name": "studio", "at_ms": 10, "senses": []});
        note["turns"] = json!([turn]);
        hear(&here, note.clone());
        assert!(look(&here, "first", &input).is_err());
        note["turns"][0]["state"] = json!("done");
        hear(&here, note);
        assert!(look(&here, "next", &input).is_err());
        let mut reworded = input.clone();
        reworded["opening"] = json!("Hi!");
        assert!(look(&here, "reworded", &reworded).is_err());
        let mut other = input.clone();
        other["conversation_id"] = json!("other-chat");
        assert_eq!(look(&here, "other", &other), Ok(None));
        drop(here);

        // It has heard of no other machine yet.
        let mut here = copy(dir.path());
        here.place.remote = remote.to_str().unwrap().into();
        assert!(here.carries(true, "teams:test", "next", &input));
        std::fs::rename(&away, &remote).unwrap();
        *lock(&here.calls.look_failed) = None;
        assert_eq!(look(&here, "next", &input), Ok(None));
        std::fs::rename(&remote, &away).unwrap();
        assert_eq!(look(&here, "later", &input), Ok(None));
    }

    #[test]
    fn a_new_message_no_other_machine_had_is_not_held_once_its_sense_is_here() {
        let input = message().input;
        let dir = tempfile::tempdir().unwrap();
        let here = asked_by_studio(dir.path(), &[]);
        std::fs::remove_dir_all(dir.path().join("remote.git")).unwrap();
        let ended = CancelToken::new();
        ended.cancel();
        let said = here.left_by_another("teams:test", "first", &input, true, &ended);
        assert!(said.is_err(), "{said:?}");
        assert_eq!(look(&here, "next", &input), Ok(None));
    }

    #[test]
    fn a_remote_that_cannot_be_asked_holds_up_only_a_session_cut_off_elsewhere() {
        let call = from_studio("there");
        let dir = tempfile::tempdir().unwrap();
        let here = asked_by_studio(dir.path(), &[]);
        std::fs::remove_dir_all(dir.path().join("remote.git")).unwrap();
        assert_eq!(look(&here, "new", &call.input), Ok(None));
        for (chat, state, held) in [
            ("teams:test", "running", true),
            ("teams:test", "open", true),
            ("teams:test", "queued", false),
            ("teams:test", "done", false),
            ("teams:other", "running", false),
        ] {
            let turn = json!({"key": "turn", "chat": chat, "started_ms": 5, "state": state});
            let mut note = json!({"machine": "studio", "name": "studio", "at_ms": 10});
            note["senses"] = json!([]);
            note["turns"] = json!([turn]);
            hear(&here, note);
            let mut input = call.input.clone();
            input["text"] = json!(format!("{chat} {state}"));
            let said = look(&here, &input["text"].to_string(), &input);
            assert_eq!(said.is_err(), held, "{chat} {state}: {said:?}");
            assert_eq!(here.carries(true, "teams:test", "new", &input), held);
        }
        // It says so though the remote is back by the time it is to say anything.
        let turn = json!({"key": "turn", "chat": "teams:test", "started_ms": 5, "state": "open"});
        hear(
            &here,
            json!({"machine": "studio", "name": "studio", "at_ms": 10, "senses": [], "turns": [turn]}),
        );
        assert!(here.carries(true, "teams:test", "new", &call.input));
        let made = std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(dir.path().join("remote.git"))
            .status();
        assert!(made.unwrap().success());
        let said = ask_from(&here, "teams:test", "new", &call.input).unwrap_err();
        assert!(
            !said.never_sent && said.why.contains("can't be reached"),
            "{said:?}"
        );
        *lock(&here.calls.look_failed) = None;
        assert!(!here.carries(true, "teams:test", "new", &call.input));
        std::fs::remove_dir_all(dir.path().join("remote.git")).unwrap();

        let stopped = CancelToken::new();
        stopped.cancel();
        let said = here.left_by_another("teams:test", "new", &call.input, true, &stopped);
        assert!(said.unwrap_err().contains("can't be reached"));
    }

    /// Its wake would otherwise be kept as from a chat that exists on no machine.
    #[test]
    fn what_another_machine_asked_for_is_from_no_chat_here() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let from = |session: &str| crate::heart::wake_source(&copy.store, session, 20).place;
        assert_eq!(
            from("cli:test"),
            ouro_arc::Place::Chat("cli:test".to_owned())
        );
        assert_eq!(from(&message().session), ouro_arc::Place::Unknown);
    }
}
