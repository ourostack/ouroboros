//! What the Copilot app sends reaches the model as the person meant it, through the real
//! Ouroboros host (`ouro_sense_host::Host`, its journals and a scripted model) and a loopback
//! WebSocket client standing in for the app:
//!
//! - A steering message sent while a turn runs reaches that turn's mailbox before its next
//!   model step, instead of queuing as a turn of its own.
//! - A picture sent with no words is staged under `<bundle>/state/senses/ahp-staging`, passes
//!   the host's media checks as the daemon configures them, and reaches the model.
//! - A prompt whose only attachment can't be used is refused with the reason; with words it
//!   goes ahead and the model is told what it cannot see.
//!
//! Synthetic data only.

use base64::Engine as _;
use ouro_arc::{ArcStore, DEFAULT_QUERY_MAX_BYTES, QueryOptions, TurnStatus};
use ouro_core::exec::{CancelToken, SystemClock, Trust};
use ouro_core::policy::MemoryApprovalStore;
use ouro_core::telemetry::{MemorySink, TelemetryEvent};
use ouro_core::{
    Effect, ModelEvent, StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome,
};
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::{self, MediaPolicy};
use ouro_sense_host::runner::{
    ApprovalDecision, CoreTurnRunner, TurnReply, TurnRequest, TurnRunner,
};
use ouro_sense_host::steer;
use ouro_sense_host::transcribe::Transcriber;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{InboundParams, NullSink};
use sense_ahp::{AhpSense, AhpSenseConfig, SENSE_ID, TRANSPORT};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

/// How long to wait for what should happen; each wait ends as soon as it does. 60 s: Claude 12-29,
/// #4809, a loaded Windows runner took up to 17.4 s in 720 runs; measured.
const T: Duration = Duration::from_secs(60);
/// How long a parked turn waits to be let go: longer than the test's own waits, each up to `T`,
/// add up to. It only ends a test that failed before letting its turn go.
const PARKED: Duration = Duration::from_secs(300);
const PRIMARY_CHAT: &str = "ahp-chat:/00000000-0000-4000-8000-0000000000a1";
const TOKEN: &str = "ahp-token";
/// The app's AHP `clientId`, which the host knows as the owner's.
const CLIENT: &str = "copilot-app";

/// A valid 1x1 PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x90, 0xcf, 0xdf, 0xf2,
    0x1f, 0x00, 0x04, 0x35, 0x02, 0x42, 0x7d, 0x4c, 0x97, 0xdb, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

// ---- the app ----------------------------------------------------------------------------------

struct Ws {
    ws: WebSocket<TcpStream>,
    queue: VecDeque<Value>,
    next_id: u64,
}

impl Ws {
    /// Connects, initializes as [`CLIENT`] and subscribes to the primary chat.
    fn client(addr: SocketAddr) -> Ws {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(T)).unwrap();
        let (ws, _) = tungstenite::client(format!("ws://{addr}"), stream).unwrap();
        let mut ws = Ws {
            ws,
            queue: VecDeque::new(),
            next_id: 1,
        };
        ws.ok(
            "initialize",
            json!({"channel": "ahp-root://", "protocolVersions": ["1.0.0"], "clientId": CLIENT,
                "initialSubscriptions": [PRIMARY_CHAT]}),
        );
        ws
    }

    fn read(&mut self) -> Value {
        loop {
            match crate::next_message(&mut self.ws).expect("connection closed") {
                Message::Text(t) => return serde_json::from_str(t.as_str()).unwrap(),
                _ => continue,
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.ws.send(Message::text(frame.to_string())).unwrap();
        loop {
            let v = self.read();
            if v.get("id") == Some(&json!(id)) {
                return v;
            }
            self.queue.push_back(v);
        }
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let r = self.call(method, params);
        assert!(r.get("error").is_none(), "{method} failed: {r}");
        r["result"].clone()
    }

    fn dispatch(&mut self, seq: u64, action: Value) -> Value {
        self.call(
            "dispatchAction",
            json!({"channel": PRIMARY_CHAT, "clientSeq": seq, "action": action}),
        )
    }

    /// The next `action` notification of type `kind`, skipping others.
    fn action(&mut self, kind: &str) -> Value {
        loop {
            let v = self.queue.pop_front().unwrap_or_else(|| self.read());
            if v["method"] == "action" && v["params"]["action"]["type"] == kind {
                return v["params"].clone();
            }
        }
    }

    /// The primary chat's finished turns, from a fresh snapshot.
    fn turns(&mut self) -> Vec<Value> {
        let snap = self.ok("subscribe", json!({"channel": PRIMARY_CHAT}));
        snap["snapshot"]["state"]["turns"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
}

fn message(text: &str, attachments: &[Value]) -> Value {
    json!({"text": text, "origin": {"kind": "user"}, "attachments": attachments})
}

fn prompt(id: &str, text: &str, attachments: &[Value]) -> Value {
    json!({"type": "chat/turnStarted", "turnId": id, "startedAt": "2026-01-01T00:00:00.000Z",
        "message": message(text, attachments)})
}

/// A file the app sends inline, as it sends a pasted picture.
fn inline_file(label: &str, content_type: &str, bytes: &[u8]) -> Value {
    json!({"type": "embeddedResource", "label": label, "displayKind": "image",
        "contentType": content_type,
        "data": base64::engine::general_purpose::STANDARD.encode(bytes)})
}

// ---- the host ---------------------------------------------------------------------------------

/// A bundle with the real host and the AHP sense connected to it, set up the way the daemon
/// and `ouro-v2 doctor`'s start command set them up.
struct Rig {
    bundle: tempfile::TempDir,
    host: Host,
    store: ArcStore,
    sink: Arc<MemorySink>,
    /// The media policy the host checks attachments with.
    policy: MediaPolicy,
    sense: Option<AhpSense>,
}

impl Rig {
    fn start(runner: Arc<dyn TurnRunner>) -> Rig {
        Self::start_in(tempfile::tempdir().unwrap(), runner, |_| {})
    }

    fn start_in(
        bundle: tempfile::TempDir,
        runner: Arc<dyn TurnRunner>,
        configure: impl FnOnce(&mut MediaPolicy),
    ) -> Rig {
        let state = bundle.path().join("state");
        std::fs::create_dir_all(state.join("media")).unwrap();
        // The daemon's policy: its own staging root, plus the folders senses stage under.
        let mut policy = MediaPolicy::new(&state.join("media"));
        policy.extra_staging_roots.push(state.join("senses"));
        configure(&mut policy);
        let mut config = HostConfig::new("testagent", policy.clone());
        config.senses = vec![SenseBinding::new(
            SENSE_ID,
            TOKEN,
            vec![TransportBinding {
                transport: TRANSPORT.into(),
                trust_ceiling: Trust::Family,
            }],
            true,
        )];
        let store = ArcStore::open_bundle(bundle.path()).unwrap();
        let friends = StaticFriends(vec![FriendRecord {
            admission_state: None,
            kind: None,
            id: "owner".into(),
            name: "Owner".into(),
            trust_level: Trust::Family,
            external_ids: vec![ExternalId {
                provider: TRANSPORT.into(),
                external_id: CLIENT.into(),
                tenant_id: None,
            }],
        }]);
        let sink = Arc::new(MemorySink::default());
        let host = Host::new(HostParts {
            config,
            store: store.clone(),
            friends: Arc::new(friends),
            runner,
            clock: Arc::new(SystemClock),
            telemetry: sink.clone(),
        });
        let h = host.clone();
        let connector = move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let h = h.clone();
            std::thread::spawn(move || h.serve_connection(host_end));
            Ok(plugin_end)
        };
        let mut cfg = AhpSenseConfig::new(TOKEN, "127.0.0.1:0".parse().unwrap());
        // Where `ouro-v2 doctor` says to keep the state file; no staging folder is named, so
        // attachments stage in `state/senses/ahp-staging` beside it.
        cfg.hub.state_file = Some(state.join("senses").join("ahp").join("state.json"));
        let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
        assert!(sense.client().wait_connected(T));
        Rig {
            bundle,
            host,
            store,
            sink,
            policy,
            sense: Some(sense),
        }
    }

    fn addr(&self) -> SocketAddr {
        self.sense.as_ref().unwrap().local_addr()
    }

    fn staging(&self) -> PathBuf {
        self.bundle
            .path()
            .join("state")
            .join("senses")
            .join("ahp-staging")
    }

    /// The host's own events called `name`, in order.
    fn host_events(&self, name: &str) -> Vec<TelemetryEvent> {
        self.sink
            .events()
            .into_iter()
            .filter(|e| e.component == "sense_host" && e.name == name)
            .collect()
    }

    fn wait_for(&self, what: &str, cond: impl Fn() -> bool) {
        let end = Instant::now() + T;
        while Instant::now() < end {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    /// The host's journal key for an AHP item (`t1`, `pending:s1`).
    fn key(item: &str) -> String {
        format!("{SENSE_ID}:{TRANSPORT}:ahp:{PRIMARY_CHAT}:{item}")
    }

    fn status(&self, item: &str) -> Option<TurnStatus> {
        self.store
            .turn_attempt(&Self::key(item))
            .unwrap()
            .map(|t| t.status)
    }

    /// The inbound the host journaled for an AHP item, as the sense sent it.
    fn journaled(&self, item: &str) -> Option<InboundParams> {
        let sql = format!(
            "SELECT payload FROM inbound_journal WHERE idempotency_key = '{}'",
            Self::key(item)
        );
        let found = self
            .store
            .query_readonly(
                &sql,
                QueryOptions {
                    max_rows: 1,
                    max_bytes: DEFAULT_QUERY_MAX_BYTES,
                    without_blocked: false,
                },
            )
            .unwrap();
        let raw = found.rows.first()?.get("payload")?.as_str()?.to_string();
        let payload: Value = serde_json::from_str(&raw).unwrap();
        Some(serde_json::from_value(payload["params"].clone()).unwrap())
    }

    fn shutdown(mut self) {
        if let Some(sense) = self.sense.take() {
            sense.shutdown();
        }
    }
}

fn core_runner(model: Arc<ScriptedModel>, tools: Arc<dyn ToolExecutor>) -> CoreTurnRunner {
    CoreTurnRunner::new(
        "testagent",
        "outward",
        "m",
        model,
        tools,
        Arc::new(MemoryApprovalStore::default()),
        Arc::new(MemorySink::default()),
    )
}

/// Runs turns with the core turn loop and keeps every request the host made, media included.
struct Recording {
    inner: CoreTurnRunner,
    requests: Mutex<Vec<TurnRequest>>,
}

impl TurnRunner for Recording {
    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        self.requests.lock().unwrap().push(req.clone());
        self.inner.run(req, on_delta)
    }

    fn resume(&self, session_id: &str, d: &ApprovalDecision, cancel: &CancelToken) -> TurnReply {
        self.inner.resume(session_id, d, cancel)
    }
}

struct NoTools;

impl ToolExecutor for NoTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        Vec::new()
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        panic!("no tool should run, but {} did", call.name)
    }
}

/// A model that answers every step by repeating what the person said last.
fn echo_model() -> Arc<ScriptedModel> {
    Arc::new(ScriptedModel::new(Box::new(|req, _| {
        let heard = req
            .messages
            .last()
            .map(ouro_core::Message::text)
            .unwrap_or_default();
        Ok(vec![
            ModelEvent::TextDelta(format!("heard: {heard}")),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    })))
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
        let (_state, wait) = self.cv.wait_timeout_while(state, T, |s| s.0 < n).unwrap();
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

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    files
}

// ---- tests ------------------------------------------------------------------------------------

#[test]
fn a_steering_message_reaches_the_running_turn_before_its_next_step() {
    let gate = Arc::new(Gate::default());
    let tools = Arc::new(TripTools {
        gate: gate.clone(),
        ran: Mutex::default(),
    });
    // Step one looks options up and books one; step two answers with what the person said
    // last.
    let model = Arc::new(ScriptedModel::new(Box::new(|req, call| {
        Ok(if call == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("t1", "lookup", json!({}))),
                ModelEvent::Block(ouro_core::ContentBlock::tool_use("t2", "book", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            let heard = req
                .messages
                .last()
                .map(ouro_core::Message::text)
                .unwrap_or_default();
            vec![
                ModelEvent::TextDelta(format!("re-planned with: {heard}")),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        })
    })));
    let rig = Rig::start(Arc::new(core_runner(model.clone(), tools.clone())));
    let mut app = Ws::client(rig.addr());

    let r = app.dispatch(1, prompt("t1", "find a table for tonight and book it", &[]));
    assert!(r.get("error").is_none(), "{r}");
    // The turn is in its first step: the lookup is running and the booking is next.
    gate.wait_reached(1);
    let r = app.dispatch(
        2,
        json!({"type": "chat/pendingMessageSet", "kind": "steering", "id": "s1",
            "message": message("just compare prices, don't book", &[])}),
    );
    assert!(r.get("error").is_none(), "{r}");
    let removed = app.action("chat/pendingMessageRemoved");
    assert_eq!(removed["action"]["kind"], "steering");
    assert_eq!(removed["action"]["id"], "s1");

    // The host took it into the running turn's mailbox: steered, not queued behind the turn.
    rig.wait_for("the host to steer the running turn", || {
        !rig.host_events("turn_steered").is_empty()
    });
    let steered: Vec<Value> = rig
        .host_events("turn_steered")
        .iter()
        .map(|e| e.attrs["count"].clone())
        .collect();
    assert_eq!(steered, vec![json!(1)]);
    assert_eq!(model.call_count(), 1, "the turn is still on its first step");
    let active = rig.host.active_turns_snapshot();
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(
        (
            active[0].transport.as_str(),
            active[0].conversation_id.as_str(),
            active[0].queued_count,
            active[0].steerable
        ),
        (TRANSPORT, PRIMARY_CHAT, 0, true),
        "nothing waits behind the running turn"
    );

    gate.release();
    assert_eq!(app.action("chat/turnComplete")["action"]["turnId"], "t1");
    assert!(rig.host.wait_idle(T));

    // The model read the guidance as the person's words in its second step, and the booking
    // it had planned never ran.
    let heard = "just compare prices, don't book";
    assert_eq!(model.call_count(), 2);
    assert_eq!(model.requests()[1].messages.last().unwrap().text(), heard);
    assert_eq!(*tools.ran.lock().unwrap(), vec!["lookup".to_string()]);
    // One turn answered both, in the app and in the host's journal.
    let turns = app.turns();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(turns[0]["id"], "t1");
    assert_eq!(turns[0]["state"], "complete");
    assert_eq!(
        turns[0]["responseParts"][0]["content"],
        format!("re-planned with: {heard}")
    );
    assert_eq!(rig.status("t1"), Some(TurnStatus::Completed));
    assert_eq!(rig.status("pending:s1"), Some(TurnStatus::Completed));
    // The steering message asked in the host's own terms.
    let sent = rig.journaled("pending:s1").unwrap();
    assert_eq!(sense_ahp::STEER_MODE, steer::STEER_MODE);
    assert_eq!(sent.transport_meta["mode"], steer::STEER_MODE);
    assert_eq!(steer::guidance(&sent).as_deref(), Some(heard));
    // The prompt the client sent as a turn of its own says so, in the host's terms.
    assert_eq!(sense_ahp::QUEUE_MODE, steer::QUEUE_MODE);
    assert_eq!(
        rig.journaled("t1").unwrap().transport_meta["mode"],
        steer::QUEUE_MODE
    );
    rig.shutdown();
}

#[test]
fn a_picture_with_no_words_is_staged_checked_by_the_host_and_seen_by_the_model() {
    let model = Arc::new(ScriptedModel::new(Box::new(|_, _| {
        Ok(vec![
            ModelEvent::TextDelta("A one-pixel picture.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    })));
    let runner = Arc::new(Recording {
        inner: core_runner(model.clone(), Arc::new(NoTools)),
        requests: Mutex::default(),
    });
    let rig = Rig::start(runner.clone());
    let mut app = Ws::client(rig.addr());

    let picture = inline_file("whiteboard.png", "image/png", PNG);
    let r = app.dispatch(1, prompt("t1", "", &[picture]));
    assert!(r.get("error").is_none(), "a picture alone is a prompt: {r}");
    assert_eq!(app.action("chat/turnComplete")["action"]["turnId"], "t1");
    assert!(rig.host.wait_idle(T));

    // Staged byte for byte under the bundle's state/senses/ahp-staging.
    let files = files_in(&rig.staging());
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(std::fs::read(&files[0]).unwrap(), PNG);

    // The host accepted it under its policy and gave the turn the picture to show the model.
    assert!(rig.host_events("media_rejected").is_empty());
    let requests = runner.requests.lock().unwrap();
    let [req] = requests.as_slice() else {
        panic!("one turn: {}", requests.len())
    };
    let [picture] = req.media.as_slice() else {
        panic!("one picture: {:?}", req.media)
    };
    assert!(picture.handle.starts_with("attachment:ahp:"), "{picture:?}");
    assert_eq!(picture.mime, "image/png");
    assert_eq!(picture.bytes, PNG.len() as u64);
    assert_eq!(picture.name.as_deref(), Some("whiteboard.png"));
    assert!(
        picture.vlm_safe,
        "small enough to show a vision model as-is"
    );
    assert_eq!(picture.original, files[0].canonicalize().unwrap());
    // The model was told about it: the turn's only words are the host's note for it.
    let note = format!(
        "[attachment {} \"whiteboard.png\" image/png {} bytes at {}]",
        picture.handle,
        PNG.len(),
        picture.original.display()
    );
    assert_eq!(req.text.trim(), note);
    assert_eq!(model.call_count(), 1);
    let seen = model.requests()[0].messages.last().unwrap().text();
    assert_eq!(seen.trim(), note);

    // What the sense sent passes the host's media checks on its own, and carries no data.
    let sent = rig.journaled("t1").unwrap();
    assert!(sent.content_blocks.is_empty(), "no blank words");
    let [att] = sent.attachments.as_slice() else {
        panic!("one attachment: {:?}", sent.attachments)
    };
    assert_eq!(att.handle, picture.handle);
    let checked = media::validate(&rig.policy, TRANSPORT, att).unwrap();
    assert!(checked.vlm_safe);
    assert_eq!(checked.original, picture.original);
    let summary = &sent.transport_meta["ahp"]["attachments"][0];
    assert_eq!(summary["handle"], picture.handle.as_str());
    assert!(summary.get("data").is_none());

    // The app shows the reply in the turn the picture started.
    let turns = app.turns();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(
        turns[0]["responseParts"][0]["content"],
        "A one-pixel picture."
    );
    assert_eq!(rig.status("t1"), Some(TurnStatus::Completed));
    drop(requests);
    rig.shutdown();
}

#[derive(Debug, Default)]
struct Ear(AtomicBool);

impl Transcriber for Ear {
    fn ready(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn set_up(&self) -> Result<(), String> {
        self.ready().then_some(()).ok_or("offline".into())
    }

    fn transcribe(&self, _: &Path) -> Result<String, String> {
        self.set_up()?;
        Ok("call me back".into())
    }
}

fn voice_note() -> Value {
    inline_file("note.m4a", "audio/mp4", b"\0\0\0\x1cftypM4A \0\0\0\0")
}

fn voice_rig(bundle: tempfile::TempDir, ear: &Arc<Ear>) -> Rig {
    let runner = Arc::new(core_runner(echo_model(), Arc::new(NoTools)));
    Rig::start_in(bundle, runner, |media| {
        media.transcriber = Some(ear.clone());
        media.set_up_retry = Duration::from_millis(10);
    })
}

fn send_file(rig: &Rig, app: &mut Ws, seq: u64, id: &str, file: Value) -> String {
    let r = app.dispatch(seq, prompt(id, "", &[file]));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(app.action("chat/turnComplete")["action"]["turnId"], id);
    assert!(rig.host.wait_idle(T));
    let turns = app.turns();
    turns.last().unwrap()["responseParts"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn follow_ups(rig: &Rig) -> Vec<Value> {
    rig.store
        .query_readonly(
            "SELECT json_extract(payload, '$.params.transport_meta.ahp.item_id') AS item \
             FROM inbound_journal WHERE json_extract(payload, '$.params.transport_meta.late_transcript') \
             ORDER BY seq",
            QueryOptions::default(),
        )
        .unwrap()
        .rows
}

#[test]
fn repeated_voice_note_is_heard_in_the_second_message_when_ready() {
    let ear = Arc::new(Ear::default());
    let rig = voice_rig(tempfile::tempdir().unwrap(), &ear);
    let mut app = Ws::client(rig.addr());
    let first = send_file(&rig, &mut app, 1, "t1", voice_note());
    assert!(first.contains("will follow by itself"), "{first}");
    ear.0.store(true, Ordering::SeqCst);
    app.action("chat/turnComplete");
    assert!(rig.host.wait_idle(T));
    let second = send_file(&rig, &mut app, 2, "t2", voice_note());
    assert!(second.contains("call me back"), "{second}");
    assert!(!second.contains("will follow"), "{second}");
    assert_eq!(follow_ups(&rig), [json!({"item": "t1"})]);
    assert_eq!(app.turns().len(), 3);
    rig.shutdown();
}

#[test]
fn repeated_video_is_heard_again_when_the_preview_tool_arrives() {
    static PREVIEW_READY: AtomicBool = AtomicBool::new(false);
    let runner = Arc::new(core_runner(echo_model(), Arc::new(NoTools)));
    let rig = Rig::start_in(tempfile::tempdir().unwrap(), runner, |media| {
        media.transcriber = Some(Arc::new(Ear(AtomicBool::new(true))));
        media.set_up_retry = Duration::from_millis(10);
        media.get_ffmpeg = Some(|| Err("offline".into()));
        media.ffmpeg = || {
            if !PREVIEW_READY.load(Ordering::SeqCst) {
                return Err("offline".into());
            }
            // Signal readiness without launching real tools or decoding a recording.
            Ok(ouro_sense_host::preview::Ffmpeg {
                ffmpeg: PathBuf::new(),
                ffprobe: PathBuf::new(),
                timeout: T,
            })
        };
    });
    let mut app = Ws::client(rig.addr());
    let video = inline_file("note.mov", "video/quicktime", b"\0\0\0\x14ftypqt  \0\0\0\0");
    let first = send_file(&rig, &mut app, 1, "v1", video.clone());
    PREVIEW_READY.store(true, Ordering::SeqCst);
    assert!(
        first.contains("call me back") && first.contains("will follow"),
        "{first}"
    );
    app.action("chat/turnComplete");
    assert!(rig.host.wait_idle(T));
    let second = send_file(&rig, &mut app, 2, "v2", video);
    assert!(
        second.contains("call me back") && !second.contains("will follow"),
        "{second}"
    );
    assert_eq!(follow_ups(&rig), [json!({"item": "v1"})]);
    rig.shutdown();
}

#[test]
#[cfg(target_os = "linux")]
fn repeated_photo_waiting_twice_follows_each_message_once() {
    static READY: AtomicBool = AtomicBool::new(false);
    let runner = Arc::new(core_runner(echo_model(), Arc::new(NoTools)));
    let rig = Rig::start_in(tempfile::tempdir().unwrap(), runner, |media| {
        media.set_up_retry = Duration::from_millis(10);
        media.get_ffmpeg = Some(|| Err("offline".into()));
        media.ffmpeg = || {
            if !READY.load(Ordering::SeqCst) {
                return Err("offline".into());
            }
            Ok(ouro_sense_host::preview::Ffmpeg {
                ffmpeg: PathBuf::new(),
                ffprobe: PathBuf::new(),
                timeout: T,
            })
        };
    });
    let mut app = Ws::client(rig.addr());
    let photo = inline_file("photo.heic", "image/heic", b"\0\0\0\x18ftypheic\0\0\0\0");
    for (seq, id) in [(1, "p1"), (2, "p2")] {
        let reply = send_file(&rig, &mut app, seq, id, photo.clone());
        assert!(
            reply.contains("[image:") && reply.contains("will follow"),
            "{reply}"
        );
    }
    let first = rig.journaled("p1").unwrap();
    assert_eq!(first.attachments, rig.journaled("p2").unwrap().attachments);
    assert!(
        rig.sense
            .as_ref()
            .unwrap()
            .client()
            .send_inbound(&first)
            .unwrap()
            .duplicate
    );
    let pending = follow_ups(&rig);
    READY.store(true, Ordering::SeqCst);
    for _ in &pending {
        app.action("chat/turnComplete");
    }
    assert_eq!(pending, [json!({"item": "p1"}), json!({"item": "p2"})]);
    assert!(rig.host.wait_idle(T));
    rig.shutdown();
}

#[test]
fn repeated_voice_note_waiting_twice_follows_each_message_once_even_on_redelivery() {
    let ear = Arc::new(Ear::default());
    let rig = voice_rig(tempfile::tempdir().unwrap(), &ear);
    let mut app = Ws::client(rig.addr());
    for (seq, id) in [(1, "t1"), (2, "t2")] {
        let reply = send_file(&rig, &mut app, seq, id, voice_note());
        assert!(reply.contains("will follow by itself"), "{reply}");
    }
    let first = rig.journaled("t1").unwrap();
    assert_eq!(first.attachments, rig.journaled("t2").unwrap().attachments);
    let client = rig.sense.as_ref().unwrap().client();
    assert!(client.send_inbound(&first).unwrap().duplicate);
    let pending = follow_ups(&rig);
    ear.0.store(true, Ordering::SeqCst);
    for _ in &pending {
        app.action("chat/turnComplete");
    }
    assert_eq!(pending, [json!({"item": "t1"}), json!({"item": "t2"})]);
    assert!(client.send_inbound(&first).unwrap().duplicate);
    assert!(rig.host.wait_idle(T));
    let turns = app.turns();
    assert_eq!(turns.len(), 4, "{turns:?}");
    for turn in &turns[2..] {
        let reply = turn["responseParts"][0]["content"].as_str().unwrap();
        assert!(reply.contains("call me back"), "{reply}");
    }
    rig.shutdown();
}

#[test]
fn repeated_voice_note_replay_keeps_one_follow_up_per_turn_and_pending_message() {
    for legacy in [false, true] {
        for origin in [Origin::Turn, Origin::Queued, Origin::Steering] {
            restart_with_follow_up(legacy, origin);
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Origin {
    Turn,
    Queued,
    Steering,
}

fn restart_with_follow_up(legacy: bool, origin: Origin) {
    // Both messages arrived before the first follow-up was journaled.
    let bundle = tempfile::tempdir().unwrap();
    let stager = sense_ahp::Stager::new(Some(bundle.path().join("state/media")));
    let msg = serde_json::from_value(message("", &[voice_note()])).unwrap();
    let mut source = sense_ahp::PromptSource {
        chat: PRIMARY_CHAT,
        client_id: CLIENT,
        client_seq: Some(1),
        item_id: "t1",
        pending: !matches!(origin, Origin::Turn),
        steer: matches!(origin, Origin::Steering),
        sent_at: 1,
    };
    let staged = stager.stage(&msg);
    let original = sense_ahp::inbound_for(&source, &msg, &staged);
    // Delivery metadata can change; the turn and pending message have different journal keys.
    source.client_seq = None;
    let mut late = sense_ahp::inbound_for(&source, &msg, &staged);
    source.pending = !source.pending;
    source.steer = false;
    let other = sense_ahp::inbound_for(&source, &msg, &staged);
    let handle = &original.attachments[0].handle;
    late.idempotency_key = if legacy {
        format!("heard:{handle}")
    } else {
        format!("heard:{}:{handle}", original.idempotency_key)
    };
    let steering = matches!(origin, Origin::Steering);
    let mut expected = vec![format!("{SENSE_ID}:{TRANSPORT}:{}", late.idempotency_key)];
    if !steering {
        expected.push(format!(
            "{SENSE_ID}:{TRANSPORT}:heard:{}:{handle}",
            other.idempotency_key
        ));
    }
    late.transport_meta["late_transcript"] = json!(true);
    late.content_blocks = vec![ouro_sense_sdk::ContentBlock::Text {
        text: "[what is in the voice note they sent earlier]".into(),
    }];
    let store = ArcStore::open_bundle(bundle.path()).unwrap();
    // Steering can read its file ahead of the earlier turn. That turn finished before
    // the crash, leaving just the steering message and its transcript to replay.
    let mut messages = [original, other, late];
    if steering {
        messages.swap(0, 1);
    }
    for p in messages {
        let key = format!("{SENSE_ID}:{TRANSPORT}:{}", p.idempotency_key);
        let event = ouro_arc::InboundEvent {
            transport: TRANSPORT,
            idempotency_key: &key,
            payload: &json!({"sense_id": SENSE_ID, "key": key, "params": p, "bound_approval": null}),
        };
        store.record_inbound(&event, 1).unwrap();
    }
    if steering {
        store.complete_turn(&Rig::key("t1")).unwrap();
    }
    drop(store);

    let ear = Arc::new(Ear::default());
    let rig = voice_rig(bundle, &ear);
    rig.wait_for("the original messages to finish", || {
        rig.status("t1") == Some(TurnStatus::Completed)
            && rig.status("pending:t1") == Some(TurnStatus::Completed)
    });
    let mut app = Ws::client(rig.addr());
    let pending = follow_ups(&rig);
    ear.0.store(true, Ordering::SeqCst);
    for _ in &pending {
        app.action("chat/turnComplete");
    }
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        pending.len(),
        expected.len(),
        "legacy={legacy}, origin={origin:?}"
    );
    for key in expected {
        let turn = rig.store.turn_attempt(&key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Completed, "{key}");
        assert_eq!(turn.attempts, 1, "{key}");
    }
    let turns = app.turns();
    assert_eq!(turns.len(), 2 * pending.len(), "{turns:?}");
    for turn in &turns[pending.len()..] {
        let reply = turn["responseParts"][0]["content"].as_str().unwrap();
        assert!(reply.contains("call me back"), "{reply}");
    }
    let next = send_file(&rig, &mut app, 2, "t2", voice_note());
    assert!(
        next.contains("call me back") && !next.contains("will follow"),
        "{next}"
    );
    rig.shutdown();
}

#[test]
fn an_attachment_that_cannot_be_used_is_refused_alone_and_noted_with_words() {
    let model = echo_model();
    let rig = Rig::start(Arc::new(core_runner(model.clone(), Arc::new(NoTools))));
    let mut app = Ws::client(rig.addr());
    let archive = inline_file("fake.png", "image/png", b"not a picture");

    // Alone, it is refused with the reason, and nothing reaches the host.
    let r = app.dispatch(1, prompt("t1", "", std::slice::from_ref(&archive)));
    let error = r["error"]["message"].as_str().unwrap_or_default();
    assert!(
        error.contains(
            "the prompt has no text and none of its attachments can be used: \"fake.png\" its \
             content is not the image/png it claims to be"
        ),
        "{r}"
    );
    assert!(rig.journaled("t1").is_none());

    // With words, the prompt goes ahead and the model reads why it cannot see the file.
    let r = app.dispatch(2, prompt("t2", "can you open this?", &[archive]));
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(app.action("chat/turnComplete")["action"]["turnId"], "t2");
    assert!(rig.host.wait_idle(T));
    let seen = model.requests()[0].messages.last().unwrap().text();
    assert_eq!(
        seen,
        "can you open this?\n[attachment \"fake.png\" could not be received: its content \
         is not the image/png it claims to be]"
    );
    let sent = rig.journaled("t2").unwrap();
    assert!(sent.attachments.is_empty());
    assert_eq!(
        sent.transport_meta["attachment_errors"][0]["reason"],
        "its content is not the image/png it claims to be"
    );
    assert!(!rig.staging().exists(), "nothing was staged");
    rig.shutdown();
}
