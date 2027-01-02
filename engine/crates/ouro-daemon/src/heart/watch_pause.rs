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
    if fields.iter().all(|key| input.get(key).is_none()) {
        return Ok(None);
    }
    let changes = habit_pause::changes(input, Some(now_ms))?;
    if text(input, "status") != Some(TASK_PAUSED) {
        return Err("Give pause details with `status: paused`.".into());
    }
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
            && !watch.done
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

fn prompt(arc: &ArcStore, stop: &Stop) -> ouro_arc::Result<Option<String>> {
    let mut members = live_members(arc, stop)?;
    if members.is_empty() {
        return Ok(None);
    }
    members.sort_by_key(|(task, watch)| {
        let words = monitors::words(task, Some(watch)).to_ascii_lowercase();
        let hears_words = [
            "question", "comment", "message", "inbox", "people", "agent", "reply",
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
        if stop.machine != arc.machine() {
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
            now,
        );
        match arc.create_local_task(&task, None) {
            Ok(_) => made = true,
            Err(ArcError::AlreadyExists { .. }) => {}
            Err(e) => return Err(e),
        }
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
                    let saved: Stop = serde_json::from_value(
                        arc.get_record(KIND, &stop.id).unwrap().unwrap().body,
                    )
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
