//! A job that waits for a yes: its question goes to the chat that made it, and the job goes on in
//! its own session with the answer, or with none once its time is up.

use super::hand_off;
use super::scheduler::scheduler_lane;
use crate::{Daemon, DaemonError, LaneExecutorRegistry, TurnRequest};
use ouro_arc::{ArcError, ArcStore, ScheduledTask, SideEffectStatus};
use ouro_core::policy::{
    ApprovalAnswer, ApprovalCheckpoint, ApprovalDisposition, ApprovalError, ApprovalStage,
};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::turn::{TurnError, is_execution_owner_live_default};
use ouro_sense_host::host::{Host, answer_in, ask_send_key, asked_in};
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

/// Marks a job cancelled from outside its own session, by task id. Without it the question is still
/// asked, and nothing runs without a yes.
const DROPPED: &str = "asks_dropped:";

/// A job with something to do about its question.
pub(super) enum Due {
    /// Its question to send, or a decision to go on with.
    Waiting(Box<ApprovalCheckpoint>),
    /// The approval with this id is used up, but the job, when that is known, hasn't ended a turn
    /// since.
    Owed(String, Option<String>),
}

impl Due {
    pub(super) fn id(&self) -> &str {
        match self {
            Due::Waiting(cp) => &cp.id,
            Due::Owed(id, _) => id,
        }
    }

    /// The id of the job.
    pub(super) fn job(&self) -> Option<&str> {
        match self {
            Due::Waiting(cp) => cp.session_id.strip_prefix(JOB),
            Due::Owed(_, job) => job.as_deref(),
        }
    }
}

/// Why a step has to be taken again.
enum Again {
    Soon(String),
    /// Going on with the job failed, so each failure waits longer.
    Slower(String),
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

/// The ids of the jobs that wait for a yes at `now`, or have still to go on after one.
pub(super) fn waiting(arc: &ArcStore, now: u64) -> ouro_arc::Result<HashSet<String>> {
    let owed = |jobs: &mut HashSet<String>| -> ouro_arc::Result<()> {
        for (name, _) in arc.counters_with_prefix(OWED)? {
            if let Some(id) = name.strip_prefix(OWED) {
                jobs.extend(owed_job(arc, id)?);
            }
        }
        Ok(())
    };
    let mut jobs = HashSet::new();
    // Before the approvals and after them: a job that asks again opens the next before it is owed
    // nothing, and one whose question is used up is owed a turn before that is gone.
    owed(&mut jobs)?;
    for cp in arc.list_approvals(None)? {
        let Some(job) = cp.session_id.strip_prefix(JOB) else {
            continue;
        };
        if keeps_waiting(arc, &cp, now) {
            jobs.insert(job.to_string());
        }
    }
    owed(&mut jobs)?;
    jobs.retain(|id| !cancelled(arc, &format!("{JOB}{id}")));
    Ok(jobs)
}

/// Whether the turn with this key goes on with a job in place of one that needed a yes.
pub(crate) fn goes_on(key: Option<&str>) -> bool {
    key.is_some_and(|key| key.starts_with(OWED))
}

/// Whether a question of job `id` is still open or its answer still to be used, by a turn other than
/// one that has just finished. One that can't be read counts.
pub(super) fn is_open(arc: &ArcStore, id: &str, now: u64) -> bool {
    let asked = arc.list_session_approvals(&format!("{JOB}{id}"));
    asked.map_or(true, |all| all.iter().any(|cp| keeps_waiting(arc, cp, now)))
}

/// Whether the job behind `cp` waits for its answer, or runs the call it was about.
fn keeps_waiting(arc: &ArcStore, cp: &ApprovalCheckpoint, now: u64) -> bool {
    match cp.stage.is_pending() {
        true => {
            cp.expires_at_ms > now
                || !asked_in(arc, &cp.id).is_ok_and(|ask| ask.is_none())
                || can_ask(arc, cp, now)
        }
        false => is_execution_owner_live_default(&cp.stage, now),
    }
}

/// What a job that needs a yes still waits for. The last of these is what counts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum WaitsFor {
    /// Only to go on, after an answer or after the time for one.
    Turn,
    /// For the call they approved, which may be running.
    Running,
    /// For the call they approved, which hasn't begun and runs before anything else.
    Call,
    /// For its question to reach them.
    Question,
    /// For their answer, which can still be given.
    Answer,
}

/// What job `id` waits for. Unlike [`waiting`], another job's question that can't be read doesn't
/// matter here.
pub(super) fn waits_for(arc: &ArcStore, id: &str, now: u64) -> ouro_arc::Result<Option<WaitsFor>> {
    let session = format!("{JOB}{id}");
    if cancelled(arc, &session) {
        return Ok(None);
    }
    let owed = || -> ouro_arc::Result<Option<WaitsFor>> {
        let owed = arc
            .counters_with_prefix(OWED)?
            .into_iter()
            .any(|(name, _)| {
                let job = name.strip_prefix(OWED).map(|cp| owed_job(arc, cp));
                matches!(job, Some(Ok(Some(job))) if job == id)
            });
        Ok(owed.then_some(WaitsFor::Turn))
    };
    // Before the approvals and after them, as in `waiting`.
    let mut waits = owed()?;
    for cp in arc.list_session_approvals(&session)? {
        if keeps_waiting(arc, &cp, now) {
            waits = waits.max(Some(waits_at(arc, &cp, now)));
        }
    }
    Ok(waits.max(owed()?))
}

/// The open approval of job `id` that nobody can be asked for, because no chat made the job.
pub(super) fn unasked(
    arc: &ArcStore,
    id: &str,
    now: u64,
) -> ouro_arc::Result<Option<ApprovalCheckpoint>> {
    let mut open = arc.list_session_approvals(&format!("{JOB}{id}"))?;
    open.retain(|cp| cp.stage.is_pending() && cp.expires_at_ms > now);
    Ok(open.into_iter().find(|cp| question_chat(arc, cp).is_none()))
}

/// Whether job `id`, which waits for nothing any more, was left without an answer. `asked` is the
/// approval its asker was told of.
pub(super) fn ran_out(arc: &ArcStore, id: &str, asked: Option<&str>) -> ouro_arc::Result<bool> {
    let left = arc.list_session_approvals(&format!("{JOB}{id}"))?;
    let how = asked.map_or(Ok(None), |cp| arc.approval_disposition(cp))?;
    Ok(left.iter().any(|cp| cp.stage.is_pending()) || how == Some(ApprovalDisposition::Expired))
}

/// How far the question of `cp` has come.
fn waits_at(arc: &ArcStore, cp: &ApprovalCheckpoint, now: u64) -> WaitsFor {
    let approved = match &cp.stage {
        // A yes given through the app shows like this while it waits for a hold to end.
        ApprovalStage::Executing { approved: true, .. } => return WaitsFor::Running,
        ApprovalStage::Pending if cp.expires_at_ms > now => {
            let answer = answer_in(arc, &cp.id).unwrap_or_default();
            answer.map(|answer| answer.approved)
        }
        _ => Some(false),
    };
    match approved {
        Some(true) => WaitsFor::Call,
        Some(false) => WaitsFor::Turn,
        None if !attempted(arc, &cp.id) && question_chat(arc, cp).is_some() => WaitsFor::Question,
        None => WaitsFor::Answer,
    }
}

/// Whether job `id` is one of [`waiting`]. One that can't be read counts, so that
/// no hold is lost for it.
pub(super) fn waits(arc: &ArcStore, id: &str, now: u64) -> bool {
    waiting(arc, now).map_or(true, |jobs| jobs.contains(id))
}

/// The job that has still to go on after the approval `checkpoint_id`.
fn owed_job(arc: &ArcStore, checkpoint_id: &str) -> ouro_arc::Result<Option<String>> {
    let ask = asked_in(arc, checkpoint_id).map_err(|detail| ArcError::Invalid {
        what: "question",
        detail,
    })?;
    Ok(ask.and_then(|ask| Some(ask.session.strip_prefix(JOB)?.to_string())))
}

/// Stops the time to answer `cp`, or lets it run again. Whether it changed; an approval that is
/// being used is left alone, and so is a question they were asked whose time is up.
fn stop_time(arc: &ArcStore, cp: &str, stop: bool, now: u64) -> ouro_arc::Result<bool> {
    let Some(mut stored) = arc.get_approval_with_generation(cp)? else {
        return Ok(false);
    };
    let cp = &mut stored.checkpoint;
    let is_up = cp.expires_at_ms <= now && asked_in(arc, &cp.id).is_ok_and(|ask| ask.is_some());
    if stop && is_up {
        return Ok(false);
    }
    let changed = cp.stage.is_pending() && cp.pending_hold.is_none() && cp.stop_time(stop, now);
    Ok(changed && arc.compare_and_swap_approval(stored.generation, cp)?)
}

/// Has the time to answer job `id` stand still while it is `held`. [`Asks::due`] sees to what
/// can't be saved here, and to a question it comes to later.
pub(super) fn hold(arc: &ArcStore, id: &str, held: bool, now: u64) {
    let asks = arc.list_session_approvals(&format!("{JOB}{id}"));
    for cp in asks.unwrap_or_default() {
        let _ = stop_time(arc, &cp.id, held, now);
    }
}

/// Whether the question of `cp`, which hasn't been put yet, still goes to a chat. A job no chat
/// made stays with `approvals`.
fn can_ask(arc: &ArcStore, cp: &ApprovalCheckpoint, now: u64) -> bool {
    now < cp.expires_at_ms.saturating_add(STILL_WANTED_MS) && question_chat(arc, cp).is_some()
}

impl Asks {
    /// The jobs with something to do now.
    pub(super) fn due(&self, daemon: &Daemon, arc: &ArcStore) -> Vec<Due> {
        let Some(host) = daemon.sense_host() else {
            return Vec::new();
        };
        let now = daemon.clock().now_ms();
        let (held, waiting) = match approvals(arc, now) {
            Ok(read) => read,
            Err(e) => {
                emit(daemon, "asks_unread", "", &e.to_string());
                return Vec::new();
            }
        };
        let owed: Vec<_> = match arc.counters_with_prefix(OWED) {
            Ok(owed) => (owed.into_iter())
                .filter_map(|(name, _)| Some(name.strip_prefix(OWED)?.to_string()))
                .collect(),
            Err(e) => {
                emit(daemon, "asks_unread", "", &e.to_string());
                return Vec::new();
            }
        };
        lock(&self.later).retain(|id, _| owed.contains(id) || waiting.iter().any(|c| c.id == *id));
        let used_up = (owed.iter())
            .filter(|id| !waiting.iter().any(|cp| cp.id == **id))
            .filter_map(|id| match owed_job(arc, id) {
                Ok(job) => Some(Due::Owed(id.clone(), job)),
                Err(e) => {
                    emit(daemon, "asks_unread", id, &e.to_string());
                    None
                }
            })
            .collect::<Vec<_>>();
        let waiting = waiting
            .into_iter()
            .filter(|cp| cp.session_id.starts_with(JOB))
            .filter(|cp| {
                if !cp.stage.is_pending() {
                    return owed.contains(&cp.id)
                        && !is_execution_owner_live_default(&cp.stage, now);
                }
                // Its time couldn't be let run again yet.
                if cp.left_ms.is_some() && !cancelled(arc, &cp.session_id) {
                    return false;
                }
                let expired = cp.expires_at_ms <= now;
                match host.asked(&cp.id) {
                    Ok(None) => can_ask(arc, cp, now),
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
        (waiting.chain(used_up))
            // One told to wait asks nothing and goes on after nothing until it is let go.
            .filter(|due| {
                let held = due.job().filter(|job| held.iter().any(|id| id == job));
                held.is_none_or(|job| cancelled(arc, &format!("{JOB}{job}")))
            })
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
        let done = ouro_core::panics::catch(|| step(daemon, arc, lanes, due))
            .unwrap_or_else(|said| Err(Again::Slower(format!("panicked: {said}"))));
        match done {
            Ok(()) => {
                lock(&self.later).remove(due.id());
            }
            Err(again) => {
                let mut later = lock(&self.later);
                let failed = later.get(due.id()).map_or(0, |(_, failed)| *failed);
                let (why, wait, failed) = match again {
                    Again::Soon(why) => (why, TRY_AGAIN_MS, failed),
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

/// The jobs on hold, and every approval, with the time to answer standing still for those jobs and
/// running for the others.
fn approvals(arc: &ArcStore, now: u64) -> ouro_arc::Result<(Vec<String>, Vec<ApprovalCheckpoint>)> {
    let mut waiting = arc.list_approvals(None)?;
    // After them, so that no time just stopped is taken for one to let run again.
    let held = hand_off::on_hold(arc)?;
    let mut changed = false;
    for cp in &waiting {
        if let Some(job) = cp.session_id.strip_prefix(JOB) {
            let held = held.iter().any(|id| id == job);
            if cp.stage.is_pending() && held != cp.left_ms.is_some() {
                changed |= stop_time(arc, &cp.id, held, now)?;
            }
        }
    }
    if changed {
        waiting = arc.list_approvals(None)?;
    }
    Ok((held, waiting))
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
pub(crate) fn note_cancel(arc: &ArcStore, id: &str, session: &str) -> ouro_arc::Result<()> {
    let name = format!("{DROPPED}{id}");
    match session.strip_prefix(JOB) == Some(id) {
        true => forget(arc, &name),
        false => arc.incr_counter(&name, 1).map(|_| ()),
    }
}

/// Whether the job that runs in `session` was cancelled from elsewhere.
pub(super) fn cancelled(arc: &ArcStore, session: &str) -> bool {
    let Some(id) = session.strip_prefix(JOB) else {
        return false;
    };
    let name = format!("{DROPPED}{id}");
    let dropped = arc.counters_with_prefix(&name);
    let task = arc.get_scheduled_task(id).ok().flatten();
    task.is_some_and(|t| t.body.status == "cancelled")
        && dropped.is_ok_and(|all| all.iter().any(|(found, _)| *found == name))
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
) -> Result<(), Again> {
    let host = daemon.sense_host().ok_or("no senses are running")?;
    // They may have said to wait since it was found.
    let held = due.job().and_then(|job| hand_off::of(arc, job));
    if held.is_some_and(|job| job.held)
        && !(due.job()).is_some_and(|job| cancelled(arc, &format!("{JOB}{job}")))
    {
        return Ok(());
    }
    let cp = match due {
        Due::Waiting(cp) => cp,
        Due::Owed(id, _) => return go_on(daemon, arc, lanes, &host, id),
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
    let tries = arc.incr_counter(&format!("{OWED}{}", cp.id), 1);
    if tries.map_err(|e| e.to_string())? > TRIES && !pending {
        return give_up(daemon, arc, &host, &cp.id);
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
        .attr("status", report.status),
    );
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
    let what = format!("request {} ({})", ask.number, ask.summary);
    let job = ask.session.strip_prefix(JOB).unwrap_or_default();
    let answer = host.ask_answer(checkpoint_id)?;
    let message = match answer {
        Some(answer) if !never_ran(arc, checkpoint_id)? => {
            // The daemon stopped after the turn ended and before that was kept.
            if hand_off::finished(arc, job) {
                return settled(arc, checkpoint_id);
            }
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
            let tell = match hand_off::of(arc, job) {
                Some(_) => "End with",
                None => "Tell the chat you work for",
            };
            format!(
                "[{why}, so {what} didn't run.]\nFinish the job without it. Don't ask for it again \
                 now. {tell} what is left undone."
            )
        }
    };
    let mut req = TurnRequest::new(&ask.session, &message);
    req.lane = scheduler_lane(daemon);
    req.trust = ask.asker_trust;
    req.transport = Some("scheduler".into());
    // A key runs one turn however often it is tried, and is given up on after three failures.
    for round in 0..TRIES / 3 {
        req.inbound_key = Some(format!("{OWED}{checkpoint_id}:{round}"));
        let ran = daemon
            .try_run_scheduled_turn_arc(&req, lanes.executor(req.lane))
            .map_err(|e| Again::Slower(daemon.redactor().redact(&e.to_string())))?
            .ok_or("its session is busy")?;
        if ran.status != "abandoned" {
            return settled(arc, checkpoint_id);
        }
    }
    give_up(daemon, arc, host, checkpoint_id)
}

/// Tells the chat that its job stopped, and leaves the job.
fn give_up(daemon: &Daemon, arc: &ArcStore, host: &Host, checkpoint_id: &str) -> Result<(), Again> {
    emit(daemon, "ask_given_up", checkpoint_id, "every try failed");
    if let Some(ask) = host.asked(checkpoint_id)? {
        let approved = host.ask_answer(checkpoint_id)?.is_some_and(|a| a.approved);
        let may_have_run = approved && !never_ran(arc, checkpoint_id)?;
        let job = ask.session.strip_prefix(JOB).unwrap_or_default();
        let ran = match may_have_run {
            true => ", though what they approved may already have run",
            false => "",
        };
        let what = format!("request {} ({})", ask.number, ask.summary);
        // The chat that handed it off gives the news of it, with what is done and what is left.
        if hand_off::gave_up(
            arc,
            job,
            &format!("every try to go on after {what} failed{ran}"),
        )? {
            return settled(arc, checkpoint_id);
        }
        let ran = match may_have_run {
            true => " What you approved may already have run.",
            false => "",
        };
        let text = format!(
            "The job that asked {what} stopped before it was done: every try to go on failed.{ran}"
        );
        let key = format!("ask_stopped:{checkpoint_id}");
        let told = daemon
            .outbound_recorder("a job of yours that stopped")
            .send(host, &ask.sense, &ask.conversation, &text, &key, None);
        // One that was attempted is never sent again, so waiting for it would never end.
        if let Err(why) = told
            && !arc.get_side_effect(&key).is_ok_and(|sent| sent.is_some())
        {
            return Err(Again::Slower(why));
        }
    }
    settled(arc, checkpoint_id)
}

/// The job behind `checkpoint_id` is owed nothing more.
fn settled(arc: &ArcStore, checkpoint_id: &str) -> Result<(), Again> {
    let gone = forget(arc, &format!("{OWED}{checkpoint_id}"));
    gone.map_err(|e| Again::Soon(e.to_string()))
}

fn emit(daemon: &Daemon, event: &str, checkpoint_id: &str, error: &str) {
    daemon.telemetry_sink().emit(
        TelemetryEvent::new("scheduler", event, Level::Warn, daemon.clock().now_ms())
            .attr("checkpoint_id", checkpoint_id)
            .attr("error", error),
    );
}
