//! A steering message is never dropped on its way to the host. A scripted stand-in for the
//! Ouroboros host answers each `sense.inbound` the way a test says (take it, refuse it with a
//! Sense Protocol code, or hold the answer), and an app on a real loopback WebSocket sees what
//! the Copilot app would: the message stays the chat's pending `steeringMessage` until the
//! host takes it; a failure is shown in the running turn; a message the host could not take
//! runs when that turn ends. A queued message and the answer to an approval are held to the
//! same. Synthetic data only.

use base64::Engine as _;
use ouro_sense_sdk::transport::{Connection, Connector, FrameReader, FrameWriter, duplex};
use ouro_sense_sdk::{
    ClientError, ContentBlock, Frame, HandshakeResult, InboundParams, Limits, NullSink, RpcError,
    code, method,
};
use sense_ahp::{AhpSense, AhpSenseConfig, QUEUE_MODE, STEER_MODE};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io;
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tungstenite::{Message, WebSocket};

const T: Duration = Duration::from_secs(60);
const PRIMARY_CHAT: &str = "ahp-chat:/00000000-0000-4000-8000-0000000000a1";
const NONCE: &str = "steering-ack";
const STEER: &str = "keep it short";

/// A valid 1x1 PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x90, 0xcf, 0xdf, 0xf2,
    0x1f, 0x00, 0x04, 0x35, 0x02, 0x42, 0x7d, 0x4c, 0x97, 0xdb, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

fn lock<V>(m: &Mutex<V>) -> MutexGuard<'_, V> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- the host ---------------------------------------------------------------------------------

/// How the stand-in host answers one `sense.inbound`.
#[derive(Debug, Clone, Copy)]
enum Answer {
    /// Takes it: `{"accepted": true}`.
    Ack,
    /// Refuses it with this Sense Protocol error code.
    Refuse(i64),
    /// Answers, but does not accept it: `{"accepted": false}`.
    NotAccepted,
    /// Does not answer until the test calls [`Host::answer`].
    Hold,
}

struct HostState {
    to_sense: Mutex<Option<FrameWriter>>,
    script: Mutex<VecDeque<Answer>>,
    otherwise: Mutex<Answer>,
    /// How each answer to an approval is answered, whatever the script says.
    approvals: Mutex<Answer>,
    inbound: Sender<(u64, InboundParams)>,
    responses: Sender<(u64, Result<Value, RpcError>)>,
}

impl HostState {
    fn send(&self, frame: &Frame) {
        let mut writer = lock(&self.to_sense);
        writer
            .as_mut()
            .expect("the sense is connected")
            .send(frame)
            .unwrap();
    }

    fn reply(&self, id: u64, answer: Answer) {
        let frame = match answer {
            Answer::Ack => Frame::ok(
                id,
                &json!({"accepted": true, "duplicate": false, "seq": id}),
            ),
            Answer::NotAccepted => Frame::ok(id, &json!({"accepted": false, "duplicate": false})),
            Answer::Refuse(c) => Frame::err(id, RpcError::new(c, refusal(c))),
            Answer::Hold => return,
        };
        self.send(&frame);
    }
}

/// What the stand-in says when it refuses; the real host says "too many turns queued" when
/// its queue is full.
fn refusal(c: i64) -> &'static str {
    match c {
        code::BACKPRESSURE => "too many turns queued",
        code::RETRYABLE => "busy, try again",
        _ => "this conversation takes no steering",
    }
}

/// The reason a refusal with code `c` is given as.
fn refused(c: i64) -> String {
    ClientError::Rejected(RpcError::new(c, refusal(c))).to_string()
}

/// Stands in for the Ouroboros host on an in-memory Sense Protocol link.
struct Host {
    state: Arc<HostState>,
    inbound: Receiver<(u64, InboundParams)>,
    responses: Receiver<(u64, Result<Value, RpcError>)>,
    seq: AtomicU64,
}

struct Link(Arc<HostState>);

impl Connector for Link {
    fn connect(&self) -> io::Result<Connection> {
        let (sense_end, host_end) = duplex();
        let state = Arc::clone(&self.0);
        std::thread::spawn(move || serve(&state, host_end));
        Ok(sense_end)
    }
}

/// Accepts the handshake, then records every `sense.inbound` and answers it from the script.
fn serve(state: &HostState, conn: Connection) {
    let Connection { reader, writer, .. } = conn;
    let mut frames = FrameReader::new(reader, 4 * 1024 * 1024);
    let Ok(Some(Frame::Request { id, .. })) = frames.next_frame() else {
        return;
    };
    *lock(&state.to_sense) = Some(FrameWriter::new(writer));
    let hello = HandshakeResult {
        agent_id: "stand-in".into(),
        session_nonce: NONCE.into(),
        limits: Limits::default(),
        paused: false,
        outbound_recovery: false,
    };
    state.send(&Frame::ok(id, &hello));
    while let Ok(Some(frame)) = frames.next_frame() {
        match frame {
            Frame::Request {
                id,
                method: m,
                params,
            } if m == method::INBOUND => {
                let params: InboundParams = serde_json::from_value(params).unwrap();
                let answer = if is_approval(&params) {
                    *lock(&state.approvals)
                } else {
                    let scripted = lock(&state.script).pop_front();
                    scripted.unwrap_or(*lock(&state.otherwise))
                };
                let _ = state.inbound.send((id, params));
                state.reply(id, answer);
            }
            Frame::Response { id, outcome } => {
                let _ = state.responses.send((id, outcome));
            }
            _ => {}
        }
    }
}

fn is_approval(params: &InboundParams) -> bool {
    matches!(
        params.content_blocks.as_slice(),
        [ContentBlock::ApprovalAnswer { .. }]
    )
}

impl Host {
    fn new() -> (Host, Link) {
        let (inbound_tx, inbound) = mpsc::channel();
        let (responses_tx, responses) = mpsc::channel();
        let state = Arc::new(HostState {
            to_sense: Mutex::new(None),
            script: Mutex::new(VecDeque::new()),
            otherwise: Mutex::new(Answer::Ack),
            approvals: Mutex::new(Answer::Ack),
            inbound: inbound_tx,
            responses: responses_tx,
        });
        let host = Host {
            state: Arc::clone(&state),
            inbound,
            responses,
            seq: AtomicU64::new(1),
        };
        (host, Link(state))
    }

    /// Answers the next `sense.inbound` frames in this order, then as `otherwise` says.
    fn script(&self, answers: &[Answer]) {
        lock(&self.state.script).extend(answers.iter().copied());
    }

    /// How each `sense.inbound` past the script is answered.
    fn otherwise(&self, answer: Answer) {
        *lock(&self.state.otherwise) = answer;
    }

    /// How each answer to an approval is answered.
    fn approvals(&self, answer: Answer) {
        *lock(&self.state.approvals) = answer;
    }

    /// The next `sense.inbound` the sense sent, with its request id.
    fn next_inbound(&self) -> (u64, InboundParams) {
        self.inbound
            .recv_timeout(T)
            .expect("the sense sent a sense.inbound")
    }

    /// Every `sense.inbound` sent so far that the test has not read.
    fn sent(&self) -> Vec<InboundParams> {
        self.inbound.try_iter().map(|(_, p)| p).collect()
    }

    /// Answers a `sense.inbound` the script held.
    fn answer(&self, id: u64, answer: Answer) {
        self.state.reply(id, answer);
    }

    /// Ouroboros's whole reply to the chat, which ends the running turn; returns once the
    /// sense has taken it.
    fn reply_to_chat(&self, key: &str, text: &str) {
        self.push(key, text, None);
    }

    /// Asks the chat to approve something.
    fn ask_approval(&self, key: &str) {
        let card = json!({"title": "Approval needed", "body": "Run `deploy` on the demo app",
            "actions": [
                {"id": "approve", "label": "Approve", "style": "primary", "approval_digest": "d1"},
                {"id": "deny", "label": "Deny", "style": "destructive", "approval_digest": "d1"}]});
        self.push(key, "Approval needed (text copy)", Some(card));
    }

    fn push(&self, key: &str, text: &str, card: Option<Value>) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let mut params = json!({"nonce": NONCE, "seq": seq, "idempotency_key": key,
            "transport": "ahp", "conversation_id": PRIMARY_CHAT, "kind": "message", "text": text});
        if let Some(card) = card {
            params["composed_ui"] = card;
        }
        self.state.send(&Frame::Request {
            id: seq,
            method: method::OUTBOUND.into(),
            params,
        });
        loop {
            let (id, outcome) = self
                .responses
                .recv_timeout(T)
                .expect("the sense answered the outbound");
            if id == seq {
                assert!(outcome.is_ok(), "{outcome:?}");
                return;
            }
        }
    }
}

// ---- the app ----------------------------------------------------------------------------------

/// The Copilot app's side: one AHP client subscribed to the primary chat.
struct App {
    ws: WebSocket<TcpStream>,
    /// Frames read past while waiting for an answer, oldest first.
    queue: VecDeque<Value>,
    /// Every action the sense sent, oldest first.
    log: Vec<Value>,
    next_id: u64,
    client_seq: u64,
}

impl App {
    fn connect(sense: &AhpSense) -> App {
        let addr = sense.local_addr();
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(T)).unwrap();
        let (ws, _) = tungstenite::client(format!("ws://{addr}"), stream).unwrap();
        let mut app = App {
            ws,
            queue: VecDeque::new(),
            log: Vec::new(),
            next_id: 1,
            client_seq: 0,
        };
        app.ok(
            "initialize",
            json!({"channel": "ahp-root://", "protocolVersions": ["1.0.0"], "clientId": "app",
                "initialSubscriptions": [PRIMARY_CHAT]}),
        );
        app
    }

    fn read(&mut self) -> Value {
        loop {
            if let Message::Text(t) = crate::next_message(&mut self.ws).expect("the sense hung up")
            {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                if v["method"] == "action" {
                    self.log.push(v["params"]["action"].clone());
                }
                return v;
            }
        }
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.ws.send(Message::text(frame.to_string())).unwrap();
        loop {
            let v = self.read();
            if v.get("id") == Some(&json!(id)) {
                assert!(v.get("error").is_none(), "{method} failed: {v}");
                return v["result"].clone();
            }
            self.queue.push_back(v);
        }
    }

    /// Dispatches `action` on the primary chat; the sense must take it.
    fn dispatch(&mut self, action: Value) {
        self.client_seq += 1;
        let params =
            json!({"channel": PRIMARY_CHAT, "clientSeq": self.client_seq, "action": action});
        self.ok("dispatchAction", params);
    }

    /// The chat as a client subscribing now sees it. Every action published before the
    /// snapshot is read first, so this is also a barrier.
    fn chat(&mut self) -> Value {
        self.ok("subscribe", json!({"channel": PRIMARY_CHAT}))["snapshot"]["state"].clone()
    }

    /// The actions up to and including the next one of type `kind`, oldest first.
    fn until(&mut self, kind: &str) -> Vec<Value> {
        let mut actions = Vec::new();
        loop {
            let v = match self.queue.pop_front() {
                Some(v) => v,
                None => self.read(),
            };
            if v["method"] != "action" {
                continue;
            }
            let action = v["params"]["action"].clone();
            let done = action["type"] == kind;
            actions.push(action);
            if done {
                return actions;
            }
        }
    }

    /// The next action of type `kind`.
    fn action(&mut self, kind: &str) -> Value {
        self.until(kind).pop().unwrap()
    }
}

// ---- helpers ----------------------------------------------------------------------------------

struct Rig {
    sense: AhpSense,
    host: Host,
    app: App,
    _staging: tempfile::TempDir,
}

/// The sense, retrying a delivery for `delivery_timeout` (zero: one try), with the app
/// connected and turn `t1` running.
fn start(delivery_timeout: Duration) -> Rig {
    let mut rig = open(delivery_timeout, None);
    rig.app.dispatch(prompt("t1", "Write the release notes"));
    assert_eq!(rig.host.next_inbound().1.idempotency_key, prompt_key("t1"));
    rig
}

/// Like [`start`], with no turn running and the chats kept in `state_file`.
fn open(delivery_timeout: Duration, state_file: Option<&Path>) -> Rig {
    let (host, link) = Host::new();
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = AhpSenseConfig::new("ahp-token", "127.0.0.1:0".parse().unwrap());
    cfg.delivery_timeout = delivery_timeout;
    cfg.hub.staging_dir = Some(staging.path().to_path_buf());
    cfg.hub.state_file = state_file.map(Path::to_path_buf);
    let sense = AhpSense::start(cfg, Arc::new(link), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(T));
    let app = App::connect(&sense);
    Rig {
        sense,
        host,
        app,
        _staging: staging,
    }
}

fn prompt(turn: &str, text: &str) -> Value {
    json!({"type": "chat/turnStarted", "turnId": turn, "startedAt": "2026-01-01T00:00:00.000Z",
        "message": {"text": text, "origin": {"kind": "user"}}})
}

fn steering(id: &str, message: Value) -> Value {
    json!({"type": "chat/pendingMessageSet", "kind": "steering", "id": id, "message": message})
}

fn queued(id: &str, text: &str) -> Value {
    json!({"type": "chat/pendingMessageSet", "kind": "queued", "id": id, "message": words(text)})
}

/// Has the host ask for an approval in the running turn, and the app give it.
fn approve(host: &Host, app: &mut App) {
    host.ask_approval("card");
    let ready = app.action("chat/toolCallReady");
    app.dispatch(
        json!({"type": "chat/toolCallConfirmed", "turnId": ready["turnId"],
        "toolCallId": ready["toolCallId"], "approved": true, "selectedOptionId": "approve"}),
    );
}

fn words(text: &str) -> Value {
    json!({"text": text, "origin": {"kind": "user"}})
}

fn prompt_key(turn: &str) -> String {
    format!("ahp:{PRIMARY_CHAT}:{turn}")
}

fn pending_key(id: &str) -> String {
    format!("ahp:{PRIMARY_CHAT}:pending:{id}")
}

/// The ids of the `chat/pendingMessageRemoved` actions among `actions`.
fn removed(actions: &[Value]) -> Vec<String> {
    actions
        .iter()
        .filter(|a| a["type"] == "chat/pendingMessageRemoved")
        .map(|a| {
            assert_eq!(a["kind"], "steering", "{a}");
            a["id"].as_str().unwrap().to_string()
        })
        .collect()
}

/// The types of `actions`, in order.
fn types(actions: &[Value]) -> Vec<&str> {
    actions
        .iter()
        .map(|a| a["type"].as_str().unwrap())
        .collect()
}

/// Checks a notice in turn `turn`: a `systemNotification` part (a kind AHP clients know) whose
/// `_meta["ouro.steering"]` is `steering` and whose text says each of `says`.
fn assert_notice(action: &Value, turn: &str, steering: &Value, says: &[&str]) {
    assert_eq!(action["type"], "chat/responsePart", "{action}");
    assert_eq!(
        action["turnId"], turn,
        "the notice belongs to the running turn"
    );
    let part = &action["part"];
    let typed: ahp_types::state::ResponsePart = serde_json::from_value(part.clone()).unwrap();
    assert!(
        matches!(typed, ahp_types::state::ResponsePart::SystemNotification(_)),
        "{part}"
    );
    assert_eq!(part["_meta"]["ouro.steering"], *steering);
    let text = part["content"].as_str().unwrap();
    for s in says {
        assert!(text.contains(s), "{text:?} does not say {s:?}");
    }
}

// ---- tests ------------------------------------------------------------------------------------

#[test]
fn a_steering_message_leaves_pending_only_once_the_host_acknowledges_it() {
    let Rig {
        sense,
        host,
        mut app,
        ..
    } = start(T);

    host.script(&[Answer::Hold]);
    app.dispatch(steering("s1", words(STEER)));
    let (held, sent) = host.next_inbound();
    assert_eq!(sent.idempotency_key, pending_key("s1"));
    assert_eq!(sent.transport_meta["mode"], STEER_MODE);

    // The host has it but has not answered: it is still pending, also for a client
    // subscribing now.
    let chat = app.chat();
    assert_eq!(chat["steeringMessage"]["id"], "s1");
    assert_eq!(chat["steeringMessage"]["message"]["text"], STEER);
    assert!(removed(&app.log).is_empty(), "{:?}", app.log);

    host.answer(held, Answer::Ack);
    assert_eq!(removed(&app.until("chat/pendingMessageRemoved")), ["s1"]);
    let chat = app.chat();
    assert!(chat.get("steeringMessage").is_none(), "{chat}");
    assert_eq!(
        chat["activeTurn"]["id"], "t1",
        "steering leaves the turn running"
    );
    sense.shutdown();
}

#[test]
fn a_steering_message_the_host_cannot_take_stays_pending_and_the_running_turn_says_why() {
    // No time to retry: the host's first refusal ends the attempt.
    let Rig {
        sense,
        host,
        mut app,
        ..
    } = start(Duration::ZERO);

    host.otherwise(Answer::Refuse(code::BACKPRESSURE));
    app.dispatch(steering("s1", words(STEER)));
    let seen = app.until("chat/responsePart");
    assert!(removed(&seen).is_empty(), "removed before the host took it");
    // The SDK reports the host's backpressure refusal as its own `Backpressure`.
    let reason = ClientError::Backpressure.to_string();
    let notice = seen.last().unwrap();
    assert_notice(
        notice,
        "t1",
        &json!({"id": "s1", "pending": true, "reason": reason}),
        &[&format!("\"{STEER}\""), &reason, "stays pending"],
    );
    let tries = host.sent();
    assert_eq!(tries.len(), 1);
    assert_eq!(tries[0].idempotency_key, pending_key("s1"));

    // Not lost: still pending, and the turn runs on with the notice in it.
    let chat = app.chat();
    assert_eq!(chat["steeringMessage"]["id"], "s1");
    assert_eq!(chat["activeTurn"]["id"], "t1");
    assert_eq!(chat["activeTurn"]["responseParts"][0], notice["part"]);

    // Sent again, it is tried again at once, with the same key so the host can never take
    // it twice, and it leaves pending only when the host takes it.
    host.otherwise(Answer::Ack);
    host.script(&[Answer::Hold]);
    app.dispatch(steering("s1", words(STEER)));
    let (held, again) = host.next_inbound();
    assert_eq!(again.idempotency_key, pending_key("s1"));
    assert_eq!(again.transport_meta["mode"], STEER_MODE);
    assert_eq!(app.chat()["steeringMessage"]["id"], "s1");
    assert!(removed(&app.log).is_empty(), "{:?}", app.log);
    host.answer(held, Answer::Ack);
    assert_eq!(removed(&app.until("chat/pendingMessageRemoved")), ["s1"]);
    let chat = app.chat();
    assert!(chat.get("steeringMessage").is_none(), "{chat}");
    assert_eq!(chat["activeTurn"]["id"], "t1");
    sense.shutdown();
}

#[test]
fn a_steering_message_still_pending_when_its_turn_ends_runs_as_the_next_turn() {
    let Rig {
        sense,
        host,
        mut app,
        ..
    } = start(Duration::ZERO);

    host.otherwise(Answer::Refuse(code::BACKPRESSURE));
    app.dispatch(steering("s1", words(STEER)));
    app.action("chat/responsePart");
    host.sent();

    host.otherwise(Answer::Ack);
    host.reply_to_chat("r1", "Here are the release notes.");
    let seen = app.until("chat/turnStarted");
    assert_eq!(
        types(&seen[seen.len() - 3..]),
        [
            "chat/turnComplete",
            "chat/pendingMessageRemoved",
            "chat/turnStarted"
        ]
    );
    assert_eq!(seen[seen.len() - 3]["turnId"], "t1");
    assert_eq!(removed(&seen), ["s1"]);
    let started = seen.last().unwrap();
    assert_eq!(started["queuedMessageId"], "s1");
    assert_eq!(started["message"]["text"], STEER);
    let (_, sent) = host.next_inbound();
    assert_eq!(sent.idempotency_key, pending_key("s1"));
    assert_eq!(
        sent.transport_meta["mode"], QUEUE_MODE,
        "it runs as a turn of its own, not as steering"
    );

    // The same holds when that turn ends while the next steering message is on its way.
    host.script(&[Answer::Hold]);
    app.dispatch(steering("s2", words("and add a summary")));
    let (held, _) = host.next_inbound();
    host.reply_to_chat("r2", "Done.");
    app.action("chat/turnComplete");
    let chat = app.chat();
    assert!(chat.get("activeTurn").is_none(), "{chat}");
    assert_eq!(
        chat["steeringMessage"]["id"], "s2",
        "still waiting for the host"
    );
    host.answer(held, Answer::Refuse(code::RETRYABLE));
    let seen = app.until("chat/turnStarted");
    assert_eq!(removed(&seen), ["s2"]);
    assert_eq!(seen.last().unwrap()["queuedMessageId"], "s2");
    let (_, sent) = host.next_inbound();
    assert_eq!(sent.idempotency_key, pending_key("s2"));
    assert_eq!(sent.transport_meta["mode"], QUEUE_MODE);
    sense.shutdown();
}

#[test]
fn a_steering_message_the_host_refuses_for_good_leaves_pending_with_the_reason_shown() {
    let Rig {
        sense,
        host,
        mut app,
        ..
    } = start(T);

    // Refused for good while the turn runs: no retry, removed, and the turn says why,
    // quoting the start of the message.
    let long = format!(
        "Please {}stop there.",
        "keep every section short and plain, ".repeat(3)
    );
    host.script(&[Answer::Refuse(code::TERMINAL)]);
    app.dispatch(steering("s1", words(&long)));
    let seen = app.until("chat/responsePart");
    assert_eq!(removed(&seen), ["s1"]);
    let reason = refused(code::TERMINAL);
    let quoted: String = long.chars().take(79).collect();
    assert_notice(
        seen.last().unwrap(),
        "t1",
        &json!({"id": "s1", "pending": false, "reason": reason}),
        &[&format!("\"{}…\"", quoted.trim_end()), &reason, "not added"],
    );
    assert_eq!(host.sent().len(), 1, "a refusal for good is not retried");

    // A picture with no words is named without a quote.
    let picture = json!({"type": "embeddedResource", "label": "sketch.png", "displayKind": "image",
        "contentType": "image/png",
        "data": base64::engine::general_purpose::STANDARD.encode(PNG)});
    host.script(&[Answer::Refuse(code::FORBIDDEN)]);
    app.dispatch(steering(
        "s2",
        json!({"text": "", "origin": {"kind": "user"}, "attachments": [picture]}),
    ));
    let seen = app.until("chat/responsePart");
    assert_eq!(removed(&seen), ["s2"]);
    let notice = seen.last().unwrap();
    let text = notice["part"]["content"].as_str().unwrap();
    assert!(
        text.starts_with(&format!(
            "Ouroboros refused your steering message ({})",
            refused(code::FORBIDDEN)
        )),
        "{text}"
    );
    let chat = app.chat();
    assert!(chat.get("steeringMessage").is_none(), "{chat}");
    assert_eq!(chat["activeTurn"]["id"], "t1", "the turn runs on");
    host.sent();

    // With no turn running to say it in, a refused message shows as a turn of its own that
    // ends with the reason.
    host.script(&[Answer::Hold]);
    app.dispatch(steering("s3", words("and add a summary")));
    let (held, _) = host.next_inbound();
    host.reply_to_chat("r1", "Here are the release notes.");
    app.action("chat/turnComplete");
    host.answer(held, Answer::NotAccepted);
    let seen = app.until("chat/error");
    assert_eq!(
        types(&seen),
        [
            "chat/pendingMessageRemoved",
            "chat/turnStarted",
            "chat/error"
        ]
    );
    assert_eq!(removed(&seen), ["s3"]);
    assert_eq!(seen[1]["queuedMessageId"], "s3");
    assert_eq!(seen[1]["message"]["text"], "and add a summary");
    assert_eq!(
        seen[2]["part"]["error"]["message"],
        "the Ouroboros host did not accept it"
    );
    let chat = app.chat();
    assert!(chat.get("activeTurn").is_none(), "{chat}");
    let last = chat["turns"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        (&last["state"], &last["message"]["text"]),
        (&json!("error"), &json!("and add a summary"))
    );
    sense.shutdown();
}

#[test]
fn a_replaced_or_removed_steering_message_is_neither_sent_nor_run_later() {
    let Rig {
        sense,
        host,
        mut app,
        ..
    } = start(Duration::ZERO);

    // s1 is on its way when s2 replaces it, and s2 is removed before it is sent.
    host.script(&[Answer::Hold]);
    app.dispatch(steering("s1", words(STEER)));
    let (held, _) = host.next_inbound();
    app.dispatch(steering("s2", words("and add a summary")));
    assert_eq!(app.chat()["steeringMessage"]["id"], "s2");
    app.dispatch(json!({"type": "chat/pendingMessageRemoved", "kind": "steering", "id": "s2"}));
    assert!(app.chat().get("steeringMessage").is_none());
    host.answer(held, Answer::Ack);

    // A steering message that failed and that its sender then removed does not run when the
    // turn ends.
    host.otherwise(Answer::Refuse(code::BACKPRESSURE));
    app.dispatch(steering("s3", words("use bullet points")));
    app.action("chat/responsePart");
    app.dispatch(json!({"type": "chat/pendingMessageRemoved", "kind": "steering", "id": "s3"}));
    host.otherwise(Answer::Ack);
    host.reply_to_chat("r1", "Here are the release notes.");
    app.action("chat/turnComplete");
    let chat = app.chat();
    assert!(chat.get("activeTurn").is_none(), "{chat}");
    assert!(chat.get("steeringMessage").is_none(), "{chat}");

    // The host got s3 once, as steering, and the next prompt; never s2, and nothing ran
    // after the turn.
    app.dispatch(prompt("t2", "Thanks"));
    let next: Vec<(String, Value)> = (0..2)
        .map(|_| {
            let (_, p) = host.next_inbound();
            (p.idempotency_key, p.transport_meta["mode"].clone())
        })
        .collect();
    assert_eq!(
        next,
        [
            (pending_key("s3"), json!(STEER_MODE)),
            (prompt_key("t2"), json!(QUEUE_MODE))
        ]
    );
    // The only removals were the app's own: none for s1, which the host took after s2
    // replaced it.
    assert_eq!(removed(&app.log), ["s2", "s3"]);
    sense.shutdown();
}

#[test]
fn host_backpressure_is_retried_with_the_same_key_until_the_host_takes_it() {
    let Rig {
        sense,
        host,
        mut app,
        ..
    } = start(T);

    // Steering: two refusals that say a retry can help, then the host takes it.
    host.script(&[
        Answer::Refuse(code::BACKPRESSURE),
        Answer::Refuse(code::RETRYABLE),
    ]);
    app.dispatch(steering("s1", words(STEER)));
    let seen = app.until("chat/pendingMessageRemoved");
    assert_eq!(removed(&seen), ["s1"]);
    assert!(
        !types(&seen).contains(&"chat/responsePart"),
        "nothing to report: {seen:?}"
    );
    let keys: Vec<String> = host.sent().into_iter().map(|p| p.idempotency_key).collect();
    assert_eq!(keys, vec![pending_key("s1"); 3]);

    // A prompt is retried the same way, and its turn stays open.
    host.reply_to_chat("r1", "Here are the release notes.");
    app.action("chat/turnComplete");
    host.script(&[Answer::Refuse(code::BACKPRESSURE)]);
    app.dispatch(prompt("t2", "Thanks"));
    let keys: Vec<String> = (0..2)
        .map(|_| host.next_inbound().1.idempotency_key)
        .collect();
    assert_eq!(keys, vec![prompt_key("t2"); 2]);
    let chat = app.chat();
    assert_eq!(chat["activeTurn"]["id"], "t2");
    assert!(!types(&app.log).contains(&"chat/error"), "{:?}", app.log);
    sense.shutdown();
}

#[test]
fn an_answer_that_waits_for_the_host_holds_up_nothing_else_and_says_so_once() {
    let Rig {
        sense,
        host,
        mut app,
        ..
    } = start(Duration::ZERO);

    host.approvals(Answer::Refuse(code::RETRYABLE));
    approve(&host, &mut app);
    let notice = app.action("chat/responsePart");
    let text = notice["part"]["content"].as_str().unwrap();
    assert!(text.contains("has not reached Ouroboros yet"), "{text}");

    app.dispatch(steering("s1", words(STEER)));
    assert_eq!(removed(&app.until("chat/pendingMessageRemoved")), ["s1"]);

    // The host refuses it a few times more before it takes it. Nothing is said again.
    host.sent();
    for _ in 0..2 {
        assert!(is_approval(&host.next_inbound().1));
    }
    host.approvals(Answer::Ack);
    let seen = app.until("chat/toolCallConfirmed");
    assert!(!types(&seen).contains(&"chat/responsePart"), "{seen:?}");
    sense.shutdown();
}

#[test]
fn stopping_the_turn_takes_back_an_answer_the_host_does_not_have_yet() {
    let Rig {
        sense,
        host,
        mut app,
        ..
    } = start(T);

    host.approvals(Answer::Refuse(code::RETRYABLE));
    approve(&host, &mut app);
    assert!(is_approval(&host.next_inbound().1));
    app.dispatch(json!({"type": "chat/turnCancelled", "turnId": "t1", "duration": 0}));
    app.dispatch(prompt("t2", "Something else"));
    // The answer may have gone out again just before the stop, but not for as long as this.
    assert!(
        (0..20).any(|_| host.next_inbound().1.idempotency_key == prompt_key("t2")),
        "the answer still goes out after the stop"
    );

    host.approvals(Answer::Ack);
    std::thread::sleep(Duration::from_millis(600));
    let late = host.sent();
    assert!(late.is_empty(), "the answer was taken back: {late:?}");
    sense.shutdown();
}

#[test]
fn a_queued_message_still_reaches_the_host_when_an_earlier_reply_ends_its_turn() {
    let Rig {
        sense,
        host,
        mut app,
        ..
    } = start(T);

    // The host is busy with q1 while a late reply ends the turn q1 had started.
    host.script(&[Answer::Hold]);
    app.dispatch(queued("q1", "and the changelog"));
    host.reply_to_chat("r1", "Here are the release notes.");
    let (held, _) = host.next_inbound();
    host.reply_to_chat("r2", "One more thing about the notes.");
    host.answer(held, Answer::Refuse(code::BACKPRESSURE));
    assert_eq!(host.next_inbound().1.idempotency_key, pending_key("q1"));

    // Refused for good instead, it shows as a turn that failed.
    host.script(&[Answer::Hold]);
    app.dispatch(queued("q2", "and the blog post"));
    let (held, _) = host.next_inbound();
    host.reply_to_chat("r3", "And another.");
    host.answer(held, Answer::NotAccepted);
    app.action("chat/error");
    let chat = app.chat();
    let last = chat["turns"].as_array().unwrap().last().unwrap();
    assert_eq!(
        (&last["state"], &last["message"]["text"]),
        (&json!("error"), &json!("and the blog post"))
    );
    sense.shutdown();
}

#[test]
fn a_queued_message_shown_as_failed_is_not_sent_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("ahp.json");
    let mut rig = open(T, Some(&state));
    rig.host.script(&[Answer::Refuse(code::TERMINAL)]);
    rig.app.dispatch(queued("q1", "and the changelog"));
    rig.app.action("chat/error");
    rig.sense.shutdown();

    let mut rig = open(T, Some(&state));
    rig.app.dispatch(prompt("t2", "Thanks"));
    assert_eq!(rig.host.next_inbound().1.idempotency_key, prompt_key("t2"));
    rig.sense.shutdown();
}

#[test]
fn after_a_restart_a_steering_message_follows_the_message_it_was_sent_after() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("ahp.json");
    let mut rig = open(T, Some(&state));
    rig.host.script(&[Answer::Hold]);
    rig.app.dispatch(queued("q1", "Write the changelog"));
    rig.host.next_inbound();
    rig.app.dispatch(steering("s1", words(STEER)));
    rig.sense.shutdown();

    let rig = open(T, Some(&state));
    assert_eq!(rig.host.next_inbound().1.idempotency_key, pending_key("q1"));
    rig.host.reply_to_chat("r1", "Here is the changelog.");
    assert_eq!(rig.host.next_inbound().1.idempotency_key, pending_key("s1"));
    rig.sense.shutdown();
}

#[test]
fn a_steering_message_refused_for_good_is_no_longer_saved() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("ahp.json");
    let saved = || std::fs::read_to_string(&state).unwrap().contains(STEER);
    let mut rig = open(T, Some(&state));
    rig.app.dispatch(prompt("t1", "Write the release notes"));
    rig.host.next_inbound();
    rig.host.script(&[Answer::Hold]);
    rig.app.dispatch(steering("s1", words(STEER)));
    let (held, _) = rig.host.next_inbound();
    assert!(saved());

    rig.host.answer(held, Answer::Refuse(code::TERMINAL));
    rig.app.action("chat/responsePart");
    rig.app.chat();
    assert!(!saved(), "a crash now would send it again");
    rig.sense.shutdown();
}
