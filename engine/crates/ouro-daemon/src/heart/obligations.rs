//! How promises keep themselves ([docs/design/obligations.md](../../../../../docs/design/obligations.md)).
//!
//! A promise is an `obligations` record, outward (to a friend) or inner (to myself), opened on
//! purpose with `track_promise`. It may name what keeps it ([`Keeper`], stored as `keptBy`): the
//! desk card or one-time scheduled task doing the work. Once such a task has delivered its message,
//! the sweep closes the promise with it as the evidence. A finished card shows only that the work
//! is done, not that the person knows. That promise, and one nothing is keeping ([`unkept`]), is on
//! every turn's now board, and so is any promise due within [`DUE_SOON_MS`], by its `dueAt`, else
//! [`DEFAULT_DUE_MS`] after it last changed. Only the agent ends one any other way, by saying how
//! it ended: no promise closes because time passed. A closed one is deleted
//! [`PRUNE_CLOSED_AFTER_MS`] after it closed, so the table never grows without bound.

use crate::heart::hand_off;
use ouro_arc::{
    ArcStore, Calendar, KIND_JOB_MONITORS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, day_from_ms,
    format_iso8601_utc, lifecycle_open, parse_iso8601_utc_ms, record_due, record_due_ms,
    record_time_ms,
};
use ouro_mind::{DeskKind, DeskRecord};
use serde_json::{Value, json};
use std::path::Path;

pub(crate) mod rows;
pub(crate) mod waits;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// A promise made without a due date is due this long after it last changed.
pub const DEFAULT_DUE_MS: u64 = 14 * DAY_MS;
/// A turn shows a promise something is keeping once it is due within this long.
pub const DUE_SOON_MS: u64 = 2 * DAY_MS;
/// A closed promise is deleted this long after it closed.
pub const PRUNE_CLOSED_AFTER_MS: u64 = 30 * DAY_MS;
/// The kinds that hold promises.
pub const PROMISE_KINDS: [&str; 2] = [KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER];

/// The status of an open promise to do what a person asked, kept in their own words. It is on
/// every turn's now board until it is closed, so it needs no date.
pub const ASKED: &str = "asked";

/// Only an explicit line in a work brief identifies a step. A card, a mention in
/// prose, and even the exact words of a step can all belong to several asks.
pub(crate) fn step_refs(brief: &str) -> impl Iterator<Item = &str> {
    brief.lines().filter_map(|line| {
        let key = line.trim().strip_prefix("Promise-Step: ")?;
        let (id, number) = key.rsplit_once('#')?;
        (!id.is_empty() && !id.contains(char::is_whitespace) && number.parse::<usize>().is_ok())
            .then_some(key)
    })
}

/// When a promise is due: its own due time, else [`DEFAULT_DUE_MS`] after `changed_ms`, its own
/// time. `None` when it has neither.
pub fn due_ms(due: Option<u64>, changed_ms: Option<u64>) -> Option<u64> {
    due.or_else(|| changed_ms.map(|t| t.saturating_add(DEFAULT_DUE_MS)))
}

/// Date-only deadlines expire at the following midnight; timestamps, including midnight ones,
/// remain instants. Reading an old promise never rewrites its precision.
pub(crate) struct Deadline {
    pub at_ms: u64,
    pub day: String,
    pub date_only: bool,
}

impl Deadline {
    pub fn overdue(&self, now_ms: u64) -> bool {
        if self.date_only {
            now_ms >= self.at_ms
        } else {
            now_ms > self.at_ms
        }
    }
}

pub(crate) fn deadline(body: &Value, owner_calendar: &Calendar) -> Option<Deadline> {
    let explicit = body["dueZone"]
        .as_str()
        .and_then(|zone| jiff::tz::TimeZone::get(zone).ok())
        .map(Calendar::new);
    let calendar = explicit.as_ref().unwrap_or(owner_calendar);
    let raw = record_due(body).and_then(Value::as_str).map(str::trim);
    // The second reader takes a clock time only as `HH:MM:SS`, and reads any other as midnight.
    let moment = raw.and_then(|raw| {
        parse_iso8601_utc_ms(raw).ok().or_else(|| {
            let clock = raw.len() >= 19 && matches!(raw.as_bytes()[10], b'T' | b't' | b' ');
            record_due_ms(body).filter(|_| clock)
        })
    });
    // Whatever else follows a date, as in `2026-06-09 5pm`, leaves it the day it names.
    if moment.is_none()
        && let Some((day, _)) = raw.and_then(|raw| raw.split_at_checked(10))
        && let Some(last_ms) = calendar.end(day)
    {
        return Some(Deadline {
            at_ms: last_ms.saturating_add(1),
            day: day.to_string(),
            date_only: true,
        });
    }
    let instant = moment.or_else(|| record_due_ms(body));
    let at_ms = due_ms(
        instant,
        record_time_ms(body).filter(|_| body["status"] != ASKED),
    )?;
    Some(Deadline {
        at_ms,
        day: calendar.day(at_ms),
        date_only: false,
    })
}

/// How a promise can end. The outcome is stored as the record's `status`.
pub(crate) const OUTCOMES: [&str; 4] = ["kept", "not_kept", "moot", "unknown"];

/// Closes an obligation body with `outcome`, one of [`OUTCOMES`], and `note` as its latest note.
pub(crate) fn close_obligation(
    obj: &mut serde_json::Map<String, Value>,
    now: &str,
    outcome: &str,
    note: Option<&str>,
) {
    obj.insert("status".into(), json!(outcome));
    obj.insert("closedAt".into(), json!(now));
    obj.insert("updatedAt".into(), json!(now));
    if let Some(note) = note {
        obj.insert("latestNote".into(), json!(note));
    }
}

/// A delivery for the whole ask is not proof of any individual step.
pub(crate) fn unfinished_ask(body: &Value) -> bool {
    body["status"] == ASKED
        && body["steps"]
            .as_array()
            .is_some_and(|steps| steps.iter().any(|s| s["done"].is_null()))
}

/// The steps of a promise that are not done.
pub(crate) fn steps_left(body: &Value) -> Vec<String> {
    let steps = body["steps"].as_array().map_or(&[][..], Vec::as_slice);
    let left = steps.iter().filter(|s| s["done"].is_null());
    left.filter_map(|s| s["step"].as_str().map(str::to_string))
        .collect()
}

/// How the work a promise names in `keptBy` stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Keeper {
    /// Its message was delivered; the evidence, in a few words.
    Told(String),
    /// The work is done, which tells nobody; the evidence, in a few words.
    Done(String),
    Working,
    /// It will never keep the promise, and why.
    Gone(String),
}

/// What a desk card's frontmatter gives for `name`, or nothing.
pub(crate) fn card_field(card: &str, name: &str) -> String {
    let lines = card.lines().skip(1).take_while(|l| l.trim_end() != "---");
    let value = lines
        .filter_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
        .next()
        .unwrap_or_default();
    value.trim().trim_matches(['\'', '"']).to_string()
}

/// Whether `id` is a card on one of the desks that was not cancelled.
pub(crate) fn is_card(arc: &ArcStore, bundle_root: &Path, id: &str) -> bool {
    id.contains('/') && !matches!(keeper(arc, bundle_root, id), Keeper::Gone(_))
}

/// First readable live card across all desks, then the archives in the same order.
fn read_card(bundle_root: &Path, id: &str) -> Result<(Option<String>, String), &'static str> {
    let plain = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    let (track, slug) = id
        .split_once('/')
        .filter(|(t, s)| plain(t) && plain(s))
        .ok_or("is not a desk card's track/slug")?;
    let desks = ouro_mind::bundle::desk_roots(bundle_root);
    let live = desks
        .iter()
        .map(|(name, desk)| (name, desk.join(track).join(slug)));
    let archived = desks.iter().flat_map(|(name, desk)| {
        let archived_track = desk.join("_archive").join(track);
        [
            (name, desk.join(track).join("_archive").join(slug)),
            (name, archived_track.join(slug)),
            (name, archived_track.join("_archive").join(slug)),
        ]
    });
    live.chain(archived)
        .find_map(|(name, dir)| {
            Some((
                name.clone(),
                std::fs::read_to_string(dir.join("task.md")).ok()?,
            ))
        })
        .ok_or("is not a card on any of my desks")
}

/// Reads `kept_by`: a desk card as `track/slug`, archived or not, or the id of a one-time scheduled
/// task. One that sends to a chat counts only once the message is delivered. One that only wakes the
/// agent can hold the promise until it runs, but its run never shows they were told.
pub(crate) fn keeper(arc: &ArcStore, bundle_root: &Path, kept_by: &str) -> Keeper {
    let gone = |why: &str| Keeper::Gone(format!("{kept_by} {why}"));
    if kept_by.contains('/') {
        let card = match read_card(bundle_root, kept_by) {
            Ok((_, card)) => card,
            Err(why) => return gone(why),
        };
        return match card_field(&card, "status").as_str() {
            "done" => Keeper::Done(format!(
                "card {kept_by} done, updated {}",
                card_field(&card, "updated")
            )),
            "cancelled" => gone("was cancelled"),
            _ => Keeper::Working,
        };
    }
    let Ok(Some(task)) = arc.get_scheduled_task(kept_by) else {
        return gone("is not a scheduled task");
    };
    if let Some(job) = hand_off::of(arc, kept_by) {
        // Its result comes back to the agent, who still has to give it to them.
        return match (task.body.status.as_str(), job.done) {
            ("cancelled", _) => gone("was cancelled"),
            (_, true) => gone("is over, so its result is yours to give"),
            _ => Keeper::Working,
        };
    }
    let task = task.body;
    if arc
        .get_record(KIND_JOB_MONITORS, kept_by)
        .ok()
        .flatten()
        .is_some()
    {
        return gone("watches a job and can wake more than once");
    }
    let ran = || task.last_run_ms.map(format_iso8601_utc).unwrap_or_default();
    match task.status.as_str() {
        // A run proves only that a turn ended, unless it had someone to reach.
        "completed" if task.target_sense.is_none() || task.target_conversation_id.is_none() => {
            Keeper::Done(format!(
                "scheduled task {kept_by} ran {}, which doesn't show they were told",
                ran()
            ))
        }
        "completed" => Keeper::Told(format!("scheduled task {kept_by} delivered, run {}", ran())),
        "rested" => gone("ran and chose to send nothing"),
        "active" | "running" if task.one_shot => Keeper::Working,
        "active" | "running" => gone("repeats, so it never completes"),
        other => gone(&format!("ended {other}")),
    }
}

/// Why the promise in `body` is the agent's to act on now, or `None` while something is set to
/// keep it.
pub(crate) fn unkept(arc: &ArcStore, bundle_root: &Path, body: &Value) -> Option<String> {
    match body["keptBy"].as_str() {
        None => Some("nothing is set to keep it".into()),
        Some(by) => match keeper(arc, bundle_root, by) {
            Keeper::Gone(why) => Some(format!("nothing is set to keep it now: {why}")),
            Keeper::Done(work) => {
                let steps = body["steps"].as_array().map_or(&[][..], Vec::as_slice);
                let next = if steps.iter().any(|s| s["done"].is_null()) {
                    "finish each step left and mark it with `step`"
                } else if body["origin"]["friendId"].is_string() {
                    "tell them if you haven't, then `close` it"
                } else {
                    "`close` it with how it ended"
                };
                Some(format!("{work}: {next}"))
            }
            Keeper::Told(_) | Keeper::Working => None,
        },
    }
}

/// What a promise says, whichever build wrote it.
pub(crate) fn title(body: &Value) -> Option<&str> {
    ["content", "delegatedContent", "title", "summary"]
        .iter()
        .find_map(|k| body[*k].as_str())
}

/// What one [`sweep`] changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Swept {
    /// One diary line for each promise closed because the task it named told them.
    pub kept: Vec<String>,
    /// Closed promises deleted.
    pub pruned: usize,
    /// Records moved here from the old `intentions` and `commitments` tables.
    pub folded: usize,
    /// Why those could not be moved. Nothing shows them until a later sweep moves them.
    pub fold_error: Option<String>,
    /// Old care records moved into the agent's page, `cares.md`.
    pub cares_moved: usize,
    /// Why those could not all be moved. A later sweep tries again.
    pub cares_error: Option<String>,
}

/// When a closed promise last changed: the latest of its close and change times, so one closed
/// by any path is kept a full [`PRUNE_CLOSED_AFTER_MS`].
fn closed_ms(body: &Value) -> Option<u64> {
    let at = |key: &str| match &body[key] {
        Value::String(s) => parse_iso8601_utc_ms(s).ok(),
        v => v.as_u64(),
    };
    [
        "closedAt",
        "fulfilledAt",
        "cancelledAt",
        "returnedAt",
        "updatedAt",
        "updatedAtMs",
    ]
    .into_iter()
    .filter_map(at)
    .chain(record_time_ms(body))
    .max()
}

/// Closes the promises in `arc` whose [`Keeper`] has told them, with a diary line under
/// `bundle_root` for each, and deletes the ones closed more than 30 days ago, as of `now_ms`.
/// Intentions and commitments from older builds become promises first, and care records become
/// lines of `cares.md`. A record that changed meanwhile, or a kind that cannot be read, is left for
/// the next sweep.
pub fn sweep(arc: &ArcStore, bundle_root: &Path, now_ms: u64) -> Swept {
    let now = format_iso8601_utc(now_ms);
    let mut swept = Swept::default();
    match arc.fold_old_promises() {
        Ok(folded) => swept.folded = folded,
        Err(e) => swept.fold_error = Some(e.to_string()),
    }
    (swept.cares_moved, swept.cares_error) = super::cares::move_to_page(arc, bundle_root, &now);
    for kind in PROMISE_KINDS {
        for record in arc.list(kind).unwrap_or_default() {
            if lifecycle_open(kind, &record.body) != Some(true) {
                // Until 2026-12-22 a cancelled or lapsed promise was stored as `fulfilled`.
                if record.body["status"] == "fulfilled" && !record.body["cancelledAt"].is_null() {
                    // The note may name the outcome: `cancelled: MOOT ...`, `cancelled: lapsed: ...`.
                    let note = record.body["latestNote"].as_str().unwrap_or_default();
                    let said = note
                        .trim_start_matches("cancelled: ")
                        .to_lowercase()
                        .replace('_', " ");
                    let outcome = if said.starts_with("moot") {
                        "moot"
                    } else if said.starts_with("lapsed:") || said.starts_with("not kept") {
                        "not_kept"
                    } else {
                        "unknown"
                    };
                    let mut body = record.body;
                    body["status"] = json!(outcome);
                    let _ = arc.cas_update(kind, &record.id, record.generation, &body);
                    continue;
                }
                if closed_ms(&record.body)
                    .is_some_and(|t| now_ms >= t.saturating_add(PRUNE_CLOSED_AFTER_MS))
                    && arc
                        .delete_record(kind, &record.id, record.generation)
                        .is_ok()
                {
                    swept.pruned += 1;
                }
                continue;
            }
            let mut body = record.body;
            if unfinished_ask(&body) {
                continue;
            }
            let Some(Keeper::Told(evidence)) = body["keptBy"]
                .as_str()
                .map(|by| keeper(arc, bundle_root, by))
            else {
                continue;
            };
            let promise = title(&body).unwrap_or_default().to_string();
            let Some(obj) = body.as_object_mut() else {
                continue;
            };
            close_obligation(obj, &now, "kept", Some(&evidence));
            if arc
                .cas_update(kind, &record.id, record.generation, &body)
                .is_ok()
            {
                let label = crate::friend_context::kind_label(kind);
                swept.kept.push(format!(
                    "- {now} closed kept promise [{label}:{}], {evidence}: {promise}",
                    record.id
                ));
            }
        }
    }
    if !swept.kept.is_empty() {
        // The closures are in the store either way; a diary that cannot be written only loses
        // the lines, which the records' `latestNote` also says.
        let _ = DeskRecord::new(bundle_root).append(
            DeskKind::Diary,
            &day_from_ms(now_ms),
            &swept.kept.join("\n"),
        );
    }
    swept
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// 2026-12-19T12:00:00Z.
    const NOW: u64 = 1_797_681_600_000;

    fn diary(root: &Path) -> String {
        std::fs::read_to_string(root.join("desk/_record/diary/2026-12-19.md")).unwrap_or_default()
    }

    #[test]
    fn time_never_closes_a_promise_and_a_long_closed_one_goes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let arc = ArcStore::open_bundle(root).unwrap();
        let put = |kind: &str, id: &str, body: Value| arc.put_record(kind, id, &body).unwrap();
        // Due 2026-12-11: more than a week ago.
        put(
            KIND_OBLIGATIONS,
            "overdue",
            json!({"content": "Send Sam the deck", "status": "pending", "dueAt": "2026-12-11"}),
        );
        // No date, last changed in April.
        put(
            KIND_OBLIGATIONS_INNER,
            "april",
            json!({"delegatedContent": "think about penguins", "status": "pending", "createdAt": "2026-04-25T02:00:00Z"}),
        );
        // No date and no time at all.
        put(
            KIND_OBLIGATIONS,
            "timeless",
            json!({"content": "?", "status": "pending"}),
        );
        put(KIND_OBLIGATIONS, "not-an-object", json!("pending"));
        // Closed 31 days ago, and closed yesterday.
        put(
            KIND_OBLIGATIONS,
            "old-closed",
            json!({"status": "fulfilled", "updatedAt": "2026-11-18T12:00:00Z"}),
        );
        put(
            KIND_OBLIGATIONS_INNER,
            "new-closed",
            json!({"status": "returned", "updatedAt": "2026-12-18T12:00:00Z"}),
        );
        // Made in April with a stale millisecond time, closed yesterday: kept, timed from its close.
        put(
            KIND_OBLIGATIONS,
            "closed-yesterday",
            json!({"status": "fulfilled", "createdAt": "2026-04-01T00:00:00Z", "updatedAtMs": 1_775_000_000_000_u64, "fulfilledAt": "2026-12-18T12:00:00Z"}),
        );

        // Closed by earlier builds, which stored every close as `fulfilled`.
        let old = |id: &str, note: &str| {
            put(
                KIND_OBLIGATIONS,
                id,
                json!({"status": "fulfilled", "cancelledAt": "2026-12-18T12:00:00Z", "latestNote": note}),
            );
        };
        old("old-cancel", "cancelled: Jordan booked it");
        old("old-moot", "cancelled: MOOT: Sam found it himself");
        old("old-unkept", "cancelled: not_kept: never sent");
        old(
            "old-lapse",
            "cancelled: lapsed: still open a week after it was due on 2026-12-01",
        );

        let swept = sweep(&arc, root, NOW);
        assert_eq!(swept.pruned, 1);
        let status = |id: &str| {
            arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap().body["status"].clone()
        };
        assert_eq!(status("old-cancel"), "unknown");
        assert_eq!(status("old-moot"), "moot");
        assert_eq!(status("old-unkept"), "not_kept");
        assert_eq!(status("old-lapse"), "not_kept");
        assert_eq!(status("closed-yesterday"), "fulfilled");
        for (kind, id, open) in [
            (KIND_OBLIGATIONS, "overdue", true),
            (KIND_OBLIGATIONS_INNER, "april", true),
            (KIND_OBLIGATIONS, "timeless", true),
            (KIND_OBLIGATIONS, "not-an-object", true),
            (KIND_OBLIGATIONS_INNER, "new-closed", false),
        ] {
            let body = arc.get_record(kind, id).unwrap().unwrap().body;
            assert_eq!(lifecycle_open(kind, &body), Some(open), "{id}");
        }
        assert!(
            arc.get_record(KIND_OBLIGATIONS, "old-closed")
                .unwrap()
                .is_none()
        );
        // A second sweep has nothing left to do. Years on, only the closed ones are gone.
        assert_eq!(sweep(&arc, root, NOW), Swept::default());
        assert_eq!(sweep(&arc, root, NOW + 1000 * DAY_MS).pruned, 6);
        assert_eq!(arc.list(KIND_OBLIGATIONS).unwrap().len(), 3);
        assert_eq!(arc.list(KIND_OBLIGATIONS_INNER).unwrap().len(), 1);
        assert_eq!(diary(root), "", "nothing closed by itself");
    }

    #[test]
    fn old_promises_that_cannot_be_moved_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        rusqlite::Connection::open(ouro_arc::bundle_db_path(dir.path()))
            .unwrap()
            .execute_batch("DROP TABLE intentions")
            .unwrap();
        let error = sweep(&arc, dir.path(), NOW).fold_error.unwrap();
        assert!(error.contains("intentions"), "{error}");
    }

    fn card(dir: std::path::PathBuf, status: &str) {
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!(
            "---\ntitle: x\nstatus: {status}\nupdated: '2026-12-18T09:00:00Z'\n---\nstatus: done\n"
        );
        std::fs::write(dir.join("task.md"), text).unwrap();
    }

    #[test]
    fn a_live_card_on_either_desk_prevents_a_false_done_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let arc = ArcStore::open_bundle(root).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({"desks": {"other": root.join("other")}}).to_string(),
        )
        .unwrap();

        for (id, archive, live_desk) in [
            ("site/launch", "desk/site/_archive/launch", "other"),
            ("site/review", "other/site/_archive/review", "desk"),
            ("old/art", "desk/_archive/old/art", "other"),
            ("old/copy", "desk/_archive/old/_archive/copy", "other"),
        ] {
            card(root.join(archive), "done");
            assert!(matches!(keeper(&arc, root, id), Keeper::Done(_)), "{id}");
            card(root.join(live_desk).join(id), "validating");
            let body = json!({"keptBy": id, "origin": {"friendId": "friend-sam"}});
            assert_eq!(unkept(&arc, root, &body), None, "{id}");
        }
    }

    #[test]
    fn a_promise_closes_once_its_task_has_told_them_and_a_done_card_puts_it_on_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let (root, home_desk) = (dir.path().join("a.ouro"), dir.path().join("desk"));
        let arc = ArcStore::open_bundle(&root).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({"desks": {"ari": home_desk}}).to_string(),
        )
        .unwrap();
        card(root.join("desk/site/launch"), "done");
        card(home_desk.join("site/launch"), "validating");
        card(home_desk.join("site/_archive/art"), "done");
        card(root.join("desk/_archive/old/_archive/gone"), "cancelled");
        card(home_desk.join("old/_archive/gone"), "done");
        card(home_desk.join("site/busy"), "processing");
        let task = |id: &str, status: &str, one_shot: bool| {
            let mut task = json!({"id": id, "title": id, "prompt": id, "schedule": "1h",
                "enabled": true, "one_shot": one_shot, "status": status, "last_run_ms": NOW,
                "target_sense": "imessage", "target_conversation_id": "any;-;jordan"});
            task["next_run_ms"] = Value::Null;
            if id.starts_with("task-quiet") {
                task["target_sense"] = Value::Null;
                task["target_conversation_id"] = Value::Null;
            }
            arc.put_record("scheduled_tasks", id, &task).unwrap();
        };
        task("task-sent", "completed", true);
        task("task-waiting", "active", true);
        task("task-quiet", "completed", true);
        task("task-quiet-waiting", "active", true);
        task("task-quiet-poll", "active", false);
        task("task-watch", "completed", true);
        arc.put_record(KIND_JOB_MONITORS, "task-watch", &json!({}))
            .unwrap();
        task("task-dead", "failed", true);
        task("task-rested", "rested", true);
        task("task-poll", "active", false);
        for (id, by) in [
            ("p1", "site/launch"),
            ("p2", "site/art"),
            ("p3", "task-sent"),
            ("busy", "site/busy"),
            ("waiting", "task-waiting"),
            ("cancelled", "old/gone"),
            ("dead", "task-dead"),
            ("rested", "task-rested"),
            ("poll", "task-poll"),
            ("quiet", "task-quiet"),
            ("quiet-waiting", "task-quiet-waiting"),
            ("quiet-poll", "task-quiet-poll"),
            ("watch", "task-watch"),
            ("missing", "site/nope"),
            ("no-task", "task-nope"),
            ("escape", "../site"),
        ] {
            let body =
                json!({"content": id, "status": "pending", "dueAt": "2026-12-30", "keptBy": by});
            arc.put_record(KIND_OBLIGATIONS, id, &body).unwrap();
        }
        let swept = sweep(&arc, &root, NOW);
        assert_eq!(
            swept.kept,
            [
                "- 2026-12-19T12:00:00Z closed kept promise [obligation:p3], scheduled task task-sent delivered, run 2026-12-19T12:00:00Z: p3",
            ]
        );
        assert_eq!(diary(&root), format!("{}\n", swept.kept.join("\n")));
        let body = |id: &str| arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap().body;
        assert_eq!(body("p3")["status"], "kept");
        assert_eq!(
            body("p3")["latestNote"],
            "scheduled task task-sent delivered, run 2026-12-19T12:00:00Z"
        );
        for (id, card) in [("p1", "site/launch"), ("p2", "site/art")] {
            assert_eq!(body(id)["status"], "pending", "{id}");
            let why = format!(
                "card {card} done, updated 2026-12-18T09:00:00Z: tell them if you haven't, then `close` it"
            );
            let mut body = body(id);
            assert!(
                unkept(&arc, &root, &body)
                    .unwrap()
                    .ends_with("how it ended")
            );
            body["origin"] = json!({"friendId": "friend-sam"});
            assert_eq!(unkept(&arc, &root, &body), Some(why), "{id}");
            // An ask's steps come first: the card's work was not all of it.
            body["steps"] = json!([{"step": "a", "done": "did"}, {"step": "b", "done": null}]);
            assert!(
                unkept(&arc, &root, &body)
                    .unwrap()
                    .contains("each step left")
            );
        }
        for (id, why) in [
            ("busy", None),
            ("waiting", None),
            ("cancelled", Some("old/gone was cancelled")),
            ("dead", Some("task-dead ended failed")),
            ("rested", Some("task-rested ran and chose to send nothing")),
            ("poll", Some("task-poll repeats, so it never completes")),
            ("quiet-waiting", None),
            (
                "quiet-poll",
                Some("task-quiet-poll repeats, so it never completes"),
            ),
            (
                "watch",
                Some("task-watch watches a job and can wake more than once"),
            ),
            (
                "missing",
                Some("site/nope is not a card on any of my desks"),
            ),
            ("no-task", Some("task-nope is not a scheduled task")),
            ("escape", Some("../site is not a desk card's track/slug")),
        ] {
            assert_eq!(body(id)["status"], "pending", "{id}");
            assert_eq!(
                unkept(&arc, &root, &body(id)),
                why.map(|w| format!("nothing is set to keep it now: {w}")),
                "{id}"
            );
        }
        // A reminder that only wakes the agent doesn't show whether its turn told them.
        let mut quiet = body("quiet");
        assert_eq!(quiet["status"], "pending");
        quiet["origin"] = json!({"friendId": "friend-sam"});
        assert_eq!(
            unkept(&arc, &root, &quiet).as_deref(),
            Some(
                "scheduled task task-quiet ran 2026-12-19T12:00:00Z, which doesn't show they were told: tell them if you haven't, then `close` it"
            )
        );
        assert_eq!(
            unkept(&arc, &root, &json!({})).as_deref(),
            Some("nothing is set to keep it")
        );
        assert_eq!(sweep(&arc, &root, NOW), Swept::default());
    }

    #[test]
    fn due_is_the_written_date_else_fourteen_days_after_the_last_change() {
        assert_eq!(due_ms(Some(5), Some(1)), Some(5));
        assert_eq!(due_ms(None, Some(1)), Some(1 + DEFAULT_DUE_MS));
        assert_eq!(due_ms(None, None), None);
    }

    #[test]
    fn a_stored_date_is_a_day_whatever_words_follow_it_and_always_has_a_deadline() {
        let calendar = Calendar::new(jiff::tz::TimeZone::get("America/Los_Angeles").unwrap());
        let read = |raw: &str| deadline(&json!({"dueAt": raw, "status": "pending"}), &calendar);
        let midnight = parse_iso8601_utc_ms("2026-06-10T07:00:00Z").unwrap();
        for raw in [
            "2026-06-09",
            "2026-06-09 EOD",
            "2026-06-09 5pm",
            "2026-06-09 17:00",
            "2026-06-09 by the end of the day",
            "2026-06-09 dinner-🎉",
            "2026-06-09 +1€",
        ] {
            let due = read(raw).unwrap();
            assert_eq!((due.day.as_str(), due.at_ms), ("2026-06-09", midnight));
        }
        let moment = read("2026-06-09 18:00:00").unwrap();
        assert!(!moment.date_only);
        assert_eq!(
            Some(moment.at_ms),
            parse_iso8601_utc_ms("2026-06-09T18:00:00Z").ok()
        );
        // The calendar has no day after this one.
        assert!(!read("9999-12-31").unwrap().overdue(midnight));
    }

    #[test]
    fn accepted_exact_spellings_and_numeric_milliseconds_keep_their_instant() {
        let calendar = Calendar::new(jiff::tz::TimeZone::get("America/Los_Angeles").unwrap());
        for (raw, utc) in [
            ("2026-06-09T18:00Z", "2026-06-09T18:00:00Z"),
            ("2026-06-10T02:00+09:00", "2026-06-09T17:00:00Z"),
            ("2026-06-09T18:00-07:00", "2026-06-10T01:00:00Z"),
            ("2026-06-09T18:00:00.789Z", "2026-06-09T18:00:00.789Z"),
        ] {
            let at = parse_iso8601_utc_ms(utc).unwrap();
            for value in [json!(raw), json!(at)] {
                let due = deadline(&json!({"dueAt":value,"status":"pending"}), &calendar).unwrap();
                assert_eq!(due.at_ms, at, "{raw}");
                assert_eq!(due.day, calendar.day(at));
                assert!(!due.date_only);
                assert!(!due.overdue(at));
                assert!(due.overdue(at + 1));
            }
        }
    }
}
