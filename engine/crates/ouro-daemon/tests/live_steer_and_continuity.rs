//! Live steering and continuity, end to end through the daemon.
//!
//! Guidance sent to a running turn reaches it before its next model step, whether a sense or
//! the Control API started the turn, and a barge-in stops it; the next turn carries no
//! old promise or past episode, and `system` stays byte-identical.

use crate::patience::{PATIENCE as WAIT, until as wait_for};
use crate::quiet_looks::build_sense_host;
use ouro_arc::{KIND_EPISODES, KIND_OBLIGATIONS, ScheduledTask};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{
    CancelToken, Clock, Effect, ManualClock, Message, ModelError, ModelEvent, ModelExecutor,
    StopReason, SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
    Trust,
};
use ouro_daemon::{
    BackgroundScheduler, ControlConfig, ControlServer, Daemon, DaemonTurnRunner, SchedulerConfig,
    TurnRequest, ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_mind::prompt::{TURN_CONTEXT_OPEN, turn_context_of};
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::host::Host;
use ouro_sense_host::identity::BoundSender;
use ouro_sense_host::relay::{Handed, IN_DOUBT, Relayed};
use ouro_sense_host::runner::{
    Omission, OmissionBatcher, TurnReply, TurnRequest as SenseTurnRequest, TurnRunner, Unplaced,
};
use ouro_sense_host::steer::SteerError;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    AttachmentRef, BargeIn, Capabilities, ClientConfig, DeliveryReceipt, InboundParams, NullSink,
    OutboundParams, RpcError, SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long a parked turn waits to be let go: longer than the test's own waits, each up to
/// `WAIT`, add up to. It only ends a test that failed before letting its turn go. The daemon waits
/// as long for a parked lookup, or a slow machine would see the chat go on without it.
const PARKED: Duration = Duration::from_secs(900);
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
        let patience = self.patience.lock().unwrap().unwrap_or(PARKED);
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

/// Echo the wait and the sender's words, not the harness's context or news.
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
        .filter(|text| !text.starts_with(ouro_mind::now::NEWS_PREFIX))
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

/// The plugin's side: every message the host delivered, as `(conversation_id, text)`.
#[derive(Default)]
struct Outbox {
    sent: Mutex<Vec<(String, String)>>,
    params: Mutex<Vec<OutboundParams>>,
    refusal: Mutex<Option<RpcError>>,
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
        Ok(DeliveryReceipt {
            external_message_id,
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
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
        let daemon = Arc::new(
            daemon
                .with_extra_tools(tools.clone())
                .with_looks_waited_for(PARKED),
        );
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

    /// Its Control API.
    fn served(&self) -> ControlServer {
        let (daemon, host) = (Arc::clone(&self.daemon), self.host.clone());
        ControlServer::start(daemon, self.model.clone(), Some(host), control_config()).unwrap()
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
        format!(
            "you have not written to them yet this turn.{} No word yet where they wrote it: \
             \"find a table for tonight and book it\".]\njust compare prices, don't book",
            ouro_core::waiting::SIZE
        )
    );
    assert_eq!(w.model.call_count(), 2);
    let step = w.model.requests()[1].messages.last().unwrap().text();
    assert_eq!(
        step.matches("local_time: Sam Rivera's time zone isn't known yet")
            .count(),
        1
    );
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

/// The agent can see how long a chat's turn took to get ready, from when the sense host took it up.
#[test]
fn how_long_a_chats_turn_took_to_get_ready_is_recorded() {
    let w = SenseWorld::new();
    w.sam_writes("k1", "find a table for tonight and book it");
    w.gate.wait_reached(1);
    w.gate.release();
    w.outbox.wait_for(1);
    assert!(w.host.wait_idle(WAIT));
    let started = events(&w.daemon, "engine", "turn_start");
    let ready = events(&w.daemon, "daemon", "turn_preparation");
    // The turn, and its second look.
    assert_eq!((started.len(), ready.len()), (2, 2));
    assert_eq!(ready[0].attrs["turn_id"], started[0].attrs["turn_id"]);
    assert_eq!(ready[0].attrs["finished"], true, "{ready:?}");
    assert!(ready[0].attrs["phases_ms"]["host"].is_u64(), "{ready:?}");
}

/// A stall before the engine has the turn is counted, and named.
#[test]
fn time_the_host_took_before_the_engine_had_the_turn_is_counted() {
    let w = SenseWorld::with(Arc::new(quick_model()), Arc::new(ManualClock::new(NOW)));
    let cancel = CancelToken::new();
    let took = Duration::from_secs(5);
    cancel.set_taken_at(Instant::now().checked_sub(took).unwrap());
    let model: Arc<dyn ModelExecutor> = Arc::new(quick_model());
    let turn = TurnRequest::new("terminal", "hello");
    (w.daemon
        .run_turn_unjournaled_arc_streaming(&turn, model, cancel, &mut |_| {}))
    .unwrap();
    let ready = events(&w.daemon, "daemon", "turn_preparation");
    assert_eq!(ready.len(), 1);
    assert!(ready[0].attrs["phases_ms"]["host"].as_u64().unwrap() >= 5_000);
    assert!(ready[0].attrs["elapsed_ms"].as_u64().unwrap() >= 5_000);
}

fn quick_model() -> ScriptedModel {
    ScriptedModel::new(Box::new(|_, _| Ok(says("Hello."))))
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
            message: None,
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
    // The turn doesn't wait for a lookup it gave up on, so that may finish after it.
    wait_for("the lookup it gave up on", || !w.tools.ran().is_empty());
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

/// Looks twice. Every later step answers with the last words it was given.
fn looks_twice() -> Arc<ScriptedModel> {
    let steps = AtomicUsize::new(0);
    Arc::new(ScriptedModel::new(Box::new(move |req, _| {
        // Not a step of the turn: the daemon reads a chat's new message on its own first.
        if req.tools.is_empty() {
            return Ok(says(""));
        }
        let step = steps.fetch_add(1, Ordering::SeqCst);
        if step < 2 {
            return Ok(calls("lookup", json!({"page": step})));
        }
        let heard = req.messages.last().map(own_words).unwrap_or_default();
        Ok(says(&format!("re: {heard}")))
    })))
}

/// What each step of a turn asked the model.
fn steps(model: &ScriptedModel) -> Vec<Value> {
    let asked = model.requests().into_iter();
    let steps = asked.filter(|req| !req.tools.is_empty());
    steps.map(|req| json!(req.messages)).collect()
}

#[test]
fn cancel_stops_a_turn_a_sense_started() {
    let w = SenseWorld::with(looks_twice(), Arc::new(SystemClock));
    let server = w.served();
    w.sam_writes("k1", "find us a table");
    w.gate.wait_reached(1);
    w.gate.release();
    w.gate.wait_reached(2);
    let said = server.client().cancel_turn(SAM_SESSION).unwrap();
    assert_eq!(said["cancelled"], true, "{said}");
    assert_eq!(said["stopped"]["transport"], "imessage", "{said}");
    assert_eq!(said["waiting"], 0, "{said}");

    // It ends with its second lookup still parked, and asks the model nothing more.
    assert!(w.host.wait_idle(WAIT));
    assert_eq!(w.tools.ran(), ["lookup"]);
    assert_eq!(steps(&w.model).len(), 2);
    assert!(w.outbox.sent().is_empty(), "{:?}", w.outbox.sent());
    let again = server.client().cancel_turn(SAM_SESSION).unwrap();
    assert_eq!(again["cancelled"], false, "{again}");

    // The chat's next turn is told what this one had done.
    w.sam_writes("k2", "what did you find?");
    assert_eq!(w.outbox.wait_for(1)[0].1, "re: what did you find?");
    let told = steps(&w.model)[2].to_string();
    assert!(told.contains("lookup done"), "{told}");
    w.gate.release();
}

#[test]
fn a_message_waiting_behind_a_stopped_turn_is_answered() {
    for a_senses in [true, false] {
        let w = SenseWorld::with(looks_twice(), Arc::new(SystemClock));
        let server = w.served();
        let posts = |message: &'static str| {
            let client = server.client();
            std::thread::spawn(move || {
                let body = json!({"message": message, "trust": "family"});
                client.post_message(SAM_SESSION, &body)
            })
        };
        let first = if a_senses {
            w.sam_writes("k1", "find us a table");
            None
        } else {
            Some(posts("find us a table"))
        };
        w.gate.wait_reached(1);
        w.gate.release();
        w.gate.wait_reached(2);
        w.sam_writes("k2", "and a taxi");
        let waits = posts("and a babysitter");
        // `status` tells how many wait before anyone stops the turn.
        wait_for("both to wait", || {
            let status = server.client().status().unwrap();
            let turns = status["active_turns"].as_array().unwrap();
            turns.iter().any(|turn| turn["queued_count"] == 2)
        });

        let said = server.client().cancel_turn(SAM_SESSION).unwrap();
        assert_eq!(said["cancelled"], true, "{said}");
        let by = if a_senses { "imessage" } else { "cli" };
        assert_eq!(said["stopped"]["transport"], by, "{said}");
        assert_eq!(said["waiting"], 2, "{said}");
        // A tool that can't be interrupted holds a turn of the daemon's own until it returns.
        w.gate.release();

        assert_eq!(waits.join().unwrap().unwrap()["status"], "completed");
        assert_eq!(
            w.outbox.wait_for(1),
            [(SAM_CHAT.to_string(), "re: and a taxi".to_string())]
        );
        if let Some(first) = first {
            assert_eq!(first.join().unwrap().unwrap()["status"], "cancelled");
        }
    }
}

#[test]
fn a_control_api_turn_is_listed_in_status_and_steered_through_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let gate = Arc::new(Gate::default());
    let tools = TripTools::new(&gate);
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_extra_tools(tools.clone())
            .with_looks_waited_for(PARKED),
    );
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
        answers: Vec::new(),
        askers: Vec::new(),
        inbound_key: None,
    }
}

/// Sam's iMessage conversation run through `DaemonTurnRunner` on a manual clock, with a model
/// that answers each turn with the next scripted reply.
struct Conversation {
    _dir: tempfile::TempDir,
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
fn the_next_turn_carries_no_old_promise_or_episode_while_system_stays_fixed() {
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
    // A promise an older version kept, due tomorrow.
    let promise = "p-draft";
    let kept = json!({"content": PROMISE, "status": "pending", "dueAt": "2026-12-11",
        "origin": {"friendId": "friend-sam"}});
    store.put_record(KIND_OBLIGATIONS, promise, &kept).unwrap();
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
    assert!(
        ctx.contains("friend_context: Sam Rivera [friend:friend-sam]"),
        "{ctx}"
    );
    for injected in ["episodes:", episode.as_str(), "harbor", promise] {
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
        promise,
        episode.as_str(),
    ] {
        assert!(!system.contains(volatile), "`{volatile}` reached system");
    }
    assert_eq!(
        requests[1].messages[0].text(),
        requests[0].messages[0].text()
    );
}

/// A side turn of an older version had taken his message when the new one was installed. Whoever
/// takes it over is told what that turn did.
#[test]
fn what_an_older_versions_side_turn_did_can_still_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Arc::new(Gate::default());
    let daemon = Daemon::open(bundle(dir.path()))
        .unwrap()
        .with_looks_waited_for(PARKED)
        .with_extra_tools(TripTools::new(&gate));
    let runner = DaemonTurnRunner::new(Arc::new(daemon), trip_model(), LaneName::Outward);
    gate.release();
    let (side, key) = (format!("{SAM_SESSION}#side"), "side:imessage:k2");
    let mut ask = from_sam(&side, Some("friend-sam"), "and book it for two");
    ask.inbound_key = Some(key.into());
    runner.run_inbound(&ask, key, &mut |_| {});
    let did = runner.did_beside(&side, key);
    assert_eq!(did, Some(vec!["lookup {}".into(), "book {}".into()]));
    assert_eq!(runner.did_beside(&side, "side:imessage:k3"), None);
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
        "---\ncadence: 30m\nstatus: paused\npause_reason: Testing the train reminder alone\npause_until: permanent\n---\nBeat.\n",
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

fn calls(name: &str, input: Value) -> Vec<ModelEvent> {
    vec![
        ModelEvent::Block(ouro_core::ContentBlock::tool_use("t1", name, input)),
        ModelEvent::Stop(StopReason::ToolUse),
    ]
}

/// A chat whose turns take `steps` in order, one for each model call.
fn scripted_chat(clock: Arc<ManualClock>, steps: Vec<Vec<ModelEvent>>) -> SenseWorld {
    let steps = Mutex::new(steps.into_iter());
    let model = ScriptedModel::new(Box::new(move |_, _| {
        Ok(steps.lock().unwrap().next().expect("one more model call"))
    }));
    SenseWorld::with(Arc::new(model), clock)
}

impl SenseWorld {
    fn sam_writes_in(&self, id: &str, thread: Option<&str>, text: &str) {
        self.plugin()
            .send_inbound(&InboundParams {
                idempotency_key: id.into(),
                transport: "imessage".into(),
                conversation_id: SAM_CHAT.into(),
                thread_id: thread.map(Into::into),
                sender_external_id: SAM_PHONE.into(),
                sent_at: 0,
                content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: text.into() }],
                attachments: vec![],
                transport_meta: json!({"message_id": id}),
            })
            .unwrap();
    }

    /// The newest message each model call was given, all of it.
    fn told(&self) -> Vec<String> {
        let requests = self.model.requests();
        let last = requests.iter().map(|req| req.messages.last().unwrap());
        last.map(|m| {
            let parts = m.content.iter().map(|block| match block {
                ouro_core::ContentBlock::Text { text, .. } => text.clone(),
                ouro_core::ContentBlock::ToolResult { content, .. } => content.clone(),
                _ => String::new(),
            });
            parts.collect::<Vec<_>>().join("\n")
        })
        .collect()
    }

    /// What `rest` said in the turn that message `opening` began.
    fn rested(&self, opening: &str) -> String {
        let key = format!("rest:imessage:imessage:{opening}");
        let store = self.daemon.arc_store().unwrap();
        let rest = store.get_side_effect(&key).unwrap();
        rest.unwrap().receipt.unwrap()["result"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

/// ouroboros#4251: words in the main chat answered one message, and the turn took it that they had
/// answered the one in a thread too.
#[test]
fn a_message_the_turn_missed_is_named_until_the_end_of_the_next_turn() {
    let send = json!({
        "sense": "imessage", "conversation_id": SAM_CHAT, "text": "It's by the shed.",
    });
    let w = scripted_chat(
        Arc::new(ManualClock::new(NOW)),
        vec![
            calls("lookup", json!({})),
            calls("send_message", send),
            calls("rest", json!({"reason": "they have both"})),
            calls("lookup", json!({})),
            says("Tomorrow."),
            says("Yes."),
        ],
    );
    w.sam_writes_in("busy", None, "look up the train");
    w.gate.wait_reached(1);
    w.sam_writes_in("garden", None, "the garden needs a new hose, a long one");
    w.sam_writes_in(
        "van-2",
        Some("van-1"),
        "great, ask Theo if it suits him too",
    );
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let van = "\"great, ask Theo if it suits him too\" (message_id van-2)";
    let told = w.told();
    assert_eq!(told.len(), 3, "{told:?}");
    assert!(
        told[2].contains(&format!("No word yet where they wrote it: {van}.]")),
        "{told:?}"
    );
    let rested = w.rested("busy");
    assert!(
        rested.contains(van) && !rested.contains("new hose"),
        "{rested}"
    );

    // The next turn opens with it, and its line still names it.
    w.sam_writes_in("next", None, "when is the train?");
    w.gate.wait_reached(2);
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    let told = w.told();
    assert!(
        told[3].contains(van) && !told[3].contains("new hose"),
        "{told:?}"
    );
    assert!(told[4].contains(van), "{told:?}");

    // Left twice, it is dropped.
    w.sam_writes_in("last", None, "is it on time?");
    assert!(w.host.wait_idle(WAIT));
    let told = w.told();
    assert!(!told[5].contains("Theo"), "{told:?}");
}

#[test]
fn a_reply_to_the_later_of_two_messages_in_a_thread_answers_both() {
    let send = json!({
        "sense": "imessage", "conversation_id": SAM_CHAT, "text": "At two, by the gate.",
        "in_reply_to": "van-3",
    });
    let w = scripted_chat(
        Arc::new(ManualClock::new(NOW)),
        vec![
            calls("rest", json!({"reason": "later"})),
            calls("send_message", send),
            calls("rest", json!({"reason": "answered"})),
            says("NO_REPLY"),
        ],
    );
    w.sam_writes_in("van-2", Some("van-1"), "when does the van come?");
    assert!(w.host.wait_idle(WAIT));
    assert!(w.rested("van-2").contains("(message_id van-2)"));
    w.sam_writes_in("van-3", Some("van-1"), "where does it stop?");
    assert!(w.host.wait_idle(WAIT));
    let told = w.told();
    assert!(told[1].contains("when does the van come?"), "{told:?}");
    assert!(!told[2].contains("No word yet"), "{told:?}");
    assert_eq!(w.rested("van-3"), "rested: answered");
    w.sam_writes_in("bye", None, "thanks!");
    assert!(w.host.wait_idle(WAIT));
    let told = w.told();
    assert!(!told[3].contains("van come"), "{told:?}");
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
        for reply in [None, Some("question-1")] {
            let model_gate = Arc::new(Gate::default());
            let busy = model_gate.clone();
            let model = ScriptedModel::new(Box::new(move |_, call| {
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

#[test]
fn a_failed_answer_to_an_already_stuck_chat_never_claims_delivery() {
    let model = ScriptedModel::new(Box::new(move |_, call| {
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
    let model = ScriptedModel::new(Box::new(move |_, call| {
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

fn train_completion_model() -> Arc<ScriptedModel> {
    Arc::new(ScriptedModel::new(Box::new(move |_, call| {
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
            let model = Arc::new(ScriptedModel::new(Box::new(move |_, call| {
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
    let model = Arc::new(ScriptedModel::new(Box::new(|_, call| {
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
    let model = Arc::new(ScriptedModel::new(Box::new(move |_, call| {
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
fn completion_after_a_definitive_direct_refusal_keeps_its_answer() {
    let clock = Arc::new(ManualClock::new(NOW));
    let w = SenseWorld::with(train_completion_model(), clock.clone());
    w.sam_writes("question-1", "find a table");
    w.gate.wait_reached(1);
    clock.advance(31_000);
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
        let source = store.record_source(ouro_arc::KIND_SCHEDULED_TASKS, &wake.id);
        assert_eq!(source.unwrap(), ouro_arc::Source::default(), "six writers");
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
    let source = store.record_source(ouro_arc::KIND_SCHEDULED_TASKS, &wake.id);
    assert_eq!(source.unwrap().place, ouro_arc::Place::Chat("cli".into()));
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

/// Someone the owner may know got no turn: the agent is woken to ask who they are, once however
/// often they write that day.
#[test]
fn the_agent_is_woken_once_to_ask_who_someone_is() {
    let chat = Conversation::new(&[]);
    let kit = Unplaced {
        sense: "imessage",
        conversation_id: "any;-;+15550100001",
        session: "imessage:any;-;+15550100001",
        address: "+15550100001",
        saved: Some("saved as Kit in Pat's contacts"),
        record: Some("f-1"),
        from_a_group: true,
    };
    for _ in 0..3 {
        assert_eq!(chat.runner.unplaced(&kit), Ok(()));
    }
    let lee = Unplaced {
        address: "+15550100002",
        record: None,
        from_a_group: false,
        ..kit
    };
    assert_eq!(chat.runner.unplaced(&lee), Ok(()));
    let woken = chat.daemon.arc_store().unwrap().list_scheduled_tasks();
    let woken = woken.unwrap();
    assert_eq!(woken.len(), 2, "{woken:?}");
    let asked = woken.iter().find(|t| t.title.contains("0001")).unwrap();
    let new = woken.iter().find(|t| t.title.contains("0002")).unwrap();
    assert!(new.prompt.contains("`resolve_party`"), "{}", new.prompt);
    assert!(!new.prompt.contains("f-1"), "{}", new.prompt);
    assert_eq!(asked.trust.as_deref(), Some(Trust::Family.as_str()));
    for said in [
        "saved as Kit in Pat's contacts",
        "f-1",
        "ask your owner",
        "`unlink_identity`",
        "admissionState `active`",
    ] {
        assert!(asked.prompt.contains(said), "{said}: {}", asked.prompt);
    }
}

/// The turn that judges a left-out line is trusted as much as the session that wrote it, and only
/// Family is shown what the person was told.
#[test]
fn a_left_out_line_comes_back_with_its_writers_trust() {
    let table = "There's a table at 8.";
    for (trust, shown, from) in [
        (Trust::Family, true, "imessage:chat-iris#side/sub-1"),
        (Trust::Friend, false, "imessage:chat-iris"),
    ] {
        let chat = Conversation::new(&[]);
        let handed = Handed {
            from,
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
        let store = chat.daemon.arc_store().unwrap();
        let source = store.record_source(ouro_arc::KIND_SCHEDULED_TASKS, &woken.id);
        let from = ouro_arc::Place::Chat("imessage:chat-iris".into());
        assert_eq!(source.unwrap().place, from);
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
