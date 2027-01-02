//! Each lane runs on its own executor; a reminder with a delivery target is done only once a
//! `send_message` receipt shows it arrived; a turn saves each finished step, and saved history
//! keeps images as checked references instead of base64.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ouro_arc::{
    InboundEvent, ScheduledTask, SideEffectAttempt, format_iso8601_utc, parse_iso8601_utc_ms,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, Message, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, Role, StopReason, Trust, Usage,
};
use ouro_daemon::credentials::{CredentialManager, MemoryKeychain};
use ouro_daemon::{
    BackgroundScheduler, ControlConfig, ControlServer, Daemon, LaneExecutorRegistry,
    SchedulerConfig, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_mind::prompt::turn_context_of;
use ouro_providers::{FailoverChain, FailoverEntry};
use ouro_sense_host::host::Host;
use ouro_sense_host::media::StagedMedia;
use ouro_sense_sdk::telemetry::NullSink;
use ouro_sense_sdk::transport::{Connection, Connector, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// The smallest bytes that pass the PNG signature check.
const PNG: [u8; 12] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9, 8, 7, 6];

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

pub(crate) fn make_bundle(dir: &Path, name: &str, extra_agent: Value) -> PathBuf {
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
        "---\ncadence: 30m\nstatus: paused\npause_reason: Testing reminders alone\npause_until: permanent\n---\nBeat.\n",
    );
    root
}

/// A habit last run at 08:00 that is due every 30 minutes.
fn write_pulse_habit(root: &Path) {
    write_file(
        root,
        "habits/pulse.md",
        "---\ntitle: Pulse\ncadence: 30m\nstatus: active\nlastRun: 2026-12-10T08:00:00Z\n---\nCheck pulse.\n",
    );
}

pub(crate) fn ms(iso: &str) -> u64 {
    parse_iso8601_utc_ms(iso).unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) type Reply = Result<Vec<ModelEvent>, ModelError>;
pub(crate) type Script = Box<dyn Fn(usize, &ModelRequest) -> Reply + Send + Sync>;

/// Answers its `n`th request with `script(n, request)` and keeps every request it is sent.
pub(crate) struct ScriptedModel {
    script: Script,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedModel {
    pub(crate) fn new(
        script: impl Fn(usize, &ModelRequest) -> Reply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            script: Box::new(script),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn replying(text: &'static str) -> Arc<Self> {
        Self::new(move |_, _| Ok(say(text)))
    }

    pub(crate) fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn lanes(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.lane).collect()
    }

    /// The newest user message of each request.
    pub(crate) fn prompts(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|r| {
                r.messages
                    .iter()
                    .rev()
                    .find(|m| m.role == Role::User)
                    .map(Message::text)
                    .unwrap_or_default()
            })
            .collect()
    }
}

impl ModelExecutor for ScriptedModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let step = {
            let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
            requests.push(request.clone());
            requests.len() - 1
        };
        let events = (self.script)(step, request)?;
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

fn usage() -> ModelEvent {
    ModelEvent::Usage(Usage {
        input_tokens: 40,
        output_tokens: 8,
        ..Usage::default()
    })
}

pub(crate) fn say(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta(text.into()),
        usage(),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

pub(crate) fn call(id: &str, name: &str, input: Value) -> Vec<ModelEvent> {
    vec![
        ModelEvent::Block(ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
        }),
        usage(),
        ModelEvent::Stop(StopReason::ToolUse),
    ]
}

fn send_reminder(id: &str) -> Vec<ModelEvent> {
    call(
        id,
        "send_message",
        json!({
            "sense": "teams",
            "conversation_id": "conv-owner",
            "text": "Time to stand up and stretch!"
        }),
    )
}

fn events(daemon: &Daemon, component: &str, name: &str) -> Vec<TelemetryEvent> {
    daemon
        .telemetry()
        .into_iter()
        .filter(|e| e.component == component && e.name == name)
        .collect()
}

/// A Family one-shot reminder due at `at_ms` that must reach the owner's `teams` conversation.
pub(super) fn reminder(id: &str, at_ms: u64) -> ScheduledTask {
    ScheduledTask {
        id: id.into(),
        title: "Stretch break".into(),
        prompt: "Remind the owner to stand up and stretch.".into(),
        schedule: format_iso8601_utc(at_ms),
        next_run_ms: Some(at_ms),
        last_run_ms: None,
        enabled: true,
        one_shot: true,
        target_sense: Some("teams".into()),
        target_conversation_id: Some("conv-owner".into()),
        created_by_session: None,
        status: "active".into(),
        claim_token: None,
        claimed_at_ms: None,
        created_at_ms: Some(at_ms),
        trust: Some("family".into()),
        machine_id: None,
        peer_warnings: Default::default(),
        cut_off_sessions: Default::default(),
    }
}

/// A one-lane failover chain over `model`, like the live executor when `providerFallback` is
/// set: it refuses requests for any other lane.
fn lane_bound(
    lane: &str,
    model: &Arc<ScriptedModel>,
    daemon: &Daemon,
    clock: &Arc<ManualClock>,
) -> Arc<dyn ModelExecutor> {
    let entry = FailoverEntry::new(
        lane,
        "synthetic",
        &format!("synthetic-{lane}"),
        Arc::clone(model) as Arc<dyn ModelExecutor>,
    );
    Arc::new(
        FailoverChain::new(
            lane,
            vec![entry],
            daemon.telemetry_sink(),
            Arc::clone(clock) as Arc<dyn Clock>,
        )
        .unwrap(),
    )
}

struct DuplexConnector(Host);

impl Connector for DuplexConnector {
    fn connect(&self) -> std::io::Result<Connection> {
        let (client_end, host_end) = duplex();
        let host = self.0.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(client_end)
    }
}

#[derive(Default)]
struct CaptureHandler(Mutex<Vec<OutboundParams>>);

impl SenseHandler for CaptureHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        sent.push(p);
        Ok(DeliveryReceipt {
            external_message_id: format!("teams-msg-{}", sent.len()),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }
}

/// An in-process `teams` sense attached to a daemon, keeping what it is asked to send.
pub(crate) struct TeamsSense {
    host: Host,
    client: SenseClient,
    handler: Arc<CaptureHandler>,
}

impl TeamsSense {
    pub(crate) fn connect(daemon: &Arc<Daemon>, root: &Path) -> Self {
        Self::connect_with(daemon, root, Arc::new(SyntheticModel))
    }

    /// As [`Self::connect`], with `model` for the chats' own turns.
    pub(crate) fn connect_with(
        daemon: &Arc<Daemon>,
        root: &Path,
        model: Arc<dyn ModelExecutor>,
    ) -> Self {
        Self::with_model(daemon, root, false, model)
    }

    pub(crate) fn with_threading(daemon: &Arc<Daemon>, root: &Path, threading: bool) -> Self {
        Self::with_model(daemon, root, threading, Arc::new(SyntheticModel))
    }

    pub(crate) fn with_model(
        daemon: &Arc<Daemon>,
        root: &Path,
        threading: bool,
        model: Arc<dyn ModelExecutor>,
    ) -> Self {
        let host = build_sense_host(Arc::clone(daemon), model, LaneName::Outward, vec![]).unwrap();
        Self::connect_to_with_threading(daemon, root, host, threading)
    }

    fn connect_to_with_threading(
        daemon: &Arc<Daemon>,
        root: &Path,
        host: Host,
        threading: bool,
    ) -> Self {
        let (_path, token) = ensure_sense_token(root, "teams").unwrap();
        let handler = Arc::new(CaptureHandler::default());
        let client = SenseClient::start(
            ClientConfig::new(
                "teams",
                token.trim(),
                Capabilities {
                    threading,
                    media_upload: true,
                    ..Default::default()
                },
            ),
            Arc::new(DuplexConnector(host.clone())),
            Arc::clone(&handler) as Arc<dyn SenseHandler>,
            Arc::new(NullSink),
        );
        assert!(client.wait_connected(crate::patience::PATIENCE));
        daemon.attach_sense_host(host.clone());
        Self {
            host,
            client,
            handler,
        }
    }

    /// Nora writes message `id` in her chat, which is answered before this returns.
    pub(crate) fn nora_writes(&self, id: &str, text: &str) {
        self.nora_sends(id, text);
        self.idle();
    }

    /// Nora writes message `id` in her chat, which has it before this returns.
    pub(crate) fn nora_sends(&self, id: &str, text: &str) {
        self.nora_sends_with(text, json!({"message_id": id}));
    }

    pub(crate) fn nora_sends_with(&self, text: &str, meta: Value) {
        let id = &meta["message_id"];
        let params = serde_json::from_value(json!({
            "idempotency_key": id, "transport": "teams", "conversation_id": "conv-nora",
            "sender_external_id": "nora-ext", "sent_at": 0,
            "content_blocks": [{"kind": "text", "text": text}],
            "transport_meta": meta,
        }));
        assert!(self.client.send_inbound(&params.unwrap()).unwrap().accepted);
    }

    pub(crate) fn idle(&self) {
        assert!(self.host.wait_idle(Duration::from_secs(30)));
    }

    pub(crate) fn sent(&self) -> Vec<OutboundParams> {
        self.handler.0.lock().unwrap().clone()
    }

    /// `who` writes `text` in `chat`; returns once the host has it.
    pub(crate) fn writes(&self, who: &str, chat: &str, text: &str, meta: Value) {
        static NTH: AtomicUsize = AtomicUsize::new(0);
        let nth = NTH.fetch_add(1, Ordering::SeqCst);
        let ack = self
            .client
            .send_inbound(&ouro_sense_sdk::InboundParams {
                idempotency_key: format!("written-{nth}"),
                transport: "teams".into(),
                conversation_id: chat.into(),
                thread_id: None,
                sender_external_id: who.into(),
                sent_at: 0,
                content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: text.into() }],
                attachments: Vec::new(),
                transport_meta: meta,
            })
            .unwrap();
        assert!(ack.accepted, "{ack:?}");
    }

    pub(crate) fn close(self, daemon: &Daemon) {
        daemon.detach_sense_host();
        self.client.shutdown();
        self.host.shutdown();
    }
}

fn saved_history(root: &Path, session: &str) -> (String, Vec<Message>) {
    let path = root
        .join("state")
        .join("sessions")
        .join(format!("{session}.history.json"));
    let text = std::fs::read_to_string(path).unwrap();
    let history = serde_json::from_str(&text).unwrap();
    (text, history)
}

/// `messages` without the prompt-cache marks a request adds.
fn without_cache_marks(messages: &[Message]) -> Vec<Message> {
    let mut messages = messages.to_vec();
    for block in messages.iter_mut().flat_map(|m| &mut m.content) {
        if let ContentBlock::Text { cache_control, .. }
        | ContentBlock::ToolResult { cache_control, .. } = block
        {
            *cache_control = None;
        }
    }
    messages
}

/// Every image handle in `messages`, tool-result images included.
fn media_handles(messages: &[Message]) -> Vec<String> {
    fn collect(block: &ContentBlock, out: &mut Vec<String>) {
        match block {
            ContentBlock::Media { handle, .. } => out.push(handle.clone()),
            ContentBlock::ToolResult { media, .. } => {
                for m in media {
                    collect(m, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for block in messages.iter().flat_map(|m| &m.content) {
        collect(block, &mut out);
    }
    out
}

#[test]
fn interactive_turns_run_on_the_outward_executor_and_habits_on_the_inner_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "lanes-agent", json!({}));
    write_pulse_habit(&root);
    let clock = Arc::new(ManualClock::new(ms("2026-12-10T08:15:00Z")));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));

    let outward = ScriptedModel::replying("Hello from outward.");
    let inner = ScriptedModel::replying("Pulse checked.");
    let outward_chain = lane_bound("outward", &outward, &daemon, &clock);
    // The outward executor would refuse inner work, so a habit sent there would fail.
    let refused = outward_chain.complete(
        &ModelRequest::new(
            "inner",
            "synthetic-inner",
            vec![Message::user_text("Check pulse.")],
        ),
        &CancelToken::new(),
    );
    let Err(ModelError::Invalid(reason)) = refused else {
        panic!("a lane-bound chain must refuse another lane's request");
    };
    assert!(reason.contains("does not match"), "{reason}");

    let lanes = LaneExecutorRegistry::new(outward_chain)
        .with_inner(Arc::clone(&inner) as Arc<dyn ModelExecutor>);
    let mut server = ControlServer::start_with_lanes(
        Arc::clone(&daemon),
        lanes.clone(),
        None,
        ControlConfig {
            write_descriptor: false,
            ..ControlConfig::default()
        },
    )
    .unwrap();
    let reply = server
        .client()
        .post_message("cli", &json!({"message": "Hello?"}))
        .unwrap();
    server.shutdown();
    assert_eq!(reply["status"], "completed", "{reply}");
    assert_eq!(reply["text"], "Hello from outward.");
    assert_eq!(outward.lanes(), ["outward"]);
    assert!(inner.lanes().is_empty());

    // 08:30: the habit is due, and runs on the inner executor.
    clock.advance(15 * 60_000);
    let stopped = BackgroundScheduler::with_lanes(
        Arc::clone(&daemon),
        lanes.clone(),
        SchedulerConfig::default(),
    )
    .tick();
    assert!(stopped.habits_ran.is_empty(), "{stopped:?}");
    assert!(stopped.errors.is_empty(), "{stopped:?}");
    assert!(inner.lanes().is_empty(), "a stopped daemon started a habit");
    assert!(
        daemon
            .arc_store()
            .unwrap()
            .latest_habit_receipt("pulse")
            .unwrap()
            .is_none()
    );
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let ran =
        BackgroundScheduler::with_lanes(Arc::clone(&daemon), lanes, SchedulerConfig::default())
            .tick();
    assert_eq!(ran.habits_ran, ["pulse"]);
    assert!(ran.errors.is_empty(), "{:?}", ran.errors);
    assert_eq!(inner.lanes(), ["inner"]);
    assert_eq!(outward.lanes(), ["outward"]);
    let receipt = daemon
        .arc_store()
        .unwrap()
        .latest_habit_receipt("pulse")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.outcome, "completed");
    assert_eq!(receipt.summary, "Pulse checked.");
}

#[test]
fn a_daemon_given_one_lane_bound_executor_builds_the_inner_lane_from_agent_json() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        "fallback-agent",
        json!({"providerFallback": {"outward": [{"provider": "synthetic", "model": "synthetic-backup"}]}}),
    );
    write_pulse_habit(&root);
    let clock = Arc::new(ManualClock::new(ms("2026-12-10T08:30:00Z")));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let outward = ScriptedModel::replying("Hello from outward.");

    // The single-executor entry point, as `ouro-v2 up` uses it.
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        lane_bound("outward", &outward, &daemon, &clock),
        SchedulerConfig::default(),
    );
    let ran = scheduler.tick();
    assert_eq!(ran.habits_ran, ["pulse"]);
    assert!(ran.errors.is_empty(), "{:?}", ran.errors);
    assert_eq!(outward.count(), 0);
    let receipt = daemon
        .arc_store()
        .unwrap()
        .latest_habit_receipt("pulse")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.outcome, "completed");
    assert!(events(&daemon, "daemon", "lane_executor_unavailable").is_empty());
}

#[test]
fn old_promises_that_cannot_be_moved_are_logged_and_are_not_activity() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "april", json!({}));
    let clock = Arc::new(ManualClock::new(ms("2026-12-10T08:30:00Z")));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    daemon.arc_store().unwrap();
    rusqlite::Connection::open(ouro_arc::bundle_db_path(&root))
        .unwrap()
        .execute_batch("DROP TABLE intentions")
        .unwrap();
    BackgroundScheduler::new(
        Arc::clone(&daemon),
        lane_bound("outward", &ScriptedModel::replying("Hi."), &daemon, &clock),
        SchedulerConfig::default(),
    )
    .tick();
    let logged = events(&daemon, "scheduler", "old_promises_not_moved");
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0].level, Level::Warn);
    assert!(events(&daemon, "scheduler", "state_swept").is_empty());
}

#[test]
fn an_inner_lane_that_cannot_be_built_fails_loudly_and_never_borrows_outward() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        "strict-agent",
        json!({"inner": {"provider": "anthropic", "model": "claude-sonnet-4.5"}}),
    );
    write_pulse_habit(&root);
    let clock = Arc::new(ManualClock::new(ms("2026-12-10T08:30:00Z")));
    // No credential anywhere, and nothing read from the machine's keychain.
    let creds = CredentialManager::new("strict-agent", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()));
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_clock(clock.clone())
            .with_credentials(Arc::new(creds)),
    );
    daemon.capture_test_telemetry();
    let outward = ScriptedModel::replying("Hello from outward.");

    let ran = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&outward) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    )
    .tick();
    assert_eq!(ran.habits_ran, ["pulse"]);
    assert_eq!(outward.count(), 0, "the inner lane never runs on outward");
    assert!(
        ran.errors
            .iter()
            .any(|e| e.contains("lane `inner` cannot run") && e.contains("anthropic")),
        "{:?}",
        ran.errors
    );
    let unavailable = events(&daemon, "daemon", "lane_executor_unavailable");
    assert_eq!(unavailable.len(), 1);
    assert_eq!(unavailable[0].level, Level::Warn);
    assert_eq!(unavailable[0].attrs["lane"], "inner");
    let receipt = daemon
        .arc_store()
        .unwrap()
        .latest_habit_receipt("pulse")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.outcome, "failed");
}

#[test]
fn a_reminder_answered_only_in_prose_is_retried_then_reported_undelivered() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "prose-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    daemon.capture_test_telemetry();
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&reminder("rem-prose", t0))
        .unwrap();
    let model = ScriptedModel::replying("Reminder: time to stretch!");
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let task = || store.get_scheduled_task("rem-prose").unwrap().unwrap().body;

    // Attempt 1: the reply reaches no one, so the reminder is queued again a minute later.
    let first = scheduler.tick();
    assert_eq!(first.tasks_ran, ["rem-prose"]);
    assert!(first.errors.is_empty(), "{:?}", first.errors);
    assert!(
        model.prompts()[0].contains("deliver this reminder with the `send_message` tool"),
        "{}",
        model.prompts()[0]
    );
    let queued = task();
    assert_eq!(queued.status, "active");
    assert!(queued.enabled);
    assert_eq!(queued.next_run_ms, Some(t0 + 60_000));
    assert_eq!(queued.claim_token, None);
    let receipt = store.latest_habit_receipt("rem-prose").unwrap().unwrap();
    assert_eq!(receipt.outcome, "undelivered");
    assert_eq!(
        receipt.summary,
        "Not delivered: the turn ended without a successful `send_message`."
    );
    let unverified = events(&daemon, "scheduler", "reminder_delivery_unverified");
    assert_eq!(unverified.len(), 1);
    assert_eq!(unverified[0].level, Level::Warn);
    assert_eq!(unverified[0].attrs["attempt"], 1);
    assert_eq!(unverified[0].attrs["max_attempts"], 3);
    assert_eq!(unverified[0].attrs["retry_at_ms"], t0 + 60_000);
    assert_eq!(unverified[0].attrs["target_sense"], "teams");
    assert_eq!(unverified[0].attrs["conversation_id"], "conv-owner");

    // Nothing runs before the retry is due.
    assert!(scheduler.tick().tasks_ran.is_empty());

    // Attempt 2 says which attempt it is; the next waits five minutes.
    clock.advance(60_000);
    let second = scheduler.tick();
    assert_eq!(second.tasks_ran, ["rem-prose"]);
    assert!(second.errors.is_empty(), "{:?}", second.errors);
    assert!(
        model.prompts()[1].contains("This is attempt 2 of 3"),
        "{}",
        model.prompts()[1]
    );
    assert_eq!(task().next_run_ms, Some(t0 + 60_000 + 300_000));

    // Attempt 3 is the last: the reminder fails with one diagnostic and never runs again.
    clock.advance(300_000);
    let third = scheduler.tick();
    // The agent hears of it once, in a turn of its own.
    let [ran, told] = &third.tasks_ran[..] else {
        panic!("{third:?}");
    };
    assert_eq!(ran, "rem-prose");
    assert!(told.starts_with("cut-off-rem-prose-"), "{told}");
    let prompt = model.prompts().pop().unwrap();
    assert!(
        prompt.contains("teams conversation `conv-owner`"),
        "{prompt}"
    );
    assert_eq!(third.errors.len(), 1, "{:?}", third.errors);
    let diagnostic = &third.errors[0];
    assert!(
        diagnostic.contains(
            "Reminder `Stretch break` (rem-prose) was not delivered to teams conversation \
             `conv-owner` after 3 attempt(s)"
        ),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("ouro-v2 senses"), "{diagnostic}");
    let failed = task();
    assert_eq!(failed.status, "failed");
    assert!(!failed.enabled);
    assert_eq!(failed.next_run_ms, None);
    let reported = events(&daemon, "scheduler", "reminder_delivery_failed");
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].level, Level::Error);
    assert_eq!(reported[0].attrs["diagnostic"], diagnostic.as_str());
    assert_eq!(
        events(&daemon, "scheduler", "reminder_delivery_unverified").len(),
        2
    );

    clock.advance(24 * 3_600_000);
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(model.count(), 4);
    let receipts = store.list_habit_receipts(Some("rem-prose")).unwrap();
    assert_eq!(receipts.len(), 3);
    assert!(receipts.iter().all(|r| r.outcome == "undelivered"));
}

#[test]
fn a_handed_reminder_lost_before_the_first_checkpoint_is_not_saved_by_a_reaction() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "lost-agent", json!({}));
    let clock = Arc::new(ManualClock::new(1_000));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&reminder("lost", 1_000))
        .unwrap();
    store
        .claim_due_scheduled_task(1_000, "old", false, &[])
        .unwrap()
        .unwrap();
    let run = "scheduled:lost:1000";
    store
        .record_inbound(
            &InboundEvent {
                transport: "scheduler",
                idempotency_key: run,
                payload: &json!({"session":"scheduled:lost"}),
            },
            1_000,
        )
        .unwrap();
    store.begin_turn(run, 3, 1_000).unwrap();
    let relay = "teams:teams:relay:send";
    store
        .record_inbound_for_reminder(
            &InboundEvent {
                transport: "teams",
                idempotency_key: relay,
                payload: &json!({"sense_id":"teams","params":{"conversation_id":"conv-owner"}}),
            },
            1_000,
            Some((run, "send")),
        )
        .unwrap();
    // The sender stopped before saving any step. A different relay and a tapback landed.
    store
        .recover_incomplete_where(3, |t| t.inbound_key == run)
        .unwrap();
    store
        .confirm_relay("teams:teams:relay:other", 1_001)
        .unwrap();
    let reaction = SideEffectAttempt {
        idempotency_key: "send",
        action: ouro_sense_sdk::method::REACTION,
        digest: "reaction",
        supports_idempotency: false,
        can_reconcile: false,
    };
    store.begin_side_effect(&reaction, 1_001).unwrap();
    store
        .record_receipt(reaction.idempotency_key, &json!({"reacted":true}), 1_002)
        .unwrap();
    let model = ScriptedModel::replying("The reminder must not run again.");
    let scheduler = BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
    clock.advance(360_000);
    let waiting = scheduler.tick();
    assert!(
        waiting.tasks_ran.is_empty() && waiting.errors.is_empty(),
        "{waiting:?}"
    );
    let task = || store.get_scheduled_task("lost").unwrap().unwrap().body;
    assert_eq!(task().status, "running");
    assert!(store.cut_off_turns("scheduled:lost").unwrap().is_empty());
    store.fail_turn(relay, "the sense gave up", 0).unwrap();
    let failed = scheduler.tick();
    assert!(
        failed.errors.iter().any(|e| e.contains("lost")),
        "{failed:?}"
    );
    assert_eq!(task().status, "failed");
    assert_eq!(
        store.latest_habit_receipt("lost").unwrap().unwrap().outcome,
        "undelivered"
    );
    // The chat never settled it, so nothing else tells the agent.
    assert_eq!(failed.tasks_ran, ["cut-off-lost-1000"]);
    assert_eq!(model.count(), 1);
    let prompt = model.prompts().pop().unwrap();
    for says in ["nothing shows that it was said", "`conv-owner`"] {
        assert!(prompt.contains(says), "{says}: {prompt}");
    }
    clock.advance(24 * 3_600_000);
    assert!(scheduler.tick().tasks_ran.is_empty());
}

/// The daemon stopped before it noted the hand-off, and the next one can't write the wake at first.
#[test]
fn a_lost_handed_reminder_is_told_of_once_the_wake_can_be_written() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "full-agent", json!({}));
    let clock = Arc::new(ManualClock::new(1_000));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    let task = reminder("full", 1_000);
    store.create_scheduled_task(&task).unwrap();
    (store
        .claim_due_scheduled_task(1_000, "old", false, &[])
        .unwrap())
    .unwrap();
    let run = "scheduled:full:1000";
    let event = |key, payload| InboundEvent {
        transport: "test",
        idempotency_key: key,
        payload,
    };
    let (of_run, of_relay) = (json!({"session": "scheduled:full"}), json!({}));
    store.record_inbound(&event(run, &of_run), 1_000).unwrap();
    store.begin_turn(run, 3, 1_000).unwrap();
    let relay = event("relay", &of_relay);
    (store.record_inbound_for_reminder(&relay, 1_000, Some((run, "send")))).unwrap();
    store.fail_turn("relay", "the sense gave up", 0).unwrap();
    store.complete_turn(run).unwrap();

    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    db.execute_batch(
        "CREATE TRIGGER no_wake BEFORE INSERT ON scheduled_tasks \
         BEGIN SELECT RAISE(ABORT, 'no room'); END",
    )
    .unwrap();
    let model = ScriptedModel::replying("I'll look.");
    let scheduler = BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
    for _ in 0..2 {
        let stuck = scheduler.tick();
        assert!(
            stuck.errors.iter().any(|e| e.contains("no room")),
            "{stuck:?}"
        );
    }
    db.execute_batch("DROP TRIGGER no_wake").unwrap();
    for _ in 0..3 {
        clock.advance(600_000);
        scheduler.tick();
    }
    let status = |id: &str| store.get_scheduled_task(id).unwrap().unwrap().body.status;
    assert_eq!(status("full"), "failed");
    assert_eq!(status("cut-off-full-1000"), "completed");
    assert_eq!(model.count(), 1);
}

#[test]
fn a_handed_reminder_needs_each_line_and_retires_a_late_recovered_sender() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "two-lines", json!({}));
    let clock = Arc::new(ManualClock::new(1_000));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&reminder("two", 1_000))
        .unwrap();
    store
        .claim_due_scheduled_task(1_000, "old", false, &[])
        .unwrap()
        .unwrap();
    let run = "scheduled:two:1000";
    store
        .record_inbound(
            &InboundEvent {
                transport: "scheduler",
                idempotency_key: run,
                payload: &json!({"session":"scheduled:two"}),
            },
            1_000,
        )
        .unwrap();
    store.begin_turn(run, 3, 1_000).unwrap();
    for key in ["intro", "stretch"] {
        store
            .record_inbound_for_reminder(
                &InboundEvent {
                    transport: "teams",
                    idempotency_key: key,
                    payload: &json!({"sense_id":"teams"}),
                },
                1_000,
                Some((run, key)),
            )
            .unwrap();
    }
    store.confirm_relay("intro", 1_001).unwrap();
    let model = ScriptedModel::replying("Do not run.");
    let scheduler = BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
    assert!(scheduler.tick().tasks_ran.is_empty());
    let task = || store.get_scheduled_task("two").unwrap().unwrap().body;
    assert_eq!(task().status, "running");
    store
        .recover_incomplete_where(3, |turn| turn.inbound_key == run)
        .unwrap();
    store.complete_turn("stretch").unwrap();
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(task().status, "failed");
    assert!(store.cut_off_turns("scheduled:two").unwrap().is_empty());
    assert_eq!(model.count(), 0);
}

#[test]
fn a_thread_retry_reads_the_pending_receipt_without_a_second_delivery() {
    for threading in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path(), "retry", json!({}));
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let sense = TeamsSense::with_threading(&daemon, &root, threading);
        let store = daemon.arc_store().unwrap();
        rusqlite::Connection::open(store.path())
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER block BEFORE UPDATE ON side_effect_journal
             WHEN NEW.status = 'receipt' BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
            )
            .unwrap();
        let to = ouro_sense_host::host::Destination {
            sense: "teams",
            conversation_id: "club",
            thread_id: Some("one"),
            in_reply_to: None,
        };
        let send = |text| sense.host.send_proactive_to(to, text, &[], "one-send");
        assert_eq!(send("Ready.").unwrap(), ("teams-msg-1".into(), false));
        assert!(send("Other.").is_err());
        assert_eq!(send("Ready.").unwrap(), ("teams-msg-1".into(), true));
        assert!(store.has_saved_receipt("one-send").unwrap());
        let sent = sense.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].thread_id.as_deref(), threading.then_some("one"));
        sense.close(&daemon);
    }
}

#[test]
fn recovery_recognizes_a_thread_answer_to_the_follow_up_it_read_before_failing() {
    for (threading, file) in [(true, false), (false, false), (true, true), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path(), "follow-up", json!({}));
        let friend = json!({"id":"pat", "name":"Pat", "trustLevel":"family",
            "externalIds":[{"provider":"aad","externalId":"aad-pat"}]});
        write_file(&root, "friends/pat.json", &friend.to_string());
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let message = |key: &str| ouro_sense_sdk::InboundParams {
            idempotency_key: key.into(),
            transport: "teams".into(),
            conversation_id: "club".into(),
            thread_id: Some("one".into()),
            sender_external_id: "aad-pat".into(),
            sent_at: 0,
            content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: key.into() }],
            attachments: vec![],
            transport_meta: json!({}),
        };
        let running = Arc::downgrade(&daemon);
        let mut answer = json!({"sense":"teams", "conversation_id":"teams:club#one"});
        if file {
            let path = root.join("answer.png");
            std::fs::write(&path, PNG).unwrap();
            answer["attachments"] = json!([path]);
        } else {
            answer["text"] = json!("Both days.");
        }
        let model = ScriptedModel::new(move |step, request| match step {
            0 => {
                let host = running.upgrade().unwrap().sense_host().unwrap();
                assert!(
                    host.take_in("teams", message("also tomorrow?"))
                        .unwrap()
                        .accepted
                );
                Ok(call("look", "sense_status", json!({})))
            }
            1 => Ok(call("say", "send_message", answer.clone())),
            3 => {
                let brief = request.messages.last().unwrap().text();
                assert!(
                    brief.contains("What you sent them about it before it failed:"),
                    "{brief}"
                );
                assert!(brief.contains("also tomorrow?"), "{brief}");
                if !file {
                    assert!(brief.contains("Both days."), "{brief}");
                }
                Ok(say("NO_REPLY"))
            }
            _ => Err(ModelError::UnsupportedModel("stopped".into())),
        });
        let sense = TeamsSense::with_model(&daemon, &root, threading, model.clone());
        assert!(
            sense
                .client
                .send_inbound(&message("Today?"))
                .unwrap()
                .accepted
        );
        assert!(sense.host.wait_idle(Duration::from_secs(30)));
        assert!(
            model.requests()[1]
                .messages
                .iter()
                .any(|m| m.text().contains("also tomorrow?"))
        );
        let sent = sense.sent();
        let answers: Vec<_> = sent
            .iter()
            .filter(|p| p.text == "Both days." || !p.attachments.is_empty())
            .collect();
        assert_eq!(answers.len(), 1, "{sent:?}");
        assert_eq!(answers[0].thread_id.as_deref(), threading.then_some("one"));
        assert_eq!(answers[0].attachments.len(), usize::from(file));
        let owed = daemon.arc_store().unwrap().owed_inbound(0).unwrap();
        assert!(owed.is_empty(), "threading {threading}: {owed:?}");
        sense.close(&daemon);
    }
}

#[test]
fn a_guest_reading_chat_history_without_a_reply_address_sees_no_fallback_or_private_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "history", json!({}));
    let daemon = Daemon::open(&root).unwrap();
    let input = json!({"sense":"teams","conversation_id":"teams:club#one","text":"MAIN ONLY"});
    let receipt = json!({"delivered":true,"sense":"teams","conversation_id":"club",
        "session":"teams:club","thread_fallback":"sent to main"});
    let history = [
        ouro_mind::prompt::attach_turn_context(
            &Message::user_text("When?"),
            "sender: Pat\ntrust: Family",
        ),
        Message::assistant(vec![ContentBlock::tool_use("m", "send_message", input)]),
        Message::user(vec![ContentBlock::tool_result(
            "m",
            receipt.to_string(),
            false,
        )]),
        Message::assistant_text("PRIVATE"),
    ];
    daemon
        .arc_store()
        .unwrap()
        .put_session_history_blob_cas(
            "teams:club#one",
            &serde_json::to_string(&history).unwrap(),
            0,
        )
        .unwrap()
        .unwrap();
    let mut req = TurnRequest::new("teams:club#one", "/tool chat_history {\"around\":4}");
    req.trust = Trust::Friend;
    req.inbound_key = Some("history:read".into());
    let text = daemon.run_turn(&req, &SyntheticModel).unwrap().text;
    assert!(
        text.contains("4 assistant") && !text.contains("PRIVATE") && !text.contains("MAIN ONLY"),
        "{text}"
    );
}

#[test]
fn rest_counts_a_thread_reply_addressed_by_transport() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        "rest",
        json!({"senses":{"teams":{"enabled":true,"transport":"chat-dm"}}}),
    );
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let sense = TeamsSense::with_threading(&daemon, &root, true);
    let mut req = TurnRequest::new("chat-dm:club#one", "What time?");
    req.transport = Some("chat-dm".into());
    req.trust = Trust::Family;
    req.sender_name = Some("Sam".into());
    req.inbound_key = Some("one".into());
    req.reply_to = Some(ouro_sense_host::runner::ReplyTo {
        sense: "teams".into(),
        conversation_id: "teams:club#one".into(),
        message_id: Some("m1".into()),
        in_reply_to: None,
    });
    let model = ScriptedModel::new(|n, _| {
        if n == 0 {
            Ok(call(
                "send",
                "send_message",
                json!({"sense":"teams","conversation_id":"chat-dm:club#one","in_reply_to":"m1","text":"At six."}),
            ))
        } else {
            Ok(call("quiet", "rest", json!({"reason":"answered"})))
        }
    });
    let report = daemon.run_turn_arc(&req, model.clone()).unwrap();
    assert!(report.rest.is_some());
    assert!(
        model.requests()[0]
            .messages
            .iter()
            .any(|m| m.text().contains("still owed"))
    );
    let row = daemon
        .arc_store()
        .unwrap()
        .get_side_effect("rest:one")
        .unwrap()
        .unwrap();
    assert!(
        !row.receipt.as_ref().unwrap()["result"]
            .as_str()
            .unwrap()
            .contains("still owed"),
        "{row:?}"
    );
    assert_eq!(sense.sent().len(), 1);
    sense.close(&daemon);
}

#[test]
fn a_thread_reminder_named_by_transport_completes_once() {
    for threading in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(
            dir.path(),
            "alias",
            json!({"senses":{"teams":{"enabled":true,"transport":"chat-dm"}}}),
        );
        let now = ms("2026-12-10T17:00:00Z");
        let clock = Arc::new(ManualClock::new(now));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let sense = TeamsSense::with_threading(&daemon, &root, threading);
        let store = daemon.arc_store().unwrap();
        let mut task = reminder("fares", now);
        task.target_conversation_id = Some("chat-dm:club#one".into());
        store.create_scheduled_task(&task).unwrap();
        let model = ScriptedModel::new(|n, _| {
            if n == 0 {
                Ok(call(
                    "say",
                    "send_message",
                    json!({"sense":"teams","conversation_id":"chat-dm:club#one","text":"Ready."}),
                ))
            } else {
                Ok(say("Told them."))
            }
        });
        let scheduler = BackgroundScheduler::new(daemon.clone(), model, SchedulerConfig::default());
        assert_eq!(scheduler.tick().tasks_ran, ["fares"]);
        assert_eq!(
            store
                .get_scheduled_task("fares")
                .unwrap()
                .unwrap()
                .body
                .status,
            "completed"
        );
        clock.advance(60_000);
        assert!(scheduler.tick().tasks_ran.is_empty());
        let sent = sense.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].conversation_id, "club");
        assert_eq!(sent[0].thread_id.as_deref(), threading.then_some("one"));
        sense.close(&daemon);
    }
}

#[test]
fn a_fallback_does_not_settle_a_reminder_to_a_native_id_with_a_hash() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "native-chat", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let sense = TeamsSense::connect(&daemon, &root);
    let store = daemon.arc_store().unwrap();
    let mut task = reminder("native", t0);
    task.target_conversation_id = Some("club#fares".into());
    store.create_scheduled_task(&task).unwrap();
    let model = ScriptedModel::new(|step, _| {
        let chat = match step {
            0 => "teams:club#fares",
            2 => "club#fares",
            _ => return Ok(say("Sent.")),
        };
        Ok(call(
            "send",
            "send_message",
            json!({
                "sense":"teams", "conversation_id":chat, "text":"Ready."
            }),
        ))
    });
    let scheduler = BackgroundScheduler::new(daemon.clone(), model, SchedulerConfig::default());
    let status = || {
        store
            .get_scheduled_task("native")
            .unwrap()
            .unwrap()
            .body
            .status
    };
    assert_eq!(scheduler.tick().tasks_ran, ["native"]);
    assert_eq!(sense.sent()[0].conversation_id, "club");
    assert_eq!(status(), "active");
    clock.advance(60_000);
    assert_eq!(scheduler.tick().tasks_ran, ["native"]);
    assert_eq!(sense.sent()[1].conversation_id, "club#fares");
    assert_eq!(status(), "completed");
    sense.close(&daemon);
}

#[test]
fn a_reminder_completes_once_its_send_message_receipt_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "receipt-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    daemon.capture_test_telemetry();
    let sense = TeamsSense::connect(&daemon, &root);
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&reminder("rem-send", t0))
        .unwrap();
    // Attempt 1 only talks about it; attempt 2 sends it, then wraps up.
    let model = ScriptedModel::new(|step, _| {
        Ok(match step {
            0 => say("I'll remind them."),
            1 => send_reminder("call-send-1"),
            _ => say("Sent the stretch reminder."),
        })
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let task = || store.get_scheduled_task("rem-send").unwrap().unwrap().body;

    let first = scheduler.tick();
    assert_eq!(first.tasks_ran, ["rem-send"]);
    assert!(sense.sent().is_empty());
    assert_eq!(task().status, "active");

    clock.advance(60_000);
    let second = scheduler.tick();
    assert_eq!(second.tasks_ran, ["rem-send"]);
    assert!(second.errors.is_empty(), "{:?}", second.errors);
    let sent = sense.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].conversation_id, "conv-owner");
    assert!(sent[0].text.contains("stretch"), "{}", sent[0].text);
    let done = task();
    assert_eq!(done.status, "completed");
    assert!(!done.enabled);
    assert_eq!(done.next_run_ms, None);
    let receipt = store.latest_habit_receipt("rem-send").unwrap().unwrap();
    assert_eq!(receipt.outcome, "completed");
    assert_eq!(receipt.summary, "Sent the stretch reminder.");
    let ran = events(&daemon, "scheduler", "scheduled_task_ran");
    let last = ran.last().unwrap();
    assert_eq!(last.attrs["delivered"], true);
    assert_eq!(last.attrs["attempt"], 2);
    assert_eq!(
        events(&daemon, "scheduler", "reminder_delivery_unverified").len(),
        1
    );
    assert!(events(&daemon, "scheduler", "reminder_delivery_failed").is_empty());

    clock.advance(24 * 3_600_000);
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(model.count(), 3);
    assert_eq!(sense.sent().len(), 1);
    sense.close(&daemon);
}

/// The person may already know. Skipping it so is a decision, so it isn't run again.
#[test]
fn a_reminder_whose_turn_rests_is_over_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "rest-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    daemon.capture_test_telemetry();
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&reminder("rem-rest", t0))
        .unwrap();
    let model = ScriptedModel::new(|_, _| {
        let reason = json!({"reason": "they already know"});
        Ok(call("call-rest", "rest", reason))
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let ran = scheduler.tick();
    assert_eq!(ran.tasks_ran, ["rem-rest"]);
    assert!(ran.errors.is_empty(), "{:?}", ran.errors);
    let receipt = store.latest_habit_receipt("rem-rest").unwrap().unwrap();
    assert_eq!(
        (receipt.outcome.as_str(), receipt.summary.as_str()),
        ("rested", "Not sent: they already know")
    );
    let task = store.get_scheduled_task("rem-rest").unwrap().unwrap().body;
    assert_eq!((task.status.as_str(), task.enabled), ("rested", false));
    let told = events(&daemon, "scheduler", "scheduled_task_ran");
    assert_eq!(told[0].attrs["delivered"], false);
    clock.advance(24 * 3_600_000);
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(model.count(), 1);
}

#[test]
fn a_reminder_does_not_run_again_when_its_saved_rest_cannot_be_saved_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "rest-save-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    daemon.capture_test_telemetry();
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&reminder("rem-rest-save", t0))
        .unwrap();
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_final_rest_save BEFORE UPDATE ON runtime_blobs
         WHEN NEW.key = 'session_history:scheduled:rem-rest-save'
          AND NEW.body = OLD.body AND NEW.body LIKE '%\"tool_result\"%'
         BEGIN SELECT RAISE(FAIL, 'final history save failed'); END;",
    )
    .unwrap();
    let model = ScriptedModel::new(|_, _| {
        Ok(call(
            "call-rest",
            "rest",
            json!({"reason": "already known"}),
        ))
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    let ran = scheduler.tick();
    assert!(ran.errors.is_empty(), "{:?}", ran.errors);
    assert!(
        events(&daemon, "daemon", "history_final_save_failed")
            .iter()
            .any(|e| e.attrs["error"]
                .as_str()
                .unwrap()
                .contains("final history save failed"))
    );
    let receipt = store
        .latest_habit_receipt("rem-rest-save")
        .unwrap()
        .unwrap();
    assert_ne!(receipt.outcome, "failed");
    let task = store
        .get_scheduled_task("rem-rest-save")
        .unwrap()
        .unwrap()
        .body;
    assert!(matches!(task.status.as_str(), "completed" | "rested"));
    assert_eq!(task.next_run_ms, None);
    clock.advance(24 * 3_600_000);
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(model.count(), 1);
}

#[test]
fn a_scheduled_answer_is_not_run_again_when_its_final_save_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "answer-save-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    let mut task = reminder("answer-save", t0);
    task.target_sense = None;
    task.target_conversation_id = None;
    store.create_scheduled_task(&task).unwrap();
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_final_answer_save BEFORE UPDATE ON runtime_blobs
         WHEN NEW.key = 'session_history:scheduled:answer-save'
          AND NEW.body = OLD.body AND NEW.body LIKE '%The work is finished.%'
         BEGIN SELECT RAISE(FAIL, 'final answer save failed'); END;",
    )
    .unwrap();
    let model = ScriptedModel::replying("The work is finished.");
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    scheduler.tick();
    let receipt = store.latest_habit_receipt("answer-save").unwrap().unwrap();
    assert_eq!(receipt.outcome, "completed");
    let task = store
        .get_scheduled_task("answer-save")
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(task.status, "completed");
    assert_eq!(task.next_run_ms, None);
    clock.advance(24 * 3_600_000);
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(model.count(), 1);
}

#[test]
fn a_reminder_that_meets_a_model_outage_runs_again_and_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "outage-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let sense = TeamsSense::connect(&daemon, &root);
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&reminder("rem-outage", t0))
        .unwrap();
    let model = ScriptedModel::new(|step, _| match step {
        0 => Err(ModelError::Unavailable("the model is down".into())),
        1 => Ok(send_reminder("call-send-1")),
        _ => Ok(say("Sent the stretch reminder.")),
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let task = || {
        store
            .get_scheduled_task("rem-outage")
            .unwrap()
            .unwrap()
            .body
    };

    assert_eq!(scheduler.tick().tasks_ran, ["rem-outage"]);
    // That run is over; the reminder is not.
    let run = format!("scheduled:rem-outage:{t0}");
    let settled = store.turn_attempt(&run).unwrap().unwrap();
    assert_eq!(settled.status, ouro_arc::TurnStatus::Abandoned);
    assert_eq!(task().status, "active");
    assert_eq!(task().next_run_ms, Some(t0 + 60_000));

    clock.advance(60_000);
    assert_eq!(scheduler.tick().tasks_ran, ["rem-outage"]);
    assert_eq!(sense.sent().len(), 1);
    assert_eq!(task().status, "completed");
}

#[test]
fn a_task_the_agent_set_for_itself_outlasts_a_model_outage() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "outage-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let store = daemon.arc_store().unwrap();
    let mut task = reminder("rem-own", t0);
    task.target_sense = None;
    task.target_conversation_id = None;
    store.create_scheduled_task(&task).unwrap();
    let model = ScriptedModel::new(|step, _| match step {
        0 | 1 => Err(ModelError::Unavailable("the model is down".into())),
        _ => Ok(say("Did it.")),
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let task = || store.get_scheduled_task("rem-own").unwrap().unwrap().body;
    for wait_ms in [60_000, 300_000] {
        assert_eq!(scheduler.tick().tasks_ran, ["rem-own"]);
        assert_eq!(task().next_run_ms, Some(clock.now_ms() + wait_ms));
        clock.advance(wait_ms);
    }
    assert_eq!(scheduler.tick().tasks_ran, ["rem-own"]);
    assert_eq!(task().status, "completed");
}

#[test]
fn a_run_whose_history_is_refused_tells_the_next_one_what_it_did() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "refused-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let sense = TeamsSense::connect(&daemon, &root);
    let store = daemon.arc_store().unwrap();
    let mut task = reminder("rem-refused", t0);
    task.target_sense = None;
    task.target_conversation_id = None;
    store.create_scheduled_task(&task).unwrap();
    let other = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    let model = ScriptedModel::new(move |step, _| match step {
        0 => {
            // Another writer moves the history on while this run works.
            let theirs = serde_json::to_string(&[Message::user_text("theirs")]).unwrap();
            other
                .put_session_history_blob_cas("scheduled:rem-refused", &theirs, 0)
                .unwrap()
                .unwrap();
            Ok(send_reminder("call-refused"))
        }
        1 => Ok(say("I reminded them.")),
        _ => Ok(say("Nothing left to do.")),
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let refused = scheduler.tick();
    assert!(
        refused
            .errors
            .iter()
            .any(|e| e.contains("stale session history")),
        "{refused:?}"
    );
    clock.advance(60_000);
    assert_eq!(scheduler.tick().tasks_ran, ["rem-refused"]);
    let read = model.requests()[2]
        .messages
        .iter()
        .map(Message::text)
        .collect::<String>();
    for told in [
        "theirs",
        "you called send_message",
        "Time to stand up",
        "I reminded them.",
    ] {
        assert!(read.contains(told), "{told}: {read}");
    }
    assert_eq!(sense.sent().len(), 1);
    sense.close(&daemon);
}

#[test]
fn a_habit_started_by_hand_whose_history_is_refused_tells_its_next_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "by-hand-agent", json!({}));
    write_pulse_habit(&root);
    let clock = Arc::new(ManualClock::new(ms("2026-12-10T08:15:00Z")));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock);
    daemon.arc_store().unwrap();
    let other = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    let inner = ScriptedModel::new(move |step, _| {
        if step == 0 {
            other
                .put_session_history_blob_cas("habit:pulse", "[]", 0)
                .unwrap()
                .unwrap();
        }
        Ok(say("Pulse checked."))
    });
    let model = Arc::clone(&inner) as Arc<dyn ModelExecutor>;
    daemon.set_lane_executors(LaneExecutorRegistry::new(Arc::clone(&model)).with_inner(model));
    for session in ["first", "second"] {
        let mut by_hand = TurnRequest::new(session, r#"/tool run_habit_now {"id":"pulse"}"#);
        by_hand.trust = Trust::Family;
        daemon.run_turn(&by_hand, &SyntheticModel).unwrap();
    }
    let requests = inner.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|m| m.text().contains("you wrote: Pulse checked.")),
        "{:?}",
        requests[1].messages
    );
}

/// Its instructions count in the size of a refused chat, as they do in any other turn: without
/// them the count looks too low to be right, and the chat is cut twice as hard.
#[test]
fn a_habit_started_by_hand_keeps_as_much_of_a_refused_chat_as_its_size_allows() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(
        dir.path(),
        "long-habit-agent",
        json!({"context": {"contextMargin": 20}}),
    );
    write_pulse_habit(&root);
    let long = "I check the pulse and say what changed. ".repeat(7_500);
    write_file(&root, "psyche/SOUL.md", &long);
    let clock = Arc::new(ManualClock::new(ms("2026-12-10T08:15:00Z")));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock);
    let note = "earlier pulse was fine ";
    let earlier: Vec<Message> = (0..20)
        .flat_map(|_| {
            let text = note.repeat(4_500 / note.len());
            [Message::user_text(&*text), Message::assistant_text(&*text)]
        })
        .collect();
    daemon
        .arc_store()
        .unwrap()
        .put_session_history_blob_cas("habit:pulse", &serde_json::to_string(&earlier).unwrap(), 0)
        .unwrap()
        .unwrap();
    let inner = ScriptedModel::new(|step, _| match step {
        0 => Ok(vec![
            ModelEvent::Block(ContentBlock::tool_use("look", "sense_status", json!({}))),
            ModelEvent::Usage(Usage {
                input_tokens: 195_000,
                output_tokens: 8,
                ..Usage::default()
            }),
            ModelEvent::Stop(StopReason::ToolUse),
        ]),
        1 => Err(ModelError::ContextOverflow("prompt is too long".into())),
        _ => Ok(say("Pulse checked.")),
    });
    let model = Arc::clone(&inner) as Arc<dyn ModelExecutor>;
    daemon.set_lane_executors(LaneExecutorRegistry::new(Arc::clone(&model)).with_inner(model));
    let mut by_hand = TurnRequest::new("chat", r#"/tool run_habit_now {"id":"pulse"}"#);
    by_hand.trust = Trust::Family;
    daemon.run_turn(&by_hand, &SyntheticModel).unwrap();

    let kept: Vec<usize> = inner
        .requests()
        .iter()
        .map(|r| {
            let old = r.messages.iter().filter(|m| m.text().starts_with(note));
            old.count()
        })
        .collect();
    assert_eq!(kept.len(), 3, "one refused step, one retry");
    assert_eq!(kept[..2], [40, 40]);
    // The hard cut keeps about 16, and this one about 26.
    assert!((21..=32).contains(&kept[2]), "{kept:?}");
}

#[test]
fn a_reminder_whose_turn_fails_after_the_send_is_not_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "late-failure-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let sense = TeamsSense::connect(&daemon, &root);
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&reminder("rem-late", t0))
        .unwrap();
    // The send goes through; the provider fails on the request after it.
    let model = ScriptedModel::new(|step, _| match step {
        0 => Ok(send_reminder("call-send-1")),
        _ => Err(ModelError::Unavailable("provider went away".into())),
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    let ran = scheduler.tick();
    assert_eq!(ran.tasks_ran, ["rem-late"]);
    assert!(
        ran.errors.iter().any(|e| e.contains("provider went away")),
        "{:?}",
        ran.errors
    );
    assert_eq!(sense.sent().len(), 1);
    let task = store.get_scheduled_task("rem-late").unwrap().unwrap().body;
    assert_eq!(task.status, "completed");
    assert!(events(&daemon, "scheduler", "reminder_delivery_unverified").is_empty());

    clock.advance(24 * 3_600_000);
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(model.count(), 2);
    assert_eq!(sense.sent().len(), 1);
    sense.close(&daemon);
}

#[test]
fn a_reminder_the_agent_cancels_is_skipped_without_a_retry() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "skip-agent", json!({}));
    let t0 = ms("2026-12-10T17:00:00Z");
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    daemon.capture_test_telemetry();
    let store = daemon.arc_store().unwrap();
    store
        .create_scheduled_task(&reminder("rem-skip", t0))
        .unwrap();
    let model = ScriptedModel::new(|step, _| {
        Ok(match step {
            0 => call(
                "call-cancel-1",
                "cancel_scheduled_task",
                json!({"id": "rem-skip"}),
            ),
            _ => say("Skipped: the owner is already up."),
        })
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );

    let ran = scheduler.tick();
    assert_eq!(ran.tasks_ran, ["rem-skip"]);
    assert!(ran.errors.is_empty(), "{:?}", ran.errors);
    let task = store.get_scheduled_task("rem-skip").unwrap().unwrap().body;
    assert_eq!(task.status, "cancelled");
    assert_eq!(task.next_run_ms, None);
    let skipped = events(&daemon, "scheduler", "reminder_skipped");
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].attrs["status"], "cancelled");
    assert!(events(&daemon, "scheduler", "reminder_delivery_unverified").is_empty());
    assert!(events(&daemon, "scheduler", "reminder_delivery_failed").is_empty());

    clock.advance(24 * 3_600_000);
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(model.count(), 2);
}

#[test]
fn a_provider_failure_at_step_two_keeps_step_one_in_saved_history() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "checkpoint-agent", json!({}));
    let daemon = Daemon::open(&root).unwrap();
    let model = ScriptedModel::new(|step, _| match step {
        0 => Ok(call("call-list-1", "list_scheduled_tasks", json!({}))),
        _ => Err(ModelError::Unavailable("provider went away".into())),
    });
    let mut req = TurnRequest::new("cli", "Which reminders do I have?");
    req.trust = Trust::Family;

    let err = daemon
        .run_turn_arc(&req, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap_err();
    assert!(err.to_string().contains("provider went away"), "{err}");
    assert_eq!(model.count(), 2);

    // Step 1's call and its result were saved before step 2's request went out.
    let (_, mut saved) = saved_history(&root, "cli");
    assert_eq!(saved.len(), 3, "{saved:?}");
    assert_eq!(saved[0].role, Role::User);
    // The user turn is saved with the harness's evidence in front of what the sender wrote.
    let evidence = turn_context_of(&saved[0]).expect("the saved turn keeps its evidence");
    assert_eq!(
        saved[0].text(),
        format!("{evidence}Which reminders do I have?")
    );
    assert_eq!(
        saved[1].tool_uses(),
        [("call-list-1", "list_scheduled_tasks", &json!({}))]
    );
    let Some(ContentBlock::ToolResult {
        tool_use_id,
        is_error,
        content,
        ..
    }) = saved[2].content.first()
    else {
        panic!("step 1's tool result was not saved: {saved:?}");
    };
    assert_eq!(tool_use_id, "call-list-1");
    assert!(!is_error, "{content}");
    // The saved steps are what step 2 was asked to continue from, but for the turn's clock, which
    // is saved and never sent.
    assert!(saved[0].turn_clock.take().is_some());
    assert_eq!(without_cache_marks(&model.requests()[1].messages), saved);
}

#[test]
fn saved_history_names_images_by_checked_reference_and_requests_send_them_inline() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "media-agent", json!({}));
    let photo = dir.path().join("photo.png");
    std::fs::write(&photo, PNG).unwrap();
    let daemon = Daemon::open(&root).unwrap();
    daemon.capture_test_telemetry();
    let model = ScriptedModel::replying("A tiny test image.");
    let turn = |message: &str, key: &str, media: Vec<StagedMedia>| {
        let mut req = TurnRequest::new("cli", message);
        req.inbound_key = Some(key.into());
        req.media = media;
        let report = daemon
            .run_turn_arc(&req, Arc::clone(&model) as Arc<dyn ModelExecutor>)
            .unwrap();
        assert_eq!(report.status, "completed");
    };
    let inline = format!("data:image/png;base64,{}", B64.encode(PNG));
    let digest = sha256_hex(&PNG);
    let stored = root.join("state").join("session-media").join(&digest);

    turn(
        "What is in this photo?",
        "media-1",
        vec![StagedMedia {
            handle: "attachment:cli:1".into(),
            mime: "image/png".into(),
            bytes: PNG.len() as u64,
            name: Some("photo.png".into()),
            original: photo,
            vlm_safe: true,
        }],
    );
    assert_eq!(
        media_handles(&model.requests()[0].messages),
        std::slice::from_ref(&inline)
    );
    // Saved history names the image by its digest; its bytes are kept beside it, not in it.
    let (text, saved) = saved_history(&root, "cli");
    assert!(!text.contains("base64"), "{text}");
    assert_eq!(media_handles(&saved), [format!("session-media:{digest}")]);
    assert_eq!(std::fs::read(&stored).unwrap(), PNG);

    // The next turn's request carries the image inline again, in a form providers accept.
    turn("And now?", "media-2", Vec::new());
    let resent = media_handles(&model.requests()[1].messages);
    assert_eq!(resent, [inline]);
    ouro_providers::media::resolve(&resent[0], "image/png").unwrap();

    // An image whose bytes no longer match its digest is left out with a note; the turn runs.
    std::fs::write(&stored, b"\x89PNG\r\n\x1a\nchanged").unwrap();
    turn("Still there?", "media-3", Vec::new());
    let request = &model.requests()[2];
    assert!(media_handles(&request.messages).is_empty());
    assert!(
        request
            .messages
            .iter()
            .any(|m| m.text().contains("[image unavailable: digest_mismatch]")),
        "{:?}",
        request.messages
    );
    let unavailable = events(&daemon, "daemon", "session_media_unavailable");
    assert_eq!(unavailable.len(), 1);
    assert_eq!(unavailable[0].attrs["reason"], "digest_mismatch");

    // So is one whose file is gone, and saved history still names it.
    std::fs::remove_file(&stored).unwrap();
    turn("And now?", "media-4", Vec::new());
    assert!(
        model.requests()[3]
            .messages
            .iter()
            .any(|m| m.text().contains("[image unavailable: unreadable]"))
    );
    let (_, saved) = saved_history(&root, "cli");
    assert_eq!(media_handles(&saved), [format!("session-media:{digest}")]);
}

#[test]
fn inline_images_in_an_older_saved_history_move_out_on_its_next_save() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "legacy-agent", json!({}));
    let good = format!("data:image/png;base64,{}", B64.encode(PNG));
    let bad = format!("data:image/png;base64,{}", B64.encode(b"not a png at all"));
    let older = vec![
        Message::user(vec![
            ContentBlock::text("Here are two pictures."),
            ContentBlock::media(good, "image/png", Some("good.png".into())),
            ContentBlock::media(bad, "image/png", Some("bad.png".into())),
        ]),
        Message::assistant(vec![ContentBlock::text("Got them.")]),
    ];
    write_file(
        &root,
        "state/sessions/legacy.history.json",
        &serde_json::to_string(&older).unwrap(),
    );
    let daemon = Daemon::open(&root).unwrap();
    daemon.capture_test_telemetry();
    let model = ScriptedModel::replying("Still here.");
    let mut req = TurnRequest::new("legacy", "Anything else?");
    req.inbound_key = Some("legacy-1".into());
    let report = daemon
        .run_turn_arc(&req, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();
    assert_eq!(report.status, "completed");

    let (text, saved) = saved_history(&root, "legacy");
    assert!(!text.contains("base64"), "{text}");
    assert_eq!(
        media_handles(&saved),
        [format!("session-media:{}", sha256_hex(&PNG))]
    );
    assert_eq!(
        saved[0].text(),
        "Here are two pictures.[image not kept: the bytes are not image/png]"
    );
    let dropped = events(&daemon, "daemon", "session_media_dropped");
    assert!(!dropped.is_empty());
    assert!(
        dropped
            .iter()
            .all(|e| e.level == Level::Warn && e.attrs["session_id"] == "legacy")
    );
}

#[test]
fn control_server_post_message_waits_for_brief_external_sqlite_write_lock() {
    use rusqlite::{Connection, TransactionBehavior};

    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "busy-wait-agent", json!({}));
    write_pulse_habit(&root);
    let clock = Arc::new(ManualClock::new(ms("2026-12-10T08:15:00Z")));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
    // Ensure `state/ouro.db` exists before acquiring an external write lock against it.
    let _ = daemon.arc_store().unwrap();

    let outward = ScriptedModel::replying("Waited cleanly.");
    let lanes = LaneExecutorRegistry::new(Arc::clone(&outward) as Arc<dyn ModelExecutor>);
    let mut server = ControlServer::start_with_lanes(
        Arc::clone(&daemon),
        lanes,
        None,
        ControlConfig {
            write_descriptor: false,
            ..ControlConfig::default()
        },
    )
    .unwrap();

    let db_path = ouro_arc::bundle_db_path(&root);
    let mut external = Connection::open(&db_path).unwrap();
    external.busy_timeout(Duration::from_secs(5)).unwrap();
    let tx = external
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();

    let client = server.client();
    let poster = std::thread::spawn(move || {
        client.post_message("cli", &json!({"message": "Wait for the lock?"}))
    });
    std::thread::sleep(Duration::from_millis(150));
    tx.commit().unwrap();
    drop(external);

    let reply = poster.join().unwrap().unwrap();
    server.shutdown();
    assert_eq!(reply["status"], "completed", "{reply}");
    assert_eq!(reply["text"], "Waited cleanly.");
}
