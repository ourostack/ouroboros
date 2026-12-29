//! A job that waits for a yes: its question goes to the chat that made it, and the job goes on in
//! its own session with the answer, or with none once its time is up.

use super::scheduler::scheduler_lane;
use crate::{Daemon, DaemonError, LaneExecutorRegistry, TurnRequest};
use ouro_arc::{ArcStore, ScheduledTask};
use ouro_core::policy::{ApprovalAnswer, ApprovalCheckpoint, ApprovalError};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::turn::TurnError;
use ouro_sense_host::host::{Host, ask_send_key};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

/// How long a question that couldn't be sent, or a job that couldn't go on, is left before it is
/// tried again. A guess (2026-12-29): often enough for a 15 minute question, too seldom to flood
/// the log while a sense is down.
const TRY_AGAIN_MS: u64 = 60_000;

const JOB: &str = "scheduled:";

/// Counts one for each job still to be told that its time ran out, by checkpoint id. It is written
/// before the approval is retired, so that a daemon that stops in between still tells the job.
const UNTOLD: &str = "asks_untold:";

/// A job with something to do about its question.
pub(super) enum Due {
    /// Its question to send, or an answer to go on with.
    Waiting(Box<ApprovalCheckpoint>),
    /// Nobody answered in time and the approval is gone; the job is still to be told.
    Untold(String),
}

impl Due {
    pub(super) fn id(&self) -> &str {
        match self {
            Due::Waiting(cp) => &cp.id,
            Due::Untold(id) => id,
        }
    }
}

/// The checkpoints being worked on, and when each that failed may be tried again.
#[derive(Default)]
pub(super) struct Asks {
    busy: Mutex<HashSet<String>>,
    later: Mutex<HashMap<String, u64>>,
}

fn lock<T>(of: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where a job's question goes: the sense and chat that made it, or that made the job that did.
/// Never the chat it only writes to, whose person may not be the one who asked for it.
pub(super) fn chat_of(arc: &ArcStore, task: &ScheduledTask) -> Option<(String, String)> {
    let mut made_by = task.created_by_session.clone()?;
    let mut seen = HashSet::new();
    while let Some(id) = made_by.strip_prefix(JOB) {
        if !seen.insert(id.to_string()) {
            return None;
        }
        made_by = arc.get_scheduled_task(id).ok()??.body.created_by_session?;
    }
    let (sense, chat) = made_by.split_once(':')?;
    (!matches!(sense, "cli" | "mcp" | "habit") && !chat.is_empty())
        .then(|| (sense.to_string(), chat.to_string()))
}

/// The title of the job `cp` belongs to, and the chat its question goes to.
fn question_chat(arc: &ArcStore, cp: &ApprovalCheckpoint) -> Option<(String, String, String)> {
    let id = cp.session_id.strip_prefix(JOB)?;
    let task = arc.get_scheduled_task(id).ok()??.body;
    let (sense, chat) = chat_of(arc, &task)?;
    Some((task.title, sense, chat))
}

impl Asks {
    /// The jobs with something to do now.
    pub(super) fn due(&self, daemon: &Daemon, arc: &ArcStore) -> Vec<Due> {
        let Some(host) = daemon.sense_host() else {
            return Vec::new();
        };
        let now = daemon.clock().now_ms();
        let waiting = match arc.list_approvals(None) {
            Ok(waiting) => waiting,
            Err(e) => {
                emit(daemon, "asks_unread", "", &e.to_string());
                return Vec::new();
            }
        };
        let untold: Vec<_> = (arc
            .counters_with_prefix(UNTOLD)
            .unwrap_or_default()
            .into_iter())
        .filter_map(|(name, _)| Some(name.strip_prefix(UNTOLD)?.to_string()))
        .filter(|id| !waiting.iter().any(|cp| cp.id == *id))
        .collect();
        lock(&self.later)
            .retain(|id, _| untold.contains(id) || waiting.iter().any(|cp| cp.id == *id));
        let waiting = waiting
            .into_iter()
            .filter(|cp| cp.session_id.starts_with(JOB) && cp.stage.is_pending())
            .filter(|cp| {
                let expired = cp.expires_at_ms <= now;
                let sent = || {
                    let sent = arc.get_side_effect(&ask_send_key(&cp.id));
                    sent.ok().flatten().is_some_and(|r| r.receipt.is_some())
                };
                match host.asked(&cp.id) {
                    // One that ran out before anyone could be asked, or whose job no chat made,
                    // stays with `approvals`.
                    Ok(None) => !expired && question_chat(arc, cp).is_some(),
                    Ok(Some(_)) => {
                        expired || !sent() || host.ask_answer(&cp.id).is_ok_and(|a| a.is_some())
                    }
                    Err(_) => false,
                }
            })
            .map(|cp| Due::Waiting(Box::new(cp)));
        (waiting.chain(untold.into_iter().map(Due::Untold)))
            .filter(|due| lock(&self.later).get(due.id()).is_none_or(|at| *at <= now))
            .filter(|due| lock(&self.busy).insert(due.id().to_string()))
            .collect()
    }

    /// Asks the question, or goes on with the job. `due` came from [`Self::due`].
    pub(super) fn work(
        &self,
        daemon: &Daemon,
        arc: &ArcStore,
        lanes: &LaneExecutorRegistry,
        due: &Due,
    ) {
        let done = ouro_core::panics::catch(|| step(daemon, arc, lanes, due))
            .unwrap_or_else(|said| Err(format!("panicked: {said}")));
        if let Err(why) = done {
            let at = daemon.clock().now_ms().saturating_add(TRY_AGAIN_MS);
            lock(&self.later).insert(due.id().to_string(), at);
            emit(daemon, "ask_failed", due.id(), &why);
        }
        self.leave(due.id());
    }

    /// Lets go of a checkpoint [`Self::due`] gave.
    pub(super) fn leave(&self, checkpoint_id: &str) {
        lock(&self.busy).remove(checkpoint_id);
    }
}

fn step(
    daemon: &Daemon,
    arc: &ArcStore,
    lanes: &LaneExecutorRegistry,
    due: &Due,
) -> Result<(), String> {
    let host = daemon.sense_host().ok_or("no senses are running")?;
    let cp = match due {
        Due::Waiting(cp) => cp,
        Due::Untold(id) => return tell(daemon, arc, lanes, &host, id),
    };
    let answer = host.ask_answer(&cp.id)?;
    let expired = cp.expires_at_ms <= daemon.clock().now_ms();
    if answer.is_none() && !expired {
        let (title, sense, chat) = question_chat(arc, cp).ok_or("its job is gone")?;
        let ask = host.put_question(cp, &title, &sense, &chat)?;
        return daemon
            .outbound_recorder("a job of yours that waits for a yes")
            .send(&host, &sense, &chat, &ask.text, &ask_send_key(&cp.id), None)
            .map(|_| ());
    }
    if daemon.is_session_taken(&cp.session_id) {
        return Err("its session is busy".into());
    }
    let lane = scheduler_lane(daemon);
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: answer.as_ref().is_some_and(|a| a.approved),
        actor_trust: answer.map_or(cp.min_approver_trust, |a| a.trust),
    };
    let untold = || {
        let name = format!("{UNTOLD}{}", cp.id);
        arc.incr_counter(&name, 1).map_err(|e| e.to_string())
    };
    if expired {
        untold()?;
    }
    let report = match daemon.decide_approval_arc(&answer, None, lane, lanes.executor(lane)) {
        Ok(report) => report,
        // Core retires it without a turn, so the job hasn't heard.
        Err(DaemonError::Turn(TurnError::Approval(ApprovalError::Expired))) => {
            untold()?;
            return tell(daemon, arc, lanes, &host, &cp.id);
        }
        Err(e) => return Err(daemon.redactor().redact(&e.to_string())),
    };
    daemon.telemetry_sink().emit(
        TelemetryEvent::new(
            "scheduler",
            "job_went_on",
            Level::Info,
            daemon.clock().now_ms(),
        )
        .attr("checkpoint_id", cp.id.as_str())
        .attr("session_id", cp.session_id.as_str())
        .attr("approved", answer.approved)
        .attr("status", report.status),
    );
    Ok(())
}

/// Tells the job behind `checkpoint_id` that its call didn't run, in a turn of its own session.
fn tell(
    daemon: &Daemon,
    arc: &ArcStore,
    lanes: &LaneExecutorRegistry,
    host: &Host,
    checkpoint_id: &str,
) -> Result<(), String> {
    let name = format!("{UNTOLD}{checkpoint_id}");
    if let Some(ask) = host.asked(checkpoint_id)? {
        let why = match host.ask_answer(checkpoint_id)? {
            Some(_) => "The answer came too late",
            None => "Nobody answered in time",
        };
        let mut req = TurnRequest::new(
            &ask.session,
            &format!(
                "[{why}, so this didn't run:\n{}\n]\nFinish the job without it. Don't ask for it \
                 again now. Tell the chat you work for what is left undone.",
                ask.text
            ),
        );
        req.lane = scheduler_lane(daemon);
        req.trust = ask.asker_trust;
        req.transport = Some("scheduler".into());
        // One turn, however often this is tried.
        req.inbound_key = Some(name.clone());
        let ran = daemon.try_run_scheduled_turn_arc(&req, lanes.executor(req.lane));
        ran.map_err(|e| daemon.redactor().redact(&e.to_string()))?
            .ok_or("its session is busy")?;
    }
    // The name itself is the prefix, so this takes that one only.
    let told = arc.prune_counters(&name, &format!("{name}~"));
    told.map(|_| ()).map_err(|e| e.to_string())
}

fn emit(daemon: &Daemon, event: &str, checkpoint_id: &str, error: &str) {
    daemon.telemetry_sink().emit(
        TelemetryEvent::new("scheduler", event, Level::Warn, daemon.clock().now_ms())
            .attr("checkpoint_id", checkpoint_id)
            .attr("error", error),
    );
}
