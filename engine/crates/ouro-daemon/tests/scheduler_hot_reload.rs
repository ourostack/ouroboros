#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! The background scheduler picks up bundle edits on its own, with no chat turn between: each
//! tick reloads the bundle before it chooses what to run. A habit paused in `habits/<id>.md`
//! doesn't run at the next tick, a habit whose file is removed is retired from `ouro.db` and never
//! runs again, and a habit the agent saved itself, with no file behind it, is left alone.

use ouro_arc::{KIND_HABITS, extract_habit_status, parse_iso8601_utc_ms};
use ouro_core::telemetry::TelemetryEvent;
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream, Role,
};
use ouro_daemon::{
    BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, run_habit_now_on_daemon,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MINUTE_MS: u64 = 60_000;
const HEARTBEAT: &str = "Check the owner's open loops.";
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
    format!(
        "---\ncadence: {cadence}\nstatus: {status}\nlastRun: 2026-12-10T08:00:00Z\n---\n{body}\n"
    )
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

type PromptHook = Box<dyn Fn(&str) + Send + Sync>;

/// Answers every turn as the synthetic model does and keeps the prompt of each, after calling
/// the hook it was given, if any, with that prompt.
#[derive(Default)]
struct Recorder {
    prompts: Mutex<Vec<String>>,
    on_prompt: Option<PromptHook>,
}

impl Recorder {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn with_hook(hook: impl Fn(&str) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            prompts: Mutex::new(Vec::new()),
            on_prompt: Some(Box::new(hook)),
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

#[test]
fn a_habit_deleted_on_disk_is_retired_at_the_next_tick_and_never_runs_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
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
        ["heartbeat", "standup", "stretch"]
    );

    // The owner deletes heartbeat's file. No chat turn runs before the next tick.
    std::fs::remove_file(root.join("habits/heartbeat.md")).unwrap();
    clock.advance(30 * MINUTE_MS);
    let report = scheduler.tick();
    assert_eq!(sorted(report.habits_ran.clone()), ["standup", "stretch"]);
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(model.saw(HEARTBEAT), 1, "the deleted habit ran again");

    // Retired from the store, saying which file went; the agent's own habit is untouched.
    assert_eq!(stored_habit(&daemon, "heartbeat"), None);
    assert_eq!(
        stored_habit(&daemon, "stretch").unwrap()["body"],
        "Remind the owner to stretch."
    );
    let retired = events(&daemon, "daemon", "habit_retired");
    assert_eq!(retired.len(), 1, "{retired:?}");
    assert_eq!(retired[0].attrs["habit_id"], "heartbeat");
    assert_eq!(retired[0].attrs["source"], "habits/heartbeat.md");
    assert_eq!(retired[0].attrs["reason"], "file_removed");
    // Its runs stay on record.
    let store = daemon.arc_store().unwrap();
    assert!(store.latest_habit_receipt("heartbeat").unwrap().is_some());

    // Asked to run it now, the daemon says it is gone.
    let refused = run_habit_now_on_daemon(
        &daemon,
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        "heartbeat",
    )
    .unwrap_err();
    assert!(refused.to_string().contains("not found"), "{refused}");

    // It never runs again, and nothing more is retired.
    clock.advance(30 * MINUTE_MS);
    assert_eq!(sorted(scheduler.tick().habits_ran), ["standup", "stretch"]);
    assert_eq!(model.saw(HEARTBEAT), 1);
    assert_eq!(events(&daemon, "daemon", "habit_retired").len(), 1);

    // Put back, it is a habit again.
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
    clock.advance(30 * MINUTE_MS);
    assert_eq!(
        sorted(scheduler.tick().habits_ran),
        ["heartbeat", "standup", "stretch"]
    );
}

#[test]
fn a_habit_file_that_stops_defining_a_habit_is_retired_until_it_does_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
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
    write_file(
        &root,
        "habits/heartbeat.md",
        &habit("active", "30m", HEARTBEAT),
    );
    {
        let (_, daemon) = open(&root, at("2026-12-10T08:30:00Z"));
        let scheduler = scheduler_for(&daemon, &Recorder::new());
        assert_eq!(scheduler.tick().habits_ran, ["heartbeat"]);
    }

    std::fs::remove_file(root.join("habits/heartbeat.md")).unwrap();
    let (_, daemon) = open(&root, at("2026-12-10T09:00:00Z"));
    let model = Recorder::new();
    let report = scheduler_for(&daemon, &model).tick();
    assert!(report.habits_ran.is_empty(), "{report:?}");
    assert_eq!(model.count(), 0);
    assert_eq!(stored_habit(&daemon, "heartbeat"), None);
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
