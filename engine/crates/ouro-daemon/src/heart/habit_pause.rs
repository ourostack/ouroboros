//! A pause belongs to the habit file. Its question is a separate, private one-shot:
//! asking it must neither run the habit's instructions nor advance its last run.

use super::{
    notes,
    schedule_tools::{HABIT_STATUS_REVISION, text as field},
    scheduler::{resolve_habit_trust, resolve_task_trust},
};
use ouro_arc::{
    ArcError, ArcStore, ClaimedScheduledTask, KIND_HABITS, KIND_SCHEDULED_TASKS, ScheduledTask,
    extract_habit_status, format_iso8601_utc, parse_iso8601_utc_ms,
};
use ouro_core::Trust;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

pub(super) const PREFIX: &str = "habit-pause-";

// The model may take longer than the claim lasts. Keep the original token out of its input.
type ReviewKey = (PathBuf, String);
static REVIEWS: LazyLock<Mutex<HashMap<ReviewKey, String>>> = LazyLock::new(Mutex::default);

pub(super) struct Review(ReviewKey);

impl Review {
    pub(super) fn begin(arc: &ArcStore, claimed: &ClaimedScheduledTask) -> Option<Self> {
        let key = super::monitors::turn_key(arc, &claimed.task.id);
        let mut reviews = REVIEWS.lock().unwrap_or_else(PoisonError::into_inner);
        let Entry::Vacant(slot) = reviews.entry(key.clone()) else {
            return None;
        };
        slot.insert(claimed.claim_token.clone());
        Some(Self(key))
    }
}

impl Drop for Review {
    fn drop(&mut self) {
        REVIEWS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

pub(crate) fn is_question(key: &str) -> bool {
    key.strip_prefix("scheduled:")
        .is_some_and(|s| s.starts_with(PREFIX))
}

const END_HELP: &str = "set `pause_until` to a time with a zone (2027-01-04T12:00:00Z), owner/repo#12, a GitHub issue or pull request URL, or `permanent` for no reminder";
// 12 hours: Ouroboros in #4042 on 2026-12-27, ask before the reported 13-hour delay; derived from the incident.
const DEFAULT_REVIEW_MS: u64 = 12 * 60 * 60_000;

enum End {
    Permanent,
    Time(u64),
    GitHub(String),
    Review(u64),
}

fn time(raw: &str) -> Option<u64> {
    if !raw.is_ascii() || raw.chars().any(char::is_control) {
        return None;
    }
    parse_iso8601_utc_ms(raw).ok()
}

fn end(until: &str) -> Option<End> {
    if until == "permanent" {
        Some(End::Permanent)
    } else if let Some(at) = time(until) {
        Some(End::Time(at))
    } else {
        notes::github_ref(until).map(End::GitHub)
    }
}

/// Only the originating copy chooses a default and requires a future deadline.
/// An already accepted pause can come due while travelling to a peer.
pub(super) fn changes(
    input: &Value,
    now_ms: Option<u64>,
) -> Result<Vec<(&'static str, String)>, String> {
    for key in ["pause_reason", "pause_until", "review_at"] {
        if input.get(key).is_some_and(|v| !v.is_string()) {
            return Err(format!("`{key}` must be a string"));
        }
    }
    let status = field(input, "status");
    let review = field(input, "review_at");
    if status != Some("paused") {
        if ["pause_reason", "pause_until", "review_at"]
            .iter()
            .any(|k| field(input, k).is_some())
        {
            return Err("pass `status: paused` with `pause_reason` and `pause_until`".into());
        }
        return Ok(if matches!(status, Some("active" | "cancelled")) {
            vec![
                ("pause_reason", String::new()),
                ("pause_until", String::new()),
                ("review_at", String::new()),
            ]
        } else {
            Vec::new()
        });
    }
    let reason = field(input, "pause_reason")
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or_else(|| format!("give a one-line `pause_reason` and {END_HELP}"))?;
    let until = field(input, "pause_until").ok_or(END_HELP)?;
    let review_at = match end(until).ok_or(END_HELP)? {
        End::Time(at) if now_ms.is_some_and(|now| at <= now) => {
            return Err(format!("`pause_until` must be in the future; {END_HELP}"));
        }
        End::GitHub(_) if review.is_none() => {
            let now = now_ms.ok_or("forwarded GitHub pause has no `review_at`")?;
            format_iso8601_utc(now.saturating_add(DEFAULT_REVIEW_MS))
        }
        End::GitHub(_) => review
            .filter(|s| time(s).is_some_and(|at| now_ms.is_none_or(|now| at > now)))
            .ok_or("`review_at` must be a future time with a zone, like 2027-01-04T12:00:00Z")?
            .to_string(),
        _ if review.is_some() => {
            return Err(
                "use `review_at` only when `pause_until` names a GitHub issue or pull request"
                    .into(),
            );
        }
        _ => String::new(),
    };
    Ok(vec![
        ("pause_reason", reason.into()),
        ("pause_until", until.into()),
        ("review_at", review_at),
    ])
}

struct Pause<'a> {
    reason: Option<&'a str>,
    until: Option<&'a str>,
    revision: Option<&'a str>,
    review_at: Option<&'a str>,
}

impl<'a> Pause<'a> {
    fn read(body: &'a Value) -> Option<Self> {
        let fm = &body["frontmatter"];
        extract_habit_status(body)
            .eq_ignore_ascii_case("paused")
            .then(|| Self {
                reason: field(fm, "pause_reason"),
                until: field(fm, "pause_until"),
                revision: field(fm, HABIT_STATUS_REVISION),
                review_at: field(fm, "review_at"),
            })
    }

    fn task_id(&self, id: &str) -> String {
        // Stable across reloads, edits to the rhythm and copies with different generations.
        let key = serde_json::json!([id, self.revision, self.reason, self.until, self.review_at])
            .to_string();
        format!("{PREFIX}{}", crate::sha256_hex(key.as_bytes()))
    }
}

pub(super) fn describe(body: &Value, out: &mut Value, whole: bool) {
    if let Some(pause) = Pause::read(body) {
        let reason = pause.reason.unwrap_or("not recorded");
        out["pause_reason"] = if whole {
            reason.into()
        } else {
            ouro_core::redact::hide_link_keys(reason).into()
        };
        out["pause_until"] = pause.until.unwrap_or("not recorded").into();
        if let Some(review_at) = pause.review_at {
            out["review_at"] = review_at.into();
        }
    }
}

/// Serialize tune_habit writers with cancellations and validate a review against the file
/// about to be edited, even if the daemon hasn't synced a replacement from disk yet.
pub(super) fn save(
    arc: &ArcStore,
    session: &str,
    forwarded: bool,
    habit: &str,
    path: &Path,
    before: Option<&str>,
    updated: &str,
) -> Result<(), String> {
    let session = if forwarded {
        super::copies::from_abroad(session).unwrap_or(session)
    } else {
        session
    };
    let question = session
        .strip_prefix("scheduled:")
        .filter(|id| id.starts_with(PREFIX));
    let conflict = || ArcError::Invalid {
        what: "habit edit",
        detail: format!(
            "`{habit}` changed or the review ended. Check `list_scheduled_tasks` before deciding again."
        ),
    };
    arc.transaction(|tx| {
        let on_disk = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(source) => {
                return Err(ArcError::Io {
                    path: path.into(),
                    source,
                });
            }
        };
        if on_disk.as_deref() != before {
            return Err(conflict());
        }
        if let Some(task) = question {
            let (fm, _) = before
                .and_then(ouro_mind::bundle::split_frontmatter)
                .ok_or_else(conflict)?;
            let body = serde_json::json!({"frontmatter":fm});
            let id = pause_id(task);
            if Pause::read(&body).is_none_or(|p| p.task_id(habit) != id)
                || resolve_habit_trust(&body) != Ok(Trust::Family)
                || (task != id && tx.get_record(KIND_SCHEDULED_TASKS, id)?.is_some())
            {
                return Err(conflict());
            }
            // Only the machine that asked holds the claim. Each peer still checks
            // that the answer applies to its current pause before accepting it.
            if !forwarded {
                let key = super::monitors::turn_key(arc, task);
                let token = REVIEWS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&key)
                    .cloned()
                    .ok_or_else(conflict)?;
                let saved = tx
                    .get_record(KIND_SCHEDULED_TASKS, task)?
                    .ok_or_else(conflict)?;
                if saved.body["status"] != "running" || saved.body["claim_token"] != token {
                    return Err(conflict());
                }
            }
        }
        std::fs::write(path, updated).map_err(|source| ArcError::Io {
            path: path.into(),
            source,
        })
    })
    .map_err(|e| e.to_string())
}

pub(super) fn current(
    arc: &ArcStore,
) -> ouro_arc::Result<impl Iterator<Item = (String, ouro_arc::Record)>> {
    Ok(arc.list(KIND_HABITS)?.into_iter().filter_map(|rec| {
        let id = Pause::read(&rec.body)?.task_id(&rec.id);
        Some((id, rec))
    }))
}

pub(super) fn pause_id(task: &str) -> &str {
    task.strip_suffix("-why").unwrap_or(task)
}

/// The habit whose pause `task` asks about, while it still has that pause.
pub(crate) fn asked_about(arc: &ArcStore, task: &str) -> ouro_arc::Result<Option<String>> {
    let id = pause_id(task);
    Ok(current(arc)?.find_map(|(key, rec)| (key == id).then_some(rec.id)))
}

pub(super) fn awaiting_file(task: &ScheduledTask) -> bool {
    task.id.starts_with(PREFIX) && task.status == "active" && !task.enabled
}

/// Recheck at delivery: another turn may have changed the pause or lowered the habit's trust.
pub(super) fn retire_if_stale(
    arc: &ArcStore,
    claimed: &mut ClaimedScheduledTask,
    has_copies: bool,
) -> ouro_arc::Result<bool> {
    let task = &claimed.task.id;
    let id = pause_id(task);
    let current = current(arc)?.find_map(|(key, rec)| (key == id).then_some(rec));
    // A cancellation or a new owner can get here between the claim and the worker starting.
    let Some(mut saved) = arc.get_scheduled_task(task)?.filter(|saved| {
        saved.body.status == "running"
            && saved.body.claim_token.as_deref() == Some(claimed.claim_token.as_str())
    }) else {
        return Ok(true);
    };
    if has_copies && current.is_none() {
        // A copied database can arrive before the file. Pause only this copy, leaving the
        // occurrence and any interrupted turn open. A completion would stop every copy.
        saved.body.status = "active".into();
        saved.body.enabled = false;
        saved.body.last_run_ms = claimed.previous_last_run_ms;
        saved.body.claim_token = None;
        saved.body.claimed_at_ms = None;
        arc.cas_update(
            KIND_SCHEDULED_TASKS,
            task,
            saved.generation,
            &serde_json::to_value(saved.body)?,
        )?;
        return Ok(true);
    }
    if let Some(rec) = current
        && (task == id || arc.get_scheduled_task(id)?.is_none())
    {
        let current_trust = resolve_habit_trust(&rec.body).map_err(|detail| ArcError::Invalid {
            what: "paused habit trust",
            detail,
        })?;
        let trust = current_trust.min(resolve_task_trust(&claimed.task));
        claimed.task.trust = Some(trust.as_str().into());
        let prompt = &mut claimed.task.prompt;
        // The scheduled turn is a different session. Keep the stored task whole for an explicit read by id.
        *prompt = ouro_core::redact::hide_link_keys(prompt);
        if trust < Trust::Family {
            prompt.push_str(
                " Only a Family turn can change this pause. Leave it paused for that decision.",
            );
        } else {
            if task == id {
                prompt.push_str(
                    " Only if it is safe to resume, use `tune_habit` with status `active`.",
                );
            }
            prompt.push_str(" To keep it paused, use `tune_habit` with status `paused`, `pause_reason` and a new `pause_until`. For a GitHub wait, set a new `review_at` or take the 12-hour default. Use `permanent` for no reminder.");
        }
        return Ok(false);
    }
    // A stepped turn can resume outside the scheduler once its task ends. Settle it first.
    for (key, _) in arc.cut_off_turns(&format!("scheduled:{task}"))? {
        arc.complete_turn(&key)?;
    }
    arc.complete_scheduled_task(task, &claimed.claim_token, "rested")?;
    Ok(true)
}

/// Only the exact same pause can make a question waiting for its file runnable again.
fn already_queued(arc: &ArcStore, id: &str, made: &mut bool) -> ouro_arc::Result<bool> {
    let Some(mut saved) = arc.get_scheduled_task(id)? else {
        return Ok(false);
    };
    if awaiting_file(&saved.body) {
        saved.body.enabled = true;
        arc.cas_update(
            KIND_SCHEDULED_TASKS,
            id,
            saved.generation,
            &serde_json::to_value(saved.body)?,
        )?;
        *made = true;
    }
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
    let mut made = false;
    let habits = arc.list(KIND_HABITS)?;
    for rec in &habits {
        let Some(pause) = Pause::read(&rec.body) else {
            continue;
        };
        let mut until = pause.until.and_then(end);
        // A time to look again is independent of access to GitHub or the polling interval.
        if matches!(until, Some(End::GitHub(_))) {
            match pause.review_at.and_then(time) {
                Some(at) if at <= now_ms => until = Some(End::Review(at)),
                Some(_) => {}
                None => until = Some(End::Review(now_ms)),
            }
        }
        match &until {
            Some(End::Permanent) => continue,
            Some(End::Time(at)) if *at > now_ms && pause.reason.is_some() => continue,
            _ => {}
        }
        let id = pause.task_id(&rec.id);
        if github.is_some() {
            let Some(End::GitHub(name)) = &until else {
                continue;
            };
            if arc.get_scheduled_task(&id)?.is_some() {
                continue;
            }
            refs.insert(name.clone());
        } else if already_queued(arc, &id, &mut made)?
            || (matches!(until, Some(End::GitHub(_))) && pause.reason.is_some())
        {
            continue;
        }
        pending.push((rec, pause, id, until));
    }
    let found = github
        .map(|lookup| notes::check_refs(&refs, lookup))
        .unwrap_or_default();
    for (rec, pause, mut id, until) in pending {
        let review = match until {
            Some(End::Review(at)) => {
                let until = pause.until.unwrap_or_default();
                let why = match pause.review_at.filter(|s| time(s).is_some()) {
                    Some(when) => format!("It is time ({when}) to review the wait for {until}."),
                    None => format!("The wait for {until} has no valid time to look again."),
                };
                Some((at, why))
            }
            Some(End::Time(at)) if at > now_ms => None,
            Some(End::Time(at)) => Some((
                at,
                format!("The pause reached {}.", pause.until.unwrap_or_default()),
            )),
            Some(End::GitHub(name)) => match found.get(&name) {
                Some(Ok(Some((how, at)))) => Some((*at, format!("{name} {how}."))),
                result => {
                    if let Some(Err(e)) = result {
                        errors.push(format!(
                            "cannot check the pause of `{}` on {name}: {e}",
                            rec.id
                        ));
                    }
                    if github.is_some() || pause.reason.is_some() {
                        continue;
                    }
                    None
                }
            },
            Some(End::Permanent) => continue,
            None if pause.until.is_some() => {
                errors.push(format!(
                    "cannot read the pause end of `{}`; {END_HELP}",
                    rec.id
                ));
                None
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
        let (at, prompt) = if let Some((at, why)) = review {
            let reason = pause.reason.unwrap_or("not recorded");
            (
                at,
                format!(
                    "Should you switch the habit `{habit}` back on? {why} Its recorded reason: {reason}\n\
                     It is still paused. Is that still needed, and who still wants it?"
                ),
            )
        } else {
            id.push_str("-why");
            if already_queued(arc, &id, &mut made)? {
                continue;
            }
            let until = pause.until.unwrap_or_default();
            let reason = pause.reason.unwrap_or("not recorded");
            (
                now_ms,
                format!(
                    "Habit `{habit}` is paused. Recorded end: {until}. Recorded reason: {reason}. Check why and when to look again."
                ),
            )
        };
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
    fn the_question_about_a_sealed_chats_habit_goes_only_there() {
        use crate::proprioception::seals::may_send;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("agent.json"),
            r#"{"sealed": {"bakery": ["imessage:kit"]}}"#,
        )
        .unwrap();
        let arc = ArcStore::open_bundle(root).unwrap();
        let origin = json!({"kind": "requested", "by": "Kit", "chat": "imessage:kit", "at_ms": 1});
        for (id, origin) in [("rye", origin), ("walk", json!({"kind": "self"}))] {
            let fm = json!({"title": id, "cadence": "1d", "status": "paused",
                "pause_reason": "short of rye", "pause_until": "2026-12-10T08:03:00Z",
                "habit_origin": origin.to_string()});
            let body = json!({"id": id, "frontmatter": fm, "body": "Look."});
            arc.put_record(KIND_HABITS, id, &body).unwrap();
        }
        let now = time("2026-12-10T08:03:00Z").unwrap() + 1;
        check(&arc, now, None, &mut Vec::new()).unwrap();
        for (habit, goes_out) in [("rye", false), ("walk", true)] {
            let rec = arc.get_record(KIND_HABITS, habit).unwrap().unwrap();
            let question = Pause::read(&rec.body).unwrap().task_id(habit);
            assert!(arc.get_scheduled_task(&question).unwrap().is_some());
            let asks = format!("scheduled:{question}");
            assert_eq!(may_send(&arc, root, &asks, "imessage", "kit"), Ok(()));
            let out = may_send(&arc, root, &asks, "imessage", "pia");
            assert_eq!(out.is_ok(), goes_out, "{habit}: {out:?}");
        }
    }

    #[test]
    fn a_forwarded_pause_keeps_its_original_deadline_and_only_its_own_answer() {
        use crate::heart::schedule_tools::ScheduleTools;
        use ouro_core::{ManualClock, ToolCall, ToolContext, ToolExecutor};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let arc = Arc::new(ArcStore::open_bundle(root).unwrap());
        let due = "2026-12-10T08:03:00Z";
        let now = time(due).unwrap() + 1;
        let tools = ScheduleTools::new(arc.clone(), Arc::new(ManualClock::new(now)))
            .with_bundle_root(root.to_path_buf());
        std::fs::create_dir_all(root.join("habits")).unwrap();
        let path = root.join("habits/walk.md");
        std::fs::write(&path, "---\r\nstatus: active\r\n---\r\nWalk.\r\n").unwrap();
        let forward = |session: &str, input: Value| {
            let ctx = ToolContext {
                session_id: session.into(),
                bundle_id: "review".into(),
                trust: Trust::Family,
                approved: true,
                subagent_depth: 0,
                action_key: Some("forward".into()),
                room_bytes: None,
            };
            let call = ToolCall {
                id: "forward".into(),
                name: "tune_habit".into(),
                input,
            };
            tools.execute(&call, &ctx)
        };
        let pause = json!({"id":"walk","status":"paused","pause_reason":"Hold","pause_until":"a/tool#12",
            "review_at":due,(HABIT_STATUS_REVISION):"00000000000000000001:aaaaaaaaaaaaaaaa"});
        assert!(!forward("cli", pause.clone()).is_error);
        assert!(!forward("cli", pause.clone()).is_error);
        assert!(check(&arc, now, None, &mut Vec::new()).unwrap());
        let task = arc.list_scheduled_tasks().unwrap().remove(0);
        assert_eq!(task.next_run_ms, time(due));
        let session = format!("scheduled:{}", task.id);
        let resume = json!({"id":"walk","status":"active",(HABIT_STATUS_REVISION):"00000000000000000002:bbbbbbbbbbbbbbbb"});
        assert!(!forward(&session, resume).is_error);
        assert!(forward("cli", pause).is_error);
        let file = std::fs::read_to_string(path).unwrap();
        assert!(
            file.contains("status: active\r\n") && !file.contains("pause_reason:"),
            "{file}"
        );
    }

    #[test]
    fn a_late_answer_cannot_resume_a_replacement_pause_or_act_on_a_lost_claim() {
        use crate::heart::schedule_tools::ScheduleTools;
        use ouro_core::{ManualClock, ToolCall, ToolContext, ToolExecutor};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let arc = Arc::new(ArcStore::open_bundle(root).unwrap());
        let tools = ScheduleTools::new(arc.clone(), Arc::new(ManualClock::new(100)))
            .with_bundle_root(root.to_path_buf());
        std::fs::create_dir_all(root.join("habits")).unwrap();
        let original = "---\nstatus: paused\n---\nWalk.\n";
        let path = root.join("habits/walk.md");
        std::fs::write(&path, original).unwrap();
        ouro_arc::sync_bundle_habits_dir(root, &arc).unwrap();
        assert!(check(&arc, 100, None, &mut Vec::new()).unwrap());
        let claim = |token| {
            arc.claim_due_scheduled_task(100, token, false, &[])
                .unwrap()
                .unwrap()
        };
        let first = claim("first");
        let ctx = ToolContext {
            bundle_id: "review".into(),
            session_id: format!("scheduled:{}", first.task.id),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        };
        let resume = ToolCall {
            id: "resume".into(),
            name: "tune_habit".into(),
            input: json!({"id":"walk","status":"active"}),
        };
        let review = Review::begin(&arc, &first).unwrap();
        let replacement =
            "---\nstatus: paused\npause_reason: Replaced\npause_until: permanent\n---\nWalk.\n";
        std::fs::write(&path, replacement).unwrap();
        let answer = tools.execute(&resume, &ctx);
        assert!(
            answer.is_error && answer.content.contains("list_scheduled_tasks"),
            "{answer:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);

        std::fs::write(&path, original).unwrap();
        assert!(arc.release_scheduled_task_claim(&first).unwrap());
        let next = claim("next");
        assert!(tools.execute(&resume, &ctx).is_error);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        drop(review);
        let _review = Review::begin(&arc, &next).unwrap();
        let answer = tools.execute(&resume, &ctx);
        assert!(!answer.is_error, "{answer:?}");
        let resumed = std::fs::read_to_string(&path).unwrap();
        let (fields, body) = ouro_mind::bundle::split_frontmatter(&resumed).unwrap();
        assert_eq!(fields["status"], "active");
        assert!(fields.contains_key(HABIT_STATUS_REVISION));
        assert_eq!(body.trim(), "Walk.");
    }

    #[test]
    fn a_worker_cannot_ask_after_its_claim_is_replaced_or_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        arc.put_record(KIND_HABITS, "walk", &json!({"status":"paused"}))
            .unwrap();
        assert!(check(&arc, 100, None, &mut Vec::new()).unwrap());
        let claim = |token| {
            arc.claim_due_scheduled_task(100, token, false, &[])
                .unwrap()
                .unwrap()
        };
        let mut first = claim("first");
        assert!(arc.release_scheduled_task_claim(&first).unwrap());
        let mut next = claim("next");
        assert!(retire_if_stale(&arc, &mut first, true).unwrap());
        assert_eq!(
            arc.get_scheduled_task(&next.task.id)
                .unwrap()
                .unwrap()
                .body
                .claim_token
                .as_deref(),
            Some("next")
        );
        arc.cancel_scheduled_task(&next.task.id).unwrap();
        assert!(retire_if_stale(&arc, &mut next, true).unwrap());
        assert_eq!(
            arc.get_scheduled_task(&next.task.id)
                .unwrap()
                .unwrap()
                .body
                .status,
            "cancelled"
        );
    }

    #[test]
    fn a_missing_reason_is_named_before_a_future_end_without_giving_a_guest_family_tools() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let mut body =
            json!({"status":"paused","frontmatter":{"pause_until":"2027-01-01T00:00:00Z"}});
        let generation = arc.put_record(KIND_HABITS, "walk", &body).unwrap();
        let mut errors = Vec::new();
        for now in [100, 200] {
            check(&arc, now, None, &mut errors).unwrap();
        }
        assert!(errors.is_empty());
        let tasks = arc.list_scheduled_tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].trust.as_deref(), Some("family"));
        body["frontmatter"]["trust"] = json!("stranger");
        arc.cas_update(KIND_HABITS, "walk", generation, &body)
            .unwrap();
        let mut claimed = arc
            .claim_due_scheduled_task(200, "test", false, &[])
            .unwrap()
            .unwrap();
        assert!(!retire_if_stale(&arc, &mut claimed, false).unwrap());
        assert_eq!(claimed.task.trust.as_deref(), Some("stranger"));
        assert!(claimed.task.prompt.contains("reason") && claimed.task.prompt.contains("Family"));
        assert!(!claimed.task.prompt.contains("status `active`"));
    }

    #[test]
    fn unexplained_pauses_are_named_once_even_if_the_end_cannot_be_checked() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        for (id, until) in [("unknown", "a/tool#5"), ("invalid", "someday")] {
            let body = json!({"status":"paused","frontmatter":{"pause_until":until, "review_at":"2027-01-01T00:00:00Z"}});
            arc.put_record(KIND_HABITS, id, &body).unwrap();
        }
        let lookup = |_: &str| Err("no access".to_string());
        let mut errors = Vec::new();
        for _ in 0..2 {
            check(&arc, 100, None, &mut errors).unwrap();
            check(&arc, 100, Some(&lookup), &mut errors).unwrap();
        }
        assert!(errors.iter().any(|e| e.contains("no access")));
        let tasks = arc.list_scheduled_tasks().unwrap();
        assert_eq!(tasks.len(), 2);
        for task in tasks {
            assert!(task.prompt.contains("reason") && !task.prompt.contains("closed"));
        }
    }

    #[test]
    fn an_open_issue_and_an_early_merge_each_ask_once_whichever_comes_first() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let due = "2026-12-10T08:03:00Z";
        let now = parse_iso8601_utc_ms(due).unwrap();
        for (habit, until) in [("walk", "a/tool#1"), ("shop", "a/tool#2")] {
            let body = json!({"status":"paused", "frontmatter":{
                "pause_reason":"Wait for repair", "pause_until":until, "review_at":due
            }});
            arc.put_record(KIND_HABITS, habit, &body).unwrap();
        }
        let mut errors = Vec::new();
        let open = |name: &str| Ok((name == "a/tool#2").then(|| ("merged".into(), now - 60_000)));
        check(&arc, now - 60_000, Some(&open), &mut errors).unwrap();
        let first = arc.list_scheduled_tasks().unwrap();
        assert_eq!(first.len(), 1);
        assert!(first[0].prompt.contains("a/tool#2 merged"));
        // A review time does not wait for the next GitHub poll.
        check(&arc, now, None, &mut errors).unwrap();
        let later = |_: &str| Ok(Some(("closed".into(), now + 1)));
        check(&arc, now + 1, Some(&later), &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        let tasks = arc.list_scheduled_tasks().unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[1].next_run_ms, Some(now));
        for part in ["walk", "a/tool#1", due, "who still wants"] {
            assert!(tasks[1].prompt.contains(part), "{:?}", tasks[1]);
        }
        assert!(!tasks[1].prompt.contains("a/tool#1 closed"));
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
            let body = json!({"status":"paused","frontmatter":{"pause_reason":"Hold", "pause_until":until, "review_at":"2027-01-01T00:00:00Z"}});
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
