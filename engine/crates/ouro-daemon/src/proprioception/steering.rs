//! The turns running now, and how to steer one. The daemon lists the turns it runs itself
//! (Control API messages, scheduled tasks, habits); the sense host lists its chats' turns. Both
//! [`crate::Daemon::steer_turn`] and the `steer_session` tool reach either through [`Steering`],
//! so one session can tap another's running turn on the shoulder.

use crate::OwnTurn;
use crate::nerves::surface_usage::LedgerSink;
use ouro_arc::Moment;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_host::host::Host;
use ouro_sense_host::steer::{ActiveTurn, SteerError, SteerReceipt};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub struct Steering {
    /// The turns running on tokens the daemon made, by canonical session.
    own: Mutex<HashMap<String, OwnTurn>>,
    sense_host: Arc<Mutex<Option<Host>>>,
    sink: Arc<LedgerSink>,
    /// What each session has read of the others: journal keys, and when each happened. Kept in
    /// memory: after a restart a session reads the board's window once more.
    seen: Mutex<HashMap<String, HashMap<String, u64>>>,
}

impl Steering {
    pub(crate) fn new(sense_host: Arc<Mutex<Option<Host>>>, sink: Arc<LedgerSink>) -> Self {
        Self {
            own: Mutex::new(HashMap::new()),
            sense_host,
            sink,
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// Marks `moments` read by `session` and returns the keys it had not read. Forgets what
    /// happened before `since_ms`, which no board reads any more.
    pub(crate) fn look(&self, session: &str, moments: &[Moment], since_ms: u64) -> HashSet<String> {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.retain(|_, read| {
            read.retain(|_, at| *at >= since_ms);
            !read.is_empty()
        });
        let read = seen.entry(session.to_string()).or_default();
        moments
            .iter()
            .filter(|m| read.insert(m.key.clone(), m.at_ms).is_none())
            .map(|m| m.key.clone())
            .collect()
    }

    pub(crate) fn own(&self) -> MutexGuard<'_, HashMap<String, OwnTurn>> {
        self.own.lock().unwrap_or_else(PoisonError::into_inner)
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
    /// next model step or consequential tool call. Guidance that comes after the turn's last
    /// step is reported as `steer_undelivered`, not run.
    pub fn steer(
        &self,
        sense_host: Option<&Host>,
        session: &str,
        guidance: &str,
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
                turn.token.steer(guidance);
                turn.transport.clone()
            });
        if let Some(transport) = steered {
            self.sink.emit(
                TelemetryEvent::new("daemon", "turn_steered", Level::Info, now_ms)
                    .attr("session_id", session)
                    .attr("transport", transport)
                    .attr("count", 1),
            );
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
                return host.steer_active_turn(&turn.transport, &turn.conversation_id, guidance);
            }
        }
        Err(SteerError::NotSteerable(session.to_string()))
    }
}
