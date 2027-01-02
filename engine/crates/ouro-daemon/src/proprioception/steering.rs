//! The turns running now, and how to steer one. The daemon lists the turns it runs itself
//! (Control API messages, scheduled tasks, habits); the sense host lists its chats' turns. Both
//! [`crate::Daemon::steer_turn`] and the `steer_session` tool reach either through [`Steering`],
//! so one session can tap another's running turn on the shoulder.

use crate::OwnTurn;
use crate::nerves::surface_usage::LedgerSink;
use ouro_arc::Moment;
use ouro_core::exec::{CancelToken, Progress, WeakTurn};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink, Turn};
use ouro_sense_host::host::Host;
use ouro_sense_host::identity::GroupChat;
use ouro_sense_host::steer::{ActiveTurn, SteerError, SteerReceipt};
use std::collections::{HashMap, HashSet};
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
