//! Continuity and honest cancellation over a live loopback connection, with `MockHost`
//! standing in for the Ouroboros host: a restart keeps every session and chat URI bound to
//! the same conversation, and a client's cancel stops the host's turn. Synthetic data only.

use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{Frame, InboundParams, Limits, NullSink, method, now_ms};
use sense_ahp::{AhpSense, AhpSenseConfig, ServerError};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tungstenite::{Message, WebSocket};

const T: Duration = Duration::from_secs(60);

struct Ws {
    ws: WebSocket<TcpStream>,
    queue: VecDeque<Value>,
    next_id: u64,
}

impl Ws {
    fn connect(sense: &AhpSense, client_id: &str) -> Ws {
        let addr = sense.local_addr();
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
            json!({"channel": "ahp-root://", "protocolVersions": ["1.0.0"], "clientId": client_id}),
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

    /// The next `action` notification of type `kind`, skipping others.
    fn action(&mut self, kind: &str) -> Value {
        loop {
            let v = match self.queue.pop_front() {
                Some(v) => v,
                None => self.read(),
            };
            if v["method"] == "action" && v["params"]["action"]["type"] == kind {
                return v["params"]["action"].clone();
            }
        }
    }

    fn dispatch(&mut self, channel: &str, seq: u64, action: Value) {
        self.ok(
            "dispatchAction",
            json!({"channel": channel, "clientSeq": seq, "action": action}),
        );
    }

    fn chat_snapshot(&mut self, chat: &str) -> Value {
        self.ok("subscribe", json!({"channel": chat}))["snapshot"]["state"].clone()
    }
}

fn start(host_token: &str, state_file: Option<&Path>) -> (AhpSense, MockHost) {
    let (sense, host, _) = start_with(host_token, state_file, true, Duration::from_secs(15));
    (sense, host)
}

fn start_with(
    host_token: &str,
    state_file: Option<&Path>,
    auto_ack: bool,
    delivery_timeout: Duration,
) -> (AhpSense, MockHost, ouro_sense_sdk::testing::MockConnector) {
    let (host, connector) = MockHost::new(host_token, Limits::default(), auto_ack);
    let mut cfg = AhpSenseConfig::new(host_token, "127.0.0.1:0".parse().unwrap());
    cfg.hub.working_directories = vec!["/work/demo".into()];
    cfg.hub.state_file = state_file.map(Path::to_path_buf);
    cfg.delivery_timeout = delivery_timeout;
    cfg.heartbeat_override = Some(Duration::from_millis(50));
    let shared = connector.share();
    let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(T));
    (sense, host, shared)
}

fn turn(id: &str, text: &str) -> Value {
    json!({"type": "chat/turnStarted", "turnId": id, "startedAt": "2025-01-01T00:00:00.000Z",
           "message": {"text": text, "origin": {"kind": "user"}}})
}

fn next_inbound(host: &MockHost) -> InboundParams {
    let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, T) else {
        panic!("expected sense.inbound")
    };
    serde_json::from_value(params).unwrap()
}

fn next_inbound_request(host: &MockHost) -> (u64, InboundParams) {
    let Some(Frame::Request { id, params, .. }) = host.recv_method(method::INBOUND, T) else {
        panic!("expected sense.inbound")
    };
    (id, serde_json::from_value(params).unwrap())
}

/// Sends an outbound frame as the host and waits for the plugin's successful answer.
fn host_push(
    host: &MockHost,
    id: u64,
    chat: &str,
    key: &str,
    kind: &str,
    stream: Option<&str>,
    text: &str,
) {
    let mut params = json!({"idempotency_key": key, "transport": "ahp", "conversation_id": chat,
                            "kind": kind, "text": text});
    if let Some(s) = stream {
        params["stream_id"] = json!(s);
    }
    host.stamp(&mut params, &host.meta());
    assert!(host.push_raw(method::OUTBOUND, params, Some(id)));
    loop {
        match host.recv(T).expect("the plugin answers the outbound") {
            Frame::Response { id: rid, outcome } if rid == id => {
                assert!(outcome.is_ok(), "{outcome:?}");
                return;
            }
            _ => {}
        }
    }
}

#[test]
fn a_restart_keeps_every_session_and_chat_bound_to_its_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state/ahp.json");

    let (sense, host) = start("tok-1", Some(&state));
    let primary_chat = sense.hub().primary_chat_uri().to_string();
    let task = sense
        .hub()
        .register_session("Task: audit", &["/work/audit".into()]);
    let mut a = Ws::connect(&sense, "client-a");
    let task_state = a.ok("subscribe", json!({"channel": task}))["snapshot"]["state"].clone();
    let task_chat = task_state["defaultChat"].as_str().unwrap().to_string();
    a.chat_snapshot(&task_chat);
    a.chat_snapshot(&primary_chat);

    a.dispatch(&task_chat, 1, turn("t1", "audit the ledger"));
    assert_eq!(next_inbound(&host).conversation_id, task_chat);
    host_push(
        &host,
        101,
        &task_chat,
        "o-task-1",
        "message",
        None,
        "ledger is clean",
    );
    a.action("chat/turnComplete");
    a.dispatch(&primary_chat, 2, turn("p1", "good morning"));
    assert_eq!(next_inbound(&host).conversation_id, primary_chat);
    host_push(
        &host,
        102,
        &primary_chat,
        "o-primary-1",
        "message",
        None,
        "morning!",
    );
    a.action("chat/turnComplete");
    sense.shutdown();
    drop(host);

    let (sense, host) = start("tok-2", Some(&state));
    let mut b = Ws::connect(&sense, "client-b");
    let list = b.ok("listSessions", json!({"channel": "ahp-root://"}));
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{list}");
    let restored = items.iter().find(|s| s["resource"] == json!(task)).unwrap();
    assert_eq!(restored["title"], "Task: audit");
    assert_eq!(restored["defaultChat"], json!(task_chat));

    let snap = b.chat_snapshot(&task_chat);
    let turns = snap["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1, "{snap}");
    assert_eq!(turns[0]["id"], "t1");
    assert_eq!(turns[0]["state"], "complete");
    assert_eq!(turns[0]["responseParts"][0]["content"], "ledger is clean");
    let snap = b.chat_snapshot(&primary_chat);
    assert_eq!(snap["turns"][0]["responseParts"][0]["content"], "morning!");

    // A client retrying a turn it already ran stays a no-op, and a host retry of an outbound
    // it already delivered is acknowledged without being shown twice.
    b.dispatch(&task_chat, 1, turn("t1", "audit the ledger"));
    host_push(
        &host,
        201,
        &task_chat,
        "o-task-1",
        "message",
        None,
        "ledger is clean",
    );
    assert_eq!(
        b.chat_snapshot(&task_chat)["turns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // The restored chat still reaches the same conversation in both directions.
    b.dispatch(&task_chat, 2, turn("t2", "and the receipts?"));
    let inbound = next_inbound(&host);
    assert_eq!(inbound.conversation_id, task_chat);
    assert_eq!(inbound.idempotency_key, format!("ahp:{task_chat}:t2"));
    host_push(
        &host,
        202,
        &task_chat,
        "o-task-2",
        "message",
        None,
        "receipts match",
    );
    b.action("chat/turnComplete");
    assert_eq!(
        b.chat_snapshot(&task_chat)["turns"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    sense.shutdown();
}

#[test]
fn a_queued_message_survives_a_restart_and_reaches_the_host_once() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state/ahp.json");
    let (sense, host) = start("tok-1", Some(&state));
    let chat = sense.hub().primary_chat_uri().to_string();
    let mut app = Ws::connect(&sense, "client-a");
    app.chat_snapshot(&chat);

    app.dispatch(&chat, 1, turn("running", "Keep working"));
    assert_eq!(
        next_inbound(&host).idempotency_key,
        format!("ahp:{chat}:running")
    );
    app.dispatch(
        &chat,
        2,
        json!({"type": "chat/pendingMessageSet", "kind": "queued", "id": "queued-1",
            "message": {"text": "keep this for later", "origin": {"kind": "user"}}}),
    );

    sense.shutdown();
    drop(app);
    drop(host);

    let (sense, host) = start("tok-2", Some(&state));
    let inbound = next_inbound(&host);
    assert_eq!(
        inbound.idempotency_key,
        format!("ahp:{chat}:pending:queued-1")
    );
    assert_eq!(
        inbound.content_blocks[0],
        ouro_sense_sdk::ContentBlock::Text {
            text: "keep this for later".into()
        }
    );
    assert!(
        host.recv_method(method::INBOUND, Duration::from_millis(100))
            .is_none(),
        "the same pending message must not be delivered twice"
    );
    sense.shutdown();
}

#[test]
fn a_pending_message_inflight_at_restart_is_retried_with_its_original_key() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state/ahp.json");
    let (sense, host, _) = start_with("tok-1", Some(&state), false, T);
    let chat = sense.hub().primary_chat_uri().to_string();
    let mut app = Ws::connect(&sense, "client-a");
    app.chat_snapshot(&chat);
    app.dispatch(
        &chat,
        1,
        json!({"type": "chat/pendingMessageSet", "kind": "queued", "id": "queued-inflight",
            "message": {"text": "finish after restart", "origin": {"kind": "user"}}}),
    );
    let (_, first) = next_inbound_request(&host);
    let key = first.idempotency_key;

    sense.shutdown();
    drop(app);
    drop(host);

    let (sense, host) = start("tok-2", Some(&state));
    let retried = next_inbound(&host);
    assert_eq!(retried.idempotency_key, key);
    assert_eq!(
        retried.content_blocks[0],
        ouro_sense_sdk::ContentBlock::Text {
            text: "finish after restart".into()
        }
    );
    assert!(
        host.recv_method(method::INBOUND, Duration::from_millis(100))
            .is_none(),
        "the retried pending message must be delivered only once"
    );
    sense.shutdown();
}

#[test]
fn a_steering_message_survives_a_restart_and_reaches_the_host_once() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state/ahp.json");
    let (sense, host, _) = start_with("tok-1", Some(&state), false, Duration::from_secs(15));
    let chat = sense.hub().primary_chat_uri().to_string();
    let mut app = Ws::connect(&sense, "client-a");
    app.chat_snapshot(&chat);

    app.dispatch(&chat, 1, turn("running", "Keep working"));
    let (id, inbound) = next_inbound_request(&host);
    assert_eq!(inbound.idempotency_key, format!("ahp:{chat}:running"));
    assert!(host.answer(id, &json!({"accepted": true, "duplicate": false, "seq": 1})));
    app.dispatch(
        &chat,
        2,
        json!({"type": "chat/pendingMessageSet", "kind": "steering", "id": "steer-1",
            "message": {"text": "keep this too", "origin": {"kind": "user"}}}),
    );
    let (_, inbound) = next_inbound_request(&host);
    assert_eq!(
        inbound.idempotency_key,
        format!("ahp:{chat}:pending:steer-1")
    );

    sense.shutdown();
    drop(app);
    drop(host);

    let (sense, host) = start("tok-2", Some(&state));
    let inbound = next_inbound(&host);
    assert_eq!(
        inbound.idempotency_key,
        format!("ahp:{chat}:pending:steer-1")
    );
    assert_eq!(
        inbound.content_blocks[0],
        ouro_sense_sdk::ContentBlock::Text {
            text: "keep this too".into()
        }
    );
    assert!(
        host.recv_method(method::INBOUND, Duration::from_millis(100))
            .is_none(),
        "the same steering message must not be delivered twice"
    );
    sense.shutdown();
}

#[test]
fn cancelling_a_turn_stops_the_host_and_hides_the_rest_of_its_reply() {
    let (sense, host) = start("tok", None);
    let chat = sense.hub().primary_chat_uri().to_string();
    let mut a = Ws::connect(&sense, "client-a");
    a.chat_snapshot(&chat);

    a.dispatch(&chat, 1, turn("t1", "write a long essay"));
    next_inbound(&host);
    host_push(
        &host,
        101,
        &chat,
        "o1",
        "stream_start",
        Some("s1"),
        "Once upon",
    );
    assert_eq!(a.action("chat/delta")["content"], "Once upon");
    a.dispatch(
        &chat,
        2,
        json!({"type": "chat/turnCancelled", "turnId": "t1", "duration": 0}),
    );
    assert_eq!(a.action("chat/turnCancelled")["turnId"], "t1");

    let Some(Frame::Notification { params, .. }) = host.recv_method(method::BARGE_IN, T) else {
        panic!("a cancel reaches the host as a barge-in")
    };
    assert_eq!(params["transport"], "ahp");
    assert_eq!(params["call_id"], json!(chat));
    assert_eq!(params["message"], json!(format!("ahp:{chat}:t1")));

    // The host answers a barge-in by asking the sense to stop the reply in flight.
    let mut request = json!({"request_id": "act-1", "action": "response.cancel",
                             "args": {"call_id": chat}, "deadline": now_ms() + 60_000});
    host.stamp(&mut request, &host.meta());
    assert!(host.push_raw(method::ACTION_REQUEST, request, None));
    let Some(Frame::Notification { params, .. }) = host.recv_method(method::ACTION_RESULT, T)
    else {
        panic!("response.cancel is answered")
    };
    assert_eq!(params["request_id"], "act-1");
    assert_eq!(params["status"], "ok", "{params}");

    // What the host streamed before it stopped is acknowledged, never shown as a new turn.
    host_push(
        &host,
        102,
        &chat,
        "o2",
        "stream_update",
        Some("s1"),
        "Once upon a time",
    );
    host_push(&host, 103, &chat, "o3", "stream_final", Some("s1"), "");
    let snap = a.chat_snapshot(&chat);
    assert!(snap.get("activeTurn").is_none(), "{snap}");
    let turns = snap["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1, "{snap}");
    assert_eq!(turns[0]["state"], "cancelled");
    assert_eq!(turns[0]["responseParts"][0]["content"], "Once upon");

    // The chat is ready for the next prompt, which reaches the host as usual.
    a.dispatch(&chat, 3, turn("t2", "just a haiku"));
    assert_eq!(
        next_inbound(&host).idempotency_key,
        format!("ahp:{chat}:t2")
    );
    sense.shutdown();
}

#[test]
fn a_state_file_that_does_not_parse_stops_the_sense_with_the_file_named() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("ahp.json");
    std::fs::write(&state, "{not json").unwrap();
    let (_host, connector) = MockHost::new("tok", Limits::default(), true);
    let mut cfg = AhpSenseConfig::new("tok", "127.0.0.1:0".parse().unwrap());
    cfg.hub.state_file = Some(state.clone());
    let Err(ServerError::State(problem)) =
        AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink))
    else {
        panic!("a corrupt state file must stop the sense")
    };
    assert!(problem.contains(&state.display().to_string()), "{problem}");
    assert!(problem.contains("move it aside"), "{problem}");
    assert_eq!(
        std::fs::read_to_string(&state).unwrap(),
        "{not json",
        "left as found"
    );
}
