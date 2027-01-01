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
    destination, is_same_message, key_is_of, phone_key, phoned_by, replayed_elsewhere,
    said_receipt, saved_job_receipt, says_the_same, sent_key,
};
use crate::heart::hand_off;
use crate::heart::monitors::ANOTHER_MACHINE;
use ouro_arc::{SENT_ELSEWHERE, SideEffectRecord, SideEffectStatus};
use ouro_core::{Alive, CancelToken, OsRng, Trust, random_hex};
use ouro_sense_host::host::Host;
use ouro_sense_host::media::OutboundMedia;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Calls for a machine are at `<CALLS><machine>/<id>`, answers for it at `<ANSWERS><machine>/<id>`.
const CALLS: &str = "refs/ouro/calls/";
const ANSWERS: &str = "refs/ouro/answers/";
/// A withdrawn message may have arrived. Keep only its route, outside the inbox any copy reads.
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
    /// Only the original machine has the job. Carry its return address, not the question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) requester: Option<ouro_sense_sdk::InboundParams>,
    /// What its first try was sent under here.
    key: String,
    /// The occurrence asking for this text, before its session is named abroad.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reminder: Option<String>,
    at_ms: u64,
    /// When it was last left for the other machine.
    left_ms: u64,
}

impl Call {
    fn request_ref(&self) -> String {
        format!("{CALLS}{}/{}", self.to, self.id)
    }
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

    fn blocked(self, why: String) -> NoReceipt {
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
pub(crate) fn abroad(session: &str) -> String {
    format!("{session} on another machine")
}

/// The same whichever machine asks, even after a different one takes over the turn.
fn call_id(session: &str, key: &str) -> String {
    let id = Sha256::digest(format!("{session}\n{key}"));
    id[..16].iter().map(|b| format!("{b:02x}")).collect()
}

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
    /// Some files came down, or a slow call has its answer, since the last look.
    look_now: AtomicBool,
}

/// A call's files, for as long as their folder is kept, and its input, which names them.
type Files = (tempfile::TempDir, Value);

#[derive(Default)]
struct AnswerRead {
    result: Mutex<Option<Result<Vec<Answer>, String>>>,
    ready: Condvar,
}

impl Calls {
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

    /// Whether to consult [`Self::send_through_another`]: the sense isn't connected here,
    /// or a previous call must be accounted for before either machine can send.
    pub fn carries(&self, connected: bool, session: &str, key: &str, input: &Value) -> bool {
        // Keep a pending call on its original path. send_through_another checks both keys
        // before leaving anything, and reports a call record it cannot read.
        if !matches!(self.unanswered(&abroad(session), key, input), Ok(None)) {
            return true;
        }
        let others = {
            let state = lock(&self.state);
            !state.peers.is_empty() || !state.unread.is_empty()
        };
        match self.store.get_side_effect(key) {
            Ok(Some(t)) if t.action == SENT_ELSEWHERE => true,
            Ok(None) if !matches!(self.as_receiver(session, key, input), Ok(None)) => true,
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
        let Some(mut row) = row else {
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
        if row.receipt.is_none()
            && tool == For::SendMessage
            && row.action == ouro_sense_sdk::method::OUTBOUND
            && destination(input)?.sense != "imessage"
        {
            row.receipt = self
                .store
                .returned_receipt(&row)
                .map_err(|e| e.to_string())?;
        }
        let receipt = (row.receipt.as_ref()).ok_or("an earlier attempt here has no receipt")?;
        // `None` when it can't be told.
        let (same, said) = match (tool, row.action.as_str()) {
            (For::SendMessage, ouro_sense_sdk::method::OUTBOUND) => (
                // A key made from the message settles what the row can't: its sense or chat may
                // have moved since.
                match sent
                    .as_ref()
                    .and_then(|sent| self.is_of(&row, &sent.payload, input))
                {
                    Some(false) => Some(false),
                    known => key_is_of(key, input).or(known),
                },
                said_receipt(
                    destination(input)?,
                    receipt,
                    sent.as_ref().map(|s| &s.payload),
                ),
            ),
            (For::SendMessage, SENT_ELSEWHERE) => {
                // Its digest is the receipt's own, which names the chat but not the words: those
                // are in the key, unless a caller chose it.
                let (of, mut said) = (key_is_of(key, input), receipt.clone());
                let chats = destination(input).ok().zip(destination(receipt).ok());
                let same = chats.map(|(asked, went)| {
                    let thread = receipt["thread_id"].as_str().or(went.thread_id);
                    let fallback = receipt["thread_fallback"].is_string()
                        && of == Some(true)
                        && asked.thread_id.is_some()
                        && thread.is_none();
                    asked.sense == went.sense
                        && asked.conversation_id == went.conversation_id
                        && (asked.thread_id == thread || fallback)
                });
                if of.is_none() {
                    said["receipt_of"] = json!(
                        "the first message sent with this key, whose words aren't kept here; if \
                         yours differ, they weren't sent, so use a new key"
                    );
                }
                (of.filter(|of| !of).or(same), replayed_elsewhere(said))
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
        // A main-chat fallback can be identified by the key of the original request.
        // A different explicit thread is always a different message.
        if !payload["thread_id"].is_null() && payload["thread_id"] != json!(to.thread_id) {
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
        let Some(derived) = sent_key(&abroad(session), &call_id(session, key), input) else {
            return Ok(None);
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
        cancel: &CancelToken,
    ) -> Result<String, NoReceipt> {
        let going_up = FILES_LIMIT * u32::from(!files.is_empty());
        let limit = going_up + Duration::from_millis(WAIT) + GIT_LIMIT;
        let _within = cancel.within(limit, Alive::WaitingFor("another machine"));
        let previous = |key: &str| {
            let prior = self.before_handoff(tool, key, input)?;
            if prior.is_none() && tool == For::SendMessage {
                self.as_receiver(session, key, input)
            } else {
                Ok(prior)
            }
        };
        if let Some(receipt) = previous(key).map_err(|why| tool.blocked(why))? {
            return Ok(receipt);
        }
        let sense = input["sense"].as_str().unwrap_or_default().trim();
        let waiting = self
            .unanswered(&abroad(session), key, input)
            .map_err(|why| tool.blocked(why))?;
        if let Some(call) = &waiting
            && call.key != key
            && let Some(receipt) = previous(&call.key).map_err(|why| tool.blocked(why))?
        {
            return Ok(receipt);
        }
        let mut asked = waiting.is_some();
        if self.paused(tool, sense) {
            let why = "outbound messaging is paused";
            // A turn resumed here can have left its call from another machine.
            let earlier = asked
                || !matches!(
                    self.left_before(&call_id(session, key), false, cancel),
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
                let (call, left_before) =
                    self.new_call(tool, sense, session, trust, key, input, now, cancel)?;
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
            requester: None,
            key: String::new(),
            reminder: None,
            at_ms: now,
            left_ms: now,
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
        loop {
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
                // Only this machine takes a call off, so one that isn't there never was.
                let at = call.request_ref();
                let seen = self.calls_git(&["ls-remote", &self.place.remote, &at]);
                let never = seen.is_ok_and(|refs| refs.is_empty());
                self.take_back(&at);
                return match left {
                    // One still on its way would be refused by now.
                    Err(why) if late && never => End::Never(why),
                    _ if paused => End::Paused,
                    _ => End::Silent,
                };
            }
            std::thread::sleep(LOOK_FOR_ANSWER);
        }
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

    /// Keeps the receipt of `call` as this machine's own send under `key`, and under the first
    /// try's, so a turn that a restart starts over finds it.
    fn keep_receipt(&self, call: &Call, key: &str, receipt: &str) -> Result<String, NoReceipt> {
        let mut receipt: Value = serde_json::from_str(receipt).unwrap_or_else(|_| json!({}));
        if receipt["handed"] == true
            && let Some(run) = &call.reminder
        {
            let send = sent_key(&call.session, &call.id, &call.input)
                .ok_or_else(|| call.tool.unknown("could not identify the handed message"))?;
            self.store
                .forward_reminder(run, &call.to, &send, None)
                .map_err(|e| call.tool.unknown(e))?;
        }
        receipt["via"] = json!(call.to_name);
        let mut kept = receipt.clone();
        // As a sense's own receipt names it.
        if receipt["message_id"].is_string() {
            kept["external_message_id"] = receipt["message_id"].clone();
        }
        let now = self.clock.now_ms();
        let keep = |key: &str| self.store.record_sent_elsewhere(key, &kept, now).is_ok();
        if keep(key) && keep(&call.key) {
            self.forget(call);
        }
        Ok(receipt.to_string())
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
        let now = self.clock.now_ms();
        let mut found = Vec::new();
        for record in self.store.list(KIND_CALLS).map_err(|e| e.to_string())? {
            let ours = record.body["key"] == key || asked(&record.body["input"]) == asked(input);
            let call: Call = match serde_json::from_value(record.body) {
                Ok(call) => call,
                Err(e) if ours => return Err(e.to_string()),
                Err(_) => continue,
            };
            // The window tells when the same words under a NEW key are a new message.
            // It never settles the original call, which a restart may still ask about.
            // Separate wakes can ask for the same words in the same session.
            if call.key != key
                && (call.reminder.is_some() || now.saturating_sub(call.at_ms) >= SAME_CALL)
            {
                continue;
            }
            let same = call.session == session && asked(&call.input) == asked(input);
            match (call.key == key, same) {
                (true, true) => return Ok(Some(call)),
                (true, false) => {
                    return Err("the same key is waiting for an answer to a different call".into());
                }
                (false, true) => found.push(call),
                (false, false) => {}
            }
        }
        match found.len() {
            0 | 1 => Ok(found.pop()),
            _ => Err("more than one earlier call is waiting for an answer".into()),
        }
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

    /// Whether a call waited as long as one does. The clock may be set back meanwhile.
    fn waited(&self, from: u64, began: std::time::Instant) -> bool {
        self.clock.now_ms().saturating_sub(from) >= WAIT
            || began.elapsed() >= Duration::from_millis(WAIT)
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
        let id = call_id(session, key);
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
            && rec.body.one_shot
            && let Some(target) = rec.body.target_sense.as_deref().map(str::trim)
            && let Some(chat) = rec.body.target_conversation_id.as_deref()
            && let Ok(dest) = crate::hands::tools::destination(input)
            && dest.sense == target
            && dest.thread_id.is_none()
        {
            let host = self.calls.daemon().and_then(|d| d.sense_host());
            let transport = host.as_ref().map(|h| h.unprompted_transport(target));
            let address = ouro_core::session::send_target_on(
                target,
                transport.as_deref().unwrap_or(target),
                chat,
            );
            if address == (dest.conversation_id, None) {
                reminder = Some(task_run(task, due));
            }
        }
        let requester = if tool == For::SendMessage
            && !has_files(input)
            && let Ok(to) = destination(input)
        {
            hand_off::asked_in(&self.store, session, sense, to.conversation_id)
        } else {
            None
        };
        let call = Call {
            id,
            tool,
            to,
            to_name,
            from: self.place.machine.clone(),
            session: abroad(session),
            trust,
            input: input.clone(),
            requester,
            key: key.into(),
            reminder,
            at_ms: now,
            left_ms: now,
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
        // Expiry forbids starting a send, not acknowledging one already in the chat.
        if call.tool == For::SendMessage
            && hand_off::job_in(&call.session).is_some_and(hand_off::is_job)
            && let Some(key) = sent_key(&call.session, &call.id, &call.input)
            && let Some(prior) = saved_job_receipt(&self.store, &key, &call.input).transpose()
        {
            return Some(Answer {
                id: call.id,
                left_ms: call.left_ms,
                said: prior.map_err(|e| call.tool.unknown(e)),
            });
        }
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
        let said = said.map_err(|why| {
            if again {
                return NoReceipt {
                    why,
                    never_sent: false,
                };
            }
            let why = why.trim_end_matches('.');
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
        if call.tool == For::SendMessage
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
            match self.unanswered(&call.session, &call.key, &call.input) {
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
        let ours = |a: &Answer| a.id == call.id && (a.said.is_ok() || a.left_ms == call.left_ms);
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
        self.take_back(&call.request_ref());
        if call.tool == For::SendMessage {
            self.take_back(&format!("{UNCONFIRMED}{}/{}", call.to, call.id));
        }
    }

    /// Takes the ref `at` off the remote. Whether it is off.
    fn take_back(&self, at: &str) -> bool {
        let remote = &self.place.remote;
        self.calls_git(&["push", "-q", remote, &format!(":{at}")])
            .is_ok()
            || self
                .calls_git(&["ls-remote", remote, at])
                .is_ok_and(|refs| refs.is_empty())
    }

    fn leave_call(&self, call: &Call) -> Result<(), String> {
        let route = (call.tool == For::SendMessage)
            .then(|| format!("{UNCONFIRMED}{}/{}", call.to, call.id));
        self.leave(&call.request_ref(), call, route.as_deref())
    }

    /// Leaves `what` on the remote, sealed, at the ref `at`.
    fn leave(&self, at: &str, what: &impl Serialize, route: Option<&str>) -> Result<(), String> {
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
        // The marker says its route, so that no two are the same commit: calls left in one second would all
        // push the same object, and on Windows git refuses a push that loses that race (#5660).
        if let Some(route) = route {
            let empty = self.git_at(
                repo,
                &["commit-tree", &tree, "-m", route],
                None,
                &self.calls.stop,
            )?;
            let marker = format!("+{empty}:{route}");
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
        let repo = self.calls_repo()?;
        let refs = format!("+{prefix}*:{prefix}*");
        let remote = &self.place.remote;
        self.git_at(
            repo.path(),
            &["fetch", "-q", "--prune", "--no-tags", remote, &refs],
            None,
            &self.calls.stop,
        )?;
        let key = key(&self.place.bundle).ok_or("state/copies.key can't be read")?;
        let listed = self.git_at(
            repo.path(),
            &["for-each-ref", "--format=%(contents:subject)", prefix],
            None,
            &self.calls.stop,
        )?;
        Ok(listed.lines().filter_map(|l| unseal(l, &key)).collect())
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

/// What `input` asks for. The same phone call with its first words put another way, or with none
/// from an older machine, is still that call.
fn asked(input: &Value) -> Value {
    let mut asked = input.clone();
    if let Some(asked) = asked.as_object_mut() {
        asked.remove("opening");
    }
    asked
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
            id: call_id("cli:test", &key),
            tool: For::SendMessage,
            to: "there".into(),
            to_name: "there".into(),
            from: "here".into(),
            session: abroad("cli:test"),
            trust: Trust::Family,
            key,
            requester: None,
            reminder: None,
            input,
            at_ms: 10,
            left_ms: 10,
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
        // Even a broken guard must not reach a transport in this test.
        copy.store.set_flag("paused", true, 12).unwrap();
        copy.send_through_another(
            For::SendMessage,
            "cli:test",
            Trust::Family,
            key,
            input,
            &[],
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
        alias.id = call_id("cli:test", &alias.key);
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
        call.id = call_id("cli:test", &call.key);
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
    fn a_receipt_on_either_copy_belongs_to_its_thread() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let input = |chat: &str| json!({"sense":"a2a","conversation_id":chat,"text":"Ready."});
        let topic = input("a2a:did:key:p#boat");
        let sent = json!({"transport":"a2a","conversation_id":"did:key:p","thread_id":"boat",
            "idempotency_key":"local","text":"Ready."});
        journal(&copy, "local", &sent);
        copy.store
            .record_receipt(
                "local",
                &json!({"external_message_id":"m1","delivered_at":11}),
                11,
            )
            .unwrap();
        let local = ask(&copy, "local", &topic).unwrap();
        let receipt: Value = serde_json::from_str(&local).unwrap();
        assert_eq!(receipt["thread_id"], "boat");
        assert_eq!(receipt["delivered_at"], 11);
        assert_eq!(receipt["session"], "a2a:did:key:p#boat");
        copy.store
            .record_sent_elsewhere("remote", &receipt, 12)
            .unwrap();
        for key in ["local", "remote"] {
            assert!(ask(&copy, key, &topic).is_ok());
            for other in ["a2a:did:key:p#dock", "did:key:p"] {
                assert!(
                    ask(&copy, key, &input(other))
                        .unwrap_err()
                        .why
                        .contains(FOR_ANOTHER)
                );
            }
        }
    }

    #[test]
    fn a_receiving_copy_replays_a_pending_thread_receipt_after_restart() {
        for threading in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut call = message();
            call.input["conversation_id"] = json!("teams:test-chat#one");
            call.key = sent_key("cli:test", "local-id", &call.input).unwrap();
            call.id = call_id("cli:test", &call.key);
            let key = sent_key(&call.session, &call.id, &call.input).unwrap();
            let first = copy(dir.path());
            let sent = json!({"transport":"teams","conversation_id":"test-chat",
                "thread_id":threading.then_some("one"),"idempotency_key":key,"text":"synthetic"});
            journal(&first, &key, &sent);
            rusqlite::Connection::open(first.store.path())
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER block BEFORE UPDATE ON side_effect_journal
                 WHEN NEW.status = 'receipt' BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
                )
                .unwrap();
            let receipt = json!({"external_message_id":"first","delivered_at":11});
            assert!(first.store.record_receipt(&key, &receipt, 11).is_err());
            drop(first);
            let next = copy(dir.path());
            let replay = next.made_before(None, "teams", &call).unwrap().unwrap();
            let replay: Value = serde_json::from_str(&replay).unwrap();
            assert_eq!(replay["message_id"], "first");
            assert_eq!(replay["delivered_at"], 11);
            assert_eq!(
                replay["session"],
                if threading {
                    "teams:test-chat#one"
                } else {
                    "teams:test-chat"
                }
            );
            assert_eq!(replay["thread_fallback"].is_string(), !threading);
            assert!(next.store.has_saved_receipt(&key).unwrap());
            assert_eq!(
                next.store.get_side_effect(&key).unwrap().unwrap().attempts,
                1
            );
        }
    }

    #[test]
    fn a_thread_receipt_still_matches_the_address_used_before_a_peer_changed_keys() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let input =
            json!({"sense":"a2a","conversation_id":"a2a:did:key:before#boat","text":"Ready."});
        let key = sent_key("cli:test", "local-id", &input).unwrap();
        let sent = json!({"transport":"a2a","conversation_id":"did:key:now","thread_id":"boat",
            "idempotency_key":key,"text":"Ready."});
        journal(&copy, &key, &sent);
        copy.store
            .record_receipt(&key, &json!({"external_message_id":"m1"}), 11)
            .unwrap();
        let receipt: Value = serde_json::from_str(&ask(&copy, &key, &input).unwrap()).unwrap();
        assert_eq!(receipt["session"], "a2a:did:key:now#boat");
        let remote = sent_key("cli:test", "remote-id", &input).unwrap();
        copy.store
            .record_sent_elsewhere(&remote, &receipt, 12)
            .unwrap();
        let replay: Value = serde_json::from_str(&ask(&copy, &remote, &input).unwrap()).unwrap();
        assert_eq!(replay["session"], receipt["session"]);
        assert_eq!(replay["message_id"], "m1");
    }

    #[test]
    fn a_copy_can_confirm_the_main_chat_fallback_only_for_the_requested_thread() {
        let dir = tempfile::tempdir().unwrap();
        let copy = copy(dir.path());
        let input =
            json!({"sense":"teams","conversation_id":"teams:test-chat#one","text":"synthetic"});
        let key = sent_key("cli:test", "local-id", &input).unwrap();
        begin(&copy, &key);
        copy.store
            .record_receipt(&key, &json!({"external_message_id":"m1"}), 11)
            .unwrap();
        let receipt: Value = serde_json::from_str(&ask(&copy, &key, &input).unwrap()).unwrap();
        assert_eq!(receipt["session"], "teams:test-chat");
        assert!(receipt["thread_fallback"].is_string());
        let remote = sent_key("cli:test", "remote-id", &input).unwrap();
        copy.store
            .record_sent_elsewhere(&remote, &receipt, 12)
            .unwrap();
        assert!(ask(&copy, &remote, &input).is_ok());
        let other =
            json!({"conversation_id":"teams:test-chat#two", "sense":"teams","text":"synthetic"});
        assert!(ask(&copy, &remote, &other).is_err());
        assert!(ask(&copy, &key, &other).is_err());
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
        for input in [&call.input, &other] {
            let note = said("chosen", input).unwrap()["receipt_of"].to_string();
            assert!(note.contains("they weren't sent"), "{note}");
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
}
