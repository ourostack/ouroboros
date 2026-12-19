//! Live steering, continuity and reflection, end to end through the daemon.
//!
//! Guidance sent to a running turn reaches it before its next model step, whether a sense or
//! the Control API started the turn, and a barge-in stops it; the next turn carries the open
//! promises and the relevant past episodes on its own user message while `system` stays
//! byte-identical; and reflecting on a session keeps what it found exactly once.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{EpisodeRecord, KIND_EPISODES, KIND_OBLIGATIONS, lifecycle_open};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{
    CancelToken, Clock, Effect, ManualClock, Message, ModelEvent, ModelExecutor, StopReason,
    ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::{
    ControlConfig, ControlServer, Daemon, DaemonTurnRunner, MemoryTools, TurnRequest,
    build_sense_host, ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_mind::prompt::{TURN_CONTEXT_OPEN, turn_context_of};
use ouro_mind::reflection::SkipReason;
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::host::Host;
use ouro_sense_host::identity::BoundSender;
use ouro_sense_host::runner::{TurnReply, TurnRequest as SenseTurnRequest, TurnRunner};
use ouro_sense_host::steer::SteerError;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    BargeIn, Capabilities, ClientConfig, DeliveryReceipt, InboundParams, NullSink, OutboundParams,
    RpcError, SenseClient, SenseHandler,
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
            .wait_timeout_while(state, WAIT, |s| s.1 < me)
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
                .with_effect(Effect::Consequential, false),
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
        ClientConfig::new("imessage", token, Capabilities::default()),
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
    _dir: tempfile::TempDir,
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
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let gate = Arc::new(Gate::default());
        let tools = TripTools::new(&gate);
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_extra_tools(tools.clone()));
        let model = trip_model();
        let host = build_sense_host(
            Arc::clone(&daemon),
            model.clone(),
            LaneName::Outward,
            vec![],
        )
        .unwrap();
        let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
        let outbox = Arc::new(Outbox::default());
        let plugin = connect(&host, &token, Arc::clone(&outbox));
        Self {
            _dir: dir,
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
        let ack = self
            .plugin()
            .send_inbound(&InboundParams {
                idempotency_key: key.into(),
                transport: "imessage".into(),
                conversation_id: SAM_CHAT.into(),
                thread_id: None,
                sender_external_id: SAM_PHONE.into(),
                sent_at: 1_000,
                content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: text.into() }],
                attachments: Vec::new(),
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
    // The model saw the guidance in its next step, and the booking it had planned never ran.
    assert_eq!(
        w.outbox.wait_for(1),
        vec![(
            SAM_CHAT.to_string(),
            "re-planned with: just compare prices, don't book".to_string()
        )]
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
            energy: 0.9,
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
        let reply = self.runner.run(
            &SenseTurnRequest {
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
            },
            &mut |_| {},
        );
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
fn the_next_turn_carries_the_open_promise_and_the_relevant_episode_while_system_stays_fixed() {
    let decided = format!("We decided to use the March numbers because they are final. {PROMISE}");
    let c = Conversation::new(&[&decided, "On track: the draft goes out tomorrow morning."]);
    c.sam_says("Can you draft the quarterly report for the board?");
    // Nothing is remembered yet: the turn says who Sam is and carries no items or episodes.
    let first = c.turn_context(0);
    assert!(
        first.contains("friend_context: Sam Rivera [friend:friend-sam]"),
        "{first}"
    );
    assert!(
        !first.contains("open_items") && !first.contains("episodes:"),
        "{first}"
    );

    let reflected = c.daemon.reflect_session(SAM_SESSION).unwrap();
    assert_eq!(reflected.episodes_saved.len(), 1, "{reflected:?}");
    assert_eq!(reflected.obligations_opened.len(), 1, "{reflected:?}");
    let episode = &reflected.episodes_saved[0];
    let promise = &reflected.obligations_opened[0];
    // An older, hand-written memory of Sam's that has nothing to do with the report.
    let coffee = EpisodeRecord {
        id: "ep-harbor-coffee".into(),
        timestamp: "2026-12-01T10:00:00Z".into(),
        kind: "care_event".into(),
        summary: "Sam and the agent planned a coffee catch-up at the harbor".into(),
        why_it_mattered: "a standing ritual".into(),
        salience: "medium".into(),
        friend_ids: vec!["friend-sam".into()],
        ..EpisodeRecord::default()
    };
    c.daemon
        .arc_store()
        .unwrap()
        .put_record(
            KIND_EPISODES,
            &coffee.id,
            &serde_json::to_value(&coffee).unwrap(),
        )
        .unwrap();

    c.sam_says("Quarterly report: any progress?");
    let ctx = c.turn_context(1);
    let at = |needle: &str| {
        ctx.find(needle)
            .unwrap_or_else(|| panic!("missing `{needle}` in:\n{ctx}"))
    };
    // The promise comes first, cited and dated; then the episode this message is about, cited,
    // and not the unrelated one.
    let obligation = format!("[obligation:{promise} status=pending]");
    assert!(at("friend_context: Sam Rivera [friend:friend-sam]") < at("open_items (1"));
    assert!(at("open_items (1") < at(PROMISE.trim_end_matches('.')));
    assert!(at(PROMISE.trim_end_matches('.')) < at(&obligation));
    assert!(ctx.contains("(due: 2026-12-11)"), "{ctx}");
    assert!(at(&obligation) < at("relevant_episodes:"));
    assert!(at("relevant_episodes:") < at(&format!("[episode:{episode} 2026-12-10]")));
    assert!(
        !ctx.contains("harbor"),
        "an unrelated episode rode along:\n{ctx}"
    );

    // `system` is the same bytes on both turns and holds none of it; the first turn goes out
    // again exactly as it was first sent, its own evidence and all.
    let requests = c.model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].system, requests[1].system);
    let system: String = requests[1].system.iter().map(|b| b.text.as_str()).collect();
    for volatile in [
        "friend_context",
        "open_items",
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

#[test]
fn reflecting_twice_keeps_nothing_twice_and_a_kept_promise_closes_its_obligation() {
    let decided = format!("We decided to use the March numbers because they are final. {PROMISE}");
    let c = Conversation::new(&[
        &decided,
        "Promise kept: send you the draft tomorrow morning.\nWe decided to lead with the revenue chart because it tells the story.",
    ]);
    c.sam_says("Can you draft the quarterly report for the board?");
    let store = c.daemon.arc_store().unwrap();

    let first = c.daemon.reflect_session(SAM_SESSION).unwrap();
    assert_eq!(first.session, SAM_SESSION);
    assert_eq!(first.episodes_saved.len(), 1, "{first:?}");
    assert_eq!(first.promises.len(), 1, "{first:?}");
    let promise = &first.promises[0];
    assert_eq!(promise.quoted_snippet, PROMISE);
    assert_eq!(promise.turn_index, 1);
    assert_eq!(first.obligations_opened, vec![promise.id.clone()]);
    let opened = store
        .get_record(KIND_OBLIGATIONS, &promise.id)
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(opened["status"], "pending");
    assert_eq!(opened["content"], PROMISE);
    assert_eq!(opened["dueAt"], "2026-12-11");
    assert_eq!(opened["origin"]["friendId"], "friend-sam");
    assert_eq!(
        opened["sourceProvenance"],
        json!({"kind": "agent_promise", "source": "reflection", "ref": format!("{SAM_SESSION}#1")})
    );
    let episodes = store.session_episodes(SAM_SESSION).unwrap();
    assert_eq!(episodes.len(), 1);
    assert_eq!(episodes[0].body.id, first.episodes_saved[0]);
    assert_eq!(episodes[0].body.friend_ids, vec!["friend-sam".to_string()]);

    // Nothing new was said: a second pass writes nothing and names what already covers the turns.
    let again = c.daemon.reflect_session(SAM_SESSION).unwrap();
    assert!(
        again.episodes_saved.is_empty() && again.promises.is_empty(),
        "{again:?}"
    );
    assert!(
        again.obligations_opened.is_empty() && again.obligations_fulfilled.is_empty(),
        "{again:?}"
    );
    assert_eq!(again.skipped.len(), 1, "{again:?}");
    assert_eq!(again.skipped[0].reason, SkipReason::AlreadyReflected);
    assert_eq!(
        again.skipped[0].existing_id.as_deref(),
        Some(first.episodes_saved[0].as_str())
    );
    assert_eq!(store.session_episodes(SAM_SESSION).unwrap().len(), 1);
    assert_eq!(store.list(KIND_OBLIGATIONS).unwrap().len(), 1);

    // The same through the Control API.
    let mut server = ControlServer::start(
        Arc::clone(&c.daemon),
        c.model.clone(),
        None,
        control_config(),
    )
    .unwrap();
    let via_api = server.client().reflect_session(SAM_SESSION).unwrap();
    assert_eq!(via_api["session"], SAM_SESSION);
    assert_eq!(via_api["episodes_saved"], json!([]));
    assert_eq!(via_api["promises"], json!([]));
    assert_eq!(via_api["obligations_opened"], json!([]));
    assert_eq!(via_api["skipped"][0]["reason"], "already_reflected");
    assert_eq!(
        via_api["skipped"][0]["existingId"],
        json!(first.episodes_saved[0])
    );
    server.shutdown();

    // The session goes on and the agent keeps its promise: the next pass closes the obligation.
    c.sam_says("Thanks! How did the report come out?");
    let kept = c.daemon.reflect_session(SAM_SESSION).unwrap();
    assert_eq!(
        kept.obligations_fulfilled,
        vec![promise.id.clone()],
        "{kept:?}"
    );
    assert!(kept.obligations_opened.is_empty(), "{kept:?}");
    assert_eq!(kept.episodes_saved.len(), 1, "{kept:?}");
    let closed = store
        .get_record(KIND_OBLIGATIONS, &promise.id)
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(closed["status"], "fulfilled");
    assert_eq!(closed["latestNote"], format!("kept at {SAM_SESSION}#3"));
    assert!(closed["fulfilledAt"].is_string(), "{closed}");

    // And once more: nothing is left to keep, open or close.
    let last = c.daemon.reflect_session(SAM_SESSION).unwrap();
    assert!(
        last.episodes_saved.is_empty()
            && last.promises.is_empty()
            && last.obligations_fulfilled.is_empty(),
        "{last:?}"
    );
    assert_eq!(store.session_episodes(SAM_SESSION).unwrap().len(), 2);
    assert_eq!(store.list(KIND_OBLIGATIONS).unwrap().len(), 1);
    assert_eq!(events(&c.daemon, "daemon", "session_reflected").len(), 5);

    // A session with nothing said yet has nothing to reflect on.
    let quiet = c.daemon.reflect_session("imessage:chat-quiet").unwrap();
    assert!(quiet.episodes_saved.is_empty() && quiet.promises.is_empty());
}

const TEAMS: &str = "Tell Sam when the Teams sense is live";

/// What reflection opened before it checked for repeats: a promise said in passing in another
/// session, still open.
fn older_repeat(c: &Conversation, id: &str, content: &str) {
    let body = json!({
        "id": id,
        "origin": {"friendId": "friend-sam", "channel": "imessage", "key": "imessage:chat-older"},
        "sourceProvenance": {"kind": "agent_promise", "source": "reflection", "ref": "imessage:chat-older#1"},
        "content": content,
        "status": "pending",
        "createdAt": "2026-12-17T10:00:00Z",
        "updatedAt": "2026-12-17T10:00:00Z",
    });
    c.daemon
        .arc_store()
        .unwrap()
        .put_record(KIND_OBLIGATIONS, id, &body)
        .unwrap();
}

/// The 2026-12-18 shape: the agent tracks a promise on purpose, then says it again in passing
/// in turn after turn. Sam's open items hold one promise, and closing it closes every repeat.
#[test]
fn a_tracked_promise_and_its_casual_repeats_are_one_open_item_and_close_together() {
    let c = Conversation::new(&[
        "On it. I'll tell you when the Teams sense is live.",
        "Still wiring it up. I'll tell ya when the Teams sense is live!",
        "Almost there. I will tell you once the Teams sense is live.",
        "Nothing else for now.",
    ]);
    let tracked = c.track(json!({"action": "open", "friend": "friend-sam", "promise": TEAMS}));
    let tracked = tracked["id"].as_str().unwrap().to_string();
    c.sam_says("Can you hook up Teams?");
    c.sam_says("How is Teams going?");
    c.sam_says("Teams yet?");

    let reflected = c.daemon.reflect_session(SAM_SESSION).unwrap();
    assert_eq!(reflected.promises.len(), 3, "{reflected:?}");
    assert!(reflected.obligations_opened.is_empty(), "{reflected:?}");
    assert_eq!(reflected.obligations_covered.len(), 3, "{reflected:?}");
    assert!(
        reflected
            .obligations_covered
            .values()
            .all(|by| *by == tracked),
        "{reflected:?}"
    );
    assert_eq!(c.open_for_sam(), vec![tracked.clone()]);
    let store = c.daemon.arc_store().unwrap();
    let repeat = &reflected.promises[1].id;
    let dropped = store
        .get_record(KIND_OBLIGATIONS, repeat)
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(dropped["status"], "dropped");
    assert_eq!(dropped["duplicateOf"], json!(tracked));
    assert_eq!(dropped["latestNote"], format!("same promise as {tracked}"));
    c.sam_says("Anything else?");
    let ctx = c.turn_context(3);
    assert!(ctx.contains("open_items (1"), "{ctx}");
    let reflected_events = events(&c.daemon, "daemon", "session_reflected");
    assert_eq!(reflected_events[0].attrs["obligations_covered"], json!(3));

    // A repeat opened before reflection checked for them closes with the promise it repeats.
    older_repeat(
        &c,
        "prom-older",
        "I'll ping you once the Teams sense is live.",
    );
    let done = c.track(json!({"action": "done", "id": tracked}));
    assert_eq!(done["as"], "done", "{done}");
    assert_eq!(done["alsoClosed"], json!(["prom-older"]), "{done}");
    let older = store
        .get_record(KIND_OBLIGATIONS, "prom-older")
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(older["status"], "fulfilled");
    assert_eq!(older["latestNote"], format!("same promise as {tracked}"));
    assert!(c.open_for_sam().is_empty(), "{:?}", c.open_for_sam());

    // Closing it again sweeps a repeat left open since; with none left it changes nothing.
    older_repeat(
        &c,
        "prom-older-2",
        "I'll tell you when the Teams sense is live.",
    );
    let again = c.track(json!({"action": "cancel", "id": tracked}));
    assert_eq!(again["alsoClosed"], json!(["prom-older-2"]), "{again}");
    assert_eq!(again["note"], "already closed; closed its repeats");
    let older = store
        .get_record(KIND_OBLIGATIONS, "prom-older-2")
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(
        older["latestNote"],
        format!("cancelled: same promise as {tracked}")
    );
    assert!(older["cancelledAt"].is_string(), "{older}");
    let last = c.track(json!({"action": "done", "id": tracked}));
    assert_eq!(last["note"], "already closed; nothing changed");
    assert!(last.get("alsoClosed").is_none(), "{last}");
    assert!(c.open_for_sam().is_empty());
}

/// A promise said in one session and reported kept in another with the same friend closes.
#[test]
fn a_promise_kept_line_closes_the_same_friends_promise_from_another_session() {
    let c = Conversation::new(&[
        "I'll tell you when the Teams sense is live.",
        "Promise kept: told you the Teams sense is live.",
    ]);
    c.sam_says("Can you hook up Teams?");
    let first = c.daemon.reflect_session(SAM_SESSION).unwrap();
    assert_eq!(first.obligations_opened.len(), 1, "{first:?}");
    let promise = first.obligations_opened[0].clone();
    // A promise the agent tracks itself stays the agent's to close.
    let tracked = c.track(json!({"action": "open", "friend": "friend-sam", "promise": TEAMS}));
    let tracked = tracked["id"].as_str().unwrap().to_string();

    let other = "imessage:chat-sam-work";
    c.says(other, Some("friend-sam"), "Is Teams live?");
    let kept = c.daemon.reflect_session(other).unwrap();
    assert_eq!(
        kept.obligations_fulfilled,
        vec![promise.clone()],
        "{kept:?}"
    );
    let closed = c
        .daemon
        .arc_store()
        .unwrap()
        .get_record(KIND_OBLIGATIONS, &promise)
        .unwrap()
        .unwrap()
        .body;
    assert_eq!(closed["status"], "fulfilled");
    assert_eq!(closed["latestNote"], format!("kept at {other}#1"));
    assert_eq!(c.open_for_sam(), vec![tracked]);
}

/// A kept line closes only promises made before it in its own session, and only promises to
/// the friend the turn was with.
#[test]
fn a_promise_kept_line_never_closes_a_later_promise_or_another_friends() {
    let c = Conversation::new(&[
        "Promise kept: told you the Teams sense is live.",
        "I'll tell you when the Teams sense is live.",
        "Promise kept: told you the Teams sense is live.",
    ]);
    c.sam_says("Is Teams live?");
    c.sam_says("Tell me when the next Teams build is live.");
    let reflected = c.daemon.reflect_session(SAM_SESSION).unwrap();
    assert_eq!(reflected.obligations_opened.len(), 1, "{reflected:?}");
    assert!(reflected.obligations_fulfilled.is_empty(), "{reflected:?}");
    assert_eq!(c.open_for_sam(), reflected.obligations_opened);

    // A turn with no friend: its kept line names no one whose promises it could close.
    let stranger = "imessage:chat-unknown";
    c.says(stranger, None, "Is Teams live?");
    let none = c.daemon.reflect_session(stranger).unwrap();
    assert!(none.obligations_fulfilled.is_empty(), "{none:?}");
    assert_eq!(c.open_for_sam(), reflected.obligations_opened);

    // A promise owed to no friend closes alone.
    let body = json!({"id": "obl-v1", "content": "Tell Sam when the Teams sense is live", "status": "pending"});
    c.daemon
        .arc_store()
        .unwrap()
        .put_record(KIND_OBLIGATIONS, "obl-v1", &body)
        .unwrap();
    let done = c.track(json!({"action": "done", "id": "obl-v1"}));
    assert!(done.get("alsoClosed").is_none(), "{done}");
    assert_eq!(c.open_for_sam(), reflected.obligations_opened);
}
