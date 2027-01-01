//! Live steering and continuity, end to end through the daemon.
//!
//! Guidance sent to a running turn reaches it before its next model step, whether a sense or
//! the Control API started the turn, and a barge-in stops it; the next turn carries no
//! old promise or past episode, and `system` stays byte-identical.

use crate::patience::{PATIENCE as WAIT, until as wait_for};
use crate::quiet_looks::build_sense_host;
use ouro_arc::{KIND_EPISODES, KIND_OBLIGATIONS};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{
    CancelToken, Clock, Effect, ManualClock, Message, ModelEvent, ModelExecutor, StopReason,
    SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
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
use ouro_sense_host::runner::{TurnReply, TurnRequest as SenseTurnRequest, TurnRunner, Unplaced};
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
}

impl Gate {
    fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        let me = state.0;
        self.cv.notify_all();
        let (_state, wait) = self
            .cv
            .wait_timeout_while(state, PARKED, |s| s.1 < me)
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
    let host = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let plugin = SenseClient::start(
        ClientConfig::new(
            "imessage",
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
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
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
        let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
        let outbox = Arc::new(Outbox::default());
        let plugin = connect(&host, &token, Arc::clone(&outbox));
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
        let ack = self
            .plugin()
            .send_inbound(&InboundParams {
                idempotency_key: key.into(),
                transport: "imessage".into(),
                conversation_id: chat.into(),
                thread_id: None,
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

/// The reminder puts its message in Sam's chat while the lookup is still running.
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
        // Its own turn finds the reminder told already.
        Ok(if step > 1 {
            says("NO_REPLY")
        } else if step == 0 {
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
    let task = store.get_scheduled_task("train").unwrap().unwrap().body;
    let receipt = store.latest_habit_receipt("train").unwrap().unwrap();
    assert_eq!(
        (&*task.status, &*receipt.outcome),
        ("completed", "completed")
    );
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

fn says(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta(text.into()),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

/// A reminder is done once its message is in the chat, whose own turn decides what to say of it.
#[test]
fn a_reminder_for_a_busy_chat_is_done_once_it_is_in_that_chat() {
    for (reply, got) in [(TRAIN, vec![TRAIN]), ("NO_REPLY", vec![])] {
        let (w, _, model, scheduler) = busy_reminder(reply);
        w.gate.release();
        assert!(w.host.wait_idle(WAIT));
        assert!(scheduler.tick().tasks_ran.is_empty());
        let read = w.model.requests().pop().unwrap();
        assert!(serde_json::to_string(&read).unwrap().contains(TRAIN));
        assert_eq!(model.requests().len(), 2);
        let texts: Vec<_> = w.outbox.sent().into_iter().map(|(_, text)| text).collect();
        assert_eq!(texts, got);
    }
}

/// An older version kept a reminder running until the chat's turn had said it. After an upgrade
/// it ends without telling the chat again.
#[test]
fn a_reminder_an_older_version_left_waiting_for_its_chat_ends_once() {
    let (w, clock, model, scheduler) = busy_reminder(TRAIN);
    let store = w.daemon.arc_store().unwrap();
    let mut row = store
        .get_record(ouro_arc::KIND_SCHEDULED_TASKS, "train")
        .unwrap()
        .unwrap();
    row.body["status"] = json!("running");
    row.body["next_run_ms"] = json!(NOW);
    row.body["claim_token"] = json!("older");
    row.body["claimed_at_ms"] = json!(NOW);
    store
        .cas_update(
            ouro_arc::KIND_SCHEDULED_TASKS,
            "train",
            row.generation,
            &row.body,
        )
        .unwrap();
    clock.advance(360_000);
    drop(scheduler);
    let scheduler =
        BackgroundScheduler::new(w.daemon.clone(), model.clone(), SchedulerConfig::default());
    let after = scheduler.tick();
    assert!(after.errors.is_empty(), "{after:?}");
    let task = store.get_scheduled_task("train").unwrap().unwrap().body;
    assert_eq!(task.status, "completed");
    w.gate.release();
    assert!(w.host.wait_idle(WAIT));
    assert_eq!(w.outbox.sent(), [(SAM_CHAT.to_owned(), TRAIN.to_owned())]);
    // The lookup, the answer, and one turn of its own for the reminder. The second look at what
    // they wrote comes before that turn, and glimpses it.
    let requests = w.model.requests();
    let turns = requests
        .iter()
        .filter(|r| !crate::quiet_looks::holds_look(r));
    assert_eq!(turns.count(), 3);
    assert_eq!(model.requests().len(), 2);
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
