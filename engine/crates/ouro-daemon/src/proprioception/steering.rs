//! The turns running now, and how to steer one. The daemon lists the turns it runs itself
//! (Control API messages, scheduled tasks, habits); the sense host lists its chats' turns. Both
//! [`crate::Daemon::steer_turn`] and the `steer_session` tool reach either through [`Steering`],
//! so one session can tap another's running turn on the shoulder.

use crate::nerves::surface_usage::LedgerSink;
use crate::proprioception::receipts;
use crate::{OwnTurn, TurnRequest};
use ouro_arc::Moment;
use ouro_core::exec::{Progress, Trust};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_host::host::Host;
use ouro_sense_host::steer::{ActiveTurn, SteerError, SteerReceipt};
use ouro_sense_sdk::AskedBy;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub struct Steering {
    /// The turns running on tokens the daemon made, by canonical session.
    own: Mutex<HashMap<String, OwnTurn>>,
    sense_host: Arc<Mutex<Option<Host>>>,
    sink: Arc<LedgerSink>,
    /// What each session has read of the others, whole and as the gist. Kept in memory: after a
    /// restart a session starts over with the board's first look.
    read: Mutex<HashMap<(String, bool), Read>>,
    /// The tools each session's latest turn ran up to its last finished step.
    ran: Mutex<HashMap<String, Vec<String>>>,
    /// Who began each session's latest turn, when it knows.
    askers: Mutex<HashMap<String, Asker>>,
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
}

impl Asker {
    pub(crate) fn of(req: &TurnRequest) -> Self {
        let to = req.reply_to.as_ref();
        let known = req.sender_name.is_some() || req.friend_id.is_some();
        Self {
            passed_on: req.asked_by.clone(),
            agent: to
                .filter(|to| to.sense == receipts::PEERS)
                .map(|to| to.conversation_id.clone()),
            person: known.then(|| AskedBy {
                name: req.sender_name.clone(),
                trust: None,
                chat: req.transport.clone(),
                message: to
                    .and_then(|to| to.message_id.clone())
                    .or_else(|| req.inbound_key.clone()),
            }),
        }
    }
}

impl Steering {
    pub(crate) fn new(sense_host: Arc<Mutex<Option<Host>>>, sink: Arc<LedgerSink>) -> Self {
        Self {
            own: Mutex::new(HashMap::new()),
            sense_host,
            sink,
            read: Mutex::new(HashMap::new()),
            ran: Mutex::new(HashMap::new()),
            askers: Mutex::new(HashMap::new()),
        }
    }

    /// Notes who began `session`'s turn, or that this turn doesn't know.
    pub(crate) fn note_asker(&self, session: &str, asker: Option<Asker>) {
        let mut askers = self.askers.lock().unwrap_or_else(PoisonError::into_inner);
        match asker {
            Some(asker) => askers.insert(session.into(), asker),
            None => askers.remove(session),
        };
    }

    /// Whose ask a message `session`'s turn, trusted at `trust`, sends the agent `to` passes on.
    /// `None` when it is this agent's own work, or its answer to `to`.
    pub(crate) fn asked_by(&self, session: &str, trust: Trust, to: &str) -> Option<AskedBy> {
        let askers = self.askers.lock().unwrap_or_else(PoisonError::into_inner);
        let asked = match askers.get(session) {
            // Back to the agent that said it, as it said it: how far this one trusts that agent
            // says nothing about who asked.
            Some(Asker {
                passed_on: Some(first),
                agent: Some(agent),
                ..
            }) if agent == to => return Some(first.clone()),
            Some(Asker {
                passed_on: Some(first),
                ..
            }) => first.clone(),
            Some(asker) if asker.agent.as_deref() == Some(to) => return None,
            Some(Asker {
                person: Some(person),
                ..
            }) if trust != Trust::Own => person.clone(),
            _ if trust.is_guest() => AskedBy::default(),
            _ => return None,
        };
        Some(AskedBy {
            trust: Some(trust.as_str().into()),
            ..asked
        })
    }

    /// Notes that `session`'s turn has run these tools so far.
    pub(crate) fn note_ran(&self, session: &str, tools: Vec<String>) {
        let mut ran = self.ran.lock().unwrap_or_else(PoisonError::into_inner);
        ran.insert(session.into(), tools);
    }

    /// What `session`'s latest turn has run, or `None` when this daemon saw no turn there.
    pub(crate) fn ran(&self, session: &str) -> Option<Vec<String>> {
        let ran = self.ran.lock().unwrap_or_else(PoisonError::into_inner);
        ran.get(session).cloned()
    }

    /// Shows `moments` to `session`'s turn, which `starts` or is running, and returns the keys the
    /// session had not read, and whether this is its first look since `since_ms`, where the
    /// board's window begins.
    pub(crate) fn look(
        &self,
        reader: (&str, bool),
        moments: &[Moment],
        (since_ms, now_ms): (u64, u64),
        starts: bool,
    ) -> (HashSet<String>, bool) {
        let old = |at: Option<u64>| at.is_none_or(|at| at < since_ms);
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
        let first = old(read.saved_ms) && (starts || old(read.looked_ms));
        read.looked_ms = Some(now_ms);
        let unseen = moments
            .iter()
            .filter(|m| !read.saved.contains_key(&m.key))
            .filter(|m| read.shown.insert(m.key.clone(), m.at_ms).is_none())
            .map(|m| m.key.clone())
            .collect();
        (unseen, first)
    }

    /// Whether `session` last looked with words whole, for a turn that goes on from an approval:
    /// what it says of itself is who approved it, not who reads the chat.
    pub(crate) fn whole(&self, session: &str) -> bool {
        let readers = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        let looked = |whole| readers.get(&(session.into(), whole))?.looked_ms;
        looked(true) > looked(false)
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
