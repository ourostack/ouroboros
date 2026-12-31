//! A job that waits for a yes: its question goes to the chat that made it, and the job goes on in
//! its own session with the answer, or with none once its time is up.

use super::scheduler::scheduler_lane;
use crate::{Daemon, DaemonError, LaneExecutorRegistry, TurnRequest, resume};
use ouro_arc::{ArcStore, ScheduledTask, SideEffectStatus};
use ouro_core::policy::{
    ApprovalAnswer, ApprovalCheckpoint, ApprovalDisposition, ApprovalError, ApprovalStage,
    ApprovalStore,
};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::turn::{TurnError, is_execution_owner_live_default};
use ouro_core::{Message, SteerNotes};
use ouro_sense_host::host::{Host, ask_send_key};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

/// How long a question that couldn't be sent, or a job whose session was busy, is left before it
/// is tried again. A guess (2026-12-29): often enough for a 15 minute question, too seldom to
/// flood the log while a sense is down.
const TRY_AGAIN_MS: u64 = 60_000;

/// The longest a job that failed to go on is left; each failure doubles the wait up to it. A guess
/// (2026-12-29): with [`TRIES`] it outlasts about three hours without a model.
const LONGEST_WAIT_MS: u64 = 3_600_000;

/// How often a job may fail to go on before its chat is told that it stopped. A guess
/// (2026-12-29); it also keeps a turn that takes the daemon down from doing so for ever.
const TRIES: u64 = 9;

/// How long after its time ran out a question nobody was ever asked still brings its job back. A
/// guess (2026-12-29): a night with the Mac off, but nothing left from before jobs could ask.
const STILL_WANTED_MS: u64 = 24 * 3_600_000;

const JOB: &str = "scheduled:";

/// Counts the tries at going on with a job whose approval is decided, by checkpoint id. It is
/// there from before the decision is used until a turn of the job's has ended with it, so neither a
/// failed model nor a daemon that stops leaves the job halfway.
const OWED: &str = "asks_owed:";

/// Keeps which message of which session made a decided call, by checkpoint id: it outlives the
/// approval, and finds the job's turn again.
const STEP: &str = "asks_step:";

/// Marks a job whose model refused to go on when saving that failed, by checkpoint id, so a daemon
/// that starts again doesn't ask the model either.
const UNSAVED: &str = "asks_refused:";

/// Marks a job that stopped whose chat is still to be told, by checkpoint id; the payload of the
/// same name says what. Unlike [`OWED`], it keeps nothing of the job's history.
const UNTOLD: &str = "asks_untold:";

/// Marks a job cancelled from outside its own session, by task id. Without it the question is still
/// asked, and nothing runs without a yes.
const DROPPED: &str = "asks_dropped:";

/// Why a job stopped, as its chat is told.
const ALL_FAILED: &str = "every try to go on failed";
const REFUSED: &str = "the model refused to go on with it";

/// A job with something to do about its question.
pub(super) enum Due {
    /// Its question to send, or a decision to go on with.
    Waiting(Box<ApprovalCheckpoint>),
    /// The approval is used up, but the job hasn't ended a turn since.
    Owed(String),
    /// The job stopped, and its chat is still to be told.
    Untold(String),
}

impl Due {
    pub(super) fn id(&self) -> &str {
        match self {
            Due::Waiting(cp) => &cp.id,
            Due::Owed(id) | Due::Untold(id) => id,
        }
    }
}

/// Why a step has to be taken again.
enum Again {
    Soon(String),
    /// Going on with the job failed, so each failure waits longer.
    Slower(String),
    /// The model refused the job's turn, and that couldn't be saved.
    Refused(String),
}

impl From<String> for Again {
    fn from(why: String) -> Self {
        Again::Soon(why)
    }
}

impl From<&str> for Again {
    fn from(why: &str) -> Self {
        Again::Soon(why.into())
    }
}

/// The checkpoints being worked on, and when each that failed may be tried again.
#[derive(Default)]
pub(super) struct Asks {
    busy: Mutex<HashSet<String>>,
    /// When, and how often going on has failed.
    later: Mutex<HashMap<String, (u64, u32)>>,
    /// Those whose model refused to go on, until that is saved and told: it isn't asked again.
    refused: Mutex<HashSet<String>>,
}

fn lock<T>(of: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where a job's question goes: the sense and chat that made it, or that made the job that did.
/// Never the chat it only writes to, whose person may not be the one who asked for it. A thread
/// with a session of its own gives `None`: only a turn there can write in it.
pub(super) fn chat_of(arc: &ArcStore, task: &ScheduledTask) -> Option<(String, String)> {
    let mut made_by = task.created_by_session.clone()?;
    let mut seen = HashSet::new();
    while let Some(id) = made_by.strip_prefix(JOB) {
        if !seen.insert(id.to_string()) {
            return None;
        }
        made_by = arc.get_scheduled_task(id).ok()??.body.created_by_session?;
    }
    // A side turn speaks in the chat it runs beside.
    let made_by = (made_by.strip_suffix(ouro_core::waiting::BESIDE)).unwrap_or(&made_by);
    let (sense, chat) = made_by.split_once(':')?;
    let thread = chat.contains('#') && !ouro_arc::UNIFIED_THREAD_TRANSPORTS.contains(&sense);
    (!matches!(sense, "cli" | "mcp" | "habit") && !chat.is_empty() && !thread)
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
        let (owed, untold) = match (ids(arc, OWED), ids(arc, UNTOLD)) {
            (Ok(owed), Ok(untold)) => (owed, untold),
            (Err(e), _) | (_, Err(e)) => {
                emit(daemon, "asks_unread", "", &e.to_string());
                return Vec::new();
            }
        };
        lock(&self.later).retain(|id, _| {
            owed.contains(id) || untold.contains(id) || waiting.iter().any(|c| c.id == *id)
        });
        let used_up = (owed.iter())
            .filter(|id| !waiting.iter().any(|cp| cp.id == **id))
            .map(|id| Due::Owed(id.clone()))
            .collect::<Vec<_>>();
        let untold = (untold.into_iter())
            .filter(|id| !owed.contains(id))
            .map(Due::Untold)
            .collect::<Vec<_>>();
        let waiting = waiting
            .into_iter()
            .filter(|cp| cp.session_id.starts_with(JOB))
            .filter(|cp| {
                if !cp.stage.is_pending() {
                    return owed.contains(&cp.id)
                        && !is_execution_owner_live_default(&cp.stage, now);
                }
                let expired = cp.expires_at_ms <= now;
                match host.asked(&cp.id) {
                    // A job no chat made stays with `approvals`.
                    Ok(None) => {
                        now < cp.expires_at_ms.saturating_add(STILL_WANTED_MS)
                            && question_chat(arc, cp).is_some()
                    }
                    Ok(Some(_)) => {
                        expired
                            || cancelled(arc, &cp.session_id)
                            || !sent(arc, &cp.id)
                            || host.ask_answer(&cp.id).is_ok_and(|a| a.is_some())
                    }
                    Err(_) => false,
                }
            })
            .map(|cp| Due::Waiting(Box::new(cp)));
        (waiting.chain(used_up).chain(untold))
            .filter(|due| {
                lock(&self.later)
                    .get(due.id())
                    .is_none_or(|(at, _)| *at <= now)
            })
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
        let refused = lock(&self.refused).contains(due.id());
        let done = ouro_core::panics::catch(|| step(daemon, arc, lanes, due, refused))
            .unwrap_or_else(|said| Err(Again::Slower(format!("panicked: {said}"))));
        match done {
            Ok(()) => {
                lock(&self.later).remove(due.id());
                lock(&self.refused).remove(due.id());
            }
            Err(again) => {
                let mut later = lock(&self.later);
                let failed = later.get(due.id()).map_or(0, |(_, failed)| *failed);
                let (why, wait, failed) = match again {
                    Again::Soon(why) => (why, TRY_AGAIN_MS, failed),
                    Again::Refused(why) => {
                        lock(&self.refused).insert(due.id().to_string());
                        (why, TRY_AGAIN_MS, failed)
                    }
                    Again::Slower(why) => {
                        let wait = TRY_AGAIN_MS.saturating_mul(1 << failed.min(16));
                        (why, wait.min(LONGEST_WAIT_MS), failed + 1)
                    }
                };
                let at = daemon.clock().now_ms().saturating_add(wait);
                later.insert(due.id().to_string(), (at, failed));
                drop(later);
                emit(daemon, "ask_failed", due.id(), &why);
            }
        }
        self.leave(due.id());
    }

    /// Lets go of a checkpoint [`Self::due`] gave.
    pub(super) fn leave(&self, checkpoint_id: &str) {
        lock(&self.busy).remove(checkpoint_id);
    }
}

/// Whether the question for `checkpoint_id` reached its chat.
fn sent(arc: &ArcStore, checkpoint_id: &str) -> bool {
    let sent = arc.get_side_effect(&ask_send_key(checkpoint_id));
    sent.ok().flatten().is_some_and(|r| r.receipt.is_some())
}

/// Whether the question may have reached its chat, confirmed or not.
fn attempted(arc: &ArcStore, checkpoint_id: &str) -> bool {
    let sent = arc.get_side_effect(&ask_send_key(checkpoint_id));
    (sent.ok().flatten()).is_some_and(|r| r.status != SideEffectStatus::Cleared)
}

/// Removes the counter `name`, and no longer one that starts the same: a space sorts before
/// everything a counter's name may hold.
fn forget(arc: &ArcStore, name: &str) -> ouro_arc::Result<()> {
    arc.prune_counters(name, &format!("{name} ")).map(|_| ())
}

/// Notes that `session` cancelled the job `id`. A repeating job may end its own runs and still have
/// this one to finish, so only a cancel from elsewhere drops its question.
pub(super) fn note_cancel(arc: &ArcStore, id: &str, session: &str) -> ouro_arc::Result<()> {
    let name = format!("{DROPPED}{id}");
    match session.strip_prefix(JOB) == Some(id) {
        true => forget(arc, &name),
        false => arc.incr_counter(&name, 1).map(|_| ()),
    }
}

/// Whether the job that runs in `session` was cancelled from elsewhere.
fn cancelled(arc: &ArcStore, session: &str) -> bool {
    let Some(id) = session.strip_prefix(JOB) else {
        return false;
    };
    let task = arc.get_scheduled_task(id).ok().flatten();
    task.is_some_and(|t| t.body.status == "cancelled")
        && marked(arc, &format!("{DROPPED}{id}")).unwrap_or_default()
}

/// The checkpoints with a counter whose name is `prefix` and their id.
fn ids(arc: &ArcStore, prefix: &str) -> ouro_arc::Result<Vec<String>> {
    let all = arc.counters_with_prefix(prefix)?;
    let id = |(name, _): (String, u64)| Some(name.strip_prefix(prefix)?.to_string());
    Ok(all.into_iter().filter_map(id).collect())
}

/// Whether the counter `name` is there.
fn marked(arc: &ArcStore, name: &str) -> Result<bool, String> {
    let all = arc.counters_with_prefix(name).map_err(|e| e.to_string())?;
    Ok(all.iter().any(|(found, _)| found == name))
}

/// Whether the call behind an approval that is used up never ran.
fn never_ran(arc: &ArcStore, checkpoint_id: &str) -> Result<bool, Again> {
    let how = arc.approval_disposition(checkpoint_id);
    Ok(matches!(
        how.map_err(|e| e.to_string())?,
        Some(ApprovalDisposition::Expired | ApprovalDisposition::Cancelled)
    ))
}

fn step(
    daemon: &Daemon,
    arc: &ArcStore,
    lanes: &LaneExecutorRegistry,
    due: &Due,
    refused: bool,
) -> Result<(), Again> {
    let host = daemon.sense_host().ok_or("no senses are running")?;
    if let Due::Untold(id) = due {
        return tell_stopped(daemon, arc, &host, id);
    }
    if refused || marked(arc, &format!("{UNSAVED}{}", due.id()))? {
        return stop_refused(daemon, arc, &host, due.id());
    }
    let cp = match due {
        Due::Waiting(cp) => cp,
        Due::Owed(id) | Due::Untold(id) => return go_on(daemon, arc, lanes, &host, id),
    };
    let answer = host.ask_answer(&cp.id)?;
    let pending = cp.stage.is_pending();
    if cancelled(arc, &cp.session_id) {
        let how = match pending {
            true => ApprovalDisposition::Cancelled,
            false => ApprovalDisposition::InterruptedUnknown,
        };
        let now = arc.get_approval_with_generation(&cp.id);
        if let Some(now) = now.map_err(|e| e.to_string())? {
            if now.checkpoint.stage != cp.stage {
                return Err("its approval was just used".into());
            }
            arc.retire_approval_if_generation_with_disposition(&cp.id, now.generation, how)
                .map_err(|e| e.to_string())?;
        }
        return settled(arc, &cp.id);
    }
    if pending && answer.is_none() {
        let (title, sense, chat) = question_chat(arc, cp).ok_or("its job is gone")?;
        let ask = host.put_question(cp, &title, &sense, &chat)?;
        if cp.expires_at_ms > daemon.clock().now_ms() {
            daemon
                .outbound_recorder("a job of yours that waits for a yes")
                .send(&host, &sense, &chat, &ask.text, &ask_send_key(&cp.id), None)?;
            return Ok(());
        }
    }
    if daemon.is_session_taken(&cp.session_id) {
        return Err("its session is busy".into());
    }
    if let Some(step) = &cp.assistant_message_id {
        let made = json!({"session": cp.session_id, "step": step});
        arc.save_side_effect_payload(&format!("{STEP}{}", cp.id), &made)
            .map_err(|e| e.to_string())?;
    }
    let tries = arc.incr_counter(&format!("{OWED}{}", cp.id), 1);
    if tries.map_err(|e| e.to_string())? > TRIES && !pending {
        return give_up(daemon, arc, &host, &cp.id, ALL_FAILED);
    }
    let lane = scheduler_lane(daemon);
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: answer.as_ref().is_some_and(|a| a.approved),
        actor_trust: answer.map_or(cp.min_approver_trust, |a| a.trust),
    };
    let report = match daemon.decide_approval_arc(&answer, None, lane, lanes.executor(lane)) {
        Ok(report) => report,
        // Core retires it without a turn, so the job hasn't heard.
        Err(DaemonError::Turn(TurnError::Approval(ApprovalError::Expired))) => {
            return go_on(daemon, arc, lanes, &host, &cp.id);
        }
        Err(e) if unsaved_refusal(&e) => return stop_refused(daemon, arc, &host, &cp.id),
        Err(e) => return Err(Again::Slower(daemon.redactor().redact(&e.to_string()))),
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
        .attr("status", report.status.as_str()),
    );
    if report.status == "refused" {
        return give_up(daemon, arc, &host, &cp.id, REFUSED);
    }
    settled(arc, &cp.id)
}

/// Goes on with the job behind `checkpoint_id`, whose approval is used up, in a new turn of its
/// session that says what came of the question.
fn go_on(
    daemon: &Daemon,
    arc: &ArcStore,
    lanes: &LaneExecutorRegistry,
    host: &Host,
    checkpoint_id: &str,
) -> Result<(), Again> {
    let Some(ask) = host.asked(checkpoint_id)? else {
        return settled(arc, checkpoint_id);
    };
    if cancelled(arc, &ask.session) {
        return settled(arc, checkpoint_id);
    }
    let refusal = arc.retired_refusal(checkpoint_id);
    if refusal.map_err(|e| e.to_string())?.is_some() {
        return give_up(daemon, arc, host, checkpoint_id, REFUSED);
    }
    let what = format!("request {} ({})", ask.number, ask.summary);
    let message = match host.ask_answer(checkpoint_id)? {
        Some(answer) if !never_ran(arc, checkpoint_id)? => {
            let did = match answer.approved {
                true => "approved",
                false => "denied",
            };
            format!(
                "[A person {did} {what}, but your turn stopped before it ended. The call's result \
                 is above, and says whether it ran.]\nGo on with the job from there. Don't run it \
                 again if it ran or may have."
            )
        }
        answer => {
            let why = match (answer, attempted(arc, checkpoint_id)) {
                (Some(_), _) => "The answer came too late to use",
                (None, true) => "Nobody answered in time",
                (None, false) => "Nobody could be asked in time",
            };
            format!(
                "[{why}, so {what} didn't run.]\nFinish the job without it. Don't ask for it again \
                 now. Tell the chat you work for what is left undone."
            )
        }
    };
    let mut req = TurnRequest::new(&ask.session, &message);
    req.lane = scheduler_lane(daemon);
    req.trust = ask.asker_trust;
    req.transport = Some("scheduler".into());
    // A key runs one turn however often it is tried, and is given up on after three failures.
    for round in 0..TRIES / 3 {
        req.inbound_key = Some(round_key(checkpoint_id, round));
        let ran = match daemon.try_run_scheduled_turn_arc(&req, lanes.executor(req.lane)) {
            Ok(ran) => ran.ok_or("its session is busy")?,
            Err(e) if unsaved_refusal(&e) => return stop_refused(daemon, arc, host, checkpoint_id),
            Err(e) => return Err(Again::Slower(daemon.redactor().redact(&e.to_string()))),
        };
        match ran.status.as_str() {
            "abandoned" => {}
            "refused" => return give_up(daemon, arc, host, checkpoint_id, REFUSED),
            _ => return settled(arc, checkpoint_id),
        }
    }
    give_up(daemon, arc, host, checkpoint_id, ALL_FAILED)
}

/// The key of the turn that goes on with a job in `round`.
fn round_key(checkpoint_id: &str, round: u64) -> String {
    format!("{OWED}{checkpoint_id}:{round}")
}

/// Whether the model refused the turn that ended with `error`, and nothing recorded it.
fn unsaved_refusal(error: &DaemonError) -> bool {
    matches!(
        error,
        DaemonError::Turn(TurnError::RefusalRetirement(ApprovalError::Store(_)))
    )
}

/// Leaves a job whose model refused it, once that is saved.
fn stop_refused(
    daemon: &Daemon,
    arc: &ArcStore,
    host: &Host,
    checkpoint_id: &str,
) -> Result<(), Again> {
    if let Err(why) = save_refusal(daemon, arc, checkpoint_id) {
        // When this fails too, only this process knows.
        let _ = arc.incr_counter(&format!("{UNSAVED}{checkpoint_id}"), 1);
        return Err(Again::Refused(why));
    }
    give_up(daemon, arc, host, checkpoint_id, REFUSED)
}

/// Saves that the model refused to go on, as the turn it refused would have: the turn is over and
/// hidden from the ones after it, and an approval still there is used up.
fn save_refusal(daemon: &Daemon, arc: &ArcStore, checkpoint_id: &str) -> Result<(), String> {
    let now = daemon.clock().now_ms();
    let notes = SteerNotes::default();
    let left = arc.get_approval_with_generation(checkpoint_id);
    if let Some(left) = left.map_err(|e| e.to_string())? {
        let cp = left.checkpoint;
        let how = match cp.stage {
            ApprovalStage::Executed {
                disposition: Some(how),
                ..
            } => how,
            _ => ApprovalDisposition::InterruptedUnknown,
        };
        let history = daemon.load_history(&cp.session_id);
        let history = history.map_err(|e| e.to_string())?;
        let turn = (cp.assistant_message_id.as_deref())
            .and_then(|step| opening_of(&history, step))
            .and_then(|at| resume::turn_key(&history[at]));
        let store = match turn {
            Some(turn) => arc.for_direct_approval(checkpoint_id, turn, None),
            None => arc.clone(),
        };
        let saved = store.retire_refused_if_generation(
            checkpoint_id,
            left.generation,
            how,
            "refusal",
            &notes,
            now,
        );
        return match saved.map_err(|e| e.to_string())? {
            true => Ok(()),
            false => Err("its approval was just used".into()),
        };
    }
    // The newest is the one it refused: an earlier one was given up on.
    for round in (0..TRIES / 3).rev() {
        let key = round_key(checkpoint_id, round);
        let ran = arc.turn_attempt(&key).map_err(|e| e.to_string())?;
        if ran.is_some() {
            let saved = arc.refuse_turn(&key, "refusal", None, &[], &notes, now);
            return saved.map_err(|e| e.to_string());
        }
    }
    Ok(())
}

/// Where the turn that sent the message `step` opens in `history`: its first attempt, which has the
/// task.
fn opening_of(history: &[Message], step: &str) -> Option<usize> {
    let at = (history.iter()).rposition(|m| m.id.as_deref() == Some(step))?;
    let key = history[..=at].iter().rev().find_map(resume::turn_key)?;
    (history.iter()).position(|m| resume::turn_key(m) == Some(key))
}

/// Where each turn opens in which the job that sent the message `step` came to it. One that went on
/// with the job says only what came of its question: the task is in the turn that asked it.
fn turns_of(arc: &ArcStore, history: &[Message], step: &str) -> ouro_arc::Result<Vec<usize>> {
    let mut turns = Vec::new();
    let mut next = opening_of(history, step);
    while let Some(at) = next {
        turns.push(at);
        let went_on =
            resume::turn_key(&history[at]).and_then(|key| key.strip_prefix(OWED)?.rsplit_once(':'));
        let made = match went_on {
            Some((id, _)) => arc.side_effect_payload(&format!("{STEP}{id}"))?,
            None => None,
        };
        next = made.and_then(|made| opening_of(history, made["step"].as_str()?));
    }
    Ok(turns)
}

/// Each decided call of `session`: its checkpoint id, and the message that made it.
fn decided(arc: &ArcStore, session: &str) -> ouro_arc::Result<Vec<(String, String)>> {
    let sql = "SELECT json_group_array(json_array(substr(idempotency_key, length(?1) + 1), \
               json_extract(payload, '$.step'))) FROM side_effect_payloads \
               WHERE idempotency_key > ?1 AND idempotency_key < ?1 || '~' \
               AND json_extract(payload, '$.session') = ?2";
    let found = arc.find_payload(sql, &[STEP, session])?;
    Ok(serde_json::from_value(found.unwrap_or_else(|| json!([])))?)
}

/// The first message of `history` that a job in `session` still needs: the task of the earliest
/// turn whose question isn't settled. No message from there on may be trimmed, or the job would go
/// on without its task, or run again what it no longer sees that it did. When nothing else is left
/// to take, a tool's output may go; its call stays.
pub(crate) fn still_needed(
    daemon: &Daemon,
    arc: &ArcStore,
    session: &str,
    history: &[Message],
) -> Result<Option<usize>, DaemonError> {
    if !session.starts_with(JOB) {
        return Ok(None);
    }
    let host = daemon.sense_host();
    let asked = |id: &str| match &host {
        Some(host) => host.asked(id).map_err(DaemonError::ControlApi),
        None => Ok(None),
    };
    let now = daemon.clock().now_ms();
    let mut steps = Vec::new();
    for cp in arc.list_session_approvals(session)? {
        // As long as `due` still brings the job back for it.
        let wanted = now < cp.expires_at_ms.saturating_add(STILL_WANTED_MS)
            && question_chat(arc, &cp).is_some();
        if cp.stage.is_pending() && (wanted || asked(&cp.id)?.is_some()) {
            steps.extend(cp.assistant_message_id);
        }
    }
    let owed = ids(arc, OWED)?;
    if !owed.is_empty() {
        let mut decided = decided(arc, session)?;
        decided.retain(|(id, _)| owed.contains(id));
        steps.extend(decided.into_iter().map(|(_, step)| step));
    }
    let mut first = None;
    for step in steps {
        let turns = turns_of(arc, history, &step)?;
        first = turns.into_iter().chain(first).min();
    }
    Ok(first)
}

/// Whether a call of the job in `session` still waits for its yes, or was cut off after it.
/// Another run of the job would put its own messages after that call, which then couldn't go on.
pub(super) fn waits_for_answer(daemon: &Daemon, arc: &ArcStore, session: &str) -> bool {
    let now = daemon.clock().now_ms();
    let open = |cp: &ApprovalCheckpoint| match cp.stage.is_pending() {
        true => now < cp.expires_at_ms,
        false => marked(arc, &format!("{OWED}{}", cp.id)).unwrap_or_default(),
    };
    arc.list_session_approvals(session)
        .is_ok_and(|all| all.iter().any(open))
}

/// Whether a call that a person approved for the job behind `checkpoint_id`, in `session`, ran or
/// may have: the last one it asked for, or one before.
fn may_have_run(
    daemon: &Daemon,
    arc: &ArcStore,
    host: &Host,
    checkpoint_id: &str,
    session: &str,
) -> Result<bool, Again> {
    let ran = |id: &str| {
        let approved = host.ask_answer(id)?.is_some_and(|a| a.approved);
        Ok::<_, Again>(approved && !never_ran(arc, id)?)
    };
    if ran(checkpoint_id)? {
        return Ok(true);
    }
    let decided = decided(arc, session).map_err(|e| e.to_string())?;
    let Some((_, step)) = decided.iter().find(|(id, _)| id == checkpoint_id) else {
        return Ok(false);
    };
    // The chat hears that the job stopped even when its history can't be read.
    let history = daemon.load_history(session).unwrap_or_default();
    let turns = turns_of(arc, &history, step).map_err(|e| e.to_string())?;
    for (id, step) in &decided {
        if opening_of(&history, step).is_some_and(|at| turns.contains(&at)) && ran(id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Tells the chat that its job stopped and why, and leaves the job.
fn give_up(
    daemon: &Daemon,
    arc: &ArcStore,
    host: &Host,
    checkpoint_id: &str,
    why: &str,
) -> Result<(), Again> {
    emit(daemon, "ask_given_up", checkpoint_id, why);
    if let Some(ask) = host.asked(checkpoint_id)? {
        let ran = match may_have_run(daemon, arc, host, checkpoint_id, &ask.session)? {
            true => " What you approved may already have run.",
            false => "",
        };
        let text = format!(
            "The job that asked request {} ({}) stopped before it was done: {why}.{ran}",
            ask.number, ask.summary
        );
        // Saved first: a chat that can't be told for now mustn't keep the job's history.
        let untold = format!("{UNTOLD}{checkpoint_id}");
        arc.save_side_effect_payload(&untold, &json!({"text": text}))
            .and_then(|()| arc.incr_counter(&untold, 1))
            .map_err(|e| e.to_string())?;
        settled(arc, checkpoint_id)?;
        return tell_stopped(daemon, arc, host, checkpoint_id);
    }
    settled(arc, checkpoint_id)
}

/// Sends the chat what [`give_up`] saved for it.
fn tell_stopped(
    daemon: &Daemon,
    arc: &ArcStore,
    host: &Host,
    checkpoint_id: &str,
) -> Result<(), Again> {
    let untold = format!("{UNTOLD}{checkpoint_id}");
    let saved = arc.side_effect_payload(&untold);
    let saved = saved.map_err(|e| e.to_string())?;
    let text = saved.as_ref().and_then(|saved| saved["text"].as_str());
    if let (Some(ask), Some(text)) = (host.asked(checkpoint_id)?, text) {
        let key = format!("ask_stopped:{checkpoint_id}");
        let told = daemon
            .outbound_recorder("a job of yours that stopped")
            .send(host, &ask.sense, &ask.conversation, text, &key, None);
        // One that was attempted is never sent again, so waiting for it would never end.
        if let Err(why) = told
            && !arc.get_side_effect(&key).is_ok_and(|sent| sent.is_some())
        {
            return Err(Again::Slower(why));
        }
    }
    forget(arc, &untold).map_err(|e| Again::Soon(e.to_string()))
}

/// The job behind `checkpoint_id` is owed nothing more.
fn settled(arc: &ArcStore, checkpoint_id: &str) -> Result<(), Again> {
    // The debt first: without it, what is left of the mark means nothing.
    let gone = forget(arc, &format!("{OWED}{checkpoint_id}"))
        .and_then(|()| forget(arc, &format!("{UNSAVED}{checkpoint_id}")));
    gone.map_err(|e| Again::Soon(e.to_string()))
}

fn emit(daemon: &Daemon, event: &str, checkpoint_id: &str, error: &str) {
    daemon.telemetry_sink().emit(
        TelemetryEvent::new("scheduler", event, Level::Warn, daemon.clock().now_ms())
            .attr("checkpoint_id", checkpoint_id)
            .attr("error", error),
    );
}
