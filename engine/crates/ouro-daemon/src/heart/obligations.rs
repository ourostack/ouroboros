//! How promises keep themselves ([docs/design/obligations.md](../../../../../docs/design/obligations.md)).
//!
//! A promise is an `obligations` record, outward or inner, opened on purpose with
//! `track_promise`. Every promise is due: by its `dueAt`, else [`DEFAULT_DUE_MS`] after it last
//! changed. A turn shows it once it is due within [`DUE_SOON_MS`]. One still open
//! [`LAPSE_AFTER_DUE_MS`] past due closes itself, with one diary line, and a closed one is
//! deleted [`PRUNE_CLOSED_AFTER_MS`] after it closed, so the table never grows without bound.
//!
//! A promise may name what keeps it ([`Keeper`], stored as `keptBy`): the desk card or one-time
//! scheduled task doing the work. Once that is done, the sweep closes the promise with it as the
//! evidence.
//!
//! No tool writes `intentions` any more, so the sweep closes any still open as `lapsed`, with
//! one diary line for them all: nothing could ever close them otherwise.

use ouro_arc::{
    ArcStore, KIND_INTENTIONS, KIND_JOB_MONITORS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER,
    day_from_ms, format_iso8601_utc, lifecycle_open, parse_iso8601_utc_ms, record_due_ms,
    record_time_ms,
};
use ouro_mind::{DeskKind, DeskRecord};
use serde_json::{Value, json};
use std::path::Path;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// A promise made without a due date is due this long after it last changed.
pub const DEFAULT_DUE_MS: u64 = 14 * DAY_MS;
/// A turn shows a promise once it is due within this long, and every overdue one.
pub const DUE_SOON_MS: u64 = 2 * DAY_MS;
/// A promise still open this long after it was due closes itself.
pub const LAPSE_AFTER_DUE_MS: u64 = 7 * DAY_MS;
/// A closed promise is deleted this long after it closed.
pub const PRUNE_CLOSED_AFTER_MS: u64 = 30 * DAY_MS;
/// The kinds that hold promises.
pub const PROMISE_KINDS: [&str; 2] = [KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER];

/// The status of an open promise to do what a person asked, kept in their own words. It is on
/// every turn's now board until it is closed, so it needs no date, and it never lapses.
pub const ASKED: &str = "asked";

/// When a promise is due: its own due time, else [`DEFAULT_DUE_MS`] after `changed_ms`, its own
/// time. `None` when it has neither.
pub fn due_ms(due: Option<u64>, changed_ms: Option<u64>) -> Option<u64> {
    due.or_else(|| changed_ms.map(|t| t.saturating_add(DEFAULT_DUE_MS)))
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

/// How the work a promise names in `keptBy` stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Keeper {
    /// It is done; the evidence, in a few words.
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

/// Reads `kept_by`: a desk card as `track/slug`, archived or not, or the id of a scheduled task
/// that sends to a chat, whose run counts only once the message is delivered.
pub(crate) fn keeper(arc: &ArcStore, bundle_root: &Path, kept_by: &str) -> Keeper {
    let gone = |why: &str| Keeper::Gone(format!("{kept_by} {why}"));
    if let Some((track, slug)) = kept_by.split_once('/') {
        let plain = |s: &str| {
            s.starts_with(|c: char| c.is_ascii_alphanumeric())
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        if !plain(track) || !plain(slug) {
            return gone("is not a desk card's track/slug");
        }
        let card = ouro_mind::bundle::desk_roots(bundle_root)
            .iter()
            .flat_map(|(_, desk)| [desk.join(track), desk.join("_archive").join(track)])
            .flat_map(|track| [track.join(slug), track.join("_archive").join(slug)])
            .find_map(|dir| std::fs::read_to_string(dir.join("task.md")).ok());
        let Some(card) = card else {
            return gone("is not a card on any of my desks");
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
    let task = task.body;
    // A run proves only that a turn ended, unless it had someone to reach.
    if task.target_sense.is_none() || task.target_conversation_id.is_none() {
        return gone("sends to no one, so its run proves nothing");
    }
    if arc
        .get_record(KIND_JOB_MONITORS, kept_by)
        .ok()
        .flatten()
        .is_some()
    {
        return gone("watches a job and can wake more than once");
    }
    match task.status.as_str() {
        "completed" => Keeper::Done(format!(
            "scheduled task {kept_by} delivered, run {}",
            task.last_run_ms.map(format_iso8601_utc).unwrap_or_default()
        )),
        "active" | "running" if task.one_shot => Keeper::Working,
        "active" | "running" => gone("repeats, so it never completes"),
        other => gone(&format!("ended {other}")),
    }
}

/// Why nothing is set to keep the promise in `body`, or `None` while something is.
pub(crate) fn unkept(arc: &ArcStore, bundle_root: &Path, body: &Value) -> Option<String> {
    match body["keptBy"].as_str() {
        None => Some("nothing is set to keep it".into()),
        Some(by) => match keeper(arc, bundle_root, by) {
            Keeper::Gone(why) => Some(format!("nothing is set to keep it now: {why}")),
            _ => None,
        },
    }
}

/// What one [`sweep`] changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Swept {
    /// One diary line for each promise closed because the work it named is done.
    pub kept: Vec<String>,
    /// One diary line for each promise that closed itself.
    pub lapsed: Vec<String>,
    /// Closed promises deleted.
    pub pruned: usize,
    /// Open intentions closed as `lapsed`.
    pub intentions_lapsed: usize,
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

/// Closes the promises in `arc` whose [`Keeper`] is done and those still open a week past due, and
/// deletes the ones closed more than 30 days ago, as of `now_ms`, and appends a diary line under
/// `bundle_root` for each one closed.
/// An open promise with no time of its own is given a due date 14 days from now. A record that
/// changed meanwhile, or a kind that cannot be read, is left for the next sweep.
pub fn sweep(arc: &ArcStore, bundle_root: &Path, now_ms: u64) -> Swept {
    let now = format_iso8601_utc(now_ms);
    let mut swept = Swept::default();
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
            let label = if kind == KIND_OBLIGATIONS {
                "obligation"
            } else {
                "inner-obligation"
            };
            let promise = record.body["content"]
                .as_str()
                .or_else(|| record.body["delegatedContent"].as_str())
                .unwrap_or_default()
                .to_string();
            let asked = record.body["status"] == ASKED;
            let due = due_ms(record_due_ms(&record.body), record_time_ms(&record.body));
            let mut body = record.body;
            let by = body["keptBy"]
                .as_str()
                .map(|by| keeper(arc, bundle_root, by));
            let Some(obj) = body.as_object_mut() else {
                continue;
            };
            if let Some(Keeper::Done(evidence)) = by {
                close_obligation(obj, &now, "kept", Some(&evidence));
                if arc
                    .cas_update(kind, &record.id, record.generation, &body)
                    .is_ok()
                {
                    swept.kept.push(format!(
                        "- {now} closed kept promise [{label}:{}], {evidence}: {promise}",
                        record.id
                    ));
                }
                continue;
            }
            if asked {
                continue;
            }
            let Some(due) = due else {
                obj.insert(
                    "dueAt".into(),
                    json!(format_iso8601_utc(now_ms + DEFAULT_DUE_MS)),
                );
                let _ = arc.cas_update(kind, &record.id, record.generation, &body);
                continue;
            };
            if now_ms < due.saturating_add(LAPSE_AFTER_DUE_MS) {
                continue;
            }
            let day = day_from_ms(due);
            let note = format!("lapsed: still open a week after it was due on {day}");
            close_obligation(obj, &now, "not_kept", Some(&note));
            if arc
                .cas_update(kind, &record.id, record.generation, &body)
                .is_ok()
            {
                swept.lapsed.push(format!(
                    "- {now} closed unkept promise [{label}:{}], due {day}: {promise}",
                    record.id
                ));
            }
        }
    }
    for record in arc.list(KIND_INTENTIONS).unwrap_or_default() {
        if lifecycle_open(KIND_INTENTIONS, &record.body) != Some(true) {
            continue;
        }
        let mut body = record.body;
        let Some(obj) = body.as_object_mut() else {
            continue;
        };
        obj.insert("status".into(), json!("lapsed"));
        obj.insert("updatedAt".into(), json!(now));
        obj.insert(
            "latestNote".into(),
            json!("lapsed: no tool updates intentions; promises are kept with track_promise"),
        );
        if arc
            .cas_update(KIND_INTENTIONS, &record.id, record.generation, &body)
            .is_ok()
        {
            swept.intentions_lapsed += 1;
        }
    }
    let mut lines = [swept.kept.clone(), swept.lapsed.clone()].concat();
    if swept.intentions_lapsed > 0 {
        lines.push(format!(
            "- {now} closed {} open intention(s) as lapsed: no tool updates intentions any more, \
             and promises are kept with track_promise",
            swept.intentions_lapsed
        ));
    }
    if !lines.is_empty() {
        // The closures are in the store either way; a diary that cannot be written only loses
        // the lines, which the records' `latestNote` also says.
        let _ = DeskRecord::new(bundle_root).append(
            DeskKind::Diary,
            &day_from_ms(now_ms),
            &lines.join("\n"),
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
    fn open_intentions_lapse_once_with_one_diary_line_and_closed_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let arc = ArcStore::open_bundle(root).unwrap();
        let put = |id: &str, status: &str| {
            arc.put_record(KIND_INTENTIONS, id, &json!({"title": id, "status": status}))
                .unwrap();
        };
        put("int-a", "active");
        put("int-b", "open");
        put("int-gone", "dismissed");
        let swept = sweep(&arc, root, NOW);
        assert_eq!(swept.intentions_lapsed, 2);
        let status = |id: &str| arc.get_record(KIND_INTENTIONS, id).unwrap().unwrap().body;
        assert_eq!(status("int-a")["status"], "lapsed");
        assert!(
            status("int-a")["latestNote"]
                .as_str()
                .unwrap()
                .contains("track_promise")
        );
        assert_eq!(status("int-gone")["status"], "dismissed");
        assert_eq!(
            lifecycle_open(KIND_INTENTIONS, &status("int-b")),
            Some(false)
        );
        let diary = diary(root);
        assert!(
            diary.contains("closed 2 open intention(s) as lapsed"),
            "{diary}"
        );
        // Nothing is left to close: a second sweep writes nothing.
        assert_eq!(sweep(&arc, root, NOW).intentions_lapsed, 0);
        assert_eq!(diary.matches("intention(s)").count(), 1);
    }

    #[test]
    fn a_promise_a_week_past_due_closes_itself_with_a_diary_line_and_a_long_closed_one_goes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let arc = ArcStore::open_bundle(root).unwrap();
        let put = |kind: &str, id: &str, body: Value| arc.put_record(kind, id, &body).unwrap();
        // Due 2026-12-11: more than a week ago.
        put(
            KIND_OBLIGATIONS,
            "lapsed",
            json!({"content": "Send Sam the deck", "status": "pending", "dueAt": "2026-12-11"}),
        );
        // Due 2026-12-13: overdue, but not yet by a week.
        put(
            KIND_OBLIGATIONS,
            "overdue",
            json!({"content": "Call Sam", "status": "pending", "dueAt": "2026-12-13"}),
        );
        // No date, last changed in April: due 14 days later, long gone.
        put(
            KIND_OBLIGATIONS_INNER,
            "april",
            json!({"delegatedContent": "think about penguins", "status": "pending", "createdAt": "2026-04-25T02:00:00Z"}),
        );
        // No date and no time at all: given one 14 days out.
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
        assert_eq!(
            swept.lapsed,
            [
                "- 2026-12-19T12:00:00Z closed unkept promise [obligation:lapsed], due 2026-12-11: Send Sam the deck",
                "- 2026-12-19T12:00:00Z closed unkept promise [inner-obligation:april], due 2026-05-09: think about penguins",
            ]
        );
        assert_eq!(diary(root), format!("{}\n", swept.lapsed.join("\n")));
        let lapsed = arc
            .get_record(KIND_OBLIGATIONS, "lapsed")
            .unwrap()
            .unwrap()
            .body;
        assert_eq!(lifecycle_open(KIND_OBLIGATIONS, &lapsed), Some(false));
        assert_eq!(lapsed["status"], "not_kept");
        assert_eq!(lapsed["closedAt"], "2026-12-19T12:00:00Z");
        assert_eq!(
            lapsed["latestNote"],
            "lapsed: still open a week after it was due on 2026-12-11"
        );
        for (kind, id) in [
            (KIND_OBLIGATIONS, "overdue"),
            (KIND_OBLIGATIONS, "timeless"),
            (KIND_OBLIGATIONS_INNER, "new-closed"),
            (KIND_OBLIGATIONS, "closed-yesterday"),
            (KIND_OBLIGATIONS, "not-an-object"),
        ] {
            assert!(arc.get_record(kind, id).unwrap().is_some(), "{id}");
        }
        assert!(
            arc.get_record(KIND_OBLIGATIONS, "old-closed")
                .unwrap()
                .is_none()
        );
        let overdue = arc
            .get_record(KIND_OBLIGATIONS, "overdue")
            .unwrap()
            .unwrap()
            .body;
        assert_eq!(overdue["status"], "pending");
        let timeless = arc
            .get_record(KIND_OBLIGATIONS, "timeless")
            .unwrap()
            .unwrap()
            .body;
        assert_eq!(timeless["dueAt"], format_iso8601_utc(NOW + DEFAULT_DUE_MS));

        // A second sweep has nothing left to do, and writes no diary line.
        assert_eq!(sweep(&arc, root, NOW), Swept::default());
        assert_eq!(diary(root).lines().count(), 2);
        // The lapsed one goes 30 days after it closed, with the rest closed by then.
        let later = sweep(&arc, root, NOW + PRUNE_CLOSED_AFTER_MS);
        assert!(
            arc.get_record(KIND_OBLIGATIONS, "lapsed")
                .unwrap()
                .is_none()
        );
        assert_eq!(later.pruned, 8, "{later:?}");
        assert_eq!(
            later.lapsed.len(),
            2,
            "the overdue and the timeless one lapsed by then: {later:?}"
        );
    }

    #[test]
    fn a_promise_closes_with_evidence_once_its_card_or_task_is_done_and_no_sooner() {
        let dir = tempfile::tempdir().unwrap();
        let (root, home_desk) = (dir.path().join("a.ouro"), dir.path().join("desk"));
        let arc = ArcStore::open_bundle(&root).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({"desks": {"ari": home_desk}}).to_string(),
        )
        .unwrap();
        let card = |dir: std::path::PathBuf, status: &str| {
            std::fs::create_dir_all(&dir).unwrap();
            let text = format!(
                "---\ntitle: x\nstatus: {status}\nupdated: '2026-12-18T09:00:00Z'\n---\nstatus: done\n"
            );
            std::fs::write(dir.join("task.md"), text).unwrap();
        };
        card(root.join("desk/site/launch"), "done");
        card(home_desk.join("site/_archive/art"), "done");
        card(home_desk.join("_archive/old/_archive/gone"), "cancelled");
        card(home_desk.join("site/busy"), "processing");
        let task = |id: &str, status: &str, one_shot: bool| {
            let mut task = json!({"id": id, "title": id, "prompt": id, "schedule": "1h",
                "enabled": true, "one_shot": one_shot, "status": status, "last_run_ms": NOW,
                "target_sense": "imessage", "target_conversation_id": "any;-;jordan"});
            task["next_run_ms"] = Value::Null;
            if id == "task-quiet" {
                task["target_conversation_id"] = Value::Null;
            }
            arc.put_record("scheduled_tasks", id, &task).unwrap();
        };
        task("task-sent", "completed", true);
        task("task-waiting", "active", true);
        task("task-quiet", "completed", true);
        task("task-watch", "completed", true);
        arc.put_record(KIND_JOB_MONITORS, "task-watch", &json!({}))
            .unwrap();
        task("task-dead", "failed", true);
        task("task-poll", "active", false);
        for (id, by) in [
            ("p1", "site/launch"),
            ("p2", "site/art"),
            ("p3", "task-sent"),
            ("busy", "site/busy"),
            ("waiting", "task-waiting"),
            ("cancelled", "old/gone"),
            ("dead", "task-dead"),
            ("poll", "task-poll"),
            ("quiet", "task-quiet"),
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
                "- 2026-12-19T12:00:00Z closed kept promise [obligation:p1], card site/launch done, updated 2026-12-18T09:00:00Z: p1",
                "- 2026-12-19T12:00:00Z closed kept promise [obligation:p2], card site/art done, updated 2026-12-18T09:00:00Z: p2",
                "- 2026-12-19T12:00:00Z closed kept promise [obligation:p3], scheduled task task-sent delivered, run 2026-12-19T12:00:00Z: p3",
            ]
        );
        assert_eq!(diary(&root), format!("{}\n", swept.kept.join("\n")));
        let body = |id: &str| arc.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap().body;
        assert_eq!(body("p2")["status"], "kept");
        assert_eq!(
            body("p2")["latestNote"],
            "card site/art done, updated 2026-12-18T09:00:00Z"
        );
        for (id, why) in [
            ("busy", None),
            ("waiting", None),
            ("cancelled", Some("old/gone was cancelled")),
            ("dead", Some("task-dead ended failed")),
            ("poll", Some("task-poll repeats, so it never completes")),
            (
                "quiet",
                Some("task-quiet sends to no one, so its run proves nothing"),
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
}
