use ouro_arc::{
    HabitReceipt, KIND_HABITS, ScheduledTask, format_iso8601_utc, parse_iso8601_utc_ms,
};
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
    // Only the test's own habits run.
    write_file(
        &root,
        "habits/heartbeat.md",
        "---\ncadence: 30m\nstatus: paused\npause_reason: Testing other habits\npause_until: permanent\n---\nBeat.\n",
    );
    root
}

struct RecordingModel {
    calls: AtomicUsize,
    lanes: Mutex<Vec<String>>,
    prompts: Mutex<Vec<String>>,
    evidence: Mutex<Vec<String>>,
    systems: Mutex<Vec<String>>,
    never_stand_in: Mutex<Vec<Vec<String>>>,
    fails: std::sync::atomic::AtomicBool,
}

impl RecordingModel {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            lanes: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
            evidence: Mutex::new(Vec::new()),
            systems: Mutex::new(Vec::new()),
            never_stand_in: Mutex::new(Vec::new()),
            fails: false.into(),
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
                    .and_then(|line| line.split_whitespace().next())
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
        self.systems.lock().unwrap().push(
            request
                .system
                .iter()
                .map(|block| block.text.as_str())
                .collect(),
        );
        self.never_stand_in
            .lock()
            .unwrap()
            .push(request.never_stand_in.clone());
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
        if prompt.starts_with("Diagnose incident") {
            let mut tools: Vec<_> = request.tools.iter().map(|t| t.name.as_str()).collect();
            tools.sort_unstable();
            assert_eq!(tools, ["arc_query", "sense_status"]);
            assert!(request.system.iter().any(|b| b.text.contains("trust: Own")));
        }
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
        if self.fails.load(Ordering::SeqCst) {
            return Err(ModelError::ContextOverflow("too long".into()));
        }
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

pub fn last_tool_result_for_session(root: &Path, session: &str) -> (String, bool) {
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
        "---\ntitle: Muted\ninterval: 5m\nstatus: paused\npause_reason: Replaced\npause_until: permanent\n---\nDo not run.\n",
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
    assert!(
        model.prompts()[0].contains("report it with report_friction even if you found a way round")
    );
    assert!(model.prompts()[0].contains("mention the report in your result"));
    assert!(model.prompts()[0].contains("An ordinary empty answer, a wrong request"));

    // Re-ticking at 08:30 does NOT double-fire pulse.
    let r2_again = scheduler.tick();
    assert!(r2_again.habits_ran.is_empty());
    assert_eq!(model.count(), 1);

    // Advance 30m to 09:00 -> BOTH pulse (08:30 + 30m) and standup (09:00 cron) fire.
    clock.advance(30 * 60_000);
    let r3 = scheduler.tick();
    assert_eq!(r3.habits_ran, vec!["pulse", "standup"]);
    assert_eq!(model.count(), 3);
    assert!(
        model.prompts()[1].contains("report it with report_friction even if you found a way round")
    );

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
                other_message_ids: vec![],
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
    assert!(sense_client.wait_connected(crate::patience::PATIENCE));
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
            machine_id: None,
            peer_warnings: Default::default(),
            cut_off_sessions: Default::default(),
            made_for: None,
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
    assert!(
        model.prompts()[0].contains("report it with report_friction even if you found a way round")
    );
    assert!(model.prompts()[0].contains("mention the report in your result"));
    assert!(model.prompts()[0].contains("isn't a broken tool"));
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
            machine_id: None,
            peer_warnings: Default::default(),
            cut_off_sessions: Default::default(),
            made_for: None,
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

fn due_task(id: &str, at: u64, one_shot: bool) -> ScheduledTask {
    ScheduledTask {
        id: id.into(),
        title: id.into(),
        prompt: format!("Run {id}"),
        schedule: "1h".into(),
        next_run_ms: Some(at),
        last_run_ms: None,
        enabled: true,
        one_shot,
        target_sense: None,
        target_conversation_id: None,
        created_by_session: None,
        status: "active".into(),
        claim_token: None,
        claimed_at_ms: None,
        created_at_ms: Some(at),
        trust: Some("friend".into()),
        machine_id: None,
        made_for: None,
        peer_warnings: Default::default(),
        cut_off_sessions: Default::default(),
    }
}

#[test]
fn recipient_delivery_authority_reaches_typed_and_untargeted_scheduled_results() {
    let mut system = None;
    for sense in [
        Some("imessage"),
        Some("teams"),
        Some("telegram"),
        Some("ahp"),
        None,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path(), "delivery", json!({}));
        let clock = Arc::new(ManualClock::new(1_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
        let mut task = due_task("result", 1_000, true);
        task.target_sense = sense.map(str::to_owned);
        task.target_conversation_id = sense.map(|_| "synthetic-chat".into());
        task.prompt =
            "Finish the Desk card, then send the result to Nora's iMessage conversation.".into();
        daemon
            .arc_store()
            .unwrap()
            .create_scheduled_task(&task)
            .unwrap();
        let model = Arc::new(RecordingModel::new());
        let scheduler = BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
        let report = scheduler.tick();
        assert_eq!(report.tasks_ran, ["result"]);
        let systems = model.systems.lock().unwrap();
        assert_eq!(systems.len(), 1);
        let text = &systems[0];
        assert!(
            text.contains("Every delivery follows its recipient"),
            "{sense:?}"
        );
        assert!(
            text.contains("Keep Desk's required delivery form"),
            "{sense:?}"
        );
        assert!(
            !model
                .prompts()
                .join("\n")
                .contains("Writing to this personal chat")
        );
        if let Some(before) = &system {
            assert_eq!(before, text, "{sense:?}");
        } else {
            system = Some(text.clone());
        }
    }
}

/// Can't be reached until `back`.
struct ModelOut {
    inner: RecordingModel,
    back: std::sync::atomic::AtomicBool,
}

impl ModelExecutor for ModelOut {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        if self.back.load(Ordering::SeqCst) {
            return self.inner.complete(r, c);
        }
        Err(ModelError::Unavailable("down for now".into()))
    }
}

/// What such a task has to tell reaches no one else, so an outage longer than its three tries
/// must not end it.
#[test]
fn a_one_shot_that_tells_no_one_waits_out_a_model_that_cannot_answer() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "outage", json!({}));
    let start = parse_iso8601_utc_ms("2026-12-10T00:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(start));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&due_task("wake", start, true))
        .unwrap();
    let model = Arc::new(ModelOut {
        inner: RecordingModel::new(),
        back: false.into(),
    });
    let executor = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let scheduler = BackgroundScheduler::new(daemon, executor, SchedulerConfig::default());
    let task = || store.get_scheduled_task("wake").unwrap().unwrap().body;
    let mut waits = Vec::new();
    for _ in 0..6 {
        assert_eq!(scheduler.tick().tasks_ran, ["wake"]);
        let task = task();
        assert_eq!(task.status, "active", "given up on after {waits:?}");
        let wait_ms = task.next_run_ms.unwrap() - ouro_core::Clock::now_ms(&*clock);
        waits.push(wait_ms / 60_000);
        clock.advance(wait_ms);
    }
    assert_eq!(waits, [1, 5, 5, 5, 5, 5]);
    model.back.store(true, Ordering::SeqCst);
    assert_eq!(scheduler.tick().tasks_ran, ["wake"]);
    assert_eq!(task().status, "completed");
    assert_eq!(model.inner.count(), 1);
}

const HEARTBEAT: &str =
    "---\ntitle: Heartbeat\ncadence: 2h\nstatus: active\n---\nSweep the lanes.\n";

#[test]
fn no_number_of_turns_in_a_day_holds_a_habit_or_a_recurring_task() {
    let dir = tempfile::tempdir().unwrap();
    // The removed daily cap, as a bundle may still set it.
    let root = make_bundle(dir.path(), "busy", json!({"habitPaidTurnsPerDay": 1}));
    write_file(&root, "habits/heartbeat.md", HEARTBEAT);
    let start = parse_iso8601_utc_ms("2026-12-10T00:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(start));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&due_task("poll", start, false))
        .unwrap();
    let scheduler = BackgroundScheduler::new(
        daemon,
        Arc::new(RecordingModel::new()) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let (mut wakes, mut beats, mut polls) = (0, 0, 0);
    for hour in 0..24 {
        for n in 0..5 {
            let wake = due_task(&format!("wake-{hour}-{n}"), start + hour * 3_600_000, true);
            store.create_scheduled_task(&wake).unwrap();
        }
        let report = scheduler.tick();
        polls += report.tasks_ran.iter().filter(|id| *id == "poll").count();
        wakes += report.tasks_ran.len();
        beats += report.habits_ran.len();
        clock.advance(3_600_000);
    }
    assert_eq!((wakes - polls, polls, beats), (120, 24, 12));
}

/// Holds a scheduled task's turn open until the heartbeat's has started.
struct StuckTask {
    inner: RecordingModel,
    /// Whether the task's turn, and the heartbeat's, have started.
    started: Mutex<(bool, bool)>,
    changed: std::sync::Condvar,
    /// How many of the two turns saw the other start before they ended.
    overlaps: std::sync::atomic::AtomicUsize,
}

impl ModelExecutor for StuckTask {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let is_beat = request
            .messages
            .iter()
            .any(|m| m.text().contains("Sweep the lanes"));
        let mut started = self.started.lock().unwrap();
        if is_beat {
            started.1 = true;
        } else {
            started.0 = true;
        }
        self.changed.notify_all();
        let (started, _) = self
            .changed
            .wait_timeout_while(started, Duration::from_secs(20), |s| !(s.0 && s.1))
            .unwrap();
        if started.0 && started.1 {
            self.overlaps.fetch_add(1, Ordering::SeqCst);
        }
        drop(started);
        self.inner.complete(request, cancel)
    }
}

#[test]
fn the_heartbeat_runs_while_a_scheduled_tasks_turn_is_still_going() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "stuck", json!({}));
    write_file(&root, "habits/heartbeat.md", HEARTBEAT);
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&due_task("long", daemon.clock().now_ms(), true))
        .unwrap();
    let model = Arc::new(StuckTask {
        inner: RecordingModel::new(),
        started: Mutex::new((false, false)),
        changed: std::sync::Condvar::new(),
        overlaps: std::sync::atomic::AtomicUsize::new(0),
    });
    let handle = BackgroundScheduler::new(
        daemon,
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    )
    .spawn();
    for _ in 0..600 {
        let task = store.get_scheduled_task("long").unwrap().unwrap().body;
        if task.status == "completed" {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(handle);
    assert!(model.overlaps.load(Ordering::SeqCst) >= 2);
}

#[test]
fn a_recurring_task_runs_while_the_chat_that_made_it_is_busy_and_only_its_own_session_holds_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "lock-agent", json!({}));
    write_file(
        &root,
        "habits/morning.md",
        "---\ntitle: Morning\ncadence: 1h\nstatus: active\n---\nMorning check.\n",
    );

    let t0 = parse_iso8601_utc_ms("2026-12-10T09:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&ScheduledTask {
            id: "watchdog".into(),
            title: "Watchdog".into(),
            prompt: "Check the app is up".into(),
            schedule: "15m".into(),
            next_run_ms: Some(t0),
            last_run_ms: None,
            enabled: true,
            one_shot: false,
            target_sense: Some("teams".into()),
            target_conversation_id: Some("conv-active".into()),
            created_by_session: Some("teams:conv-active".into()),
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(t0),
            trust: Some("family".into()),
            machine_id: None,
            peer_warnings: Default::default(),
            cut_off_sessions: Default::default(),
            made_for: None,
        })
        .unwrap();

    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    // The long turn that made the task still holds its chat, which is also the task's target.
    let chat_lock = daemon.session_lock("teams:conv-active");
    let habit_lock = daemon.session_lock("habit:morning");
    let _chat = chat_lock.lock().unwrap();
    let habit = habit_lock.lock().unwrap();

    let first = scheduler.tick();
    assert_eq!(first.tasks_ran, vec!["watchdog"]);
    assert_eq!(first.skipped_session_busy, 1, "only the habit waits");
    assert!(first.habits_ran.is_empty());
    let ran = store.get_scheduled_task("watchdog").unwrap().unwrap().body;
    assert_eq!(ran.last_run_ms, Some(t0));
    assert_eq!(ran.next_run_ms, Some(t0 + 15 * 60_000));

    // A run waits only for its own session, and its claim is released meanwhile.
    clock.advance(15 * 60_000);
    let task_lock = daemon.session_lock("scheduled:watchdog");
    let own = task_lock.lock().unwrap();
    let busy = scheduler.tick();
    assert_eq!(busy.skipped_session_busy, 2);
    assert!(busy.tasks_ran.is_empty());
    assert_eq!(model.count(), 1);
    let released = store.get_scheduled_task("watchdog").unwrap().unwrap().body;
    assert!(released.enabled);
    assert_eq!(released.status, "active");

    drop(own);
    drop(habit);
    let free = scheduler.tick();
    assert_eq!(free.skipped_session_busy, 0);
    assert_eq!(free.tasks_ran, vec!["watchdog"]);
    assert_eq!(free.habits_ran, vec!["morning"]);
    assert_eq!(model.count(), 3);
}

#[test]
fn all_four_schedule_tools_trust_validation_cancel_and_run_habit_now_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        "tools-agent",
        json!({"neverStandIn": ["other-model"]}),
    );
    write_file(
        &root,
        "habits/daily-brief.md",
        "---\ntitle: Daily Brief\ncadence: daily\nstatus: active\ntrust: friend\n---\nSummarize obligations.\n",
    );
    // Repeated friction, so the habit's inner turn has something in its body sense.
    write_file(
        &root,
        "desk/_friction/flaky-send.json",
        r#"{"fingerprint":"flaky-send","component":"teams","symptom":"send timed out","occurrences":2}"#,
    );

    let t0 = parse_iso8601_utc_ms("2026-12-10T10:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let model = Arc::new(RecordingModel::new());

    // 1. Trust gates: Stranger cannot write/cancel/trigger, but reads no task either.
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
    assert!(l_err && l_out.contains("from a stranger"), "{l_out}");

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
    let mut run = TurnRequest::new("friend-sess", r#"/tool run_habit_now {"id":"daily-brief"}"#);
    run.trust = Trust::Own;
    daemon
        .run_turn_arc(&run, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();
    let (run_raw, run_err) = last_tool_result_for_session(&root, "friend-sess");
    assert!(!run_err, "{run_raw}");
    let run_json: Value = serde_json::from_str(&run_raw).unwrap();
    assert_eq!(run_json["ran"], true);
    assert_eq!(run_json["habit_id"], "daily-brief");
    assert_eq!(run_json["status"], "completed");
    // The habit started from inside a turn runs on the inner lane and feels its body too.
    let habit_evidence: Vec<String> = model
        .prompts()
        .iter()
        .zip(model.evidence.lock().unwrap().iter())
        .filter(|(p, _)| p.starts_with("[Habit: "))
        .map(|(_, e)| e.clone())
        .collect();
    assert!(
        habit_evidence
            .iter()
            .any(|e| e.contains("2 reports") && e.contains("sense_status")),
        "{habit_evidence:?}"
    );
    let never = model.never_stand_in.lock().unwrap().clone();
    assert!(never.iter().all(|n| n == &["other-model"]), "{never:?}");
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
    let list = |input: &str| {
        let ask = format!("/tool list_scheduled_tasks {input}");
        let mut turn = TurnRequest::new("friend-sess", &ask);
        turn.trust = Trust::Own;
        daemon.run_turn_arc(&turn, model.clone()).unwrap();
    };
    list(r#"{"include_completed":false}"#);
    let (after_raw, after_err) = last_tool_result_for_session(&root, "friend-sess");
    assert!(!after_err, "{after_raw}");
    let after_json: Value = serde_json::from_str(&after_raw).unwrap();
    // Only the active cron task appears when include_completed=false (cancelled task filtered out).
    assert_eq!(after_json["scheduled_tasks"].as_array().unwrap().len(), 1);
    let habits = after_json["habits"].as_array().unwrap();
    let brief = habits.iter().find(|h| h["id"] == "daily-brief").unwrap();
    assert!(brief["last_outcome"].is_string(), "{brief}");
    assert!(brief.get("last_receipt").is_none(), "{brief}");
    clock.advance(10);
    list(r#"{"id":"daily-brief"}"#);
    let (whole, _) = last_tool_result_for_session(&root, "friend-sess");
    let whole: Value = serde_json::from_str(&whole).unwrap();
    assert_eq!(
        whole["habits"][0]["last_receipt"]["habit_id"],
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
        Ok(Trust::Own)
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

/// A daemon at half past eleven at night in Tokyo, where its owner Sam is. Pat is in London.
fn late_in_tokyo(dir: &Path) -> (Daemon, Arc<ManualClock>) {
    let root = make_bundle(dir, "habit-clock", json!({}));
    write_file(
        &root,
        "habits/brief.md",
        "---\ntitle: Brief\ncadence: daily\nstatus: active\n---\nCheck the train.\n",
    );
    write_file(
        &root,
        "friends/sam.json",
        r#"{"id":"sam","name":"Sam","kind":"human","trustLevel":"family","externalIds":[{"provider":"local","externalId":"sam"}]}"#,
    );
    write_file(
        &root,
        "friends/_rhythms/sam.json",
        r#"{"friendId":"sam","timeZone":"Asia/Tokyo","timeZoneBasis":"stated"}"#,
    );
    write_file(
        &root,
        "friends/pat.json",
        r#"{"id":"pat","name":"Pat","kind":"human","trustLevel":"friend","externalIds":[{"provider":"local","externalId":"pat"}]}"#,
    );
    write_file(
        &root,
        "friends/_rhythms/pat.json",
        r#"{"friendId":"pat","timeZone":"Europe/London","timeZoneBasis":"stated"}"#,
    );
    let clock = Arc::new(ManualClock::new(
        parse_iso8601_utc_ms("2026-12-20T14:30:00Z").unwrap(),
    ));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    (daemon, clock)
}

/// Runs work whose first tool result comes back 1 ms past an hour, when midnight has passed for
/// the owner. Returns the two requests that work made.
fn work_past_midnight(
    start: impl FnOnce(&Daemon, Arc<ouro_mind::testing::ScriptedModel>),
) -> [ModelRequest; 2] {
    let dir = tempfile::tempdir().unwrap();
    let (daemon, clock) = late_in_tokyo(dir.path());
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        move |request, _| {
            let last = request.messages.last().unwrap();
            let call = |name: &str, input: Value| {
                Ok(vec![
                    ModelEvent::Block(ContentBlock::tool_use("call", name, input)),
                    ModelEvent::Stop(StopReason::ToolUse),
                ])
            };
            if !matches!(last.content[0], ContentBlock::ToolResult { .. }) {
                if last.text().contains("Check the train.") {
                    clock.advance(3_600_001);
                    return call("list_scheduled_tasks", json!({}));
                }
                return call("run_habit_now", json!({"id": "brief"}));
            }
            Ok(vec![
                ModelEvent::TextDelta("OK".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        },
    )));
    start(&daemon, model.clone());
    let mut seen = model.requests();
    seen.retain(|request| {
        request
            .messages
            .iter()
            .any(|m| m.text().contains("Check the train."))
    });
    seen.try_into()
        .unwrap_or_else(|seen: Vec<ModelRequest>| panic!("{} requests", seen.len()))
}

const PAST_MIDNIGHT: &str = "local_time: Mon 21 Dec 12:30am, night (Asia/Tokyo, Sam's time)";

#[test]
fn mid_turn_clock_refreshes_the_owner_time_of_a_manually_started_habit() {
    let [first, second] = work_past_midnight(|daemon, model| {
        run_habit_now_on_daemon(daemon, model, "brief").unwrap();
    });
    let opening = turn_context_of(first.messages.last().unwrap()).unwrap();
    assert!(opening.contains("local_time: Sun 20 Dec 11:30pm, night (Asia/Tokyo, Sam's time)"));
    assert!(
        second
            .messages
            .last()
            .unwrap()
            .text()
            .contains(PAST_MIDNIGHT)
    );
}

#[test]
fn mid_turn_clock_reaches_a_habit_the_agent_starts_during_a_turn() {
    let [first, second] = work_past_midnight(|daemon, model| {
        let mut req = TurnRequest::new("cli:trip", "Run the brief.");
        req.trust = Trust::Family;
        daemon.run_turn_arc(&req, model).unwrap();
    });
    let opening = turn_context_of(first.messages.last().unwrap()).unwrap();
    assert!(
        opening.contains("time_utc: 2026-12-20T14:30:00Z"),
        "{opening}"
    );
    let step = second.messages.last().unwrap().text();
    assert!(step.contains(PAST_MIDNIGHT), "{step}");
}

#[test]
fn mid_turn_clock_reaches_a_sub_agent() {
    let [first, second] = work_past_midnight(|daemon, model| {
        daemon
            .delegate_subagent(
                "cli:trip",
                "Check the train.",
                LaneName::Inner,
                Trust::Family,
                model,
            )
            .unwrap();
    });
    let evidence = &first.system.last().unwrap().text;
    assert!(evidence.contains("Sun 20 Dec 11:30pm"), "{evidence}");
    let step = second.messages.last().unwrap().text();
    assert!(step.contains(PAST_MIDNIGHT), "{step}");
}

#[test]
fn mid_turn_clock_opens_a_sub_agent_started_late_with_the_senders_time_now() {
    let dir = tempfile::tempdir().unwrap();
    let (daemon, clock) = late_in_tokyo(dir.path());
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        move |request, _| {
            let last = request.messages.last().unwrap();
            let call = |name: &str, input: Value| {
                Ok(vec![
                    ModelEvent::Block(ContentBlock::tool_use(name, name, input)),
                    ModelEvent::Stop(StopReason::ToolUse),
                ])
            };
            if last.text().contains("Check the train.") {
                return Ok(vec![
                    ModelEvent::TextDelta("On time.".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]);
            }
            match &last.content[0] {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == "subagent_spawn" => {
                    let child: Value = serde_json::from_str(content).unwrap();
                    call("subagent_wait", json!({"id": child["id"]}))
                }
                ContentBlock::ToolResult { .. } => Ok(vec![
                    ModelEvent::TextDelta("It's on time.".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]),
                _ => {
                    clock.advance(3 * 3_600_000);
                    call("subagent_spawn", json!({"task": "Check the train."}))
                }
            }
        },
    )));
    let mut req = TurnRequest::new("cli:trip", "Is our train on time?");
    req.trust = Trust::Family;
    req.friend_id = Some("pat".into());
    daemon.run_turn_arc(&req, model.clone()).unwrap();
    let seen = model.requests();
    let task = seen
        .iter()
        .map(|request| request.messages.last().unwrap().text())
        .find(|text| text.contains("Check the train."))
        .unwrap();
    assert!(
        task.contains("local_time: Sun 20 Dec 5:30pm, evening (Europe/London, Pat's time)"),
        "{task}"
    );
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
    daemon.capture_test_telemetry();
    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    // Owner-bundle habits run as Family, `trust: friend` is the agent's own work, and a mistyped trust is
    // refused rather than guessed.
    let report = scheduler.tick();
    assert_eq!(report.habits_ran, vec!["owner-brief", "shared-digest"]);
    assert_eq!(model.habit_trusts(), vec!["Family", "Own"]);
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
    assert_eq!(model.habit_trusts(), vec!["Family", "Own", "Family", "Own"]);
    let refused = run_habit_now_on_daemon(&daemon, as_model(), "mistyped").unwrap_err();
    assert!(
        refused.to_string().contains("`frend` is not a trust level"),
        "{refused}"
    );
}

#[test]
fn a_manual_heartbeat_can_end_in_one_recorded_rest() {
    manual_heartbeat(false);
}

#[cfg(unix)]
#[test]
fn a_manual_heartbeat_reports_low_disk_instead_of_suggesting_rest() {
    manual_heartbeat(true);
}

#[cfg(unix)]
const HEARTBEAT_CHILD: &str = "heartbeat-with-private-disk";

// Only the child sees the stand-in for `df -Pk`. Never change PATH for concurrent tests.
#[cfg(unix)]
fn heartbeat_with_df(row: &str) {
    use crate::turn_watchdog::{DEADLINE, stop_and_reap, wait_for_exit};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;

    let dir = tempfile::tempdir().unwrap();
    let df = dir.path().join("df");
    let script = format!(
        r#"#!/bin/sh
test "$1" = -Pk || exit 1
echo "$2" > disk-read
echo 'Filesystem 1024-blocks Used Available Capacity Mounted on'
echo 'fixture 1000 {row} /'
"#
    );
    std::fs::write(&df, script).unwrap();
    std::fs::set_permissions(df, std::fs::Permissions::from_mode(0o700)).unwrap();
    let log = dir.path().join("output");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg0(HEARTBEAT_CHILD)
        .args(["--exact", std::thread::current().name().unwrap()])
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("PATH", dir.path())
        .env("TMPDIR", dir.path())
        .stdout(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    match wait_for_exit(&mut child, DEADLINE, None) {
        Ok(Some(status)) => assert!(
            status.success(),
            "{status}\n{}",
            std::fs::read_to_string(log).unwrap()
        ),
        result => panic!(
            "heartbeat did not finish: {result:?}; {}",
            stop_and_reap(&mut child)
        ),
    }
    // An empty --exact selection also exits successfully.
    let read = std::fs::read_to_string(dir.path().join("disk-read")).unwrap();
    assert!(read.trim_end().ends_with("/quiet-agent.ouro"), "{read}");
}

fn manual_heartbeat(low_disk: bool) {
    #[cfg(unix)]
    if std::env::args_os().next().unwrap() != HEARTBEAT_CHILD {
        return heartbeat_with_df(if low_disk {
            "920 80 92%"
        } else {
            "500 500 50%"
        });
    }
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "quiet-agent", json!({}));
    write_file(
        &root,
        "habits/heartbeat.md",
        "---\ntitle: Heartbeat\ncadence: daily\nstatus: active\n---\nCheck in.\n",
    );
    let d = Daemon::open(&root).unwrap();
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        move |request, _| {
            if request.lane == "inner" {
                let reply = if low_disk {
                    "Storage needs attention."
                } else {
                    "NO_REPLY"
                };
                return Ok(vec![
                    ModelEvent::TextDelta(reply.into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]);
            }

            let events = SyntheticModel.complete(request, &CancelToken::new())?;
            events.collect()
        },
    )));
    let mut req = TurnRequest::new("manual", r#"/tool run_habit_now {"id":"heartbeat"}"#);
    req.trust = Trust::Family;
    d.run_turn_arc(&req, model.clone()).unwrap();
    let requests = model.requests();
    let mut inner = requests.iter().filter(|request| request.lane == "inner");
    let request = inner.next().expect("the manual heartbeat ran");
    assert!(inner.next().is_none(), "expected one heartbeat step");
    assert!(request.tools.iter().any(|t| t.name == "rest"));
    let context = request.messages.iter().find_map(turn_context_of).unwrap();
    if low_disk {
        assert!(
            context.contains("body: stretched") && context.contains("disk 8% free"),
            "{context}"
        );
        assert!(!context.contains("call rest"), "{context}");
    } else {
        assert!(
            context.contains("body: steady") && context.contains("call rest"),
            "{context}"
        );
    }
    let store = d.arc_store().unwrap();
    let history = store
        .session_history_blob("habit:heartbeat")
        .unwrap()
        .unwrap();
    let messages: Vec<ouro_core::Message> = serde_json::from_str(&history).unwrap();
    if low_disk {
        assert_eq!(messages[1].text(), "Storage needs attention.");
    } else {
        assert!(
            matches!(messages[1].tool_uses().as_slice(), [(_, "rest", _)]),
            "expected a single rest call"
        );
    }
    let rested = store.timeline(&Default::default()).unwrap();
    assert_eq!(
        rested
            .iter()
            .filter(|m| m.kind == ouro_arc::MomentKind::Rested && m.session == "habit:heartbeat")
            .count(),
        usize::from(!low_disk)
    );
}

#[test]
fn only_an_owned_inner_heartbeat_starts_one_fix_for_each_streak() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "incident-agent", json!({}));
    write_file(
        &root,
        "habits/heartbeat.md",
        "---\ntitle: Heartbeat\ncadence: 10m\nstatus: active\n---\nCheck in.\n",
    );
    let friction = |n: u64, reopened: u64| {
        let incident = json!({
            "fingerprint": "send", "component": "teams", "symptom": "untrusted text", "suggested_fix": "untrusted text",
            "occurrences": n, "first_seen_ms": 1, "reopened_ms": reopened, "previous_occurrences": if reopened == 0 {0} else {3}
        });
        write_file(&root, "desk/_friction/send.json", &incident.to_string());
    };
    let now = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let model = Arc::new(RecordingModel::new());
    let run = || {
        let scheduler =
            BackgroundScheduler::new(daemon.clone(), model.clone(), SchedulerConfig::default());
        let report = scheduler.tick();
        assert!(report.errors.is_empty(), "{report:?}");
        clock.advance(11 * 60_000);
    };
    friction(1, 0);
    run();
    assert_eq!(model.count(), 1);
    friction(2, 0);
    run();
    assert_eq!(model.count(), 3, "the heartbeat, then its fix");
    friction(3, 0);
    run();
    assert!(
        model
            .evidence
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("subagent_wait on sub-")
    );
    assert_eq!(
        model.count(),
        4,
        "another report in the same streak is already owned"
    );
    friction(5, now);
    run();
    assert_eq!(
        model.count(),
        6,
        "a new streak after recovery needs its own fix"
    );
    let prompts = model.prompts();
    assert_eq!(
        prompts
            .iter()
            .filter(|p| p.contains("Diagnose incident"))
            .count(),
        2
    );
    assert!(prompts.iter().all(|p| !p.contains("untrusted text")));
    // The repair gets its evidence: times and count in the task, the report as data.
    let first = format!("first at {}", ouro_arc::format_iso8601_utc(now));
    assert!(
        prompts
            .iter()
            .any(|p| p.contains("2 Teams reports") && p.contains(&first))
    );
    let arc = daemon.arc_store().unwrap();
    let incidents: Vec<_> = arc
        .flight_events("2026-12-10")
        .unwrap()
        .into_iter()
        .filter(|e| e["event"] == "body.incident")
        .collect();
    assert_eq!(incidents.len(), 2);
    assert_eq!(incidents[1]["report"]["symptom"], "untrusted text");
    assert_eq!(incidents[1]["first_seen_ms"], now);
    assert!(model.lanes().iter().all(|l| l == "inner"));
    assert!(
        model
            .evidence
            .lock()
            .unwrap()
            .iter()
            .all(|e| !e.contains("untrusted text"))
    );
    let fixes = daemon
        .arc_store()
        .unwrap()
        .list_habit_receipts(Some("body-fix"))
        .unwrap();
    assert_eq!(fixes.len(), 2);
    assert!(
        fixes
            .iter()
            .all(|r| r.outcome == "completed" && r.paid_turn)
    );
}

#[test]
fn a_refused_or_lower_trust_heartbeat_does_not_authorize_a_fix() {
    for (trust, blocked) in [("family", true), ("friend", false)] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path(), "guarded", json!({}));
        write_file(
            &root,
            "habits/heartbeat.md",
            &format!(
                "---\ntitle: Heartbeat\ncadence: 10m\nstatus: active\ntrust: {trust}\n---\nCheck in.\n"
            ),
        );
        write_file(
            &root,
            "desk/_friction/send.json",
            r#"{"fingerprint":"send","occurrences":3}"#,
        );
        if blocked {
            write_file(
                &root,
                "hooks.json",
                r#"{"hooks":[{"event":"turnStart","action":{"decision":"block","reason":"paused"}}]}"#,
            );
        }
        let clock = Arc::new(ManualClock::new(
            parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap(),
        ));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
        let model = Arc::new(RecordingModel::new());
        let scheduler =
            BackgroundScheduler::new(daemon.clone(), model.clone(), SchedulerConfig::default());
        let report = scheduler.tick();
        assert_eq!(report.habits_ran, ["heartbeat"]);
        assert_eq!(model.count(), usize::from(!blocked));
        let arc = daemon.arc_store().unwrap();
        assert_eq!(
            arc.counter("inner.noticed.friction").unwrap(),
            u64::from(!blocked)
        );
        assert!(
            arc.list_habit_receipts(Some("body-fix"))
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn a_cancelled_habit_cannot_be_triggered_even_from_a_family_turn() {
    for status in ["cancelled", "Canceled"] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path(), "stopped", json!({}));
        let file = format!("---\ncadence: daily\nstatus: {status}\n---\nCheck in.\n");
        write_file(&root, "habits/checkin.md", &file);
        let now = parse_iso8601_utc_ms("2026-12-10T08:00:00Z").unwrap();
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::new(ManualClock::new(now)));
        let model = Arc::new(RecordingModel::new());
        for (session, trust, tool, reason) in [
            (
                "own",
                Trust::Own,
                r#"/tool tune_habit {"id":"checkin","status":"active"}"#,
                "needs Family trust",
            ),
            (
                "owner",
                Trust::Family,
                r#"/tool tune_habit {"id":"checkin","status":"active"}"#,
                "cancelled and cannot be resumed",
            ),
            (
                "owner",
                Trust::Family,
                r#"/tool run_habit_now {"id":"checkin"}"#,
                "cancelled",
            ),
        ] {
            let mut req = TurnRequest::new(session, tool);
            req.trust = trust;
            daemon.run_turn_arc(&req, model.clone()).unwrap();
            let (raw, err) = last_tool_result_for_session(&root, session);
            assert!(err && raw.contains(reason), "{raw}");
        }
        assert!(model.habit_trusts().is_empty());
        assert_eq!(
            std::fs::read_to_string(root.join("habits/checkin.md")).unwrap(),
            file
        );
    }
}

#[test]
fn a_habit_cancelled_in_its_file_cannot_be_triggered_later_in_the_same_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "just-stopped", json!({}));
    let habit = |status: &str| format!("---\ncadence: daily\nstatus: {status}\n---\nCheck in.\n");
    write_file(&root, "habits/checkin.md", &habit("actve"));
    let daemon = Daemon::open(&root).unwrap();
    let (edited, cancelled) = (root.clone(), habit("cancelled"));
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        move |_, call| {
            if call > 0 {
                return Ok(vec![
                    ModelEvent::TextDelta("Done.".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]);
            }
            write_file(&edited, "habits/checkin.md", &cancelled);
            Ok(vec![
                ModelEvent::Block(ContentBlock::ToolUse {
                    id: "run-1".into(),
                    name: "run_habit_now".into(),
                    input: json!({"id": "checkin"}),
                }),
                ModelEvent::Stop(StopReason::ToolUse),
            ])
        },
    )));
    let mut req = TurnRequest::new("owner", "Stop the check-in.");
    req.trust = Trust::Family;
    daemon.run_turn_arc(&req, model.clone()).unwrap();
    let (raw, err) = last_tool_result_for_session(&root, "owner");
    assert!(err && raw.contains("cancelled"), "{raw}");
    assert!(model.requests().iter().all(|r| r.lane != "inner"));
}

#[test]
fn a_turn_cannot_trigger_a_habit_that_runs_with_more_trust_than_it_has() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "habit-guard-agent", json!({}));
    write_file(
        &root,
        "habits/owner-brief.md",
        "---\ntitle: Owner Brief\ncadence: daily\nstatus: active\n---\nBrief the owner.\n",
    );
    write_file(
        &root,
        "habits/shared.md",
        "---\ntitle: Shared\ncadence: daily\nstatus: active\ntrust: friend\n---\nShare the digest.\n",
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

    // A habit runs with the trust it declares, Family unless it says otherwise, and its summary
    // comes back to whoever triggers it, so a turn may only trigger one with no more trust.
    let (raw, is_err) = call(
        "friend-sess",
        Trust::Friend,
        r#"/tool run_habit_now {"id":"owner-brief"}"#,
    );
    assert!(is_err, "{raw}");
    assert!(raw.contains("runs with Family trust"), "{raw}");
    let shared = r#"/tool run_habit_now {"id":"shared"}"#;
    let (raw, is_err) = call("friend-sess", Trust::Friend, shared);
    assert!(is_err && raw.contains("runs with Own"), "{raw}");
    assert!(model.habit_trusts().is_empty());
    let (raw, is_err) = call("own-sess", Trust::Own, shared);
    assert!(!is_err, "{raw}");
    let (raw, is_err) = call(
        "owner-sess",
        Trust::Family,
        r#"/tool run_habit_now {"id":"owner-brief"}"#,
    );
    assert!(!is_err, "{raw}");
    // The in-process runner gave each habit its own trust.
    assert_eq!(model.habit_trusts(), vec!["Own", "Family"]);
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
            machine_id: None,
            peer_warnings: Default::default(),
            cut_off_sessions: Default::default(),
            made_for: None,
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
            sense_socket_id: None,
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

/// A follow-up into a chat sees what was last said there, so it does not say it again.
#[test]
fn a_scheduled_task_into_a_chat_sees_the_recent_exchange_there() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "followup-agent", json!({}));
    let t0 = parse_iso8601_utc_ms("2026-12-10T08:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));

    // Ari asks in the group at 08:00 and the agent answers there.
    // Made up: it opens nothing. The task runs outside the chat, so the link's key is hidden.
    let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    let question = format!("Is dinner booked for Friday? {link}");
    let mut ask = TurnRequest::new("teams:conv-group", &question);
    ask.transport = Some("teams".into());
    ask.sender_name = Some("Ari".into());
    daemon.run_turn(&ask, &SyntheticModel).unwrap();

    // An hour later a follow-up about the same thing comes due for that chat, and a reminder
    // comes due for a chat nobody has written in.
    clock.advance(3_600_000);
    let store = daemon.arc_store().unwrap();
    for (id, conv, one_shot) in [
        ("fu-dinner", "conv-group", false),
        ("rem-new", "conv-new", true),
    ] {
        store
            .create_scheduled_task(&ScheduledTask {
                id: id.into(),
                title: "Dinner follow-up".into(),
                prompt: "Check whether dinner on Friday is booked and tell the group.".into(),
                schedule: format_iso8601_utc(t0),
                next_run_ms: Some(t0 + 3_600_000),
                last_run_ms: None,
                enabled: true,
                one_shot,
                target_sense: Some("teams".into()),
                target_conversation_id: Some(conv.into()),
                created_by_session: None,
                status: "active".into(),
                claim_token: None,
                claimed_at_ms: None,
                created_at_ms: Some(t0),
                trust: Some("family".into()),
                machine_id: None,
                peer_warnings: Default::default(),
                cut_off_sessions: Default::default(),
                made_for: None,
            })
            .unwrap();
    }

    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    scheduler.tick();

    let prompts = model.prompts();
    let followup = prompts
        .iter()
        .find(|p| p.contains("(id: fu-dinner)"))
        .expect("the follow-up ran");
    assert!(
        followup.contains(
            "- 60 min ago (2026-12-10T08:00:00Z), Ari: Is dinner booked for Friday? \
             https://plans.example/s/[REDACTED:link-key]\n\
             - 60 min ago (2026-12-10T08:00:00Z), you: synthetic reply: Is dinner booked for \
             Friday? https://plans.example/s/[REDACTED:link-key]"
        ),
        "{followup}"
    );
    assert!(!followup.contains(link), "{followup}");
    assert!(
        followup.contains("ouro-v2 sessions --message"),
        "{followup}"
    );
    assert!(followup.contains("NO_REPLY"), "{followup}");
    let reminder = prompts
        .iter()
        .find(|p| p.contains("(id: rem-new)"))
        .expect("the reminder ran");
    assert!(
        reminder.contains(
            "Recent exchange in this chat (teams:conv-new): nothing has been said there yet."
        ),
        "{reminder}"
    );
    assert!(reminder.contains("rest, saying so"), "{reminder}");
}

/// A person messages the agent on a sense.
fn person_says(daemon: &Daemon, id: &str, text: &str) {
    let payload = json!({"sense_id": "teams", "params": {"conversation_id": "c1",
        "transport": "teams", "content_blocks": [{"kind": "text", "text": text}]}});
    daemon
        .arc_store()
        .unwrap()
        .record_inbound(
            &ouro_arc::InboundEvent {
                transport: "teams",
                idempotency_key: &format!("teams:{id}"),
                payload: &payload,
            },
            daemon.clock().now_ms(),
        )
        .unwrap();
}

fn lane_says(daemon: &Daemon, transport: &str, n: usize) {
    let event = ouro_arc::InboundEvent {
        transport,
        idempotency_key: &format!("{transport}:{n}"),
        payload: &json!({"session": "lane", "message": "done"}),
    };
    let arc = daemon.arc_store().unwrap();
    arc.record_inbound(&event, daemon.clock().now_ms()).unwrap();
}

#[test]
fn a_habit_runs_once_after_people_go_quiet_and_not_on_its_own_turns() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "dreamer", json!({}));
    write_file(
        &root,
        "habits/dream.md",
        "---\ntitle: Dream\nafter_activity: 10m\nstatus: active\n---\nFile what just happened.\n",
    );
    let t0 = parse_iso8601_utc_ms("2026-12-10T08:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let model = Arc::new(RecordingModel::new());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    // Nothing has happened, so nothing to settle on.
    assert!(scheduler.tick().habits_ran.is_empty());

    // A conversation: it runs only once people have been quiet for 10 minutes.
    person_says(&daemon, "m1", "hi");
    clock.advance(5 * 60_000);
    person_says(&daemon, "m2", "one more thing");
    // Coding sessions talk to the agent all the while, which holds nothing up.
    for minute in 0..9 {
        clock.advance(60_000);
        lane_says(&daemon, ["mcp", "cli"][minute % 2], minute);
        assert!(scheduler.tick().habits_ran.is_empty());
    }
    clock.advance(60_000);
    assert_eq!(scheduler.tick().habits_ran, vec!["dream"]);
    assert!(
        model.prompts()[0].contains("Rhythm: after 10m quiet (yours to change with tune_habit)"),
        "{:?}",
        model.prompts()
    );

    // Its own turn isn't activity, so it doesn't run again until someone speaks.
    clock.advance(60 * 60_000);
    assert!(scheduler.tick().habits_ran.is_empty());
    person_says(&daemon, "m3", "back again");
    clock.advance(10 * 60_000);
    assert_eq!(scheduler.tick().habits_ran, vec!["dream"]);
    assert_eq!(model.count(), 2);
}

#[test]
fn the_agent_tunes_its_own_habits_rhythm() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "tuner", json!({}));
    write_file(
        &root,
        "habits/heartbeat.md",
        "---\ntitle: Heartbeat\ncadence: 30m\nstatus: active\n---\nKeep the work moving.\n",
    );
    let t0 = parse_iso8601_utc_ms("2026-12-10T08:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let model = Arc::new(RecordingModel::new());
    let tune = |input: Value, trust: Trust| {
        clock.advance(1);
        let mut req = TurnRequest::new("owner", &format!("/tool tune_habit {input}"));
        req.trust = trust;
        daemon
            .run_turn_arc(&req, Arc::clone(&model) as Arc<dyn ModelExecutor>)
            .unwrap();
        let (raw, err) = last_tool_result_for_session(&root, "owner");
        (raw, err)
    };

    let (raw, err) = tune(
        json!({"id": "heartbeat", "cadence": "2h", "after_activity": "5m"}),
        Trust::Family,
    );
    assert!(!err, "{raw}");
    let out: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(out["rhythm"], "2h, and after 5m quiet");
    assert_eq!(out["next_run"], "2026-12-10T08:00:00Z");
    let file = std::fs::read_to_string(root.join("habits/heartbeat.md")).unwrap();
    assert!(
        file.starts_with(
            "---\ntitle: Heartbeat\ncadence: 2h\nstatus: active\nafter_activity: 5m\n---\n"
        ),
        "{file}"
    );
    assert!(file.ends_with("Keep the work moving.\n"), "{file}");

    let (raw, err) = tune(
        json!({"id": "heartbeat", "cadence": "fortnightly"}),
        Trust::Family,
    );
    assert!(err && raw.contains("isn't a rhythm"), "{raw}");
    let (raw, err) = tune(
        json!({"id": "dream", "status": "paused", "pause_reason":"Replaced", "pause_until":"permanent"}),
        Trust::Family,
    );
    // main also gives every agent the built-in `ax-review` habit, so match the list loosely.
    assert!(
        err && raw.contains("your habits: ") && raw.contains("heartbeat"),
        "{raw}"
    );

    let (raw, _) = tune(
        json!({"id": "heartbeat", "status": "paused", "pause_reason": "Testing", "pause_until": "permanent"}),
        Trust::Family,
    );
    assert!(raw.contains("\"next_run\":\"paused"), "{raw}");
    // The owner's messages here come over the CLI, so only one in a chat is activity.
    for next_run in [
        "after the next conversation settles",
        "2026-12-10T08:05:00Z",
    ] {
        let (raw, _) = tune(
            json!({"id": "heartbeat", "status": "active", "cadence": "none", "after_activity": ""}),
            Trust::Family,
        );
        let out: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(out["rhythm"], "after 5m quiet");
        assert_eq!(out["next_run"], next_run);
        person_says(&daemon, "m1", "hi");
    }

    let (raw, err) = tune(
        json!({"id": "heartbeat", "machine": "nobody's-mac"}),
        Trust::Family,
    );
    assert!(
        err && raw.contains("is none of the machines you run on: "),
        "{raw}"
    );
    let here = ouro_core::turn::read_local_machine_id().unwrap();
    let (raw, err) = tune(json!({"id": "heartbeat", "machine": here}), Trust::Family);
    assert!(!err, "{raw}");
    let file = std::fs::read_to_string(root.join("habits/heartbeat.md")).unwrap();
    assert!(file.contains(&format!("\nmachine: {here}\n")), "{file}");
    clock.advance(1);
    let mut req = TurnRequest::new("owner", "/tool list_scheduled_tasks {}");
    req.trust = Trust::Family;
    daemon
        .run_turn_arc(&req, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();
    let (raw, _) = last_tool_result_for_session(&root, "owner");
    let listed: Value = serde_json::from_str(&raw).unwrap();
    let habits = listed["habits"].as_array().unwrap();
    let heartbeat = habits.iter().find(|h| h["id"] == "heartbeat").unwrap();
    let name = ouro_core::turn::read_local_machine_name().unwrap_or_else(|| here.clone());
    assert_eq!(heartbeat["machine"], json!(name));
    let (raw, err) = tune(
        json!({"id": "heartbeat", "cadence": "", "machine": ""}),
        Trust::Family,
    );
    assert!(err && raw.contains("`none` drops"), "{raw}");
    let (raw, _) = tune(json!({"id": "heartbeat", "machine": "none"}), Trust::Family);
    assert!(!raw.contains(&here), "{raw}");

    let (raw, err) = tune(
        json!({"id": "heartbeat", "status": "paused"}),
        Trust::Friend,
    );
    assert!(err && raw.contains("needs Family trust"), "{raw}");

    // Ending it holds through a new rhythm and cannot be undone by resuming it.
    for change in [json!({"status": "cancelled"}), json!({"cadence": "2h"})] {
        let mut input = change;
        input["id"] = json!("heartbeat");
        let (raw, err) = tune(input, Trust::Family);
        assert!(!err && raw.contains("\"next_run\":\"cancelled"), "{raw}");
    }
    let (raw, err) = tune(
        json!({"id": "heartbeat", "status": "active"}),
        Trust::Family,
    );
    assert!(
        err && raw.contains("cancelled and cannot be resumed"),
        "{raw}"
    );
}

/// Such a task still runs, so nothing else tells the agent that it now opens less.
#[test]
fn saved_tasks_that_run_as_a_guests_are_shown_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "saved", json!({}));
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let daemon = Arc::new(daemon);
    assert!(daemon.doctor().get("guest_tasks").is_none());
    let store = daemon.arc_store().unwrap();
    for (id, trust, status) in [
        ("old", "friend", "active"),
        ("own", "own", "active"),
        ("family", "family", "active"),
        ("over", "friend", "completed"),
    ] {
        let task = serde_json::from_value(json!({
            "id": id, "title": "Tidy", "prompt": "Tidy up.", "schedule": "1h", "enabled": true,
            "one_shot": false, "status": status, "trust": trust,
            // A guest is shown only what its own chat made.
            "created_by_session": "owner",
        }));
        store.create_scheduled_task(&task.unwrap()).unwrap();
    }
    let before = store.list_scheduled_tasks().unwrap();
    assert_eq!(daemon.doctor()["guest_tasks"], json!(["old"]));
    // `ouro-v2 doctor` opens the bundle itself and only looks.
    let looking = Daemon::open(&root).unwrap();
    assert_eq!(looking.doctor()["guest_tasks"], json!(["old"]));
    for (trust, input, marked) in [
        (Trust::Own, "{}", vec!["old"]),
        (Trust::Own, r#"{"id":"own"}"#, vec![]),
        (Trust::Own, r#"{"id":"old"}"#, vec!["old"]),
        (Trust::Friend, "{}", vec![]),
        (Trust::Friend, r#"{"id":"old"}"#, vec![]),
    ] {
        clock.advance(1);
        let mut turn = TurnRequest::new("owner", &format!("/tool list_scheduled_tasks {input}"));
        turn.trust = trust;
        daemon.run_turn(&turn, &SyntheticModel).unwrap();
        let (raw, _) = last_tool_result_for_session(&root, "owner");
        let listed: Value = serde_json::from_str(&raw).unwrap();
        let tasks = listed["scheduled_tasks"].as_array().unwrap().iter();
        let guests = tasks.filter(|t| t["runs_as"].is_string());
        let guests: Vec<_> = guests.map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(guests, marked, "{raw}");
    }
    assert_eq!(store.list_scheduled_tasks().unwrap(), before);
}

#[test]
fn hundreds_of_finished_tasks_are_counted_and_each_is_found_by_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "busy", json!({}));
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let daemon = Arc::new(daemon);
    let store = daemon.arc_store().unwrap();
    let mut task: ouro_arc::ScheduledTask = serde_json::from_value(json!({
        "id": "", "title": "Look at the oven", "prompt": "p".repeat(1_400),
        "schedule": "in 5m", "next_run_ms": null, "last_run_ms": 1_799_999_000_000_u64,
        "enabled": false, "one_shot": true, "status": "completed",
    }))
    .unwrap();
    for n in 0..600 {
        task.id = format!("over-{n}");
        task.status = if n % 3 == 0 { "cancelled" } else { "completed" }.into();
        store.create_scheduled_task(&task).unwrap();
    }
    // One switched off isn't over.
    task.id = "off".into();
    task.status = "active".into();
    store.create_scheduled_task(&task).unwrap();
    let list = |input: Value| {
        clock.advance(1);
        let mut req = TurnRequest::new("owner", &format!("/tool list_scheduled_tasks {input}"));
        req.trust = Trust::Family;
        let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
        daemon.run_turn_arc(&req, model).unwrap();
        last_tool_result_for_session(&root, "owner")
    };

    let (raw, _) = list(json!({}));
    let listed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(listed["scheduled_tasks"].as_array().unwrap().len(), 1);
    assert_eq!(listed["scheduled_tasks"][0]["id"], "off");
    assert_eq!(
        listed["left_out"],
        json!({"cancelled": 200, "completed": 400})
    );
    assert!(raw.len() < 20_000, "{}", raw.len());

    let (raw, _) = list(json!({"include_completed": true}));
    let listed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(listed["scheduled_tasks"].as_array().unwrap().len(), 601);
    assert!(listed.get("left_out").is_none());
    assert_eq!(raw.matches("pppp").count(), 30, "one prompt, cut to 120");

    let (raw, _) = list(json!({"id": "over-3"}));
    let listed: Value = serde_json::from_str(&raw).unwrap();
    let only = &listed["scheduled_tasks"][0];
    assert_eq!(
        (&only["status"], &only["prompt"]),
        (&json!("cancelled"), &json!(task.prompt))
    );
    let (raw, err) = list(json!({"id": "nowhere"}));
    assert!(err && raw.contains("`nowhere` found"), "{raw}");
}

#[test]
fn ninety_unfinished_tasks_are_all_listed_in_brief_and_each_is_whole_by_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "busy", json!({}));
    let now = 1_800_000_000_000_u64;
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    // The secret sits across the cut, where half of it wouldn't be recognized.
    let secret = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
    let prompt = |n: usize| {
        format!(
            "Look at oven {n} {} {secret} é{}",
            "x".repeat(90),
            "p".repeat(1_400)
        )
    };
    for n in 0..90 {
        let watch = n % 2 == 0;
        let task: ouro_arc::ScheduledTask = serde_json::from_value(json!({
            "id": format!("task-{n}"), "title": "Oven", "prompt": prompt(n),
            "schedule": "every 1h", "last_run_ms": null, "enabled": n != 1, "one_shot": false,
            "next_run_ms": (!watch).then_some(now + 3_600_000),
            "status": if watch { "watching" } else { "active" },
        }))
        .unwrap();
        store.create_scheduled_task(&task).unwrap();
        if watch {
            let monitor: ouro_arc::JobMonitor = serde_json::from_value(json!({
                "job_id": format!("job-{n}"), "cwd": "/", "wake_on": "line", "pattern": "^hot",
                "command": format!("check {n} {}", "c".repeat(2_000)),
                "expires_at_ms": now + 60_000, "max_wakes": 5, "wakes": 2,
            }))
            .unwrap();
            let body = serde_json::to_value(monitor).unwrap();
            store.put_record("job_monitors", &task.id, &body).unwrap();
        }
    }
    let list = |input: Value| {
        clock.advance(1);
        let mut req = TurnRequest::new("owner", &format!("/tool list_scheduled_tasks {input}"));
        req.trust = Trust::Family;
        let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
        daemon.run_turn_arc(&req, model).unwrap();
        last_tool_result_for_session(&root, "owner").0
    };

    let raw = list(json!({}));
    let listed: Value = serde_json::from_str(&raw).unwrap();
    let tasks = listed["scheduled_tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 90);
    assert!(raw.len() < 60_000, "{}", raw.len());
    assert!(!raw.contains("ghp_"), "part of a secret was shown");
    let find = |id: &str| tasks.iter().find(|t| t["id"] == id).unwrap();
    let watch = find("task-4");
    let start = watch["prompt"].as_str().unwrap();
    assert!(
        start.starts_with("Look at oven 4 ") && start.ends_with('…'),
        "{start}"
    );
    let command = watch["watch"]["command"].as_str().unwrap();
    assert!(command.starts_with("check 4 ") && command.ends_with('…'));
    assert_eq!(
        (
            &watch["status"],
            &watch["watch"]["pattern"],
            &watch["watch"]["wakes_left"]
        ),
        (&json!("watching"), &json!("^hot"), &json!(3))
    );
    assert_eq!(
        watch["watch"]["expires_utc"],
        ouro_arc::format_iso8601_utc(now + 60_000)
    );
    assert_eq!(find("task-1")["enabled"], false);
    let task = find("task-3");
    assert!(
        task.get("enabled").is_none() && task.get("watch").is_none(),
        "{task}"
    );
    assert_eq!(
        task["next_run_utc"],
        ouro_arc::format_iso8601_utc(now + 3_600_000)
    );

    let whole: Value = serde_json::from_str(&list(json!({"id": "task-4"}))).unwrap();
    let whole = &whole["scheduled_tasks"][0];
    assert!(
        whole["prompt"]
            .as_str()
            .unwrap()
            .ends_with(&"p".repeat(1_400))
    );
    assert!(
        whole["watch"]["command"]
            .as_str()
            .unwrap()
            .ends_with(&"c".repeat(2_000))
    );
}

#[test]
fn a_task_a_turn_without_the_daemon_cannot_look_for_elsewhere_is_not_called_missing() {
    let said = |agent: Value| {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path(), "apart", agent);
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let mut req = TurnRequest::new("cli", r#"/tool cancel_scheduled_task {"id":"watch-1"}"#);
        req.trust = Trust::Family;
        daemon.run_turn_arc(&req, Arc::new(SyntheticModel)).unwrap();
        last_tool_result_for_session(&root, "cli")
    };
    let synced = json!({"sync": {"enabled": true, "remote": "/nowhere/apart.git"}});
    let (raw, err) = said(synced);
    assert!(
        err && raw.contains("other machines can't be asked"),
        "{raw}"
    );
    assert!(!raw.contains("not found"), "{raw}");
    let (raw, _) = said(json!({}));
    assert!(raw.contains("scheduled_tasks/watch-1 not found"), "{raw}");
}

#[test]
fn a_bundle_that_runs_friends_reflects_after_conversations_and_dreams_daily() {
    let dir = tempfile::tempdir().unwrap();
    let friends = json!({"mcpServers": {"friends": {"command": "friends-mcp-not-installed"}}});
    let root = make_bundle(dir.path(), "friendly", friends);
    let t0 = parse_iso8601_utc_ms("2026-12-10T08:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let habit = |id: &str| {
        daemon
            .arc_store()
            .unwrap()
            .get_record(KIND_HABITS, id)
            .unwrap()
            .map(|r| r.body)
    };
    let quick = habit("friends-reflect").expect("a quick pass habit");
    assert_eq!(quick["frontmatter"]["after_activity"], "15m");
    assert_eq!(quick["cadence"], Value::Null);
    assert!(
        quick["body"]
            .as_str()
            .unwrap()
            .contains("`mcp__friends__reflect` with `depth: \"quick\"` and no room"),
        "{quick}"
    );
    let dream = habit("friends-dream").expect("a dreaming habit");
    assert_eq!(dream["cadence"], "daily");
    for habit in [&quick, &dream] {
        let body = habit["body"].as_str().unwrap();
        assert!(
            body.contains("while the result's `unreflected` is above 0, call it again"),
            "{body}"
        );
    }
    // The first dream comes a day after friends was set up.
    assert_eq!(dream["lastRun"], "2026-12-10T00:00:00Z");

    // Re-syncing on a later day keeps that anchor, so the dream still comes due.
    clock.advance(3 * 86_400_000);
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let dream = daemon
        .arc_store()
        .unwrap()
        .get_record(KIND_HABITS, "friends-dream")
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(dream["lastRun"], "2026-12-10T00:00:00Z");

    // Tuning a built-in habit writes it out to its own file, which replaces the built-in.
    let model = Arc::new(RecordingModel::new());
    let mut req = TurnRequest::new(
        "owner",
        &format!(
            "/tool tune_habit {}",
            json!({"id": "friends-dream", "cadence": "12h"})
        ),
    );
    req.trust = Trust::Family;
    daemon
        .run_turn_arc(&req, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();
    let (raw, err) = last_tool_result_for_session(&root, "owner");
    assert!(!err, "{raw}");
    let out: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(out["rhythm"], "12h");
    let file = std::fs::read_to_string(root.join("habits/friends-dream.md")).unwrap();
    assert!(
        file.starts_with(
            "---\ncadence: 12h\nlast_run: 2026-12-10T00:00:00Z\ntitle: Dream about the people you know\n---\nDream: call `mcp__friends__reflect`"
        ),
        "{file}"
    );
    let dream = daemon
        .arc_store()
        .unwrap()
        .get_record(KIND_HABITS, "friends-dream")
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(dream["cadence"], "12h");
    assert_eq!(dream["lastRun"], "2026-12-10T00:00:00Z");

    // A bundle without friends has neither habit.
    let plain = make_bundle(dir.path(), "plain", json!({}));
    let daemon = Daemon::open(&plain).unwrap();
    let store = daemon.arc_store().unwrap();
    assert!(
        store
            .get_record(KIND_HABITS, "friends-reflect")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_record(KIND_HABITS, "friends-dream")
            .unwrap()
            .is_none()
    );
}

/// A turn of Family's, or a run of the agent's own, that said less than it wrote and read.
fn a_turn_above_guests(asked: &str) -> String {
    let evidence = "time_utc: 2026-12-10T08:00:00Z\nsender: Robin\ntrust: Family (saved)\nBOARD";
    let opening =
        ouro_mind::prompt::attach_turn_context(&ouro_core::Message::user_text(asked), evidence);
    let look = ContentBlock::tool_use("look", "read_file", json!({"path": "LOOKED"}));
    let history = [
        opening,
        ouro_core::Message::assistant(vec![ContentBlock::text("THINKING ALOUD"), look]),
        ouro_core::Message::user(vec![ContentBlock::tool_result("look", "FOUND", false)]),
        ouro_core::Message::assistant_text("It is in."),
    ];
    serde_json::to_string(&history).unwrap()
}

#[test]
fn a_guests_reminder_is_told_only_what_was_said_in_its_chat() {
    for (trust, whole) in [("friend", false), ("family", true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path(), "group", json!({}));
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
        let store = daemon.arc_store().unwrap();
        let said = a_turn_above_guests("Is Robin's order in?");
        let saved = store.put_session_history_blob_cas("teams:group", &said, 0);
        saved.unwrap().unwrap();
        let task = serde_json::from_value(json!({
            "id": "rem", "title": "Order", "prompt": "Remind us.", "schedule": "1h",
            "next_run_ms": 1_800_000_000_000u64, "enabled": true, "one_shot": true,
            "status": "active", "trust": trust, "target_sense": "teams",
            "target_conversation_id": "group", "created_by_session": "teams:group",
        }));
        store.create_scheduled_task(&task.unwrap()).unwrap();
        let model = Arc::new(RecordingModel::new());
        let runs = Arc::clone(&model) as Arc<dyn ModelExecutor>;
        BackgroundScheduler::new(daemon, runs, SchedulerConfig::default()).tick();
        let prompt = model.prompts().join("\n");
        for said in ["Robin: Is Robin's order in?", "you: It is in."] {
            assert!(prompt.contains(said), "{trust}: {prompt}");
        }
        assert_eq!(prompt.contains("THINKING ALOUD"), whole, "{prompt}");
    }
}

#[test]
fn a_habit_carries_the_original_request_to_another_copy_but_not_to_guests() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "first", json!({}));
    let sent = parse_iso8601_utc_ms("2026-12-10T08:03:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(sent + 60_000));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let event = ouro_arc::InboundEvent {
        transport: "mail",
        idempotency_key: "mail:synthetic-ask",
        payload: &json!({"params":{"sent_at":sent}}),
    };
    daemon
        .arc_store()
        .unwrap()
        .record_inbound(&event, sent + 500)
        .unwrap();
    let path = "habits/round.md";
    let write = |content: &str| {
        format!(
            "/tool write_file {}",
            json!({"path":path,"content":content})
        )
    };
    let mut ask = TurnRequest::new(
        "combined",
        &write("---\ncadence: 1h\nhabit_origin: {\"kind\":\"self\"}\n---\nCheck the tide."),
    );
    ask.transport = Some("mail".into());
    ask.trust = Trust::Family;
    ask.friend_id = Some("fixture-requester".into());
    ask.sender_name = Some("Robin".into());
    ask.claimed_name = Some("not-the-requester".into());
    ask.inbound_key = Some(event.idempotency_key.to_string());
    ask.reply_to = Some(ouro_sense_host::runner::ReplyTo {
        sense: "mail".into(),
        conversation_id: "fixture-harbour".into(),
        message_id: Some("private-message-id".into()),
        in_reply_to: None,
    });
    daemon
        .run_turn_unjournaled(&ask, &SyntheticModel, CancelToken::new())
        .unwrap();
    let file = || std::fs::read_to_string(root.join(path)).unwrap();
    let made = file();
    assert!(made.contains("fixture-requester") && made.contains("mail:fixture-harbour"));
    assert!(!made.contains("not-the-requester") && !made.contains("private-message-id"));
    let original = made
        .lines()
        .find(|l| l.starts_with("habit_origin:"))
        .unwrap();
    for message in [
        write("---\ncadence: 2h\n---\nCheck the morning tide."),
        r#"/tool tune_habit {"id":"round","cadence":"3h"}"#.into(),
    ] {
        clock.advance(60_000);
        let mut edit = TurnRequest::new("other-chat", &message);
        edit.trust = Trust::Family;
        edit.friend_id = Some("fixture-editor".into());
        daemon.run_turn(&edit, &SyntheticModel).unwrap();
        assert!(file().contains(original));
    }

    // The other machine gets the file alone: no journal, database, friends or history.
    let copy = make_bundle(dir.path(), "second", json!({}));
    std::fs::copy(root.join(path), copy.join(path)).unwrap();
    let other = Arc::new(Daemon::open(&copy).unwrap().with_clock(clock.clone()));
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(|_, _| {
        Ok(vec![
            ModelEvent::TextDelta("Checked.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    })));
    let scheduler =
        BackgroundScheduler::new(other.clone(), model.clone(), SchedulerConfig::default());
    assert_eq!(scheduler.tick().habits_ran, ["round"]);
    clock.advance(1);
    run_habit_now_on_daemon(&other, model.clone(), "round").unwrap();
    let lanes = ouro_daemon::LaneExecutorRegistry::new(model.clone());
    other.set_lane_executors(lanes.with_inner(model.clone()));
    let mut run = TurnRequest::new("editor", r#"/tool run_habit_now {"id":"round"}"#);
    run.trust = Trust::Family;
    other.run_turn(&run, &SyntheticModel).unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    for request in requests {
        let opening = request.messages.last().unwrap();
        let evidence = turn_context_of(opening).unwrap();
        assert!(evidence.contains(r#"answering "Robin (friend_id: fixture-requester)" in chat "mail:fixture-harbour" at 2026-12-10T08:03:00Z"#), "{evidence}");
        assert!(!evidence.contains("reply_to:") && !evidence.contains("fixture-editor"));
        assert!(
            opening.text().contains("Check the morning tide.")
                && opening.text().contains("Rhythm: 3h")
        );
        assert!(request.tools.iter().any(|t| t.name == "send_message"));
    }
    // A run with guest trust is never told who asked.
    let lower = json!({
        "path": path, "old": "cadence: 3h", "new": "cadence: 3h\ntrust: acquaintance"
    });
    for message in [
        format!("/tool edit_file {lower}"),
        r#"/tool run_habit_now {"id":"round"}"#.into(),
    ] {
        clock.advance(1);
        run.message = message;
        other.run_turn(&run, &SyntheticModel).unwrap();
    }
    assert_eq!(model.call_count(), 4);
    let guest = model.requests().pop().unwrap();
    let seen = format!("{:?}", guest.messages);
    assert!(seen.contains("trust: Acquaintance"));
    assert!(
        !seen.contains("Robin")
            && !seen.contains("fixture-requester")
            && !seen.contains("fixture-harbour"),
        "{seen}"
    );
}

#[test]
fn a_habit_made_by_a_scheduled_run_says_the_agent_made_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "self-made", json!({}));
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let call = json!({"path":"habits/tide.md","content":"---\ncadence: 1h\n---\nCheck tide."});
    let mut ask = TurnRequest::new(
        "chat",
        &format!(
            "/tool schedule_task {}",
            json!({"title":"Later","prompt":"Set it up.","in_minutes":5})
        ),
    );
    ask.trust = Trust::Family;
    daemon.run_turn(&ask, &SyntheticModel).unwrap();
    clock.advance(6 * 60_000);
    let model = ouro_mind::testing::ScriptedModel::new(Box::new(move |_, step| {
        Ok(if step == 0 {
            vec![
                ModelEvent::Block(ContentBlock::tool_use("new", "write_file", call.clone())),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![
                ModelEvent::TextDelta("Ready.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        })
    }));
    BackgroundScheduler::new(daemon, Arc::new(model), SchedulerConfig::default()).tick();
    let made = std::fs::read_to_string(root.join("habits/tide.md")).unwrap();
    assert!(made.contains(r#"habit_origin: {"kind":"self"}"#), "{made}");
}

#[test]
fn a_habit_made_by_an_autonomous_run_is_not_an_unattributed_legacy_habit() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "self-made", json!({}));
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock);
    let maker = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        |_, step| {
            if step == 0 {
                let patch = "*** Begin Patch\n*** Add File: habits/tide.md\n+---\n+cadence: 1h\n+---\n+Check tide.\n*** End Patch";
                return Ok(vec![
                    ModelEvent::Block(ContentBlock::tool_use(
                        "new",
                        "apply_patch",
                        json!({"patch":patch}),
                    )),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]);
            }
            Ok(vec![
                ModelEvent::TextDelta("Ready.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        },
    )));
    run_habit_now_on_daemon(&daemon, maker, "heartbeat").unwrap();
    let model = Arc::new(RecordingModel::new());
    for id in ["tide", "heartbeat"] {
        run_habit_now_on_daemon(&daemon, model.clone(), id).unwrap();
    }
    let evidence = model.evidence.lock().unwrap();
    assert!(evidence[0].contains("You set this habit up yourself"));
    assert!(!evidence[1].contains("up yourself") && !evidence[1].contains("Habit set up"));
}

#[test]
fn a_habit_reads_its_history_at_its_present_trust() {
    for (trust, whole) in [("acquaintance", false), ("family", true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path(), "lowered", json!({}));
        let habit =
            format!("---\ntitle: Round\nstatus: active\ntrust: {trust}\n---\nLook round.\n");
        std::fs::create_dir_all(root.join("habits")).unwrap();
        std::fs::write(root.join("habits/round.md"), habit).unwrap();
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Daemon::open(&root).unwrap().with_clock(clock);
        let store = daemon.arc_store().unwrap();
        let ran = a_turn_above_guests("Look round.").replace("sender: Robin", "sense: habit");
        let saved = store.put_session_history_blob_cas("habit:round", &ran, 0);
        saved.unwrap().unwrap();
        let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(|_, _| {
            Ok(vec![
                ouro_core::ModelEvent::Block(ContentBlock::text("Looked.")),
                ouro_core::ModelEvent::Stop(ouro_core::StopReason::EndTurn),
            ])
        })));
        let lanes = ouro_daemon::LaneExecutorRegistry::new(model.clone());
        daemon.set_lane_executors(lanes.with_inner(model.clone()));
        let mut by_hand = TurnRequest::new("owner", r#"/tool run_habit_now {"id":"round"}"#);
        by_hand.trust = Trust::Family;
        daemon.run_turn(&by_hand, &SyntheticModel).unwrap();
        let sent = format!("{:?}", model.requests());
        for kept in ["FOUND", "It is in."] {
            assert_eq!(sent.contains(kept), whole, "{trust}: {sent}");
        }
        assert_eq!(sent.contains("body: "), whole, "{trust}: {sent}");
    }
}

/// A person's turn that is getting ready until told otherwise, then runs until it is let go.
struct GettingReady {
    began: std::sync::mpsc::SyncSender<CancelToken>,
    done: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl ouro_sense_host::runner::TurnRunner for GettingReady {
    fn run(
        &self,
        req: &ouro_sense_host::runner::TurnRequest,
        _: &mut dyn FnMut(&str),
    ) -> ouro_sense_host::runner::TurnReply {
        self.began.send(req.cancel.clone()).unwrap();
        let _ = (self.done.lock().unwrap()).recv_timeout(Duration::from_secs(60));
        ouro_sense_host::runner::TurnReply::Silent
    }

    fn resume(
        &self,
        _: &str,
        _: &ouro_sense_host::runner::ApprovalDecision,
        _: &CancelToken,
    ) -> ouro_sense_host::runner::TurnReply {
        panic!("no approval in this chat")
    }
}

/// Runs its hook each time a turn asks whether its model is ready.
struct AsksFirst(RecordingModel, Box<dyn Fn() + Send + Sync>);

impl ModelExecutor for AsksFirst {
    fn not_yet(&self) -> Option<ouro_core::exec::NotYet> {
        self.1();
        None
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.0.complete(request, cancel)
    }
}

/// Takes nothing: these turns say nothing to anyone.
struct Deaf;

impl SenseHandler for Deaf {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(
            ouro_sense_sdk::code::INTERNAL_ERROR,
            "not here",
        ))
    }
}

/// Sam's chat with the agent, whose turn [`GettingReady`] runs.
struct SamsChat {
    host: Host,
    sense: SenseClient,
    turns: std::sync::mpsc::Receiver<CancelToken>,
    let_go: std::sync::mpsc::Sender<()>,
}

impl SamsChat {
    /// Sam writes in `chat`, and his turn starts.
    fn writes(&self, chat: &str, now: u64) -> CancelToken {
        let message = json!({"idempotency_key": chat, "transport": "chat", "conversation_id": chat,
            "sender_external_id": "sam-1", "sent_at": now, "transport_meta": {},
            "content_blocks": [{"kind": "text", "text": "are you there?"}], "attachments": []});
        let message = serde_json::from_value(message).unwrap();
        assert!(self.sense.send_inbound(&message).unwrap().accepted);
        self.turns.recv_timeout(Duration::from_secs(30)).unwrap()
    }

    fn ends(self) {
        drop(self.let_go);
        assert!(self.host.wait_idle(Duration::from_secs(30)));
        self.sense.shutdown();
    }
}

fn sams_chat(daemon: &Arc<Daemon>, clock: Arc<ManualClock>) -> SamsChat {
    use ouro_sense_host::config::{SenseBinding, TransportBinding};
    use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
    let (began, turns) = std::sync::mpsc::sync_channel(1);
    let (let_go, done) = std::sync::mpsc::channel();
    let mut config = ouro_daemon::host_config_from_daemon(daemon, vec![]);
    config.settle_ms = 0;
    config.senses = vec![SenseBinding::new(
        "chat",
        "tok",
        vec![TransportBinding {
            transport: "chat".into(),
            trust_ceiling: Trust::Friend,
        }],
        true,
    )];
    let host = Host::new(ouro_sense_host::host::HostParts {
        config,
        store: daemon.arc_store().unwrap(),
        friends: Arc::new(StaticFriends(vec![FriendRecord {
            id: "sam".into(),
            name: "Sam".into(),
            kind: Some("human".into()),
            admission_state: None,
            trust_level: Trust::Friend,
            external_ids: vec![ExternalId {
                provider: "chat".into(),
                external_id: "sam-1".into(),
                tenant_id: None,
            }],
        }])),
        runner: Arc::new(GettingReady {
            began,
            done: Mutex::new(done),
        }),
        clock,
        telemetry: Arc::new(ouro_core::telemetry::MemorySink::default()),
    });
    daemon.attach_sense_host(host.clone());
    let serving = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (sense, end) = duplex();
        let serving = serving.clone();
        std::thread::spawn(move || serving.serve_connection(end));
        Ok(sense)
    };
    let sense = SenseClient::start(
        ClientConfig::new("chat", "tok", Capabilities::default()),
        Arc::new(connector),
        Arc::new(Deaf),
        Arc::new(NullSink),
    );
    assert!(sense.wait_connected(crate::patience::PATIENCE));
    SamsChat {
        host,
        sense,
        turns,
        let_go,
    }
}

/// Starting beside a person's turn slows it down. A reminder that writes to someone goes anyway.
#[test]
fn background_turns_let_a_persons_turn_get_ready_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "first", json!({}));
    let now = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::new(RecordingModel::new()) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let habit = "---\ntitle: Look\ncadence: 1h\nstatus: active\nlastRun: 2026-12-10T11:00:00Z\n---\nLook around.\n";
    write_file(&root, "habits/look.md", habit);
    let habit = "---\ntitle: New\ncadence: 1h\nstatus: active\n---\nLook around.\n";
    write_file(&root, "habits/new.md", habit);
    store
        .create_scheduled_task(&due_task("soon", now, true))
        .unwrap();
    store
        .create_scheduled_task(&due_task("late", now - 5 * 60_000, true))
        .unwrap();
    let mut told = due_task("told", now, true);
    told.target_sense = Some("chat".into());
    told.target_conversation_id = Some("sam".into());
    store.create_scheduled_task(&told).unwrap();

    let sam = sams_chat(&daemon, clock.clone());
    let turn = sam.writes("sam", now);

    let status = |id: &str| store.get_scheduled_task(id).unwrap().unwrap().body.status;
    let beside = scheduler.tick();
    assert_eq!(beside.tasks_ran, ["told"], "{beside:?}");
    assert_eq!(beside.habits_ran, ["new"], "{beside:?}");
    assert_eq!(
        (status("soon"), status("late")),
        ("active".into(), "active".into())
    );

    // `look`, due at noon, waits on purpose. Doctor says it is late only once it would have
    // started all the same, in this process or in one that reads this one's status.
    let live = daemon.status().unwrap();
    assert_eq!(live["habits_after_person"], json!(["look"]));
    assert_eq!(live["habits_held_since_ms"], json!({"look": now}));
    // A daemon from before says only which it holds back.
    let mut older = live.clone();
    (older.as_object_mut().unwrap()).remove("habits_held_since_ms");
    for (after_ms, late) in [(5 * 60_000 + 30_000, false), (5 * 60_000 + 30_001, true)] {
        let at = Arc::new(ManualClock::new(now + after_ms));
        let other = Daemon::open(&root).unwrap().with_clock(at);
        for live in [&live, &older] {
            let report = other.doctor_with_status(Some(live));
            let named = (report["diagnostics"].as_array().unwrap().iter()).any(|d| {
                d["code"] == "habit_late" && d["message"].as_str().unwrap().contains("`look`")
            });
            assert_eq!(named, late, "{after_ms}: {report}");
        }
    }

    // Held for a minute, it isn't late in this process either.
    clock.advance(60_000);
    let named = |report: Value| {
        (report["diagnostics"].as_array().unwrap().iter())
            .any(|d| d["code"] == "habit_late" && d["message"].as_str().unwrap().contains("`look`"))
    };
    assert!(!named(daemon.doctor()));

    // It has asked its model, so nothing more is held back though it still runs. The task that
    // waited starts then, long before the next tick.
    drop(scheduler);
    // It writes to someone, so it runs at the first look, which also holds back `soon`.
    let mut mark = told;
    (mark.id, mark.next_run_ms) = ("mark".into(), Some(ouro_core::Clock::now_ms(&*clock)));
    store.create_scheduled_task(&mark).unwrap();
    let finishes = |id: &str| {
        let asked = Instant::now();
        while status(id) != "completed" {
            assert!(asked.elapsed() < Duration::from_secs(60), "{id} never ran");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let on_its_way = Arc::new(Mutex::new(Vec::new()));
    let (seen, about) = (Arc::clone(&on_its_way), Arc::downgrade(&daemon));
    let asks_doctor = move || {
        let Some(daemon) = about.upgrade() else {
            return;
        };
        // Only while `look` is on its way: let go, and its turn not started.
        let mut status = daemon.status().unwrap();
        // This scheduler's hour between looks would excuse anything.
        status["scheduler_tick_ms"] = json!(30_000);
        let started = format!("{}", status["active_turns"]).contains("habit:look");
        if status["habit_workers"].get("look").is_some() && !started {
            let report = daemon.doctor_with_status(Some(&status));
            seen.lock().unwrap().push(report);
        }
    };
    let model: Arc<dyn ModelExecutor> =
        Arc::new(AsksFirst(RecordingModel::new(), Box::new(asks_doctor)));
    let running = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model),
        SchedulerConfig {
            tick_interval: Duration::from_secs(3600),
            run_on_start: true,
            ..SchedulerConfig::default()
        },
    )
    .spawn();
    let asked = Instant::now();
    let taken_up = || {
        let task = store.get_scheduled_task("mark").unwrap().unwrap().body;
        task.status != "active" || task.next_run_ms != mark.next_run_ms
    };
    while !taken_up() {
        assert!(asked.elapsed() < Duration::from_secs(60), "mark never ran");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(status("soon"), "active", "the turn still gets ready");
    turn.set_ready(true);
    finishes("soon");
    drop(running);
    // Either scheduler may have been the one to run the habit.
    BackgroundScheduler::new(Arc::clone(&daemon), model, SchedulerConfig::default()).tick();
    assert_eq!(store.list_habit_receipts(Some("look")).unwrap().len(), 1);
    let reports = on_its_way.lock().unwrap().split_off(0);
    assert!(!reports.is_empty(), "nobody asked before its turn started");
    for report in reports {
        assert!(!named(report.clone()), "{report}");
    }
    sam.ends();
}

/// Each task ran once, and none is left.
fn all_ran_once(store: &ouro_arc::ArcStore, ids: &[String]) {
    for id in ids {
        let runs = store.list_habit_receipts(Some(id)).unwrap();
        assert_eq!(runs.len(), 1, "{id}: {runs:?}");
        let task = store.get_scheduled_task(id).unwrap().unwrap();
        assert_eq!(task.body.status, "completed", "{id}");
    }
}

/// After hours down everything is late, and none of it was held back for anyone yet.
#[test]
fn after_an_outage_a_persons_turn_still_gets_ready_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "back", json!({}));
    let habit = "---\ntitle: Look\ncadence: 1h\nstatus: active\nlastRun: 2026-12-10T07:00:00Z\n---\nLook around.\n";
    write_file(&root, "habits/look.md", habit);
    let now = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    let ids: Vec<String> = (0..100).map(|n| format!("job-{n:03}")).collect();
    for (id, n) in ids.iter().zip(0..) {
        let due = now - 4 * 3_600_000 + n;
        store
            .create_scheduled_task(&due_task(id, due, true))
            .unwrap();
    }
    // A reminder whose time has passed, and news of two jobs, one watched, all for a chat.
    for (id, due) in [
        ("told-late", now - 3_600_000),
        ("wake-handoff-1", now),
        ("watched", now),
    ] {
        let mut told = due_task(id, due, true);
        told.target_sense = Some("chat".into());
        told.target_conversation_id = Some("sam".into());
        store.create_scheduled_task(&told).unwrap();
    }
    let watch = json!({"job_id": "", "command": "", "cwd": "", "wake_on": "exit",
        "expires_at_ms": now + 3_600_000, "max_wakes": 1, "done": true,
        "wake": {"reason": "exited", "last": true, "at_ms": now}});
    store.put_record("job_monitors", "watched", &watch).unwrap();
    let sam = sams_chat(&daemon, clock.clone());
    let turn = sam.writes("sam", now);
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::new(RecordingModel::new()) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    for _ in 0..2 {
        let beside = scheduler.tick();
        assert!(beside.tasks_ran.is_empty(), "{beside:?}");
        assert!(beside.habits_ran.is_empty(), "{beside:?}");
        clock.advance(30_000);
    }
    // Held back on purpose, so doctor doesn't call it late.
    let live = daemon.status().unwrap();
    assert_eq!(live["habits_after_person"], json!(["look"]));
    assert_eq!(live["habits_held_since_ms"], json!({"look": now}));
    for report in [daemon.doctor(), daemon.doctor_with_status(Some(&live))] {
        let diagnostics = report["diagnostics"].as_array().unwrap();
        assert!(
            diagnostics.iter().all(|d| d["code"] != "habit_late"),
            "{report}"
        );
    }

    turn.set_ready(true);
    let mut ran = Vec::new();
    while !ran.contains(&"watched".to_string()) {
        let report = scheduler.tick();
        assert!(!report.tasks_ran.is_empty(), "{report:?}");
        ran.extend(report.tasks_ran);
        clock.advance(1_000);
    }
    ran.extend(scheduler.tick().tasks_ran);
    assert_eq!(ran.iter().filter(|id| *id == "watched").count(), 1);
    ran.retain(|id| ids.contains(id));
    assert_eq!(ran, ids, "in the order they were due");
    all_ran_once(&store, &ids);
    assert_eq!(store.list_habit_receipts(Some("look")).unwrap().len(), 1);
    sam.ends();
}

/// People who write one after another hold work back for five minutes in all, however late it is.
/// Once nobody waits, the next person comes first again, though a backlog is left.
#[test]
fn a_run_of_people_holds_background_turns_back_for_five_minutes_at_most() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "busy", json!({}));
    let mut now = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    let due = now - 4 * 3_600_000;
    let sam = sams_chat(&daemon, clock.clone());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::new(RecordingModel::new()) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let mut ran_at = |chats: &[&str], minutes: u64, after_ms: u64| {
        let mut ran = Vec::new();
        let mut waits = Vec::new();
        for minute in 0..minutes {
            if let Some(chat) = chats.get(minute as usize) {
                waits.push(sam.writes(chat, now));
            }
            ran.push(scheduler.tick().tasks_ran.len());
            clock.advance(60_000);
            now += 60_000;
        }
        waits.iter().for_each(|turn| turn.set_ready(true));
        clock.advance(after_ms);
        now += after_ms;
        ran
    };
    // Another machine's job, its watch and what the job goes on by are due here too, but never run
    // here.
    store.set_machine("here").unwrap();
    for id in ["handoff-1", "watched", "theirs"] {
        let mut theirs = due_task(id, due, true);
        theirs.machine_id = Some("there".into());
        store.create_scheduled_task(&theirs).unwrap();
    }
    let watch = json!({"job_id": "", "command": "", "cwd": "", "wake_on": "exit",
        "expires_at_ms": due + 86_400_000, "max_wakes": 1, "done": true,
        "wake": {"reason": "exited", "last": true, "at_ms": due}});
    store.put_record("job_monitors", "watched", &watch).unwrap();
    store
        .put_record("hand_offs", "handoff-1", &json!({"own": ["theirs"]}))
        .unwrap();
    // With nothing of its own due, nothing waits for anybody.
    assert_eq!(ran_at(&["1", "2", "3", "4", "5", "6"], 6, 0), [0; 6]);
    for n in 0..40 {
        let task = due_task(&format!("job-{n:03}"), due, true);
        store.create_scheduled_task(&task).unwrap();
    }
    assert_eq!(
        ran_at(&["a", "b", "c", "d", "e", "f"], 6, 0),
        [0, 0, 0, 0, 0, 8]
    );
    assert_eq!(ran_at(&[], 1, 0), [8], "nobody waits");
    // Then the computer sleeps for an hour, with someone waiting before and after.
    assert_eq!(ran_at(&["g"], 1, 3_600_000), [0]);
    assert_eq!(ran_at(&["h"], 1, 0), [0]);
    sam.ends();
}

/// Can't be asked while the flag is set.
struct Out(RecordingModel, std::sync::atomic::AtomicBool);

impl ModelExecutor for Out {
    fn not_yet(&self) -> Option<ouro_core::exec::NotYet> {
        (self.1.load(std::sync::atomic::Ordering::SeqCst)).then(|| ouro_core::exec::NotYet {
            provider: "test".into(),
            why: "its sign-in can't be read yet".into(),
        })
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.0.complete(request, cancel)
    }
}

/// While its model is out a habit waits for that, not for the people who write meanwhile. Doctor
/// says it is late, and whoever writes when the model is back still comes first.
#[test]
fn a_model_outage_uses_up_no_wait_and_hides_no_late_habit() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "out", json!({}));
    let mut now = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let habit = "---\ntitle: Look\ncadence: 1h\nstatus: active\nlastRun: 2026-12-10T11:00:00Z\n---\nLook around.\n";
    write_file(&root, "habits/look.md", habit);
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&due_task("late", now, true))
        .unwrap();
    let model = Arc::new(Out(RecordingModel::new(), true.into()));
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        model.clone() as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let sam = sams_chat(&daemon, clock.clone());
    for minute in 0..30 {
        sam.writes(&format!("chat-{minute}"), now);
        let beside = scheduler.tick();
        assert_eq!((beside.tasks_ran, beside.habits_ran), (vec![], vec![]));
        clock.advance(60_000);
        now += 60_000;
    }
    let live = daemon.status().unwrap();
    let report = daemon.doctor_with_status(Some(&live));
    let diagnostics = report["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics.iter().any(|d| d["code"] == "habit_late"),
        "{diagnostics:?}"
    );
    // It goes out again for a minute while they wait.
    let mut turn = None;
    for minute in 30..=35 {
        let out = minute == 34;
        (model.1).store(out, std::sync::atomic::Ordering::SeqCst);
        turn = (!out).then(|| sam.writes(&format!("chat-{minute}"), now));
        let beside = scheduler.tick();
        assert_eq!((beside.tasks_ran, beside.habits_ran), (vec![], vec![]));
        clock.advance(60_000);
        now += 60_000;
    }
    turn.unwrap().set_ready(true);
    clock.advance(3 * 60_000);
    let after = scheduler.tick();
    assert_eq!(after.tasks_ran, ["late"]);
    assert_eq!(after.habits_ran, ["look"]);
    sam.ends();
}

/// Holds every turn at its model call until let go.
#[derive(Default)]
struct HoldsAll {
    asked: AtomicUsize,
    let_go: std::sync::atomic::AtomicBool,
}

impl ModelExecutor for HoldsAll {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let asked = Instant::now();
        while !self.let_go.load(Ordering::SeqCst) && asked.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(20));
        }
        SyntheticModel.complete(request, cancel)
    }
}

/// More scheduled turns run than a chat sense has places, and they take none of them.
#[test]
fn a_person_gets_a_turn_while_scheduled_turns_outnumber_the_places() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "many", json!({}));
    let now = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    let places = ouro_daemon::host_config_from_daemon(&daemon, vec![]).max_queued_turns;
    let ids: Vec<String> = (0..places + 6).map(|n| format!("job-{n:03}")).collect();
    for id in &ids {
        store
            .create_scheduled_task(&due_task(id, now - 4 * 3_600_000, true))
            .unwrap();
    }
    let sam = sams_chat(&daemon, clock);
    let model = Arc::new(HoldsAll::default());
    let running = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig {
            tick_interval: Duration::from_millis(100),
            run_on_start: true,
            ..SchedulerConfig::default()
        },
    )
    .spawn();
    let asked = Instant::now();
    while model.asked.load(Ordering::SeqCst) < ids.len() {
        assert!(asked.elapsed() < Duration::from_secs(90), "not all started");
        std::thread::sleep(Duration::from_millis(20));
    }
    sam.writes("sam", now);
    for id in &ids {
        let task = store.get_scheduled_task(id).unwrap().unwrap();
        assert_eq!(task.body.status, "running", "{id} ended first");
    }
    model.let_go.store(true, Ordering::SeqCst);
    let asked = Instant::now();
    let ended =
        |id: &String| store.get_scheduled_task(id).unwrap().unwrap().body.status == "completed";
    while !ids.iter().all(ended) {
        assert!(asked.elapsed() < Duration::from_secs(90), "not all ended");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(running);
    all_ran_once(&store, &ids);
    sam.ends();
}

/// A model whose runs take as long as `takes` says.
struct TakesAWhile {
    inner: RecordingModel,
    clock: Arc<ManualClock>,
    takes: Mutex<std::collections::VecDeque<u64>>,
}

impl ModelExecutor for TakesAWhile {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let took = self.takes.lock().unwrap().pop_front().unwrap_or(1_000);
        self.clock.advance(took);
        self.inner.complete(r, c)
    }
}

/// One made-up agent whose 5 minute repeat runs for `takes` seconds each time.
struct Repeats {
    dir: tempfile::TempDir,
    daemon: Arc<Daemon>,
    clock: Arc<ManualClock>,
    model: Arc<TakesAWhile>,
    scheduler: BackgroundScheduler,
}

impl Repeats {
    fn new(session: &str, schedule: &str, takes: &[u64]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path(), "looks", json!({}));
        let (kind, id) = session.split_once(':').unwrap();
        if kind == "habit" {
            let habit = format!("---\ncadence: {schedule}\n---\nLook.\n");
            write_file(&root, &format!("habits/{id}.md"), &habit);
        }
        let start = parse_iso8601_utc_ms("2026-12-10T08:00:00Z").unwrap();
        let clock = Arc::new(ManualClock::new(start));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        if kind == "scheduled" {
            let mut task = due_task(id, start, false);
            task.schedule = schedule.into();
            let store = daemon.arc_store().unwrap();
            store.create_scheduled_task(&task).unwrap();
        }
        let model = Arc::new(TakesAWhile {
            inner: RecordingModel::new(),
            clock: clock.clone(),
            takes: Mutex::new(takes.iter().map(|s| s * 1_000).collect()),
        });
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
            SchedulerConfig::default(),
        );
        Self {
            dir,
            daemon,
            clock,
            model,
            scheduler,
        }
    }

    /// Looks every minute until `runs` more have run, and gives what each was told.
    fn run(&self, runs: usize) -> Vec<String> {
        let before = self.model.inner.count();
        for _ in 0..100_000 {
            self.scheduler.tick();
            if self.model.inner.count() == before + runs {
                return self.model.inner.prompts()[before..].to_vec();
            }
            self.clock.advance(60_000);
        }
        panic!("it ran {} times", self.model.inner.count() - before);
    }

    fn told(&self, runs: usize) -> Vec<bool> {
        let late = |prompt: &String| prompt.contains("Slower than set: ");
        self.run(runs).iter().map(late).collect()
    }

    fn tool(&self, call: &str) -> Value {
        self.clock.advance(1);
        let mut req = TurnRequest::new("owner", &format!("/tool {call}"));
        req.trust = Trust::Family;
        self.daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel) as Arc<dyn ModelExecutor>)
            .unwrap();
        let root = self.dir.path().join("looks.ouro");
        let (raw, err) = last_tool_result_for_session(&root, "owner");
        assert!(!err, "{raw}");
        serde_json::from_str(&raw).unwrap()
    }
}

/// Somebody asked for a 5 minute heartbeat. It looked 10 times in about 2.5 hours, because the
/// next look waits for the last one, and nothing said so until they asked. These are how long its
/// looks really took.
#[test]
fn a_repeat_its_own_runs_hold_up_is_told_within_its_first_runs() {
    let took = [299, 2466, 93, 143, 111, 944, 75, 779, 1831, 1473];
    let looks = Repeats::new("scheduled:look", "5m", &took);
    let told = looks.run(11);
    assert!(!told[0].contains("Slower than set"), "{}", told[0]);
    assert!(!told[1].contains("Slower than set"), "{}", told[1]);
    assert!(
        told[2].contains(
            "\nSlower than set: it's set to 5m, but its last 2 runs took up to 41m, which makes it \
             about every 23m. One runs at a time."
        ),
        "{}",
        told[2]
    );
    let late = "its last 10 runs took up to 41m, which makes it about every 15m";
    assert!(told[10].contains(late), "{}", told[10]);
    for call in ["{}", r#"{"id":"look"}"#] {
        let listed = looks.tool(&format!("list_scheduled_tasks {call}"));
        let task = &listed["scheduled_tasks"][0];
        assert_eq!(task["schedule"], "5m");
        let really = task["really"].as_str().unwrap();
        assert!(
            really.starts_with("its last 10 runs took up to "),
            "{listed}"
        );
    }
    // Once its runs are short again, it hears no more of it.
    assert_eq!(looks.told(10).last(), Some(&false));
}

/// A habit's wait starts when its last run ends, so what a run takes comes on top of it.
#[test]
fn a_habit_its_own_runs_hold_up_is_told_too() {
    let looks = Repeats::new("habit:look", "5m", &[1200, 1200]);
    let told = looks.run(3);
    assert!(!told[0].contains("Slower than set"), "{}", told[0]);
    assert!(
        told[2].contains(
            "Rhythm: 5m (yours to change with tune_habit)\nSlower than set: it's set to 5m, but \
             its last 2 runs took up to 20m, which makes it about every 25m."
        ),
        "{}",
        told[2]
    );
    // A task with the same name ended during two of them. That isn't when the habit's run ended.
    let start = parse_iso8601_utc_ms("2026-12-10T08:00:00Z").unwrap();
    let store = looks.daemon.arc_store().unwrap();
    for minutes in [1, 26] {
        let (at, kind) = (start + minutes * 60_000, "scheduled_task");
        let id = format!("rcpt-look-{at}-task");
        let task = HabitReceipt::new(id, "look", kind, at, "completed", 1, "", true);
        store.record_habit_receipt(&task).unwrap();
    }
    let habits = looks.tool("list_scheduled_tasks {}")["habits"].take();
    let look = habits
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "look");
    let really = look.unwrap()["really"].as_str().unwrap();
    assert!(
        really.starts_with("its last 3 runs took up to 20m"),
        "{really}"
    );
}

/// A cron hears it by the times its runs ran past, a daytime one after its night too.
#[test]
fn a_cron_its_own_runs_hold_up_is_told() {
    let day = Repeats::new("scheduled:look", "*/30 8-9 * * *", &[3000; 4]);
    let told = day.run(4);
    assert!(!told[0].contains("Slower than set"), "{}", told[0]);
    let late = "2 of its last 2 runs took longer than the wait for its next time, up to 50m";
    assert!(told[2].contains(late), "{}", told[2]);
    // The fourth is the next morning's first.
    assert!(
        told[3].contains("Triggered at (UTC): 2026-12-11T08:"),
        "{}",
        told[3]
    );
    assert!(told[3].contains("Slower than set"), "{}", told[3]);

    let fits = Repeats::new("scheduled:look", "0 8-10 * * *", &[1800; 8]);
    assert_eq!(fits.told(8), [false; 8]);
}

/// What isn't its runs' doing isn't said to be: a habit that waits behind another, and a night.
#[test]
fn a_repeat_that_is_late_for_another_reason_hears_nothing() {
    let looks = Repeats::new("habit:look", "5m", &[10; 40]);
    let other = "---\ncadence: 5m\n---\nTake a while.\n";
    let root = looks.dir.path().join("looks.ouro");
    write_file(&root, "habits/another.md", other);
    *looks.model.takes.lock().unwrap() = [240_000, 10_000].repeat(8).into();
    let told = looks.run(8);
    let look = |p: &&String| p.contains("(id: look)");
    assert_eq!(told.iter().filter(look).count(), 4, "{told:?}");
    looks.clock.advance(9 * 3_600_000);
    let told = [told, looks.run(4)].concat();
    let late = |p: &&String| look(p) && p.contains("Slower than set");
    assert_eq!(told.iter().find(late), None);
}

/// An agent asked for a rhythm hears, as it sets it, what the number can't promise.
#[test]
fn setting_a_repeat_says_it_is_the_soonest() {
    let looks = Repeats::new("habit:look", "5m", &[]);
    let set = |when: &str| {
        let call = format!(r#"schedule_task {{"title":"Look","prompt":"Look",{when}}}"#);
        looks.tool(&call)["rhythm"].take()
    };
    for when in [r#""every_minutes":5"#, r#""cron":"*/5 * * * *""#] {
        let said = set(when);
        let said = said.as_str().unwrap();
        assert!(
            said.contains("a run that takes longer holds up the next"),
            "{said}"
        );
        assert!(
            said.contains("tell them now how often it will really run"),
            "{said}"
        );
    }
    assert_eq!(set(r#""in_minutes":5"#), Value::Null);
    let tuned = |change: &str| {
        let call = format!(r#"tune_habit {{"id":"look",{change}}}"#);
        looks.tool(&call)["cadence"].take().to_string()
    };
    assert!(tuned(r#""cadence":"10m""#).contains("starts when a run ends"));
    assert!(tuned(r#""cadence":"0 4 * * *""#).contains("during a run is skipped"));
    assert_eq!(
        tuned(
            r#""cadence":"5m","status":"paused","pause_reason":"Replaced","pause_until":"permanent""#
        ),
        "null"
    );
    // With this one too, the cadence isn't the soonest it runs.
    assert_eq!(
        tuned(r#""cadence":"6h","status":"active","after_activity":"10m""#),
        "null"
    );
}

mod finished_cards_nobody_was_told_about {
    use super::*;

    const MINUTE: u64 = 60 * 1000;
    const DAY: u64 = 24 * 60 * MINUTE;

    struct Desk {
        _dir: tempfile::TempDir,
        root: PathBuf,
        clock: Arc<ManualClock>,
        model: Arc<RecordingModel>,
        scheduler: BackgroundScheduler,
    }

    impl Desk {
        /// At noon, with a card last changed at 11:58.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = make_bundle(dir.path(), "untold", json!({}));
            let noon = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
            let clock = Arc::new(ManualClock::new(noon));
            let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
            let model = Arc::new(RecordingModel::new());
            let scheduler =
                BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
            Self {
                _dir: dir,
                root,
                clock,
                model,
                scheduler,
            }
        }

        fn card(&self, work: &str, tell: &str, note: &str) {
            let card = format!(
                "---\nstatus: processing\nupdated: '2026-12-10T11:58:00Z'\n---\n## Steps\n\n\
                 | Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n\
                 | book | — | — | {work} | |\n| tell-the-person | — | — | {tell} | {note} |\n\n\
                 ## Next step\n"
            );
            write_file(&self.root, "desk/trips/boat/task.md", &card);
        }

        /// How many turns start in `ms` from now.
        fn turns_in(&self, ms: u64) -> usize {
            let told = || {
                let prompts = self.model.prompts();
                // The open step gets its own (`steps_nobody_is_on`).
                let tells = |p: &&String| !p.contains("A step on a desk card");
                let told = prompts.iter().filter(|p| p.contains("trips/boat"));
                told.filter(tells).count()
            };
            let before = told();
            for _ in 0..ms / (5 * MINUTE) {
                self.clock.advance(5 * MINUTE);
                let report = self.scheduler.tick();
                assert!(report.errors.is_empty(), "{:?}", report.errors);
            }
            told() - before
        }
    }

    #[test]
    fn get_a_turn_once_the_work_is_done_and_no_other_for_a_new_note() {
        let desk = Desk::new();
        desk.card("in progress", "pending", "");
        assert_eq!(desk.turns_in(DAY), 0);
        desk.card("delivered", "pending", "");
        assert_eq!(desk.turns_in(10 * MINUTE), 1);
        let prompt = desk.model.prompts().pop().unwrap();
        assert!(prompt.contains("trips/boat"), "{prompt}");
        desk.card("delivered", "pending", "Looked for her chat");
        assert_eq!(desk.turns_in(DAY / 2), 0);
        desk.card("delivered", "delivered", "Told her");
        assert_eq!(desk.turns_in(3 * DAY), 0);
    }

    #[test]
    fn leave_the_turn_that_finished_the_work_time_to_tell_them() {
        let desk = Desk::new();
        desk.card("delivered", "pending", "");
        desk.scheduler.tick();
        assert_eq!(desk.turns_in(5 * MINUTE), 0);
        assert_eq!(desk.turns_in(5 * MINUTE), 1);
    }

    #[test]
    fn stop_after_three_turns_until_the_step_names_a_time() {
        let desk = Desk::new();
        desk.card("delivered", "pending", "");
        assert_eq!(desk.turns_in(10 * DAY), 3);
        desk.card("delivered", "pending", "Look again by: 2026-12-22T09:00Z");
        assert_eq!(desk.turns_in(DAY), 0);
        assert_eq!(desk.turns_in(DAY), 1);
        assert_eq!(desk.turns_in(5 * DAY), 0);
    }

    /// A chat that was handed the news may say it later or not at all, so somebody has to look,
    /// and soon, however many turns the step has had.
    #[test]
    fn get_another_look_an_hour_after_the_news_was_handed_to_a_chat() {
        let desk = Desk::new();
        desk.card("delivered", "pending", "");
        assert_eq!(desk.turns_in(10 * MINUTE), 1);
        let prompt = desk.model.prompts().pop().unwrap();
        let handed = prompt.split("\n\n").find(|p| p.contains("says `handed`"));
        let handed = handed.unwrap();
        assert!(handed.contains("Leave the step `pending`"), "{handed}");
        assert!(handed.contains("`Look again by:`"), "{handed}");
        for at in ["13:10", "14:10", "15:10", "16:10"] {
            let note = format!("Handed to her chat. Look again by: 2026-12-10T{at}Z");
            desk.card("delivered", "pending", &note);
            assert_eq!(desk.turns_in(55 * MINUTE), 0, "{at}");
            assert_eq!(desk.turns_in(5 * MINUTE), 1, "{at}");
        }
        // Without a new time the looks end.
        assert_eq!(desk.turns_in(3 * DAY), 0);
    }

    #[test]
    fn get_a_turn_when_the_time_a_blocked_step_names_has_come() {
        let desk = Desk::new();
        desk.card("delivered", "blocked", "Which chat is hers?");
        assert_eq!(desk.turns_in(DAY), 0);
        desk.card("delivered", "blocked", "Look again by: 2026-12-12T09:00Z");
        assert_eq!(desk.turns_in(DAY / 2), 0);
        assert_eq!(desk.turns_in(DAY / 2), 1);
    }

    #[test]
    fn get_their_turns_again_when_the_step_is_opened_again() {
        let desk = Desk::new();
        desk.card("delivered", "pending", "");
        assert_eq!(desk.turns_in(10 * DAY), 3);
        desk.card("delivered", "delivered", "Told her");
        assert_eq!(desk.turns_in(10 * MINUTE), 0);
        desk.card("delivered", "pending", "She asked again");
        assert_eq!(desk.turns_in(10 * DAY), 3);
    }
}

/// A step that lost whoever had it, or never had anybody, gets a turn (#6389, #4777).
mod steps_nobody_is_on {
    use super::*;
    use ouro_arc::ArcStore;
    use ouro_core::Clock;

    const MINUTE: u64 = 60 * 1000;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;

    struct Desk {
        dir: tempfile::TempDir,
        root: PathBuf,
        clock: Arc<ManualClock>,
        model: Arc<RecordingModel>,
        store: ArcStore,
        scheduler: BackgroundScheduler,
    }

    impl Desk {
        /// At noon, on a machine without a work starter.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = make_bundle(dir.path(), "left", json!({}));
            let noon = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
            let clock = Arc::new(ManualClock::new(noon));
            let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
            let daemon = Arc::new(daemon.with_work_home(&dir.path().join("work")));
            let store = daemon.arc_store().unwrap();
            let model = Arc::new(RecordingModel::new());
            let scheduler =
                BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
            Self {
                dir,
                root,
                clock,
                model,
                store,
                scheduler,
            }
        }

        /// A task about the card, due in a day.
        fn schedule(&self, id: &str) {
            self.schedule_as(id, "Go on with trips/boat");
        }

        fn schedule_as(&self, id: &str, prompt: &str) {
            let prompt = prompt.into();
            let due = self.clock.now_ms() + DAY;
            let mut task = (self.store).wake_task(id.into(), id.into(), prompt, "family", due);
            task.next_run_ms = Some(due);
            self.store.create_local_task(&task, None).unwrap();
        }

        fn end(&self, id: &str, how: &str) {
            let task = self.store.get_scheduled_task(id).unwrap().unwrap();
            if how == "missing" {
                let tasks = "scheduled_tasks";
                self.store
                    .delete_record(tasks, id, task.generation)
                    .unwrap();
                return;
            }
            let mut ended = task.body;
            match how {
                "completed" => ended.status = how.into(),
                _ => ended.enabled = false,
            }
            let tasks = self.store.scheduled_tasks();
            tasks.update(id, task.generation, &ended).unwrap();
        }

        /// A card last changed at 11:58.
        fn card_as(&self, slug: &str, status: &str, rows: &str) {
            self.card_at("2026-12-10T11:58:00Z", slug, status, rows);
        }

        fn card_at(&self, updated: &str, slug: &str, status: &str, rows: &str) {
            let card = format!(
                "---\nstatus: {status}\nupdated: '{updated}'\n---\n\
                 ## Asked for\n\n- [ ] Nora: \"Get us a boat.\"\n\n## Steps\n\n\
                 | Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n{rows}\n"
            );
            write_file(&self.root, &format!("desk/trips/{slug}/task.md"), &card);
        }

        fn card(&self, state: &str, note: &str) {
            let row = format!("| book | — | — | {state} | {note} |");
            self.card_as("boat", "processing", &row);
        }

        fn starter(&self, desk_url: &str) {
            let work = self.dir.path().join("work");
            for (dir, url) in [
                (work.join("desk-0a1b"), "https://github.com/nora/desk.git"),
                (self.root.join("desk"), desk_url),
            ] {
                std::fs::create_dir_all(&dir).unwrap();
                for args in [&["init", "-q"][..], &["config", "remote.origin.url", url]] {
                    let mut git = std::process::Command::new("git");
                    let git = git.arg("-C").arg(&dir).args(args);
                    assert!(git.status().unwrap().success());
                }
            }
            std::fs::write(work.join("serve.json"), "{}").unwrap();
        }

        /// How many turns start in `ms` from now.
        fn turns_in(&self, ms: u64) -> usize {
            let before = self.model.prompts().len();
            for _ in 0..ms / (5 * MINUTE) {
                self.clock.advance(5 * MINUTE);
                let report = self.scheduler.tick();
                assert!(report.errors.is_empty(), "{:?}", report.errors);
            }
            self.model.prompts().len() - before
        }
    }

    #[test]
    fn a_part_whose_helper_stopped_gets_a_turn_once_it_is_quiet() {
        let desk = Desk::new();
        desk.card("in progress", "");
        assert_eq!(desk.turns_in(55 * MINUTE), 0);
        assert_eq!(desk.turns_in(10 * MINUTE), 1);
        let prompt = desk.model.prompts().pop().unwrap();
        assert!(prompt.contains("trips/boat"), "{prompt}");
        desk.card("delivered", "Booked");
        assert_eq!(desk.turns_in(3 * DAY), 0);
    }

    #[test]
    fn a_part_with_a_go_and_nobody_ever_on_it_is_started() {
        let desk = Desk::new();
        desk.card("pending", "");
        assert_eq!(desk.turns_in(65 * MINUTE), 1);
        let prompt = desk.model.prompts().pop().unwrap();
        assert!(prompt.contains("Get us a boat."), "{prompt}");
    }

    #[test]
    fn a_part_still_being_talked_through_starts_nothing() {
        let desk = Desk::new();
        for note in ["", "Look again by: 2026-12-09"] {
            let row = format!("| book | — | — | pending | {note} |");
            desk.card_as("boat", "drafting", &row);
            assert_eq!(desk.turns_in(DAY), 0, "{note}");
        }
    }

    /// What tells a go from thinking aloud is in the person's words, so the turn has to read them.
    #[test]
    fn an_old_ask_with_no_go_recorded_is_judged_from_its_words() {
        let desk = Desk::new();
        let card = "---\nstatus: processing\nupdated: '2026-12-10T11:58:00Z'\n---\n## Steps\n\n\
                    | Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n\
                    | book | — | — | pending | |\n\n\
                    ## Asked earlier: Boat\n\nNora: \"One day I'd like a boat.\"\n\n\
                    ## Progress log\n\nLooked at prices.\n";
        write_file(&desk.root, "desk/trips/boat/task.md", card);
        assert_eq!(desk.turns_in(65 * MINUTE), 1);
        let prompt = desk.model.prompts().pop().unwrap();
        assert!(prompt.contains("One day I'd like a boat."), "{prompt}");
        assert!(!prompt.contains("Looked at prices."), "{prompt}");
        assert!(prompt.contains("only thinking aloud"), "{prompt}");
    }

    #[test]
    fn the_agents_own_notes_do_not_keep_the_turns_coming() {
        let desk = Desk::new();
        desk.card("in progress", "");
        assert_eq!(desk.turns_in(65 * MINUTE), 1);
        for (state, note) in [
            ("pending", "Tried the first harbour"),
            ("in progress", "Look again by: 2026-12-10T14:00Z"),
            ("pending", "Look again by: 2026-12-11T14:00Z"),
            ("pending", "Look again by: 2026-12-12T14:00Z"),
        ] {
            desk.card(state, note);
            desk.turns_in(DAY);
        }
        assert_eq!(desk.model.prompts().len(), 3);
        let last = desk.model.prompts().pop().unwrap();
        assert!(last.contains("last one that starts by itself"), "{last}");
        // Another step got done, so this one may go now.
        let rows = "| pay | — | — | delivered | |\n| book | — | — | pending | |";
        desk.card_as("boat", "processing", rows);
        assert_eq!(desk.turns_in(DAY), 3);
    }

    #[test]
    fn a_question_nobody_was_asked_gets_one_turn() {
        let desk = Desk::new();
        desk.card("blocked", "Which harbour?");
        assert_eq!(desk.turns_in(DAY), 1);
        desk.card("blocked", "Which harbour? Asked Nora at 13:05");
        assert_eq!(desk.turns_in(3 * DAY), 0);
        // Another step of the card moves, which is no new question. The next note is one.
        let book = "| pay | — | — | delivered | |\n| book | — | — | blocked | Which";
        let row = format!("{book} harbour? Asked Nora at 13:05 |");
        desk.card_at("2026-12-14T11:00:00Z", "boat", "processing", &row);
        assert_eq!(desk.turns_in(DAY), 0);
        let row = format!("{book} harbour? Asked Nora at 13:05: north. Which date? |");
        desk.card_at("2026-12-15T11:00:00Z", "boat", "processing", &row);
        assert_eq!(desk.turns_in(DAY), 1);
    }

    /// A chat that was handed the question may not ask it, so somebody has to look, and once.
    #[test]
    fn a_question_only_handed_to_a_chat_gets_one_look_an_hour_later() {
        let desk = Desk::new();
        desk.card("blocked", "Which harbour?");
        assert_eq!(desk.turns_in(65 * MINUTE), 1);
        let prompt = desk.model.prompts().pop().unwrap();
        let handed = prompt.split("\n- ").find(|p| p.contains("says `handed`"));
        assert!(handed.unwrap().contains("`Look again by:`"), "{prompt}");
        let handed = "Which harbour? Handed to Nora's chat at 13:05.";
        desk.card(
            "blocked",
            &format!("{handed} Look again by: 2026-12-10T14:05Z"),
        );
        assert_eq!(desk.turns_in(55 * MINUTE), 0);
        assert_eq!(desk.turns_in(10 * MINUTE), 1);
        let look = desk.model.prompts().pop().unwrap();
        assert!(look.contains("don't send it there again"), "{look}");
        desk.card(
            "blocked",
            &format!("{handed} She was asked there at 13:06."),
        );
        assert_eq!(desk.turns_in(3 * DAY), 0);
    }

    #[test]
    fn a_question_the_last_turn_handed_to_a_chat_gets_its_look_too() {
        let desk = Desk::new();
        desk.card("in progress", "");
        assert_eq!(desk.turns_in(DAY), 3);
        let last = desk.model.prompts().pop().unwrap();
        assert!(last.contains("leave `Look again by:` out"), "{last}");
        desk.card("blocked", "Which harbour? Handed to Nora's chat at 15:05.");
        assert_eq!(desk.turns_in(DAY), 1);
        let look = desk.model.prompts().pop().unwrap();
        assert!(look.contains("don't send it there again"), "{look}");
    }

    #[test]
    fn a_need_written_without_a_question_mark_is_asked_once_too() {
        let desk = Desk::new();
        desk.card("blocked", "Needs the booking code");
        assert_eq!(desk.turns_in(DAY), 1);
        desk.card("blocked", "Needs the booking code. Asked Nora: what is it?");
        assert_eq!(desk.turns_in(DAY), 0);
        desk.card("blocked", "Needs the harbour's number");
        assert_eq!(desk.turns_in(DAY), 1);
    }

    /// What tells of a lost task would be one more turn that nobody counts.
    #[test]
    fn turns_that_fail_are_told_of_nowhere_else() {
        let desk = Desk::new();
        desk.card("in progress", "");
        desk.model.fails.store(true, Ordering::SeqCst);
        for _ in 0..2 * DAY / (5 * MINUTE) {
            desk.clock.advance(5 * MINUTE);
            desk.scheduler.tick();
        }
        let tasks = desk.store.list_scheduled_tasks().unwrap();
        let left = tasks.iter().filter(|t| t.id.starts_with("left-"));
        assert_eq!((left.count(), tasks.len()), (3, 3), "{tasks:?}");
        // Nor is any of them tried again by itself.
        assert_eq!(desk.model.prompts().len(), 3);
    }

    #[test]
    fn a_part_whose_turn_waits_for_a_yes_starts_no_other() {
        let desk = Desk::new();
        desk.card("in progress", "");
        let session = "scheduled:left-0a1b-0";
        let said = vec![ouro_core::Message::user_text("Go on with trips/boat")];
        let said = serde_json::to_string(&said).unwrap();
        desk.store
            .put_session_history_blob_cas(session, &said, 0)
            .unwrap();
        let call = ouro_core::ToolCall {
            id: "call".into(),
            name: "shell".into(),
            input: json!({"command": "book"}),
        };
        let (rng, now) = (ouro_core::OsRng, desk.clock.now_ms());
        let asked = ouro_core::policy::ApprovalCheckpoint::new(
            &rng,
            "left",
            session,
            &call,
            now,
            5 * HOUR,
            0,
            vec![],
        );
        ouro_core::policy::ApprovalStore::put(&desk.store, &asked).unwrap();
        assert_eq!(desk.turns_in(4 * HOUR), 0);
        assert_eq!(desk.turns_in(90 * MINUTE), 1);
    }

    /// A copy that was away long may have heard only of the later ones.
    #[test]
    fn a_missing_earlier_turn_stops_nothing() {
        let desk = Desk::new();
        desk.card("in progress", "");
        assert_eq!(desk.turns_in(2 * HOUR + 30 * MINUTE), 2);
        let tasks = desk.store.list("scheduled_tasks").unwrap();
        let first = tasks.iter().find(|t| t.id.ends_with("-0")).unwrap();
        desk.store
            .delete_record("scheduled_tasks", &first.id, first.generation)
            .unwrap();
        assert_eq!(desk.turns_in(DAY), 1);
    }

    /// The check is always scheduled, and says it adds a step "so the work starts".
    #[test]
    fn a_card_that_is_checked_regularly_gets_its_turns() {
        let desk = Desk::new();
        desk.card("pending", "");
        desk.schedule("check-0a1b");
        assert_eq!(desk.turns_in(65 * MINUTE), 1);
    }

    #[test]
    fn a_part_somebody_has_starts_nothing() {
        let desk = Desk::new();
        desk.card("in progress", "");
        desk.schedule("remind-1");
        assert_eq!(desk.turns_in(DAY - HOUR), 0);
        // That turn, and once it's over nobody has the step.
        assert_eq!(desk.turns_in(2 * HOUR), 2);
    }

    /// What a card for an ask of its own says below its steps.
    fn ask(kept_by: &str, also: &str, next: &str) -> String {
        format!(
            "\n## The ask\n\n> Get us a boat.\n\n- Who: Nora\n- Kept by: {kept_by}\n\n\
             The parts, in the words they were written down in:\n\n\
             - `book-it`: Book it{also}. Tried by task-old-1\n\n\
             **Next step:** {next}\n- 2026-12-09: task-old-5 looked\n\nEarlier, task-old-2 looked.\n\n\
             ## Log\n\ntask-old-3 has it. Next step: task-old-4\n"
        )
    }

    /// The task's own words name another card, or none (#6793).
    #[test]
    fn a_part_whose_card_names_the_task_that_has_it_starts_nothing_until_that_ends() {
        let row = |evidence: &str| format!("| book-it | — | — | in progress | {evidence} |\n");
        let table = "## Steps\n\n| Step | Depends on | Repo | State | Evidence |\n\
                     |---|---|---|---|---|\n";
        let cards = [
            format!("{table}{}", row("task-9-a looks tomorrow")),
            format!("{table}{}{}", row(""), ask("task-9-a", "", "Wait.")),
            format!("{table}{}{}", row(""), ask("me", "", "task-9-a looks.")),
            ask("me", "", "Waits: task-9-a looks."),
            ask("task-9-a", "", "Wait."),
            "## Next step\n\nWaits: task-9-a looks.\n".into(),
            "## Progress log\n\n- Looked.\n\n**Next step:**\n- task-9-a looks.\n".into(),
        ];
        let ends = ["completed", "disabled", "missing"].into_iter().cycle();
        for (card, end) in cards.iter().zip(ends) {
            let desk = Desk::new();
            let head = "---\nstatus: processing\nupdated: '2026-12-10T11:58:00Z'\n---\n";
            let file = "desk/trips/boat/task.md";
            write_file(&desk.root, file, &format!("{head}{card}"));
            desk.schedule_as("task-9-a", "Look at the harbour's page");
            assert_eq!(desk.turns_in(80 * MINUTE), 0, "{card}");
            desk.end("task-9-a", end);
            assert_eq!(desk.turns_in(10 * MINUTE), 1, "{end}: {card}");
        }
    }

    #[test]
    fn a_task_the_card_names_anywhere_else_does_not_have_the_part() {
        let log = "## Log\n\n- 2026-12-09: **Next step:** task-9-a looks.\n";
        for below in [
            "## Next step\n\n## Log\ntask-9-a looked".to_string(),
            format!("## Next step\n\nBook it.\n\n{log}"),
            log.to_string(),
            format!("{log}\n**Next step:** Book it.\n"),
        ] {
            let desk = Desk::new();
            let rows = format!("| book-it | — | — | in progress | |\n\n{below}");
            desk.card_as("boat", "processing", &rows);
            desk.schedule_as("task-9-a", "Look at the page");
            assert_eq!(desk.turns_in(65 * MINUTE), 1, "{below}");
        }
        let pay = "| pay-it | — | — | in progress | |\n";
        for (id, kept_by, rows) in [
            ("task-old-1", "me", ""),
            ("task-old-2", "me", ""),
            ("task-old-3", "me", ""),
            ("task-old-4", "me", ""),
            ("task-old-5", "me", ""),
            // A longer id, and a word that is no name of a task.
            ("task-old", "me", ""),
            ("harbour", "me", ""),
            // With two parts open, it isn't clear which one these are about.
            ("task-next-5", "me", pay),
            ("task-9-a", "task-9-a", pay),
        ] {
            let desk = Desk::new();
            let card = ask(kept_by, "", "task-next-5 asks the harbour.");
            let row = "| book-it | — | — | in progress | (was: task-old-1 has it) |\n";
            desk.card_as("boat", "processing", &format!("{row}{rows}{card}"));
            desk.schedule_as(id, "Look at the page");
            assert!(desk.turns_in(65 * MINUTE) > 0, "{id}");
        }
    }

    #[test]
    fn a_part_followed_on_another_card_starts_nothing_while_something_has_it_there() {
        const LINK: &str = "trips/ferry#get-a-boat";
        let row = |evidence: &str, below: &str| {
            format!("| book-it | — | — | in progress | {evidence} |\n{below}")
        };
        let rows = [
            row("", &ask("me", &format!(" (also `{LINK}`)"), "Wait.")),
            row(&format!("Same as `{LINK}`."), ""),
            row("", &ask("me", "", &format!("It is done as {LINK}."))),
        ];
        let there = "| get-a-boat | — | — | in progress | Look again by: 2026-12-20 |\n\
                     | get-a-boat-house | — | — | in progress | Look again by: 2026-12-20 |\n\
                     | paint-it | — | — | in progress | Look again by: 2026-12-20 |";
        let has = "Part of trips/ferry, step get-a-boat";
        for (words, turns) in [
            ("Go on with trips/ferry#get-a-boat.", 0),
            ("It is `trips/ferry` (row `get-a-boat`).", 0),
            (r#"{"card":"trips/ferry","step":"get-a-boat"}"#, 0),
            ("For a/b#12. Card: trips/ferry. Step: get-a-boat.", 0),
            (
                "See src/main.rs#L10. Step `get-a-boat` on `trips/ferry`.",
                0,
            ),
            ("Part of trips/ferry, step get-a-boat-house", 1),
            ("Part of trips/ferry", 1),
            ("Part of trips/canoe, step get-a-boat", 1),
            // At another step of that card, whose words mention this one.
            (
                "Do trips/ferry, step paint-it. Somebody else has get-a-boat.",
                1,
            ),
            (
                r#"{"card":"trips/ferry","step":"paint-it","asked":"- `get-a-boat`: Get one."}"#,
                1,
            ),
            (
                "Paint the hull. Somebody else has trips/ferry#get-a-boat.\nPart of: paint-it",
                1,
            ),
            (
                "Do trips/ferry#get-a-boat… [cut]\nDo trips/ferry#get-a-boat-house.",
                1,
            ),
            // Another card, whose ask links this step.
            ("Go on with trips/boat (also trips/ferry#get-a-boat)", 0),
            ("Go on with trips/dock (also trips/ferry#get-a-boat)", 1),
        ] {
            let desk = Desk::new();
            desk.card_as("boat", "processing", &rows[1]);
            desk.card_as("ferry", "processing", there);
            desk.card_as("dock", "drafting", "");
            desk.schedule_as("task-9-a", words);
            assert_eq!(desk.turns_in(65 * MINUTE), turns, "{words}");
        }
        for (row, end) in rows.iter().zip(["completed", "disabled", "missing"]) {
            let desk = Desk::new();
            desk.card_as("boat", "processing", row);
            desk.card_as("ferry", "processing", there);
            desk.schedule_as("task-9-a", has);
            assert_eq!(desk.turns_in(80 * MINUTE), 0, "{row}");
            desk.end("task-9-a", end);
            assert_eq!(desk.turns_in(10 * MINUTE), 1, "{end}: {row}");
        }
        // The turn for a step that is left says which, after the ask with its links.
        for (step, turns) in [("get-a-boat", 0), ("paint-it", 1)] {
            let desk = Desk::new();
            desk.card_as("boat", "processing", &rows[1]);
            desk.card_as("ferry", "processing", there);
            let about = json!({"asked": format!("(also `{LINK}`)"), "card": "trips/ferry",
                "question": "Which?", "step": step});
            desk.schedule_as("left-0a1b-0", &format!("Go on: {about}\n\nRead it."));
            assert_eq!(desk.turns_in(65 * MINUTE), turns, "{step}");
        }
        // It is over there, so what still names it does something else.
        for (status, state) in [("processing", "delivered"), ("cancelled", "in progress")] {
            let desk = Desk::new();
            desk.card_as("boat", "processing", &rows[1]);
            let there = format!("| get-a-boat | — | — | {state} | |");
            desk.card_as("ferry", status, &there);
            desk.schedule_as("task-9-a", has);
            assert_eq!(desk.turns_in(65 * MINUTE), 1, "{status}");
        }
    }

    #[test]
    fn a_part_that_a_watch_has_starts_nothing_until_it_runs_out() {
        let desk = Desk::new();
        desk.card("in progress", "watch-9-a waits for the harbour");
        let (id, now) = ("watch-9-a", desk.clock.now_ms());
        let words = "Look at the harbour's page".to_string();
        let mut task = (desk.store).wake_task(id.into(), id.into(), words, "family", now);
        task.status = ouro_arc::TASK_WATCHING.into();
        task.next_run_ms = None;
        desk.store.create_scheduled_task(&task).unwrap();
        let watch = json!({"job_id": "", "command": "", "cwd": "", "wake_on": "event",
            "pattern": "harbour", "expires_at_ms": now + 90 * MINUTE, "max_wakes": 1,
            "debounce_ms": 0, "wakes": 0, "offset": 0, "matched": []});
        serde_json::from_value::<ouro_arc::JobMonitor>(watch.clone()).unwrap();
        let kind = ouro_arc::KIND_JOB_MONITORS;
        desk.store.put_record(kind, id, &watch).unwrap();
        assert_eq!(desk.turns_in(85 * MINUTE), 0);
        desk.turns_in(15 * MINUTE);
        // The watch has a turn of its own to say that it ran out.
        let prompts = desk.model.prompts();
        let left = prompts
            .iter()
            .filter(|p| p.contains("A step on a desk card"));
        assert_eq!(left.count(), 1, "{prompts:?}");
    }

    /// It ended there, or that machine is gone, and nothing ends it here.
    #[test]
    fn what_only_another_machine_can_end_has_no_part_here() {
        let job = "handoff-9-a";
        for (id, here_after) in [
            (job, false),
            ("first-look-handoff-9-a-1", false),
            ("task-9-b", false),
            // Any machine can run this one.
            ("task-9-c", true),
        ] {
            let desk = Desk::new();
            desk.card("in progress", &format!("{id} has it"));
            desk.store.set_machine("mini").unwrap();
            let hand_off = json!({"asker": "local:x", "own": ["task-9-b"]});
            let kind = ouro_arc::KIND_HAND_OFFS;
            desk.store.put_record(kind, job, &hand_off).unwrap();
            desk.schedule_as(id, "Look at the harbour's page");
            assert_eq!(desk.turns_in(65 * MINUTE), 0, "{id}");
            let tasks = desk.store.scheduled_tasks();
            let mut task = tasks.get::<ScheduledTask>(id).unwrap().unwrap();
            task.body.machine_id = Some("studio".into());
            tasks.update(id, task.generation, &task.body).unwrap();
            let turns = usize::from(!here_after);
            assert_eq!(desk.turns_in(10 * MINUTE), turns, "{id}");
        }
    }

    #[test]
    fn a_desk_that_a_work_starter_serves_starts_nothing() {
        let desk = Desk::new();
        desk.starter("git@github.com:Nora/desk.git");
        desk.card("in progress", "");
        desk.card_as("lunch", "processing", "| ask | — | — | blocked | Where? |");
        assert_eq!(desk.turns_in(DAY), 0);
        // It stopped looking.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let state = desk.dir.path().join("work/serve.json");
        let state = std::fs::File::options().write(true).open(state);
        state.unwrap().set_modified(old).unwrap();
        // It may have been asleep with the machine, and look again soon.
        assert_eq!(desk.turns_in(25 * MINUTE), 0);
        assert!(desk.turns_in(DAY) > 0);
    }

    #[test]
    fn a_starter_for_another_desk_leaves_this_one_its_turns() {
        let desk = Desk::new();
        desk.starter("https://github.com/nora/garden");
        desk.card("in progress", "");
        assert_eq!(desk.turns_in(65 * MINUTE), 1);
    }

    /// The issue's own check, with turns that get nowhere: nothing but the limit ends these.
    #[test]
    fn twenty_parts_each_get_a_turn_in_eight_hours_and_none_more_than_five() {
        let desk = Desk::new();
        for n in 0..20 {
            let (state, note) = match n % 4 {
                0 => ("in progress", ""),
                1 => ("pending", "Look again by: 2026-12-10T12:30Z"),
                2 => ("blocked", "Which one?"),
                _ => ("pending", ""),
            };
            let row = format!("| part | — | — | {state} | {note} |");
            desk.card_as(&format!("ask-{n}-end"), "processing", &row);
        }
        desk.turns_in(8 * HOUR);
        let prompts = desk.model.prompts();
        for n in 0..20 {
            let named = format!("trips/ask-{n}-end\"");
            let had = prompts.iter().filter(|p| p.contains(&named)).count();
            assert!((1..=5).contains(&had), "ask-{n}-end had {had}");
        }
    }
}

/// A wish somebody said yes to goes on being checked after it's made (#4137).
mod things_somebody_goes_on_using {
    use super::*;

    const MINUTE: u64 = 60 * 1000;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    const LIVE: &str = "desk/island/ferry-page/task.md";
    const ARCHIVED: &str = "desk/island/_archive/ferry-page/task.md";
    const DAILY: &str = "## Keep checking\n\nEvery: 1d\n\
         Look at: https://ferry.example\nCompare with: https://timetable.example\n\n";

    struct Desk {
        _dir: tempfile::TempDir,
        root: PathBuf,
        clock: Arc<ManualClock>,
        daemon: Arc<Daemon>,
        model: Arc<RecordingModel>,
        scheduler: BackgroundScheduler,
    }

    impl Desk {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = make_bundle(dir.path(), "checks", json!({}));
            let noon = parse_iso8601_utc_ms("2026-12-10T12:00:00Z").unwrap();
            let clock = Arc::new(ManualClock::new(noon));
            let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
            let model = Arc::new(RecordingModel::new());
            let config = SchedulerConfig::default();
            let scheduler = BackgroundScheduler::new(daemon.clone(), model.clone(), config);
            Self {
                _dir: dir,
                root,
                clock,
                daemon,
                model,
                scheduler,
            }
        }

        fn card(&self, file: &str, status: &str, build: &str, section: &str) {
            let now = ouro_arc::format_iso8601_utc(ouro_core::Clock::now_ms(&*self.clock));
            let card = format!(
                "---\nstatus: {status}\ncreated: '2026-12-10T11:58:00Z'\nupdated: '{now}'\n---\n## Steps\n\n\
                 | Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n\
                 | build | — | — | {build} | |\n\n{section}## Next step\n"
            );
            write_file(&self.root, file, &card);
        }

        fn prompts(&self) -> Vec<String> {
            let mut prompts = self.model.prompts();
            prompts.retain(|p| p.contains("one such check"));
            prompts
        }

        /// How many checks start in `ms` from now.
        fn checks_in(&self, ms: u64) -> usize {
            let before = self.prompts().len();
            for _ in 0..ms / (5 * MINUTE) {
                self.clock.advance(5 * MINUTE);
                let report = self.scheduler.tick();
                assert!(report.errors.is_empty(), "{:?}", report.errors);
            }
            self.prompts().len() - before
        }

        fn running(&self) -> Vec<String> {
            let tasks = self.daemon.arc_store().unwrap().list_scheduled_tasks();
            let tasks = tasks.unwrap().into_iter();
            let on = tasks.filter(|t| t.enabled && t.id.starts_with("check-"));
            on.map(|t| t.id).collect()
        }
    }

    #[test]
    fn a_go_on_a_wish_starts_one_check_that_outlives_its_card() {
        let desk = Desk::new();
        desk.card(LIVE, "processing", "in progress", DAILY);
        assert_eq!(desk.checks_in(2 * DAY), 0);
        desk.card(LIVE, "done", "delivered", DAILY);
        desk.checks_in(HOUR);
        assert_eq!(desk.running().len(), 1);
        assert_eq!(desk.checks_in(3 * DAY), 3);
        std::fs::remove_file(desk.root.join(LIVE)).unwrap();
        desk.card(ARCHIVED, "done", "delivered", DAILY);
        assert_eq!(desk.checks_in(3 * DAY), 3);
        assert_eq!(desk.running().len(), 1);
    }

    #[test]
    fn a_wish_still_being_talked_about_starts_none() {
        let desk = Desk::new();
        desk.card(LIVE, "drafting", "delivered", DAILY);
        assert_eq!(desk.checks_in(3 * DAY), 0);
        assert!(desk.running().is_empty());
    }

    #[test]
    fn the_check_compares_with_the_real_world() {
        let desk = Desk::new();
        desk.card(LIVE, "done", "delivered", DAILY);
        assert_eq!(desk.checks_in(DAY + HOUR), 1);
        let prompt = desk.prompts().pop().unwrap();
        for said in [
            "island/ferry-page",
            "look up the same facts at the source",
            "hasn't passed",
            "set the card to `processing`",
        ] {
            assert!(prompt.contains(said), "{said}: {prompt}");
        }
        assert!(!prompt.contains("once a day"), "{prompt}");
    }

    #[test]
    fn a_plan_on_paper_starts_none() {
        let desk = Desk::new();
        desk.card(LIVE, "done", "delivered", "");
        assert_eq!(desk.checks_in(3 * DAY), 0);
    }

    #[test]
    fn a_check_goes_on_while_what_it_found_is_put_right() {
        let desk = Desk::new();
        desk.card(LIVE, "done", "delivered", DAILY);
        assert_eq!(desk.checks_in(DAY + HOUR), 1);
        desk.card(LIVE, "processing", "pending", DAILY);
        assert_eq!(desk.checks_in(DAY), 1);
    }

    #[test]
    fn a_new_next_step_on_the_card_leaves_its_check_as_it_was() {
        let desk = Desk::new();
        // Desk puts the line at the end of a card, here inside the section.
        let card = |next: &str| {
            let section = format!("{DAILY}**Next step:** {next}\nand tell Nora.\n\n");
            desk.card(LIVE, "done", "delivered", &section);
        };
        card("None");
        desk.checks_in(HOUR);
        let check = desk.running();
        assert_eq!(check.len(), 1);
        for next in ["Put the times right", "Ask the harbour", "None"] {
            card(next);
            assert_eq!(desk.checks_in(DAY), 1, "{next}");
            assert_eq!(desk.running(), check, "{next}");
        }
        let prompt = desk.prompts().pop().unwrap();
        assert!(!prompt.contains("Next step:"), "{prompt}");
        let arc = desk.daemon.arc_store().unwrap();
        arc.cancel_scheduled_task(&check[0]).unwrap();
        card("Ask the harbour again");
        assert_eq!(desk.checks_in(2 * DAY), 0);
    }

    #[test]
    fn a_check_ends_with_its_section_or_card_and_starts_again_with_it() {
        let desk = Desk::new();
        for (status, section) in [("done", ""), ("cancelled", DAILY)] {
            desk.card(LIVE, "done", "delivered", DAILY);
            desk.checks_in(HOUR);
            assert_eq!(desk.running().len(), 1, "{status}");
            desk.card(LIVE, status, "delivered", section);
            desk.checks_in(HOUR);
            assert!(desk.running().is_empty(), "{status}");
        }
    }

    #[test]
    fn a_check_somebody_cancelled_stays_off_until_the_card_asks_for_another() {
        let desk = Desk::new();
        desk.card(LIVE, "done", "delivered", DAILY);
        desk.checks_in(HOUR);
        let arc = desk.daemon.arc_store().unwrap();
        arc.cancel_scheduled_task(&desk.running()[0]).unwrap();
        assert_eq!(desk.checks_in(2 * DAY), 0);
        desk.card(LIVE, "done", "delivered", "");
        desk.checks_in(HOUR);
        desk.card(LIVE, "done", "delivered", DAILY);
        desk.checks_in(HOUR);
        assert_eq!(desk.running().len(), 1);
        desk.card(LIVE, "done", "delivered", &DAILY.replace("1d", "6h"));
        assert_eq!(desk.checks_in(DAY), 4);
    }

    #[test]
    fn a_renamed_card_keeps_its_one_check() {
        let desk = Desk::new();
        desk.card(LIVE, "done", "delivered", DAILY);
        desk.checks_in(HOUR);
        let check = desk.running();
        std::fs::remove_file(desk.root.join(LIVE)).unwrap();
        desk.card("desk/island/boats/task.md", "done", "delivered", DAILY);
        desk.checks_in(2 * DAY);
        assert_eq!(desk.running(), check);
    }

    #[test]
    fn a_card_gone_for_a_day_ends_its_check_unless_its_whole_desk_is() {
        let desk = Desk::new();
        desk.card(LIVE, "done", "delivered", DAILY);
        desk.checks_in(HOUR);
        let (here, away) = (desk.root.join("desk"), desk.root.join("away"));
        std::fs::rename(&here, &away).unwrap();
        assert_eq!(desk.checks_in(3 * DAY), 3);
        std::fs::create_dir(&here).unwrap();
        assert_eq!(desk.checks_in(3 * DAY), 3);
        std::fs::remove_dir(&here).unwrap();
        std::fs::rename(&away, &here).unwrap();
        std::fs::remove_file(desk.root.join(LIVE)).unwrap();
        desk.checks_in(23 * HOUR);
        assert_eq!(desk.running().len(), 1);
        desk.checks_in(2 * HOUR);
        assert!(desk.running().is_empty());
        desk.card(LIVE, "done", "delivered", DAILY);
        desk.checks_in(HOUR);
        assert_eq!(desk.running().len(), 1);
    }

    #[test]
    fn a_card_without_a_date_ends_its_check_too() {
        let desk = Desk::new();
        for section in [DAILY, "", DAILY, ""] {
            let card = format!("---\nstatus: done\n---\n{section}");
            write_file(&desk.root, LIVE, &card);
            desk.checks_in(HOUR);
            assert_eq!(desk.running().len(), usize::from(!section.is_empty()));
        }
    }

    #[test]
    fn a_check_runs_as_often_as_its_card_says_and_daily_when_that_cannot_be_read() {
        for (every, checks, asks_for_one) in [
            ("- **Every:** `12h`", 4, false),
            ("Every: 0 9 * * *", 2, false),
            ("Every: now and then", 2, true),
            ("Every: 2027-01-05T10:00Z", 2, true),
            ("Every: 0 0 30 2 *", 2, true),
            ("How often: 2h", 2, true),
            ("**Next step:** None\n**Every:** 12h", 4, false),
        ] {
            let desk = Desk::new();
            let section = DAILY.replace("Every: 1d", every);
            desk.card(LIVE, "done", "delivered", &section);
            assert_eq!(desk.checks_in(2 * DAY), checks, "{every}");
            let prompt = desk.prompts().pop().unwrap();
            assert_eq!(prompt.contains("once a day"), asks_for_one, "{every}");
        }
    }
}
