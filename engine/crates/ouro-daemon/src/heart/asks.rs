//! A job that waits for a yes: its question goes to the chat that made it, and the job goes on in
//! its own session with the answer, or with none once its time is up.

use super::hand_off;
use super::scheduler::{Lost, scheduler_lane, tell_lost, tells_of_lost};
use crate::hands::outbound_record::Sent;
use crate::{Daemon, DaemonError, LaneExecutorRegistry, TurnReport, TurnRequest, resume};
use ouro_arc::{ArcError, ArcStore, ScheduledTask, TurnStatus, without_number};
use ouro_core::policy::{
    ApprovalAnswer, ApprovalCheckpoint, ApprovalDisposition, ApprovalError, ApprovalStage,
    ApprovalStore,
};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::turn::{TurnError, is_execution_owner_live_default};
use ouro_core::{Message, SteerNotes};
use ouro_sense_host::host::{
    Address, Ask, Host, answer_in, arrived, ask_send_key, asked_by, asked_in,
};
use ouro_sense_sdk::AskedBy;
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

/// The turns those tries are spread over, as a turn is given up on after three failures.
const ROUNDS: u64 = TRIES / 3;

/// How long after its time ran out a question nobody was ever asked still brings its job back. A
/// guess (2026-12-29): a night with the Mac off, but nothing left from before jobs could ask.
const STILL_WANTED_MS: u64 = 24 * 3_600_000;

const JOB: &str = "scheduled:";

/// Counts the tries at going on with a job whose approval is decided, by checkpoint id. It is
/// there from before the decision is used until a turn of the job's has ended with it, so neither a
/// failed model nor a daemon that stops leaves the job halfway.
const OWED: &str = "asks_owed:";

/// The checkpoints whose jobs this module still has to go on with.
pub(crate) fn owed(arc: &ArcStore) -> ouro_arc::Result<Vec<String>> {
    let owed = arc.counters_with_prefix(OWED)?;
    Ok((owed.into_iter())
        .filter_map(|(name, _)| Some(name.strip_prefix(OWED)?.to_string()))
        .collect())
}

/// The key of the turn that goes on with a job for the `round`th time.
fn round_key(checkpoint_id: &str, round: u64) -> String {
    format!("{OWED}{checkpoint_id}:{round}")
}

/// Whether turn `key` belongs to a job that is among those `owed`.
pub(crate) fn still_goes_on(key: &str, owed: &[String]) -> bool {
    key.strip_prefix(OWED)
        .and_then(|rest| rest.rsplit_once(':'))
        .is_some_and(|(id, _)| owed.iter().any(|o| o == id))
}

/// Keeps which message of which session made a decided call, by checkpoint id: it outlives the
/// approval, and finds the job's turn again.
const STEP: &str = "asks_step:";

/// Marks a job whose model refused to go on when saving that failed, by checkpoint id, so a daemon
/// that starts again doesn't ask the model either.
const UNSAVED: &str = "asks_refused:";
const NOTES: &str = "asks_refused_notes:";

/// Marks a job that stopped whose chat is still to be told, by checkpoint id; the payload of the
/// same name says what. Unlike [`OWED`], it keeps nothing of the job's history.
const UNTOLD: &str = "asks_untold:";

/// Marks a job cancelled from outside its own session, by task id. Without it the question is still
/// asked, and nothing runs without a yes.
const DROPPED: &str = "asks_dropped:";

/// Why a job stopped, as its chat is told.
const ALL_FAILED: &str = "every try to go on failed";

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

/// The session that made `session`, if that is a scheduled task's: of a job made by a job, the one
/// the first was made in.
pub(crate) fn made_in(arc: &ArcStore, session: &str) -> Option<String> {
    let id = session.strip_prefix(JOB)?;
    let made_by = arc.get_scheduled_task(id).ok()??.body.created_by_session?;
    made_first(arc, made_by)
}

/// The session that `made_by`, a chat or a job made from one, goes back to.
fn made_first(arc: &ArcStore, mut made_by: String) -> Option<String> {
    let mut seen = HashSet::new();
    while let Some(id) = made_by.strip_prefix(JOB) {
        if !seen.insert(id.to_string()) {
            return None;
        }
        made_by = arc.get_scheduled_task(id).ok()??.body.created_by_session?;
    }
    // A side turn speaks in the chat it runs beside.
    let chat = made_by.strip_suffix(ouro_core::waiting::BESIDE);
    Some(chat.unwrap_or(&made_by).to_string())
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
pub(super) fn session_behind(arc: &ArcStore, made_by: String) -> Option<(String, String)> {
    let made_by = made_first(arc, made_by)?;
    let (sense, chat) = made_by.split_once(':')?;
    (!matches!(sense, "cli" | "mcp" | "habit") && !chat.is_empty())
        .then(|| (sense.to_string(), chat.to_string()))
}

/// The job `cp` belongs to, and the sense and chat its question goes to. The turn that reviews a
/// request left for Family asks the owner: whoever left the request is trusted less, and may not
/// see what a Family turn is about to do. Without `host` that one's chat isn't known, and `None`.
fn question_chat(
    arc: &ArcStore,
    host: Option<&Host>,
    cp: &ApprovalCheckpoint,
) -> Option<(ScheduledTask, String, String)> {
    let id = cp.session_id.strip_prefix(JOB)?;
    let task = arc.get_scheduled_task(id).ok()??.body;
    let (sense, chat) = match arc.reviews_family_request(id) {
        true => host?.owners_own_chat()?,
        false => chat_of(arc, &task)?,
    };
    Some((task, sense, chat))
}

/// Where a message about `ask` goes: its chat, for whomever its job is.
fn address_of(ask: &Ask) -> Address<'_> {
    Address {
        sense_id: &ask.sense,
        conversation_id: &ask.conversation,
        in_reply_to: None,
        asked_by: ask.asked_by.as_ref(),
    }
}

/// Whether the turn with this key goes on with a job in place of one that needed a yes.
pub(crate) fn goes_on(key: Option<&str>) -> bool {
    key.is_some_and(|key| key.starts_with(OWED))
}

/// The original turn behind a follow-up, including after its approval was retired.
pub(super) fn started_by(arc: &ArcStore, key: &str) -> Result<Option<String>, String> {
    let Some(id) = key
        .strip_prefix(OWED)
        .and_then(|rest| rest.rsplit_once(':').map(|(id, _)| id))
    else {
        return Ok(None);
    };
    let Some(ask) = asked_in(arc, id)? else {
        return Ok(None);
    };
    if ask.turn_key.is_some() {
        return Ok(ask.turn_key);
    }
    // Older questions had no turn key. Only an unambiguous saved opening establishes it.
    let history = arc
        .session_history_blob(&ask.session)
        .map_err(|e| e.to_string())?;
    let Some(history) = history else {
        return Ok(None);
    };
    let history: Vec<ouro_core::Message> =
        serde_json::from_str(&history).map_err(|e| e.to_string())?;
    let mut original = None;
    let mut ambiguous = false;
    let continuation = format!("{OWED}{id}:");
    for found in history.iter().filter_map(crate::resume::turn_key) {
        if found.starts_with(&continuation) {
            break;
        }
        if !goes_on(Some(found)) {
            match &original {
                Some(first) if first != found => ambiguous = true,
                None => original = Some(found.to_string()),
                _ => {}
            }
        }
    }
    if ambiguous {
        return Err(
            "the older approval has no saved originating turn, and another turn intervened".into(),
        );
    }
    Ok(original)
}

pub(super) fn original_turn(arc: &ArcStore, key: &str) -> Result<Option<String>, String> {
    let mut key = key.to_string();
    let mut seen = HashSet::new();
    while seen.insert(key.clone()) {
        if !goes_on(Some(&key)) {
            return Ok(Some(key));
        }
        match started_by(arc, &key)? {
            Some(original) => key = original,
            None => return Ok(None),
        }
    }
    Err("an approval's originating turns form a cycle".into())
}

/// Whether the job behind `cp` waits for its answer, or runs the call it was about.
fn keeps_waiting(arc: &ArcStore, cp: &ApprovalCheckpoint, now: u64) -> bool {
    match cp.stage.is_pending() {
        true => {
            cp.expires_at_ms > now
                || !asked_in(arc, &cp.id).is_ok_and(|ask| ask.is_none())
                || can_ask(arc, None, cp, now)
        }
        false => is_execution_owner_live_default(&cp.stage, now),
    }
}

/// What a job that needs a yes still waits for. The last of these is what counts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum WaitsFor {
    /// Only to go on, after an answer or after the time for one.
    Turn,
    /// For the call they approved, which runs before anything else.
    Call,
    /// For its question to reach them.
    Question,
    /// For their answer, which can still be given.
    Answer,
}

/// What job `id` waits for. Another job's question that can't be read doesn't matter here.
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
    // Before the approvals and after them: a job that asks again opens the next before it is owed
    // nothing, and one whose question is used up is owed a turn before that is gone.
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
    Ok(open
        .into_iter()
        .find(|cp| question_chat(arc, None, cp).is_none()))
}

/// Whether job `id`, which waits for nothing any more, was left without an answer to what it asked
/// since `began_ms`. `asked` is the approval its asker was told of since.
pub(super) fn ran_out(
    arc: &ArcStore,
    id: &str,
    began_ms: u64,
    asked: Option<&str>,
) -> ouro_arc::Result<bool> {
    let left = arc.list_session_approvals(&format!("{JOB}{id}"))?;
    let how = asked.map_or(Ok(None), |cp| arc.approval_disposition(cp))?;
    // An older one that nobody answered stays there, and says nothing of this stretch of work.
    let unanswered = |cp: &ApprovalCheckpoint| {
        cp.stage.is_pending() && cp.created_at_ms.is_none_or(|at| at >= began_ms)
    };
    Ok(left.iter().any(unanswered) || how == Some(ApprovalDisposition::Expired))
}

/// How far the question of `cp` has come.
fn waits_at(arc: &ArcStore, cp: &ApprovalCheckpoint, now: u64) -> WaitsFor {
    let approved = match &cp.stage {
        ApprovalStage::Executing { approved: true, .. } => return WaitsFor::Call,
        ApprovalStage::Pending if cp.expires_at_ms > now => {
            let answer = answer_in(arc, &cp.id).unwrap_or_default();
            answer.map(|answer| answer.approved)
        }
        _ => Some(false),
    };
    match approved {
        Some(true) => WaitsFor::Call,
        Some(false) => WaitsFor::Turn,
        None if !is_asked(arc, &cp.id) && question_chat(arc, None, cp).is_some() => {
            WaitsFor::Question
        }
        None => WaitsFor::Answer,
    }
}

/// The job that has still to go on after the approval `checkpoint_id`.
fn owed_job(arc: &ArcStore, checkpoint_id: &str) -> ouro_arc::Result<Option<String>> {
    let ask = asked_in(arc, checkpoint_id).map_err(|detail| ArcError::Invalid {
        what: "question",
        detail,
    })?;
    Ok(ask.and_then(|ask| Some(ask.session.strip_prefix(JOB)?.to_string())))
}

/// Whether the question of `cp`, which hasn't been put yet, still goes to a chat. A job no chat
/// made stays with `approvals`.
fn can_ask(arc: &ArcStore, host: Option<&Host>, cp: &ApprovalCheckpoint, now: u64) -> bool {
    now < cp.expires_at_ms.saturating_add(STILL_WANTED_MS) && question_chat(arc, host, cp).is_some()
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
        let (owed, untold) = match (owed(arc), ids(arc, UNTOLD)) {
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
                    Ok(None) => can_ask(arc, Some(&host), cp, now),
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

/// Whether the whole question for `checkpoint_id` is out.
fn is_asked(arc: &ArcStore, checkpoint_id: &str) -> bool {
    let ask = asked_in(arc, checkpoint_id);
    ask.is_ok_and(|ask| ask.is_some_and(|ask| ask.is_out(arc).unwrap_or(false)))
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

/// Whether an answer that came in time found its call dropped before it ran.
fn found_dropped(arc: &ArcStore, checkpoint_id: &str) -> Result<bool, Again> {
    let how = arc.approval_disposition(checkpoint_id);
    Ok(how.map_err(|e| e.to_string())? == Some(ApprovalDisposition::Cancelled))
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
        return dropped(arc, &cp.id);
    }
    if pending && answer.is_none() {
        let (job, sense, chat) = question_chat(arc, Some(&host), cp).ok_or("its job is gone")?;
        let passed_on = job.made_for.as_ref().filter(|by| by.agent.is_some());
        let asked_by = passed_on
            .filter(|_| !arc.reviews_family_request(&job.id))
            .and_then(|by| AskedBy::read(&by.asked));
        let ask = host.put_question(cp, &job.title, &sense, &chat, asked_by)?;
        if cp.expires_at_ms > daemon.clock().now_ms() {
            if ask.text.is_empty() {
                return Err("the arguments of its call can't be read".into());
            }
            let to = daemon.outbound_recorder("a job of yours that waits for a yes");
            // Each waits until the one before it is known to have arrived, so nobody has the
            // number before all it answers for.
            for (key, text) in ask.messages() {
                let sent = to.send_through(&host, &key, None, |host| {
                    let (message_id, replayed) =
                        host.send_proactive_to(&address_of(&ask), text, &[], &key, None)?;
                    Ok(Sent {
                        message_id,
                        replayed,
                        said: without_number(text).into(),
                    })
                });
                sent?;
                if key != ask_send_key(&cp.id) && !arrived(arc, &key)? {
                    return Err("a part of it isn't known to have arrived".into());
                }
            }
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
        // Another turn ran in its session since it asked, so the call can't run however often this
        // is tried.
        Err(DaemonError::Turn(TurnError::NotResumable(why))) if pending => {
            let now = arc.get_approval_with_generation(&cp.id);
            let now = now.map_err(|e| e.to_string())?;
            let Some(now) = now.filter(|now| {
                now.checkpoint.stage.is_pending() && now.checkpoint.pending_hold.is_none()
            }) else {
                return Err(Again::Slower(daemon.redactor().redact(&why)));
            };
            let retired = arc.retire_approval_if_generation_with_disposition(
                &cp.id,
                now.generation,
                ApprovalDisposition::Cancelled,
            );
            if !retired.map_err(|e| e.to_string())? {
                return Err("its approval was just used".into());
            }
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
        return refused_notice(daemon, arc, &host, &cp.id, &report);
    }
    settled(arc, &cp.id)
}

/// Tells the chat where its question was answered that the model refused the turn which went on with
/// the job, or wakes the agent about it when nobody there can be told. The chat of a handed-off job
/// is given its news instead.
fn tell_if_refused(
    daemon: &Daemon,
    arc: &ArcStore,
    host: &Host,
    checkpoint_id: &str,
    ran: &TurnReport,
    may_have_run: bool,
) -> Result<(), Again> {
    let Some(ask) = (host.asked(checkpoint_id)?).filter(|_| ran.status == "refused") else {
        return Ok(());
    };
    let job = ask.session.strip_prefix(JOB).unwrap_or_default();
    let task = arc.get_scheduled_task(job).map_err(|e| e.to_string())?;
    let Some(task) = task.filter(|_| hand_off::of(arc, job).is_none()) else {
        return Ok(());
    };
    let (task, now) = (task.body, daemon.clock().now_ms());
    let lane = scheduler_lane(daemon);
    let refusal = hand_off::Refusal {
        model: (daemon.live_lanes().agent.lane(lane).model.clone()).unwrap_or_default(),
        category: ran.refusal_code.clone(),
        tried: hand_off::redacted(ran.models_tried.clone(), &daemon.redactor()),
    };
    let why = (ran.inbound_key.as_str(), &refusal, may_have_run);
    // A crash before this is settled comes here again, so neither way of telling goes by the time.
    let told = hand_off::tell_refused(host, arc, &daemon.redactor(), &task, Some(&ask), why, now);
    let told = told.map_err(|e| {
        emit(daemon, "refused_job_not_told", checkpoint_id, &e);
        Again::Slower(e)
    })?;
    // The chat of a job that another agent passed on can't be told here, even if the job repeats.
    let owed = task.one_shot || hand_off::is_passed_on(task.made_for.as_ref());
    if !told && owed && !tells_of_lost(job) {
        tell_lost(daemon, arc, &task, ask.number, "", Lost::Refused).map_err(|e| e.to_string())?;
    }
    Ok(())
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
        return dropped(arc, checkpoint_id);
    }
    // It asked again since, so this answer was used: only the note of it outlived a crash.
    let open = arc.list_approvals(None).map_err(|e| e.to_string())?;
    let now = daemon.clock().now_ms();
    let original = original_turn(arc, &round_key(checkpoint_id, 0))?;
    let mut asked_again = false;
    for other in &open {
        if other.session_id != ask.session
            || other.id == checkpoint_id
            || now >= other.expires_at_ms.saturating_add(STILL_WANTED_MS)
        {
            continue;
        }
        let other_turn = other
            .answers
            .clone()
            .map(ouro_core::exec::Answering::going_on);
        let other_turn = other_turn
            .as_ref()
            .map(|who| original_turn(arc, who.key()))
            .transpose()?
            .flatten();
        if original.is_some() && other_turn == original {
            asked_again = true;
            break;
        }
    }
    if asked_again {
        return settled(arc, checkpoint_id);
    }
    let refusal = arc.retired_refusal(checkpoint_id);
    if refusal.map_err(|e| e.to_string())?.is_some() {
        let report = recovered_refusal(daemon, arc, host, checkpoint_id)?;
        return refused_notice(daemon, arc, host, checkpoint_id, &report);
    }
    let what = format!("the request ({})", ask.summary);
    let job = handed_off_job(arc, &ask, original.as_deref()).unwrap_or_default();
    let answer = host.ask_answer(checkpoint_id)?;
    let message = match answer {
        Some(answer) if !never_ran(arc, checkpoint_id)? => {
            // The daemon stopped after the turn ended and before that was kept.
            if hand_off::finished(arc, job, original.as_deref()) {
                return dropped(arc, checkpoint_id);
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
        Some(answer) if found_dropped(arc, checkpoint_id)? => match answer.approved {
            true => format!(
                "[A person approved {what}, but it didn't run: this session had moved on by \
                 then.]\nGo on with the job from there. If it still needs that, ask for it again."
            ),
            false => format!(
                "[A person denied {what}, so it didn't run.]\nFinish the job without it. Don't ask \
                 for it again."
            ),
        },
        answer => {
            let why = match (answer, ask.is_out(arc)?) {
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
    // Else its own earlier steps are left out of its history as somebody else's.
    req.asked_by = ask.asked_by.clone();
    req.transport = Some("scheduler".into());
    // A key runs one turn however often it is tried, and is given up on after three failures.
    for round in 0..ROUNDS {
        req.inbound_key = Some(round_key(checkpoint_id, round));
        let ran = match daemon.try_run_scheduled_turn_arc(&req, lanes.executor(req.lane)) {
            Ok(ran) => ran.ok_or("its session is busy")?,
            Err(e) if unsaved_refusal(&e) => return stop_refused(daemon, arc, host, checkpoint_id),
            Err(e) => return Err(Again::Slower(daemon.redactor().redact(&e.to_string()))),
        };
        match ran.status.as_str() {
            "abandoned" => {}
            "refused" => return refused_notice(daemon, arc, host, checkpoint_id, &ran),
            _ => return settled(arc, checkpoint_id),
        }
    }
    give_up(daemon, arc, host, checkpoint_id, ALL_FAILED)
}

/// A question belongs to the handed-off job only when its originating turn did.
fn handed_off_job<'a>(
    arc: &ArcStore,
    ask: &'a ouro_sense_host::host::Ask,
    original: Option<&str>,
) -> Option<&'a str> {
    let id = ask.session.strip_prefix(JOB)?;
    let job = hand_off::of(arc, id)?;
    original
        .filter(|key| hand_off::is_own_turn(arc, key, id, job.began_ms))
        .map(|_| id)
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
        if let Err(error) = arc.incr_counter(&format!("{UNSAVED}{checkpoint_id}"), 1) {
            emit(
                daemon,
                "refused_mark_not_kept",
                checkpoint_id,
                &error.to_string(),
            );
        }
        return Err(Again::Refused(why));
    }
    let report = recovered_refusal(daemon, arc, host, checkpoint_id)?;
    refused_notice(daemon, arc, host, checkpoint_id, &report)
}

fn recovered_refusal(
    daemon: &Daemon,
    arc: &ArcStore,
    host: &Host,
    checkpoint_id: &str,
) -> Result<TurnReport, Again> {
    let mut key = None;
    for round in (0..ROUNDS).rev() {
        let candidate = round_key(checkpoint_id, round);
        if arc.turn_refused(&candidate).map_err(|e| e.to_string())? {
            key = Some(candidate);
            break;
        }
    }
    if key.is_none()
        && let Some(ask) = host.asked(checkpoint_id)?
        && let Some(made) = arc
            .side_effect_payload(&format!("{STEP}{checkpoint_id}"))
            .map_err(|e| e.to_string())?
    {
        let history = daemon
            .load_history(&ask.session)
            .map_err(|e| e.to_string())?;
        key = made["step"]
            .as_str()
            .and_then(|step| opening_of(&history, step))
            .and_then(|at| resume::turn_key(&history[at]))
            .map(str::to_owned);
    }
    let mut report = crate::report(key.as_deref().unwrap_or(checkpoint_id), "refused", "");
    report.refusal_code = arc
        .retired_refusal(checkpoint_id)
        .map_err(|e| e.to_string())?;
    Ok(report)
}

/// Saves that the model refused to go on, as the turn it refused would have: the turn is over and
/// hidden from the ones after it, and an approval still there is used up.
fn save_refusal(daemon: &Daemon, arc: &ArcStore, checkpoint_id: &str) -> Result<(), String> {
    let now = daemon.clock().now_ms();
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
        let notes = match turn {
            Some(turn) => refusal_notes(arc, turn, &history)?,
            None => SteerNotes::default(),
        };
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
            let session = asked_by(arc, checkpoint_id)
                .map_err(|e| e.to_string())?
                .ok_or("the refused job's session can't be found")?;
            let history = daemon.load_history(&session).map_err(|e| e.to_string())?;
            let notes = refusal_notes(arc, &key, &history)?;
            let saved = arc.refuse_turn(&key, "refusal", None, &[], &notes, now);
            return saved.map_err(|e| e.to_string());
        }
    }
    Ok(())
}

pub(crate) fn keep_refusal_notes(
    arc: &ArcStore,
    key: &str,
    notes: &SteerNotes,
) -> ouro_arc::Result<()> {
    arc.save_side_effect_payload(
        &format!("{NOTES}{key}"),
        &json!({
            "read": notes.read, "unread": notes.unread,
        }),
    )
}

fn refusal_notes(arc: &ArcStore, key: &str, history: &[Message]) -> Result<SteerNotes, String> {
    if let Some(saved) = arc
        .side_effect_payload(&format!("{NOTES}{key}"))
        .map_err(|e| e.to_string())?
    {
        return Ok(SteerNotes {
            read: serde_json::from_value(saved["read"].clone()).map_err(|e| e.to_string())?,
            unread: serde_json::from_value(saved["unread"].clone()).map_err(|e| e.to_string())?,
        });
    }
    let cancel = ouro_core::CancelToken::default();
    resume::restore_read_notes(history, key, &cancel);
    Ok(cancel.steer_notes())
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
        if turns.contains(&at) {
            return Err(ArcError::Invalid {
                what: "job continuation",
                detail: "its saved steps form a cycle".into(),
            });
        }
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
            && question_chat(arc, host.as_ref(), &cp).is_some();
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
    let history = daemon.load_history(session).map_err(|e| e.to_string())?;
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
        let may_have_run = may_have_run(daemon, arc, host, checkpoint_id, &ask.session)?;
        let original = original_turn(arc, &round_key(checkpoint_id, 0))?;
        let job = handed_off_job(arc, &ask, original.as_deref()).unwrap_or_default();
        let ran = match may_have_run {
            true => ", though what they approved may already have run",
            false => "",
        };
        let what = format!("a request ({})", ask.summary);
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
        let text = format!("The job that asked {what} stopped before it was done: {why}.{ran}");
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
    let saved = arc
        .side_effect_payload(&untold)
        .map_err(|e| e.to_string())?
        .ok_or("its terminal notice can't be found")?;
    if let Some(saved_report) = saved.get("refused") {
        let key = saved_report["key"]
            .as_str()
            .ok_or("its refusal notice has no turn key")?;
        let mut report = crate::report(key, "refused", "");
        report.refusal_code =
            serde_json::from_value(saved_report["category"].clone()).map_err(|e| e.to_string())?;
        report.models_tried =
            serde_json::from_value(saved_report["tried"].clone()).map_err(|e| e.to_string())?;
        let may_have_run = saved["may_have_run"]
            .as_bool()
            .ok_or("its refusal notice has no call disposition")?;
        tell_if_refused(daemon, arc, host, checkpoint_id, &report, may_have_run)?;
        return forget(arc, &untold).map_err(|e| Again::Soon(e.to_string()));
    }
    let text = saved["text"]
        .as_str()
        .ok_or("its terminal notice has no text")?;
    if let Some(ask) = host.asked(checkpoint_id)? {
        let key = format!("ask_stopped:{checkpoint_id}");
        let told = daemon
            .outbound_recorder("a job of yours that stopped")
            .send_to(host, &address_of(&ask), text, &key, None);
        // One that was attempted is never sent again, so waiting for it would never end.
        if let Err(why) = told
            && !arc.get_side_effect(&key).is_ok_and(|sent| sent.is_some())
        {
            return Err(Again::Slower(why));
        }
    }
    forget(arc, &untold).map_err(|e| Again::Soon(e.to_string()))
}

fn refused_notice(
    daemon: &Daemon,
    arc: &ArcStore,
    host: &Host,
    checkpoint_id: &str,
    report: &TurnReport,
) -> Result<(), Again> {
    let Some(ask) = host.asked(checkpoint_id)? else {
        return settled(arc, checkpoint_id);
    };
    let may_have_run = may_have_run(daemon, arc, host, checkpoint_id, &ask.session)?;
    let untold = format!("{UNTOLD}{checkpoint_id}");
    arc.save_side_effect_payload(
        &untold,
        &json!({
            "refused": {
                "key": report.inbound_key,
                "category": report.refusal_code,
                "tried": report.models_tried,
            },
            "may_have_run": may_have_run,
        }),
    )
    .and_then(|()| arc.incr_counter(&untold, 1))
    .map_err(|e| e.to_string())?;
    settled(arc, checkpoint_id)?;
    tell_stopped(daemon, arc, host, checkpoint_id)
}

/// The job behind `checkpoint_id` was cancelled, has ended, or needs no more turns. A turn of it that a restart
/// or a failure left to be run again is over first: once nothing is owed, the next start would run
/// it as any other.
fn dropped(arc: &ArcStore, checkpoint_id: &str) -> Result<(), Again> {
    for round in 0..ROUNDS {
        let key = round_key(checkpoint_id, round);
        let turn = arc.turn_attempt(&key).map_err(|e| e.to_string())?;
        match turn.map(|t| t.status) {
            Some(TurnStatus::Running) => return Err("its turn still runs".into()),
            Some(TurnStatus::Pending) => arc.complete_turn(&key).map_err(|e| e.to_string())?,
            _ => {}
        }
    }
    settled(arc, checkpoint_id)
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
