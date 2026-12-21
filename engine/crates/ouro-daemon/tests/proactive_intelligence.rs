//! Quiet hours, driven by a manual clock.
//!
//! While the owner's quiet hours last, a due task that can wait is held until they end and runs
//! the moment they do, while a reminder that can't wait goes off on time.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{ScheduledTask, parse_iso8601_utc_ms};
use ouro_core::telemetry::TelemetryEvent;
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream, Role,
    Trust,
};
use ouro_daemon::heart::scheduler::{KIND_TASK_URGENCY, QuietHours, TaskUrgency};
use ouro_daemon::{BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const SAM_PHONE: &str = "+15550100001";

fn at(iso: &str) -> u64 {
    parse_iso8601_utc_ms(iso).unwrap()
}

/// Moves `clock` forward to `to_ms`.
fn advance_to(clock: &ManualClock, to_ms: u64) {
    let now = clock.now_ms();
    assert!(to_ms >= now, "the clock only moves forward");
    clock.advance(to_ms - now);
}

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A synthetic-model bundle in which Sam Rivera, family, writes from an iMessage handle.
fn make_bundle(dir: &Path, extra_agent: Value) -> PathBuf {
    let root = dir.join("quiet.ouro");
    let mut cfg = json!({
        "name": "quiet",
        "outward": {"provider": "synthetic", "model": "synthetic-outward"},
        "inner": {"provider": "synthetic", "model": "synthetic-inner"},
        "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
    });
    if let Some(obj) = extra_agent.as_object() {
        for (k, v) in obj {
            cfg[k] = v.clone();
        }
    }
    write_file(&root, ".gitignore", "state/\n");
    write_file(&root, "agent.json", &cfg.to_string());
    write_file(
        &root,
        "psyche/SOUL.md",
        "Keep promises and let the owner sleep.",
    );
    write_file(
        &root,
        "friends/friend-sam.json",
        &json!({
            "id": "friend-sam",
            "name": "Sam Rivera",
            "trustLevel": "family",
            "externalIds": [{"provider": "imessage", "externalId": SAM_PHONE}],
        })
        .to_string(),
    );
    root
}

fn open(root: &Path, now_ms: u64) -> (Arc<ManualClock>, Arc<Daemon>) {
    let clock = Arc::new(ManualClock::new(now_ms));
    let daemon = Arc::new(
        Daemon::open(root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>),
    );
    (clock, daemon)
}

/// Answers each turn as the synthetic model does, counting the calls and keeping each prompt.
struct CountingModel {
    calls: AtomicUsize,
    prompts: Mutex<Vec<String>>,
}

impl CountingModel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            prompts: Mutex::new(Vec::new()),
        })
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}

impl ModelExecutor for CountingModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let asked = request
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.text())
            .unwrap_or_default();
        self.prompts.lock().unwrap().push(asked);
        SyntheticModel.complete(request, cancel)
    }
}

fn make_scheduler(
    daemon: &Arc<Daemon>,
    model: &Arc<CountingModel>,
    config: SchedulerConfig,
) -> BackgroundScheduler {
    BackgroundScheduler::new(
        Arc::clone(daemon),
        Arc::clone(model) as Arc<dyn ModelExecutor>,
        config,
    )
}

/// Overnight quiet hours, 22:00 to 07:00 UTC.
fn overnight() -> SchedulerConfig {
    SchedulerConfig {
        quiet_hours: Some(QuietHours::new(22, 7, 0).unwrap()),
        ..SchedulerConfig::default()
    }
}

/// The last tool result in `session`'s saved history, and whether it was an error.
fn last_tool_result(root: &Path, session: &str) -> (String, bool) {
    let path = root
        .join("state")
        .join("sessions")
        .join(format!("{session}.history.json"));
    let history: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for message in history.iter().rev() {
        for block in message["content"].as_array().into_iter().flatten().rev() {
            if block["type"] == "tool_result" {
                return (
                    block["content"].as_str().unwrap_or_default().to_string(),
                    block["is_error"].as_bool().unwrap_or(false),
                );
            }
        }
    }
    panic!("no tool_result in {}", path.display());
}

/// Calls `tool` with `input` from the owner's CLI conversation, returning the tool's reply or
/// its error.
fn call_tool(
    daemon: &Daemon,
    root: &Path,
    clock: &ManualClock,
    tool: &str,
    input: &Value,
) -> Result<String, String> {
    // Turns of one session that start in the same millisecond share an inbound key.
    clock.advance(10);
    let mut req = TurnRequest::new("cli", &format!("/tool {tool} {input}"));
    req.trust = Trust::Family;
    daemon.run_turn_arc(&req, Arc::new(SyntheticModel)).unwrap();
    let (text, is_error) = last_tool_result(root, "cli");
    if is_error { Err(text) } else { Ok(text) }
}

/// Schedules a task with the `schedule_task` tool, returning its JSON reply or its error.
fn schedule(
    daemon: &Daemon,
    root: &Path,
    clock: &ManualClock,
    input: Value,
) -> Result<Value, String> {
    call_tool(daemon, root, clock, "schedule_task", &input)
        .map(|text| serde_json::from_str(&text).unwrap())
}

fn task_id(reply: &Value) -> String {
    reply["task"]["id"].as_str().unwrap().to_string()
}

fn next_run(daemon: &Daemon, id: &str) -> Option<u64> {
    let store = daemon.arc_store().unwrap();
    store
        .get_scheduled_task(id)
        .unwrap()
        .unwrap()
        .body
        .next_run_ms
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

/// `component`'s telemetry events called `name`, in order.
fn events(daemon: &Daemon, component: &str, name: &str) -> Vec<TelemetryEvent> {
    daemon
        .telemetry()
        .into_iter()
        .filter(|e| e.component == component && e.name == name)
        .collect()
}

/// A task due at `next_run_ms`, as the scheduler stores it; recurring ones run daily at 23:00.
fn stored_task(id: &str, one_shot: bool, next_run_ms: u64) -> ScheduledTask {
    ScheduledTask {
        id: id.into(),
        title: id.into(),
        prompt: format!("Run {id}."),
        schedule: if one_shot {
            "2026-12-10T23:00:00Z".into()
        } else {
            "0 23 * * *".into()
        },
        next_run_ms: Some(next_run_ms),
        last_run_ms: None,
        enabled: true,
        one_shot,
        target_sense: None,
        target_conversation_id: None,
        created_by_session: None,
        status: "active".into(),
        claim_token: None,
        claimed_at_ms: None,
        created_at_ms: Some(next_run_ms),
        trust: Some("family".into()),
    }
}

#[test]
fn a_batch_digest_waits_out_quiet_hours_and_runs_as_they_end_while_a_reminder_goes_off_on_time() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let (clock, daemon) = open(&root, at("2026-12-10T21:00:00Z"));

    // A nightly digest that can wait for the morning, and a reminder that can't.
    let digest = schedule(
        &daemon,
        &root,
        &clock,
        json!({"title": "Inbox digest", "prompt": "Summarize what came in today.",
               "cron": "0 23 * * *", "urgency": "batch"}),
    )
    .unwrap();
    assert_eq!(digest["urgency"], "batch");
    assert_eq!(digest["next_run_utc"], "2026-12-10T23:00:00Z");
    let medicine = schedule(
        &daemon,
        &root,
        &clock,
        json!({"title": "Medicine", "prompt": "Remind the owner to take their evening medicine.",
               "run_at": "2026-12-10T23:00:00Z"}),
    )
    .unwrap();
    // A reminder given no urgency goes off on time.
    assert_eq!(medicine["urgency"], "now");
    let (digest_id, medicine_id) = (task_id(&digest), task_id(&medicine));

    let model = CountingModel::new();
    let scheduler = make_scheduler(&daemon, &model, overnight());

    // 22:30: quiet, and nothing is due yet.
    advance_to(&clock, at("2026-12-10T22:30:00Z"));
    let early = scheduler.tick();
    assert!(
        early.tasks_ran.is_empty() && early.deferred_quiet_hours == 0,
        "{early:?}"
    );

    // 23:00: the reminder goes off; the digest is held until quiet hours end at 07:00.
    advance_to(&clock, at("2026-12-10T23:00:00Z"));
    let night = scheduler.tick();
    assert_eq!(night.tasks_ran, vec![medicine_id], "{night:?}");
    assert_eq!(night.deferred_quiet_hours, 1, "{night:?}");
    assert!(night.errors.is_empty(), "{night:?}");
    assert_eq!(model.count(), 1);
    assert!(
        model.prompts()[0].contains("[Scheduled Task: Medicine"),
        "{:?}",
        model.prompts()
    );
    let store = daemon.arc_store().unwrap();
    let held = store.get_scheduled_task(&digest_id).unwrap().unwrap().body;
    assert_eq!(held.next_run_ms, Some(at("2026-12-11T07:00:00Z")));
    assert!(held.enabled && held.status == "active", "{held:?}");
    let deferred = events(&daemon, "scheduler", "deferred_quiet_hours");
    assert_eq!(deferred.len(), 1, "{deferred:?}");
    assert_eq!(deferred[0].attrs["task_id"], json!(digest_id));
    assert_eq!(deferred[0].attrs["urgency"], "batch");
    assert_eq!(deferred[0].attrs["one_shot"], false);
    assert_eq!(
        deferred[0].attrs["deferred_until_ms"],
        json!(at("2026-12-11T07:00:00Z"))
    );

    // A millisecond before quiet hours end, nothing runs and nothing is held again.
    advance_to(&clock, at("2026-12-11T07:00:00Z") - 1);
    let dawn = scheduler.tick();
    assert!(
        dawn.tasks_ran.is_empty() && dawn.deferred_quiet_hours == 0,
        "{dawn:?}"
    );
    assert_eq!(model.count(), 1);

    // 07:00, as quiet hours end: the digest runs.
    advance_to(&clock, at("2026-12-11T07:00:00Z"));
    let morning = scheduler.tick();
    assert_eq!(morning.tasks_ran, vec![digest_id.clone()], "{morning:?}");
    assert_eq!(morning.deferred_quiet_hours, 0, "{morning:?}");
    assert_eq!(model.count(), 2);
    assert!(model.prompts()[1].contains("[Scheduled Task: Inbox digest"));
    let ran = store.get_scheduled_task(&digest_id).unwrap().unwrap().body;
    assert_eq!(ran.last_run_ms, Some(at("2026-12-11T07:00:00Z")));
    assert_eq!(ran.next_run_ms, Some(at("2026-12-11T23:00:00Z")));

    // The next night it waits again.
    advance_to(&clock, at("2026-12-11T23:00:00Z"));
    let next_night = scheduler.tick();
    assert!(next_night.tasks_ran.is_empty(), "{next_night:?}");
    assert_eq!(next_night.deferred_quiet_hours, 1, "{next_night:?}");
    assert_eq!(
        next_run(&daemon, &digest_id),
        Some(at("2026-12-12T07:00:00Z"))
    );
    assert_eq!(model.count(), 2);
}

#[test]
fn today_waits_only_for_quiet_hours_that_end_the_same_day_and_each_kind_of_task_has_a_default() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let (clock, daemon) = open(&root, at("2026-12-10T21:00:00Z"));
    let add = |input: Value| schedule(&daemon, &root, &clock, input);

    // `today` at 23:00: quiet hours end tomorrow, so it runs tonight.
    let tonight = add(
        json!({"title": "Pack", "prompt": "Remind the owner to pack.",
                             "run_at": "2026-12-10T23:00:00Z", "urgency": "today"}),
    )
    .unwrap();
    assert_eq!(tonight["urgency"], "today");
    // `today` at 03:00: quiet hours end at 07:00 the same day, so it waits for them.
    let small_hours = add(
        json!({"title": "Flight", "prompt": "Check the flight status.",
                                 "run_at": "2026-12-11T03:00:00Z", "urgency": " Today "}),
    )
    .unwrap();
    assert_eq!(small_hours["urgency"], "today");
    // A one-shot task marked `batch` waits.
    let note = add(
        json!({"title": "Expenses", "prompt": "File the expense note.",
                          "run_at": "2026-12-10T23:00:00Z", "urgency": "batch"}),
    )
    .unwrap();
    // A recurring task given no urgency waits: `batch` is its default.
    let sweep = add(json!({"title": "Inbox sweep", "prompt": "Sweep the inbox.",
                           "cron": "0 23 * * *"}))
    .unwrap();
    assert_eq!(sweep["urgency"], "batch");
    // A recurring task marked `now` runs through quiet hours.
    let watch = add(
        json!({"title": "Server watch", "prompt": "Check the servers.",
                           "cron": "0 23 * * *", "urgency": "now"}),
    )
    .unwrap();
    assert_eq!(watch["urgency"], "now");
    // A one-shot reminder whose urgency is null or blank has the default, `now`.
    let call = add(
        json!({"title": "Call", "prompt": "Remind the owner to call home.",
                          "run_at": "2026-12-10T23:00:00Z", "urgency": null}),
    )
    .unwrap();
    assert_eq!(call["urgency"], "now");
    let blank = add(
        json!({"title": "Lights", "prompt": "Remind the owner to switch off the lights.",
                           "run_at": "2026-12-10T23:00:00Z", "urgency": "  "}),
    )
    .unwrap();
    assert_eq!(blank["urgency"], "now");

    // An urgency that isn't one of the three is refused, and nothing is scheduled.
    let unknown = add(json!({"title": "Soon", "prompt": "x", "in_minutes": 5, "urgency": "soon"}))
        .unwrap_err();
    assert!(
        unknown.contains("urgency `soon` is not `now`, `today` or `batch`"),
        "{unknown}"
    );
    let number =
        add(json!({"title": "Number", "prompt": "x", "in_minutes": 5, "urgency": 42})).unwrap_err();
    assert!(
        number.contains("`urgency` must be `now`, `today` or `batch`, not 42"),
        "{number}"
    );
    let store = daemon.arc_store().unwrap();
    assert_eq!(store.list_scheduled_tasks().unwrap().len(), 7);

    // The listing gives each task's urgency.
    let listed: Value = serde_json::from_str(
        &call_tool(&daemon, &root, &clock, "list_scheduled_tasks", &json!({})).unwrap(),
    )
    .unwrap();
    let urgency_of = |reply: &Value| {
        let id = task_id(reply);
        let tasks = listed["scheduled_tasks"].as_array().unwrap();
        let task = tasks.iter().find(|t| t["id"] == id.as_str()).unwrap();
        task["urgency"].as_str().unwrap().to_string()
    };
    let urgencies: Vec<String> = [&tonight, &small_hours, &note, &sweep, &watch, &call, &blank]
        .into_iter()
        .map(urgency_of)
        .collect();
    assert_eq!(
        urgencies,
        ["today", "today", "batch", "batch", "now", "now", "now"]
    );

    let model = CountingModel::new();
    let scheduler = make_scheduler(&daemon, &model, overnight());

    // 23:00: what can't wait runs; the `batch` tasks are held.
    advance_to(&clock, at("2026-12-10T23:00:00Z"));
    let night = scheduler.tick();
    assert_eq!(
        sorted(night.tasks_ran.clone()),
        sorted(vec![
            task_id(&tonight),
            task_id(&watch),
            task_id(&call),
            task_id(&blank)
        ]),
        "{night:?}"
    );
    assert_eq!(night.deferred_quiet_hours, 2, "{night:?}");
    let morning_ms = at("2026-12-11T07:00:00Z");
    assert_eq!(next_run(&daemon, &task_id(&note)), Some(morning_ms));
    assert_eq!(next_run(&daemon, &task_id(&sweep)), Some(morning_ms));
    let mut held: Vec<(String, String, bool)> =
        events(&daemon, "scheduler", "deferred_quiet_hours")
            .iter()
            .map(|e| {
                (
                    e.attrs["task_id"].as_str().unwrap().to_string(),
                    e.attrs["urgency"].as_str().unwrap().to_string(),
                    e.attrs["one_shot"].as_bool().unwrap(),
                )
            })
            .collect();
    held.sort();
    let mut expected = vec![
        (task_id(&note), "batch".to_string(), true),
        (task_id(&sweep), "batch".to_string(), false),
    ];
    expected.sort();
    assert_eq!(held, expected);

    // 03:00: the `today` task falls due, and quiet hours end later that day: it waits.
    advance_to(&clock, at("2026-12-11T03:00:00Z"));
    let three = scheduler.tick();
    assert!(three.tasks_ran.is_empty(), "{three:?}");
    assert_eq!(three.deferred_quiet_hours, 1, "{three:?}");
    assert_eq!(next_run(&daemon, &task_id(&small_hours)), Some(morning_ms));

    // 07:00: everything that waited runs.
    advance_to(&clock, morning_ms);
    let morning = scheduler.tick();
    assert_eq!(
        sorted(morning.tasks_ran.clone()),
        sorted(vec![task_id(&small_hours), task_id(&note), task_id(&sweep)]),
        "{morning:?}"
    );
    assert_eq!(morning.deferred_quiet_hours, 0, "{morning:?}");

    // The next night the `now` task runs again, its urgency kept through its run, and the
    // sweep waits again.
    advance_to(&clock, at("2026-12-11T23:00:00Z"));
    let second_night = scheduler.tick();
    assert_eq!(
        second_night.tasks_ran,
        vec![task_id(&watch)],
        "{second_night:?}"
    );
    assert_eq!(second_night.deferred_quiet_hours, 1, "{second_night:?}");
    assert_eq!(
        next_run(&daemon, &task_id(&sweep)),
        Some(at("2026-12-12T07:00:00Z"))
    );
    assert_eq!(model.count(), 8);
}

#[test]
fn quiet_hours_are_kept_in_the_owners_local_time_and_impossible_ones_are_refused() {
    // UTC-8: quiet from 22:00 to 07:00 local time is 06:00 to 15:00 UTC.
    let pacific = QuietHours::new(22, 7, -480).unwrap();
    assert_eq!(
        (
            pacific.start_hour(),
            pacific.end_hour(),
            pacific.utc_offset_minutes()
        ),
        (22, 7, -480)
    );
    let starts = at("2026-12-11T06:00:00Z");
    let ends = at("2026-12-11T15:00:00Z");
    assert_eq!(pacific.end_after(starts - 1), None);
    assert_eq!(pacific.end_after(starts), Some(ends));
    assert_eq!(pacific.end_after(at("2026-12-11T10:00:00Z")), Some(ends));
    assert_eq!(pacific.end_after(ends - 1), Some(ends));
    assert_eq!(pacific.end_after(ends), None);

    // 06:30 UTC is 22:30 local, and quiet hours end on the next local day: `today` runs now,
    // though both times fall on one UTC day. At 02:00 local they end the same day: it waits.
    let late_evening = at("2026-12-11T06:30:00Z");
    assert_eq!(TaskUrgency::Today.hold_until(&pacific, late_evening), None);
    assert_eq!(
        TaskUrgency::Today.hold_until(&pacific, at("2026-12-11T10:00:00Z")),
        Some(ends)
    );
    assert_eq!(
        TaskUrgency::Batch.hold_until(&pacific, late_evening),
        Some(ends)
    );
    assert_eq!(TaskUrgency::Now.hold_until(&pacific, late_evening), None);
    // Outside quiet hours nothing waits.
    let midday = at("2026-12-11T20:00:00Z");
    for urgency in [TaskUrgency::Now, TaskUrgency::Today, TaskUrgency::Batch] {
        assert_eq!(urgency.hold_until(&pacific, midday), None, "{urgency:?}");
    }

    // UTC+5:30: quiet from 23:00 to 06:00 local time is 17:30 to 00:30 UTC. At 00:30 local,
    // 19:00 UTC the day before, they end the same local day: `today` waits.
    let india = QuietHours::new(23, 6, 330).unwrap();
    let india_ends = at("2026-12-11T00:30:00Z");
    assert_eq!(india.end_after(at("2026-12-10T17:30:00Z") - 1), None);
    assert_eq!(
        india.end_after(at("2026-12-10T17:30:00Z")),
        Some(india_ends)
    );
    assert_eq!(india.end_after(india_ends - 1), Some(india_ends));
    assert_eq!(india.end_after(india_ends), None);
    assert_eq!(
        TaskUrgency::Today.hold_until(&india, at("2026-12-10T19:00:00Z")),
        Some(india_ends)
    );
    assert_eq!(
        TaskUrgency::Today.hold_until(&india, at("2026-12-10T18:00:00Z")),
        None
    );

    // Quiet hours inside one day, such as an afternoon nap.
    let nap = QuietHours::new(13, 15, 0).unwrap();
    let nap_ends = at("2026-12-10T15:00:00Z");
    assert_eq!(nap.end_after(at("2026-12-10T13:00:00Z") - 1), None);
    assert_eq!(nap.end_after(at("2026-12-10T13:00:00Z")), Some(nap_ends));
    assert_eq!(nap.end_after(at("2026-12-10T14:30:00Z")), Some(nap_ends));
    assert_eq!(nap.end_after(nap_ends), None);
    assert_eq!(
        TaskUrgency::Today.hold_until(&nap, at("2026-12-10T14:00:00Z")),
        Some(nap_ends)
    );

    // Hours that can't be kept are refused with the reason.
    for (start, end, offset, reason) in [
        (24, 7, 0, "an hour from 0 to 23, not 24 to 7"),
        (22, 24, 0, "an hour from 0 to 23, not 22 to 24"),
        (7, 7, 0, "quiet hours from 7 to 7 are empty"),
        (
            22,
            7,
            841,
            "a UTC offset of 841 minutes is outside UTC-12:00 to UTC+14:00",
        ),
        (22, 7, -721, "a UTC offset of -721 minutes is outside"),
    ] {
        let err = QuietHours::new(start, end, offset).unwrap_err();
        assert!(err.contains(reason), "{err}");
    }
    assert!(QuietHours::new(0, 23, -720).is_ok());
    assert!(QuietHours::new(23, 0, 840).is_ok());

    // Urgency is read leniently and named back exactly.
    assert_eq!(TaskUrgency::parse(" Today "), Ok(TaskUrgency::Today));
    assert_eq!(TaskUrgency::parse("BATCH"), Ok(TaskUrgency::Batch));
    for urgency in [TaskUrgency::Now, TaskUrgency::Today, TaskUrgency::Batch] {
        assert_eq!(TaskUrgency::parse(urgency.as_str()), Ok(urgency));
    }
    assert_eq!(
        TaskUrgency::parse(" soon "),
        Err("urgency `soon` is not `now`, `today` or `batch`".to_string())
    );
    let now_ms = at("2026-12-10T23:00:00Z");
    assert_eq!(
        TaskUrgency::default_for(&stored_task("reminder", true, now_ms)),
        TaskUrgency::Now
    );
    assert_eq!(
        TaskUrgency::default_for(&stored_task("digest", false, now_ms)),
        TaskUrgency::Batch
    );
}

#[test]
fn quiet_hours_hold_a_recurring_task_only_where_it_runs_and_an_unreadable_urgency_holds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        json!({"presence": {"schema": 1, "owners": {"habits": "machine_mini"}}}),
    );
    let night_ms = at("2026-12-10T23:00:00Z");
    let morning_ms = at("2026-12-11T07:00:00Z");
    let (_clock, daemon) = open(&root, night_ms);
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&stored_task("nightly-sync", false, night_ms))
        .unwrap();
    store
        .create_scheduled_task(&stored_task("late-note", true, night_ms))
        .unwrap();
    store
        .put_record(
            KIND_TASK_URGENCY,
            "late-note",
            &json!({"task_id": "late-note", "urgency": "batch"}),
        )
        .unwrap();
    store
        .create_scheduled_task(&stored_task("garbled", true, night_ms))
        .unwrap();
    store
        .put_record(
            KIND_TASK_URGENCY,
            "garbled",
            &json!({"task_id": "garbled", "urgency": "soon"}),
        )
        .unwrap();
    let model = CountingModel::new();

    // The laptop doesn't run recurring tasks, so it holds only the one-shot task, and runs the
    // task whose urgency it can't read at its time, saying why.
    let laptop = make_scheduler(
        &daemon,
        &model,
        SchedulerConfig {
            local_machine_id: Some("machine_laptop".into()),
            ..overnight()
        },
    );
    let on_laptop = laptop.tick();
    assert!(on_laptop.skipped_not_owner, "{on_laptop:?}");
    assert_eq!(on_laptop.deferred_quiet_hours, 1, "{on_laptop:?}");
    assert_eq!(on_laptop.tasks_ran, vec!["garbled"], "{on_laptop:?}");
    assert_eq!(
        on_laptop.errors,
        vec!["scheduled task `garbled`: urgency `soon` is not `now`, `today` or `batch`"]
    );
    assert_eq!(next_run(&daemon, "late-note"), Some(morning_ms));
    assert_eq!(next_run(&daemon, "nightly-sync"), Some(night_ms));

    // The mini owns recurring tasks, so it holds the nightly sync.
    let mini = make_scheduler(
        &daemon,
        &model,
        SchedulerConfig {
            local_machine_id: Some("machine_mini".into()),
            ..overnight()
        },
    );
    let on_mini = mini.tick();
    assert!(!on_mini.skipped_not_owner, "{on_mini:?}");
    assert!(on_mini.tasks_ran.is_empty(), "{on_mini:?}");
    assert_eq!(on_mini.deferred_quiet_hours, 1, "{on_mini:?}");
    assert_eq!(next_run(&daemon, "nightly-sync"), Some(morning_ms));
    assert_eq!(model.count(), 1);
}

#[test]
fn without_quiet_hours_a_batch_task_runs_at_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let night_ms = at("2026-12-10T23:00:00Z");
    let (_clock, daemon) = open(&root, night_ms);
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&stored_task("nightly", false, night_ms))
        .unwrap();
    store
        .create_scheduled_task(&stored_task("night-note", true, night_ms))
        .unwrap();
    store
        .put_record(
            KIND_TASK_URGENCY,
            "night-note",
            &json!({"task_id": "night-note", "urgency": "batch"}),
        )
        .unwrap();
    let model = CountingModel::new();

    let report = make_scheduler(&daemon, &model, SchedulerConfig::default()).tick();
    assert_eq!(
        sorted(report.tasks_ran.clone()),
        ["night-note", "nightly"],
        "{report:?}"
    );
    assert_eq!(report.deferred_quiet_hours, 0, "{report:?}");
    assert!(events(&daemon, "scheduler", "deferred_quiet_hours").is_empty());
    assert_eq!(model.count(), 2);
}

#[test]
fn tasks_are_scheduled_in_a_persons_time_and_wait_out_their_own_quiet_hours() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    write_file(
        &root,
        "friends/_rhythms/friend-sam.json",
        &json!({"schemaVersion": 1, "friendId": "friend-sam",
                "timeZone": "America/Los_Angeles", "quietHours": {"start": 22, "end": 7}})
        .to_string(),
    );
    // 05:00Z is 9pm the evening before in Los Angeles.
    let (clock, daemon) = open(&root, at("2026-12-10T05:00:00Z"));
    daemon
        .arc_store()
        .unwrap()
        .record_inbound(
            &ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: "imessage:sam-1",
                payload: &json!({"params": {"conversation_id": "chat-sam",
                    "sender_external_id": SAM_PHONE, "transport_meta": {"is_group": false}}}),
            },
            at("2026-12-10T04:00:00Z"),
        )
        .unwrap();

    // "9am Sam's time" is tomorrow morning in Los Angeles, 17:00Z.
    let nine = schedule(
        &daemon,
        &root,
        &clock,
        json!({"title": "Call", "prompt": "Remind Sam about the call.",
               "run_at": "9am", "time_zone": "Sam Rivera"}),
    )
    .unwrap();
    assert_eq!(nine["next_run_utc"], "2026-12-10T17:00:00Z", "{nine}");
    assert_eq!(
        nine["next_run_local"],
        "Thu 10 Dec 9:00am (Sam Rivera's time)"
    );
    let daily = schedule(
        &daemon,
        &root,
        &clock,
        json!({"title": "Standup", "prompt": "Nudge the standup.",
               "cron": "0 9 * * 1-5", "time_zone": "America/Los_Angeles"}),
    )
    .unwrap();
    assert_eq!(
        daily["task"]["schedule"],
        "CRON_TZ=America/Los_Angeles 0 9 * * 1-5"
    );
    assert_eq!(daily["next_run_utc"], "2026-12-10T17:00:00Z");
    let unknown = schedule(
        &daemon,
        &root,
        &clock,
        json!({"title": "x", "prompt": "x", "run_at": "9am", "time_zone": "Pat"}),
    )
    .unwrap_err();
    assert!(unknown.contains("neither an IANA time zone"), "{unknown}");

    // At 07:00Z it is 11pm for Sam: a digest to Sam waits for 7am Sam's time; one to a chat with
    // no known person runs, since no quiet hours are set for the owner.
    let mut ids = Vec::new();
    for chat in ["chat-sam", "chat-other"] {
        let reply = schedule(
            &daemon,
            &root,
            &clock,
            json!({"title": format!("Digest {chat}"), "prompt": "Send the digest.",
                   "run_at": "2026-12-10T07:00:00Z", "urgency": "batch",
                   "target_sense": "imessage", "target_conversation_id": chat}),
        )
        .unwrap();
        ids.push(task_id(&reply));
    }
    advance_to(&clock, at("2026-12-10T07:00:00Z"));
    let model = CountingModel::new();
    let report = make_scheduler(&daemon, &model, SchedulerConfig::default()).tick();
    assert_eq!(report.deferred_quiet_hours, 1, "{report:?}");
    assert_eq!(report.tasks_ran, vec![ids[1].clone()], "{report:?}");
    assert_eq!(next_run(&daemon, &ids[0]), Some(at("2026-12-10T15:00:00Z")));
}
