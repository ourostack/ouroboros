//! A scheduled task runs at its time, day or night, whoever it is for, driven by a manual clock.
//! Tasks an older build held for someone's quiet hours go back to their schedule.

use ouro_arc::{ScheduledTask, parse_iso8601_utc_ms};
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream, Role,
    Trust,
};
use ouro_daemon::{BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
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
    let root = dir.join("night.ouro");
    let mut cfg = json!({
        "name": "night",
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
    write_file(&root, "psyche/SOUL.md", "Keep promises.");
    // Only the test's own tasks run.
    write_file(
        &root,
        "habits/heartbeat.md",
        "---\ncadence: 30m\nstatus: paused\npause_reason: Testing tasks alone\npause_until: permanent\n---\nBeat.\n",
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
    daemon.capture_test_telemetry();
    (clock, daemon)
}

/// Answers each turn as the synthetic model does, keeping each prompt.
struct Recorder {
    prompts: Mutex<Vec<String>>,
}

impl Recorder {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            prompts: Mutex::new(Vec::new()),
        })
    }

    fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}

impl ModelExecutor for Recorder {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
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
    model: &Arc<Recorder>,
    config: SchedulerConfig,
) -> BackgroundScheduler {
    BackgroundScheduler::new(
        Arc::clone(daemon),
        Arc::clone(model) as Arc<dyn ModelExecutor>,
        config,
    )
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

#[test]
fn a_habit_pause_asks_once_at_its_end_even_with_the_heartbeat_off() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let start = at("2026-12-10T08:00:00Z");
    let end = "2026-12-10T08:03:00Z";
    let reason = r#"Wait for Pat's "backup": batch #3 https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ"#;
    let brief = r#"Wait for Pat's "backup": batch #3 https://plans.example/s/[REDACTED:link-key]"#;
    let model = Recorder::new();
    {
        let (clock, daemon) = open(&root, start);
        let tune = |input: Value| call_tool(&daemon, &root, &clock, "tune_habit", &input);
        let pause =
            json!({"id":"ax-review", "status":"paused", "pause_reason":reason, "pause_until":end});
        let out: Value = serde_json::from_str(&tune(pause).unwrap()).unwrap();
        assert_eq!(out["pause_reason"], reason);
        assert_eq!(out["pause_until"], end);
        let edited = tune(json!({"id":"ax-review", "cadence":"1m", "pause_reason":"", "pause_until":" ", "review_at":""})).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&edited).unwrap()["pause_reason"],
            brief
        );
        let file = std::fs::read_to_string(root.join("habits/ax-review.md")).unwrap();
        assert!(
            file.contains(&json!(reason).to_string()) && file.contains(end),
            "{file}"
        );
        for input in [json!({}), json!({"id":"ax-review"})] {
            let raw = call_tool(&daemon, &root, &clock, "list_scheduled_tasks", &input).unwrap();
            let list: Value = serde_json::from_str(&raw).unwrap();
            let habits = list["habits"].as_array().unwrap();
            let h = habits.iter().find(|h| h["id"] == "ax-review").unwrap();
            assert_eq!(h["status"], "paused");
            assert_eq!(
                h["pause_reason"],
                if input.get("id").is_some() {
                    reason
                } else {
                    brief
                }
            );
            assert_eq!(h["pause_until"], end);
            assert!(h["next_run_utc"].is_null());
            if input.get("id").is_none() {
                let beat = habits.iter().find(|h| h["id"] == "heartbeat").unwrap();
                assert_eq!(beat["pause_until"], "permanent");
            }
        }
        let scheduler = make_scheduler(&daemon, &model, SchedulerConfig::default());
        advance_to(&clock, at(end) - 1);
        scheduler.tick();
        assert!(
            daemon
                .arc_store()
                .unwrap()
                .list_scheduled_tasks()
                .unwrap()
                .is_empty()
        );
        clock.advance(1);
        scheduler.tick();
    }
    for _ in 0..2 {
        let (_, daemon) = open(&root, at(end) + 60_000);
        let scheduler = make_scheduler(&daemon, &model, SchedulerConfig::default());
        for _ in 0..2 {
            let report = scheduler.tick();
            assert!(
                report.errors.is_empty() && report.habits_ran.is_empty(),
                "{report:?}"
            );
        }
    }
    let prompts = model.prompts();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(!prompts[0].contains("q7Zt"), "{prompts:?}");
    for part in ["ax-review", brief, end, "tune_habit", "active"] {
        assert!(prompts[0].contains(part), "{prompts:?}");
    }
    let file = std::fs::read_to_string(root.join("habits/ax-review.md")).unwrap();
    assert!(file.contains("status: paused"), "{file}");
}

#[test]
fn cancelling_a_pause_question_keeps_the_whole_reason_available_by_task_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    write_file(
        &root,
        "habits/walk.md",
        &format!(
            "---\nstatus: paused\npause_reason: See {link}\npause_until: 2026-12-10T08:00:00Z\n---\nWalk.\n"
        ),
    );
    let (clock, daemon) = open(&root, at("2026-12-10T08:00:00Z"));
    let model = Recorder::new();
    let scheduler = make_scheduler(&daemon, &model, SchedulerConfig::default());
    assert!(scheduler.tick().errors.is_empty());
    let task = daemon
        .arc_store()
        .unwrap()
        .list_scheduled_tasks()
        .unwrap()
        .remove(0);
    let by_id = json!({"id": task.id});
    let cancelled = call_tool(&daemon, &root, &clock, "cancel_scheduled_task", &by_id).unwrap();
    assert!(
        cancelled.contains("shows it whole") && !cancelled.contains(link),
        "{cancelled}"
    );
    let detail = call_tool(&daemon, &root, &clock, "list_scheduled_tasks", &by_id).unwrap();
    assert!(detail.contains(link), "{detail}");
    assert!(scheduler.tick().errors.is_empty());
    assert!(model.prompts().is_empty());
}

#[test]
fn an_old_pause_is_named_once_and_a_replacement_survives_a_queued_wake() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let old = "---\r\nstatus: paused\r\ncadence: 1m\r\n---\r\nNever run this body.\r\n";
    write_file(&root, "habits/old.md", old);
    write_file(&root, "habits/replaced.md", old);
    write_file(&root, "habits/ended.md", old);
    let now = at("2026-12-10T08:00:00Z");
    let model = Recorder::new();
    {
        let (_, daemon) = open(&root, now);
        make_scheduler(&daemon, &model, SchedulerConfig::default()).tick();
        assert_eq!(
            daemon
                .arc_store()
                .unwrap()
                .list_scheduled_tasks()
                .unwrap()
                .len(),
            3
        );
    }
    let (clock, daemon) = open(&root, now + 60_000);
    let tune = |input: Value| call_tool(&daemon, &root, &clock, "tune_habit", &input);
    tune(json!({"id":"replaced", "status":"paused", "pause_reason":"New routine", "pause_until":"permanent"})).unwrap();
    tune(json!({"id":"ended", "status":"cancelled"})).unwrap();
    let scheduler = make_scheduler(&daemon, &model, SchedulerConfig::default());
    for _ in 0..3 {
        let report = scheduler.tick();
        assert!(
            report.errors.is_empty() && report.habits_ran.is_empty(),
            "{report:?}"
        );
    }
    let prompts = model.prompts();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(
        prompts[0].contains("old") && prompts[0].contains("reason"),
        "{prompts:?}"
    );
    assert!(!prompts[0].contains("Never run this body"));
    let check_status = |id: &str, status: &str| {
        let file = std::fs::read_to_string(root.join(format!("habits/{id}.md"))).unwrap();
        let revision = file
            .lines()
            .find(|line| line.starts_with("_ouro_status_revision: "))
            .unwrap();
        assert_eq!(
            file.replace(&format!("{revision}\r\n"), ""),
            old.replace("paused", status)
        );
    };
    check_status("ended", "cancelled");
    assert_eq!(
        std::fs::read_to_string(root.join("habits/old.md")).unwrap(),
        old
    );
    tune(json!({"id":"replaced", "status":"active"})).unwrap();
    check_status("replaced", "active");
}

#[test]
fn a_habit_pause_needs_a_reason_and_a_specific_end_before_it_edits_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let (clock, daemon) = open(&root, at("2026-12-10T08:00:00Z"));
    let tune = |input: Value| call_tool(&daemon, &root, &clock, "tune_habit", &input);
    for (reason, until) in [
        (" ", "permanent"),
        ("yes\nstatus: active", "permanent"),
        ("waiting", "2026-12-10T08:03"),
        ("waiting", "2026-12-09T08:00:00Z"),
        ("waiting", "#1"),
        ("waiting", "https://example.org/a/b/issues/1"),
    ] {
        let input =
            json!({"id":"ax-review","status":"paused","pause_reason":reason,"pause_until":until});
        assert!(tune(input).unwrap_err().contains("pause_"));
    }
    assert!(tune(json!({"id":"ax-review","status":"paused","pause_reason":"waiting"})).is_err());
    assert!(tune(json!({"id":"ax-review","pause_until":"permanent"})).is_err());
    assert!(!root.join("habits/ax-review.md").exists());
    let mut input = json!({"id":"ax-review","status":"paused","pause_reason":"waiting","pause_until":"a/tool#12","review_at":" "});
    let reply: Value = serde_json::from_str(&tune(input.clone()).unwrap()).unwrap();
    assert_eq!(reply["review_at"], "2026-12-10T20:00:00Z");
    clock.advance(60_000);
    let renewed: Value = serde_json::from_str(&tune(input.clone()).unwrap()).unwrap();
    assert_eq!(renewed["review_at"], "2026-12-10T20:01:00Z");
    input["review_at"] = json!(false);
    assert!(tune(input.clone()).unwrap_err().contains("review_at"));
    input["pause_until"] = json!("https://github.com/a/tool/pull/15");
    input["review_at"] = json!("2026-12-10T07:00:00Z");
    assert!(tune(input.clone()).unwrap_err().contains("review_at"));
    input["review_at"] = json!("2026-12-10T08:03:00Z");
    let out: Value = serde_json::from_str(&tune(input.clone()).unwrap()).unwrap();
    assert_eq!(out["review_at"], input["review_at"]);
    let file = std::fs::read_to_string(root.join("habits/ax-review.md")).unwrap();
    assert!(file.contains("review_at: 2026-12-10T08:03:00Z"), "{file}");
    for query in [json!({}), json!({"id":"ax-review"})] {
        let raw = call_tool(&daemon, &root, &clock, "list_scheduled_tasks", &query).unwrap();
        let list: Value = serde_json::from_str(&raw).unwrap();
        let h = list["habits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == "ax-review")
            .unwrap();
        assert_eq!(h["pause_until"], input["pause_until"]);
        assert_eq!(h["review_at"], input["review_at"]);
    }
    tune(json!({"id":"ax-review","status":"paused","pause_reason":"Replaced","pause_until":"permanent"})).unwrap();
    let file = std::fs::read_to_string(root.join("habits/ax-review.md")).unwrap();
    assert!(!file.contains("review_at:"), "{file}");
    tune(input).unwrap();
    tune(json!({"id":"ax-review","status":"cancelled"})).unwrap();
    let file = std::fs::read_to_string(root.join("habits/ax-review.md")).unwrap();
    assert!(file.contains("status: cancelled"), "{file}");
    for key in ["pause_reason:", "pause_until:", "review_at:"] {
        assert!(!file.contains(key), "{file}");
    }
}

#[test]
fn tasks_are_scheduled_in_a_persons_time_and_run_at_3am_theirs() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    write_file(
        &root,
        "friends/_rhythms/friend-sam.json",
        &json!({"schemaVersion": 1, "friendId": "friend-sam",
                "timeZone": "America/Los_Angeles"})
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
    // A handle or a first name isn't looked up: a guest could learn whose it is.
    let handle = format!("imessage:{SAM_PHONE}");
    for guess in ["Pat", "Sam", SAM_PHONE, &handle] {
        let refused = schedule(
            &daemon,
            &root,
            &clock,
            json!({"title": "x", "prompt": "x", "run_at": "9am", "time_zone": guess}),
        )
        .unwrap_err();
        assert!(refused.contains("neither an IANA time zone"), "{refused}");
        assert!(!refused.contains("Rivera"), "{refused}");
    }

    // 3am Sam's time, 11:00Z, to Sam's own chat: it runs at 3am, not a tick earlier or later.
    let three = schedule(
        &daemon,
        &root,
        &clock,
        json!({"title": "Results", "prompt": "Tell Sam the results are in.",
               "run_at": "3am", "time_zone": "Sam Rivera",
               "target_sense": "imessage", "target_conversation_id": "chat-sam"}),
    )
    .unwrap();
    assert_eq!(three["next_run_utc"], "2026-12-10T11:00:00Z", "{three}");
    assert!(three.get("held_for").is_none() && three.get("urgency").is_none());
    let model = Recorder::new();
    let scheduler = make_scheduler(&daemon, &model, SchedulerConfig::default());
    advance_to(&clock, at("2026-12-10T11:00:00Z") - 1);
    assert!(scheduler.tick().tasks_ran.is_empty());
    clock.advance(1);
    let report = scheduler.tick();
    assert_eq!(report.tasks_ran, [task_id(&three)], "{report:?}");
    assert!(model.prompts()[0].contains("Tell Sam the results are in."));
}

/// A live task on `schedule`, made at 20:00 on the 10th, next due at `next`.
fn stored_task(id: &str, schedule: &str, last_run: Option<&str>, next: &str) -> ScheduledTask {
    ScheduledTask {
        id: id.into(),
        title: id.into(),
        prompt: format!("Run {id}."),
        schedule: schedule.into(),
        next_run_ms: Some(at(next)),
        last_run_ms: last_run.map(at),
        enabled: true,
        one_shot: schedule.ends_with('Z'),
        target_sense: None,
        target_conversation_id: None,
        created_by_session: None,
        status: "active".into(),
        claim_token: None,
        claimed_at_ms: None,
        created_at_ms: Some(at("2026-12-10T20:00:00Z")),
        trust: Some("family".into()),
        machine_id: None,
        peer_warnings: Default::default(),
        cut_off_sessions: Default::default(),
        made_for: None,
    }
}

#[test]
fn tasks_an_older_build_held_for_quiet_hours_go_back_to_their_schedule() {
    const URGENCY: &str = "scheduled_task_urgency";
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), json!({}));
    let rhythm = "friends/_rhythms/friend-sam.json";
    write_file(
        &root,
        rhythm,
        r#"{"friendId":"friend-sam","timeZone":"America/Los_Angeles",
            "quietHours":{"start":22,"end":7},"quietHoursBasis":"inferred","quietHoursSource":"agent"}"#,
    );
    // The older build held these at 23:00 and 23:30 until 07:00. It is now 01:00.
    let (clock, daemon) = open(&root, at("2026-12-11T01:00:00Z"));
    let store = daemon.arc_store().unwrap();
    let morning = "2026-12-11T07:00:00Z";
    let tasks = [
        // Held one-shots: one whose time has passed, one still to come.
        (
            stored_task("note", "2026-12-10T23:00:00Z", None, morning),
            Some("batch"),
        ),
        (
            stored_task("later", "2026-12-11T03:00:00Z", None, morning),
            Some("today"),
        ),
        // Held recurring tasks, with and without an urgency.
        (stored_task("digest", "0 23 * * *", None, morning), None),
        (
            stored_task("hourly", "60m", Some("2026-12-10T22:30:00Z"), morning),
            Some("batch"),
        ),
        // On time already: nothing to undo.
        (
            stored_task("trip", "2026-12-20T09:00:00Z", None, "2026-12-20T09:00:00Z"),
            Some("today"),
        ),
        // A reminder waiting to try again was never held.
        (
            stored_task(
                "retry",
                "2026-12-11T00:58:00Z",
                Some("2026-12-11T00:59:00Z"),
                "2026-12-11T01:05:30Z",
            ),
            Some("now"),
        ),
        // One held between tries goes back to its short wait.
        (
            stored_task(
                "again",
                "2026-12-10T23:00:00Z",
                Some("2026-12-10T23:00:00Z"),
                morning,
            ),
            Some("batch"),
        ),
        // A schedule that can't be read is left alone.
        (stored_task("odd", "whenever", None, morning), None),
    ];
    for (task, urgency) in &tasks {
        store.create_scheduled_task(task).unwrap();
        if let Some(urgency) = urgency {
            store
                .put_record(
                    URGENCY,
                    &task.id,
                    &json!({"task_id": task.id, "urgency": urgency}),
                )
                .unwrap();
        }
    }

    let model = Recorder::new();
    let scheduler = make_scheduler(&daemon, &model, SchedulerConfig::default());
    let mut ran = scheduler.tick();
    ran.tasks_ran.sort();
    assert_eq!(
        ran.tasks_ran,
        ["again", "digest", "hourly", "note"],
        "{ran:?}"
    );
    assert!(ran.errors.is_empty(), "{ran:?}");
    assert_eq!(next_run(&daemon, "later"), Some(at("2026-12-11T03:00:00Z")));
    assert_eq!(next_run(&daemon, "trip"), Some(at("2026-12-20T09:00:00Z")));
    assert_eq!(next_run(&daemon, "retry"), Some(at("2026-12-11T01:05:30Z")));
    assert_eq!(next_run(&daemon, "odd"), Some(at(morning)));

    // What it stored is gone: the urgencies, and Sam's quiet hours but not their zone.
    assert!(store.list(URGENCY).unwrap().is_empty());
    let kept: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(rhythm)).unwrap()).unwrap();
    assert_eq!(
        kept,
        json!({"friendId": "friend-sam", "timeZone": "America/Los_Angeles"})
    );
    let undone = |daemon: &Daemon| {
        daemon
            .telemetry()
            .into_iter()
            .filter(|e| e.name == "quiet_hours_undone")
            .collect::<Vec<_>>()
    };
    let event = &undone(&daemon)[0];
    assert_eq!(event.attrs["tasks_released"], 5);
    assert_eq!(event.attrs["rhythms_changed"], 1);

    // Starting again undoes nothing, even a recurring task that has moved later since.
    store
        .create_scheduled_task(&stored_task("capped", "0 23 * * *", None, morning))
        .unwrap();
    clock.advance(60_000);
    make_scheduler(&daemon, &model, SchedulerConfig::default()).tick();
    assert_eq!(next_run(&daemon, "capped"), Some(at(morning)));
    assert_eq!(undone(&daemon).len(), 1);
}
