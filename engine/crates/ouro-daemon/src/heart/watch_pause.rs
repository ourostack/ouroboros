//! A stop owns the watches it paused. Its review is an ordinary, durable one-shot task;
//! the watch's unread events still belong only to its own wake.

use super::{habit_pause, monitors, notes, schedule_tools::text};
use ouro_arc::{ArcError, ArcStore, JobMonitor, ScheduledTask, TASK_PAUSED, Tx};
use ouro_core::{OsRng, ToolContext, random_hex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) const KIND: &str = "watch_pauses";
pub(super) const PREFIX: &str = "watch-pause-";

/// Until the person who said stop says to go on. Words in a chat end it, so the agent decides
/// when that is: every turn's board says so, and `review_at` asks once in case none does.
pub(crate) const GO_AHEAD: &str = "go_ahead";

pub(super) struct Decision {
    task: String,
    group: String,
    token: String,
    machine: Option<String>,
}

pub(super) fn decision(arc: &ArcStore, ctx: &ToolContext) -> Result<Option<Decision>, String> {
    let session = super::copies::from_abroad(&ctx.session_id).unwrap_or(&ctx.session_id);
    if session
        .strip_prefix("scheduled:")
        .and_then(|id| id.strip_prefix(super::scheduler::LOST))
        .is_some_and(|id| {
            id.strip_prefix(super::scheduler::REFUSED)
                .unwrap_or(id)
                .starts_with(PREFIX)
        })
    {
        return Err(
            "This is a failed-review notice, not a stop review. Leave the watches paused; inspect the original review session and report what failed."
                .into(),
        );
    }
    let Some(task) = session
        .strip_prefix("scheduled:")
        .filter(|task| task.starts_with(PREFIX))
    else {
        return Ok(None);
    };
    let token = habit_pause::review_token(arc, task).ok_or(
        "This stop review no longer owns its claim. Check list_scheduled_tasks before deciding again.",
    )?;
    Ok(Some(Decision {
        task: task.into(),
        group: task[PREFIX.len()..].into(),
        token,
        machine: arc.machine(),
    }))
}

impl Decision {
    pub(super) fn check(&self, tx: &Tx<'_>, id: &str) -> ouro_arc::Result<()> {
        let conflict = || {
            invalid(format!(
                "Watch `{id}` changed or this stop review ended. Check list_scheduled_tasks before deciding again."
            ))
        };
        let review = tx
            .get_record(ouro_arc::KIND_SCHEDULED_TASKS, &self.task)?
            .ok_or_else(conflict)?;
        let review: ScheduledTask = serde_json::from_value(review.body)?;
        if review.status != "running" || review.claim_token.as_deref() != Some(&self.token) {
            return Err(conflict());
        }
        let task = tx
            .get_record(ouro_arc::KIND_SCHEDULED_TASKS, id)?
            .ok_or_else(conflict)?;
        let task: ScheduledTask = serde_json::from_value(task.body)?;
        if task.machine_id.is_some() && task.machine_id != self.machine {
            return Err(conflict());
        }
        let rec = tx
            .get_record(ouro_arc::KIND_JOB_MONITORS, id)?
            .ok_or_else(conflict)?;
        let watch: JobMonitor = serde_json::from_value(rec.body)?;
        if watch
            .paused_from
            .as_ref()
            .and_then(|p| p.pause_group.as_deref())
            != Some(&self.group)
        {
            return Err(conflict());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Stop {
    pub id: String,
    pub reason: String,
    pub until: String,
    pub review_at: Option<String>,
    pub since_ms: u64,
    pub session: String,
    pub machine: Option<String>,
    pub trust: String,
    pub with_agent: bool,
    pub ended: bool,
    #[serde(default)]
    pub review_queued: bool,
    pub watches: BTreeSet<String>,
}

fn invalid(detail: impl Into<String>) -> ArcError {
    ArcError::Invalid {
        what: "watch pause",
        detail: detail.into(),
    }
}

pub(super) fn prepare(
    arc: &ArcStore,
    input: &Value,
    ctx: &ToolContext,
    now_ms: u64,
) -> Result<Option<Stop>, String> {
    let fields = ["pause_reason", "pause_until", "review_at"];
    if fields.iter().all(|key| {
        input
            .get(key)
            .is_none_or(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()))
    }) {
        return Ok(None);
    }
    if text(input, "status") != Some(TASK_PAUSED) {
        return Err("Give pause details with `status: paused`.".into());
    }
    let changes = if text(input, "pause_until") == Some(GO_AHEAD) {
        text(input, "pause_reason").ok_or("Give a one-line `pause_reason`.")?;
        let at = match text(input, "review_at") {
            Some(at) => ouro_arc::parse_iso8601_utc_ms(at)
                .ok()
                .filter(|at| *at > now_ms)
                .ok_or(
                    "`review_at` must be a future time with a zone, like 2027-01-04T12:00:00Z",
                )?,
            None => now_ms.saturating_add(habit_pause::DEFAULT_REVIEW_MS),
        };
        let mut timed = input.clone();
        timed["pause_until"] = json!(ouro_arc::format_iso8601_utc(at));
        timed["review_at"] = Value::Null;
        let mut changes = habit_pause::changes(&timed, Some(now_ms))?;
        for (key, value) in &mut changes {
            match *key {
                "pause_until" => *value = GO_AHEAD.into(),
                "review_at" => *value = ouro_arc::format_iso8601_utc(at),
                _ => {}
            }
        }
        changes
    } else {
        habit_pause::changes(input, Some(now_ms))?
    };
    let get = |key| {
        changes
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.clone())
    };
    let reason = get("pause_reason").ok_or("Give a one-line `pause_reason`.")?;
    let until = get("pause_until").ok_or("Give `pause_until` as for tune_habit.")?;
    let with_agent = arc.flag("paused").map_err(|e| e.to_string())?;
    if with_agent {
        for rec in arc.list(KIND).map_err(|e| e.to_string())? {
            let stop: Stop = serde_json::from_value(rec.body).map_err(|e| e.to_string())?;
            if stop.with_agent && !stop.ended && stop.machine == arc.machine() {
                if stop.reason != reason || stop.until != until {
                    return Err(format!(
                        "This stop already records {:?}, until {}. Give those pause details to add watches; independently paused watches stay unchanged.",
                        stop.reason, stop.until
                    ));
                }
                if text(input, "review_at").is_some()
                    && get("review_at").filter(|v| !v.is_empty()) != stop.review_at
                {
                    return Err(format!(
                        "This group already has review_at {:?}. Give that time when adding watches; use a new pause after deciding this stop.",
                        stop.review_at
                    ));
                }
                return Ok(Some(stop));
            }
        }
    }
    Ok(Some(Stop {
        id: format!("stop-{now_ms}-{}", random_hex(&OsRng, 8)),
        reason,
        until,
        review_at: get("review_at").filter(|v| !v.is_empty()),
        since_ms: now_ms,
        session: ctx.session_id.clone(),
        machine: arc.machine(),
        trust: ctx.trust.as_str().into(),
        with_agent,
        ended: false,
        review_queued: false,
        watches: BTreeSet::new(),
    }))
}

pub(super) fn save_member(tx: &Tx<'_>, stop: &Stop, id: &str) -> ouro_arc::Result<()> {
    let saved = tx.get_record(KIND, &stop.id)?;
    let mut stop = match &saved {
        Some(rec) => serde_json::from_value::<Stop>(rec.body.clone())?,
        None => stop.clone(),
    };
    stop.watches.insert(id.into());
    let body = serde_json::to_value(&stop)?;
    match saved {
        Some(rec) => {
            tx.cas_update(KIND, &stop.id, rec.generation, &body)?;
        }
        None => {
            tx.put_record(KIND, &stop.id, &body)?;
        }
    }
    Ok(())
}

pub(crate) fn of(arc: &ArcStore, watch: &JobMonitor) -> ouro_arc::Result<Option<Stop>> {
    let Some(id) = watch
        .paused_from
        .as_ref()
        .and_then(|p| p.pause_group.as_deref())
    else {
        return Ok(None);
    };
    let rec = arc.get_record(KIND, id)?.ok_or_else(|| {
        invalid(format!(
            "Pause group `{id}` is missing. Check list_scheduled_tasks before changing it."
        ))
    })?;
    Ok(Some(serde_json::from_value(rec.body)?))
}

pub(crate) fn describe(arc: &ArcStore, watch: &JobMonitor) -> ouro_arc::Result<Value> {
    Ok(match of(arc, watch)? {
        Some(stop) => json!({
            "group":stop.id, "pause_reason":stop.reason, "pause_until":stop.until,
            "review_at":stop.review_at, "paused_at_utc":ouro_arc::format_iso8601_utc(stop.since_ms),
            "paused_by_session":stop.session, "stop_ended":stop.ended,
        }),
        None if watch.paused_from.is_some() => json!({"pause_reason":"no reason saved"}),
        None => Value::Null,
    })
}

/// A successful go-ahead closes only stops made while the agent was paused.
pub(crate) fn go_ahead(arc: &ArcStore) -> ouro_arc::Result<()> {
    if arc.flag("paused")? {
        return Ok(());
    }
    for rec in arc.list(KIND)? {
        let mut stop: Stop = serde_json::from_value(rec.body)?;
        if stop.with_agent && !stop.ended && stop.machine == arc.machine() {
            stop.ended = true;
            arc.cas_update(KIND, &rec.id, rec.generation, &serde_json::to_value(stop)?)?;
        }
    }
    Ok(())
}

fn live_members(arc: &ArcStore, stop: &Stop) -> ouro_arc::Result<Vec<(ScheduledTask, JobMonitor)>> {
    let mut members = Vec::new();
    for id in &stop.watches {
        let Some(task) = arc.get_scheduled_task(id)? else {
            continue;
        };
        let Some(rec) = arc.get_record(ouro_arc::KIND_JOB_MONITORS, id)? else {
            continue;
        };
        let watch: JobMonitor = serde_json::from_value(rec.body)?;
        if task.body.status == TASK_PAUSED
            && watch
                .paused_from
                .as_ref()
                .and_then(|p| p.pause_group.as_deref())
                == Some(&stop.id)
        {
            members.push((task.body, watch));
        }
    }
    Ok(members)
}

/// How many watches `session` paused until somebody's go-ahead, and hasn't decided yet.
pub(crate) fn waiting_here(arc: &ArcStore, session: &str) -> ouro_arc::Result<usize> {
    let mut waiting = 0;
    for rec in arc.list(KIND)? {
        let stop: Stop = serde_json::from_value(rec.body)?;
        if stop.session == session && stop.until == GO_AHEAD && !stop.ended {
            waiting += live_members(arc, &stop)?.len();
        }
    }
    Ok(waiting)
}

fn reviewer(stop: &Stop, members: &[(ScheduledTask, JobMonitor)]) -> Option<String> {
    // Event logs stay on their originating copy; a command takeover cannot carry their questions.
    if stop.with_agent
        || members.len() < stop.watches.len()
        || members
            .iter()
            .any(|(_, watch)| watch.wake_on == ouro_arc::WakeOn::Event)
    {
        return stop.machine.clone();
    }
    members
        .iter()
        .max_by_key(|(task, watch)| (watch.copy_epoch, &task.id))
        .and_then(|(task, _)| task.machine_id.clone())
        .or(stop.machine.clone())
}

/// A queued review follows its watches before any copy claims it.
pub(super) fn owners(arc: &ArcStore) -> ouro_arc::Result<bool> {
    let mut changed = false;
    for rec in arc.list(KIND)? {
        let stop: Stop = serde_json::from_value(rec.body)?;
        if !stop.review_queued {
            continue;
        }
        let id = format!("{PREFIX}{}", stop.id);
        let Some(rec) = arc.get_scheduled_task(&id)? else {
            continue;
        };
        let mut task = rec.body;
        if task.status != "active" {
            continue;
        }
        let owner = reviewer(&stop, &live_members(arc, &stop)?);
        if task.machine_id != owner {
            task.machine_id = owner;
            arc.cas_update(
                ouro_arc::KIND_SCHEDULED_TASKS,
                &id,
                rec.generation,
                &serde_json::to_value(&task)?,
            )?;
            changed = true;
        }
    }
    Ok(changed)
}

fn prompt(arc: &ArcStore, stop: &Stop) -> ouro_arc::Result<Option<String>> {
    let mut members = live_members(arc, stop)?;
    if members.is_empty() {
        return Ok(None);
    }
    members.sort_by_key(|(task, watch)| {
        let words = format!(
            "{} {} {}",
            task.title,
            watch.pattern.as_deref().unwrap_or_default(),
            watch.command
        )
        .to_ascii_lowercase();
        let hears_words = [
            "question",
            "comment",
            "message",
            "inbox",
            "reply",
            "conversation",
            "a2a",
        ]
        .iter()
        .any(|word| words.contains(word));
        (!hears_words, task.id.clone())
    });
    let mut prompt = format!(
        "Review the watches paused for {:?}, since {}. The stop or its review time has ended. \
         Nothing has resumed. Decide for each whether it is still needed; listeners for people's \
         or other agents' words come first. Resume only the chosen ids with `tune_watch` and \
         `status: watching`; cancel obsolete watches with `cancel_scheduled_task`, or leave them \
         paused. Watches paused for other reasons are not in this list. Unread questions remain \
         in each watch's own wake: do not answer them in this review.\n",
        ouro_core::redact::hide_link_keys(&stop.reason),
        ouro_arc::format_iso8601_utc(stop.since_ms)
    );
    if stop.until == GO_AHEAD && !stop.ended {
        prompt.push_str(
            "They wait for the go-ahead of whoever said stop, and only the time to look again \
             has come. Leave them paused unless the person has said to go on; if it is unclear \
             whether they still want the stop, ask them.\n",
        );
    }
    for (task, watch) in members {
        let on = monitors::kept_by(arc, &task, &watch).or(task.machine_id);
        let listens = format!(
            "{}; {}",
            task.title,
            watch.pattern.as_deref().unwrap_or(&watch.command)
        );
        let line = json!({
            "id":task.id, "listens_for":ouro_core::redact::hide_link_keys(&listens),
            "on":on, "expires":ouro_arc::format_iso8601_utc(watch.expires_at_ms)
        });
        prompt.push_str(&format!("{line}\n"));
    }
    Ok(Some(prompt))
}

pub(super) fn check(
    arc: &ArcStore,
    now: u64,
    github: Option<&(dyn Fn(&str) -> notes::Ended + Sync)>,
    errors: &mut Vec<String>,
) -> ouro_arc::Result<bool> {
    if arc.flag("paused")? {
        return Ok(false);
    }
    go_ahead(arc)?;
    let mut made = false;
    for rec in arc.list(KIND)? {
        let stop: Stop = serde_json::from_value(rec.body)?;
        if stop.review_queued || (stop.with_agent && !stop.ended) {
            continue;
        }
        let members = live_members(arc, &stop)?;
        // Nothing is left to ask about, so its GitHub wait needs no look either.
        if members.is_empty() || reviewer(&stop, &members) != arc.machine() {
            continue;
        }
        let id = format!("{PREFIX}{}", stop.id);
        if arc.get_scheduled_task(&id)?.is_some() {
            continue;
        }
        let due = stop.ended
            || ouro_arc::parse_iso8601_utc_ms(&stop.until).is_ok_and(|at| at <= now)
            || stop
                .review_at
                .as_deref()
                .is_some_and(|at| ouro_arc::parse_iso8601_utc_ms(at).is_ok_and(|at| at <= now));
        let ended = if due {
            true
        } else if let (Some(lookup), Some(name)) = (github, notes::github_ref(&stop.until)) {
            match lookup(&name) {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(e) => {
                    errors.push(format!("Cannot check watch pause `{}`: {e}", stop.id));
                    false
                }
            }
        } else {
            false
        };
        if !ended {
            continue;
        }
        let Some(prompt) = prompt(arc, &stop)? else {
            continue;
        };
        let task = arc.wake_task(
            id,
            "Review stopped watches".into(),
            prompt,
            &stop.trust,
            // Copies must claim the same occurrence, even when they learn the stop at different times.
            stop.since_ms,
        );
        made |= arc.transaction(|tx| {
            let current = tx
                .get_record(KIND, &stop.id)?
                .ok_or_else(|| invalid("The stop record is missing."))?;
            let mut stop: Stop = serde_json::from_value(current.body)?;
            if stop.review_queued {
                return Ok(false);
            }
            let created = if tx
                .get_record(ouro_arc::KIND_SCHEDULED_TASKS, &task.id)?
                .is_none()
            {
                tx.put_local_task(&task, None)?;
                true
            } else {
                false
            };
            stop.review_queued = true;
            tx.cas_update(
                KIND,
                &stop.id,
                current.generation,
                &serde_json::to_value(&stop)?,
            )?;
            Ok(created)
        })?;
    }
    Ok(made)
}

/// Rebuild at delivery, so a replaced pause is never described as the original stop.
pub(super) fn refresh(arc: &ArcStore, task: &mut ScheduledTask) -> ouro_arc::Result<bool> {
    let Some(id) = task.id.strip_prefix(PREFIX) else {
        return Ok(true);
    };
    let Some(rec) = arc.get_record(KIND, id)? else {
        return Err(invalid("The stop record is missing."));
    };
    let stop: Stop = serde_json::from_value(rec.body)?;
    if reviewer(&stop, &live_members(arc, &stop)?) != arc.machine() {
        arc.retry_scheduled_task(
            &task.id,
            task.claim_token.as_deref().unwrap_or_default(),
            task.next_run_ms.unwrap_or(stop.since_ms),
        )?;
        return Ok(false);
    }
    if let Some(current) = prompt(arc, &stop)? {
        task.prompt = current;
        Ok(true)
    } else {
        arc.complete_scheduled_task(
            &task.id,
            task.claim_token.as_deref().unwrap_or_default(),
            "rested",
        )?;
        Ok(false)
    }
}

pub(super) fn learn(arc: &ArcStore, stop: &Stop) -> ouro_arc::Result<()> {
    arc.transaction(|tx| {
        let saved = tx.get_record(KIND, &stop.id)?;
        let mut learned = stop.clone();
        if let Some(rec) = &saved {
            let local: Stop = serde_json::from_value(rec.body.clone())?;
            learned.watches.extend(local.watches);
            learned.ended |= local.ended;
            learned.review_queued |= local.review_queued;
        }
        let body = serde_json::to_value(learned)?;
        match saved {
            Some(rec) => {
                tx.cas_update(KIND, &stop.id, rec.generation, &body)?;
            }
            None => {
                tx.put_record(KIND, &stop.id, &body)?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn paused(arc: &ArcStore, until: &str, review_at: Option<&str>) -> Stop {
        let stop = Stop {
            id: "fictional-stop".into(),
            reason: "Wait for the fictional repair".into(),
            until: until.into(),
            review_at: review_at.map(str::to_string),
            since_ms: 0,
            session: "cli".into(),
            machine: arc.machine(),
            trust: "family".into(),
            with_agent: false,
            ended: false,
            review_queued: false,
            watches: BTreeSet::from(["questions".into()]),
        };
        arc.put_record(KIND, &stop.id, &serde_json::to_value(&stop).unwrap())
            .unwrap();
        let mut task = arc.wake_task(
            "questions".into(),
            "Questions".into(),
            "Answer people".into(),
            "family",
            0,
        );
        task.status = TASK_PAUSED.into();
        task.enabled = false;
        task.next_run_ms = None;
        arc.create_scheduled_task(&task).unwrap();
        arc.put_record(
            ouro_arc::KIND_JOB_MONITORS,
            "questions",
            &json!({
                "job_id":"event", "command":"", "cwd":"", "wake_on":"event",
                "pattern":"question", "expires_at_ms":u64::MAX, "max_wakes":3,
                "paused_from":{"status":"watching","next_run_ms":null,"pause_group":stop.id}
            }),
        )
        .unwrap();
        stop
    }

    #[test]
    fn deadlines_github_and_go_ahead_share_one_review_and_no_automatic_resume() {
        for (until, review_at, closed) in [
            ("1970-01-01T00:01:00Z", None, false),
            ("fiction/boats#12", Some("1970-01-01T00:01:00Z"), false),
            ("fiction/boats#12", Some("1970-01-01T00:02:00Z"), true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let arc = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
            let mut stop = paused(&arc, until, review_at);
            let lookup = |_: &str| Ok(closed.then(|| ("closed".into(), 60_000)));
            let mut errors = Vec::new();
            assert!(!check(&arc, 59_999, None, &mut errors).unwrap());
            assert!(check(&arc, 60_000, Some(&lookup), &mut errors).unwrap());
            stop.ended = true;
            learn(&arc, &stop).unwrap();
            assert!(!check(&arc, 120_000, Some(&lookup), &mut errors).unwrap());
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(
                arc.get_scheduled_task("questions")
                    .unwrap()
                    .unwrap()
                    .body
                    .status,
                "paused"
            );
            assert_eq!(arc.list_scheduled_tasks().unwrap().len(), 2);
            stop.ended = false;
            learn(&arc, &stop).unwrap();
            let saved: Stop =
                serde_json::from_value(arc.get_record(KIND, &stop.id).unwrap().unwrap().body)
                    .unwrap();
            assert!(saved.ended);
        }
    }

    #[test]
    fn an_unreadable_wait_is_reported_and_a_permanent_pause_is_left_alone() {
        for until in ["fiction/boats#12", "permanent"] {
            let dir = tempfile::tempdir().unwrap();
            let arc = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
            paused(&arc, until, Some("1970-01-02T00:00:00Z"));
            let lookup = |_: &str| Err("Fictional service is unavailable".into());
            let mut errors = Vec::new();
            assert!(!check(&arc, 60_000, Some(&lookup), &mut errors).unwrap());
            assert_eq!(errors.len(), usize::from(until != "permanent"));
            assert_eq!(arc.list_scheduled_tasks().unwrap().len(), 1);
        }
    }

    #[test]
    fn a_settled_group_looks_up_its_github_wait_no_more() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        paused(&arc, "fiction/boats#12", Some("1970-01-02T00:00:00Z"));
        arc.cancel_scheduled_task("questions").unwrap();
        let lookup = |name: &str| panic!("looked up {name}");
        let mut errors = Vec::new();
        assert!(!check(&arc, 60_000, Some(&lookup), &mut errors).unwrap());
    }

    #[test]
    fn outgoing_wake_instructions_do_not_put_a_build_before_incoming_questions() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        let mut stop = paused(&arc, "permanent", None);
        let mut build = arc.wake_task(
            "a-build".into(),
            "Build results".into(),
            "Send a message about the build".into(),
            "family",
            0,
        );
        build.status = TASK_PAUSED.into();
        build.enabled = false;
        build.next_run_ms = None;
        arc.create_scheduled_task(&build).unwrap();
        arc.put_record(
            ouro_arc::KIND_JOB_MONITORS,
            "a-build",
            &json!({
                "job_id":"event", "command":"", "cwd":"", "wake_on":"event",
                "pattern":"^BUILD ", "expires_at_ms":u64::MAX, "max_wakes":3,
                "paused_from":{"status":"watching","next_run_ms":null,"pause_group":stop.id}
            }),
        )
        .unwrap();
        stop.watches.insert("a-build".into());
        let review = prompt(&arc, &stop).unwrap().unwrap();
        assert!(
            review.find("\"id\":\"questions\"") < review.find("\"id\":\"a-build\""),
            "{review}"
        );
    }

    #[test]
    fn divergent_copies_queue_the_same_review_occurrence() {
        let first_dir = tempfile::tempdir().unwrap();
        let second_dir = tempfile::tempdir().unwrap();
        let first = ArcStore::open(&first_dir.path().join("ouro.db")).unwrap();
        let second = ArcStore::open(&second_dir.path().join("ouro.db")).unwrap();
        first.set_machine("mini").unwrap();
        second.set_machine("studio").unwrap();
        let stop = paused(&first, "1970-01-01T00:01:00Z", None);
        paused(&second, &stop.until, None);
        learn(&second, &stop).unwrap();
        for arc in [&first, &second] {
            let mut watch = arc
                .get_record(ouro_arc::KIND_JOB_MONITORS, "questions")
                .unwrap()
                .unwrap();
            watch.body["wake_on"] = json!("line");
            arc.cas_update(
                ouro_arc::KIND_JOB_MONITORS,
                "questions",
                watch.generation,
                &watch.body,
            )
            .unwrap();
        }
        let mut errors = Vec::new();
        assert!(check(&first, 60_000, None, &mut errors).unwrap());
        assert!(check(&second, 90_000, None, &mut errors).unwrap());
        let id = format!("{PREFIX}{}", stop.id);
        let a = first.get_scheduled_task(&id).unwrap().unwrap().body;
        let b = second.get_scheduled_task(&id).unwrap().unwrap().body;
        assert_eq!(
            super::super::copies::task_run(&a.id, a.next_run_ms.unwrap()),
            super::super::copies::task_run(&b.id, b.next_run_ms.unwrap())
        );
        assert_ne!(a.machine_id, b.machine_id);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
