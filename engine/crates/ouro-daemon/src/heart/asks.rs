//! A job that waits for a yes: its question goes to the chat that made it, and the job goes on in
//! its own session with the answer, or with none once its time is up.

use super::scheduler::scheduler_lane;
use crate::{Daemon, LaneExecutorRegistry};
use ouro_arc::{ArcStore, ScheduledTask};
use ouro_core::policy::{ApprovalAnswer, ApprovalCheckpoint};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_sense_host::host::ask_send_key;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

/// How long a question that couldn't be sent, or a job that couldn't go on, is left before it is
/// tried again. A guess (2026-12-29): often enough for a 15 minute question, too seldom to flood
/// the log while a sense is down.
const TRY_AGAIN_MS: u64 = 60_000;

const JOB: &str = "scheduled:";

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
    /// The waiting jobs with something to do now: a question to send, or an answer to go on with.
    pub(super) fn due(&self, daemon: &Daemon, arc: &ArcStore) -> Vec<ApprovalCheckpoint> {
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
        lock(&self.later).retain(|id, _| waiting.iter().any(|cp| cp.id == *id));
        waiting
            .into_iter()
            .filter(|cp| cp.session_id.starts_with(JOB) && cp.stage.is_pending())
            .filter(|cp| lock(&self.later).get(&cp.id).is_none_or(|at| *at <= now))
            .filter(|cp| {
                let expired = cp.expires_at_ms <= now;
                let sent = || {
                    let sent = arc.get_side_effect(&ask_send_key(&cp.id));
                    sent.ok().flatten().is_some_and(|r| r.receipt.is_some())
                };
                match host.asked(&cp.id) {
                    // One that ran out before anyone could be asked stays with `approvals`.
                    // Neither does a job no chat made.
                    Ok(None) => !expired && question_chat(arc, cp).is_some(),
                    Ok(Some(_)) => {
                        expired || !sent() || host.ask_answer(&cp.id).is_ok_and(|a| a.is_some())
                    }
                    Err(_) => false,
                }
            })
            .filter(|cp| lock(&self.busy).insert(cp.id.clone()))
            .collect()
    }

    /// Asks `cp`'s question, or goes on with its job. `cp` came from [`Self::due`].
    pub(super) fn work(
        &self,
        daemon: &Daemon,
        arc: &ArcStore,
        lanes: &LaneExecutorRegistry,
        cp: &ApprovalCheckpoint,
    ) {
        let done = ouro_core::panics::catch(|| step(daemon, arc, lanes, cp))
            .unwrap_or_else(|said| Err(format!("panicked: {said}")));
        if let Err(why) = done {
            let at = daemon.clock().now_ms().saturating_add(TRY_AGAIN_MS);
            lock(&self.later).insert(cp.id.clone(), at);
            emit(daemon, "ask_failed", &cp.id, &why);
        }
        self.leave(&cp.id);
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
    cp: &ApprovalCheckpoint,
) -> Result<(), String> {
    let host = daemon.sense_host().ok_or("no senses are running")?;
    let answer = host.ask_answer(&cp.id)?;
    if answer.is_none() && cp.expires_at_ms > daemon.clock().now_ms() {
        let (title, sense, chat) = question_chat(arc, cp).ok_or("its job is gone")?;
        let ask = host.ask(cp, &title, &sense, &chat)?;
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
    let report = daemon
        .decide_approval_arc(&answer, None, lane, lanes.executor(lane))
        .map_err(|e| daemon.redactor().redact(&e.to_string()))?;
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

fn emit(daemon: &Daemon, event: &str, checkpoint_id: &str, error: &str) {
    daemon.telemetry_sink().emit(
        TelemetryEvent::new("scheduler", event, Level::Warn, daemon.clock().now_ms())
            .attr("checkpoint_id", checkpoint_id)
            .attr("error", error),
    );
}
