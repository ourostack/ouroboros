//! A job that waits for a yes: its question goes to the chat that made it, and the job goes on in
//! its own session with the answer, or with none once its time is up.

use super::scheduler::scheduler_lane;
use crate::{Daemon, DaemonError, LaneExecutorRegistry, TurnReport, TurnRequest};
use ouro_arc::{ArcStore, ScheduledTask, SideEffectStatus};
use ouro_core::policy::{ApprovalAnswer, ApprovalCheckpoint, ApprovalDisposition, ApprovalError};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::turn::{TurnError, is_execution_owner_live_default};
use ouro_sense_host::host::{Host, ask_send_key, asked_by};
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
    /// The approval is used up, but the job hasn't ended a turn since.
    Owed(String),
}

impl Due {
    pub(super) fn id(&self) -> &str {
        match self {
            Due::Waiting(cp) => &cp.id,
            Due::Owed(id) => id,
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
    chat_behind(arc, task.created_by_session.clone()?)
}

/// The sense and chat that `made_by`, a chat or a job made from one, goes back to.
fn chat_behind(arc: &ArcStore, made_by: String) -> Option<(String, String)> {
    let (sense, chat) = session_behind(arc, made_by)?;
    let thread = chat.contains('#') && !ouro_arc::UNIFIED_THREAD_TRANSPORTS.contains(&&*sense);
    (!thread).then_some((sense, chat))
}

/// [`chat_behind`], with a thread's own session as it is.
pub(super) fn session_behind(arc: &ArcStore, mut made_by: String) -> Option<(String, String)> {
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
    (!matches!(sense, "cli" | "mcp" | "habit") && !chat.is_empty())
        .then(|| (sense.to_string(), chat.to_string()))
}

/// The title of the job `cp` belongs to, and the chat its question goes to. The turn that reviews a
/// request left for Family asks the owner: whoever left the request is trusted less, and may not
/// see what a Family turn is about to do.
fn question_chat(
    arc: &ArcStore,
    host: &Host,
    cp: &ApprovalCheckpoint,
) -> Option<(String, String, String)> {
    let id = cp.session_id.strip_prefix(JOB)?;
    let task = arc.get_scheduled_task(id).ok()??.body;
    let (sense, chat) = match arc.reviews_family_request(id) {
        true => host.owners_own_chat()?,
        false => chat_of(arc, &task)?,
    };
    Some((task.title, sense, chat))
}

/// The sessions whose turn stopped for a yes that can still come, or that is still to hear what
/// came of asking.
pub(super) fn unanswered(arc: &ArcStore, now_ms: u64) -> ouro_arc::Result<HashSet<String>> {
    let mut sessions = HashSet::new();
    for cp in arc.list_approvals(None)? {
        let open = match cp.stage.is_pending() {
            true => now_ms < cp.expires_at_ms || asked_by(arc, &cp.id)?.is_some(),
            false => is_execution_owner_live_default(&cp.stage, now_ms),
        };
        if open {
            sessions.insert(cp.session_id);
        }
    }
    for (name, _) in arc.counters_with_prefix(OWED)? {
        sessions.extend(asked_by(arc, name.trim_start_matches(OWED))?);
    }
    Ok(sessions)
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
            .map(|id| Due::Owed(id.clone()))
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
                            && question_chat(arc, &host, cp).is_some()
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
        (waiting.chain(used_up))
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
    let name = format!("{DROPPED}{id}");
    let dropped = arc.counters_with_prefix(&name);
    let task = arc.get_scheduled_task(id).ok().flatten();
    task.is_some_and(|t| t.body.status == "cancelled")
        && dropped.is_ok_and(|all| all.iter().any(|(found, _)| *found == name))
}

/// Whether `session` reviews a request left for Family that needs no further turn.
fn review_settled(arc: &ArcStore, session: &str) -> Result<bool, Again> {
    let settled = arc.family_review_is_settled(session);
    settled.map_err(|e| Again::Soon(e.to_string()))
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
    let cp = match due {
        Due::Waiting(cp) => cp,
        Due::Owed(id) => return go_on(daemon, arc, lanes, &host, id),
    };
    let answer = host.ask_answer(&cp.id)?;
    let pending = cp.stage.is_pending();
    // What it did is recorded, so a call cut short after its yes needs no more of it.
    if cancelled(arc, &cp.session_id) || !pending && review_settled(arc, &cp.session_id)? {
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
        let (title, sense, chat) = question_chat(arc, &host, cp).ok_or("its job is gone")?;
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
    let job = job_of(arc, &cp.session_id);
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
    blocked(daemon, arc, &cp.session_id, job.as_ref(), &report)?;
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

fn job_of(arc: &ArcStore, session: &str) -> Option<super::hand_off::HandOff> {
    super::hand_off::of(arc, session.strip_prefix(JOB)?)
}

/// Tells whoever waits for the job in `session` when the provider blocked it as it went on.
fn blocked(
    daemon: &Daemon,
    arc: &ArcStore,
    session: &str,
    // As it was before the turn, so what was said to it meanwhile isn't taken for read.
    job: Option<&super::hand_off::HandOff>,
    report: &TurnReport,
) -> Result<(), Again> {
    let soon = |e: ouro_arc::ArcError| Again::Soon(e.to_string());
    let Some(id) = session
        .strip_prefix(JOB)
        .filter(|_| report.status == "refused")
    else {
        return Ok(());
    };
    let key = report.inbound_key.as_str();
    let category = crate::left_out::category_of(arc, key);
    let who = (category.as_str(), &report.models_tried[..]);
    if let Some(job) = job {
        let went = super::hand_off::Went {
            key,
            text: None,
            stopped: None,
            blocked: Some(who),
            by: None,
            again: false,
        };
        return super::hand_off::went(arc, id, job, went).map_err(Again::Soon);
    }
    let Some(mut task) = arc.get_scheduled_task(id).map_err(soon)?.map(|t| t.body) else {
        return Ok(());
    };
    if super::scheduler::reminder_target(&task).is_none() {
        // The chat that was asked, whatever it said.
        (task.target_sense, task.target_conversation_id) = chat_of(arc, &task).unzip();
    }
    let to = (task.target_sense.as_deref()).zip(task.target_conversation_id.as_deref());
    let heard = |(sense, chat)| report.delivered.iter().any(|d| d.is_to(sense, chat));
    if id.starts_with("refusal-") || to.is_none_or(heard) {
        return Ok(());
    }
    if !crate::left_out::tell_chat(daemon, arc, &task, key, who, true).map_err(soon)? {
        let now = daemon.clock().now_ms();
        super::hand_off::wake_lost(arc, id, now)?;
    }
    Ok(())
}

/// The key of the turn that the provider blocked as it used the approval `checkpoint_id` or went on
/// from it. Another turn of `session` may have come since, and have been blocked too.
fn refused_turn(
    daemon: &Daemon,
    arc: &ArcStore,
    checkpoint_id: &str,
    session: &str,
) -> Result<Option<String>, Again> {
    let soon = |e: ouro_arc::ArcError| Again::Soon(e.to_string());
    for round in 0..TRIES / 3 {
        let key = round_key(checkpoint_id, round);
        if arc.turn_refused(&key).map_err(soon)? {
            return Ok(Some(key));
        }
    }
    if arc.retired_refusal(checkpoint_id).map_err(soon)?.is_none() {
        return Ok(None);
    }
    let kept = arc.turn_of_retired_refusal(checkpoint_id);
    if let Some(key) = kept.map_err(soon)? {
        return Ok(Some(key));
    }
    // One from before that was kept: the newest is the likeliest.
    let history = daemon.load_history(session);
    let history = history.map_err(|e| Again::Soon(e.to_string()))?;
    for key in history.iter().rev().filter_map(crate::resume::turn_key) {
        if arc.turn_refused(key).map_err(soon)? {
            return Ok(Some(key.into()));
        }
    }
    Ok(None)
}

/// The key of the turn that goes on with a job in `round`.
fn round_key(checkpoint_id: &str, round: u64) -> String {
    format!("{OWED}{checkpoint_id}:{round}")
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
    if cancelled(arc, &ask.session) || review_settled(arc, &ask.session)? {
        return settled(arc, checkpoint_id);
    }
    let job = job_of(arc, &ask.session);
    // A daemon that stopped before it had told of the refusal, or couldn't.
    if let Some(key) = refused_turn(daemon, arc, checkpoint_id, &ask.session)? {
        let mut old = TurnRequest::new(&ask.session, "");
        old.inbound_key = Some(key);
        let report = daemon.turn_end(&old);
        if let Some(report) = report.map_err(|e| Again::Soon(e.to_string()))? {
            blocked(daemon, arc, &ask.session, job.as_ref(), &report)?;
        }
        return settled(arc, checkpoint_id);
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
        let ran = daemon
            .try_run_scheduled_turn_arc(&req, lanes.executor(req.lane))
            .map_err(|e| Again::Slower(daemon.redactor().redact(&e.to_string())))?
            .ok_or("its session is busy")?;
        if ran.status != "abandoned" {
            blocked(daemon, arc, &ask.session, job.as_ref(), &ran)?;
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
        let ran = match approved && !never_ran(arc, checkpoint_id)? {
            true => " What you approved may already have run.",
            false => "",
        };
        let text = format!(
            "The job that asked request {} ({}) stopped before it was done: every try to go on \
             failed.{ran}",
            ask.number, ask.summary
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
