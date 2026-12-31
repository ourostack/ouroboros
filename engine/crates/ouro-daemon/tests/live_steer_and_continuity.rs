//! Live steering and continuity, end to end through the daemon.
//!
//! Guidance sent to a running turn reaches it before its next model step, whether a sense or
//! the Control API started the turn, and a barge-in stops it; the next turn carries the open
//! promises and the relevant past episodes on its own user message while `system` stays
//! byte-identical.

use ouro_arc::{KIND_EPISODES, KIND_OBLIGATIONS, ScheduledTask, lifecycle_open};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{
    CancelToken, Clock, Effect, ManualClock, Message, ModelError, ModelEvent, ModelExecutor,
    StopReason, SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
    Trust,
};
use ouro_daemon::{
    BackgroundScheduler, ControlConfig, ControlServer, Daemon, DaemonTurnRunner, MemoryTools,
    SchedulerConfig, TurnRequest, build_sense_host, ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_mind::prompt::{TURN_CONTEXT_OPEN, turn_context_of};
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::host::Host;
use ouro_sense_host::identity::BoundSender;
use ouro_sense_host::relay::{Handed, IN_DOUBT, Relayed};
use ouro_sense_host::runner::{
    Beside, Omission, OmissionBatcher, TurnReply, TurnRequest as SenseTurnRequest, TurnRunner,
};
use ouro_sense_host::steer::SteerError;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    AttachmentRef, BargeIn, Capabilities, ClientConfig, DeliveryReceipt, InboundParams, NullSink,
    OutboundParams, RpcError, SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);
/// 2026-12-10T09:00:00Z.
const NOW: u64 = 1_796_893_200_000;
const SAM_PHONE: &str = "+15550100001";
const SAM_CHAT: &str = "chat-sam";
const SAM_SESSION: &str = "imessage:chat-sam";
const PROMISE: &str = "I'll send you the draft tomorrow morning.";

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A synthetic-model bundle in which Sam Rivera, family, writes from an iMessage handle.
fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("steady.ouro");
    write(&root, ".gitignore", "state/\n");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "steady",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        })
        .to_string(),
    );
    write(
        &root,
        "psyche/SOUL.md",
        "Keep promises and remember friends.",
    );
    write(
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

fn control_config() -> ControlConfig {
    ControlConfig {
        bind_addr: "127.0.0.1:0".into(),
        bearer_token: None,
        write_descriptor: false,
        default_lane: LaneName::Outward,
        sense_socket: None,
        sense_socket_id: None,
    }
}

/// Parks each caller until the test lets it go, in arrival order, so a test can act while a
/// turn is provably in the middle of running.
#[derive(Default)]
struct Gate {
    /// Arrivals so far, and how many of them the test has let go.
    state: Mutex<(usize, usize)>,
    cv: Condvar,
    patience: Mutex<Option<Duration>>,
}

impl Gate {
    fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        let me = state.0;
        self.cv.notify_all();
        let patience = self.patience.lock().unwrap().unwrap_or(WAIT);
        let (_state, wait) = self
            .cv
            .wait_timeout_while(state, patience, |s| s.1 < me)
            .unwrap();
        assert!(!wait.timed_out(), "arrival {me} was never let go");
    }

    fn wait_reached(&self, n: usize) {
        let state = self.state.lock().unwrap();
        let (_state, wait) = self
            .cv
            .wait_timeout_while(state, WAIT, |s| s.0 < n)
            .unwrap();
        assert!(
            !wait.timed_out(),
            "fewer than {n} arrivals reached the gate"
        );
    }

    fn release(&self) {
        self.state.lock().unwrap().1 += 1;
        self.cv.notify_all();
    }
}

/// Looks options up (read-only, parked at the gate) and books one (consequential), recording
/// every call that ran.
struct TripTools {
    gate: Arc<Gate>,
    ran: Mutex<Vec<String>>,
}

impl TripTools {
    fn new(gate: &Arc<Gate>) -> Arc<Self> {
        Arc::new(Self {
            gate: Arc::clone(gate),
            ran: Mutex::default(),
        })
    }

    fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().clone()
    }
}

impl ToolExecutor for TripTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("lookup", "find options", json!({"type": "object"})),
            ToolDescriptor::new("book", "book an option", json!({"type": "object"}))
                .with_effect(Effect::Consequential, false)
                .in_chat(),
        ]
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        if call.name == "lookup" {
            self.gate.pass();
        }
        self.ran.lock().unwrap().push(call.name.clone());
        ToolOutcome::ok(format!("{} done", call.name))
    }
}

/// What the sender wrote in `message`: its text without the harness's turn-context block.
fn own_words(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ouro_core::ContentBlock::Text { text, .. } if !text.starts_with(TURN_CONTEXT_OPEN) => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first step looks options up and books one; every later step answers with the last
/// words it was given.
fn trip_model() -> Arc<ScriptedModel> {
    Arc::new(ScriptedModel::new(Box::new(|req, call| {
        Ok(if call == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("t1", "lookup", json!({}))),
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("t2", "book", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            let heard = req.messages.last().map(own_words).unwrap_or_default();
            vec![
                ModelEvent::TextDelta(format!("re-planned with: {heard}")),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        })
    })))
}

/// `component`'s events called `name`, in order.
fn events(daemon: &Daemon, component: &str, name: &str) -> Vec<TelemetryEvent> {
    daemon
        .telemetry()
        .into_iter()
        .filter(|e| e.component == component && e.name == name)
        .collect()
}

fn engine_saw(daemon: &Daemon, name: &str) -> bool {
    !events(daemon, "engine", name).is_empty()
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The plugin's side: every message the host delivered, as `(conversation_id, text)`.
#[derive(Default)]
struct Outbox {
    sent: Mutex<Vec<(String, String)>>,
    params: Mutex<Vec<OutboundParams>>,
    refusal: Mutex<Option<RpcError>>,
    lost_ack: Mutex<Option<RpcError>>,
    during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    arrived: Condvar,
}

impl Outbox {
    fn sent(&self) -> Vec<(String, String)> {
        self.sent.lock().unwrap().clone()
    }

    fn wait_for(&self, count: usize) -> Vec<(String, String)> {
        let sent = self.sent.lock().unwrap();
        let (sent, waited) = self
            .arrived
            .wait_timeout_while(sent, WAIT, |sent| sent.len() < count)
            .unwrap();
        assert!(
            !waited.timed_out(),
            "waited for {count} deliveries, got {sent:?}"
        );
        sent.clone()
    }
}

impl SenseHandler for Outbox {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.params.lock().unwrap().push(params.clone());
        let during = self.during.lock().unwrap().take();
        if let Some(during) = during {
            during();
        }
        if let Some(error) = self.refusal.lock().unwrap().take() {
            return Err(error);
        }
        let mut sent = self.sent.lock().unwrap();
        sent.push((params.conversation_id, params.text));
        let external_message_id = format!("imsg-{}", sent.len());
        self.arrived.notify_all();
        let receipt = DeliveryReceipt {
            external_message_id,
            delivered_at: 1_000,
            other_message_ids: vec![],
        };
        if let Some(error) = self.lost_ack.lock().unwrap().take() {
            return Err(error);
        }
        Ok(receipt)
    }
}

/// Connects a plugin for `imessage` to `host` over an in-memory connection.
fn connect(host: &Host, token: &str, outbox: Arc<Outbox>) -> SenseClient {
    connect_transport(host, token, outbox, "imessage")
}

fn connect_transport(
    host: &Host,
    token: &str,
    outbox: Arc<Outbox>,
    transport: &str,
) -> SenseClient {
    let host = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let plugin = SenseClient::start(
        ClientConfig::new(
            transport,
            token,
            Capabilities {
                typing: true,
                ..Capabilities::default()
            },
        ),
        Arc::new(connector),
        outbox,
        Arc::new(NullSink),
    );
    assert!(plugin.wait_connected(WAIT));
    plugin
}

/// A daemon whose sense host has an iMessage plugin connected, with the trip tools and the trip
/// model: Sam's messages run through `DaemonTurnRunner`.
struct SenseWorld {
    dir: tempfile::TempDir,
    daemon: Arc<Daemon>,
    host: Host,
    model: Arc<ScriptedModel>,
    gate: Arc<Gate>,
    tools: Arc<TripTools>,
    plugin: Option<SenseClient>,
    outbox: Arc<Outbox>,
}

impl SenseWorld {
    fn new() -> Self {
        Self::with(trip_model(), Arc::new(SystemClock))
    }

    fn with(model: Arc<ScriptedModel>, clock: Arc<dyn Clock>) -> Self {
        Self::with_transport(model, clock, "imessage")
    }

    fn with_transport(model: Arc<ScriptedModel>, clock: Arc<dyn Clock>, transport: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        if transport == "teams" {
            write(
                &root,
                "agent.json",
                &json!({
                    "name":"steady",
                    "outward":{"provider":"synthetic","model":"synthetic-1"},
                    "inner":{"provider":"synthetic","model":"synthetic-1"},
                    "senses":{"cli":{"enabled":true},"teams":{"enabled":true}}
                })
                .to_string(),
            );
            write(
                &root,
                "friends/friend-sam.json",
                &json!({
                    "id":"friend-sam","name":"Sam Rivera","trustLevel":"family",
                    "externalIds":[{"provider":"teams","externalId":SAM_PHONE}]
                })
                .to_string(),
            );
        }
        let gate = Arc::new(Gate::default());
        let tools = TripTools::new(&gate);
        let daemon = Daemon::open(&root).unwrap().with_clock(clock);
        daemon.capture_test_telemetry();
        let daemon = Arc::new(daemon.with_extra_tools(tools.clone()));
        let host = build_sense_host(
            Arc::clone(&daemon),
            model.clone(),
            LaneName::Outward,
            vec![],
        )
        .unwrap();
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, transport).unwrap();
        let outbox = Arc::new(Outbox::default());
        let plugin = connect_transport(&host, &token, Arc::clone(&outbox), transport);
        Self {
            dir,
            daemon,
            host,
            model,
            gate,
            tools,
            plugin: Some(plugin),
            outbox,
        }
    }

    fn plugin(&self) -> &SenseClient {
        self.plugin.as_ref().unwrap()
    }

    /// Sam writes `text`; returns once the host accepted it.
    fn sam_writes(&self, key: &str, text: &str) {
        self.sam_sends(key, text, Vec::new());
    }

    fn sam_sends(&self, key: &str, text: &str, attachments: Vec<AttachmentRef>) {
        self.send_to(SAM_CHAT, key, text, attachments);
    }

    fn send_to(&self, chat: &str, key: &str, text: &str, attachments: Vec<AttachmentRef>) {
        self.send_to_in_thread(chat, key, text, attachments, None);
    }

    fn send_to_in_thread(
        &self,
        chat: &str,
        key: &str,
        text: &str,
        attachments: Vec<AttachmentRef>,
        thread: Option<&str>,
    ) {
        let ack = self
            .plugin()
            .send_inbound(&InboundParams {
                idempotency_key: key.into(),
                transport: "imessage".into(),
                conversation_id: chat.into(),
                thread_id: thread.map(str::to_string),
                sender_external_id: SAM_PHONE.into(),
                sent_at: 0,
                content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: text.into() }],
                attachments,
                transport_meta: Value::Null,
            })
            .unwrap();
        assert!(ack.accepted && !ack.duplicate, "{ack:?}");
    }

    fn steer(&self, guidance: &str) -> Result<String, SteerError> {
        self.daemon
            .steer_turn(Some(&self.host), SAM_SESSION, guidance)
            .map(|receipt| receipt.session_id)
    }
}

impl Drop for SenseWorld {
    fn drop(&mut self) {
        if let Some(plugin) = self.plugin.take() {
            plugin.shutdown();
        }
    }
}

#[cfg(windows)]
#[test]
fn windows_reconnecting_sense_waits_before_attempt_two_without_holding_another_chat() {
    reconnect_while_held(false, false);
}

#[cfg(windows)]
#[test]
fn windows_disconnect_during_wait_preserves_the_final_attempt() {
    reconnect_while_held(true, false);
}

#[cfg(windows)]
#[test]
fn windows_early_reconnect_before_control_start_keeps_the_replay() {
    reconnect_while_held(false, true);
}

#[cfg(windows)]
fn reconnect_while_held(disconnect: bool, early: bool) {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let store = daemon.arc_store().unwrap();
    let message = |id: &str, chat: &str| InboundParams {
        idempotency_key: id.into(),
        transport: "imessage".into(),
        conversation_id: chat.into(),
        thread_id: None,
        sender_external_id: SAM_PHONE.into(),
        sent_at: 0,
        content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: id.into() }],
        attachments: Vec::new(),
        transport_meta: Value::Null,
    };
    let key = "imessage:imessage:held";
    let now = daemon.clock().now_ms();
    store.record_inbound(&ouro_arc::InboundEvent {
        transport:"imessage", idempotency_key:key,
        payload:&json!({"sense_id":"imessage","params":message("held", SAM_CHAT),"key":key,"bound_approval":null}),
    },now).unwrap();
    store.begin_turn(key, 3, now).unwrap();
    if disconnect {
        store.fail_turn(key, "earlier attempt", 3).unwrap();
        store.begin_turn(key, 3, now).unwrap();
    }
    let attempts = if disconnect { 2 } else { 1 };
    let path = "state/foreground-jobs/held.job";
    write(
        &root,
        path,
        &format!(
            "{}\nobserving\n",
            json!({"session":SAM_SESSION,"invocation":"held"})
        ),
    );
    if early {
        daemon.observe_commands().unwrap();
    } else {
        assert!(daemon.interrupted_turns().unwrap().is_empty());
    }
    let host = build_sense_host(
        daemon.clone(),
        Arc::new(ouro_daemon::SyntheticModel),
        LaneName::Outward,
        vec![],
    )
    .unwrap();
    let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
    let outbox = Arc::new(Outbox::default());
    let plugin = connect(&host, &token, outbox.clone());
    wait_for("held turn queued", || {
        host.active_turns_snapshot()
            .iter()
            .any(|t| t.session_id == SAM_SESSION)
    });
    plugin.send_inbound(&message("fresh", "unrelated")).unwrap();
    assert_eq!(outbox.wait_for(1)[0].0, "unrelated");
    let _server = early.then(|| {
        ControlServer::start(
            daemon.clone(),
            Arc::new(ouro_daemon::SyntheticModel),
            Some(host.clone()),
            control_config(),
        )
        .unwrap()
    });
    assert_eq!(store.turn_attempt(key).unwrap().unwrap().attempts, attempts);
    if disconnect {
        plugin.stop();
        wait_for("sense disconnect", || !host.is_connected("imessage"));
    }
    std::fs::OpenOptions::new()
        .append(true)
        .open(root.join(path))
        .unwrap()
        .write_all(b"exited\n")
        .unwrap();
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    assert!(host.wait_idle(WAIT));
    let plugin = if disconnect {
        assert_eq!(store.turn_attempt(key).unwrap().unwrap().attempts, attempts);
        plugin.shutdown();
        let reconnected = connect(&host, &token, outbox.clone());
        assert!(host.wait_idle(WAIT));
        reconnected
    } else {
        plugin
    };
    assert_eq!(
        store.turn_attempt(key).unwrap().unwrap().attempts,
        attempts + 1
    );
    assert_eq!(outbox.sent().len(), 2);
    assert_eq!(outbox.sent()[1].0, SAM_CHAT);
    plugin.shutdown();
    host.shutdown();
}

#[test]
fn a_steer_reaches_a_sense_turn_before_its_next_step() {
    let w = SenseWorld::new();
    w.sam_writes("k1", "find a table for tonight and book it");
    // The turn is in its first step: the lookup is running and the booking is next.
    w.gate.wait_reached(1);
    let running = w.daemon.active_turns(Some(&w.host));
    assert_eq!(running.len(), 1, "{running:?}");
    assert_eq!(running[0].transport, "imessage");
    assert_eq!(running[0].session_id, SAM_SESSION);
    assert!(running[0].steerable, "{running:?}");

    assert_eq!(
        w.steer("just compare prices, don't book"),
        Ok(SAM_SESSION.to_string())
    );
    assert_eq!(
        w.model.call_count(),
        1,
        "the turn is still on its first step"
    );

    w.gate.release();
    // The model saw the guidance in its next step, under the line saying how long Sam has
    // waited, and the booking it had planned never ran.
    let sent = w.outbox.wait_for(1);
    let [(chat, text)] = sent.as_slice() else {
        panic!("one delivery expected, got {sent:?}");
    };
    assert_eq!(chat, SAM_CHAT);
    // The wait is real time, so a slow machine may count a second or more.
    let (seconds, rest) = text
        .strip_prefix("re-planned with: [Sam Rivera has waited ")
        .and_then(|after| after.split_once(" s for your reply; "))
        .unwrap_or_else(|| panic!("no waiting line in {text:?}"));
    assert!(seconds.parse::<u64>().is_ok(), "{text:?}");
    assert_eq!(
        rest,
        "you have not written to them yet this turn.]\njust compare prices, don't book"
    );
    assert_eq!(w.model.call_count(), 2);
    assert_eq!(w.tools.ran(), vec!["lookup".to_string()]);
    assert!(engine_saw(&w.daemon, "turn_steered"));
    assert!(engine_saw(&w.daemon, "tool_calls_preempted"));
    assert!(w.host.wait_idle(WAIT));
    assert!(events(&w.daemon, "sense_host", "steer_undelivered").is_empty());

    // Once the turn is done there is nothing to steer.
    assert!(w.daemon.active_turns(Some(&w.host)).is_empty());
    assert_eq!(
        w.steer("and a window seat"),
        Err(SteerError::NotSteerable(SAM_SESSION.into()))
    );
}

/// Steers Sam's turn, which is about to book, with `note` from a background session.
fn booking_while_tapped(mut note: Value) -> (Vec<String>, String, String) {
    note["session"] = json!(SAM_SESSION);
    booking_while("steer_session", note)
}

/// Has a background session call `tool` while Sam's turn is about to book. Returns what that
/// turn's tools ran, what it read next and what the background session's tool answered.
fn booking_while(tool: &'static str, input: Value) -> (Vec<String>, String, String) {
    let w = SenseWorld::new();
    w.sam_writes("k1", "find a table for tonight and book it");
    w.gate.wait_reached(1);
    let background = ScriptedModel::new(Box::new(move |_, step| {
        let say = |text: &str| ModelEvent::TextDelta(text.into());
        Ok(if step == 0 {
            let tap = ouro_core::ContentBlock::tool_use("tap", tool, input.clone());
            vec![
                ModelEvent::Block(tap),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![say("told"), ModelEvent::Stop(StopReason::EndTurn)]
        })
    }));
    let mut req = TurnRequest::new("scheduled:build", "the build finished");
    req.trust = Trust::Family;
    let report = w.daemon.run_turn(&req, &background).unwrap();
    assert_eq!(report.status, "completed");
    let told = serde_json::to_string(&background.requests()[1].messages).unwrap();
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let read = own_words(w.model.requests()[1].messages.last().unwrap());
    (w.tools.ran(), read, told)
}

#[test]
fn news_from_a_background_session_lets_a_chats_turn_finish_what_it_decided() {
    let (ran, read, told) = booking_while_tapped(json!({"guidance": "the build finished"}));
    assert_eq!(ran, ["lookup", "book"]);
    assert!(read.contains("the build finished"), "{read}");
    assert!(
        told.contains("after the calls it has already decided on"),
        "{told}"
    );
}

#[test]
fn a_message_another_session_sent_the_chat_lets_its_turn_finish_what_it_decided() {
    let text = "The build finished.";
    let sent = json!({"sense": "imessage", "conversation_id": SAM_CHAT, "text": text});
    let (ran, read, _) = booking_while("send_message", sent);
    assert_eq!(ran, ["lookup", "book"]);
    assert!(read.contains(text), "{read}");
}

#[test]
fn a_persons_words_passed_on_by_another_session_count_as_theirs() {
    let words = json!({"guidance": "\"not tonight after all\"", "said_by": "Sam"});
    let (ran, read, told) = booking_while_tapped(words);
    assert_eq!(ran, ["lookup"]);
    assert!(
        read.contains("Sam said: \"not tonight after all\""),
        "{read}"
    );
    assert!(told.contains("instead of any call to act"), "{told}");
}

#[test]
fn a_session_can_say_its_own_note_is_urgent() {
    let note = json!({"guidance": "that place has closed", "urgent": true});
    let (ran, read, _) = booking_while_tapped(note);
    assert_eq!(ran, ["lookup"]);
    assert!(read.contains("that place has closed"), "{read}");
}

#[test]
fn a_photo_reaches_a_sense_turn_as_a_picture_and_is_saved_by_handle() {
    let w = SenseWorld::new();
    w.sam_writes("k1", "find a table for tonight and book it");
    w.gate.wait_reached(1);
    let staging = w.dir.path().join("steady.ouro/state/senses/staging");
    std::fs::create_dir_all(&staging).unwrap();
    let path = staging.join("menu.png");
    let png = b"\x89PNG\r\n\x1a\npixels";
    std::fs::write(&path, png).unwrap();
    let menu = AttachmentRef {
        handle: "attachment:imessage:menu".into(),
        mime: "image/png".into(),
        bytes: png.len() as u64,
        name: Some("menu.png".into()),
        path: Some(path.to_string_lossy().into()),
    };
    w.sam_sends("k2", "this place", vec![menu]);
    w.sam_writes("k3", "is it any good?");
    wait_for("the photo and its text", || {
        let steered = events(&w.daemon, "sense_host", "turn_steered");
        steered
            .iter()
            .filter_map(|e| e.attrs["count"].as_u64())
            .sum::<u64>()
            == 2
    });
    w.gate.release();
    let sent = w.outbox.wait_for(1);
    assert!(w.host.wait_idle(WAIT));
    let at = |what: &str| sent[0].1.find(what).unwrap_or_else(|| panic!("{sent:?}"));
    assert!(at("this place") < at("menu.png") && at("menu.png") < at("is it any good?"));

    let requests = w.model.requests();
    let blocks = &requests[1].messages.last().unwrap().content;
    let pictures = blocks.iter().filter(|b| {
        matches!(b, ouro_core::ContentBlock::Media { handle, .. } if handle.starts_with("data:image/png;base64,"))
    });
    assert_eq!(pictures.count(), 1, "{blocks:?}");
    let saved = std::fs::read_dir(w.dir.path().join("steady.ouro/state/sessions")).unwrap();
    let saved: String = saved
        .filter_map(|file| std::fs::read_to_string(file.unwrap().path()).ok())
        .collect();
    assert!(saved.contains("session-media:") && !saved.contains(";base64,"));
    assert_eq!(w.tools.ran(), vec!["lookup".to_string()]);
}

#[test]
fn a_barge_in_stops_a_sense_turn_and_the_next_message_starts_fresh() {
    let w = SenseWorld::new();
    w.sam_writes("k1", "find a table for tonight and book it");
    w.gate.wait_reached(1);
    w.steer("just compare prices, don't book").unwrap();

    // Sam talks over the agent: the turn is cancelled at once and takes no more guidance.
    w.plugin()
        .send_barge_in(&BargeIn {
            transport: "imessage".into(),
            call_id: SAM_CHAT.into(),
        })
        .unwrap();
    wait_for("the barge-in", || {
        !events(&w.daemon, "sense_host", "turn_barged_in").is_empty()
    });
    assert_eq!(
        events(&w.daemon, "sense_host", "turn_barged_in")[0].attrs["cancelled"],
        json!(true)
    );
    assert_eq!(
        w.steer("outside, please"),
        Err(SteerError::NotSteerable(SAM_SESSION.into()))
    );

    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    // The talked-over turn stopped before its next step: no booking, no second model call and
    // no reply, and the guidance it never saw is reported rather than run.
    assert_eq!(w.tools.ran(), vec!["lookup".to_string()]);
    assert_eq!(w.model.call_count(), 1);
    assert!(w.outbox.sent().is_empty(), "{:?}", w.outbox.sent());
    let undelivered = events(&w.daemon, "sense_host", "steer_undelivered");
    assert_eq!(undelivered.len(), 1);
    assert_eq!(undelivered[0].attrs["count"], json!(1));

    // The next message runs as a fresh turn of its own.
    w.sam_writes("k2", "actually, sushi");
    assert_eq!(
        w.outbox.wait_for(1),
        vec![(
            SAM_CHAT.to_string(),
            "re-planned with: actually, sushi".to_string()
        )]
    );
}

#[test]
fn a_control_api_turn_is_listed_in_status_and_steered_through_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let gate = Arc::new(Gate::default());
    let tools = TripTools::new(&gate);
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_extra_tools(tools.clone()));
    daemon.capture_test_telemetry();
    let model = trip_model();
    let mut server =
        ControlServer::start(Arc::clone(&daemon), model.clone(), None, control_config()).unwrap();
    let client = server.client();

    let turn = {
        let client = server.client();
        std::thread::spawn(move || {
            client.post_message(
                "planning",
                &json!({"message": "find a table for tonight and book it", "trust": "family"}),
            )
        })
    };
    gate.wait_reached(1);

    let status = client.status().unwrap();
    let running = status["active_turns"].as_array().unwrap();
    assert_eq!(running.len(), 1, "{status}");
    assert_eq!(running[0]["session_id"], "planning");
    assert_eq!(running[0]["transport"], "cli");
    assert_eq!(running[0]["attempt"], 1);
    assert_eq!(running[0]["steerable"], true);

    // Blank guidance, and guidance for a session with no running turn, are refused and say why.
    let (code, blank) = client
        .post("/v1/turns/planning/steer", &json!({"text": "  "}))
        .unwrap();
    assert_eq!(code, 400, "{blank}");
    assert_eq!(blank["error"]["code"], "missing_text");
    let (code, idle) = client
        .post("/v1/turns/elsewhere/steer", &json!({"text": "hello"}))
        .unwrap();
    assert_eq!(code, 409, "{idle}");
    assert_eq!(idle["error"]["code"], "not_steerable");
    assert!(
        idle["error"]["message"]
            .as_str()
            .unwrap()
            .contains("send it as a message instead"),
        "{idle}"
    );

    let queued = client
        .steer_turn("planning", "just compare prices, don't book")
        .unwrap();
    assert_eq!(queued["ok"], true, "{queued}");
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["session"], "planning");
    assert_eq!(model.call_count(), 1, "the turn is still on its first step");

    gate.release();
    let report = turn.join().unwrap().unwrap();
    assert_eq!(report["status"], "completed", "{report}");
    assert_eq!(
        report["text"],
        "re-planned with: just compare prices, don't book"
    );
    assert_eq!(report["undelivered_guidance"], 0);
    assert_eq!(tools.ran(), vec!["lookup".to_string()]);
    assert!(engine_saw(&daemon, "turn_steered"));
    assert!(engine_saw(&daemon, "tool_calls_preempted"));
    let steered = events(&daemon, "daemon", "turn_steered");
    assert_eq!(steered.len(), 1);
    assert_eq!(steered[0].attrs["session_id"], json!("planning"));
    assert_eq!(steered[0].attrs["transport"], json!("cli"));

    // Once the turn is done it is no longer listed, and guidance for it is refused.
    assert_eq!(client.status().unwrap()["active_turns"], json!([]));
    let late = client
        .steer_turn("planning", "and a window seat")
        .unwrap_err();
    assert!(late.starts_with("HTTP 409"), "{late}");
    server.shutdown();
}

#[test]
fn guidance_a_daemon_turn_never_saw_is_counted_in_its_report() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let gate = Arc::new(Gate::default());
    let g = Arc::clone(&gate);
    // The turn's only step parks in the model and then answers, so guidance sent meanwhile
    // arrives after its last step.
    let model = Arc::new(ScriptedModel::new(Box::new(move |_, _| {
        g.pass();
        Ok(vec![
            ModelEvent::TextDelta("Here are three options.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    })));
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    daemon.capture_test_telemetry();
    let turn = {
        let daemon = Arc::clone(&daemon);
        let executor: Arc<dyn ModelExecutor> = model.clone();
        std::thread::spawn(move || {
            let mut req = TurnRequest::new("cli:owner", "list dinner options");
            req.trust = Trust::Family;
            daemon.run_turn_arc(&req, executor)
        })
    };
    gate.wait_reached(1);
    let running = daemon.active_turns(None);
    assert_eq!(running.len(), 1, "{running:?}");
    assert_eq!(running[0].transport, "cli");
    assert_eq!(running[0].session_id, "cli:owner");
    assert_eq!(running[0].attempt, Some(1));
    assert!(running[0].steerable);
    assert_eq!(
        daemon
            .steer_turn(None, "cli:owner", "only places with outdoor seating")
            .map(|r| r.session_id),
        Ok("cli:owner".to_string())
    );

    gate.release();
    let report = turn.join().unwrap().unwrap();
    assert_eq!(report.status, "completed");
    assert_eq!(report.undelivered_guidance, 1);
    assert_eq!(report.to_json()["undelivered_guidance"], 1);
    let warned = events(&daemon, "daemon", "steer_undelivered");
    assert_eq!(warned.len(), 1);
    assert!(matches!(warned[0].level, Level::Warn));
    assert_eq!(warned[0].attrs["session_id"], json!("cli:owner"));
    assert_eq!(warned[0].attrs["count"], json!(1));
    assert!(daemon.active_turns(None).is_empty());
    let saved = daemon.read_conversation("cli:owner").unwrap().to_string();
    assert!(!saved.contains("outdoor seating"), "{saved}");
}

/// `text` in `session` from Sam's handle, as the friend `friend_id` or as no friend.
fn from_sam(session: &str, friend_id: Option<&str>, text: &str) -> SenseTurnRequest {
    SenseTurnRequest {
        session_id: session.into(),
        text: text.into(),
        sender: BoundSender {
            transport: "imessage".into(),
            external_id: SAM_PHONE.into(),
            friend_id: friend_id.map(Into::into),
            display_name: Some("Sam Rivera".into()),
            friend_trust: Trust::Family,
            ceiling: Trust::Family,
            effective: Trust::Family,
        },
        attempt: 1,
        cancel: CancelToken::new(),
        media: Vec::new(),
        group: None,
        reply_to: None,
        clean_context: false,
        inbound_key: None,
    }
}

/// Sam's iMessage conversation run through `DaemonTurnRunner` on a manual clock, with a model
/// that answers each turn with the next scripted reply.
struct Conversation {
    _dir: tempfile::TempDir,
    root: PathBuf,
    clock: Arc<ManualClock>,
    daemon: Arc<Daemon>,
    model: Arc<ScriptedModel>,
    runner: DaemonTurnRunner,
}

impl Conversation {
    fn new(replies: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let clock = Arc::new(ManualClock::new(NOW));
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_clock(Arc::clone(&clock) as Arc<dyn Clock>),
        );
        let replies: Vec<String> = replies.iter().map(ToString::to_string).collect();
        let model = Arc::new(ScriptedModel::new(Box::new(move |_, call| {
            let reply = replies
                .get(call)
                .unwrap_or_else(|| panic!("no reply scripted for model call {call}"));
            Ok(vec![
                ModelEvent::TextDelta(reply.clone()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        })));
        let runner = DaemonTurnRunner::new(Arc::clone(&daemon), model.clone(), LaneName::Outward);
        Self {
            _dir: dir,
            root,
            clock,
            daemon,
            model,
            runner,
        }
    }

    /// Sam writes `text` a minute after the last message; returns the agent's reply.
    fn sam_says(&self, text: &str) -> String {
        self.says(SAM_SESSION, Some("friend-sam"), text)
    }

    /// Someone writes `text` in `session` a minute after the last message, as the friend
    /// `friend_id` or as no friend; returns the agent's reply.
    fn says(&self, session: &str, friend_id: Option<&str>, text: &str) -> String {
        self.clock.advance(60_000);
        let reply = self
            .runner
            .run(&from_sam(session, friend_id, text), &mut |_| {});
        let TurnReply::Text(reply) = reply else {
            panic!("Sam got no reply to {text:?}");
        };
        reply
    }

    /// Runs `track_promise` with `input` in Sam's session.
    fn track(&self, input: Value) -> Value {
        self.clock.advance(1_000);
        let tools = MemoryTools::new(
            self.root.clone(),
            Arc::new(self.daemon.arc_store().unwrap()),
            Arc::clone(&self.clock) as Arc<dyn Clock>,
            Arc::new(SecretRedactor::new()),
        );
        let outcome = tools.execute(
            &ToolCall {
                id: "call-track".into(),
                name: "track_promise".into(),
                input,
            },
            &ToolContext {
                bundle_id: "agent".into(),
                session_id: SAM_SESSION.into(),
                trust: Trust::Family,
                approved: false,
                subagent_depth: 0,
                action_key: None,
            },
        );
        assert!(!outcome.is_error, "{}", outcome.content);
        serde_json::from_str(&outcome.content).unwrap()
    }

    /// The ids of the open obligations owed to Sam.
    fn open_for_sam(&self) -> Vec<String> {
        self.daemon
            .arc_store()
            .unwrap()
            .list(KIND_OBLIGATIONS)
            .unwrap()
            .into_iter()
            .filter(|r| {
                lifecycle_open(KIND_OBLIGATIONS, &r.body) == Some(true)
                    && r.body["origin"]["friendId"] == "friend-sam"
            })
            .map(|r| r.id)
            .collect()
    }

    /// The turn context the model was shown with the person's message on model call `call`.
    fn turn_context(&self, call: usize) -> String {
        let requests = self.model.requests();
        let shown = requests[call].messages.last().unwrap();
        turn_context_of(shown)
            .unwrap_or_else(|| panic!("model call {call} carried no turn context"))
            .to_string()
    }
}

#[test]
fn the_next_turn_carries_the_tracked_promise_and_no_episode_while_system_stays_fixed() {
    let decided = format!("We decided to use the March numbers because they are final. {PROMISE}");
    let c = Conversation::new(&[&decided, "On track: the draft goes out tomorrow morning."]);
    c.sam_says("Can you draft the quarterly report for the board?");
    // Nothing is remembered yet: the turn says who Sam is and carries no items or episodes.
    let first = c.turn_context(0);
    assert!(
        first.contains("friend_context: Sam Rivera [friend:friend-sam]"),
        "{first}"
    );
    assert!(!first.contains("episodes:"), "{first}");

    // The agent remembers what was decided, as its own episode.
    let store = c.daemon.arc_store().unwrap();
    let episode = &"ep-march-numbers".to_string();
    store
        .put_record(
            KIND_EPISODES,
            episode,
            &json!({
                "id": episode,
                "timestamp": "2026-12-10T09:01:00Z",
                "kind": "turning_point",
                "summary": "Sam and the agent decided the quarterly report uses the March numbers",
                "whyItMattered": "the board draft depends on it",
                "salience": "high",
                "friendIds": ["friend-sam"],
            }),
        )
        .unwrap();
    // The agent tracks the promise it means to keep; it is due tomorrow, so the turn shows it.
    let tracked = c.track(json!({
        "action": "open",
        "friend": "friend-sam",
        "promise": PROMISE,
        "due": "2026-12-11",
    }));
    let promise = &tracked["id"].as_str().unwrap().to_string();
    // An older, hand-written memory of Sam's that has nothing to do with the report.
    store
        .put_record(
            KIND_EPISODES,
            "ep-harbor-coffee",
            &json!({
                "id": "ep-harbor-coffee",
                "timestamp": "2026-12-01T10:00:00Z",
                "kind": "care_event",
                "summary": "Sam and the agent planned a coffee catch-up at the harbor",
                "whyItMattered": "a standing ritual",
                "salience": "medium",
                "friendIds": ["friend-sam"],
            }),
        )
        .unwrap();

    c.sam_says("Quarterly report: any progress?");
    let ctx = c.turn_context(1);
    let at = |needle: &str| {
        ctx.find(needle)
            .unwrap_or_else(|| panic!("missing `{needle}` in:\n{ctx}"))
    };
    // The promise, cited and dated; episodes are recalled on request, never injected.
    let line =
        format!("- promise due 2026-12-11, nothing is set to keep it: {PROMISE} [{promise}]");
    assert!(at("friend_context: Sam Rivera [friend:friend-sam]") < at(&line));
    for injected in ["episodes:", episode.as_str(), "harbor"] {
        assert!(!ctx.contains(injected), "`{injected}` injected:\n{ctx}");
    }

    // `system` is the same bytes on both turns and holds none of it; the first turn goes out
    // again exactly as it was first sent, its own evidence and all.
    let requests = c.model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].system, requests[1].system);
    let system: String = requests[1].system.iter().map(|b| b.text.as_str()).collect();
    for volatile in [
        "friend_context",
        "relevant_episodes",
        promise.as_str(),
        episode.as_str(),
    ] {
        assert!(!system.contains(volatile), "`{volatile}` reached system");
    }
    assert_eq!(
        requests[1].messages[0].text(),
        requests[0].messages[0].text()
    );
}

const TEAMS: &str = "Tell Sam when the Teams sense is live";

/// The 2026-12-18 shape: the agent tracks a promise on purpose, then says it again in passing
/// turn after turn. Only the tracked one is open. With no date it is due in 14 days, and with
/// nothing keeping it the turn shows it once, until it is closed.
#[test]
fn a_tracked_promise_is_the_only_one_and_shows_until_it_is_closed() {
    let c = Conversation::new(&[
        "On it. I'll tell you when the Teams sense is live.",
        "Still wiring it up. I'll tell ya when the Teams sense is live!",
        "Nothing else for now.",
    ]);
    let tracked = c.track(json!({"action": "open", "friend": "friend-sam", "promise": TEAMS}));
    assert_eq!(tracked["due"], "2026-12-24T09:00:01Z", "{tracked}");
    let tracked = tracked["id"].as_str().unwrap().to_string();
    c.sam_says("Can you hook up Teams?");
    c.sam_says("How is Teams going?");

    assert_eq!(c.open_for_sam(), vec![tracked.clone()]);
    c.sam_says("Anything else?");
    let ctx = c.turn_context(2);
    let line = format!("- promise due 2026-12-24, nothing is set to keep it: {TEAMS} [{tracked}]");
    assert_eq!(ctx.matches("- promise ").count(), 1, "{ctx}");
    assert!(ctx.contains(&line), "{ctx}");

    let done = c.track(json!({"action": "close", "outcome": "kept", "id": tracked}));
    assert_eq!(done["was"], Value::Null, "{done}");
    assert!(c.open_for_sam().is_empty());
}

/// A side turn runs while the chat's own is at a tool: it reads that tool and the chat so far, and
/// it holds what changes things only when what they ask is its to do.
#[test]
fn a_side_turn_sees_what_the_busy_one_is_at_and_starts_nothing_that_is_not_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Arc::new(Gate::default());
    let model = Arc::new(ScriptedModel::new(Box::new(|req, _| {
        let heard = req.messages.last().map(own_words).unwrap_or_default();
        Ok(
            if heard.contains("copy the photos") && !heard.contains("the van?") {
                let look =
                    ouro_core::ContentBlock::tool_use("t1", "lookup", json!({"disk": "photos"}));
                vec![
                    ModelEvent::Block(look),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            } else {
                vec![
                    ModelEvent::TextDelta("At 15:40.".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]
            },
        )
    })));
    let trip = TripTools {
        gate: Arc::clone(&gate),
        ran: Mutex::default(),
    };
    let daemon = Daemon::open(bundle(dir.path()))
        .unwrap()
        .with_tools(Box::new(trip));
    let runner = DaemonTurnRunner::new(Arc::new(daemon), model.clone(), LaneName::Outward);
    std::thread::scope(|scope| {
        let busy = scope.spawn(|| {
            let ask = from_sam(SAM_SESSION, Some("friend-sam"), "copy the photos over");
            runner.run(&ask, &mut |_| {})
        });
        gate.wait_reached(1);
        for (takes, tools) in [(false, vec!["lookup"]), (true, vec!["book", "lookup"])] {
            let side = format!("{SAM_SESSION}#side");
            let mut ask = from_sam(&side, Some("friend-sam"), "what time's the van?");
            ask.clean_context = true;
            let beside = Beside {
                chat: SAM_SESSION.into(),
                takes,
            };
            let reply = runner.run_beside(&ask, &beside);
            assert!(matches!(reply, TurnReply::Text(text) if text == "At 15:40."));
            let asked = model.requests().pop().unwrap();
            let heard = asked.messages.last().map(own_words).unwrap_or_default();
            assert!(
                heard.contains(r#"last tool call: lookup {"disk":"photos"}"#),
                "{heard}"
            );
            assert!(heard.contains("copy the photos over"), "{heard}");
            let mut held: Vec<_> = asked.tools.iter().map(|t| t.name.as_str()).collect();
            held.retain(|name| ["book", "lookup"].contains(name));
            held.sort_unstable();
            assert_eq!(held, tools);
        }
        gate.release();
        assert!(matches!(busy.join().unwrap(), TurnReply::Text(_)));
    });
}

#[test]
fn a_side_turn_is_briefed_at_its_own_trust() {
    for (trust, told) in [(Trust::Friend, false), (Trust::Family, true)] {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Gate::default());
        let model = Arc::new(ScriptedModel::new(Box::new(|_, call| {
            Ok(match call {
                0 => vec![
                    ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                        "t1",
                        "lookup",
                        json!({"disk": "photos"}),
                    )),
                    ModelEvent::Stop(StopReason::ToolUse),
                ],
                _ => says("Soon."),
            })
        })));
        let trip = TripTools {
            gate: Arc::clone(&gate),
            ran: Mutex::default(),
        };
        let daemon = Daemon::open(bundle(dir.path()))
            .unwrap()
            .with_tools(Box::new(trip));
        let runner = DaemonTurnRunner::new(Arc::new(daemon), model.clone(), LaneName::Outward);
        std::thread::scope(|scope| {
            let busy = scope.spawn(|| {
                let ask = from_sam(SAM_SESSION, Some("friend-sam"), "copy the photos over");
                runner.run(&ask, &mut |_| {})
            });
            gate.wait_reached(1);
            let side = format!("{SAM_SESSION}#side");
            let mut ask = from_sam(&side, None, "what time's the van?");
            ask.clean_context = true;
            (ask.sender.friend_trust, ask.sender.effective) = (trust, trust);
            let beside = Beside {
                chat: SAM_SESSION.into(),
                takes: false,
            };
            runner.run_beside(&ask, &beside);
            let asked = model.requests().pop().unwrap();
            let heard = asked.messages.last().map(own_words).unwrap_or_default();
            assert!(heard.contains("copy the photos over"), "{heard}");
            assert_eq!(heard.contains("last tool call"), told, "{heard}");
            assert_eq!(heard.contains(r#"{"disk""#), told, "{heard}");
            gate.release();
            busy.join().unwrap();
        });
    }
}

/// Sam's chat, busy with a lookup when he asks for a booking, which its side turn makes before it
/// takes `then`. The chat's own turns book whatever they are asked to, unless they are told of a
/// booking.
fn after_a_side_turn_books(
    then: impl Fn() -> Result<Vec<ModelEvent>, ModelError> + Send + Sync + 'static,
) -> (SenseWorld, String) {
    let clock = Arc::new(ManualClock::new(NOW));
    let calls = |name: &str| {
        vec![
            ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                name,
                name,
                json!({"table": "for two"}),
            )),
            ModelEvent::Stop(StopReason::ToolUse),
        ]
    };
    let model = ScriptedModel::new(Box::new(move |req, call| {
        let beside = |m: &Message| own_words(m).contains("answering beside yourself");
        let read: Vec<String> = req.messages.iter().map(own_words).collect();
        let read = read.join("\n");
        match req.messages.iter().any(beside) {
            true if req.messages.last().is_some_and(beside) => Ok(calls("book")),
            true => then(),
            false if call == 0 => Ok(calls("lookup")),
            false if read.contains("and book it") && !read.contains("book {") => Ok(calls("book")),
            false => Ok(vec![
                ModelEvent::TextDelta("NO_REPLY".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]),
        }
    }));
    let w = SenseWorld::with(Arc::new(model), clock.clone());
    w.sam_writes("k1", "find somewhere to eat");
    w.gate.wait_reached(1);
    clock.advance(1_000);
    w.host
        .send_proactive("imessage", SAM_CHAT, "Looking now.", "w1")
        .unwrap();
    clock.advance(1_000);
    w.sam_writes("k2", "and book it for two");
    clock.advance(46_000);
    wait_for("the side turn's end", || {
        events(&w.daemon, "sense_host", "side_turn").len() == 1
    });
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let asked = w.model.requests().pop().unwrap();
    let read: Vec<String> = asked.messages.iter().map(own_words).collect();
    (w, read.join("\n"))
}

/// A side turn books something and then its model fails. The busy turn takes the message back, and
/// knows of the booking before it could book again.
#[test]
fn a_busy_turn_is_told_what_its_failed_side_turn_already_did() {
    let (w, read) = after_a_side_turn_books(|| Err(ModelError::Refused("it breaks here".into())));
    assert!(read.contains("and book it for two"), "{read}");
    assert!(read.contains(r#"book {"table":"for two"}"#), "{read}");
    assert_eq!(w.tools.ran(), ["book", "lookup"]);
}

/// The side turn did all he asked and said so: his message comes back with that, and nothing is
/// booked or said again.
#[test]
fn what_a_side_turn_finished_is_not_done_again() {
    let (w, read) = after_a_side_turn_books(|| Ok(says("Booked for two.")));
    assert!(read.contains(r#"It told them "Booked for two.""#), "{read}");
    assert_eq!(w.tools.ran(), ["book", "lookup"]);
    let got: Vec<String> = w.outbox.sent().into_iter().map(|(_, text)| text).collect();
    assert_eq!(got, ["Looking now.", "Booked for two."]);
}

const TRAIN: &str = "Your train is at 9, from platform 2.";

/// The reminder hands its message to Sam's chat while the lookup is still running.
fn busy_reminder(
    reply: &'static str,
) -> (
    SenseWorld,
    Arc<ManualClock>,
    Arc<ScriptedModel>,
    BackgroundScheduler,
) {
    let clock = Arc::new(ManualClock::new(NOW));
    let chat = ScriptedModel::new(Box::new(move |_, step| {
        Ok(if step == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("t1", "lookup", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            says(reply)
        })
    }));
    let w = SenseWorld::with(Arc::new(chat), clock.clone());
    write(
        w.daemon.bundle().root(),
        "habits/heartbeat.md",
        "---\ncadence: 30m\nstatus: paused\n---\nBeat.\n",
    );
    w.sam_writes("table", "Find a table for tonight.");
    w.gate.wait_reached(1);
    let store = w.daemon.arc_store().unwrap();
    let mut task = store.wake_task("train".into(), "Train".into(), TRAIN.into(), "family", NOW);
    task.target_sense = Some("imessage".into());
    task.target_conversation_id = Some(SAM_CHAT.into());
    store.create_scheduled_task(&task).unwrap();
    let model = Arc::new(ScriptedModel::new(Box::new(|_, step| {
        Ok(if step == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                    "send",
                    "send_message",
                    json!({"sense": "imessage", "conversation_id": SAM_CHAT, "text": TRAIN}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            says("Handed over.")
        })
    })));
    let scheduler =
        BackgroundScheduler::new(w.daemon.clone(), model.clone(), SchedulerConfig::default());
    let first = scheduler.tick();
    assert_eq!(first.tasks_ran, ["train"], "{first:?}");
    assert_eq!(events(&w.daemon, "sense_host", "relay_handed").len(), 1);
    assert!(w.outbox.sent().is_empty());
    (w, clock, model, scheduler)
}

#[test]
fn a_handed_reminder_waits_for_its_words_in_the_busy_chats_reply() {
    let (w, clock, model, scheduler) = busy_reminder(TRAIN);
    let store = w.daemon.arc_store().unwrap();
    let task = || store.get_scheduled_task("train").unwrap().unwrap().body;
    let receipt = || store.latest_habit_receipt("train").unwrap().unwrap();
    w.host
        .send_proactive("imessage", SAM_CHAT, "Still looking.", "unrelated")
        .unwrap();
    clock.advance(360_000);
    let waiting = scheduler.tick();
    w.gate.release();
    assert!(waiting.tasks_ran.is_empty(), "{waiting:?}");
    assert_eq!(task().status, "running");
    assert_eq!(receipt().outcome, "handed");
    assert!(w.host.wait_idle(WAIT));
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(task().status, "completed");
    assert_eq!(receipt().outcome, "completed");
    assert_eq!(store.list_habit_receipts(Some("train")).unwrap().len(), 1);
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(model.requests().len(), 2);
    let texts: Vec<_> = w.outbox.sent().into_iter().map(|(_, text)| text).collect();
    assert_eq!(texts, ["Still looking.", TRAIN]);
}

#[test]
fn a_handed_reminder_left_out_of_the_reply_is_reported_once() {
    let (w, _, _, scheduler) = busy_reminder("There's a table at 8.");
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let store = w.daemon.arc_store().unwrap();
    let report = scheduler.tick();
    assert!(!report.tasks_ran.iter().any(|id| id == "train"));
    assert_eq!(
        store
            .get_scheduled_task("train")
            .unwrap()
            .unwrap()
            .body
            .status,
        "failed"
    );
    let receipt = store.latest_habit_receipt("train").unwrap().unwrap();
    assert_eq!(receipt.outcome, "undelivered");
    assert!(receipt.summary.contains("Not delivered"), "{receipt:?}");
    scheduler.tick();
    assert_eq!(
        events(&w.daemon, "scheduler", "reminder_delivery_failed").len(),
        1
    );
    assert_eq!(
        w.outbox.sent(),
        [(SAM_CHAT.to_owned(), "There's a table at 8.".to_owned())]
    );
}

#[test]
fn a_handed_reminder_outlives_the_daemon_before_its_send() {
    let (mut w, clock, model, scheduler) = busy_reminder("NO_REPLY");
    let store = w.daemon.arc_store().unwrap();
    store.set_flag("paused", true, NOW).unwrap();
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    assert!(w.outbox.sent().is_empty());
    drop(scheduler);
    w.plugin.take().unwrap().shutdown();
    w.daemon.detach_sense_host();
    w.host.shutdown();
    store.set_flag("paused", false, NOW).unwrap();
    let root = w.daemon.bundle().root();
    let daemon = Arc::new(Daemon::open(root).unwrap().with_clock(clock.clone()));
    let scheduler =
        BackgroundScheduler::new(daemon.clone(), model.clone(), SchedulerConfig::default());
    clock.advance(360_000);
    assert!(scheduler.tick().tasks_ran.is_empty());
    let store = daemon.arc_store().unwrap();
    let task = || store.get_scheduled_task("train").unwrap().unwrap().body;
    assert_eq!(task().status, "running");
    let host =
        build_sense_host(daemon.clone(), w.model.clone(), LaneName::Outward, vec![]).unwrap();
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(root, "imessage").unwrap();
    let plugin = connect(&host, &token, w.outbox.clone());
    w.outbox.wait_for(1);
    assert!(host.wait_idle(WAIT));
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert_eq!(task().status, "completed");
    assert_eq!(model.requests().len(), 2);
    assert_eq!(w.outbox.sent(), [(SAM_CHAT.to_owned(), TRAIN.to_owned())]);
    plugin.shutdown();
    daemon.detach_sense_host();
    host.shutdown();
}

/// Sam's chat, busy with a lookup when another session gives it the train line to say. The turn
/// reads the line, then takes `steps`. Returns what Sam got and what the agent is woken with.
fn after_a_handed_train_line(steps: Vec<Vec<ModelEvent>>) -> (Vec<String>, Vec<ScheduledTask>) {
    let model = ScriptedModel::new(Box::new(move |_, call| {
        Ok(match call.checked_sub(1) {
            None => vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("t1", "lookup", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ],
            Some(step) => steps[step].clone(),
        })
    }));
    let w = SenseWorld::with(Arc::new(model), Arc::new(SystemClock));
    w.sam_writes("k1", "find a table for tonight");
    w.gate.wait_reached(1);
    let handed = Handed {
        from: "cli",
        text: TRAIN,
        in_reply_to: None,
        key: "train",
    };
    let relayed = w.host.relay("imessage", SAM_CHAT, &handed, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let asked = w.model.requests().pop().unwrap();
    assert!(
        serde_json::to_string(&asked).unwrap().contains(TRAIN),
        "the turn read it"
    );
    let got = w.outbox.sent().into_iter().map(|(_, text)| text).collect();
    let store = w.daemon.arc_store().unwrap();
    (got, store.list_scheduled_tasks().unwrap())
}

fn says(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta(text.into()),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

fn dispatch_model(call: Value) -> Arc<ScriptedModel> {
    Arc::new(ScriptedModel::new(Box::new(move |req, step| {
        if step == 0 {
            return Ok(vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                    "send-1",
                    "send_message",
                    call.clone(),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]);
        }
        let result = req
            .messages
            .last()
            .unwrap()
            .content
            .iter()
            .find_map(|b| match b {
                ouro_core::ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .expect("the send returned a tool result");
        Ok(says(result))
    })))
}

fn other_session_sends(w: &SenseWorld, reply: Option<&str>, key: &str) -> Value {
    let call = json!({
        "sense": "imessage", "conversation_id": SAM_CHAT,
        "text": TRAIN, "in_reply_to": reply,
    });
    let mut req = TurnRequest::new("cli:dispatch", &format!("/tool send_message {call}"));
    req.trust = Trust::Family;
    req.inbound_key = Some(key.into());
    let report = w.daemon.run_turn_arc(&req, dispatch_model(call)).unwrap();
    assert_eq!(report.status, "completed", "{}", report.text);
    let receipt = &report.text;
    serde_json::from_str(receipt).unwrap_or_else(|e| panic!("{receipt}: {e}"))
}

#[test]
fn an_answer_reaches_an_already_stuck_chat_without_waiting_for_either_turn() {
    for stuck_model in [false, true] {
        for held_side in [false, true] {
            for reply in [None, Some("question-1")] {
                let model_gate = Arc::new(Gate::default());
                let side_gate = Arc::new(Gate::default());
                let (busy, side) = (model_gate.clone(), side_gate.clone());
                let model = ScriptedModel::new(Box::new(move |req, call| {
                    let shown = serde_json::to_string(&req.messages).unwrap();
                    if shown.contains("You are answering beside yourself") {
                        if held_side {
                            side.pass();
                        }
                        return Ok(says("NO_REPLY"));
                    }
                    if call == 0 {
                        if stuck_model {
                            busy.pass();
                        }
                        return Ok(vec![
                            ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                                "lookup-1",
                                "lookup",
                                json!({}),
                            )),
                            ModelEvent::Stop(StopReason::ToolUse),
                        ]);
                    }
                    Ok(says("NO_REPLY"))
                }));
                let clock = Arc::new(ManualClock::new(NOW));
                let w = SenseWorld::with(Arc::new(model), clock.clone());
                w.sam_writes("question-1", "find a table");
                if stuck_model {
                    model_gate.wait_reached(1);
                } else {
                    w.gate.wait_reached(1);
                }
                clock.advance(31_000);
                if held_side {
                    side_gate.wait_reached(1);
                } else {
                    wait_for("the silent side turn's end", || {
                        !events(&w.daemon, "sense_host", "side_turn").is_empty()
                    });
                }
                let began = Instant::now();
                let receipt = other_session_sends(&w, reply, "answer-1");
                assert_eq!(receipt["delivered"], true, "{receipt}");
                assert!(receipt.get("handed").is_none(), "{receipt}");
                assert!(began.elapsed() < WAIT, "the answer waited on the busy turn");
                assert_eq!(w.outbox.sent(), [(SAM_CHAT.into(), TRAIN.into())]);
                let sent = w.outbox.params.lock().unwrap();
                assert_eq!(sent[0].in_reply_to.as_deref(), reply);
                let send_key = sent[0].idempotency_key.clone();
                drop(sent);
                assert!(
                    w.host
                        .store()
                        .turn_attempt(&format!("imessage:imessage:relay:{send_key}"))
                        .unwrap()
                        .is_none()
                );
                let replay = w
                    .host
                    .send_proactive_with_receipt("imessage", SAM_CHAT, reply, TRAIN, &[], &send_key)
                    .unwrap();
                assert!(replay.1, "a retry didn't return the original receipt");
                assert_eq!(w.outbox.sent().len(), 1);
                if held_side {
                    side_gate.release();
                }
                if stuck_model {
                    model_gate.release();
                    w.gate.wait_reached(1);
                }
                w.gate.release();
                assert!(w.host.wait_idle(WAIT));
                assert_eq!(w.outbox.sent(), [(SAM_CHAT.into(), TRAIN.into())]);
                let requests = w.model.requests();
                let resumed = serde_json::to_string(requests.last().unwrap()).unwrap();
                assert!(
                    resumed.contains(TRAIN),
                    "the original turn didn't learn the send: {resumed}"
                );
                assert!(resumed.contains("you sent this"), "{resumed}");
            }
        }
    }
}

#[test]
fn a_failed_answer_to_an_already_stuck_chat_never_claims_delivery() {
    let side_gate = Arc::new(Gate::default());
    let side = side_gate.clone();
    let model = ScriptedModel::new(Box::new(move |req, call| {
        if serde_json::to_string(&req.messages)
            .unwrap()
            .contains("You are answering beside yourself")
        {
            side.pass();
            return Ok(says("NO_REPLY"));
        }
        Ok(if call == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                    "lookup-1",
                    "lookup",
                    json!({}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            says("NO_REPLY")
        })
    }));
    let clock = Arc::new(ManualClock::new(NOW));
    let w = SenseWorld::with(Arc::new(model), clock.clone());
    w.sam_writes("question-1", "find a table");
    w.gate.wait_reached(1);
    clock.advance(31_000);
    side_gate.wait_reached(1);
    *w.outbox.refusal.lock().unwrap() = Some(RpcError::new(
        ouro_sense_sdk::code::TERMINAL,
        "synthetic refusal",
    ));
    let call = json!({"sense":"imessage","conversation_id":SAM_CHAT,"text":TRAIN,"in_reply_to":"question-1"});
    let mut req = TurnRequest::new("cli:dispatch", &format!("/tool send_message {call}"));
    req.trust = Trust::Family;
    req.inbound_key = Some("failed-answer".into());
    let report = w.daemon.run_turn_arc(&req, dispatch_model(call)).unwrap();
    assert!(report.text.contains("synthetic refusal"), "{}", report.text);
    assert!(
        !report.text.contains("\"delivered\":true"),
        "{}",
        report.text
    );
    assert!(w.outbox.sent().is_empty());
    side_gate.release();
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let resumed = serde_json::to_string(w.model.requests().last().unwrap()).unwrap();
    assert!(
        !resumed.contains(TRAIN),
        "a failed send taught success: {resumed}"
    );
}

#[test]
fn completion_racing_an_answer_receipt_does_not_send_the_same_text_twice() {
    let model = ScriptedModel::new(Box::new(move |req, call| {
        if serde_json::to_string(&req.messages)
            .unwrap()
            .contains("You are answering beside yourself")
        {
            return Ok(says("NO_REPLY"));
        }
        Ok(if call == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                    "lookup-1",
                    "lookup",
                    json!({}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            says(TRAIN)
        })
    }));
    let clock = Arc::new(ManualClock::new(NOW));
    let w = SenseWorld::with(Arc::new(model), clock.clone());
    w.sam_writes("question-1", "find a table");
    w.gate.wait_reached(1);
    clock.advance(31_000);
    wait_for("the silent side turn's end", || {
        !events(&w.daemon, "sense_host", "side_turn").is_empty()
    });
    let sending = Arc::new(Gate::default());
    let held = sending.clone();
    *w.outbox.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| other_session_sends(&w, Some("question-1"), "racing-answer"));
        sending.wait_reached(1);
        w.gate.release();
        wait_for("the original answer's duplicate check", || {
            !events(&w.daemon, "sense_host", "answer_waiting_beside").is_empty()
        });
        sending.release();
        assert_eq!(sender.join().unwrap()["delivered"], true);
    });
    assert!(w.host.wait_idle(WAIT));
    assert_eq!(w.outbox.sent(), [(SAM_CHAT.into(), TRAIN.into())]);
    clock.advance(1);
    w.sam_writes("later", "anything else?");
    assert!(w.host.wait_idle(WAIT));
    let resumed = serde_json::to_string(w.model.requests().last().unwrap()).unwrap();
    assert!(
        resumed.contains(TRAIN) && resumed.contains("you sent this"),
        "{resumed}"
    );
    assert_eq!(
        w.outbox.sent().len(),
        2,
        "only the new question gets another answer"
    );
}

#[test]
fn a_side_turn_that_took_a_question_does_not_repeat_its_delivered_answer() {
    for batch in [false, true] {
        for reply_to in [None, Some("question-2")] {
            for scenario in ["ordinary", "newer", "retired", "followup"] {
                let side_gate = Arc::new(Gate::default());
                let held = side_gate.clone();
                let answers = Arc::new(Mutex::new(scenario != "retired"));
                let answering = answers.clone();
                let sides = Arc::new(Mutex::new(0));
                let model = ScriptedModel::new(Box::new(move |req, call| {
                    if serde_json::to_string(&req.messages)
                        .unwrap()
                        .contains("You are answering beside yourself")
                    {
                        let mut count = sides.lock().unwrap();
                        *count += 1;
                        let first = *count == 1;
                        drop(count);
                        held.pass();
                        if scenario == "followup" && first {
                            return Ok(says("NO_REPLY"));
                        }
                        return Ok(says(&format!("{TRAIN}\n")));
                    }
                    Ok(if call == 0 {
                        vec![
                            ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                                "lookup-1",
                                "lookup",
                                json!({}),
                            )),
                            ModelEvent::Stop(StopReason::ToolUse),
                        ]
                    } else {
                        says(if *answering.lock().unwrap() {
                            TRAIN
                        } else {
                            "NO_REPLY"
                        })
                    })
                }));
                let clock = Arc::new(ManualClock::new(NOW));
                let w = SenseWorld::with(Arc::new(model), clock.clone());
                w.sam_writes("question-1", "find a table");
                w.gate.wait_reached(1);
                w.host
                    .send_proactive("imessage", SAM_CHAT, "On it.", "update")
                    .unwrap();
                clock.advance(1);
                w.sam_writes("question-2", "what time is the train?");
                if batch {
                    w.sam_writes("question-3", "and which platform?");
                }
                clock.advance(31_000);
                side_gate.wait_reached(1);
                let side_request = w.model.requests().last().unwrap().clone();
                assert!(
                    serde_json::to_string(&side_request)
                        .unwrap()
                        .contains("do something small"),
                    "the side turn didn't take the unread question"
                );
                if scenario == "followup" {
                    side_gate.release();
                    wait_for("the silent side's handback", || {
                        !events(&w.daemon, "sense_host", "side_turn").is_empty()
                    });
                    clock.advance(601_000);
                    side_gate.wait_reached(2);
                }
                assert_eq!(
                    other_session_sends(&w, reply_to, "side-racing-answer")["delivered"],
                    true
                );
                if scenario == "newer" {
                    clock.advance(1);
                    w.sam_writes("question-4", "say that again");
                }
                if scenario == "retired" {
                    w.gate.release();
                    wait_for("the original's silent retirement", || {
                        w.host.active_turns_snapshot().is_empty()
                    });
                    *answers.lock().unwrap() = true;
                }
                side_gate.release();
                wait_for("the side turn's end", || {
                    events(&w.daemon, "sense_host", "side_turn").len()
                        >= if scenario == "followup" { 2 } else { 1 }
                });
                if scenario != "retired" {
                    w.gate.release();
                }
                assert!(w.host.wait_idle(WAIT));
                let mut expected = vec![
                    (SAM_CHAT.into(), "On it.".into()),
                    (SAM_CHAT.into(), TRAIN.into()),
                ];
                if scenario == "newer" {
                    expected.push((SAM_CHAT.into(), TRAIN.into()));
                }
                assert_eq!(
                    w.outbox.sent(),
                    expected,
                    "batch={batch}, reply={reply_to:?}, scenario={scenario}"
                );
            }
        }
    }
}

#[test]
fn a_taking_sides_tool_send_and_dispatch_share_the_actual_receipt() {
    std::thread::scope(|scope| {
        for (
            name,
            side_first,
            side_reply,
            dispatch_reply,
            batch,
            retired,
            newer,
            outcome,
            copies,
        ) in [
            (
                "side-first",
                true,
                None,
                Some("question-2"),
                true,
                false,
                false,
                "receipt",
                1,
            ),
            (
                "direct-first",
                false,
                Some("question-2"),
                None,
                false,
                false,
                false,
                "receipt",
                1,
            ),
            (
                "retired",
                false,
                None,
                Some("question-2"),
                false,
                true,
                false,
                "receipt",
                1,
            ),
            (
                "refused",
                true,
                None,
                Some("question-2"),
                false,
                false,
                false,
                "refused",
                1,
            ),
            (
                "unknown",
                true,
                Some("question-2"),
                None,
                false,
                false,
                false,
                "unknown",
                1,
            ),
            (
                "newer",
                true,
                Some("question-2"),
                Some("question-2"),
                false,
                false,
                true,
                "receipt",
                2,
            ),
            (
                "explicit-batch",
                true,
                Some("question-2"),
                Some("question-3"),
                true,
                false,
                false,
                "receipt",
                2,
            ),
            (
                "direct-batch",
                false,
                None,
                Some("question-2"),
                true,
                false,
                false,
                "receipt",
                1,
            ),
        ] {
            scope.spawn(move || {
        let side_gate = Arc::new(Gate::default());
        // Builder, 2026-12-30: actual 31-second stillness needs three usual wait windows of CI headroom.
        *side_gate.patience.lock().unwrap() = Some(WAIT * 3);
        let held = side_gate.clone();
        let (tools_done, finished_tool) = std::sync::mpsc::channel();
        let sides = Arc::new(Mutex::new(0));
        let answers = Arc::new(Mutex::new(!retired));
        let answering = answers.clone();
        let model = ScriptedModel::new(Box::new(move |req, call| {
            if serde_json::to_string(&req.messages)
                .unwrap()
                .contains("You are answering beside yourself")
            {
                let mut count = sides.lock().unwrap();
                *count += 1;
                let first = *count == 1;
                drop(count);
                if first {
                    held.pass();
                    return Ok(vec![
                        ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                            "side-send-1",
                            "send_message",
                            json!({"sense":"imessage","conversation_id":SAM_CHAT,"text":TRAIN,"in_reply_to":side_reply}),
                        )),
                        ModelEvent::Stop(StopReason::ToolUse),
                    ]);
                }
                tools_done
                    .send(serde_json::to_string(&req.messages).unwrap())
                    .unwrap();
                return Ok(says("NO_REPLY"));
            }
            Ok(if call == 0 {
                vec![
                    ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                        "lookup-1",
                        "lookup",
                        json!({}),
                    )),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            } else {
                says(if *answering.lock().unwrap() {
                    TRAIN
                } else {
                    "NO_REPLY"
                })
            })
        }));
        let clock = Arc::new(ManualClock::new(NOW));
        let w = SenseWorld::with(Arc::new(model), clock.clone());
        *w.gate.patience.lock().unwrap() = Some(WAIT * 3);
        w.sam_writes("question-1", "find a table");
        w.gate.wait_reached(1);
        w.host
            .send_proactive("imessage", SAM_CHAT, "On it.", "update")
            .unwrap();
        clock.advance(1);
        w.sam_writes("question-2", "what time is the train?");
        if batch {
            w.sam_writes("question-3", "and which platform?");
        }
        clock.advance(31_000);
        side_gate.wait_reached(1);
        if outcome == "refused" {
            let mut error = RpcError::new(
                ouro_sense_sdk::code::RETRYABLE,
                "synthetic definite side refusal",
            );
            error.data = Some(json!({"nothing_sent":true}));
            *w.outbox.refusal.lock().unwrap() = Some(error);
        } else if outcome == "unknown" {
            *w.outbox.lost_ack.lock().unwrap() = Some(RpcError::new(
                ouro_sense_sdk::code::RETRYABLE,
                "synthetic side acknowledgment lost",
            ));
        }
        if side_first {
            std::thread::sleep(Duration::from_secs(31));
            side_gate.release();
            let result = finished_tool.recv_timeout(WAIT).unwrap();
            assert_eq!(
                result.contains("\\\"delivered\\\":true"),
                outcome == "receipt",
                "{name}: {result}"
            );
            wait_for("the side tool's turn ending", || {
                !events(&w.daemon, "sense_host", "side_turn").is_empty()
            });
        }
        if outcome == "unknown" {
            let call = json!({"sense":"imessage","conversation_id":SAM_CHAT,"text":TRAIN,"in_reply_to":dispatch_reply});
            let mut req = TurnRequest::new("cli:dispatch", &format!("/tool send_message {call}"));
            req.trust = Trust::Family;
            req.inbound_key = Some("side-tool-racing-answer".into());
            let result = w.daemon.run_turn_arc(&req, dispatch_model(call)).unwrap();
            assert!(
                !result.text.contains("\"delivered\":true"),
                "{}",
                result.text
            );
        } else {
            let result = other_session_sends(&w, dispatch_reply, "side-tool-racing-answer");
            assert_eq!(result["delivered"], true, "{name}: {result}");
        }
        if newer {
            clock.advance(1);
            w.sam_writes("question-4", "say that again");
        }
        if retired {
            w.gate.release();
            wait_for("the original retiring before the side's tool", || {
                w.host.active_turns_snapshot().is_empty()
            });
            *answers.lock().unwrap() = true;
        }
        if !side_first {
            side_gate.release();
            let result = finished_tool.recv_timeout(WAIT).unwrap();
            assert!(
                result.contains("\\\"delivered\\\":true"),
                "{name}: {result}"
            );
        }
        wait_for("the side tool's turn ending", || {
            !events(&w.daemon, "sense_host", "side_turn").is_empty()
        });
        if !retired {
            w.gate.release();
        }
        assert!(w.host.wait_idle(WAIT), "{name}");
        assert_eq!(
            w.outbox
                .sent()
                .iter()
                .filter(|(_, text)| text == TRAIN)
                .count(),
            copies,
            "{name}: {:?}",
            w.outbox.sent()
        );
        assert_eq!(w.outbox.sent().first().unwrap().1, "On it.");
        });
        }
    });
}

fn train_completion_model() -> Arc<ScriptedModel> {
    Arc::new(ScriptedModel::new(Box::new(move |req, call| {
        if serde_json::to_string(&req.messages)
            .unwrap()
            .contains("You are answering beside yourself")
        {
            return Ok(says("NO_REPLY"));
        }
        Ok(if call == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                    "lookup-1",
                    "lookup",
                    json!({}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            says(TRAIN)
        })
    })))
}

#[test]
fn a_thread_answer_survives_a_new_question_and_silent_original_completion() {
    for newer in [false, true] {
        for retired in [false, true] {
            let side = Arc::new(Gate::default());
            let held = side.clone();
            let model = Arc::new(ScriptedModel::new(Box::new(move |req, call| {
                if serde_json::to_string(&req.messages)
                    .unwrap()
                    .contains("You are answering beside yourself")
                {
                    held.pass();
                    return Ok(says("NO_REPLY"));
                }

                Ok(if call == 0 {
                    vec![
                        ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                            "lookup-1",
                            "lookup",
                            json!({}),
                        )),
                        ModelEvent::Stop(StopReason::ToolUse),
                    ]
                } else {
                    says("NO_REPLY")
                })
            })));
            let clock = Arc::new(ManualClock::new(NOW));
            let w = SenseWorld::with(model, clock.clone());
            w.send_to_in_thread(
                SAM_CHAT,
                "question-1",
                "find a table",
                vec![],
                Some(if newer { "A" } else { "B" }),
            );
            w.gate.wait_reached(1);
            clock.advance(31_000);
            side.wait_reached(1);
            let answer_to = if newer {
                let update = Handed {
                    from: "cli:dispatch",
                    text: "Still on the table.",
                    in_reply_to: Some("question-1"),
                    key: "A-update",
                };
                assert_eq!(
                    w.host.relay("imessage", SAM_CHAT, &update, Trust::Family),
                    Ok(Relayed::NoRunningTurn)
                );
                clock.advance(1);
                w.send_to_in_thread(
                    SAM_CHAT,
                    "question-2",
                    "what time is the train?",
                    vec![],
                    Some("B"),
                );
                clock.advance(29_000);
                w.host
                    .send_proactive_with_receipt(
                        "imessage",
                        SAM_CHAT,
                        update.in_reply_to,
                        update.text,
                        &[],
                        update.key,
                    )
                    .unwrap();
                w.host
                    .finish_direct_answer("imessage", SAM_CHAT, update.key);
                assert_eq!(
                    w.outbox
                        .params
                        .lock()
                        .unwrap()
                        .last()
                        .unwrap()
                        .thread_id
                        .as_deref(),
                    Some("A")
                );
                clock.advance(2_000);
                "question-2"
            } else {
                "question-1"
            };
            let answer = Handed {
                from: "cli:dispatch",
                text: TRAIN,
                in_reply_to: Some(answer_to),
                key: "B-answer",
            };
            assert_eq!(
                w.host.relay("imessage", SAM_CHAT, &answer, Trust::Family),
                Ok(Relayed::NoRunningTurn)
            );
            if retired {
                w.gate.release();
                wait_for("the original's silent completion", || {
                    w.host.active_turns_snapshot().is_empty()
                });
            }
            let (receipt, replayed) = w
                .host
                .send_proactive_with_receipt(
                    "imessage",
                    SAM_CHAT,
                    answer.in_reply_to,
                    answer.text,
                    &[],
                    answer.key,
                )
                .unwrap();
            assert!(!receipt.is_empty() && !replayed);
            w.host
                .finish_direct_answer("imessage", SAM_CHAT, answer.key);
            let params = w.outbox.params.lock().unwrap().last().unwrap().clone();
            assert_eq!(params.thread_id.as_deref(), Some("B"));
            assert_eq!(params.in_reply_to.as_deref(), Some(answer_to));
            if !retired {
                w.gate.release();
            }
            side.release();
            assert!(w.host.wait_idle(WAIT));
            let replay = w
                .host
                .send_proactive_with_receipt(
                    "imessage",
                    SAM_CHAT,
                    answer.in_reply_to,
                    answer.text,
                    &[],
                    answer.key,
                )
                .unwrap();
            assert_eq!(replay, (receipt, true));
            assert_eq!(
                w.outbox
                    .sent()
                    .iter()
                    .filter(|(_, text)| text == TRAIN)
                    .count(),
                1
            );
        }
    }
}

#[test]
fn a_priority_answer_reaches_the_actual_thread_turn_and_its_next_request() {
    let model = Arc::new(ScriptedModel::new(Box::new(|req, call| {
        if serde_json::to_string(&req.messages)
            .unwrap()
            .contains("You are answering beside yourself")
        {
            return Ok(says("NO_REPLY"));
        }
        Ok(if call == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                    "lookup-1",
                    "lookup",
                    json!({}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            says("NO_REPLY")
        })
    })));
    let clock = Arc::new(ManualClock::new(NOW));
    let w = SenseWorld::with_transport(model, clock.clone(), "teams");
    // Builder, 2026-12-30: the required real 31-second tool hold needs 60 seconds of test headroom.
    *w.gate.patience.lock().unwrap() = Some(Duration::from_secs(60));
    let incoming = InboundParams {
        idempotency_key: "question-1".into(),
        transport: "teams".into(),
        conversation_id: SAM_CHAT.into(),
        thread_id: Some("B".into()),
        sender_external_id: SAM_PHONE.into(),
        sent_at: NOW,
        content_blocks: vec![ouro_sense_sdk::ContentBlock::Text {
            text: "find a table".into(),
        }],
        attachments: vec![],
        transport_meta: json!({"message_id":"question-1"}),
    };
    w.plugin().send_inbound(&incoming).unwrap();
    w.gate.wait_reached(1);
    std::thread::sleep(Duration::from_secs(31));
    clock.advance(31_000);
    let call = json!({
        "sense":"teams","conversation_id":SAM_CHAT,"text":TRAIN,"in_reply_to":"question-1"
    });
    let mut req = TurnRequest::new("cli:dispatch", &format!("/tool send_message {call}"));
    req.trust = Trust::Family;
    req.inbound_key = Some("thread-answer".into());
    let report = w.daemon.run_turn_arc(&req, dispatch_model(call)).unwrap();
    assert_eq!(report.status, "completed", "{}", report.text);
    let receipt: Value = serde_json::from_str(&report.text).unwrap();
    assert_eq!(receipt["delivered"], true, "{receipt}");
    assert_eq!(
        receipt["session"],
        format!("teams:{SAM_CHAT}#B"),
        "{receipt}"
    );
    assert_eq!(receipt["steered_running_turn"], true, "{receipt}");
    let params = w.outbox.params.lock().unwrap().last().unwrap().clone();
    assert_eq!(params.thread_id.as_deref(), Some("B"));
    assert_eq!(params.in_reply_to.as_deref(), Some("question-1"));
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let requests = w.model.requests();
    let resumed = serde_json::to_string(requests.last().unwrap()).unwrap();
    assert!(
        resumed.contains(TRAIN) && resumed.contains("you sent"),
        "{resumed}"
    );
    let session = format!("teams:{SAM_CHAT}#B");
    let history = w
        .host
        .store()
        .session_history_blob(&session)
        .unwrap()
        .unwrap();
    assert!(history.contains(TRAIN), "{history}");
    assert!(
        w.host
            .store()
            .session_history_blob(&format!("teams:{SAM_CHAT}"))
            .unwrap()
            .is_none()
    );
    let mut next = incoming;
    next.idempotency_key = "question-2".into();
    next.content_blocks = vec![ouro_sense_sdk::ContentBlock::Text {
        text: "what did you tell me?".into(),
    }];
    next.transport_meta = json!({"message_id":"question-2"});
    w.plugin().send_inbound(&next).unwrap();
    assert!(w.host.wait_idle(WAIT));
    let later = serde_json::to_string(w.model.requests().last().unwrap()).unwrap();
    assert!(later.contains(TRAIN), "{later}");
    assert_eq!(w.outbox.sent(), [(SAM_CHAT.into(), TRAIN.into())]);
}

#[test]
fn a_new_question_joining_the_turn_can_receive_the_same_answer() {
    let clock = Arc::new(ManualClock::new(NOW));
    let w = SenseWorld::with(train_completion_model(), clock.clone());
    w.sam_writes("question-1", "find a table");
    w.gate.wait_reached(1);
    clock.advance(31_000);
    wait_for("the silent side turn's end", || {
        !events(&w.daemon, "sense_host", "side_turn").is_empty()
    });
    assert_eq!(
        other_session_sends(&w, None, "first-answer")["delivered"],
        true
    );
    clock.advance(1);
    w.sam_writes("question-2", "say that again?");
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let resumed = serde_json::to_string(w.model.requests().last().unwrap()).unwrap();
    assert!(resumed.contains("say that again?"), "{resumed}");
    assert_eq!(
        w.outbox.sent(),
        [
            (SAM_CHAT.into(), TRAIN.into()),
            (SAM_CHAT.into(), TRAIN.into())
        ]
    );
}

#[test]
fn a_fresh_question_in_another_thread_does_not_postpone_an_older_answer() {
    let side = Arc::new(Gate::default());
    let held = side.clone();
    let model = Arc::new(ScriptedModel::new(Box::new(move |req, call| {
        if serde_json::to_string(&req.messages)
            .unwrap()
            .contains("You are answering beside yourself")
        {
            held.pass();
            return Ok(says("NO_REPLY"));
        }
        Ok(if call == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                    "lookup-1",
                    "lookup",
                    json!({}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            says("NO_REPLY")
        })
    })));
    let clock = Arc::new(ManualClock::new(NOW));
    let w = SenseWorld::with(model, clock.clone());
    w.send_to_in_thread(SAM_CHAT, "question-1", "find a table", vec![], Some("A"));
    w.gate.wait_reached(1);
    clock.advance(31_000);
    side.wait_reached(1);
    clock.advance(1);
    w.send_to_in_thread(SAM_CHAT, "question-2", "and tomorrow?", vec![], Some("B"));
    assert_eq!(
        other_session_sends(&w, Some("question-1"), "older-answer")["delivered"],
        true
    );
    let params = w.outbox.params.lock().unwrap().last().unwrap().clone();
    assert_eq!(params.thread_id.as_deref(), Some("A"));
    assert_eq!(params.in_reply_to.as_deref(), Some("question-1"));
    let fresh = Handed {
        from: "cli:dispatch",
        text: "Tomorrow too.",
        in_reply_to: Some("question-2"),
        key: "fresh-answer",
    };
    assert_eq!(
        w.host.relay("imessage", SAM_CHAT, &fresh, Trust::Family),
        Ok(Relayed::Handed)
    );
    w.gate.release();
    side.release();
    assert!(w.host.wait_idle(WAIT));
    assert_eq!(
        w.outbox
            .sent()
            .iter()
            .filter(|(_, text)| text == TRAIN)
            .count(),
        1
    );
}

#[test]
fn a_completed_side_answer_waits_for_the_direct_sends_actual_outcome() {
    for outcome in ["receipt", "refused", "unknown"] {
        let side = Arc::new(Gate::default());
        let held = side.clone();
        let model = Arc::new(ScriptedModel::new(Box::new(move |req, call| {
            if serde_json::to_string(&req.messages)
                .unwrap()
                .contains("You are answering beside yourself")
            {
                held.pass();
                return Ok(says(TRAIN));
            }
            Ok(if call == 0 {
                vec![
                    ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                        "lookup-1",
                        "lookup",
                        json!({}),
                    )),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            } else {
                says("NO_REPLY")
            })
        })));
        let clock = Arc::new(ManualClock::new(NOW));
        let w = SenseWorld::with(model, clock.clone());
        w.sam_writes("question-1", "find a table");
        w.gate.wait_reached(1);
        clock.advance(31_000);
        side.wait_reached(1);
        let sending = Arc::new(Gate::default());
        let held = sending.clone();
        *w.outbox.during.lock().unwrap() = Some(Box::new(move || held.pass()));
        if outcome != "receipt" {
            let mut failure = RpcError::new(
                ouro_sense_sdk::code::RETRYABLE,
                format!("synthetic {outcome}"),
            );
            if outcome == "refused" {
                failure.data = Some(json!({"nothing_sent":true}));
            }
            *w.outbox.refusal.lock().unwrap() = Some(failure);
        }
        std::thread::scope(|scope| {
            let sender = scope.spawn(|| {
                let call = json!({"sense":"imessage","conversation_id":SAM_CHAT,"text":TRAIN,"in_reply_to":"question-1"});
                let mut req = TurnRequest::new("cli:dispatch", "answer the question");
                req.trust = Trust::Family;
                req.inbound_key = Some("settling-answer".into());
                w.daemon.run_turn_arc(&req, dispatch_model(call)).unwrap().text
            });
            sending.wait_reached(1);
            side.release();
            wait_for("the side answer waiting on delivery", || {
                !events(&w.daemon, "sense_host", "answer_waiting_beside").is_empty()
            });
            sending.release();
            let report = sender.join().unwrap();
            assert_eq!(
                report.contains("\"delivered\":true"),
                outcome == "receipt",
                "{report}"
            );
        });
        wait_for("the side turn's end", || {
            !events(&w.daemon, "sense_host", "side_turn").is_empty()
        });
        w.gate.release();
        assert!(w.host.wait_idle(WAIT));
        assert_eq!(
            w.outbox
                .sent()
                .iter()
                .filter(|(_, text)| text == TRAIN)
                .count(),
            usize::from(outcome != "unknown")
        );
    }
}

#[test]
fn completion_after_a_definitive_direct_refusal_keeps_its_answer() {
    let clock = Arc::new(ManualClock::new(NOW));
    let w = SenseWorld::with(train_completion_model(), clock.clone());
    w.sam_writes("question-1", "find a table");
    w.gate.wait_reached(1);
    clock.advance(31_000);
    wait_for("the silent side turn's end", || {
        !events(&w.daemon, "sense_host", "side_turn").is_empty()
    });
    let sending = Arc::new(Gate::default());
    let held = sending.clone();
    *w.outbox.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    let mut refusal = RpcError::new(
        ouro_sense_sdk::code::RETRYABLE,
        "synthetic definitive refusal",
    );
    refusal.data = Some(json!({"nothing_sent": true}));
    *w.outbox.refusal.lock().unwrap() = Some(refusal);
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| {
            let call = json!({"sense":"imessage","conversation_id":SAM_CHAT,"text":TRAIN,"in_reply_to":"question-1"});
            let mut req = TurnRequest::new("cli:dispatch", "answer the question");
            req.trust = Trust::Family;
            req.inbound_key = Some("refused-answer".into());
            w.daemon.run_turn_arc(&req, dispatch_model(call)).unwrap().text
        });
        sending.wait_reached(1);
        w.gate.release();
        wait_for("the original answer waiting on delivery", || {
            !events(&w.daemon, "sense_host", "answer_waiting_beside").is_empty()
        });
        sending.release();
        let report = sender.join().unwrap();
        assert!(report.contains("synthetic definitive refusal"), "{report}");
        assert!(!report.contains("\"delivered\":true"), "{report}");
    });
    assert!(w.host.wait_idle(WAIT));
    assert_eq!(w.outbox.sent(), [(SAM_CHAT.into(), TRAIN.into())]);
}

#[test]
fn an_answer_already_on_the_wire_is_not_sent_again_by_dispatch() {
    let clock = Arc::new(ManualClock::new(NOW));
    let w = SenseWorld::with(train_completion_model(), clock.clone());
    w.sam_writes("question-1", "find a table");
    w.gate.wait_reached(1);
    clock.advance(31_000);
    wait_for("the silent side turn's end", || {
        !events(&w.daemon, "sense_host", "side_turn").is_empty()
    });
    let sending = Arc::new(Gate::default());
    let held = sending.clone();
    *w.outbox.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    w.gate.release();
    sending.wait_reached(1);
    let call = json!({"sense":"imessage","conversation_id":SAM_CHAT,"text":TRAIN,"in_reply_to":"question-1"});
    let mut req = TurnRequest::new("cli:dispatch", "answer the question");
    req.trust = Trust::Family;
    req.inbound_key = Some("racing-answer".into());
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| {
            w.daemon
                .run_turn_arc(&req, dispatch_model(call))
                .unwrap()
                .text
        });
        wait_for("dispatch waiting on the original's receipt", || {
            !events(&w.daemon, "sense_host", "answer_waiting_beside").is_empty()
        });
        sending.release();
        let report = sender.join().unwrap();
        assert!(report.contains("\"delivered\":true"), "{report}");
    });
    assert!(w.host.wait_idle(WAIT));
    assert_eq!(w.outbox.sent(), [(SAM_CHAT.into(), TRAIN.into())]);
}

/// The turn that read another session's words answers without them: nobody would know.
#[test]
fn a_handed_line_an_ordinary_reply_leaves_out_wakes_the_agent() {
    let (got, woken) = after_a_handed_train_line(vec![says("There's a table at 8.")]);
    assert_eq!(got, ["There's a table at 8."]);
    let [woken] = &woken[..] else {
        panic!("one wake-up expected, got {woken:?}");
    };
    assert_eq!(woken.trust.as_deref(), Some("family"));
    for part in [TRAIN, "There's a table at 8.", "`cli`", SAM_CHAT] {
        assert!(woken.prompt.contains(part), "{part}: {woken:?}");
    }
}

fn omitted_lines(chats: &[&str]) -> SenseWorld {
    let busy = chats.len();
    let model = ScriptedModel::new(Box::new(move |_, call| {
        Ok(if call < busy {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("t1", "lookup", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            says("There's a table at 8.")
        })
    }));
    let w = SenseWorld::with(Arc::new(model), Arc::new(SystemClock));
    for (i, chat) in chats.iter().enumerate() {
        w.send_to(chat, chat, "find a table", Vec::new());
        w.gate.wait_reached(i + 1);
    }
    for n in 1..=6 {
        let thread = format!("thread-{n}");
        for chat in chats {
            let item = Handed {
                from: &format!("writer-{n}"),
                text: &format!("News for {chat}, item {n}."),
                key: &format!("{chat}-{n}"),
                in_reply_to: Some(&thread),
            };
            let result = w.host.relay("imessage", chat, &item, Trust::Family);
            assert_eq!(result, Ok(Relayed::Handed));
        }
    }
    for _ in chats {
        w.gate.release();
    }
    assert!(w.host.wait_idle(WAIT));
    let store = w.daemon.arc_store().unwrap();
    let wakes = store.list_scheduled_tasks().unwrap();
    assert_eq!(wakes.len(), busy, "{wakes:?}");
    assert_eq!(w.outbox.sent().len(), busy);
    for chat in chats {
        let wake = wakes.iter().find(|t| t.title.contains(*chat)).unwrap();
        assert_eq!(wake.prompt.matches("There's a table at 8.").count(), 1);
        assert_eq!(wake.prompt.matches("News for ").count(), 6);
        for n in 1..=6 {
            let line = format!("News for {chat}, item {n}.");
            assert_eq!(wake.prompt.matches(line.as_str()).count(), 1);
            assert!(wake.prompt.contains(&format!("writer-{n}")));
            assert!(wake.prompt.contains(&format!("thread-{n}")));
            let key = format!("imessage:imessage:relay:{chat}-{n}");
            let turn = store.turn_attempt(&key).unwrap().unwrap();
            assert_eq!(turn.status, ouro_arc::TurnStatus::Completed);
        }
    }
    w
}

#[test]
fn six_omitted_lines_wake_once_even_after_restart() {
    let mut w = omitted_lines(&[SAM_CHAT]);
    w.plugin.take().unwrap().shutdown();
    w.host.shutdown();
    let root = w.dir.path().join("steady.ouro");
    // Crash after saving the wake and settling the first three lines. Only the tail replays.
    let pending = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root))
        .unwrap()
        .execute(
            "UPDATE turn_attempts SET status = 'running' \
             WHERE inbound_key GLOB 'imessage:imessage:relay:chat-sam-[456]'",
            [],
        )
        .unwrap();
    assert_eq!(pending, 3);
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let host =
        build_sense_host(daemon.clone(), w.model.clone(), LaneName::Outward, vec![]).unwrap();
    let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
    let plugin = connect(&host, &token, w.outbox.clone());
    assert!(host.wait_idle(WAIT));
    let store = daemon.arc_store().unwrap();
    for n in 1..=6 {
        let key = format!("imessage:imessage:relay:chat-sam-{n}");
        let turn = store.turn_attempt(&key).unwrap().unwrap();
        assert_eq!(turn.status, ouro_arc::TurnStatus::Completed);
        assert_eq!(turn.attempts, if n <= 3 { 1 } else { 2 });
    }
    assert_eq!(store.list_scheduled_tasks().unwrap().len(), 1);
    assert_eq!(w.outbox.sent().len(), 1);
    assert_eq!(w.model.call_count(), 2);
    plugin.shutdown();
    host.shutdown();
}

#[test]
fn six_omitted_lines_in_each_busy_chat_wake_once_per_chat() {
    omitted_lines(&[SAM_CHAT, "chat-other"]);
}

#[test]
fn a_replayed_line_does_not_hide_a_new_one_or_show_a_friend_the_chat() {
    let chat = Conversation::new(&[]);
    let item = |key, text| Handed {
        from: "cli",
        key,
        text,
        in_reply_to: None,
    };
    let got = ["Private: bring a coat. Pack your lunch.".to_string()];
    let tell = |lines: &[Omission<'_>]| {
        chat.runner
            .left_out_together("imessage", SAM_CHAT, lines, Trust::Friend)
            .unwrap();
    };
    let first = item("one", "The train is early.");
    let second = item("two", "Bring a coat.");
    let third = item("three", "Pack your lunch.");
    tell(&[
        Omission {
            line: first,
            got: &got,
        },
        Omission {
            line: second,
            got: &[],
        },
    ]);
    tell(&[
        Omission {
            line: second,
            got: &[],
        },
        Omission {
            line: third,
            got: &got,
        },
    ]);
    let wakes = chat
        .daemon
        .arc_store()
        .unwrap()
        .list_scheduled_tasks()
        .unwrap();
    assert_eq!(wakes.len(), 2);
    for wake in &wakes {
        assert_eq!(wake.trust.as_deref(), Some("friend"));
        assert!(!wake.prompt.contains("Private:"));
        assert_eq!(
            wake.prompt.contains("most likely"),
            wake.prompt.contains(third.text),
            "only the last line has matching words in a later reply: {wake:?}"
        );
    }
    for line in [first, second, third] {
        assert_eq!(
            wakes
                .iter()
                .filter(|w| w.prompt.contains(line.text))
                .count(),
            1
        );
    }
}

#[test]
fn a_shared_wake_distinguishes_replies_sent_before_a_later_line() {
    let chat = Conversation::new(&[]);
    let first = Handed {
        from: "cli",
        text: TRAIN,
        key: "first",
        in_reply_to: Some("m1"),
    };
    let later = Handed {
        text: "Bring a coat.",
        key: "later",
        in_reply_to: Some("m2"),
        ..first
    };
    let replies = [
        "Did you bring a coat?".to_string(),
        "Booked for 8.".to_string(),
    ];
    let lines = [
        Omission {
            line: first,
            got: &replies,
        },
        Omission {
            line: later,
            got: &replies[1..],
        },
    ];
    chat.runner
        .left_out_together("imessage", SAM_CHAT, &lines, Trust::Family)
        .unwrap();
    let store = chat.daemon.arc_store().unwrap();
    let wakes = store.list_scheduled_tasks().unwrap();
    let [wake] = &wakes[..] else {
        panic!("expected one wake")
    };
    for reply in &replies {
        assert_eq!(wake.prompt.matches(reply.as_str()).count(), 1);
    }
    assert!(wake.prompt.contains("`m1`, replies 1, 2"));
    assert!(wake.prompt.contains("`m2`, replies 2"));
}

/// The wake runs in a session of its own, and may have to send the handed line.
#[test]
fn a_shared_wake_hides_the_keys_of_links_in_replies_and_keeps_the_handed_ones() {
    // Made up: neither opens anything.
    let handed = "https://trains.example/s/m4Xc9TqLw2RzB7nHj5VkYd8GsPf3uEaK6iQo1WtZ";
    let replied = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ/week";
    let line = |key, in_reply_to| Handed {
        from: "cli",
        text: handed,
        key,
        in_reply_to,
    };
    let got = [format!("Here it is: {replied}")];
    for lines in [
        vec![line("one", Some("m1"))],
        vec![line("one", None), line("two", None)],
    ] {
        let chat = Conversation::new(&[]);
        let omissions = lines.into_iter().map(|line| Omission { line, got: &got });
        let omissions: Vec<_> = omissions.collect();
        chat.runner
            .left_out_together("imessage", SAM_CHAT, &omissions, Trust::Family)
            .unwrap();
        let store = chat.daemon.arc_store().unwrap();
        let prompt = &store.list_scheduled_tasks().unwrap()[0].prompt;
        assert!(prompt.contains(handed), "{prompt}");
        let shown = "https://plans.example/s/[REDACTED:link-key]/week";
        assert!(
            prompt.contains(shown) && !prompt.contains(replied),
            "{prompt}"
        );
    }
}

/// The same, for a turn that writes with `send_message` and then rests.
#[test]
fn a_handed_line_a_send_message_leaves_out_wakes_the_agent() {
    let input = json!({
        "sense": "imessage",
        "conversation_id": SAM_CHAT,
        "text": "There's a table at 8.",
    });
    let (got, woken) = after_a_handed_train_line(vec![
        vec![
            ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                "t2",
                "send_message",
                input,
            )),
            ModelEvent::Stop(StopReason::ToolUse),
        ],
        says("NO_REPLY"),
    ]);
    assert_eq!(got, ["There's a table at 8."]);
    let [woken] = &woken[..] else {
        panic!("one wake-up expected, got {woken:?}");
    };
    assert_eq!(woken.trust.as_deref(), Some("family"));
    for part in [TRAIN, "There's a table at 8.", "`cli`", SAM_CHAT] {
        assert!(woken.prompt.contains(part), "{part}: {woken:?}");
    }
}

/// Said as written, however it is punctuated: nothing more goes out and nobody is woken.
#[test]
fn a_handed_line_the_reply_says_wakes_nobody() {
    let reply = "There's a table at 8. **Your train is at 9, from platform 2!**";
    let (got, woken) = after_a_handed_train_line(vec![says(reply)]);
    assert_eq!(got, [reply]);
    assert!(woken.is_empty(), "{woken:?}");
}

/// The turn reads the line and loses its model. If it wrote something else first, the line waits
/// for the retry. If not, it has gone out as written, and the retry, whose saved steps still ask
/// for it, is told to leave it out.
#[test]
fn a_retried_turn_knows_whether_a_line_is_still_its_to_say() {
    let table = "There's a table at 8.";
    let send = json!({"sense": "imessage", "conversation_id": SAM_CHAT, "text": table});
    for (tool, input, wakes) in [("send_message", send, 1), ("book", json!({}), 0)] {
        let model = ScriptedModel::new(Box::new(move |request, call| {
            let retried = asked(request).contains("You were cut off");
            let (id, name, input) = match call {
                // A turn that wrote with `send_message` ends with `rest`.
                _ if retried && tool == "send_message" => {
                    ("t3", "rest", json!({"reason": "already answered"}))
                }
                _ if retried => return Ok(says("Anything else?")),
                0 => ("t1", "lookup", json!({})),
                1 => ("t2", tool, input.clone()),
                _ => return Err(ModelError::Unreachable("no network".into())),
            };
            Ok(vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use(id, name, input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ])
        }));
        let clock = Arc::new(ManualClock::new(NOW));
        let w = SenseWorld::with(Arc::new(model), clock.clone());
        w.sam_writes("k1", "find a table for tonight");
        w.gate.wait_reached(1);
        let handed = Handed {
            from: "cli",
            text: TRAIN,
            in_reply_to: None,
            key: "train",
        };
        let relayed = (w.host).relay("imessage", SAM_CHAT, &handed, Trust::Family);
        assert_eq!(relayed, Ok(Relayed::Handed));
        w.gate.release();
        assert!(w.host.wait_idle(WAIT));
        let store = w.daemon.arc_store().unwrap();
        let woken = || store.list_scheduled_tasks().unwrap().len();
        assert_eq!(woken(), 0, "{tool}");
        let began = Instant::now();
        while w.outbox.sent().len() + woken() < 2 {
            assert!(began.elapsed() < WAIT, "{tool}: no retry");
            clock.advance(60_000);
            w.host.poll_outage_replays();
            assert!(w.host.wait_idle(WAIT));
        }
        let retry = w.model.requests().pop().unwrap();
        let read = serde_json::to_string(&retry).unwrap();
        assert!(read.contains(TRAIN), "{tool}: {read}");
        let ask = asked(&retry);
        assert_eq!(ask.contains("Leave it out"), wakes == 0, "{tool}: {ask}");
        let got: Vec<String> = w.outbox.sent().into_iter().map(|(_, text)| text).collect();
        let said = [vec![TRAIN, "Anything else?"], vec![table]];
        assert_eq!(got, said[wakes], "{tool}");
    }
}

/// What the newest message of `request` says.
fn asked(request: &ouro_core::ModelRequest) -> String {
    request
        .messages
        .last()
        .map(Message::text)
        .unwrap_or_default()
}

/// "Yes" to something else isn't the "Yes" it was handed.
#[test]
fn a_one_word_line_is_not_called_said_for_turning_up_in_another_answer() {
    let chat = Conversation::new(&[]);
    let handed = Handed {
        from: "imessage:chat-iris",
        text: "Yes",
        in_reply_to: None,
        key: "yes",
    };
    let reply = "Yes, still looking for a table".to_string();
    (chat.runner)
        .left_out(
            "imessage",
            SAM_CHAT,
            &handed,
            Trust::Friend,
            &[reply],
            false,
        )
        .unwrap();
    let woken = (chat.daemon.arc_store().unwrap())
        .list_scheduled_tasks()
        .unwrap();
    let [woken] = &woken[..] else {
        panic!("one wake-up expected");
    };
    assert!(!woken.prompt.contains("most likely have it"), "{woken:?}");
    assert!(woken.prompt.contains("something else"), "{woken:?}");
}

/// The turn that judges a left-out line is trusted as much as the session that wrote it, and only
/// Family is shown what the person was told.
#[test]
fn a_left_out_line_comes_back_with_its_writers_trust() {
    let table = "There's a table at 8.";
    for (trust, shown) in [(Trust::Family, true), (Trust::Friend, false)] {
        let chat = Conversation::new(&[]);
        let handed = Handed {
            from: "imessage:chat-iris",
            text: TRAIN,
            in_reply_to: None,
            key: "train",
        };
        let told =
            (chat.runner).left_out("imessage", SAM_CHAT, &handed, trust, &[table.into()], false);
        assert_eq!(told, Ok(()));
        // A restart between the wake-up and settling the line tells it again.
        let again = (chat.runner).left_out("imessage", SAM_CHAT, &handed, trust, &[], false);
        assert_eq!(again, Ok(()));
        let woken = (chat.daemon.arc_store().unwrap()).list_scheduled_tasks();
        let [woken] = &woken.unwrap()[..] else {
            panic!("one wake-up expected");
        };
        assert_eq!(woken.trust.as_deref(), Some(trust.as_str()));
        assert!(woken.id.starts_with("left-out-"), "{woken:?}");
        assert!(woken.prompt.contains(TRAIN), "{woken:?}");
        assert_eq!(woken.prompt.contains(table), shown, "{woken:?}");
        // It is told that it can't check, and which way to lean.
        let lean = "hearing it twice costs them less than never hearing it";
        assert_eq!(woken.prompt.contains(lean), !shown, "{woken:?}");
        // They got its words inside something longer. Without being shown that, a wake-up told
        // only that it was left out would send it again.
        let held = Handed {
            key: "held",
            ..handed
        };
        let reply = format!("Hi Sam, {}", TRAIN.to_lowercase());
        let told = (chat.runner).left_out("imessage", SAM_CHAT, &held, trust, &[reply], false);
        assert_eq!(told, Ok(()));
        let woken = chat.daemon.arc_store().unwrap().list_scheduled_tasks();
        let mut woken = woken.unwrap().into_iter();
        let said = if shown {
            "Hi Sam"
        } else {
            "most likely have it"
        };
        let woken = woken.find(|task| task.prompt.contains(said)).expect(said);
        assert_eq!(woken.prompt.contains("Hi Sam"), shown, "{woken:?}");
        assert!(!woken.prompt.contains("something else"), "{woken:?}");
        // In a message that was lost, it may have arrived all the same.
        // A Friend can't read it to check, so it is told that, and which way to lean.
        let rules = match shown {
            true => [
                ("imessage", "Do not resend an unconfirmed iMessage"),
                ("teams", "Read that chat before you send anything"),
            ],
            false => [
                ("imessage", "isn't sent again: leave it alone"),
                ("teams", "say they may already have it"),
            ],
        };
        for (sense, rule) in rules {
            let key = format!("lost on {sense}");
            let lost = Handed {
                key: &key,
                ..handed
            };
            let told = (chat.runner).left_out(sense, SAM_CHAT, &lost, trust, &[], true);
            assert_eq!(told, Ok(()));
            let woken = chat.daemon.arc_store().unwrap().list_scheduled_tasks();
            let mut woken = woken.unwrap().into_iter();
            let woken = woken.find(|task| task.prompt.contains(rule)).expect(sense);
            assert!(woken.prompt.contains("may not have arrived"), "{woken:?}");
            let cannot = woken.prompt.contains("You can't read that chat");
            assert_eq!(cannot, !shown, "{woken:?}");
            assert!(woken.id.starts_with(IN_DOUBT), "{woken:?}");
        }
        // Left out by the next turn, it is in doubt all the same.
        let from = format!("scheduled:{IN_DOUBT}1");
        let again = Handed {
            from: &from,
            key: "again",
            ..handed
        };
        let told = (chat.runner).left_out("imessage", SAM_CHAT, &again, trust, &[], false);
        assert_eq!(told, Ok(()));
        let woken = chat.daemon.arc_store().unwrap().list_scheduled_tasks();
        let woken = woken.unwrap().into_iter();
        let in_doubt = woken.filter(|task| task.id.starts_with(IN_DOUBT));
        assert_eq!(in_doubt.count(), 3);
    }
}
