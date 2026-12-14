//! Quiet hours and idle reflection, driven by a manual clock.
//!
//! While the owner's quiet hours last, a due task that can wait is held until they end and runs
//! the moment they do, while a reminder that can't wait goes off on time. A conversation that has
//! gone quiet is reflected on once, with no model call and so no paid turn, and never while a
//! turn is using it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{KIND_OBLIGATIONS, ScheduledTask, day_from_ms, parse_iso8601_utc_ms};
use ouro_core::telemetry::TelemetryEvent;
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, Role, StopReason, Trust,
};
use ouro_daemon::scheduler::{KIND_TASK_URGENCY, QuietHours, TaskUrgency};
use ouro_daemon::{
    BackgroundScheduler, Daemon, EventBus, SchedulerConfig, SyntheticModel, TickReport, TurnRequest,
};
use ouro_mind::testing::ScriptedModel;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, SystemTime};

const WAIT: Duration = Duration::from_secs(20);
const SAM_PHONE: &str = "+15550100001";
const SAM_SESSION: &str = "imessage:chat-sam";
const PROMISE: &str = "I'll send you the draft tomorrow morning.";
/// Ten minutes: how long a conversation stays quiet before it is reflected on, in these tests.
const IDLE_MS: u64 = 600_000;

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

/// A model that answers its calls with `replies`, in order.
fn scripted(replies: &[&str]) -> Arc<ScriptedModel> {
    let replies: Vec<String> = replies.iter().map(ToString::to_string).collect();
    Arc::new(ScriptedModel::new(Box::new(move |_, call| {
        let reply = replies
            .get(call)
            .unwrap_or_else(|| panic!("no reply scripted for model call {call}"));
        Ok(vec![
            ModelEvent::TextDelta(reply.clone()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    })))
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

/// Sam writes `text` a minute after the last message, and the agent answers with `model`.
fn sam_says(daemon: &Daemon, clock: &ManualClock, model: &Arc<ScriptedModel>, text: &str) {
    clock.advance(60_000);
    let mut req = TurnRequest::new(SAM_SESSION, text);
    req.trust = Trust::Family;
    req.transport = Some("imessage".into());
    req.sender_name = Some("Sam Rivera".into());
    req.friend_id = Some("friend-sam".into());
    let report = daemon
        .run_turn_arc(&req, Arc::clone(model) as Arc<dyn ModelExecutor>)
        .unwrap();
    assert_eq!(report.status, "completed", "{report:?}");
}

/// The history file the daemon saved `session` under: a hashed stand-in for an id such as
/// `imessage:chat-old`, saved as `imessage_chat-old-<hash>.history.json`.
fn history_file(root: &Path, session: &str) -> PathBuf {
    let prefix = format!("{}-", session.replace(':', "_"));
    std::fs::read_dir(root.join("state").join("sessions"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name.starts_with(&prefix) && name.ends_with(".history.json")
        })
        .unwrap_or_else(|| panic!("no history saved for {session}"))
}

/// Ticks `scheduler` on another thread while the test holds `guard`, a conversation's lock.
/// The lock is let go before the result is checked, so a tick that waits on it fails the test
/// instead of hanging it.
fn tick_while_held(scheduler: &BackgroundScheduler, guard: MutexGuard<'_, ()>) -> TickReport {
    let (tx, rx) = mpsc::channel();
    let report = std::thread::scope(|s| {
        s.spawn(move || {
            let _ = tx.send(scheduler.tick());
        });
        let report = rx.recv_timeout(WAIT);
        drop(guard);
        report
    });
    report.expect("the tick waited for a busy conversation instead of leaving it for later")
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
fn a_quiet_conversation_is_reflected_on_once_with_no_model_call_and_never_while_a_turn_holds_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let (clock, daemon) = open(&root, at("2026-12-10T09:00:00Z"));
    let store = daemon.arc_store().unwrap();

    let decided = format!("We decided to use the March numbers because they are final. {PROMISE}");
    let sam_model = scripted(&[
        &decided,
        "Promise kept: send you the draft tomorrow morning.",
    ]);
    sam_says(
        &daemon,
        &clock,
        &sam_model,
        "Can you draft the quarterly report for the board?",
    );
    // A run of the scheduler's own that makes the same promise; it is no conversation.
    let mut run = TurnRequest::new(
        "scheduled:task-earlier",
        "[Scheduled Task: Draft check (id: task-earlier)]",
    );
    run.trust = Trust::Family;
    run.transport = Some("scheduler".into());
    daemon
        .run_turn_arc(&run, scripted(&[PROMISE]) as Arc<dyn ModelExecutor>)
        .unwrap();

    let bus = Arc::new(EventBus::new());
    let (_, frames) = bus.subscribe();
    let model = CountingModel::new();
    let scheduler = make_scheduler(
        &daemon,
        &model,
        SchedulerConfig {
            auto_reflect_idle_ms: Some(IDLE_MS),
            ..SchedulerConfig::default()
        },
    )
    .with_events(Arc::clone(&bus));

    // Quiet is counted from when the scheduler first sees the conversation as it is.
    let first = scheduler.tick();
    assert!(first.sessions_reflected.is_empty(), "{first:?}");
    clock.advance(IDLE_MS - 1);
    let almost = scheduler.tick();
    assert!(almost.sessions_reflected.is_empty(), "{almost:?}");
    clock.advance(1);

    // It is off unless set: a scheduler without `auto_reflect_idle_ms` reflects on nothing.
    let unset = make_scheduler(&daemon, &model, SchedulerConfig::default()).tick();
    assert!(
        unset.sessions_reflected.is_empty() && unset.reflections_skipped_busy == 0,
        "{unset:?}"
    );

    // Quiet long enough, but a turn holds the conversation: it is left for a later tick.
    let lock = daemon.session_lock(SAM_SESSION);
    let busy = tick_while_held(&scheduler, lock.lock().unwrap());
    assert_eq!(busy.reflections_skipped_busy, 1, "{busy:?}");
    assert!(busy.sessions_reflected.is_empty(), "{busy:?}");
    assert!(store.list(KIND_OBLIGATIONS).unwrap().is_empty());
    let waited = events(&daemon, "scheduler", "session_busy");
    assert_eq!(waited.len(), 1, "{waited:?}");
    assert_eq!(waited[0].attrs["session_id"], SAM_SESSION);
    assert_eq!(waited[0].attrs["purpose"], "auto_reflect");

    // Free again: the next tick reflects on it and keeps the promise as an obligation.
    let reflected = scheduler.tick();
    assert_eq!(
        reflected.sessions_reflected,
        vec![SAM_SESSION],
        "{reflected:?}"
    );
    assert!(reflected.errors.is_empty(), "{reflected:?}");
    let obligations = store.list(KIND_OBLIGATIONS).unwrap();
    assert_eq!(obligations.len(), 1, "{obligations:?}");
    let promise = &obligations[0].body;
    assert_eq!(promise["status"], "pending");
    assert_eq!(promise["content"], PROMISE);
    assert_eq!(promise["sourceProvenance"]["source"], "reflection");
    assert_eq!(
        promise["sourceProvenance"]["ref"],
        format!("{SAM_SESSION}#1")
    );
    let noted = events(&daemon, "scheduler", "session_auto_reflected");
    assert_eq!(noted.len(), 1, "{noted:?}");
    assert_eq!(noted[0].attrs["session_id"], SAM_SESSION);
    assert_eq!(noted[0].attrs["quiet_ms"], json!(IDLE_MS));
    assert_eq!(noted[0].attrs["episodes_saved"], json!(1));
    assert_eq!(noted[0].attrs["obligations_opened"], json!(1));
    let frame: Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
    assert_eq!(frame["type"], "session_reflected");
    assert_eq!(frame["data"]["session"], SAM_SESSION);
    assert_eq!(frame["data"]["obligations_opened"], 1);
    assert_eq!(frame["data"]["automatic"], true);

    // No model call, so no paid turn and no receipt.
    assert_eq!(model.count(), 0);
    let day = day_from_ms(clock.now_ms());
    assert_eq!(store.count_paid_habit_turns_for_day(&day).unwrap(), 0);
    assert!(store.list_habit_receipts(None).unwrap().is_empty());

    // Nothing new was said, so it isn't reflected on again; and the scheduler's own run never
    // was: only Sam's conversation was reflected on.
    clock.advance(IDLE_MS);
    let settled = scheduler.tick();
    assert!(settled.sessions_reflected.is_empty(), "{settled:?}");
    let reflections = events(&daemon, "daemon", "session_reflected");
    assert_eq!(reflections.len(), 1, "{reflections:?}");
    assert_eq!(reflections[0].attrs["session_id"], SAM_SESSION);
    assert_eq!(store.list(KIND_OBLIGATIONS).unwrap().len(), 1);

    // Sam writes again and the agent keeps its promise. Quiet starts over from the new message;
    // once it has lasted, reflection closes the obligation.
    sam_says(
        &daemon,
        &clock,
        &sam_model,
        "Thanks! How did the report come out?",
    );
    assert!(scheduler.tick().sessions_reflected.is_empty());
    clock.advance(IDLE_MS - 1);
    assert!(scheduler.tick().sessions_reflected.is_empty());
    clock.advance(1);
    let kept = scheduler.tick();
    assert_eq!(kept.sessions_reflected, vec![SAM_SESSION], "{kept:?}");
    let closed = store.list(KIND_OBLIGATIONS).unwrap();
    assert_eq!(closed.len(), 1, "{closed:?}");
    assert_eq!(closed[0].body["status"], "fulfilled");
    let noted = events(&daemon, "scheduler", "session_auto_reflected");
    assert_eq!(noted[1].attrs["obligations_fulfilled"], json!(1));
    assert_eq!(model.count(), 0);
    assert!(store.list_habit_receipts(None).unwrap().is_empty());
}

#[test]
fn idle_reflection_takes_a_few_conversations_a_tick_waits_while_paused_and_reports_a_failure_once()
{
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let (clock, daemon) = open(&root, at("2026-12-10T09:00:00Z"));
    for n in 1..=5 {
        let mut req = TurnRequest::new(&format!("imessage:chat-{n}"), "Hello there.");
        req.trust = Trust::Family;
        daemon.run_turn_arc(&req, Arc::new(SyntheticModel)).unwrap();
    }
    // A history that can't be read.
    write_file(&root, "state/sessions/broken.history.json", "not json");

    let model = CountingModel::new();
    let scheduler = make_scheduler(
        &daemon,
        &model,
        SchedulerConfig {
            auto_reflect_idle_ms: Some(IDLE_MS),
            ..SchedulerConfig::default()
        },
    );
    assert!(scheduler.tick().sessions_reflected.is_empty());
    clock.advance(IDLE_MS);

    // While the agent is paused, nothing is reflected on.
    daemon.set_paused(true).unwrap();
    let paused = scheduler.tick();
    assert!(paused.skipped_paused, "{paused:?}");
    assert!(paused.sessions_reflected.is_empty(), "{paused:?}");
    daemon.set_paused(false).unwrap();

    // Four at most in one tick, oldest first; the history that can't be read is reported once.
    let first = scheduler.tick();
    assert_eq!(
        first.sessions_reflected.len() + first.errors.len(),
        4,
        "{first:?}"
    );
    assert_eq!(first.errors.len(), 1, "{first:?}");
    let failed = events(&daemon, "scheduler", "auto_reflect_failed");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].attrs["session_id"], "broken");
    let second = scheduler.tick();
    assert_eq!(second.sessions_reflected.len(), 2, "{second:?}");
    assert!(second.errors.is_empty(), "{second:?}");
    let mut all: Vec<String> = first.sessions_reflected.clone();
    all.extend(second.sessions_reflected.clone());
    assert_eq!(
        sorted(all),
        (1..=5)
            .map(|n| format!("imessage:chat-{n}"))
            .collect::<Vec<_>>()
    );
    let third = scheduler.tick();
    assert!(
        third.sessions_reflected.is_empty() && third.errors.is_empty(),
        "{third:?}"
    );
    assert_eq!(model.count(), 0);
}

#[test]
fn a_conversation_quiet_since_long_before_the_scheduler_started_waits_for_its_next_message() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let (clock, daemon) = open(&root, at("2026-12-10T09:00:00Z"));
    let say = |session: &str| {
        clock.advance(10);
        let mut req = TurnRequest::new(session, "Hello there.");
        req.trust = Trust::Family;
        daemon.run_turn_arc(&req, Arc::new(SyntheticModel)).unwrap();
    };
    say("imessage:chat-old");
    say("imessage:chat-new");
    // The old conversation last changed three days before the scheduler started.
    std::fs::File::options()
        .write(true)
        .open(history_file(&root, "imessage:chat-old"))
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3 * 86_400))
        .unwrap();

    let model = CountingModel::new();
    let scheduler = make_scheduler(
        &daemon,
        &model,
        SchedulerConfig {
            auto_reflect_idle_ms: Some(IDLE_MS),
            ..SchedulerConfig::default()
        },
    );
    assert!(scheduler.tick().sessions_reflected.is_empty());
    clock.advance(IDLE_MS);
    // Only the conversation that was active lately is reflected on.
    let recent = scheduler.tick();
    assert_eq!(
        recent.sessions_reflected,
        vec!["imessage:chat-new"],
        "{recent:?}"
    );
    clock.advance(IDLE_MS);
    assert!(scheduler.tick().sessions_reflected.is_empty());

    // A new message brings the old conversation back, and it is reflected on once quiet again.
    say("imessage:chat-old");
    assert!(scheduler.tick().sessions_reflected.is_empty());
    clock.advance(IDLE_MS);
    let revived = scheduler.tick();
    assert_eq!(
        revived.sessions_reflected,
        vec!["imessage:chat-old"],
        "{revived:?}"
    );
    assert_eq!(model.count(), 0);
}
