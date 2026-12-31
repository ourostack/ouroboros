//! The turns the Control API is running: how one is stopped, and the backstop for one nobody
//! waits on.
//!
//! A turn outlives the client that asked for it, so a client that times out leaves its turn
//! running **detached**. A detached turn runs as long as it needs while it keeps making tool
//! calls or model steps; there is no deadline. One that has made neither for
//! `scheduler.detachedTurnIdleMinutes`, or for the longer limit its tool call named, is stopped:
//! once it ends, its journal says why, and the agent gets one scheduled task saying where the turn
//! had got to.

use super::{ServerState, lock};
use crate::Daemon;
use crate::hands::tools::child_registry::{ChildRegistry, IdleMeter};
use crate::imessage_health::{STOOD_STILL, STOPPED_ON_REQUEST};
use ouro_core::CancelToken;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_sense_sdk::polled;
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How often the running turns are looked at.
pub(super) const SWEEP_EVERY: Duration = Duration::from_secs(5);
const MINUTE_MS: u64 = 60_000;

/// The turns the Control API is running, by canonical session, so
/// `POST /v1/turns/{session}/cancel` reaches one even while it waits for its session.
#[derive(Default)]
pub(super) struct ApiTurns {
    next: AtomicU64,
    running: Mutex<Vec<Arc<Running>>>,
}

impl ApiTurns {
    /// Lists a turn in `session` until the returned listing drops. `client` is the connection
    /// waiting for its reply, and `key` the turn's in the inbound journal.
    pub(super) fn register(
        &self,
        session: &str,
        key: Option<String>,
        transport: Option<&str>,
        client: Option<Arc<TcpStream>>,
        now_ms: u64,
    ) -> ApiTurn<'_> {
        let run = Arc::new(Running {
            id: self.next.fetch_add(1, Ordering::SeqCst),
            session: session.to_string(),
            transport: transport.unwrap_or("cli").to_string(),
            started_ms: now_ms,
            key,
            state: Mutex::new(Progress {
                client,
                idle: IdleMeter::new(now_ms),
                ..Progress::default()
            }),
        });
        lock(&self.running).push(Arc::clone(&run));
        ApiTurn { turns: self, run }
    }

    /// Stops the turns listed in `session`: whether one was running, and how many waited behind
    /// the turn that holds it. `holder` is the transport of the daemon's own turn there, which
    /// is how a listed turn that has made no model step yet is known to be running.
    pub(super) fn cancel(&self, session: &str, holder: Option<&str>, now_ms: u64) -> (bool, usize) {
        let mut runs = self.running();
        runs.retain(|r| r.session == session);
        let held = holds(&runs, holder);
        for (i, run) in runs.iter().enumerate() {
            // Whoever cancelled knows about the running turn; one waiting may be someone else's.
            let dropped = if held == Some(i) { None } else { run.dropped() };
            run.stop(STOPPED_ON_REQUEST.into(), dropped, now_ms);
        }
        (held.is_some(), runs.len() - usize::from(held.is_some()))
    }

    fn running(&self) -> Vec<Arc<Running>> {
        lock(&self.running).clone()
    }

    #[cfg(test)]
    pub(super) fn steps(&self, session: &str) -> Option<u64> {
        let running = self.running();
        let run = running.iter().find(|r| r.session == session)?;
        Some(lock(&run.state).steps)
    }

    #[cfg(test)]
    pub(super) fn listed(&self, session: &str) -> usize {
        let running = self.running();
        running.iter().filter(|r| r.session == session).count()
    }

    /// What the agent will be told about the turns stopped so far.
    #[cfg(test)]
    pub(super) fn notes(&self) -> Vec<String> {
        let running = self.running();
        let note = |r: &Arc<Running>| lock(&r.state).stopped.as_ref()?.note.clone();
        running.iter().filter_map(note).collect()
    }

    #[cfg(test)]
    pub(super) fn token(&self, session: &str) -> Option<CancelToken> {
        let running = self.running();
        let run = running.iter().find(|r| r.session == session)?;
        lock(&run.state).tokens.last().cloned()
    }

    /// The turns whose client is gone, oldest first, as `GET /v1/status` shows them. `active` is
    /// every turn that has its session now. The `state` of one that doesn't is `queued` behind the
    /// turn that does, or `waiting` when there is none, as while its credential can't be read.
    pub(super) fn detached(
        &self,
        active: &[ouro_sense_host::steer::ActiveTurn],
        now_ms: u64,
    ) -> Vec<Value> {
        let runs = self.running();
        runs.iter()
            .filter(|run| run.detached())
            .map(|run| {
                run.observe(now_ms);
                let holder = active.iter().find(|turn| turn.session_id == run.session);
                let mut beside = runs.clone();
                beside.retain(|other| other.session == run.session);
                let held = holds(&beside, holder.map(|turn| turn.transport.as_str()));
                let runs = held.is_some_and(|i| beside[i].id == run.id);
                let state = lock(&run.state);
                let listed_ms = now_ms.saturating_sub(run.started_ms);
                let mut said = json!({
                    "session": run.session,
                    "transport": run.transport,
                    "model_steps": state.steps,
                    "last_tool": state.tool,
                    "stopping_ms": state.stopped.as_ref().map(|s| now_ms.saturating_sub(s.at_ms)),
                });
                if runs {
                    said["state"] = json!("running");
                    said["running_ms"] = json!(listed_ms);
                } else if held.is_some() || holder.is_some() {
                    said["state"] = json!("queued");
                    said["waiting_ms"] = json!(listed_ms);
                    said["waits_for_session"] = json!(run.session);
                } else {
                    said["state"] = json!("waiting");
                    said["waiting_ms"] = json!(listed_ms);
                }
                if state.steps > 0 {
                    let idle_ms = now_ms.saturating_sub(state.idle.progress_ms);
                    said["since_progress_ms"] = json!(idle_ms);
                }
                said
            })
            .collect()
    }
}

/// Which of the turns listed in one session has it: the one that has made a model step, or the
/// first on `holder`, the transport of the turn the daemon runs there. `None` when none of them does.
fn holds(runs: &[Arc<Running>], holder: Option<&str>) -> Option<usize> {
    runs.iter()
        .position(|run| lock(&run.state).steps > 0)
        .or_else(|| {
            runs.iter()
                .position(|run| holder == Some(run.transport.as_str()))
        })
}

/// Stops each detached turn that has stood still for the bundle's limit, and tells the agent.
/// A sub-agent that has stood as still is stopped too, whoever waits for it: its result says why.
pub(super) fn sweep(state: &ServerState) {
    let now_ms = state.daemon.clock().now_ms();
    let limit = state
        .daemon
        .bundle()
        .agent
        .scheduler
        .detached_turn_idle_minutes;
    if let Ok(arc) = state.daemon.arc_store() {
        for (id, saved) in ChildRegistry::for_store(&arc).stop_idle_checked(limit, now_ms) {
            if let Err(error) = saved {
                state.daemon.telemetry_sink().emit(
                    TelemetryEvent::new(
                        "subagents",
                        "subagent_result_save_error",
                        Level::Error,
                        now_ms,
                    )
                    .attr("subagent_id", id.as_str())
                    .attr("error", error),
                );
            }
            state.daemon.telemetry_sink().emit(
                TelemetryEvent::new("subagents", "subagent_stood_still", Level::Warn, now_ms)
                    .attr("subagent_id", id),
            );
        }
    }
    for run in state.turns.running() {
        let (idle_ms, call_limit_ms) = run.observe(now_ms);
        let limit_ms = limit.saturating_mul(MINUTE_MS).max(call_limit_ms);
        // One with no model step yet waits for its session, behind a turn that may be working.
        if idle_ms < limit_ms || !run.at_work() || !run.detached() {
            continue;
        }
        let minutes = idle_ms / MINUTE_MS;
        let tool = lock(&run.state).tool.clone();
        let stuck_on = tool.map_or_else(|| "its model".into(), |tool| format!("`{tool}`"));
        let why = format!(
            "{STOOD_STILL}session `{}` made no tool call or model step for {minutes} minutes, stuck on {stuck_on} with nobody waiting for its reply, so it was stopped",
            run.session
        );
        run.stop(why.clone(), Some(run.note(minutes, now_ms)), now_ms);
        state.events.publish(
            "turn_cancelled",
            json!({"session": run.session, "reason": why}),
            now_ms,
        );
        state.daemon.telemetry_sink().emit(
            TelemetryEvent::new("control_api", "detached_turn_stopped", Level::Warn, now_ms)
                .attr("session_id", run.session.as_str())
                .attr("idle_ms", idle_ms),
        );
    }
}

/// One listed turn.
struct Running {
    id: u64,
    session: String,
    transport: String,
    started_ms: u64,
    /// Its key in the inbound journal; an approval's resumed turn has none.
    key: Option<String>,
    state: Mutex<Progress>,
}

/// What a turn has done, and whether it was stopped.
#[derive(Default)]
struct Progress {
    /// The connection waiting for the reply.
    client: Option<Arc<TcpStream>>,
    /// Whether the client said that nobody is watching it.
    unattended: bool,
    /// The token of every model call the turn and its sub-agents made.
    tokens: Vec<CancelToken>,
    steps: u64,
    tool: Option<String>,
    idle: IdleMeter,
    stopped: Option<Stopped>,
}

struct Stopped {
    at_ms: u64,
    why: String,
    /// What the agent is told once the turn has ended, when it didn't ask for the stop itself.
    note: Option<String>,
}

impl Running {
    /// Looks at the turn's progress and answers how long it has stood still, and how long the
    /// tool calls under way said they may be silent.
    fn observe(&self, now_ms: u64) -> (u64, u64) {
        let mut state = lock(&self.state);
        let (mut beats, mut limit) = (state.steps, Duration::ZERO);
        for at in state.tokens.iter().map(CancelToken::progress) {
            beats += at.beats;
            limit = limit.max(at.limit);
        }
        let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
        (state.idle.observe(beats, now_ms), limit_ms)
    }

    /// Whether it has begun its first model step and nothing has stopped it.
    fn at_work(&self) -> bool {
        let state = lock(&self.state);
        state.steps > 0 && state.stopped.is_none()
    }

    /// Whether the client that asked for the turn has gone, or closed its sending half, which
    /// looks the same from here. A client that said nobody is watching counts as gone.
    fn detached(&self) -> bool {
        let state = lock(&self.state);
        if state.unattended {
            return true;
        }
        state.client.as_ref().is_some_and(|client| {
            // Its request is read, so the read timeout is free to use; a non-blocking socket
            // would break the reply's writes, which share it.
            let _ = client.set_read_timeout(Some(Duration::from_millis(1)));
            match polled::wait(client) {
                Ok(more) => !more,
                Err(e) => !matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ),
            }
        })
    }

    /// Cancels every model call the turn and its sub-agents made and refuses the next, so a turn
    /// still waiting for its session ends at its first step.
    fn stop(&self, why: String, note: Option<String>, at_ms: u64) {
        let mut state = lock(&self.state);
        state.stopped.get_or_insert(Stopped { at_ms, why, note });
        for token in &state.tokens {
            token.cancel();
        }
    }

    /// What the agent is told when a cancel drops the turn before it began. An approval's
    /// resumed turn carries no message.
    fn dropped(&self) -> Option<String> {
        let key = self.key.as_deref()?;
        Some(format!(
            "A message from {} waiting for session `{}` was dropped, unanswered, when the turn ahead \
             of it was cancelled. Whoever sent it may not be the one who cancelled. It is in \
             `inbound_journal` under `{key}`: read it with `arc_query` and do what still matters.",
            self.transport, self.session
        ))
    }

    /// What the agent is told when the backstop stops the turn.
    fn note(&self, minutes: u64, now_ms: u64) -> String {
        let state = lock(&self.state);
        let last = state
            .tool
            .as_ref()
            .map_or_else(String::new, |tool| format!(" and last called `{tool}`"));
        format!(
            "Your turn in session `{session}` (from {transport}) was stopped. The client that asked \
             for it had gone, and it made no tool call or model step for {minutes} minutes. It ran \
             for {ran} minutes, took {steps} model step{s}{last}. The steps it finished are saved in \
             that session's history, so check what they changed before you repeat any. Finish what \
             still matters, or tell whoever asked that it stopped.",
            session = self.session,
            transport = self.transport,
            ran = now_ms.saturating_sub(self.started_ms) / MINUTE_MS,
            steps = state.steps,
            s = if state.steps == 1 { "" } else { "s" },
        )
    }
}

/// A turn listed in [`ApiTurns`], taken off the list when dropped.
pub(super) struct ApiTurn<'t> {
    turns: &'t ApiTurns,
    run: Arc<Running>,
}

impl ApiTurn<'_> {
    #[cfg(windows)]
    pub(super) fn watch_admission(&self, token: &CancelToken) {
        let mut state = lock(&self.run.state);
        if state.stopped.is_some() {
            token.cancel();
        } else {
            state.tokens.push(token.clone());
        }
    }

    /// Counts the turn as detached from now on, though its client stays to hear the end.
    pub(super) fn unattended(&self) {
        lock(&self.run.state).unattended = true;
    }

    pub(super) fn handle(&self) -> TurnHandle {
        TurnHandle(Arc::clone(&self.run))
    }

    /// Takes the turn off the list. One that was stopped keeps the reason in its journal, and
    /// the agent is told unless whoever stopped it knows. A sub-agent may outlive the turn, so the stop
    /// stays in force and the client's connection is let go. Whether the client had already gone.
    pub(super) fn ended(self, daemon: &Daemon, completed: bool) -> bool {
        let gone = self.run.detached();
        let mut state = lock(&self.run.state);
        state.client = None;
        let Some(Stopped { why, note, .. }) = state.stopped.as_ref().filter(|_| !completed) else {
            return gone;
        };
        if let (Some(key), Ok(arc)) = (&self.run.key, daemon.arc_store()) {
            let _ = arc.note_turn_error(key, why);
        }
        if let Some(note) = note {
            let title = format!("The turn in {} was stopped", self.run.session);
            let _ = daemon.wake_agent(title, note.clone());
        }
        gone
    }
}

impl Drop for ApiTurn<'_> {
    fn drop(&mut self) {
        lock(&self.turns.running).retain(|run| run.id != self.run.id);
    }
}

/// How the model a turn runs on reports to its listing.
#[derive(Clone)]
pub(super) struct TurnHandle(Arc<Running>);

impl TurnHandle {
    /// Counts a model step and keeps its `token` to cancel with the turn: `false`, with `token`
    /// cancelled, once the turn has been stopped.
    pub(super) fn step(&self, token: &CancelToken) -> bool {
        let mut state = lock(&self.0.state);
        if state.stopped.is_some() {
            token.cancel();
            return false;
        }
        state.steps += 1;
        state.tokens.push(token.clone());
        true
    }

    pub(super) fn stopped(&self) -> bool {
        lock(&self.0.state).stopped.is_some()
    }

    pub(super) fn asked_for(&self, tool: &str) {
        lock(&self.0.state).tool = Some(tool.to_string());
    }
}
