//! The background scheduler picks up bundle edits on its own, with no chat turn between: each
//! tick reloads the bundle before it chooses what to run. A habit paused in `habits/<id>.md`
//! doesn't run at the next tick, a habit whose file is removed is retired from `ouro.db` and never
//! runs again, and a habit the agent saved itself, with no file behind it, is left alone.

use ouro_arc::{KIND_HABITS, extract_habit_status, parse_iso8601_utc_ms};
use ouro_core::telemetry::TelemetryEvent;
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, Role, StopReason,
};
use ouro_daemon::{
    BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, run_habit_now_on_daemon,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MINUTE_MS: u64 = 60_000;
const HEARTBEAT: &str = "Check the owner's open loops.";
const CHECKIN: &str = "Ask how the week is going.";
const STANDUP: &str = "Draft the standup notes.";
const SAM_PHONE: &str = "+15550100002";

fn at(iso: &str) -> u64 {
    parse_iso8601_utc_ms(iso).unwrap()
}

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// `agent.json` for a synthetic-model agent.
fn agent_json() -> String {
    json!({
        "name": "steady",
        "outward": {"provider": "synthetic", "model": "synthetic-outward"},
        "inner": {"provider": "synthetic", "model": "synthetic-inner"},
        "senses": {"cli": {"enabled": true}},
    })
    .to_string()
}

/// A bundle in which Sam Rivera, family, writes from an iMessage
/// handle.
fn make_bundle(dir: &Path) -> PathBuf {
    let root = dir.join("steady.ouro");
    write_file(&root, ".gitignore", "state/\n");
    write_file(&root, "agent.json", &agent_json());
    write_file(&root, "psyche/SOUL.md", "Keep the owner's promises.");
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

/// A habit file: due every `cadence`, last run at 08:00 UTC on the 10th.
fn habit(status: &str, cadence: &str, body: &str) -> String {
    let pause = if status == "paused" {
        "pause_reason: Replaced\npause_until: permanent\n"
    } else {
        ""
    };
    format!(
        "---\ncadence: {cadence}\nstatus: {status}\n{pause}lastRun: 2026-12-10T08:00:00Z\n---\n{body}\n"
    )
}

/// Leaves only the test's own habits to run.
fn pause_heartbeat(root: &Path) {
    write_file(
        root,
        "habits/heartbeat.md",
        &habit("paused", "30m", HEARTBEAT),
    );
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

type PromptHook = Box<dyn Fn(&str) + Send + Sync>;

/// Answers every turn as the synthetic model does and keeps the prompt of each, after calling
/// the hook it was given, if any, with that prompt.
#[derive(Default)]
struct Recorder {
    prompts: Mutex<Vec<String>>,
    on_prompt: Option<PromptHook>,
    on_ready: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Recorder {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn with_hook(hook: impl Fn(&str) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            prompts: Mutex::new(Vec::new()),
            on_prompt: Some(Box::new(hook)),
            on_ready: None,
        })
    }

    fn count(&self) -> usize {
        self.prompts.lock().unwrap().len()
    }

    /// How many prompts said `text`.
    fn saw(&self, text: &str) -> usize {
        self.prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.contains(text))
            .count()
    }
}

impl ModelExecutor for Recorder {
    fn not_yet(&self) -> Option<ouro_core::exec::NotYet> {
        if let Some(hook) = &self.on_ready {
            hook();
        }
        None
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let prompt = request
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.text())
            .unwrap_or_default();
        if let Some(hook) = &self.on_prompt {
            hook(&prompt);
        }
        self.prompts.lock().unwrap().push(prompt);
        SyntheticModel.complete(request, cancel)
    }
}

/// The scheduler `ControlServer` starts for `daemon`.
fn scheduler_for(daemon: &Arc<Daemon>, model: &Arc<Recorder>) -> BackgroundScheduler {
    BackgroundScheduler::new(
        Arc::clone(daemon),
        Arc::clone(model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    )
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

fn stored_habit(daemon: &Daemon, id: &str) -> Option<Value> {
    daemon
        .arc_store()
        .unwrap()
        .get_record(KIND_HABITS, id)
        .unwrap()
        .map(|r| r.body)
}

#[test]
fn a_habit_paused_on_disk_does_not_run_at_the_next_tick_with_no_turn_between() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
    let (clock, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
    let model = Recorder::new();
    let scheduler = scheduler_for(&daemon, &model);

    // Due at 08:30, it runs.
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    assert_eq!(model.saw(HEARTBEAT), 1);

    // The owner pauses it in its file. No chat turn runs before the next tick.
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("paused", "30m", HEARTBEAT),
    );
    clock.advance(30 * MINUTE_MS);
    let paused = scheduler.tick();
    assert!(paused.habits_ran.is_empty(), "{paused:?}");
    assert!(paused.errors.is_empty(), "{paused:?}");
    assert_eq!(model.count(), 1, "the model was called for a paused habit");
    let stored = stored_habit(&daemon, "heartbeat").unwrap();
    assert_eq!(extract_habit_status(&stored), "paused");

    // Later ticks leave it paused too.
    clock.advance(30 * MINUTE_MS);
    assert!(scheduler.tick().habits_ran.is_empty());
    assert_eq!(model.count(), 1);

    // Set active again, it runs at the next tick, still with no turn between.
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    assert_eq!(model.saw(HEARTBEAT), 2);
}

/// Rewrites its `SOUL.md` once, then ends the turn.
#[derive(Default)]
struct Grown(Mutex<bool>);

impl ModelExecutor for Grown {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let done = std::mem::replace(&mut *self.0.lock().unwrap(), true);
        let events = if done {
            vec![
                ModelEvent::TextDelta("Done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        } else {
            let soul = json!({"path": "psyche/SOUL.md", "content": "I say less and listen more."});
            vec![
                ModelEvent::Block(ContentBlock::tool_use("t1", "write_file", soul)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Nobody asked: the beat starts by itself, and what it writes is who the agent is from then on.
#[test]
fn an_agent_changes_its_own_psyche_from_its_built_in_heartbeat() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    write_file(&root, "habits/standup.md", &habit("paused", "30m", STANDUP));
    let (clock, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::new(Grown::default()),
        SchedulerConfig::default(),
    );
    scheduler.tick();
    clock.advance(30 * MINUTE_MS);
    let beat = scheduler.tick();
    assert_eq!(beat.habits_ran, ["heartbeat"], "{beat:?}");
    let reopened = Daemon::open(&root).unwrap();
    let soul = reopened
        .bundle()
        .psyche
        .iter()
        .find(|f| f.name == "SOUL.md");
    assert_eq!(soul.unwrap().content, "I say less and listen more.");
}

#[test]
fn a_habit_deleted_on_disk_is_retired_at_the_next_tick_and_never_runs_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    pause_heartbeat(&root);
    write_file(&root, "habits/checkin.md", &habit("active", "30m", CHECKIN));
    write_file(&root, "habits/standup.md", &habit("active", "30m", STANDUP));
    let (clock, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
    // A habit the agent saved itself, with no file behind it.
    daemon
        .arc_store()
        .unwrap()
        .put_record(
            KIND_HABITS,
            "stretch",
            &json!({
                "title": "Stretch",
                "cadence": "30m",
                "status": "active",
                "lastRun": "2026-12-10T08:00:00Z",
                "body": "Remind the owner to stretch.",
            }),
        )
        .unwrap();
    let model = Recorder::new();
    let scheduler = scheduler_for(&daemon, &model);
    assert_eq!(
        sorted(scheduler.tick().habits_ran),
        ["checkin", "standup", "stretch"]
    );

    // The owner deletes checkin's file. No chat turn runs before the next tick.
    std::fs::remove_file(root.join("habits/checkin.md")).unwrap();
    clock.advance(30 * MINUTE_MS);
    let report = scheduler.tick();
    assert_eq!(sorted(report.habits_ran.clone()), ["standup", "stretch"]);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(model.saw(CHECKIN), 1, "the deleted habit ran again");

    // Retired from the store, saying which file went; the agent's own habit is untouched.
    assert_eq!(stored_habit(&daemon, "checkin"), None);
    assert_eq!(
        stored_habit(&daemon, "stretch").unwrap()["body"],
        "Remind the owner to stretch."
    );
    let retired = events(&daemon, "daemon", "habit_retired");
    assert_eq!(retired.len(), 1, "{retired:?}");
    assert_eq!(retired[0].attrs["habit_id"], "checkin");
    assert_eq!(retired[0].attrs["source"], "habits/checkin.md");
    assert_eq!(retired[0].attrs["reason"], "file_removed");
    // Its runs stay on record.
    let store = daemon.arc_store().unwrap();
    assert!(store.latest_habit_receipt("checkin").unwrap().is_some());

    // Asked to run it now, the daemon says it is gone.
    let refused = run_habit_now_on_daemon(
        &daemon,
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        "checkin",
    )
    .unwrap_err();
    assert!(refused.to_string().contains("not found"), "{refused}");

    // It never runs again, and nothing more is retired.
    clock.advance(30 * MINUTE_MS);
    assert_eq!(sorted(scheduler.tick().habits_ran), ["standup", "stretch"]);
    assert_eq!(model.saw(CHECKIN), 1);
    assert_eq!(events(&daemon, "daemon", "habit_retired").len(), 1);

    // Put back, it is a habit again.
    write_file(&root, "habits/checkin.md", &habit("active", "30m", CHECKIN));
    clock.advance(30 * MINUTE_MS);
    assert_eq!(
        sorted(scheduler.tick().habits_ran),
        ["checkin", "standup", "stretch"]
    );
}

#[test]
fn a_habit_file_that_stops_defining_a_habit_is_retired_until_it_does_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    pause_heartbeat(&root);
    write_file(&root, "habits/standup.md", &habit("active", "30m", STANDUP));
    let (clock, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
    let model = Recorder::new();
    let scheduler = scheduler_for(&daemon, &model);
    assert_eq!(scheduler.tick().habits_ran, ["standup"]);

    // Rewritten as a plain note, with no frontmatter, it no longer says when to run.
    write_file(&root, "habits/standup.md", "Standup moved to Thursdays.\n");
    clock.advance(30 * MINUTE_MS);
    let report = scheduler.tick();
    assert!(report.habits_ran.is_empty(), "{report:?}");
    assert_eq!(stored_habit(&daemon, "standup"), None);
    let retired = events(&daemon, "daemon", "habit_retired");
    assert_eq!(retired.len(), 1, "{retired:?}");
    assert_eq!(retired[0].attrs["reason"], "not_a_habit");

    // Given its frontmatter back, it runs again.
    write_file(&root, "habits/standup.md", &habit("active", "30m", STANDUP));
    assert_eq!(scheduler.tick().habits_ran, ["standup"]);
}

#[test]
fn a_habit_edited_on_disk_runs_as_edited_at_the_next_tick() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
    let (clock, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
    let model = Recorder::new();
    let scheduler = scheduler_for(&daemon, &model);
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);

    // Hourly now, with new instructions.
    let hourly = "Check the owner's open loops and the calendar.";
    write_file(&root, "habits/heartbeat.md", &habit("active", "1h", hourly));
    clock.advance(30 * MINUTE_MS);
    let early = scheduler.tick();
    assert!(early.habits_ran.is_empty(), "{early:?}");

    clock.advance(30 * MINUTE_MS);
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    assert_eq!(model.saw(hourly), 1);
}

#[test]
fn a_habit_paused_while_an_earlier_run_in_the_same_tick_takes_its_time_does_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
    write_file(&root, "habits/standup.md", &habit("active", "30m", STANDUP));
    let (clock, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
    // While heartbeat runs, first in the tick, the owner pauses standup.
    let edit_root = root.clone();
    let model = Recorder::with_hook(move |prompt| {
        if prompt.contains(HEARTBEAT) {
            write_file(
                &edit_root,
                "habits/standup.md",
                &habit("paused", "30m", STANDUP),
            );
        }
    });
    let scheduler = scheduler_for(&daemon, &model);

    let report = scheduler.tick();
    assert_eq!(report.habits_ran, ["heartbeat"], "{report:?}");
    assert_eq!(model.saw(STANDUP), 0, "the paused habit ran");
    let stored = stored_habit(&daemon, "standup").unwrap();
    assert_eq!(extract_habit_status(&stored), "paused");

    clock.advance(30 * MINUTE_MS);
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    assert_eq!(model.saw(STANDUP), 0);
}

#[test]
fn a_habit_file_deleted_while_the_daemon_was_stopped_is_retired_as_it_starts() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    pause_heartbeat(&root);
    write_file(&root, "habits/checkin.md", &habit("active", "30m", CHECKIN));
    {
        let (_, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
        let scheduler = scheduler_for(&daemon, &Recorder::new());
        assert_eq!(scheduler.tick().habits_ran, ["checkin"]);
    }

    std::fs::remove_file(root.join("habits/checkin.md")).unwrap();
    let (_, daemon) = open(&root, at("2026-12-10T09:00:00Z"));
    let model = Recorder::new();
    let report = scheduler_for(&daemon, &model).tick();
    assert!(report.habits_ran.is_empty(), "{report:?}");
    assert_eq!(model.count(), 0);
    assert_eq!(stored_habit(&daemon, "checkin"), None);
    assert_eq!(events(&daemon, "daemon", "habit_retired").len(), 1);
}

#[test]
fn every_agent_reviews_its_surfaces_weekly_unless_its_bundle_says_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    let (_clock, daemon) = open(&root, at("2026-12-20T12:00:00Z"));
    let review = stored_habit(&daemon, "ax-review").expect("a built-in AX review habit");
    assert_eq!(review["cadence"], "weekly");
    assert_eq!(extract_habit_status(&review), "active");
    // A new agent has nothing to review yet: the first review comes a week after counting began.
    assert_eq!(review["lastRun"], "2026-12-20T00:00:00Z");
    let body = review["body"].as_str().unwrap();
    assert!(
        body.contains("ouro-v2 ax usage --agent steady --days 30 --json"),
        "{body}"
    );

    // The bundle's own habits/ax-review.md replaces it, so an agent can pause or reword it.
    write_file(
        &root,
        "habits/ax-review.md",
        &habit("paused", "weekly", "My review."),
    );
    let (_clock, daemon) = open(&root, at("2026-12-20T12:00:00Z"));
    let review = stored_habit(&daemon, "ax-review").unwrap();
    assert_eq!(extract_habit_status(&review), "paused");
    assert_eq!(review["body"].as_str().unwrap().trim(), "My review.");
}

/// What doctor says of the heartbeat, and the message and repair of each habit that can't run.
fn doctor_habits(daemon: &Daemon) -> (String, Vec<(String, String)>) {
    let report = daemon.doctor();
    let faults: Vec<_> = report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "habit_cannot_run")
        .map(|d| {
            assert_eq!(d["severity"], "error", "{d}");
            assert_eq!(report["ok"], false, "{report}");
            let text = |key: &str| d[key].as_str().unwrap().to_string();
            (text("message"), text("repair"))
        })
        .collect();
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "habits_can_run")
        .unwrap();
    assert_eq!(check["ok"], faults.is_empty(), "{faults:?}");
    let says = report["heartbeat"].as_str().unwrap_or_default();
    (says.to_string(), faults)
}

#[test]
fn doctor_leaves_cancelled_daily_habits_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    let habits = [("checkin", "cancelled"), ("heartbeat", "canceled")];
    for (id, status) in habits {
        write_file(
            &root,
            &format!("habits/{id}.md"),
            &habit(status, "daily", CHECKIN),
        );
    }
    let (clock, daemon) = open(&root, at("2026-12-10T08:00:00Z"));
    let store = daemon.arc_store().unwrap();
    let (says, faults) = doctor_habits(&daemon);
    assert!(faults.is_empty(), "{faults:?}");
    assert!(says.is_empty(), "{says}");

    let model = Recorder::new();
    clock.advance(24 * 60 * MINUTE_MS);
    let report = scheduler_for(&daemon, &model).tick();
    assert!(
        report.habits_ran.is_empty() && report.errors.is_empty(),
        "{report:?}"
    );
    for (id, status) in habits {
        let rec = store.get_record(KIND_HABITS, id).unwrap().unwrap();
        assert_eq!(extract_habit_status(&rec.body), status);
        assert_eq!(store.habit_due(&rec, clock.now_ms()).next_ms, None);
        let err = run_habit_now_on_daemon(&daemon, model.clone(), id).unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(store.latest_habit_receipt(id).unwrap().is_none());
    }
    assert_eq!(model.count(), 0);
}

#[test]
fn doctor_reports_a_bad_status_without_suggesting_a_cancelled_habit_run_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    for (id, marker) in [
        ("checkin", "cancelledAt: 2026-12-09T08:00:00Z"),
        ("heartbeat", "cancelledReason: No longer needed"),
    ] {
        let text = format!("---\ncadence: daily\nstatus: actve\n{marker}\n---\nCheck in.\n");
        write_file(&root, &format!("habits/{id}.md"), &text);
    }
    let (_, daemon) = open(&root, at("2026-12-11T08:00:00Z"));
    let model = Recorder::new();
    assert!(scheduler_for(&daemon, &model).tick().habits_ran.is_empty());
    assert_eq!(model.count(), 0);
    let (says, faults) = doctor_habits(&daemon);
    assert!(says.is_empty(), "{says}");
    assert_eq!(faults.len(), 2, "{faults:?}");
    for (message, fix) in faults {
        assert!(
            message.contains("`status: actve` isn't a status"),
            "{message}"
        );
        assert!(fix.contains("line 3 of habits/"), "{fix}");
        assert!(
            fix.contains("`cancelled`") && !fix.contains("active"),
            "{fix}"
        );
        assert!(fix.contains("Family trust"), "{fix}");
    }
}

#[test]
fn doctor_accepts_a_cancelled_habit_without_suggesting_reactivation() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("Cancelled", "30m", "Beat."),
    );
    write_file(
        &root,
        "habits/checkin.md",
        &habit("cancelled", "30m", CHECKIN),
    );
    let (_, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
    assert!(
        scheduler_for(&daemon, &Recorder::new())
            .tick()
            .habits_ran
            .is_empty()
    );
    let (heartbeat, faults) = doctor_habits(&daemon);
    assert!(faults.is_empty(), "{faults:?}");
    assert!(heartbeat.is_empty(), "{heartbeat}");
}

#[test]
fn an_agent_with_other_habits_and_no_heartbeat_file_has_a_heartbeat() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    write_file(&root, "habits/standup.md", &habit("paused", "30m", STANDUP));
    let (_, daemon) = open(&root, at("2026-12-10T08:00:00Z"));
    assert!(
        scheduler_for(&daemon, &Recorder::new())
            .tick()
            .habits_ran
            .is_empty()
    );
    drop(daemon);

    // A restart doesn't move the first beat.
    let (clock, daemon) = open(&root, at("2026-12-10T08:20:00Z"));
    let model = Recorder::new();
    let scheduler = scheduler_for(&daemon, &model);
    assert!(scheduler.tick().habits_ran.is_empty());
    clock.advance(10 * MINUTE_MS);
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    clock.advance(30 * MINUTE_MS);
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    let (says, faults) = doctor_habits(&daemon);
    assert_eq!(says, "the heartbeat's rhythm is 30m");
    assert!(faults.is_empty(), "{faults:?}");
    assert!(!root.join("habits/heartbeat.md").exists());

    // The agent's own file wins.
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
    clock.advance(30 * MINUTE_MS);
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    assert_eq!(model.saw(HEARTBEAT), 1);

    // Deleted, or no longer a habit, it gives way to the built-in one.
    std::fs::remove_file(root.join("habits/heartbeat.md")).unwrap();
    clock.advance(30 * MINUTE_MS);
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    write_file(&root, "habits/heartbeat.md", "Some notes.\n");
    clock.advance(30 * MINUTE_MS);
    assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    assert_eq!(model.saw(HEARTBEAT), 1);
    assert!(events(&daemon, "daemon", "habit_retired").is_empty());
}

#[test]
fn a_paused_heartbeat_stays_paused_and_doctor_says_what_still_wakes_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    pause_heartbeat(&root);
    let (clock, daemon) = open(&root, at("2026-12-10T08:00:00Z"));
    let model = Recorder::new();
    let scheduler = scheduler_for(&daemon, &model);
    clock.advance(24 * 60 * MINUTE_MS);
    assert!(scheduler.tick().habits_ran.is_empty());
    assert_eq!(model.count(), 0);
    let (says, faults) = doctor_habits(&daemon);
    assert_eq!(
        says,
        "the heartbeat is paused, so nothing else wakes the agent by itself except tasks it saved and `ax-review` (weekly); `status: active` in habits/heartbeat.md starts it"
    );
    assert!(faults.is_empty(), "{faults:?}");
}

#[test]
fn a_heartbeat_the_agent_saved_without_a_file_is_left_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    pause_heartbeat(&root);
    let saved = json!({"title": "Mine", "cadence": "30m", "status": "paused"});
    {
        let (_, daemon) = open(&root, at("2026-12-10T08:00:00Z"));
        let store = daemon.arc_store().unwrap();
        let synced = store.get_record(KIND_HABITS, "heartbeat").unwrap().unwrap();
        store
            .cas_update(KIND_HABITS, "heartbeat", synced.generation, &saved)
            .unwrap();
    }
    std::fs::remove_file(root.join("habits/heartbeat.md")).unwrap();
    let (_, daemon) = open(&root, at("2026-12-10T09:00:00Z"));
    assert_eq!(stored_habit(&daemon, "heartbeat").unwrap()["title"], "Mine");
}

#[test]
fn doctor_names_each_habit_that_cannot_run_and_the_line_to_change() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    for (id, line) in [
        ("heartbeat", "cadence: evry 30m"),
        ("quiet", "after_activity: a bit"),
        ("standup", "trust: famly"),
        ("tidy", "status: actve"),
    ] {
        let text = format!("---\ntitle: {id}\n{line}\n---\nDo it.\n");
        write_file(&root, &format!("habits/{id}.md"), &text);
    }
    // One that is paused isn't meant to run.
    write_file(
        &root,
        "habits/later.md",
        &habit("paused", "whenever", STANDUP),
    );
    let (clock, daemon) = open(&root, at("2026-12-10T08:00:00Z"));
    let model = Recorder::new();
    let scheduler = scheduler_for(&daemon, &model);
    assert!(scheduler.tick().habits_ran.is_empty());
    let (says, faults) = doctor_habits(&daemon);
    assert_eq!(says, "");
    let line = |id: &str, rest: &str| {
        (
            format!("the habit `{id}` isn't running as written: {rest}"),
            format!("change line 3 of habits/{id}.md"),
        )
    };
    let want = [
        line("heartbeat", "`cadence: evry 30m` isn't a rhythm"),
        line("quiet", "`after_activity: a bit` isn't a duration"),
        line("standup", "`trust: famly` isn't a trust level"),
        line("tidy", "`status: actve` isn't a status"),
    ];
    assert_eq!(faults.len(), want.len(), "{faults:?}");
    for ((says, fix), (want_says, want_fix)) in faults.iter().zip(&want) {
        assert_eq!(says, want_says);
        assert!(
            fix.contains(want_fix) && fix.contains("Family trust"),
            "{fix}"
        );
    }

    // Fixed, doctor has nothing left to name, even before the daemon reads the files again.
    for id in ["heartbeat", "quiet", "standup", "tidy"] {
        write_file(
            &root,
            &format!("habits/{id}.md"),
            &habit("active", "30m", STANDUP),
        );
    }
    assert!(doctor_habits(&daemon).1.is_empty());
    clock.advance(30 * MINUTE_MS);
    let mut ran = scheduler.tick().habits_ran;
    ran.extend(scheduler.tick().habits_ran);
    assert_eq!(ran.len(), 4, "{ran:?}");
    let (says, faults) = doctor_habits(&daemon);
    assert_eq!(says, "the heartbeat's rhythm is 30m");
    assert!(faults.is_empty(), "{faults:?}");
}

#[test]
fn doctor_names_overdue_habits_including_the_heartbeat_and_their_blocker() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    for id in ["heartbeat", "standup"] {
        write_file(
            &root,
            &format!("habits/{id}.md"),
            &habit("active", "30m", STANDUP),
        );
    }
    let (clock, daemon) = open(&root, at("2026-12-10T08:29:00Z"));
    daemon.arc_store().unwrap();
    let late = |report: &Value| {
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "habit_late")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(late(&daemon.doctor()).is_empty());
    clock.advance(MINUTE_MS + 30_000);
    assert!(
        late(&daemon.doctor()).is_empty(),
        "one tick is ordinary dispatch latency"
    );
    clock.advance(1);
    assert_eq!(late(&daemon.doctor()).len(), 2);
    clock.advance(60 * MINUTE_MS - 30_001);
    let report = daemon.doctor();
    let faults = late(&report);
    assert_eq!(faults.len(), 2, "{report}");
    assert_eq!(report["ok"], false, "{report}");
    assert!(report["heartbeat"].is_null(), "{report}");
    for (fault, id) in faults.iter().zip(["heartbeat", "standup"]) {
        let says = fault["message"].as_str().unwrap();
        assert_eq!(fault["severity"], "error", "{fault}");
        assert!(says.contains(&format!("`{id}`")), "{says}");
        assert!(says.contains("60 min late"), "{says}");
        assert!(says.contains("scheduler"), "{says}");
    }
    daemon.set_paused(true).unwrap();
    assert!(
        late(&daemon.doctor())
            .iter()
            .all(|d| d["message"].as_str().unwrap().contains("paused"))
    );
    daemon.set_paused(false).unwrap();
    scheduler_for(&daemon, &Recorder::new()).tick();
    assert!(late(&daemon.doctor()).is_empty());
}

#[test]
fn a_running_heartbeat_is_not_late_in_the_daemon_or_a_separate_doctor() {
    running_heartbeat_is_not_late(false);
}

#[test]
fn a_manually_running_heartbeat_is_not_late_in_a_separate_doctor() {
    running_heartbeat_is_not_late(true);
}

fn running_heartbeat_is_not_late(manual: bool) {
    use ouro_daemon::DEFAULT_SCHEDULER_TICK;
    use std::sync::{Condvar, mpsc};

    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
    let (clock, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
    let held = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::clone(&held);
    let (started, arrived) = mpsc::channel();
    let model = Recorder::with_hook(move |prompt| {
        if prompt.contains(HEARTBEAT) {
            started.send(()).unwrap();
            let (lock, changed) = &*held;
            let _guard = changed
                .wait_timeout_while(
                    lock.lock().unwrap(),
                    DEFAULT_SCHEDULER_TICK * 2,
                    |released| !*released,
                )
                .unwrap();
        }
    });
    let (handle, manual_turn) = if manual {
        daemon.set_model(model.clone());
        let daemon = daemon.clone();
        let model = model.clone();
        (
            None,
            Some(std::thread::spawn(move || {
                let mut req = ouro_daemon::TurnRequest::new(
                    "cli",
                    r#"/tool run_habit_now {"id":"heartbeat"}"#,
                );
                req.trust = ouro_core::Trust::Family;
                daemon.run_turn_arc(&req, model).unwrap()
            })),
        )
    } else {
        (Some(scheduler_for(&daemon, &model).spawn()), None)
    };
    let began = arrived.recv_timeout(DEFAULT_SCHEDULER_TICK);
    let reports = began.as_ref().ok().map(|_| {
        clock.advance(61 * MINUTE_MS);
        let local = daemon.doctor();
        let status = daemon.status().unwrap();
        let (_, other) = open(&root, clock.now_ms());
        (local, other.doctor_with_status(Some(&status)))
    });
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    drop(handle);
    if let Some(turn) = manual_turn {
        assert_eq!(turn.join().unwrap().status, "completed");
    }
    assert!(began.is_ok(), "{began:?}");
    for report in [reports.as_ref().unwrap().0.clone(), reports.unwrap().1] {
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["code"] != "habit_late"),
            "{report}"
        );
        assert_eq!(report["heartbeat"], "the heartbeat's rhythm is 30m");
    }
}

#[test]
fn never_run_interval_habits_keep_their_first_due_time_across_pause_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    for id in ["heartbeat", "standup"] {
        write_file(
            &root,
            &format!("habits/{id}.md"),
            "---\ncadence: 30m\nstatus: active\n---\nCheck promises.\n",
        );
    }
    let (clock, daemon) = open(&root, at("2026-12-10T08:00:00Z"));
    daemon
        .arc_store()
        .unwrap()
        .put_record(
            KIND_HABITS,
            "fileless",
            &json!({"cadence":"30m","after_activity":"10m","status":"active","body":"Keep the daily promise."}),
        )
        .unwrap();
    daemon.set_paused(true).unwrap();
    let model = Recorder::new();
    let activity = |key, at_ms| {
        daemon
            .arc_store()
            .unwrap()
            .record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "synthetic",
                    idempotency_key: key,
                    payload: &json!({"sense_id":"synthetic"}),
                },
                at_ms,
            )
            .unwrap();
    };
    activity("earlier", clock.now_ms() - 20 * MINUTE_MS);
    assert!(scheduler_for(&daemon, &model).tick().errors.is_empty());
    let handle = scheduler_for(&daemon, &model).spawn();
    clock.advance(60 * MINUTE_MS);
    activity("later", clock.now_ms());
    assert!(scheduler_for(&daemon, &model).tick().errors.is_empty());
    let report = daemon.doctor();
    drop(handle);
    assert_eq!(model.count(), 0);
    let late = |report: &Value| {
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "habit_late")
            .cloned()
            .collect::<Vec<_>>()
    };
    let faults = late(&report);
    assert_eq!(faults.len(), 3, "{report}");
    let habits_ok = |report: &Value| {
        let checks = report["checks"].as_array().unwrap();
        checks
            .iter()
            .find(|c| c["check"] == "habits_can_run")
            .unwrap()["ok"]
            .clone()
    };
    assert_eq!(habits_ok(&report), true, "a pause is no fault: {report}");
    for fault in faults {
        assert_eq!(fault["severity"], "info");
        let says = fault["message"].as_str().unwrap();
        assert!(
            says.contains("60 min late") && says.contains("paused"),
            "{says}"
        );
    }
    drop(daemon);
    let (_, restarted) = open(&root, clock.now_ms());
    restarted.arc_store().unwrap();
    assert_eq!(late(&restarted.doctor()), late(&report));
    restarted.set_paused(false).unwrap();
    assert_eq!(
        habits_ok(&restarted.doctor()),
        false,
        "nothing holds them back now"
    );
    assert_eq!(scheduler_for(&restarted, &model).tick().habits_ran.len(), 3);
    assert!(late(&restarted.doctor()).is_empty());
}

#[test]
fn a_never_run_cron_stays_late_across_midnights_and_restart_but_not_a_cadence_edit() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    pause_heartbeat(&root);
    write_file(
        &root,
        "habits/standup.md",
        "---\ncadence: 0 9 * * *\n---\nDraft the standup notes.\n",
    );
    let (clock, daemon) = open(&root, at("2026-12-10T08:00:00Z"));
    daemon.arc_store().unwrap();
    daemon.set_paused(true).unwrap();
    let lateness = |daemon: &Daemon| {
        daemon.doctor()["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "habit_late")
            .map(|d| d["message"].as_str().unwrap().to_string())
    };
    assert!(lateness(&daemon).is_none());
    clock.advance(2 * 60 * MINUTE_MS);
    assert!(lateness(&daemon).unwrap().contains("60 min late"));
    clock.advance(22 * 60 * MINUTE_MS);
    assert!(lateness(&daemon).unwrap().contains("1380 min late"));
    drop(daemon);
    let (clock, daemon) = open(&root, clock.now_ms());
    daemon.arc_store().unwrap();
    assert!(lateness(&daemon).unwrap().contains("1380 min late"));
    clock.advance(24 * 60 * MINUTE_MS);
    assert!(lateness(&daemon).unwrap().contains("2820 min late"));
    write_file(
        &root,
        "habits/standup.md",
        "---\ncadence: 0 10 * * *\n---\nDraft the standup notes.\n",
    );
    let edited = scheduler_for(&daemon, &Recorder::new()).tick();
    assert!(edited.errors.is_empty(), "{edited:?}");
    assert!(lateness(&daemon).is_none());
    clock.advance(3 * 60 * MINUTE_MS);
    assert!(lateness(&daemon).unwrap().contains("60 min late"));
    let anchored = daemon
        .arc_store()
        .unwrap()
        .get_record("habit_first_due", "standup")
        .unwrap()
        .unwrap();
    assert_eq!(anchored.body["cadence"], "0 10 * * *");
    daemon.set_paused(false).unwrap();
    let model = Recorder::new();
    assert_eq!(
        scheduler_for(&daemon, &model).tick().habits_ran,
        ["standup"]
    );
    assert!(
        lateness(&daemon).is_none(),
        "a receipt supersedes the first due"
    );
}

#[test]
fn an_admitted_heartbeat_waiting_for_model_readiness_is_still_unstarted_and_late() {
    use ouro_daemon::DEFAULT_SCHEDULER_TICK;
    use std::sync::{Condvar, mpsc};

    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
    let (clock, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::clone(&gate);
    let (started, arrived) = mpsc::channel();
    let model = Arc::new(Recorder {
        on_ready: Some(Box::new(move || {
            let guard = gate.0.lock().unwrap();
            if !*guard {
                started.send(()).unwrap();
                let _guard = gate
                    .1
                    .wait_timeout_while(guard, DEFAULT_SCHEDULER_TICK * 2, |released| !*released)
                    .unwrap();
            }
        })),
        ..Recorder::default()
    });
    let handle = scheduler_for(&daemon, &model).spawn();
    let began = arrived.recv_timeout(DEFAULT_SCHEDULER_TICK);
    let reports = began.as_ref().ok().map(|_| {
        clock.advance(60 * MINUTE_MS);
        assert!(daemon.active_turns(None).is_empty());
        let status = daemon.status().unwrap();
        let (_, other) = open(&root, clock.now_ms());
        [daemon.doctor(), other.doctor_with_status(Some(&status))]
    });
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    drop(handle);
    assert!(began.is_ok(), "{began:?}");
    for report in reports.unwrap() {
        let late = report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "habit_late")
            .unwrap();
        let says = late["message"].as_str().unwrap();
        assert!(
            says.contains("60 min late") && says.contains("readiness"),
            "{report}"
        );
    }
    assert!(model.count() <= 1, "an admission is not a second run");
}
