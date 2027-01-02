//! The turns running now, and how to steer one. The daemon lists the turns it runs itself
//! (Control API messages, scheduled tasks, habits); the sense host lists its chats' turns. Both
//! [`crate::Daemon::steer_turn`] and the `steer_session` tool reach either through [`Steering`],
//! so one session can tap another's running turn on the shoulder.

use crate::nerves::surface_usage::LedgerSink;
use crate::proprioception::askers::Place;
use crate::proprioception::receipts;
use crate::{OwnTurn, TurnRequest};
use ouro_arc::{ArcStore, MadeFor, Moment};
use ouro_core::ToolDescriptor;
use ouro_core::exec::{
    CancelToken, Progress, ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust, WeakTurn,
};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink, Turn};
use ouro_core::waiting::BESIDE;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
use ouro_sense_host::host::Host;
use ouro_sense_host::identity::{GroupChat, asker_key};
use ouro_sense_host::runner::ReplyTo;
use ouro_sense_host::steer::{ActiveTurn, SteerError, SteerReceipt};
use ouro_sense_sdk::{AskedBy, InboundParams};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

type SaidReaders = (Option<String>, Option<GroupChat>);
type TurnTools = (WeakTurn, Vec<String>);

pub struct Steering {
    /// The turns running on tokens the daemon made, by canonical session.
    own: Mutex<HashMap<String, OwnTurn>>,
    sense_host: Arc<Mutex<Option<Host>>>,
    sink: Arc<LedgerSink>,
    /// What each session has read of the others, whole and as the gist. Kept in memory: after a
    /// restart a session starts over with the board's first look.
    read: Mutex<HashMap<(String, bool), Read>>,
    /// Whether only Family reads a session whose turn goes on after a restart, until it looks.
    resumed: Mutex<HashMap<String, bool>>,
    /// Who each session's turn last said it answers and who reads along. Chats in a terminal or a
    /// developer tool have no journal that says so.
    readers: Mutex<HashMap<String, SaidReaders>>,
    /// Who reads what this machine answers another's session, as that one said.
    read_by: Mutex<HashMap<String, Vec<String>>>,
    /// The tools each live turn ran up to its last finished step.
    ran: Mutex<HashMap<String, Vec<TurnTools>>>,
    /// The message each live turn answers, by [`Turn::id`]: a look runs on a token of its own, and
    /// only its thread says which turn it is for.
    asked: Mutex<HashMap<i64, (WeakTurn, String)>>,
}

/// Journal keys, and when each happened.
#[derive(Default)]
struct Read {
    looked_ms: Option<u64>,
    /// When a turn that looked was last saved.
    saved_ms: Option<u64>,
    saved: HashMap<String, u64>,
    /// Shown to the running turn, which isn't saved yet: a turn that fails showed nothing.
    shown: HashMap<String, u64>,
}

/// Who began a turn, for what it sends another agent.
#[derive(Debug, Clone)]
pub(crate) struct Asker {
    /// Who asked the agent whose message began it.
    passed_on: Option<AskedBy>,
    /// The conversation of the agent whose message began it.
    agent: Option<String>,
    /// The person or agent it answers, when it knows them.
    person: Option<AskedBy>,
    /// What tells who it answers from others in the same session.
    whose: String,
    /// The `send_message` arguments that reach where it was asked.
    reply: Option<Value>,
    /// The session it was asked in, when that isn't the turn's own.
    chat: Option<String>,
}

/// Whose ask a message to another agent passes on.
pub(crate) enum PassesOn {
    /// As the agent it goes to said it.
    Back(AskedBy),
    /// Someone who asked in `place`.
    On(AskedBy, Place),
}

/// The chat of `session`: someone answered beside a busy turn asked in the same one.
fn chat_of(session: &str) -> String {
    session.strip_suffix(BESIDE).unwrap_or(session).into()
}

impl Asker {
    /// Where they asked, for a turn that runs in `session`.
    fn chat_in(&self, session: &str) -> String {
        self.chat.clone().unwrap_or_else(|| chat_of(session))
    }

    pub(crate) fn of(req: &TurnRequest) -> Self {
        let to = req.reply_to.as_ref();
        let known = req.sender_name.is_some() || req.friend_id.is_some();
        let whose = match (&req.asked_by, &req.friend_id, &req.sender_name) {
            (Some(first), ..) if first.who.is_some() || first.name.is_some() => asker_key(first),
            // A friend's record here is the agent's, not the person's it says nothing of.
            (None, Some(who), _) | (None, _, Some(who)) => who.clone(),
            // Two people it doesn't know are never taken for one.
            _ => {
                let key = req.inbound_key.as_deref().unwrap_or_default();
                ouro_arc::answers(key).into()
            }
        };
        // An agent's thread is no address of its own, but the agent is still who wrote. Somebody
        // else can start a turn in its chat too, from this machine.
        let wrote = req.asked_by.is_some() || req.transport.as_deref() == Some(receipts::PEERS);
        let threaded = || {
            let of = req
                .session
                .strip_prefix(receipts::PEERS)?
                .strip_prefix(':')?;
            Some(of.split('#').next().unwrap_or(of).to_string())
        };
        let peer = match to {
            Some(to) => (to.sense == receipts::PEERS).then(|| to.conversation_id.clone()),
            None => threaded().filter(|_| wrote),
        };
        let reply = match (to, &peer) {
            (Some(to), _) => Some((to.sense.as_str(), &to.conversation_id)),
            (None, Some(peer)) => Some((receipts::PEERS, peer)),
            (None, None) => None,
        };
        Self {
            whose,
            chat: None,
            // Without the thread: one person has one reference in a chat, whatever they answer.
            reply: reply.map(|(sense, chat)| json!({"sense": sense, "conversation_id": chat})),
            passed_on: req.asked_by.clone(),
            agent: peer,
            person: known.then(|| AskedBy {
                name: req.sender_name.clone(),
                trust: None,
                chat: req.transport.clone(),
                message: to
                    .and_then(|to| to.message_id.clone())
                    .or_else(|| req.inbound_key.clone()),
                who: None,
            }),
        }
    }

    /// Who the task that runs in `session` was made for.
    pub(crate) fn of_task(arc: &ArcStore, session: &str) -> Option<Self> {
        let id = session.strip_prefix("scheduled:")?;
        Some(arc.get_scheduled_task(id).ok()??.body.made_for?.into())
    }

    /// Who the turn they began runs for, in `session` or a sub-agent of it.
    pub(crate) fn runs_for(&self, session: &str) -> Option<MadeFor> {
        let asked = self.passed_on.as_ref().or(self.person.as_ref())?;
        Some(MadeFor {
            asked: json!(asked),
            // Kept apart from the rest even if it can't be told which agent said it.
            agent: (self.passed_on.is_some()).then(|| self.agent.clone().unwrap_or_default()),
            whose: self.whose.clone(),
            chat: self.chat_in(session.split("/sub-").next().unwrap_or(session)),
            reply: self.reply.clone(),
        })
    }

    /// Whose ask another agent passed on.
    pub(crate) fn passed_on(&self) -> Option<&AskedBy> {
        self.passed_on.as_ref()
    }

    /// Who began `session`'s turn that goes on after an approval, from the message that began it:
    /// the sense that brought it, what it said and its key.
    pub(crate) fn of_message(
        bundle_root: &Path,
        session: &str,
        (sense, p, key): (&str, &InboundParams, &str),
    ) -> Self {
        let tenant = ouro_sense_host::host::tenant_of(p);
        let friend = BundleFriends::new(bundle_root).lookup_in_tenant(
            &p.transport,
            &p.sender_external_id,
            tenant,
        );
        let mut req = TurnRequest::new(session, "");
        req.asked_by = ouro_sense_host::identity::asked_by(p);
        req.transport = Some(p.transport.clone());
        req.inbound_key = Some(key.into());
        (req.friend_id, req.sender_name) = friend.map(|f| (f.id, f.name)).unzip();
        let here = p.transport == receipts::PEERS
            || session == format!("{}:{}", p.transport, p.conversation_id);
        req.reply_to = here.then(|| ReplyTo {
            sense: sense.into(),
            conversation_id: p.conversation_id.clone(),
            message_id: p.transport_meta["message_id"].as_str().map(String::from),
            in_reply_to: None,
        });
        Self::of(&req)
    }
}

impl From<MadeFor> for Asker {
    /// Who a piece of work made for `by` is made for when it goes on.
    fn from(by: MadeFor) -> Self {
        let asked = AskedBy::read(&by.asked);
        let (passed_on, person) = match &by.agent {
            Some(_) => (asked, None),
            None => (None, asked),
        };
        // Work an agent asked for in its own name is answered to it as before.
        let itself = by
            .reply
            .as_ref()
            .filter(|to| to["sense"] == receipts::PEERS);
        let itself = itself.and_then(|to| to["conversation_id"].as_str().map(String::from));
        Self {
            passed_on,
            person,
            agent: by.agent.or(itself),
            whose: by.whose,
            reply: by.reply,
            chat: Some(by.chat),
        }
    }
}

std::thread_local! {
    /// Who the tool call on this thread is made for.
    static CALLED_FOR: RefCell<Option<Arc<Asker>>> = const { RefCell::new(None) };
}

fn called_for() -> Option<Arc<Asker>> {
    CALLED_FOR.with_borrow(Clone::clone)
}

/// A turn's tools, or its sub-agents', whose every call is made for whoever began that turn. A call
/// can end after somebody else's turn began in the same chat, so the chat can't say whose it is.
struct CalledFor {
    asker: Option<Arc<Asker>>,
    tools: Arc<dyn ToolExecutor>,
}

/// `tools`, with each call made for `asker`.
pub(crate) fn made_for(
    asker: Option<Arc<Asker>>,
    tools: Arc<dyn ToolExecutor>,
) -> Arc<dyn ToolExecutor> {
    Arc::new(CalledFor { asker, tools })
}

/// Puts back whoever the thread's call was made for, also when the call panics.
struct Before(Option<Arc<Asker>>);

impl Drop for Before {
    fn drop(&mut self) {
        CALLED_FOR.set(self.0.take());
    }
}

impl CalledFor {
    fn begin(&self) -> Before {
        Before(CALLED_FOR.replace(self.asker.clone()))
    }
}

impl ToolExecutor for CalledFor {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.tools.descriptors()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let _before = self.begin();
        self.tools.execute(call, ctx)
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let _before = self.begin();
        self.tools.execute_cancellable(call, ctx, cancel)
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.tools.why_missing(tool)
    }
}

/// Who the call being made in `session` is for, when its turn knows: what a task it makes keeps.
pub(crate) fn runs_for(session: &str) -> Option<MadeFor> {
    called_for()?.runs_for(session)
}

/// Whose ask another agent passed on for the call being made.
pub(crate) fn passed_on() -> Option<AskedBy> {
    called_for()?.passed_on.clone()
}

/// Whether another agent asked for the call being made in its own name, known by a friend record
/// or not.
pub(crate) fn in_own_name() -> bool {
    called_for().is_some_and(|asker| asker.agent.is_some() && asker.passed_on.is_none())
}

/// Whose ask a message `session`'s turn, trusted at `trust`, sends another agent passes on.
/// `goes_to` says whether that agent is the one with a given id. A sub-agent's message is the
/// turn's that started it. `None` when it is this agent's own work, or its answer to that agent.
pub(crate) fn asked_by(
    session: &str,
    trust: Trust,
    goes_to: impl Fn(&str) -> bool,
) -> Option<PassesOn> {
    let asker = called_for();
    let asker = asker.as_deref();
    let session = session.split("/sub-").next().unwrap_or(session);
    let asked = match asker {
        // Back to the agent that said it, as it said it: how far this one trusts that agent
        // says nothing about who asked.
        Some(Asker {
            passed_on: Some(first),
            agent: Some(agent),
            ..
        }) if goes_to(agent) => return Some(PassesOn::Back(first.clone())),
        Some(Asker {
            passed_on: Some(first),
            ..
        }) => first.clone(),
        Some(asker) if asker.agent.as_deref().is_some_and(&goes_to) => return None,
        Some(Asker {
            person: Some(person),
            ..
        }) if trust != Trust::Own => person.clone(),
        _ if trust.is_guest() => AskedBy::default(),
        _ => return None,
    };
    let asked = AskedBy {
        trust: Some(trust.as_str().into()),
        who: None,
        ..asked
    };
    let place = Place {
        session: asker.map_or_else(|| chat_of(session), |a| a.chat_in(session)),
        whose: asker.map(|a| a.whose.clone()).unwrap_or_default(),
        reply: asker.and_then(|a| a.reply.clone()),
    };
    Some(PassesOn::On(asked, place))
}

impl Steering {
    pub(crate) fn new(sense_host: Arc<Mutex<Option<Host>>>, sink: Arc<LedgerSink>) -> Self {
        Self {
            own: Mutex::new(HashMap::new()),
            sense_host,
            sink,
            read: Mutex::new(HashMap::new()),
            resumed: Mutex::new(HashMap::new()),
            readers: Mutex::new(HashMap::new()),
            read_by: Mutex::new(HashMap::new()),
            ran: Mutex::new(HashMap::new()),
            asked: Mutex::new(HashMap::new()),
        }
    }

    /// Notes what this turn has run; its workers can outlive the turn itself.
    pub(crate) fn note_ran(&self, session: &str, turn: &CancelToken, tools: Vec<String>) {
        let mut ran = self.ran.lock().unwrap_or_else(PoisonError::into_inner);
        ran.retain(|_, turns| {
            turns.retain(|(turn, _)| turn.is_alive());
            !turns.is_empty()
        });
        let turns = ran.entry(session.into()).or_default();
        if let Some((_, noted)) = turns.iter_mut().find(|(noted, _)| noted.matches(turn)) {
            *noted = tools;
        } else {
            turns.push((turn.weak_turn(), tools));
        }
    }

    /// Notes the message this thread's turn answers.
    pub(crate) fn note_asked(&self, turn: &CancelToken, message: &str) {
        let Some(id) = Turn::current().map(|turn| turn.id) else {
            return;
        };
        let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        asked.retain(|_, (turn, _)| turn.is_alive());
        asked.insert(id, (turn.weak_turn(), message.into()));
    }

    /// The message this thread's turn answers, or `None` when none was noted.
    pub(crate) fn asked(&self) -> Option<String> {
        let id = Turn::current()?.id;
        let asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        asked.get(&id).map(|(_, message)| message.clone())
    }

    /// What this turn has run, or `None` when this daemon saw no such turn.
    pub(crate) fn ran(&self, session: &str, turn: &CancelToken) -> Option<Vec<String>> {
        let ran = self.ran.lock().unwrap_or_else(PoisonError::into_inner);
        ran.get(session)?
            .iter()
            .find(|(noted, _)| noted.matches(turn))
            .map(|(_, tools)| tools.clone())
    }

    /// Shows `moments` to `session`'s turn, which `starts` or is running, and returns the keys the
    /// session had not read. The board's window begins at `since_ms`.
    pub(crate) fn look(
        &self,
        reader: (&str, bool),
        moments: &[Moment],
        (since_ms, now_ms): (u64, u64),
        starts: bool,
    ) -> HashSet<String> {
        let old = |at: Option<u64>| at.is_none_or(|at| at < since_ms);
        self.resumed().remove(reader.0);
        let mut readers = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        readers.retain(|_, read| {
            read.saved.retain(|_, at| *at >= since_ms);
            read.shown.retain(|_, at| *at >= since_ms);
            !old(read.saved_ms) || !old(read.looked_ms)
        });
        let read = readers.entry((reader.0.into(), reader.1)).or_default();
        if starts {
            read.shown.clear();
        }
        read.looked_ms = Some(now_ms);
        moments
            .iter()
            .filter(|m| !read.saved.contains_key(&m.key))
            .filter(|m| read.shown.insert(m.key.clone(), m.at_ms).is_none())
            .map(|m| m.key.clone())
            .collect()
    }

    /// Notes who reads `session`, when its turn says.
    pub(crate) fn note_readers(
        &self,
        session: &str,
        friend: Option<&str>,
        group: Option<&GroupChat>,
    ) {
        if friend.is_some() || group.is_some() {
            let said = (friend.map(str::to_owned), group.cloned());
            let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
            readers.insert(session.into(), said);
        }
    }

    /// Notes that a turn of `session` named nobody, unless an earlier one did. It settles what
    /// [`Self::note_a_reader`] couldn't know.
    pub(crate) fn note_nobody_named(&self, session: &str) {
        let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        let said = readers.entry(session.into()).or_default();
        if *said == (None, Some(GroupChat::default())) {
            *said = SaidReaders::default();
        }
    }

    /// Notes that somebody reads `session`, unless it is known who: an approved turn that goes on
    /// after a restart doesn't say.
    pub(crate) fn note_a_reader(&self, session: &str) {
        let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        let somebody = || (None, Some(GroupChat::default()));
        readers.entry(session.into()).or_insert_with(somebody);
    }

    /// Notes `who` reads the answer to another machine's `session`, or that it didn't say.
    pub(crate) fn note_read_by(&self, session: &str, who: Option<Vec<String>>) {
        let mut read_by = self.read_by.lock().unwrap_or_else(PoisonError::into_inner);
        match who {
            Some(who) => read_by.insert(session.into(), who),
            None => read_by.remove(session),
        };
    }

    pub(crate) fn read_by(&self, session: &str) -> Option<Vec<String>> {
        let read_by = self.read_by.lock().unwrap_or_else(PoisonError::into_inner);
        read_by.get(session).cloned()
    }

    pub(crate) fn readers(&self, session: &str) -> SaidReaders {
        let readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        readers.get(session).cloned().unwrap_or_default()
    }

    /// Whether `session` last looked with words whole, for a turn that goes on from an approval:
    /// what it says of itself is who approved it, not who reads the chat.
    pub(crate) fn whole(&self, session: &str) -> bool {
        let readers = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        let looked = |whole| readers.get(&(session.into(), whole))?.looked_ms;
        match (looked(true), looked(false)) {
            (None, None) => self.resumed().get(session) == Some(&true),
            (whole, gist) => whole > gist,
        }
    }

    /// [`Self::whole`] for a turn that goes on from an approval. Before the session has looked, as
    /// after a restart, `opened_whole` answers: how the turn's saved opening says it began.
    pub(crate) fn goes_on(&self, session: &str, opened_whole: bool) -> bool {
        self.resumed().insert(session.into(), opened_whole);
        self.whole(session)
    }

    fn resumed(&self) -> MutexGuard<'_, HashMap<String, bool>> {
        self.resumed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The history that holds what `reader`'s turn was shown is saved: it has read it.
    pub(crate) fn saved(&self, reader: (&str, bool), now_ms: u64) {
        let mut readers = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        let read = readers.entry((reader.0.into(), reader.1)).or_default();
        read.saved_ms = Some(now_ms);
        read.saved.extend(std::mem::take(&mut read.shown));
    }

    pub(crate) fn own(&self) -> MutexGuard<'_, HashMap<String, OwnTurn>> {
        self.own.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How far each turn the daemon runs itself is, by session.
    pub(crate) fn progress(&self) -> HashMap<String, Progress> {
        let own = self.own();
        own.iter()
            .map(|(session, turn)| (session.clone(), turn.token.progress()))
            .collect()
    }

    fn host(&self, given: Option<&Host>) -> Option<Host> {
        given.cloned().or_else(|| {
            self.sense_host
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        })
    }

    /// Every turn running now, oldest first: the sense host's (`sense_host`, else the attached
    /// one) and the daemon's own. Each names the `session_id` [`Self::steer`] takes.
    pub fn active(&self, sense_host: Option<&Host>) -> Vec<ActiveTurn> {
        let mut turns = self
            .host(sense_host)
            .map(|h| h.active_turns_snapshot())
            .unwrap_or_default();
        turns.extend(self.own().iter().map(|(session, turn)| ActiveTurn {
            transport: turn.transport.clone(),
            conversation_id: session.clone(),
            session_id: session.clone(),
            attempt: turn.attempt,
            started_ms: turn.started_ms,
            still_ms: turn.token.still().as_millis() as u64,
            since_progress_ms: turn.token.since_beat().as_millis() as u64,
            waits: turn.token.waits(),
            recovery_reads: Vec::new(),
            queued_count: 0,
            steerable: !turn.token.is_cancelled(),
        }));
        turns.sort_by(|a, b| {
            (a.started_ms, &a.transport, &a.session_id).cmp(&(
                b.started_ms,
                &b.transport,
                &b.session_id,
            ))
        });
        turns
    }

    /// Queues `guidance` for the turn running in canonical `session`: it sees it before its
    /// next model step, and before its next consequential tool call when `urgent`. Guidance that comes after the turn's last
    /// step is reported as `steer_undelivered`, not run.
    pub fn steer(
        &self,
        sense_host: Option<&Host>,
        session: &str,
        guidance: &str,
        note_id: Option<&str>,
        urgent: bool,
        now_ms: u64,
    ) -> Result<SteerReceipt, SteerError> {
        if guidance.trim().is_empty() {
            return Err(SteerError::Blank);
        }
        // A turn the daemon runs holds the session's lock, so a sense-host turn listed for the
        // same session is still waiting behind it: the daemon's own turn is the running one.
        let steered = self
            .own()
            .get(session)
            .filter(|turn| !turn.token.is_cancelled())
            .map(|turn| {
                let added = turn.token.steer_note(guidance, note_id, urgent);
                (turn.transport.clone(), added)
            });
        if let Some((transport, added)) = steered {
            if added {
                self.sink.emit(
                    TelemetryEvent::new("daemon", "turn_steered", Level::Info, now_ms)
                        .attr("session_id", session)
                        .attr("transport", transport)
                        .attr("count", 1),
                );
            }
            return Ok(SteerReceipt {
                session_id: session.to_string(),
            });
        }
        if let Some(host) = self.host(sense_host) {
            let running = host
                .active_turns_snapshot()
                .into_iter()
                .find(|turn| turn.session_id == session && turn.steerable);
            if let Some(turn) = running {
                return host.steer_active_note(
                    &turn.transport,
                    &turn.conversation_id,
                    guidance,
                    note_id,
                    urgent,
                );
            }
        }
        Err(SteerError::NotSteerable(session.to_string()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::proprioception::receipts;

    #[test]
    fn a_late_message_reports_its_own_turn() {
        let steering = Steering::new(Default::default(), Default::default());
        let older = CancelToken::new();
        let worker = older.child();
        let identity = older.weak_turn();
        steering.note_ran("chat", &older, vec!["read_file".into()]);
        let late_send = || receipts::with("Report.", &steering.ran("chat", &worker).unwrap());
        drop(older);
        let newer = CancelToken::new();
        steering.note_ran("chat", &newer, vec!["shell".into()]);
        assert_eq!(
            late_send(),
            "Report.\n\n[harness: before this, its turn ran read_file]"
        );
        assert_eq!(steering.ran("chat", &newer).unwrap(), ["shell"]);
        assert!(steering.ran("another chat", &newer).is_none());
        drop(worker);
        assert!(!identity.is_alive());
        assert!(!identity.matches(&newer));
        assert!(steering.ran("chat", &CancelToken::new()).is_none());
        steering.note_ran("chat", &newer, Vec::new());
        assert_eq!(steering.ran.lock().unwrap()["chat"].len(), 1);
    }

    #[test]
    fn a_look_on_its_own_token_is_told_its_own_turns_message() {
        let steering = Arc::new(Steering::new(Default::default(), Default::default()));
        let in_look = |turn: &Turn| {
            let (steering, turn) = (Arc::clone(&steering), turn.clone());
            let look = std::thread::spawn(move || {
                let _turn = Turn::enter(Some(turn));
                steering.asked()
            });
            look.join().unwrap()
        };
        let (older, newer) = (Turn::new("chat", 0), Turn::new("chat", 0));
        let (token, next) = (CancelToken::new(), CancelToken::new());
        for (turn, token, said) in [(&older, &token, "Order flour"), (&newer, &next, "Thanks")] {
            let _turn = Turn::enter(Some(turn.clone()));
            steering.note_asked(token, said);
        }
        assert_eq!(in_look(&older).unwrap(), "Order flour");
        assert_eq!(in_look(&newer).unwrap(), "Thanks");
        assert!(in_look(&Turn::new("chat", 0)).is_none());
        assert!(steering.asked().is_none());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod asker_tests {
    use super::*;
    use std::sync::Barrier;

    /// Has this thread's calls made for `asker` from here on.
    fn begin(asker: Asker) {
        CALLED_FOR.set(Some(Arc::new(asker)));
    }

    /// Says whose its call is, before and after it is held.
    struct Held(Barrier);

    impl ToolExecutor for Held {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            Vec::new()
        }

        fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
            let whose = || runs_for(&ctx.session_id).map(|by| by.whose);
            let before = whose();
            if call.name == "held" {
                self.0.wait();
                self.0.wait();
            }
            ToolOutcome::ok(json!([before, whose()]).to_string())
        }
    }

    /// What went wrong: a turn that stalled and came back during somebody else's made that one run
    /// as its own person, and what its last call made was kept as theirs.
    #[test]
    fn a_call_that_ends_late_is_still_made_for_whoever_its_turn_was() {
        let held = Arc::new(Held(Barrier::new(2)));
        let turn = |who: &str| {
            let mut req = TurnRequest::new("a2a:biscuit", "Look at the boat.");
            req.asked_by = Some(AskedBy {
                who: Some(who.into()),
                ..AskedBy::default()
            });
            let asker = Arc::new(Asker::of(&req));
            let whose = asker.whose.clone();
            (made_for(Some(asker), held.clone()), whose)
        };
        let calls = |tools: &dyn ToolExecutor, name: &str, cancellable: bool| {
            let call = ToolCall {
                id: "1".into(),
                name: name.into(),
                input: json!({}),
            };
            let ctx = ToolContext {
                bundle_id: "agent".into(),
                session_id: "a2a:biscuit".into(),
                trust: Trust::Friend,
                approved: false,
                subagent_depth: 0,
                action_key: None,
            };
            let done = match cancellable {
                true => tools.execute_cancellable(&call, &ctx, &CancelToken::new()),
                false => tools.execute(&call, &ctx),
            };
            serde_json::from_str::<Value>(&done.content).unwrap()
        };
        let ((kit, kits), (zoe, zoes)) = (turn("b2"), turn("c3"));
        assert_ne!(kits, zoes);
        std::thread::scope(|scope| {
            let late = scope.spawn(|| calls(kit.as_ref(), "held", true));
            held.0.wait();
            assert_eq!(calls(zoe.as_ref(), "look", false), json!([zoes, zoes]));
            held.0.wait();
            assert_eq!(late.join().unwrap(), json!([kits, kits]));
        });
        assert_eq!(calls(zoe.as_ref(), "look", true), json!([zoes, zoes]));
        assert!(called_for().is_none(), "nothing of a call is left behind");
        assert!(kit.descriptors().is_empty() && kit.why_missing("look").is_none());
    }

    /// What a turn makes belongs to whoever another agent asked for, in a thread too, and two
    /// people that agent says nothing of are never taken for one.
    #[test]
    fn a_task_is_kept_to_whoever_its_turn_ran_for() {
        let made = |session: &str, asked: Option<AskedBy>, key: &str| {
            let mut req = TurnRequest::new(session, "Remind me.");
            req.asked_by = asked;
            req.inbound_key = Some(key.into());
            req.transport = Some(receipts::PEERS.into());
            // The agent's own record, which says nothing of who it asks for.
            req.friend_id = Some("friend-biscuit".into());
            req.sender_name = Some("Biscuit".into());
            begin(Asker::of(&req));
            runs_for(&format!("{session}/sub-1"))
        };
        let kit = AskedBy {
            who: Some("b2".into()),
            ..AskedBy::default()
        };
        let same = |a: &Option<MadeFor>, b: &Option<MadeFor>| MadeFor::same(a.as_ref(), b.as_ref());
        let threaded = made("a2a:biscuit#t", Some(kit.clone()), "a2a:1");
        let of = threaded.clone().unwrap();
        assert_eq!(of.agent.as_deref(), Some("biscuit"));
        assert_eq!(of.reply.unwrap()["conversation_id"], "biscuit");
        assert!(same(&threaded, &made("a2a:biscuit#t", Some(kit), "a2a:2")));
        let unsaid = |key: &str| made("a2a:biscuit", Some(AskedBy::default()), key);
        assert!(!same(&unsaid("a2a:3"), &threaded));
        assert!(!same(&unsaid("a2a:3"), &unsaid("a2a:4")));
        assert!(same(&unsaid("a2a:3"), &unsaid("a2a:3")), "its own wake");
        // The sense host names somebody unsaid by their message, which a side turn and the one
        // it hands back to run under keys of their own.
        let by =
            |of: &str, key: &str| made("a2a:biscuit", Some(AskedBy::default().known_by(of)), key);
        let beside = by("7", "side:a2a:7");
        assert!(same(&beside, &by("7", "back:a2a:7")) && same(&beside, &by("7", "a2a:7")));
        assert!(!same(&beside, &by("8", "side:a2a:8")));
        // What it asks for in its own name goes back to it as no one else's, from a thread too.
        for session in ["a2a:biscuit", "a2a:biscuit#t"] {
            let own = made(session, None, "a2a:5");
            assert_eq!(own.as_ref().unwrap().agent, None);
            assert!(!same(&own, &threaded) && !same(&own, &unsaid("a2a:6")));
            made(session, None, "a2a:5");
            let to = |to: &str| asked_by(session, Trust::Friend, |id| id == to);
            assert!(to("biscuit").is_none(), "{session}");
            let Some(PassesOn::On(on, _)) = to("crumpet") else {
                panic!("{session} asks another agent for it");
            };
            assert_eq!(on.name.as_deref(), Some("Biscuit"));

            // A turn somebody else starts there, from this machine, still says who asked.
            let mut req = TurnRequest::new(session, "Tell Biscuit the van is late.");
            req.transport = Some("mcp".into());
            req.friend_id = Some("friend-kit".into());
            req.sender_name = Some("Kit".into());
            begin(Asker::of(&req));
            let asked = asked_by(session, Trust::Friend, |id| id == "biscuit");
            let Some(PassesOn::On(on, _)) = asked else {
                panic!("{session} passes on Kit's ask");
            };
            assert_eq!(on.name.as_deref(), Some("Kit"));
            assert_eq!(on.trust.as_deref(), Some("friend"));
        }
    }

    #[test]
    fn a_sub_agents_message_is_the_turns_that_started_it() {
        let kit = AskedBy {
            name: Some("Kit".into()),
            trust: Some("own".into()),
            who: Some("a1".into()),
            ..AskedBy::default()
        };
        let mut req = TurnRequest::new("a2a:biscuit", "Find the key.");
        req.asked_by = Some(kit.clone());
        req.reply_to = Some(ReplyTo {
            sense: receipts::PEERS.into(),
            conversation_id: "biscuit".into(),
            message_id: None,
            in_reply_to: None,
        });
        begin(Asker::of(&req));
        for session in [
            "a2a:biscuit",
            "a2a:biscuit/sub-1",
            "a2a:biscuit/sub-1/sub-2",
        ] {
            let asked = |to: &str| asked_by(session, Trust::Friend, |id| id == to);
            let Some(PassesOn::Back(back)) = asked("biscuit") else {
                panic!("{session} answers the agent that asked");
            };
            assert_eq!(back, kit);
            let Some(PassesOn::On(on, place)) = asked("crumpet") else {
                panic!("{session} passes it on");
            };
            assert_eq!(on.trust.as_deref(), Some("friend"));
            assert_eq!((on.name, on.who), (kit.name.clone(), None));
            assert_eq!(place.session, "a2a:biscuit");
            assert_eq!(place.reply.unwrap()["conversation_id"], "biscuit");
        }
    }

    #[test]
    fn a_turn_an_approval_resumes_has_the_reference_it_began_with() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("friends")).unwrap();
        for name in ["kit", "zoe"] {
            let friend = json!({
                "id": format!("friend-{name}"), "name": name, "trustLevel": "friend",
                "externalIds": [{"provider": "imessage", "externalId": format!("{name}@example.com")}],
            });
            let file = dir.path().join(format!("friends/friend-{name}.json"));
            std::fs::write(file, friend.to_string()).unwrap();
        }
        let place = |asker: Asker| {
            begin(asker);
            match asked_by("imessage:club", Trust::Friend, |_| false) {
                Some(PassesOn::On(asked, place)) => (asked.name, place),
                _ => panic!("it passes on an ask"),
            }
        };
        // In a group, and in a thread there.
        let asked = |name: &str, key: &str| {
            let p: InboundParams = serde_json::from_value(json!({
                "idempotency_key": key, "transport": "imessage", "conversation_id": "club",
                "sender_external_id": format!("{name}@example.com"), "sent_at": 1,
                "content_blocks": [], "attachments": [], "transport_meta": {"message_id": key},
            }))
            .unwrap();
            place(Asker::of_message(
                dir.path(),
                "imessage:club",
                ("imessage", &p, key),
            ))
        };
        let mut req = TurnRequest::new("imessage:club", "Where is the key?");
        req.friend_id = Some("friend-kit".into());
        req.sender_name = Some("kit".into());
        req.reply_to = Some(ReplyTo {
            sense: "imessage".into(),
            conversation_id: "club".into(),
            message_id: Some("m-1".into()),
            in_reply_to: Some("m-1".into()),
        });
        let began = place(Asker::of(&req));
        assert_eq!(asked("kit", "m-2"), began);
        assert_eq!(began.1.reply.as_ref().unwrap()["conversation_id"], "club");
        assert_ne!(asked("zoe", "m-3").1, began.1);
        // Two people no friend record names.
        assert_ne!(asked("sam", "m-4").1, asked("lee", "m-5").1);
    }
}
