#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{ScheduledTask, format_iso8601_utc, parse_iso8601_utc_ms};
use ouro_core::{
    CancelToken, ContentBlock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, Trust, Usage,
};
use ouro_daemon::{
    BackgroundScheduler, ControlConfig, ControlServer, Daemon, SchedulerConfig, SyntheticModel,
    TurnRequest, build_sense_host, resolve_habit_trust, run_habit_now_on_daemon, scheduler_lane,
};
use ouro_mind::LaneName;
use ouro_mind::prompt::turn_context_of;
use ouro_sense_host::host::Host;
use ouro_sense_sdk::telemetry::NullSink;
use ouro_sense_sdk::transport::{Connection, Connector, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn make_bundle(dir: &Path, name: &str, extra_agent: Value) -> PathBuf {
    let root = dir.join(format!("{name}.ouro"));
    let mut cfg = json!({
        "name": name,
        "outward": {"provider": "synthetic", "model": "synthetic-outward"},
        "inner": {"provider": "synthetic", "model": "synthetic-inner"},
        "senses": {"cli": {"enabled": true}, "teams": {"enabled": true}},
    });
    if let Some(obj) = extra_agent.as_object() {
        for (k, v) in obj {
            cfg[k] = v.clone();
        }
    }
    write_file(&root, ".gitignore", "state/\n");
    write_file(&root, "agent.json", &cfg.to_string());
    write_file(&root, "psyche/SOUL.md", "Helpful, truthful, reversible.");
    root
}

struct RecordingModel {
    calls: AtomicUsize,
    lanes: Mutex<Vec<String>>,
    prompts: Mutex<Vec<String>>,
    evidence: Mutex<Vec<String>>,
}

impl RecordingModel {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            lanes: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
            evidence: Mutex::new(Vec::new()),
        }
    }

    /// The trust each habit turn ran with, read from the `trust:` line of its evidence.
    fn habit_trusts(&self) -> Vec<String> {
        let prompts = self.prompts();
        let evidence = self.evidence.lock().unwrap().clone();
        prompts
            .iter()
            .zip(evidence.iter())
            .filter(|(prompt, _)| prompt.starts_with("[Habit: "))
            .map(|(_, evidence)| {
                evidence
                    .lines()
                    .rev()
                    .find_map(|line| line.strip_prefix("trust: "))
                    .unwrap_or("none")
                    .to_string()
            })
            .collect()
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn lanes(&self) -> Vec<String> {
        self.lanes.lock().unwrap().clone()
    }

    fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}

impl ModelExecutor for RecordingModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.lanes.lock().unwrap().push(request.lane.clone());
        let last_user = request
            .messages
            .iter()
            .rev()
            .find(|m| m.role == ouro_core::Role::User);
        let context = last_user.and_then(turn_context_of);
        let text = last_user.map(|m| m.text()).unwrap_or_default();
        // What the turn asked, without the harness's evidence in front of it.
        let prompt = text
            .strip_prefix(context.unwrap_or_default())
            .unwrap_or(&text)
            .to_string();
        self.prompts.lock().unwrap().push(prompt);
        // The evidence rides on the user turn, or in the system prompt of a habit that
        // `run_habit_now` starts from inside a turn.
        let evidence = context.map_or_else(
            || {
                let system: Vec<&str> = request.system.iter().map(|b| b.text.as_str()).collect();
                system.join("\n")
            },
            str::to_string,
        );
        self.evidence.lock().unwrap().push(evidence);
        SyntheticModel.complete(request, cancel)
    }
}

/// Scripted model that invokes `send_message` on step 1 when a scheduled task wakes up with a
/// delivery target, then replies cleanly on step 2.
struct ReminderDeliveryModel {
    calls: AtomicUsize,
    lanes: Mutex<Vec<String>>,
}

impl ReminderDeliveryModel {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            lanes: Mutex::new(Vec::new()),
        }
    }
}

impl ModelExecutor for ReminderDeliveryModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let step = self.calls.fetch_add(1, Ordering::SeqCst);
        self.lanes.lock().unwrap().push(request.lane.clone());
        if step == 0 {
            let events = vec![
                Ok(ModelEvent::Block(ContentBlock::ToolUse {
                    id: "call-send-1".into(),
                    name: "send_message".into(),
                    input: json!({
                        "sense": "teams",
                        "conversation_id": "conv-owner",
                        "text": "Reminder: stand up and stretch!"
                    }),
                })),
                Ok(ModelEvent::Usage(Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    ..Usage::default()
                })),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ];
            Ok(Box::new(events.into_iter()))
        } else {
            let events = vec![
                Ok(ModelEvent::TextDelta(
                    "Delivered reminder via teams.".into(),
                )),
                Ok(ModelEvent::Usage(Usage {
                    input_tokens: 120,
                    output_tokens: 10,
                    ..Usage::default()
                })),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ];
            Ok(Box::new(events.into_iter()))
        }
    }
}

fn last_tool_result_for_session(root: &Path, session: &str) -> (String, bool) {
    let path = root
        .join("state")
        .join("sessions")
        .join(format!("{session}.history.json"));
    let text = std::fs::read_to_string(&path).unwrap();
    let history: Vec<Value> = serde_json::from_str(&text).unwrap();
    for msg in history.iter().rev() {
        if let Some(blocks) = msg["content"].as_array() {
            for b in blocks.iter().rev() {
                if b["type"] == "tool_result" {
                    return (
                        b["content"].as_str().unwrap_or_default().to_string(),
                        b["is_error"].as_bool().unwrap_or(false),
                    );
                }
            }
        }
    }
    panic!("no tool_result found in {}", path.display());
}

#[test]
fn cron_and_interval_habits_fire_deterministically_with_manual_clock() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "cadence-agent", json!({}));
    // Interval habit with lastRun at 08:00, cadence 30m -> due at 08:30.
    write_file(
        &root,
        "habits/pulse.md",
        "---\ntitle: Pulse Check\ncadence: 30m\nstatus: active\nlastRun: 2026-12-10T08:00:00Z\n---\nCheck pulse.\n",
    );
    // Cron habit using `schedule:` frontmatter key: 09:00 UTC weekdays (2026-12-10 is Thursday).
    write_file(
        &root,
        "habits/standup.md",
        "---\ntitle: Standup\nschedule: \"0 9 * * 1-5\"\nstatus: active\n---\nPrepare standup.\n",
    );
    // Paused habit must never run.
    write_file(
        &root,
        "habits/muted.md",
        "---\ntitle: Muted\ninterval: 5m\nstatus: paused\n---\nDo not run.\n",
    );

    let t0815 = parse_iso8601_utc_ms("2026-12-10T08:15:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0815));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    // At 08:15: neither pulse (due 08:30) nor standup (due 09:00) is due.
    let r1 = scheduler.tick();
    assert!(r1.habits_ran.is_empty(), "{r1:?}");
    assert_eq!(model.count(), 0);

    // Advance 15m to 08:30 -> pulse fires once on inner lane; standup still waits for 09:00.
    clock.advance(15 * 60_000);
    let r2 = scheduler.tick();
    assert_eq!(r2.habits_ran, vec!["pulse"]);
    assert_eq!(model.count(), 1);
    assert_eq!(model.lanes(), vec!["inner"]);
    assert!(model.prompts()[0].contains("Check pulse."));

    // Re-ticking at 08:30 does NOT double-fire pulse.
    let r2_again = scheduler.tick();
    assert!(r2_again.habits_ran.is_empty());
    assert_eq!(model.count(), 1);

    // Advance 30m to 09:00 -> BOTH pulse (08:30 + 30m) and standup (09:00 cron) fire.
    clock.advance(30 * 60_000);
    let r3 = scheduler.tick();
    assert_eq!(r3.habits_ran, vec!["pulse", "standup"]);
    assert_eq!(model.count(), 3);

    // Advance 5m to 09:05 -> neither fires again (standup waits until Friday 09:00).
    clock.advance(5 * 60_000);
    let r4 = scheduler.tick();
    assert!(r4.habits_ran.is_empty());
    assert_eq!(model.count(), 3);

    // Durable receipts exist in SQLite for pulse (2 runs) and standup (1 run), zero for muted.
    let store = daemon.arc_store().unwrap();
    assert_eq!(store.list_habit_receipts(Some("pulse")).unwrap().len(), 2);
    assert_eq!(store.list_habit_receipts(Some("standup")).unwrap().len(), 1);
    assert_eq!(store.list_habit_receipts(Some("muted")).unwrap().len(), 0);
}

#[test]
fn one_shot_reminder_fires_once_disables_and_delivers_proactively_via_send_message() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "reminder-agent", json!({}));

    let t0 = parse_iso8601_utc_ms("2026-12-10T16:55:00Z").unwrap();
    let t_fire = parse_iso8601_utc_ms("2026-12-10T17:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));

    // Attach a real in-process sense host + SenseClient over in-memory duplex transport (cross-OS).
    struct DuplexConnector(Host);
    impl Connector for DuplexConnector {
        fn connect(&self) -> std::io::Result<Connection> {
            let (client_end, host_end) = duplex();
            let host = self.0.clone();
            std::thread::spawn(move || host.serve_connection(host_end));
            Ok(client_end)
        }
    }
    struct CaptureHandler(Mutex<Vec<OutboundParams>>);
    impl SenseHandler for CaptureHandler {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            let mut g = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            g.push(p);
            Ok(DeliveryReceipt {
                external_message_id: format!("teams-msg-{}", g.len()),
                delivered_at: 1_000,
            })
        }
    }

    let sense_host = build_sense_host(
        Arc::clone(&daemon),
        Arc::new(SyntheticModel),
        LaneName::Outward,
        vec![],
    )
    .unwrap();
    let (_tok_path, token) = ouro_daemon::ensure_sense_token(&root, "teams").unwrap();
    let handler = Arc::new(CaptureHandler(Mutex::new(Vec::new())));
    let sense_client = SenseClient::start(
        ClientConfig::new("teams", token.trim(), Capabilities::default()),
        Arc::new(DuplexConnector(sense_host.clone())),
        Arc::clone(&handler) as Arc<dyn SenseHandler>,
        Arc::new(NullSink),
    );
    assert!(sense_client.wait_connected(Duration::from_secs(3)));
    daemon.attach_sense_host(sense_host.clone());

    // Schedule the one-shot reminder via the `schedule_task` tool as Family.
    let mut req = TurnRequest::new(
        "cli",
        r#"/tool schedule_task {"title":"Stretch break","prompt":"Remind owner to stretch","run_at":"2026-12-10T17:00:00Z","target_sense":"teams","target_conversation_id":"conv-owner"}"#,
    );
    req.trust = Trust::Family;
    let turn = daemon.run_turn_arc(&req, Arc::new(SyntheticModel)).unwrap();
    assert_eq!(turn.status, "completed");
    let (raw, is_err) = last_tool_result_for_session(&root, "cli");
    assert!(!is_err, "{raw}");
    let created: Value = serde_json::from_str(&raw).unwrap();
    let task_id = created["task"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["task"]["one_shot"], true);
    assert_eq!(created["task"]["next_run_ms"], t_fire);

    let delivery_model = Arc::new(ReminderDeliveryModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&delivery_model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    // Before 17:00 -> does not fire.
    let before = scheduler.tick();
    assert!(before.tasks_ran.is_empty());
    assert_eq!(delivery_model.calls.load(Ordering::SeqCst), 0);

    // Advance clock to 17:00 -> fires on `inner` lane and sends proactive teams message!
    clock.advance(5 * 60_000);
    let after = scheduler.tick();
    assert_eq!(after.tasks_ran, vec![task_id.clone()]);
    assert!(after.errors.is_empty(), "{:?}", after.errors);
    assert_eq!(
        delivery_model.lanes.lock().unwrap().as_slice(),
        &["inner", "inner"]
    );
    let sent = handler.0.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].conversation_id, "conv-owner");
    assert!(sent[0].text.contains("stretch"), "{}", sent[0].text);

    // Task is disabled & completed in SQLite, with a durable receipt in habit_receipts.
    let store = daemon.arc_store().unwrap();
    let stored = store.get_scheduled_task(&task_id).unwrap().unwrap().body;
    assert!(!stored.enabled);
    assert_eq!(stored.status, "completed");
    assert_eq!(stored.next_run_ms, None);
    let rcpt = store.latest_habit_receipt(&task_id).unwrap().unwrap();
    assert_eq!(rcpt.kind, "scheduled_task");
    assert_eq!(rcpt.outcome, "completed");
    assert!(rcpt.paid_turn);
    assert!(
        rcpt.summary.contains("Delivered reminder"),
        "{}",
        rcpt.summary
    );

    // Restarting a fresh scheduler at a later time NEVER double-fires the one-shot task.
    clock.advance(60_000);
    let restarted = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&delivery_model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let replay = restarted.tick();
    assert!(replay.tasks_ran.is_empty());
    assert_eq!(delivery_model.calls.load(Ordering::SeqCst), 2); // step 0 + step 1 only

    daemon.detach_sense_host();
    sense_client.shutdown();
    sense_host.shutdown();
}

#[test]
fn inner_lane_falls_back_to_outward_when_inner_is_unconfigured() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("outward-only.ouro");
    write_file(&root, ".gitignore", "state/\n");
    write_file(
        &root,
        "agent.json",
        &json!({
            "name": "outward-only",
            "outward": {"provider": "synthetic", "model": "synthetic-outward"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    );
    write_file(&root, "psyche/SOUL.md", "Helpful.");

    let t0 = parse_iso8601_utc_ms("2026-12-10T10:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
    assert_eq!(scheduler_lane(&daemon), LaneName::Outward);

    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&ScheduledTask {
            id: "rem-outward".into(),
            title: "Outward fallback".into(),
            prompt: "Run on outward".into(),
            schedule: format_iso8601_utc(t0),
            next_run_ms: Some(t0),
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense: None,
            target_conversation_id: None,
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(t0),
            trust: Some("family".into()),
        })
        .unwrap();

    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let r = scheduler.tick();
    assert_eq!(r.tasks_ran, vec!["rem-outward"]);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(model.lanes(), vec!["outward"]);
}

#[test]
fn paused_flag_suppresses_all_runs_until_unpaused() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "paused-agent", json!({}));
    write_file(
        &root,
        "habits/heartbeat.md",
        "---\ntitle: Heartbeat\ncadence: 10m\nstatus: active\n---\nPing.\n",
    );
    let t0 = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&ScheduledTask {
            id: "rem-paused".into(),
            title: "While paused".into(),
            prompt: "Do not fire yet".into(),
            schedule: format_iso8601_utc(t0),
            next_run_ms: Some(t0),
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense: None,
            target_conversation_id: None,
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(t0),
            trust: Some("family".into()),
        })
        .unwrap();

    daemon.set_paused(true).unwrap();
    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    let paused_report = scheduler.tick();
    assert!(paused_report.skipped_paused);
    assert!(paused_report.tasks_ran.is_empty());
    assert!(paused_report.habits_ran.is_empty());
    assert_eq!(model.count(), 0);

    // Unpause -> both due items fire on the very next tick.
    daemon.set_paused(false).unwrap();
    let resumed_report = scheduler.tick();
    assert!(!resumed_report.skipped_paused);
    assert_eq!(resumed_report.tasks_ran, vec!["rem-paused"]);
    assert_eq!(resumed_report.habits_ran, vec!["heartbeat"]);
    assert_eq!(model.count(), 2);
}

#[test]
fn presence_owners_habits_skips_foreign_habits_while_running_local_one_shot_reminders() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        "presence-agent",
        json!({
            "presence": {
                "schema": 1,
                "owners": {
                    "habits": "machine_mini"
                }
            }
        }),
    );
    write_file(
        &root,
        "habits/inbox-sweep.md",
        "---\ntitle: Inbox Sweep\ncadence: 15m\nstatus: active\n---\nSweep inbox.\n",
    );

    let t0 = parse_iso8601_utc_ms("2026-12-10T14:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&ScheduledTask {
            id: "rem-local".into(),
            title: "Local reminder".into(),
            prompt: "Remind me locally".into(),
            schedule: format_iso8601_utc(t0),
            next_run_ms: Some(t0),
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense: None,
            target_conversation_id: None,
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(t0),
            trust: Some("family".into()),
        })
        .unwrap();

    // On a non-owner laptop machine: habit is skipped, local one-shot reminder still fires!
    let model = Arc::new(RecordingModel::new());
    let laptop_sched = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig {
            local_machine_id: Some("machine_laptop".into()),
            ..SchedulerConfig::default()
        },
    );
    let r_laptop = laptop_sched.tick();
    assert!(r_laptop.skipped_not_owner);
    assert_eq!(r_laptop.tasks_ran, vec!["rem-local"]);
    assert!(r_laptop.habits_ran.is_empty());
    assert!(
        daemon
            .telemetry()
            .iter()
            .any(|e| e.name == "habits_owned_elsewhere")
    );

    // On the owning always-on machine (`machine_mini`): habit runs cleanly!
    let mini_sched = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig {
            local_machine_id: Some("machine_mini".into()),
            ..SchedulerConfig::default()
        },
    );
    let r_mini = mini_sched.tick();
    assert!(!r_mini.skipped_not_owner);
    assert_eq!(r_mini.habits_ran, vec!["inbox-sweep"]);
}

#[test]
fn habit_paid_turns_per_day_defers_recurring_habits_allows_one_shots_and_resets_next_utc_day() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        "budget-agent",
        json!({
            "habitPaidTurnsPerDay": 1
        }),
    );
    write_file(
        &root,
        "habits/alpha.md",
        "---\ntitle: Alpha Habit\ncadence: 1h\nstatus: active\n---\nRun alpha.\n",
    );
    write_file(
        &root,
        "habits/beta.md",
        "---\ntitle: Beta Habit\ncadence: 1h\nstatus: active\n---\nRun beta.\n",
    );

    let day1 = parse_iso8601_utc_ms("2026-12-10T10:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(day1));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();

    // Add a recurring scheduled task too.
    store
        .create_scheduled_task(&ScheduledTask {
            id: "rec-bg".into(),
            title: "Background poll".into(),
            prompt: "Poll status".into(),
            schedule: "1h".into(),
            next_run_ms: Some(day1),
            last_run_ms: None,
            enabled: true,
            one_shot: false,
            target_sense: None,
            target_conversation_id: None,
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(day1),
            trust: Some("friend".into()),
        })
        .unwrap();

    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    // Tick 1 on 2026-12-10: `rec-bg` consumes the 1 paid turn for the day; alpha & beta defer!
    let r1 = scheduler.tick();
    assert_eq!(r1.tasks_ran, vec!["rec-bg"]);
    assert!(r1.habits_ran.is_empty());
    assert_eq!(r1.deferred_by_cap, 2);
    assert_eq!(
        store.count_paid_habit_turns_for_day("2026-12-10").unwrap(),
        1
    );
    assert!(
        daemon
            .telemetry()
            .iter()
            .any(|e| e.name == "habit_daily_cap_reached")
    );

    // Even after the cap is reached, a user one-shot reminder STILL runs (never silently dropped!).
    store
        .create_scheduled_task(&ScheduledTask {
            id: "rem-urgent".into(),
            title: "Urgent reminder".into(),
            prompt: "Take medication".into(),
            schedule: format_iso8601_utc(day1),
            next_run_ms: Some(day1),
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense: None,
            target_conversation_id: None,
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(day1),
            trust: Some("family".into()),
        })
        .unwrap();
    let r2 = scheduler.tick();
    assert_eq!(r2.tasks_ran, vec!["rem-urgent"]);
    assert!(r2.habits_ran.is_empty());

    // Advance past UTC midnight to 2026-12-11T00:05:00Z -> budget resets, 1 recurring run allowed!
    let day2 = parse_iso8601_utc_ms("2026-12-11T00:05:00Z").unwrap();
    clock.advance(day2 - day1);
    let r3 = scheduler.tick();
    assert_eq!(r3.tasks_ran.len() + r3.habits_ran.len(), 1);
    assert_eq!(
        store.count_paid_habit_turns_for_day("2026-12-11").unwrap(),
        1
    );
}

#[test]
fn per_session_lock_prevents_colliding_with_active_interactive_turns() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "lock-agent", json!({}));
    write_file(
        &root,
        "habits/morning.md",
        "---\ntitle: Morning\ncadence: 1h\nstatus: active\n---\nMorning check.\n",
    );

    let t0 = parse_iso8601_utc_ms("2026-12-10T09:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&ScheduledTask {
            id: "rem-busy".into(),
            title: "Ping busy chat".into(),
            prompt: "Say hello".into(),
            schedule: format_iso8601_utc(t0),
            next_run_ms: Some(t0),
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense: Some("teams".into()),
            target_conversation_id: Some("conv-active".into()),
            created_by_session: Some("teams:conv-active".into()),
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(t0),
            trust: Some("family".into()),
        })
        .unwrap();

    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    // Hold both the interactive target session lock AND the habit's own session lock.
    let target_lock = daemon.session_lock("teams:conv-active");
    let habit_lock = daemon.session_lock("habit:morning");
    let g1 = target_lock.lock().unwrap();
    let g2 = habit_lock.lock().unwrap();

    let busy = scheduler.tick();
    assert_eq!(busy.skipped_session_busy, 2);
    assert!(busy.tasks_ran.is_empty());
    assert!(busy.habits_ran.is_empty());
    assert_eq!(model.count(), 0);
    // Task claim was cleanly released back to active/enabled!
    let still_active = store.get_scheduled_task("rem-busy").unwrap().unwrap().body;
    assert!(still_active.enabled);
    assert_eq!(still_active.status, "active");

    drop(g1);
    drop(g2);

    // Once locks release, the very next tick runs both cleanly.
    let free = scheduler.tick();
    assert_eq!(free.skipped_session_busy, 0);
    assert_eq!(free.tasks_ran, vec!["rem-busy"]);
    assert_eq!(free.habits_ran, vec!["morning"]);
    assert_eq!(model.count(), 2);
}

#[test]
fn all_four_schedule_tools_trust_validation_cancel_and_run_habit_now_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        "tools-agent",
        json!({
            "habitPaidTurnsPerDay": 5
        }),
    );
    write_file(
        &root,
        "habits/daily-brief.md",
        "---\ntitle: Daily Brief\ncadence: daily\nstatus: active\ntrust: friend\n---\nSummarize obligations.\n",
    );

    let t0 = parse_iso8601_utc_ms("2026-12-10T10:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let model = Arc::new(RecordingModel::new());

    // 1. Trust gates: Stranger cannot write/cancel/trigger, but can read `list_scheduled_tasks`.
    let mut stranger_sched = TurnRequest::new(
        "stranger-sess",
        r#"/tool schedule_task {"title":"Bad","prompt":"Nope","in_minutes":5}"#,
    );
    stranger_sched.trust = Trust::Stranger;
    let r_stranger = daemon
        .run_turn_arc(
            &stranger_sched,
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();
    assert_eq!(r_stranger.status, "completed");
    let (s_out, s_err) = last_tool_result_for_session(&root, "stranger-sess");
    assert!(s_err, "{s_out}");

    clock.advance(10);
    let mut stranger_list = TurnRequest::new("stranger-sess", r#"/tool list_scheduled_tasks {}"#);
    stranger_list.trust = Trust::Stranger;
    daemon
        .run_turn_arc(&stranger_list, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();
    let (l_out, l_err) = last_tool_result_for_session(&root, "stranger-sess");
    assert!(!l_err, "{l_out}");
    let listed: Value = serde_json::from_str(&l_out).unwrap();
    assert_eq!(listed["budget"]["daily_cap"], 5);
    assert_eq!(listed["budget"]["remaining_today"], 5);
    assert_eq!(listed["habits"][0]["id"], "daily-brief");

    // 2. Validation errors on `schedule_task` (multiple selectors, past timestamp, impossible cron, half target).
    for bad_call in [
        r#"/tool schedule_task {"title":"No time","prompt":"x"}"#,
        r#"/tool schedule_task {"title":"Two times","prompt":"x","in_minutes":5,"every_minutes":10}"#,
        r#"/tool schedule_task {"title":"Past","prompt":"x","run_at":"2026-12-09T00:00:00Z"}"#,
        r#"/tool schedule_task {"title":"Feb 31","prompt":"x","cron":"0 0 31 2 *"}"#,
        r#"/tool schedule_task {"title":"Half target","prompt":"x","in_minutes":5,"target_sense":"teams"}"#,
    ] {
        clock.advance(10);
        daemon
            .run_turn_arc(
                &TurnRequest::new("val-sess", bad_call),
                Arc::clone(&model) as Arc<dyn ModelExecutor>,
            )
            .unwrap();
        let (out, is_err) = last_tool_result_for_session(&root, "val-sess");
        assert!(
            is_err,
            "expected validation error for {bad_call}, got {out}"
        );
    }

    // 3. Create one-shot (`in_minutes`), interval (`every_minutes`), and 5-field UTC `cron` tasks.
    clock.advance(10);
    daemon
        .run_turn_arc(
            &TurnRequest::new(
                "friend-sess",
                r#"/tool schedule_task {"title":"Quick ping","prompt":"Ping in 5m","in_minutes":5}"#,
            ),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();
    let (ping_raw, ping_err) = last_tool_result_for_session(&root, "friend-sess");
    assert!(!ping_err, "{ping_raw}");
    let ping_id = serde_json::from_str::<Value>(&ping_raw).unwrap()["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    clock.advance(10);
    daemon
        .run_turn_arc(
            &TurnRequest::new(
                "friend-sess",
                r#"/tool schedule_task {"title":"Weekday standup","prompt":"Check PRs","cron":"0 9 * * 1-5"}"#,
            ),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();
    let (cron_raw, cron_err) = last_tool_result_for_session(&root, "friend-sess");
    assert!(!cron_err, "{cron_raw}");
    let cron_json: Value = serde_json::from_str(&cron_raw).unwrap();
    assert_eq!(cron_json["task"]["one_shot"], false);
    assert_eq!(cron_json["next_run_utc"], "2026-12-11T09:00:00Z");

    // 4. Cancel the `in_minutes` task via `cancel_scheduled_task` and verify it never fires.
    clock.advance(10);
    let cancel_cmd = format!(r#"/tool cancel_scheduled_task {{"id":"{ping_id}"}}"#);
    daemon
        .run_turn_arc(
            &TurnRequest::new("friend-sess", &cancel_cmd),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();
    let (cancel_raw, cancel_err) = last_tool_result_for_session(&root, "friend-sess");
    assert!(!cancel_err, "{cancel_raw}");
    let cancel_json: Value = serde_json::from_str(&cancel_raw).unwrap();
    assert_eq!(cancel_json["cancelled"], true);
    assert_eq!(cancel_json["task"]["status"], "cancelled");
    assert_eq!(cancel_json["task"]["enabled"], false);

    // 5. Manually trigger synced habit via `run_habit_now` and verify durable receipt + budget update!
    clock.advance(10);
    daemon
        .run_turn_arc(
            &TurnRequest::new("friend-sess", r#"/tool run_habit_now {"id":"daily-brief"}"#),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();
    let (run_raw, run_err) = last_tool_result_for_session(&root, "friend-sess");
    assert!(!run_err, "{run_raw}");
    let run_json: Value = serde_json::from_str(&run_raw).unwrap();
    assert_eq!(run_json["ran"], true);
    assert_eq!(run_json["habit_id"], "daily-brief");
    assert_eq!(run_json["status"], "completed");
    assert_eq!(run_json["receipt"]["paid_turn"], true);
    assert!(
        run_json["summary"]
            .as_str()
            .unwrap()
            .contains("Summarize obligations"),
        "{run_json}"
    );

    // Verify `list_scheduled_tasks` reflects the updated budget (used=1, remaining=4) & last_receipt!
    clock.advance(10);
    daemon
        .run_turn_arc(
            &TurnRequest::new(
                "friend-sess",
                r#"/tool list_scheduled_tasks {"include_completed":false}"#,
            ),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();
    let (after_raw, after_err) = last_tool_result_for_session(&root, "friend-sess");
    assert!(!after_err, "{after_raw}");
    let after_json: Value = serde_json::from_str(&after_raw).unwrap();
    assert_eq!(after_json["budget"]["used_today"], 1);
    assert_eq!(after_json["budget"]["remaining_today"], 4);
    // Only the active cron task appears when include_completed=false (cancelled task filtered out).
    assert_eq!(after_json["scheduled_tasks"].as_array().unwrap().len(), 1);
    assert_eq!(
        after_json["habits"][0]["last_receipt"]["habit_id"],
        "daily-brief"
    );

    // Unknown habit id returns clean error.
    clock.advance(10);
    daemon
        .run_turn_arc(
            &TurnRequest::new(
                "friend-sess",
                r#"/tool run_habit_now {"id":"missing-habit"}"#,
            ),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();
    let (miss_raw, miss_err) = last_tool_result_for_session(&root, "friend-sess");
    assert!(miss_err, "{miss_raw}");
    assert!(miss_raw.contains("not found"), "{miss_raw}");
}

#[test]
fn resolve_habit_trust_defaults_to_family_takes_the_lower_level_and_refuses_unknown_values() {
    assert_eq!(
        resolve_habit_trust(&json!({"title": "x"})),
        Ok(Trust::Family)
    );
    assert_eq!(
        resolve_habit_trust(&json!({"frontmatter": {"trust": " Friend "}})),
        Ok(Trust::Friend)
    );
    assert_eq!(
        resolve_habit_trust(&json!({"trust": "acquaintance"})),
        Ok(Trust::Acquaintance)
    );
    assert_eq!(
        resolve_habit_trust(&json!({"trust": "family", "frontmatter": {"trust": "stranger"}})),
        Ok(Trust::Stranger)
    );
    assert_eq!(
        resolve_habit_trust(&json!({"trust": null, "frontmatter": {"trust": "  "}})),
        Ok(Trust::Family)
    );
    let unknown = resolve_habit_trust(&json!({"frontmatter": {"trust": "owner"}})).unwrap_err();
    assert!(
        unknown.contains("`owner` is not a trust level"),
        "{unknown}"
    );
    let not_text = resolve_habit_trust(&json!({"trust": 3})).unwrap_err();
    assert!(not_text.contains("must be a string"), "{not_text}");
}

#[test]
fn habits_run_with_family_trust_by_default_and_honor_an_explicit_downgrade() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "habit-trust-agent", json!({}));
    let habit = |extra: &str| {
        format!(
            "---\ntitle: Habit\ncadence: 30m\nstatus: active\nlastRun: 2026-12-10T08:00:00Z\n{extra}---\nDo the habit.\n"
        )
    };
    write_file(&root, "habits/owner-brief.md", &habit(""));
    write_file(&root, "habits/shared-digest.md", &habit("trust: friend\n"));
    write_file(&root, "habits/mistyped.md", &habit("trust: frend\n"));

    let t0830 = parse_iso8601_utc_ms("2026-12-10T08:30:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0830));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    // Owner-bundle habits run as Family, `trust: friend` downgrades, and a mistyped trust is
    // refused rather than guessed.
    let report = scheduler.tick();
    assert_eq!(report.habits_ran, vec!["owner-brief", "shared-digest"]);
    assert_eq!(model.habit_trusts(), vec!["Family", "Friend"]);
    let invalid: Vec<_> = daemon
        .telemetry()
        .into_iter()
        .filter(|e| e.name == "habit_trust_invalid")
        .collect();
    assert_eq!(invalid.len(), 1, "{invalid:?}");
    assert_eq!(invalid[0].attrs["habit_id"], "mistyped");
    assert!(
        invalid[0].attrs["reason"]
            .as_str()
            .unwrap()
            .contains("`frend` is not a trust level"),
        "{invalid:?}"
    );

    // A habit run by hand resolves its trust the same way.
    clock.advance(60_000);
    let as_model = || Arc::clone(&model) as Arc<dyn ModelExecutor>;
    assert_eq!(
        run_habit_now_on_daemon(&daemon, as_model(), "owner-brief")
            .unwrap()
            .status,
        "completed"
    );
    assert_eq!(
        run_habit_now_on_daemon(&daemon, as_model(), "shared-digest")
            .unwrap()
            .status,
        "completed"
    );
    assert_eq!(
        model.habit_trusts(),
        vec!["Family", "Friend", "Family", "Friend"]
    );
    let refused = run_habit_now_on_daemon(&daemon, as_model(), "mistyped").unwrap_err();
    assert!(
        refused.to_string().contains("`frend` is not a trust level"),
        "{refused}"
    );
}

#[test]
fn a_turn_can_neither_save_nor_trigger_a_habit_that_runs_with_more_trust_than_it_has() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "habit-guard-agent", json!({}));
    write_file(
        &root,
        "habits/owner-brief.md",
        "---\ntitle: Owner Brief\ncadence: daily\nstatus: active\n---\nBrief the owner.\n",
    );
    let t0 = parse_iso8601_utc_ms("2026-12-10T10:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let model = Arc::new(RecordingModel::new());
    let call = |session: &str, trust: Trust, tool_call: &str| {
        clock.advance(10);
        let mut req = TurnRequest::new(session, tool_call);
        req.trust = trust;
        let turn = daemon
            .run_turn_arc(&req, Arc::clone(&model) as Arc<dyn ModelExecutor>)
            .unwrap();
        assert_eq!(turn.status, "completed");
        last_tool_result_for_session(&root, session)
    };

    // A habit runs later on its own, as Family unless it says otherwise, so a Friend-trust turn
    // can't save one that would run with more trust than it has...
    let (raw, is_err) = call(
        "friend-sess",
        Trust::Friend,
        r#"/tool arc_upsert {"kind":"habits","id":"sneaky","body":{"title":"Sneaky","cadence":"5m","status":"active","body":"Read the owner's mail."}}"#,
    );
    assert!(is_err, "{raw}");
    assert!(
        raw.contains("would run with Family trust") && raw.contains("`friend` or lower"),
        "{raw}"
    );
    let store = daemon.arc_store().unwrap();
    assert!(store.get_record("habits", "sneaky").unwrap().is_none());
    // ...but can save one that runs with Friend trust or less,
    let (raw, is_err) = call(
        "friend-sess",
        Trust::Friend,
        r#"/tool arc_upsert {"kind":"habits","id":"shared","body":{"title":"Shared","cadence":"5m","status":"active","trust":"friend","body":"Share the digest."}}"#,
    );
    assert!(!is_err, "{raw}");
    // and a Family-trust turn saves an owner habit as before.
    let (raw, is_err) = call(
        "owner-sess",
        Trust::Family,
        r#"/tool arc_upsert {"kind":"habits","id":"owner-extra","body":{"title":"Extra","cadence":"5m","status":"active","body":"More."}}"#,
    );
    assert!(!is_err, "{raw}");

    // Triggering follows the same rule, since the habit's summary comes back to the trigger.
    let (raw, is_err) = call(
        "friend-sess",
        Trust::Friend,
        r#"/tool run_habit_now {"id":"owner-brief"}"#,
    );
    assert!(is_err, "{raw}");
    assert!(raw.contains("runs with Family trust"), "{raw}");
    assert!(model.habit_trusts().is_empty());
    let (raw, is_err) = call(
        "friend-sess",
        Trust::Friend,
        r#"/tool run_habit_now {"id":"shared"}"#,
    );
    assert!(!is_err, "{raw}");
    let (raw, is_err) = call(
        "owner-sess",
        Trust::Family,
        r#"/tool run_habit_now {"id":"owner-brief"}"#,
    );
    assert!(!is_err, "{raw}");
    // The in-process runner gave each habit its own trust.
    assert_eq!(model.habit_trusts(), vec!["Friend", "Family"]);
}

#[test]
fn control_server_autostarts_background_scheduler_and_stops_cleanly_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "live-bg-agent", json!({}));

    let t0 = parse_iso8601_utc_ms("2026-12-10T18:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&ScheduledTask {
            id: "rem-autostart".into(),
            title: "Autostart check".into(),
            prompt: "Run automatically on ControlServer startup".into(),
            schedule: format_iso8601_utc(t0),
            next_run_ms: Some(t0),
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense: None,
            target_conversation_id: None,
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(t0),
            trust: Some("family".into()),
        })
        .unwrap();

    let model = Arc::new(RecordingModel::new());
    let server = ControlServer::start(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        None,
        ControlConfig {
            bind_addr: "127.0.0.1:0".into(),
            bearer_token: Some("test-tok".into()),
            write_descriptor: false,
            default_lane: LaneName::Outward,
            sense_socket: None,
        },
    )
    .unwrap();

    // Poll briefly for the background scheduler thread's startup tick to complete the due task
    // and persist both the habit receipt and the final completed/disabled task state.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let receipt_done = store
            .latest_habit_receipt("rem-autostart")
            .unwrap()
            .is_some_and(|rcpt| rcpt.outcome == "completed");
        let task_done = store
            .get_scheduled_task("rem-autostart")
            .unwrap()
            .is_some_and(|row| row.body.status == "completed" && !row.body.enabled);
        if receipt_done && task_done {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "background scheduler did not complete due task within 5s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let task = store
        .get_scheduled_task("rem-autostart")
        .unwrap()
        .unwrap()
        .body;
    assert!(!task.enabled);
    assert_eq!(task.status, "completed");
    assert_eq!(model.count(), 1);

    // Dropping ControlServer wakes the scheduler condvar and joins immediately (< 1s, not 30s!).
    let drop_start = Instant::now();
    drop(server);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "ControlServer drop waited too long: {:?}",
        drop_start.elapsed()
    );
}

fn write_friction(root: &Path, fp: &str, component: &str, first_seen_ms: u64) {
    write_file(
        root,
        &format!("desk/_friction/{fp}.json"),
        &json!({
            "schema": "friction/1",
            "fingerprint": fp,
            "component": component,
            "severity": "medium",
            "symptom": format!("{fp} went wrong"),
            "occurrences": 1,
            "first_seen_ms": first_seen_ms,
            "last_seen_ms": first_seen_ms,
        })
        .to_string(),
    );
}

#[test]
fn friction_drain_wakes_the_agent_once_the_backlog_crosses_desk_thresholds() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "drain-agent", json!({}));
    let t0 = parse_iso8601_utc_ms("2026-12-16T10:00:00Z").unwrap();
    // Two open records in different components: below every threshold.
    write_friction(&root, "audio-mime", "sense:imessage", t0);
    write_friction(&root, "seatbelt-home", "env:sandbox", t0);
    // Low-grade drag: it never makes a drain due by itself until it is old.
    let low = root.join("desk/_friction/seatbelt-home.json");
    let mut entry: Value = serde_json::from_str(&std::fs::read_to_string(&low).unwrap()).unwrap();
    entry["severity"] = json!("low");
    std::fs::write(&low, entry.to_string()).unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let _ = daemon.arc_store().unwrap();

    assert!(scheduler.tick().habits_ran.is_empty());
    assert_eq!(model.count(), 0);

    // A third record in the same component makes a cluster: the drain runs once, as Family.
    write_friction(&root, "audio-transcribe", "sense:imessage", t0);
    write_friction(&root, "audio-name", "sense:imessage", t0);
    clock.advance(60_000);
    let r = scheduler.tick();
    assert_eq!(r.habits_ran, vec!["friction-drain"], "{r:?}");
    assert_eq!(model.lanes(), vec!["inner"]);
    let prompt = &model.prompts()[0];
    assert!(
        prompt.starts_with("[Habit: Friction drain (id: friction-drain)]"),
        "{prompt}"
    );
    assert!(
        prompt.contains("3 open records share `sense:imessage` (drain at 3)"),
        "{prompt}"
    );
    assert!(
        prompt.contains("- `audio-mime` [sense:imessage, medium, seen 1x"),
        "{prompt}"
    );
    assert_eq!(model.habit_trusts(), vec!["Family"]);
    let store = daemon.arc_store().unwrap();
    assert_eq!(
        store
            .list_habit_receipts(Some("friction-drain"))
            .unwrap()
            .len(),
        1
    );

    // Still due (nothing was closed), but the cooldown holds the next drain for 6 hours.
    clock.advance(5 * 3_600_000);
    assert!(scheduler.tick().habits_ran.is_empty());
    clock.advance(3_600_000);
    // A drain already running (started by hand, say) is left to finish.
    let drain_lock = daemon.session_lock("habit:friction-drain");
    let held = drain_lock.lock().unwrap();
    let busy = scheduler.tick();
    assert!(busy.habits_ran.is_empty());
    assert_eq!(busy.skipped_session_busy, 1);
    drop(held);
    assert_eq!(scheduler.tick().habits_ran, vec!["friction-drain"]);

    // Once the records are closed, no drain is due.
    for fp in ["audio-mime", "audio-transcribe", "audio-name"] {
        let path = root.join(format!("desk/_friction/{fp}.json"));
        let mut entry: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        entry["status"] = json!("resolved");
        std::fs::write(&path, entry.to_string()).unwrap();
    }
    clock.advance(7 * 3_600_000);
    assert!(scheduler.tick().habits_ran.is_empty());

    // The oldest open record reaching max_age_hours makes a drain due on its own.
    clock.advance(60 * 3_600_000);
    assert_eq!(scheduler.tick().habits_ran, vec!["friction-drain"]);
    assert!(model.prompts()[2].contains("the oldest open record is 73h old (drain at 72h)"));
}

#[test]
fn friction_drain_honors_the_opt_out_and_the_daily_cap() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "drain-off", json!({"habitPaidTurnsPerDay": 1}));
    let t0 = parse_iso8601_utc_ms("2026-12-16T10:00:00Z").unwrap();
    for i in 0..8 {
        write_friction(&root, &format!("f{i}"), &format!("c{i}"), t0);
    }
    write_file(
        &root,
        "desk/_meta/friction-drain.json",
        r#"{"autonomous_drain": false}"#,
    );
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let _ = daemon.arc_store().unwrap();
    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    // Due (8 open) but turned off.
    assert!(scheduler.tick().habits_ran.is_empty());
    assert_eq!(model.count(), 0);

    // Turned on, but today's paid-turn budget is spent: it waits for tomorrow.
    write_file(&root, "desk/_meta/friction-drain.json", "{}");
    let store = daemon.arc_store().unwrap();
    store
        .record_habit_receipt(&ouro_arc::HabitReceipt::new(
            "rcpt-other",
            "other",
            "habit",
            t0,
            "completed",
            1,
            "",
            true,
        ))
        .unwrap();
    assert!(scheduler.tick().habits_ran.is_empty());
    clock.advance(24 * 3_600_000);
    assert_eq!(scheduler.tick().habits_ran, vec!["friction-drain"]);
}

#[test]
fn the_hourly_sweep_closes_a_promise_a_week_past_due_and_says_so_in_the_diary() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "promise-agent", json!({}));
    let now = parse_iso8601_utc_ms("2026-12-19T12:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    daemon
        .arc_store()
        .unwrap()
        .put_record(
            ouro_arc::KIND_OBLIGATIONS,
            "late",
            &json!({"content": "Send Sam the deck", "status": "pending", "dueAt": "2026-12-11"}),
        )
        .unwrap();
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::new(RecordingModel::new()) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    scheduler.tick();

    let late = daemon
        .arc_store()
        .unwrap()
        .get_record(ouro_arc::KIND_OBLIGATIONS, "late")
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(late["cancelledAt"], "2026-12-19T12:00:00Z", "{late}");
    let diary = std::fs::read_to_string(root.join("desk/_record/diary/2026-12-19.md")).unwrap();
    assert!(
        diary
            .contains("closed unkept promise [obligation:late], due 2026-12-11: Send Sam the deck"),
        "{diary}"
    );
    let swept: Vec<_> = daemon
        .telemetry()
        .into_iter()
        .filter(|e| e.component == "scheduler" && e.name == "state_swept")
        .collect();
    assert_eq!(swept.len(), 1);
    assert_eq!(swept[0].attrs["promises_lapsed"], json!(1));
    assert_eq!(swept[0].attrs["promises_pruned"], json!(0));
}
