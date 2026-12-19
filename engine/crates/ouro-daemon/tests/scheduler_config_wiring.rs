//! `agent.json`'s `scheduler` block, carried into the background scheduler.
//!
//! The owner sets quiet hours and idle reflection in `agent.json`, in camelCase or snake_case. A
//! setting the block gets wrong stays off, with a warning that says why and how to fix it, and a
//! bundle without the block runs as before. `ControlServer`, which `ouro-v2 up` runs, starts its
//! scheduler with the settings, and `GET /v1/status` shows them.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{KIND_EPISODES, KIND_OBLIGATIONS, ScheduledTask, parse_iso8601_utc_ms};
use ouro_core::telemetry::TelemetryEvent;
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, Trust,
};
use ouro_daemon::{
    BackgroundScheduler, ControlConfig, ControlServer, Daemon, SchedulerConfig, SyntheticModel,
    TurnRequest,
};
use ouro_mind::diagnostics::codes;
use ouro_mind::testing::ScriptedModel;
use ouro_mind::{Bundle, Diagnostic, QuietHours, RepairActor, SchedulerSettings, Severity};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const SAM_PHONE: &str = "+15550100002";
const SAM_SESSION: &str = "imessage:chat-sam";
const PROMISE: &str = "I'll send you the draft tomorrow morning.";
const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 3_600_000;

/// The example block: quiet from 22:00 to 07:00 at UTC-8, and reflection on a conversation once
/// it has been quiet for fifteen minutes.
fn pacific_block() -> Value {
    json!({
        "quietHours": {"startHour": 22, "endHour": 7, "utcOffsetMinutes": -480},
        "autoReflectIdleMinutes": 15,
    })
}

/// The quiet hours [`pacific_block`] sets.
fn pacific_quiet() -> QuietHours {
    QuietHours::new(22, 7, -480).unwrap()
}

fn at(iso: &str) -> u64 {
    parse_iso8601_utc_ms(iso).unwrap()
}

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A synthetic-model bundle whose `agent.json` sets `scheduler` to `block`, or leaves the key out
/// when `block` is `None`. Sam Rivera, family, writes from an iMessage handle. No iMessage sense
/// is enabled, so doctor and status probe no local sense.
fn make_bundle(dir: &Path, block: Option<Value>) -> PathBuf {
    let root = dir.join("wired.ouro");
    let mut cfg = json!({
        "name": "wired",
        "outward": {"provider": "synthetic", "model": "synthetic-outward"},
        "inner": {"provider": "synthetic", "model": "synthetic-inner"},
        "senses": {"cli": {"enabled": true}},
    });
    if let Some(block) = block {
        cfg["scheduler"] = block;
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

/// Loads a bundle whose `agent.json` sets `scheduler` to `block`.
fn load_with(block: Value) -> Bundle {
    let dir = tempfile::tempdir().unwrap();
    Bundle::load(make_bundle(dir.path(), Some(block))).unwrap()
}

/// The `scheduler_settings_invalid` warnings `bundle` carries.
fn scheduler_warnings(bundle: &Bundle) -> Vec<&Diagnostic> {
    bundle
        .diagnostics()
        .iter()
        .filter(|d| d.code == codes::SCHEDULER_SETTINGS_INVALID)
        .collect()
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

/// Answers each turn as the synthetic model does, counting the calls.
struct CountingModel {
    calls: AtomicUsize,
}

impl CountingModel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
        })
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ModelExecutor for CountingModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        SyntheticModel.complete(request, cancel)
    }
}

/// The scheduler `ControlServer` would start for `daemon`: the one its bundle sets.
fn scheduler_from_bundle(daemon: &Arc<Daemon>, model: &Arc<CountingModel>) -> BackgroundScheduler {
    BackgroundScheduler::new(
        Arc::clone(daemon),
        Arc::clone(model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::from_bundle(daemon.bundle()),
    )
}

/// A task due at `next_run_ms`, as the scheduler stores it. Recurring ones run daily at 07:00
/// UTC and can wait out quiet hours; one-shot reminders go off on time.
fn stored_task(id: &str, one_shot: bool, next_run_ms: u64) -> ScheduledTask {
    ScheduledTask {
        id: id.into(),
        title: id.into(),
        prompt: format!("Run {id}."),
        schedule: if one_shot {
            "2026-12-11T07:00:00Z".into()
        } else {
            "0 7 * * *".into()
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

fn next_run(daemon: &Daemon, id: &str) -> Option<u64> {
    let store = daemon.arc_store().unwrap();
    store
        .get_scheduled_task(id)
        .unwrap()
        .unwrap()
        .body
        .next_run_ms
}

/// `component`'s telemetry events called `name`, in order.
fn events(daemon: &Daemon, component: &str, name: &str) -> Vec<TelemetryEvent> {
    daemon
        .telemetry()
        .into_iter()
        .filter(|e| e.component == component && e.name == name)
        .collect()
}

/// Sam writes `text` a minute after the last message, and the agent answers with `reply`.
fn sam_says(daemon: &Daemon, clock: &ManualClock, text: &str, reply: &str) {
    clock.advance(MINUTE_MS);
    let reply = reply.to_string();
    let model = Arc::new(ScriptedModel::new(Box::new(move |_, _| {
        Ok(vec![
            ModelEvent::TextDelta(reply.clone()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    })));
    let mut req = TurnRequest::new(SAM_SESSION, text);
    req.trust = Trust::Family;
    req.transport = Some("imessage".into());
    req.sender_name = Some("Sam Rivera".into());
    req.friend_id = Some("friend-sam".into());
    let report = daemon
        .run_turn_arc(&req, model as Arc<dyn ModelExecutor>)
        .unwrap();
    assert_eq!(report.status, "completed", "{report:?}");
}

/// Polls `done` until it holds, failing the test after ten seconds.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what} took more than 10s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_bundle_without_the_block_keeps_both_settings_off_and_warns_of_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = Bundle::load(make_bundle(dir.path(), None)).unwrap();
    assert_eq!(bundle.agent.scheduler, SchedulerSettings::default());
    assert!(
        scheduler_warnings(&bundle).is_empty(),
        "{:?}",
        bundle.diagnostics()
    );
    assert!(!bundle.has_errors(), "{:?}", bundle.diagnostics());

    let config = SchedulerConfig::from_bundle(&bundle);
    assert_eq!(config.quiet_hours, None);
    assert_eq!(config.auto_reflect_idle_ms, None);
    // The rest is the scheduler's defaults, so the bundle runs as it did before the block existed.
    let defaults = SchedulerConfig::default();
    assert_eq!(config.tick_interval, defaults.tick_interval);
    assert_eq!(config.run_on_start, defaults.run_on_start);
    assert_eq!(config.max_runs_per_tick, defaults.max_runs_per_tick);
    assert_eq!(config.local_machine_id, defaults.local_machine_id);
    assert_eq!(
        config.habit_paid_turns_per_day,
        defaults.habit_paid_turns_per_day
    );
    assert_eq!(
        config.status_json(at("2026-12-11T07:00:00Z")),
        json!({"quiet_hours": null, "auto_reflect_idle_ms": null})
    );
}

#[test]
fn camel_case_and_snake_case_set_the_same_quiet_hours_and_idle_reflection() {
    let expected = SchedulerSettings {
        quiet_hours: Some(pacific_quiet()),
        auto_reflect_idle_ms: Some(15 * MINUTE_MS),
    };
    let spellings = [
        ("camelCase", pacific_block()),
        (
            "snake_case",
            json!({
                "quiet_hours": {"start_hour": 22, "end_hour": 7, "utc_offset_minutes": -480},
                "auto_reflect_idle_minutes": 15,
            }),
        ),
        (
            "mixed, with enabled",
            json!({
                "quiet_hours": {
                    "enabled": true, "startHour": 22, "end_hour": 7, "utcOffsetMinutes": -480,
                },
                "autoReflectIdleMinutes": 15,
            }),
        ),
    ];
    for (spelling, block) in spellings {
        let bundle = load_with(block);
        assert_eq!(bundle.agent.scheduler, expected, "{spelling}");
        assert!(
            scheduler_warnings(&bundle).is_empty(),
            "{spelling}: {:?}",
            bundle.diagnostics()
        );
        let config = SchedulerConfig::from_bundle(&bundle);
        assert_eq!(config.quiet_hours, Some(pacific_quiet()), "{spelling}");
        assert_eq!(config.auto_reflect_idle_ms, Some(900_000), "{spelling}");
    }

    // Where both spellings are set, the camelCase one is used.
    let both = load_with(json!({
        "quietHours": {"startHour": 23, "endHour": 6, "utcOffsetMinutes": 60},
        "quiet_hours": {"start_hour": 22, "end_hour": 7, "utc_offset_minutes": -480},
        "autoReflectIdleMinutes": 30,
        "auto_reflect_idle_minutes": 15,
    }));
    assert_eq!(
        both.agent.scheduler,
        SchedulerSettings {
            quiet_hours: Some(QuietHours::new(23, 6, 60).unwrap()),
            auto_reflect_idle_ms: Some(30 * MINUTE_MS),
        }
    );
    assert!(scheduler_warnings(&both).is_empty());
}

#[test]
fn each_setting_the_block_gets_wrong_stays_off_with_a_warning_that_says_why() {
    let quiet_on = SchedulerSettings {
        quiet_hours: Some(pacific_quiet()),
        auto_reflect_idle_ms: None,
    };
    let off = SchedulerSettings::default();
    // The block, what it leaves on, what its one warning says, and what the repair says.
    let cases = [
        (
            json!(true),
            off,
            "`scheduler` in agent.json must be an object, not `true`, so quiet hours and idle \
             reflection are off",
            "Set `scheduler` to an object such as",
        ),
        (
            json!([15]),
            off,
            "`scheduler` in agent.json must be an object, not `[15]`",
            "Set `scheduler` to an object such as",
        ),
        (
            json!({"quietHours": {"startHour": 24, "endHour": 7, "utcOffsetMinutes": -480}}),
            off,
            "`scheduler.quietHours` in agent.json is not used, so quiet hours are off: \
             `startHour` must be a whole hour from 0 to 23, not `24`",
            "Give `scheduler.quietHours` a `startHour` and an `endHour`",
        ),
        (
            json!({"quiet_hours": {"start_hour": 22, "end_hour": "7", "utc_offset_minutes": 0}}),
            off,
            "`scheduler.quiet_hours` in agent.json is not used, so quiet hours are off: \
             `end_hour` must be a whole hour from 0 to 23, not `\"7\"`",
            "Give `scheduler.quiet_hours` a `startHour` and an `endHour`",
        ),
        (
            json!({"quietHours": {"startHour": 22.5, "endHour": 7, "utcOffsetMinutes": 0}}),
            off,
            "`startHour` must be a whole hour from 0 to 23, not `22.5`",
            "two different whole hours from 0 to 23",
        ),
        (
            json!({"quietHours": {"startHour": 7, "endHour": 7, "utcOffsetMinutes": 0}}),
            off,
            "quiet hours are off: quiet hours from 7 to 7 are empty; give two different hours",
            "two different whole hours from 0 to 23",
        ),
        (
            json!({"quietHours": {"startHour": 22, "endHour": 7, "utcOffsetMinutes": 900}}),
            off,
            "`utcOffsetMinutes` must be a whole number of minutes from -720 to 840, not `900`",
            "the owner's offset from UTC in minutes from -720 to 840 (-480 for UTC-8, 0 for UTC)",
        ),
        (
            json!({"quietHours": {"startHour": 22, "endHour": 7, "utcOffsetMinutes": "-08:00"}}),
            off,
            "`utcOffsetMinutes` must be a whole number of minutes from -720 to 840, not \
             `\"-08:00\"`",
            "-480 for UTC-8",
        ),
        (
            json!({"quietHours": {"startHour": 22, "endHour": 7}}),
            off,
            "quiet hours are off: `utcOffsetMinutes` is missing",
            "and `utcOffsetMinutes`, the owner's offset from UTC",
        ),
        (
            json!({"quietHours": "22:00-07:00"}),
            off,
            "`scheduler.quietHours` in agent.json is not used, so quiet hours are off: it must \
             be an object, not `\"22:00-07:00\"`",
            "Give `scheduler.quietHours` a `startHour` and an `endHour`",
        ),
        (
            json!({"quietHours": {
                "enabled": "no", "startHour": 22, "endHour": 7, "utcOffsetMinutes": -480,
            }}),
            off,
            "quiet hours are off: `enabled` must be true or false, not `\"no\"`",
            "or remove it",
        ),
        (
            json!({"autoReflectIdleMinutes": 0}),
            off,
            "`scheduler.autoReflectIdleMinutes` in agent.json is not used, so idle reflection is \
             off: it must be a whole number of minutes from 1 to 10080 (a week), not `0`",
            "Set `scheduler.autoReflectIdleMinutes` to how many minutes a conversation stays \
             quiet before it is reflected on, such as 15, or remove it.",
        ),
        (
            json!({"auto_reflect_idle_minutes": 2.5}),
            off,
            "`scheduler.auto_reflect_idle_minutes` in agent.json is not used, so idle reflection \
             is off: it must be a whole number of minutes from 1 to 10080 (a week), not `2.5`",
            "Set `scheduler.auto_reflect_idle_minutes` to how many minutes",
        ),
        (
            json!({"autoReflectIdleMinutes": 20_000}),
            off,
            "not `20000`",
            "such as 15",
        ),
        (
            json!({"autoReflectIdleMinutes": "15"}),
            off,
            "not `\"15\"`",
            "such as 15",
        ),
        (
            json!({"autoReflectIdleMinutes": -5}),
            off,
            "not `-5`",
            "such as 15",
        ),
        (
            json!({"autoReflectIdleMinutes": true}),
            off,
            "not `true`",
            "such as 15",
        ),
        // A misspelled key turns nothing on, and says so instead of being ignored in silence.
        (
            json!({"quietHour": {"startHour": 22, "endHour": 7, "utcOffsetMinutes": -480}}),
            off,
            "`scheduler.quietHour` in agent.json is not a scheduler setting and is ignored",
            "Remove `quietHour` from `scheduler`, which takes `quietHours` and \
             `autoReflectIdleMinutes`.",
        ),
        // A key quiet hours don't take is ignored with a warning; the hours themselves still hold.
        (
            json!({"quietHours": {
                "startHour": 22, "endHour": 7, "utcOffsetMinutes": -480,
                "timeZone": "America/Los_Angeles",
            }}),
            quiet_on,
            "`scheduler.quietHours.timeZone` in agent.json is not a quiet-hours setting and is \
             ignored",
            "Remove `timeZone` from `scheduler.quietHours`, which takes `startHour`, `endHour`, \
             `utcOffsetMinutes` and `enabled`.",
        ),
    ];
    for (block, settings, says, repair) in cases {
        let bundle = load_with(block.clone());
        assert_eq!(bundle.agent.scheduler, settings, "{block}");
        assert_eq!(
            SchedulerConfig::from_bundle(&bundle).quiet_hours,
            settings.quiet_hours,
            "{block}"
        );
        let warnings = scheduler_warnings(&bundle);
        assert_eq!(warnings.len(), 1, "{block}: {warnings:?}");
        let warning = warnings[0];
        assert_eq!(warning.severity, Severity::Warning, "{block}");
        assert_eq!(warning.actor, RepairActor::AgentRunnable, "{block}");
        assert!(
            warning.message.contains(says),
            "{block}: {}",
            warning.message
        );
        assert!(
            warning.repair.contains(repair),
            "{block}: {}",
            warning.repair
        );
        // A warning, not an error: the bundle still loads and the daemon still starts.
        assert!(!bundle.has_errors(), "{block}: {:?}", bundle.diagnostics());
    }
}

#[test]
fn one_wrong_setting_leaves_the_other_on_and_one_warning_names_each_problem() {
    let bundle = load_with(json!({
        "quietHours": {"startHour": 25, "endHour": "seven"},
        "autoReflectIdleMinutes": 15,
    }));
    assert_eq!(
        bundle.agent.scheduler,
        SchedulerSettings {
            quiet_hours: None,
            auto_reflect_idle_ms: Some(15 * MINUTE_MS),
        }
    );
    let warnings = scheduler_warnings(&bundle);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(
        warnings[0].message,
        "`scheduler.quietHours` in agent.json is not used, so quiet hours are off: `startHour` \
         must be a whole hour from 0 to 23, not `25`; `endHour` must be a whole hour from 0 to \
         23, not `\"seven\"`; `utcOffsetMinutes` is missing"
    );

    let bundle = load_with(json!({
        "quietHours": {"startHour": 22, "endHour": 7, "utcOffsetMinutes": -480},
        "autoReflectIdleMinutes": 0,
    }));
    assert_eq!(
        bundle.agent.scheduler,
        SchedulerSettings {
            quiet_hours: Some(pacific_quiet()),
            auto_reflect_idle_ms: None,
        }
    );
    let warnings = scheduler_warnings(&bundle);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].message.contains("so idle reflection is off"),
        "{warnings:?}"
    );

    // Doctor shows the warning with its repair, for the agent to make.
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        Some(json!({"quietHours": {"startHour": 22, "endHour": 7}})),
    );
    let doctor = Daemon::open(&root).unwrap().doctor();
    let shown: Vec<&Value> = doctor["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "scheduler_settings_invalid")
        .collect();
    assert_eq!(shown.len(), 1, "{doctor}");
    assert_eq!(shown[0]["severity"], "warning");
    assert_eq!(shown[0]["actor"], "agent-runnable");
    assert!(
        shown[0]["message"]
            .as_str()
            .unwrap()
            .ends_with("`utcOffsetMinutes` is missing"),
        "{doctor}"
    );
}

#[test]
fn a_setting_turned_off_on_purpose_stays_off_without_a_warning() {
    let blocks = [
        Value::Null,
        json!({}),
        json!({"quietHours": null, "autoReflectIdleMinutes": null}),
        json!({"quiet_hours": false, "auto_reflect_idle_minutes": false}),
        // Turned off, with the hours kept for later.
        json!({"quietHours": {
            "enabled": false, "startHour": 22, "endHour": 7, "utcOffsetMinutes": -480,
        }}),
        json!({"quietHours": {"enabled": false}}),
    ];
    for block in blocks {
        let bundle = load_with(block.clone());
        assert_eq!(
            bundle.agent.scheduler,
            SchedulerSettings::default(),
            "{block}"
        );
        assert!(
            scheduler_warnings(&bundle).is_empty(),
            "{block}: {:?}",
            bundle.diagnostics()
        );
    }
}

#[test]
fn a_scheduler_started_from_the_bundle_holds_a_digest_through_the_owners_quiet_hours() {
    // 23:00 on the 10th at UTC-8, quiet until 07:00 there: 15:00 UTC.
    let night = at("2026-12-11T07:00:00Z");
    let morning = at("2026-12-11T15:00:00Z");

    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        Some(json!({"quietHours": {"startHour": 22, "endHour": 7, "utcOffsetMinutes": -480}})),
    );
    let (clock, daemon) = open(&root, night);
    let store = daemon.arc_store().unwrap();
    // A daily digest that can wait for the morning, and a reminder that can't.
    store
        .create_scheduled_task(&stored_task("digest", false, night))
        .unwrap();
    store
        .create_scheduled_task(&stored_task("medicine", true, night))
        .unwrap();
    let model = CountingModel::new();
    let scheduler = scheduler_from_bundle(&daemon, &model);

    let report = scheduler.tick();
    assert_eq!(report.tasks_ran, ["medicine"], "{report:?}");
    assert_eq!(report.deferred_quiet_hours, 1, "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(model.count(), 1);
    assert_eq!(next_run(&daemon, "digest"), Some(morning));
    let deferred = events(&daemon, "scheduler", "deferred_quiet_hours");
    assert_eq!(deferred.len(), 1, "{deferred:?}");
    assert_eq!(deferred[0].attrs["task_id"], "digest");
    assert_eq!(deferred[0].attrs["deferred_until_ms"], json!(morning));

    // A millisecond before the owner's morning, it still waits.
    clock.advance(morning - night - 1);
    let dawn = scheduler.tick();
    assert!(
        dawn.tasks_ran.is_empty() && dawn.deferred_quiet_hours == 0,
        "{dawn:?}"
    );

    // As quiet hours end, it runs.
    clock.advance(1);
    let woke = scheduler.tick();
    assert_eq!(woke.tasks_ran, ["digest"], "{woke:?}");
    assert_eq!(model.count(), 2);

    // The same tasks in a bundle without the block both run at their time.
    let plain_dir = tempfile::tempdir().unwrap();
    let plain = make_bundle(plain_dir.path(), None);
    let (_, daemon) = open(&plain, night);
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&stored_task("digest", false, night))
        .unwrap();
    store
        .create_scheduled_task(&stored_task("medicine", true, night))
        .unwrap();
    let model = CountingModel::new();
    let report = scheduler_from_bundle(&daemon, &model).tick();
    let mut ran = report.tasks_ran.clone();
    ran.sort();
    assert_eq!(ran, ["digest", "medicine"], "{report:?}");
    assert_eq!(report.deferred_quiet_hours, 0, "{report:?}");
    assert_eq!(model.count(), 2);
}

#[test]
fn a_scheduler_started_from_the_bundle_reflects_on_a_conversation_quiet_for_the_set_minutes() {
    let idle_ms = 10 * MINUTE_MS;
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), Some(json!({"auto_reflect_idle_minutes": 10})));
    let (clock, daemon) = open(&root, at("2026-12-10T09:00:00Z"));
    sam_says(
        &daemon,
        &clock,
        "Can you draft the quarterly report for the board?",
        PROMISE,
    );
    let model = CountingModel::new();
    let scheduler = scheduler_from_bundle(&daemon, &model);

    // Quiet is counted from when the scheduler first sees the conversation as it is.
    assert!(scheduler.tick().sessions_reflected.is_empty());
    clock.advance(idle_ms - 1);
    assert!(scheduler.tick().sessions_reflected.is_empty());
    clock.advance(1);
    let reflected = scheduler.tick();
    assert_eq!(reflected.sessions_reflected, [SAM_SESSION], "{reflected:?}");
    assert!(reflected.errors.is_empty(), "{reflected:?}");
    let noted = events(&daemon, "scheduler", "session_auto_reflected");
    assert_eq!(noted.len(), 1, "{noted:?}");
    assert_eq!(noted[0].attrs["session_id"], SAM_SESSION);
    assert_eq!(noted[0].attrs["quiet_ms"], json!(idle_ms));
    // The promise made to Sam is kept in an episode, with no model call and no obligation.
    let store = daemon.arc_store().unwrap();
    assert!(store.list(KIND_OBLIGATIONS).unwrap().is_empty());
    let episodes = store.list(KIND_EPISODES).unwrap();
    assert_eq!(episodes.len(), 1, "{episodes:?}");
    assert!(
        episodes[0].body.to_string().contains(PROMISE),
        "{episodes:?}"
    );
    assert_eq!(model.count(), 0);

    // A bundle without the block never reflects on its own, however long a conversation is quiet.
    let plain_dir = tempfile::tempdir().unwrap();
    let plain = make_bundle(plain_dir.path(), None);
    let (clock, daemon) = open(&plain, at("2026-12-10T09:00:00Z"));
    sam_says(
        &daemon,
        &clock,
        "Can you draft the quarterly report for the board?",
        PROMISE,
    );
    let scheduler = scheduler_from_bundle(&daemon, &model);
    assert!(scheduler.tick().sessions_reflected.is_empty());
    clock.advance(HOUR_MS);
    let report = scheduler.tick();
    assert!(
        report.sessions_reflected.is_empty() && report.reflections_skipped_busy == 0,
        "{report:?}"
    );
    assert!(events(&daemon, "scheduler", "session_auto_reflected").is_empty());
}

#[test]
fn control_server_starts_its_scheduler_with_the_bundles_settings_and_status_shows_them() {
    // 23:00 on the 10th at UTC-8, quiet until 07:00 there: 15:00 UTC.
    let night = at("2026-12-11T07:00:00Z");
    let morning = at("2026-12-11T15:00:00Z");
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), Some(pacific_block()));
    let (clock, daemon) = open(&root, night);
    daemon
        .arc_store()
        .unwrap()
        .create_scheduled_task(&stored_task("digest", false, night))
        .unwrap();
    let model = CountingModel::new();
    let server = ControlServer::start(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        None,
        ControlConfig {
            bearer_token: Some("test-tok".into()),
            write_descriptor: false,
            ..ControlConfig::default()
        },
    )
    .unwrap();

    // The scheduler's first tick, as the server starts, holds the due digest until morning.
    wait_until("the startup tick holding the digest", || {
        !events(&daemon, "scheduler", "deferred_quiet_hours").is_empty()
    });
    assert_eq!(next_run(&daemon, "digest"), Some(morning));
    assert_eq!(model.count(), 0);

    let status = server.client().status().unwrap();
    assert_eq!(
        status["scheduler"],
        json!({
            "quiet_hours": {
                "start_hour": 22,
                "end_hour": 7,
                "utc_offset_minutes": -480,
                "active": true,
                "ends_at_ms": morning,
            },
            "auto_reflect_idle_ms": 900_000,
        })
    );

    // An hour after they end, quiet hours are kept but not on.
    clock.advance(morning + HOUR_MS - night);
    let later = server.client().status().unwrap();
    assert_eq!(later["scheduler"]["quiet_hours"]["start_hour"], 22);
    assert_eq!(later["scheduler"]["quiet_hours"]["active"], false);
    assert_eq!(later["scheduler"]["quiet_hours"]["ends_at_ms"], Value::Null);
    drop(server);

    // A bundle without the block shows both settings off.
    let plain_dir = tempfile::tempdir().unwrap();
    let plain = make_bundle(plain_dir.path(), None);
    let (_, daemon) = open(&plain, night);
    let server = ControlServer::start(
        daemon,
        CountingModel::new() as Arc<dyn ModelExecutor>,
        None,
        ControlConfig {
            bearer_token: Some("test-tok".into()),
            write_descriptor: false,
            ..ControlConfig::default()
        },
    )
    .unwrap();
    let status = server.client().status().unwrap();
    assert_eq!(
        status["scheduler"],
        json!({"quiet_hours": null, "auto_reflect_idle_ms": null})
    );
}
