//! A pause belongs to the habit file. Its question is a separate, private one-shot:
//! asking it must neither run the habit's instructions nor advance its last run.

use super::{notes, schedule_tools::text as field, scheduler::resolve_habit_trust};
use ouro_arc::{
    ArcError, ArcStore, ClaimedScheduledTask, KIND_HABITS, extract_habit_status,
    parse_iso8601_utc_ms,
};
use ouro_core::Trust;
use serde_json::Value;
use std::collections::BTreeSet;

pub(super) const PREFIX: &str = "habit-pause-";
const END_HELP: &str = "set `pause_until` to a time with a zone (2027-01-04T12:00:00Z), owner/repo#12, a GitHub issue or pull request URL, or `permanent` for no reminder";

enum End {
    Permanent,
    Time(u64),
    GitHub(String),
}

fn end(until: &str) -> Option<End> {
    if !until.is_ascii() || until.chars().any(char::is_control) {
        None
    } else if until == "permanent" {
        Some(End::Permanent)
    } else if let Ok(at) = parse_iso8601_utc_ms(until) {
        Some(End::Time(at))
    } else {
        notes::github_ref(until).map(End::GitHub)
    }
}

pub(super) fn changes(input: &Value, now_ms: u64) -> Result<Vec<(&'static str, String)>, String> {
    let status = field(input, "status");
    if status != Some("paused") {
        if input.get("pause_reason").is_some() || input.get("pause_until").is_some() {
            return Err("pass `status: paused` with `pause_reason` and `pause_until`".into());
        }
        return Ok(if status == Some("active") {
            vec![
                ("pause_reason", String::new()),
                ("pause_until", String::new()),
                ("paused_at_ms", String::new()),
            ]
        } else {
            Vec::new()
        });
    }
    let reason = field(input, "pause_reason")
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or_else(|| format!("give a one-line `pause_reason` and {END_HELP}"))?;
    let until = field(input, "pause_until").ok_or(END_HELP)?;
    if let End::Time(at) = end(until).ok_or(END_HELP)?
        && at <= now_ms
    {
        return Err(format!("`pause_until` must be in the future; {END_HELP}"));
    }
    Ok(vec![
        ("pause_reason", reason.into()),
        ("pause_until", until.into()),
        ("paused_at_ms", now_ms.to_string()),
    ])
}

struct Pause<'a> {
    reason: Option<&'a str>,
    until: Option<&'a str>,
    since: Option<&'a str>,
}

impl<'a> Pause<'a> {
    fn read(body: &'a Value) -> Option<Self> {
        let fm = &body["frontmatter"];
        extract_habit_status(body)
            .eq_ignore_ascii_case("paused")
            .then(|| Self {
                reason: field(fm, "pause_reason"),
                until: field(fm, "pause_until"),
                since: field(fm, "paused_at_ms"),
            })
    }

    fn task_id(&self, id: &str) -> String {
        // Stable across reloads, edits to the rhythm and copies with different generations.
        let key = serde_json::json!([id, self.since, self.reason, self.until]).to_string();
        format!("{PREFIX}{}", crate::sha256_hex(key.as_bytes()))
    }
}

pub(super) fn describe(body: &Value, out: &mut Value) {
    if let Some(pause) = Pause::read(body) {
        out["pause_reason"] = pause.reason.unwrap_or("not recorded").into();
        out["pause_until"] = pause.until.unwrap_or("not recorded").into();
    }
}

/// Recheck at delivery: in the meantime a different turn may have resumed or re-paused it.
pub(super) fn retire_if_stale(
    arc: &ArcStore,
    claimed: &ClaimedScheduledTask,
) -> ouro_arc::Result<bool> {
    let task = &claimed.task.id;
    let id = task.strip_suffix("-why").unwrap_or(task);
    let current = arc
        .list(KIND_HABITS)?
        .iter()
        .any(|rec| Pause::read(&rec.body).is_some_and(|p| p.task_id(&rec.id) == id));
    if current && (task == id || arc.get_scheduled_task(id)?.is_none()) {
        return Ok(false);
    }
    // A stepped turn can resume outside the scheduler once its task ends. Settle it first.
    for (key, _) in arc.cut_off_turns(&format!("scheduled:{task}"))? {
        arc.complete_turn(&key)?;
    }
    arc.complete_scheduled_task(task, &claimed.claim_token, "rested")?;
    Ok(true)
}

pub(super) fn check(
    arc: &ArcStore,
    now_ms: u64,
    github: Option<&(dyn Fn(&str) -> notes::Ended + Sync)>,
    errors: &mut Vec<String>,
) -> ouro_arc::Result<bool> {
    let mut pending = Vec::new();
    let mut refs = BTreeSet::new();
    let habits = arc.list(KIND_HABITS)?;
    for rec in &habits {
        let Some(pause) = Pause::read(&rec.body) else {
            continue;
        };
        let until = pause.until.and_then(end);
        match &until {
            Some(End::Permanent) => continue,
            Some(End::Time(at)) if *at > now_ms && pause.reason.is_some() => continue,
            Some(End::GitHub(_)) if github.is_none() => continue,
            _ => {}
        }
        let id = pause.task_id(&rec.id);
        if arc.get_scheduled_task(&id)?.is_some() {
            continue;
        }
        if let Some(End::GitHub(name)) = &until {
            refs.insert(name.clone());
        }
        pending.push((rec, pause, id, until));
    }
    let found = github
        .map(|lookup| notes::check_refs(&refs, lookup))
        .unwrap_or_default();
    let mut made = false;
    for (rec, pause, mut id, until) in pending {
        let review = match until {
            Some(End::Time(at)) if at > now_ms => None,
            Some(End::Time(at)) => Some((
                at,
                format!("The pause reached {}.", pause.until.unwrap_or_default()),
            )),
            Some(End::GitHub(name)) => match &found[name.as_str()] {
                Ok(Some((how, at))) => Some((*at, format!("{name} {how}."))),
                Ok(None) if pause.reason.is_none() => None,
                Ok(None) => continue,
                Err(e) => {
                    errors.push(format!(
                        "cannot check the pause of `{}` on {name}: {e}",
                        rec.id
                    ));
                    continue;
                }
            },
            Some(End::Permanent) => continue,
            None if pause.until.is_some() => {
                errors.push(format!(
                    "cannot read the pause end of `{}`; {END_HELP}",
                    rec.id
                ));
                continue;
            }
            None => Some((now_ms, "It has no recorded pause end.".into())),
        };
        let trust = match resolve_habit_trust(&rec.body) {
            Ok(trust) => trust,
            Err(e) => {
                errors.push(format!("cannot ask about the pause of `{}`: {e}", rec.id));
                continue;
            }
        };
        let habit = &rec.id;
        let (at, mut prompt) = if let Some((at, why)) = &review {
            let reason = pause.reason.unwrap_or("not recorded");
            (
                *at,
                format!(
                    "Should you switch the habit `{habit}` back on? {why} Its recorded reason: {reason}\n\
                     It is still paused. Check whether the reason still holds."
                ),
            )
        } else {
            id.push_str("-why");
            if arc.get_scheduled_task(&id)?.is_some() {
                continue;
            }
            let until = pause.until.unwrap_or_default();
            (
                now_ms,
                format!(
                    "Habit `{habit}` is paused until {until} with no recorded reason. Find out why it was paused."
                ),
            )
        };
        if trust < Trust::Family {
            prompt.push_str(
                " Only a Family turn can change this pause. Leave it paused for that decision.",
            );
        } else {
            if review.is_some() {
                prompt.push_str(
                    " Only if it is safe to resume, use `tune_habit` with status `active`.",
                );
            }
            prompt.push_str(" To change the pause, use `tune_habit` with status `paused`, `pause_reason` and `pause_until` (`permanent` for no reminder).");
        }
        // Use the actual end, not when this copy learned of it, as the task occurrence.
        let mut task = arc.wake_task(
            id,
            format!("Review paused habit {habit}"),
            prompt,
            trust.as_str(),
            at,
        );
        task.created_at_ms = Some(now_ms);
        task.machine_id = field(&rec.body["frontmatter"], "machine").map(String::from);
        match arc.create_scheduled_task(&task) {
            Ok(_) => made = true,
            Err(ArcError::AlreadyExists { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(made)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_missing_reason_is_named_before_a_future_end_without_giving_a_guest_family_tools() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let body = json!({"status":"paused","frontmatter":{"trust":"stranger","pause_until":"2027-01-01T00:00:00Z"}});
        arc.put_record(KIND_HABITS, "walk", &body).unwrap();
        let mut errors = Vec::new();
        for now in [100, 200] {
            check(&arc, now, None, &mut errors).unwrap();
        }
        assert!(errors.is_empty());
        let tasks = arc.list_scheduled_tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].trust.as_deref(), Some("stranger"));
        assert!(tasks[0].prompt.contains("reason") && tasks[0].prompt.contains("Family"));
        assert!(!tasks[0].prompt.contains("status `active`"));
    }

    #[test]
    fn only_a_confirmed_github_end_queues_a_private_question() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for (id, until) in [
            ("cleanup", "https://github.com/a/tool/issues/1"),
            ("deploy", "https://github.com/a/tool/pull/2"),
            ("follow", "a/tool#3"),
            ("wait", "a/tool#4"),
            ("unknown", "a/tool#5"),
        ] {
            let body = json!({"status":"paused","frontmatter":{"pause_reason":"Hold", "pause_until":until}});
            arc.put_record(KIND_HABITS, id, &body).unwrap();
        }
        let fake = |name: &str| match name {
            "a/tool#1" => Ok(Some(("closed".into(), 100))),
            "a/tool#2" => Ok(Some(("merged".into(), 200))),
            "a/tool#3" => Ok(Some(("closed without merging".into(), 300))),
            "a/tool#4" => Ok(None),
            other => Err(format!("cannot check {other}")),
        };
        for _ in 0..2 {
            let mut errors = Vec::new();
            check(&arc, 400, Some(&fake), &mut errors).unwrap();
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains("cannot check a/tool#5"));
        }
        let tasks = arc.list_scheduled_tasks().unwrap();
        assert_eq!(tasks.len(), 3);
        for (task, (id, how)) in tasks.iter().zip([
            ("cleanup", "closed"),
            ("deploy", "merged"),
            ("follow", "closed without merging"),
        ]) {
            assert!(task.one_shot && task.target_sense.is_none());
            assert!(
                task.prompt.contains(id) && task.prompt.contains(how),
                "{task:?}"
            );
            assert_eq!(
                arc.get_record(KIND_HABITS, id).unwrap().unwrap().body["status"],
                "paused"
            );
        }
    }
}
