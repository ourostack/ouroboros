//! What living in the Copilot app with Ouroboros depends on, over a real loopback WebSocket
//! with `MockHost` standing in for the Ouroboros host: streamed text a client can render,
//! approval cards answered from the app (also after a reconnect), cancel and fresh prompts in
//! order, a client that reads slowly never holding anything up, history after a restart, and
//! `GET /health`. Synthetic data only.

use ahp_types::state::ResponsePart;
use ouro_sense_sdk::testing::{MockConnector, MockHost};
use ouro_sense_sdk::{ContentBlock, Decision, Frame, InboundParams, Limits, NullSink, method};
use sense_ahp::{AhpSense, AhpSenseConfig};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

const T: Duration = Duration::from_secs(60);
const PRIMARY_SESSION: &str = "ahp-session:/00000000-0000-4000-8000-0000000000a0";
const PRIMARY_CHAT: &str = "ahp-chat:/00000000-0000-4000-8000-0000000000a1";

struct Ws {
    ws: WebSocket<TcpStream>,
    queue: VecDeque<Value>,
    next_id: u64,
}

impl Ws {
    fn open(addr: SocketAddr) -> Ws {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(T)).unwrap();
        let (ws, _) = tungstenite::client(format!("ws://{addr}"), stream).unwrap();
        Ws {
            ws,
            queue: VecDeque::new(),
            next_id: 1,
        }
    }

    /// Connects, initializes as `client` and subscribes to the primary chat.
    fn client(addr: SocketAddr, client: &str) -> Ws {
        let mut ws = Ws::open(addr);
        ws.ok(
            "initialize",
            json!({"channel": "ahp-root://", "protocolVersions": ["1.0.0"], "clientId": client,
                "initialSubscriptions": [PRIMARY_CHAT]}),
        );
        ws
    }

    fn send(&mut self, frame: Value) {
        self.ws.send(Message::text(frame.to_string())).unwrap();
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
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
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

    /// Sends an action without waiting for an answer, as a client does mid-stream.
    fn dispatch_now(&mut self, seq: u64, action: Value) {
        self.send(
            json!({"jsonrpc": "2.0", "method": "dispatchAction", "params": {
            "channel": PRIMARY_CHAT, "clientSeq": seq, "action": action}}),
        );
    }

    fn next(&mut self) -> Value {
        self.queue.pop_front().unwrap_or_else(|| self.read())
    }

    /// The next `action` notification of type `kind`, skipping others.
    fn action(&mut self, kind: &str) -> Value {
        loop {
            let v = self.next();
            if v["method"] == "action" && v["params"]["action"]["type"] == kind {
                return v["params"].clone();
            }
        }
    }
}

fn start(state_file: Option<&Path>) -> (AhpSense, MockHost, MockConnector) {
    start_with_timeout(state_file, true, Duration::from_secs(15))
}

fn start_with_timeout(
    state_file: Option<&Path>,
    auto_ack: bool,
    delivery_timeout: Duration,
) -> (AhpSense, MockHost, MockConnector) {
    let (host, connector) = MockHost::new("ahp-token", Limits::default(), auto_ack);
    let shared = connector.share();
    let mut cfg = AhpSenseConfig::new("ahp-token", "127.0.0.1:0".parse().unwrap());
    cfg.heartbeat_override = Some(Duration::from_millis(50));
    cfg.delivery_timeout = delivery_timeout;
    cfg.hub.state_file = state_file.map(Path::to_path_buf);
    let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(T));
    (sense, host, shared)
}

fn host_push(host: &MockHost, id: u64, params: Value) {
    let mut value = params;
    host.stamp(&mut value, &host.meta());
    assert!(host.push_raw(method::OUTBOUND, value, Some(id)));
    // Keeps what the sense sends before its answer: ending a turn starts the next queued one,
    // whose `sense.inbound` can arrive ahead of the response to this push.
    let outcome = host
        .recv_response(id, T)
        .expect("the sense answered the outbound");
    assert!(outcome.is_ok(), "{outcome:?}");
}

fn outbound(chat: &str, key: &str, kind: &str, stream: Option<&str>, text: &str) -> Value {
    let mut v = json!({"idempotency_key": key, "transport": "ahp", "conversation_id": chat,
        "kind": kind, "text": text});
    if let Some(s) = stream {
        v["stream_id"] = json!(s);
    }
    v
}

fn approval_card(key: &str, actions: Value) -> Value {
    let mut v = outbound(
        PRIMARY_CHAT,
        key,
        "message",
        None,
        "Approval needed (text copy)",
    );
    v["composed_ui"] = json!({"title": "Approval needed", "body": "Run `deploy` on the demo app",
        "facts": [{"label": "Needs", "value": "Family trust or higher"}], "actions": actions});
    v
}

fn next_inbound(host: &MockHost) -> InboundParams {
    let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, T) else {
        panic!("expected sense.inbound")
    };
    serde_json::from_value(params).unwrap()
}

fn prompt(id: &str, text: &str) -> Value {
    json!({"type": "chat/turnStarted", "turnId": id, "startedAt": "2026-01-01T00:00:00.000Z",
        "message": {"text": text, "origin": {"kind": "user"}}})
}

/// Every response part must be one AHP clients recognise, or they skip it.
fn assert_known_part(part: &Value) {
    let typed: ResponsePart = serde_json::from_value(part.clone()).unwrap();
    assert!(
        !matches!(typed, ResponsePart::Unknown(_)),
        "unknown part {part}"
    );
}

fn get(addr: SocketAddr, path: &str, headers: &str) -> (u16, Value) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\n{headers}\r\n").unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let status = raw[9..12].parse().unwrap();
    let body = raw.split_once("\r\n\r\n").unwrap().1;
    (status, serde_json::from_str(body).unwrap())
}

fn health(addr: SocketAddr) -> (u16, Value) {
    get(addr, "/health", &format!("Host: {addr}\r\n"))
}

/// Polls `GET /health` until `done` holds, and returns the last status and body.
fn wait_for_health(addr: SocketAddr, done: impl Fn(&Value) -> bool) -> (u16, Value) {
    let deadline = Instant::now() + T;
    loop {
        let (status, h) = health(addr);
        if done(&h) {
            return (status, h);
        }
        assert!(Instant::now() < deadline, "health never got there: {h}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn streamed_text_arrives_as_parts_clients_render() {
    let (sense, host, _) = start(None);
    let mut a = Ws::client(sense.local_addr(), "app");
    a.dispatch(1, prompt("t1", "Explain the plan"));
    next_inbound(&host);

    host_push(
        &host,
        1,
        outbound(PRIMARY_CHAT, "o1", "stream_start", Some("s1"), "Let me"),
    );
    let part = a.action("chat/responsePart")["action"]["part"].clone();
    assert_known_part(&part);
    assert_eq!(part["kind"], "markdown");
    let mut shown = a.action("chat/delta")["action"]["content"]
        .as_str()
        .unwrap()
        .to_string();
    host_push(
        &host,
        2,
        outbound(
            PRIMARY_CHAT,
            "o2",
            "stream_update",
            Some("s1"),
            "Let me check. The plan has three steps.",
        ),
    );
    shown.push_str(
        a.action("chat/delta")["action"]["content"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(shown, "Let me check. The plan has three steps.");
    // The final text is the reply after the narration: it is already shown, so nothing is
    // added or replaced.
    host_push(
        &host,
        3,
        outbound(
            PRIMARY_CHAT,
            "o3",
            "stream_final",
            Some("s1"),
            "The plan has three steps.",
        ),
    );
    let done = a.action("chat/turnComplete");
    assert_eq!(done["action"]["turnId"], "t1");
    let snap = a.ok("subscribe", json!({"channel": PRIMARY_CHAT}));
    let turn = &snap["snapshot"]["state"]["turns"][0];
    assert_eq!(turn["responseParts"].as_array().unwrap().len(), 1);
    assert_eq!(turn["responseParts"][0]["content"], shown);
    assert_known_part(&turn["responseParts"][0]);

    // A failed turn ends with a typed error part.
    a.dispatch(2, prompt("t2", "Again"));
    next_inbound(&host);
    sense
        .hub()
        .delivery_failed(PRIMARY_CHAT, "t2", None, "synthetic failure");
    let err = a.action("chat/error");
    assert_eq!(
        err["action"]["part"]["error"]["message"],
        "synthetic failure"
    );
    let snap = a.ok("subscribe", json!({"channel": PRIMARY_CHAT}));
    let failed = &snap["snapshot"]["state"]["turns"][1]["responseParts"][0];
    assert_eq!(failed["kind"], "error");
    assert_known_part(failed);
    sense.shutdown();
}

#[test]
fn an_approval_card_is_answered_from_the_app_even_after_a_reconnect() {
    let (sense, host, _) = start(None);
    let addr = sense.local_addr();
    let mut a = Ws::client(addr, "app");
    a.dispatch(1, prompt("t1", "Deploy the demo"));
    next_inbound(&host);
    // As the host does: approve and deny carry the one digest it issued for the checkpoint.
    host_push(
        &host,
        1,
        approval_card(
            "ck1",
            json!([
                {"id": "approve", "label": "Approve", "style": "primary", "approval_digest": "digest-ck1"},
                {"id": "deny", "label": "Deny", "style": "destructive", "approval_digest": "digest-ck1"}
            ]),
        ),
    );
    let start = a.action("chat/toolCallStart")["action"].clone();
    assert_eq!(start["toolName"], sense_ahp::APPROVAL_TOOL);
    assert_eq!(start["displayName"], "Approval needed");
    let ready = a.action("chat/toolCallReady")["action"].clone();
    let call_id = ready["toolCallId"].as_str().unwrap().to_string();
    assert_eq!(ready["turnId"], "t1");
    assert_eq!(
        ready["invocationMessage"],
        "Run `deploy` on the demo app\n- Needs: Family trust or higher"
    );
    assert!(ready.get("confirmed").is_none(), "it waits for the user");

    // The app goes away, and the sense notices, before it comes back: the card is still
    // there to answer.
    drop(a);
    wait_for_health(addr, |h| h["clients"] == 0);
    let mut b = Ws::open(addr);
    let r = b.ok(
        "reconnect",
        json!({"channel": "ahp-root://", "clientId": "app", "lastSeenServerSeq": 0,
        "subscriptions": [PRIMARY_CHAT]}),
    );
    let state = &r["snapshots"][0]["state"];
    assert_eq!(state["status"], sense_ahp::STATUS_INPUT_NEEDED);
    let parts = state["activeTurn"]["responseParts"].as_array().unwrap();
    let card = parts.iter().find(|p| p["kind"] == "toolCall").unwrap();
    assert_known_part(card);
    assert_eq!(card["toolCall"]["status"], "pending-confirmation");
    assert_eq!(card["toolCall"]["options"][1]["kind"], "deny");

    // Picking an option that contradicts `approved` is refused; nothing reaches the host.
    let confirm = |approved: bool, option: &str| {
        json!({"type": "chat/toolCallConfirmed",
        "turnId": "t1", "toolCallId": call_id, "approved": approved, "selectedOptionId": option})
    };
    let refused = b.dispatch(2, confirm(false, "approve"));
    assert_eq!(refused["error"]["code"], -32602);
    let refused = b.dispatch(3, confirm(true, "maybe"));
    assert_eq!(refused["error"]["code"], -32602);
    let r = b.dispatch(4, confirm(true, "approve"));
    assert!(r.get("error").is_none(), "{r}");
    let answer = next_inbound(&host);
    assert_eq!(
        answer.content_blocks,
        vec![ContentBlock::ApprovalAnswer {
            request_id: call_id.clone(),
            digest: "digest-ck1".into(),
            decision: Decision::Granted,
        }]
    );
    let echoed = b.action("chat/toolCallConfirmed");
    assert_eq!(echoed["origin"]["clientId"], "app");
    let complete = b.action("chat/toolCallComplete")["action"].clone();
    assert_eq!(complete["result"]["pastTenseMessage"], "Approved: Approve");
    b.action("chat/turnComplete");
    let snap = b.ok("subscribe", json!({"channel": PRIMARY_CHAT}));
    let saved = &snap["snapshot"]["state"]["turns"][0]["responseParts"][0];
    assert_known_part(saved);
    assert_eq!(saved["toolCall"]["status"], "completed");
    assert_eq!(saved["toolCall"]["confirmed"], "user-action");

    // A card with only an approve action can still be denied, with the card's digest.
    host_push(
        &host,
        2,
        approval_card(
            "ck2",
            json!([
                {"id": "approve", "label": "Approve", "style": "primary", "approval_digest": "digest-ck2"}
            ]),
        ),
    );
    let ready = b.action("chat/toolCallReady")["action"].clone();
    let r = b.dispatch(
        5,
        json!({"type": "chat/toolCallConfirmed", "turnId": ready["turnId"],
        "toolCallId": ready["toolCallId"], "approved": false}),
    );
    assert!(r.get("error").is_none(), "{r}");
    let answer = next_inbound(&host);
    assert!(matches!(&answer.content_blocks[0],
        ContentBlock::ApprovalAnswer { digest, decision: Decision::Denied, .. } if digest == "digest-ck2"));
    b.action("chat/turnComplete");
    let snap = b.ok("subscribe", json!({"channel": PRIMARY_CHAT}));
    let denied = &snap["snapshot"]["state"]["turns"][1]["responseParts"][0];
    assert_known_part(denied);
    assert_eq!(denied["toolCall"]["status"], "cancelled");
    sense.shutdown();
}

#[test]
fn an_approval_answer_waits_for_the_host_to_return() {
    let (sense, host, connector) = start_with_timeout(None, true, Duration::from_millis(50));
    let addr = sense.local_addr();
    let mut app = Ws::client(addr, "app");
    app.dispatch(1, prompt("t1", "Deploy the demo"));
    next_inbound(&host);
    host_push(
        &host,
        1,
        approval_card(
            "ck1",
            json!([
                {"id": "approve", "label": "Approve", "style": "primary", "approval_digest": "digest-ck1"},
                {"id": "deny", "label": "Deny", "style": "destructive", "approval_digest": "digest-ck1"}
            ]),
        ),
    );
    let ready = app.action("chat/toolCallReady")["action"].clone();

    MockHost::refuse_next(&connector, 3);
    host.drop_connection();
    let deadline = Instant::now() + T;
    while sense.client().wait_connected(Duration::ZERO) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!sense.client().wait_connected(Duration::ZERO));
    let response = app.dispatch(
        2,
        json!({"type": "chat/toolCallConfirmed", "turnId": ready["turnId"],
            "toolCallId": ready["toolCallId"], "approved": true, "selectedOptionId": "approve"}),
    );
    assert!(response.get("error").is_none(), "{response}");
    let state = app.ok("subscribe", json!({"channel": PRIMARY_CHAT}))["snapshot"]["state"].clone();
    let call = state["activeTurn"]["responseParts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["toolCall"]["toolCallId"] == ready["toolCallId"])
        .unwrap();
    assert_eq!(
        call["toolCall"]["status"], "pending-confirmation",
        "the app must not show an approval as given before the host accepts it"
    );

    assert!(
        sense.client().wait_connected(T),
        "the host should return after the temporary connection failures"
    );
    let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, T) else {
        panic!("the approval answer must still reach the host after it returns")
    };
    let answer: InboundParams = serde_json::from_value(params).unwrap();
    assert!(matches!(
        answer.content_blocks.as_slice(),
        [ContentBlock::ApprovalAnswer { request_id, digest, decision: Decision::Granted }]
            if request_id == ready["toolCallId"].as_str().unwrap()
                && digest == "digest-ck1"
    ));
    sense.shutdown();
}

#[test]
fn a_refused_approval_answer_stays_pending_in_the_app() {
    let (sense, host, _) = start(None);
    let mut app = Ws::client(sense.local_addr(), "app");
    app.dispatch(1, prompt("t1", "Deploy the demo"));
    next_inbound(&host);
    host_push(
        &host,
        1,
        approval_card(
            "ck1",
            json!([
                {"id": "approve", "label": "Approve", "style": "primary", "approval_digest": "digest-ck1"},
                {"id": "deny", "label": "Deny", "style": "destructive", "approval_digest": "digest-ck1"}
            ]),
        ),
    );
    let ready = app.action("chat/toolCallReady")["action"].clone();
    host.accepts
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let response = app.dispatch(
        2,
        json!({"type": "chat/toolCallConfirmed", "turnId": ready["turnId"],
            "toolCallId": ready["toolCallId"], "approved": true, "selectedOptionId": "approve"}),
    );
    assert!(response.get("error").is_none(), "{response}");
    let first = next_inbound(&host).idempotency_key;
    let rejected = app.action("chat/toolCallConfirmed");
    assert_eq!(rejected["origin"]["clientSeq"], 2, "{rejected}");
    assert!(
        rejected["rejectionReason"].is_string(),
        "the app takes back what it showed: {rejected}"
    );
    let notification = app.action("chat/responsePart")["action"]["part"].clone();
    assert_eq!(notification["kind"], "systemNotification");
    assert!(
        notification["content"]
            .as_str()
            .unwrap()
            .contains("still pending")
    );
    let state = app.ok("subscribe", json!({"channel": PRIMARY_CHAT}))["snapshot"]["state"].clone();
    let call = state["activeTurn"]["responseParts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["toolCall"]["toolCallId"] == ready["toolCallId"])
        .unwrap();
    assert_eq!(call["toolCall"]["status"], "pending-confirmation");

    // Answered again, it is a new answer to the host, not the refused one come again.
    host.accepts
        .store(true, std::sync::atomic::Ordering::SeqCst);
    app.dispatch(
        3,
        json!({"type": "chat/toolCallConfirmed", "turnId": ready["turnId"],
            "toolCallId": ready["toolCallId"], "approved": true, "selectedOptionId": "approve"}),
    );
    assert_ne!(next_inbound(&host).idempotency_key, first);
    let confirmed = app.action("chat/toolCallConfirmed");
    assert!(confirmed.get("rejectionReason").is_none(), "{confirmed}");
    sense.shutdown();
}

#[test]
fn a_cancel_barges_in_and_the_next_prompts_keep_their_order() {
    let (sense, host, _) = start(None);
    let mut a = Ws::client(sense.local_addr(), "app");
    a.dispatch(1, prompt("t1", "Write a long report"));
    next_inbound(&host);
    host_push(
        &host,
        1,
        outbound(PRIMARY_CHAT, "o1", "stream_start", Some("s1"), "Chapter 1"),
    );

    // Stop, then a fresh prompt at once: the host is told to stop before it sees the prompt.
    a.dispatch_now(
        2,
        json!({"type": "chat/turnCancelled", "turnId": "t1", "duration": 1}),
    );
    a.dispatch_now(3, prompt("t2", "Just the summary"));
    let mut seen = Vec::new();
    while seen.len() < 2 {
        match host
            .recv(T)
            .expect("the host hears the cancel and the prompt")
        {
            Frame::Notification { method: m, params } if m == method::BARGE_IN => {
                assert_eq!(params["call_id"], PRIMARY_CHAT);
                seen.push("barge-in".to_string());
            }
            Frame::Request {
                method: m, params, ..
            } if m == method::INBOUND => {
                seen.push(params["idempotency_key"].as_str().unwrap().to_string());
            }
            _ => {}
        }
    }
    assert_eq!(
        seen,
        ["barge-in".to_string(), format!("ahp:{PRIMARY_CHAT}:t2")]
    );
    a.action("chat/turnCancelled");
    a.action("chat/turnStarted");
    // The cancelled turn's late text is not shown in the new turn.
    host_push(
        &host,
        2,
        outbound(
            PRIMARY_CHAT,
            "o2",
            "stream_update",
            Some("s1"),
            "Chapter 1, 2",
        ),
    );

    // Queued while t2 runs, then reordered: q3 first, q1 next, unlisted q2 last.
    for (seq, id) in [(4, "q1"), (5, "q2"), (6, "q3")] {
        let r = a.dispatch(
            seq,
            json!({"type": "chat/pendingMessageSet", "kind": "queued",
            "id": id, "message": {"text": format!("follow-up {id}"), "origin": {"kind": "user"}}}),
        );
        assert!(r.get("error").is_none(), "{r}");
    }
    let r = a.dispatch(
        7,
        json!({"type": "chat/queuedMessagesReordered", "order": ["q3", "missing", "q1"]}),
    );
    assert!(r.get("error").is_none(), "{r}");
    let snap = a.ok("subscribe", json!({"channel": PRIMARY_CHAT}));
    let order: Vec<&str> = snap["snapshot"]["state"]["queuedMessages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["id"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["q3", "q1", "q2"]);

    // A steering message does not wait in the queue: it goes to the host for the running turn.
    let r = a.dispatch(
        8,
        json!({"type": "chat/pendingMessageSet", "kind": "steering", "id": "s1",
            "message": {"text": "keep it short", "origin": {"kind": "user"}}}),
    );
    assert!(r.get("error").is_none(), "{r}");
    let steer = next_inbound(&host);
    assert_eq!(
        steer.idempotency_key,
        format!("ahp:{PRIMARY_CHAT}:pending:s1")
    );
    let removed = a.action("chat/pendingMessageRemoved");
    assert_eq!(
        (&removed["action"]["kind"], &removed["action"]["id"]),
        (&json!("steering"), &json!("s1"))
    );

    let mut key = 10;
    let mut answer = |host: &MockHost, a: &mut Ws, expect_turn: Option<&str>| {
        key += 1;
        host_push(
            host,
            key,
            outbound(PRIMARY_CHAT, &format!("r{key}"), "message", None, "Done."),
        );
        let done = a.action("chat/turnComplete");
        if let Some(t) = expect_turn {
            assert_eq!(done["action"]["turnId"], t);
        }
    };
    answer(&host, &mut a, Some("t2"));
    let mut started = Vec::new();
    for _ in 0..3 {
        let turn = a.action("chat/turnStarted");
        started.push(
            turn["action"]["queuedMessageId"]
                .as_str()
                .unwrap()
                .to_string(),
        );
        let inbound = next_inbound(&host);
        assert!(inbound.idempotency_key.ends_with(started.last().unwrap()));
        answer(&host, &mut a, None);
    }
    assert_eq!(started, ["q3", "q1", "q2"]);
    let snap = a.ok("subscribe", json!({"channel": PRIMARY_CHAT}));
    let t2 = &snap["snapshot"]["state"]["turns"][1];
    assert_eq!(t2["id"], "t2");
    assert!(!t2.to_string().contains("Chapter"), "{t2}");
    sense.shutdown();
}

#[test]
fn a_resume_starts_the_next_queued_message_in_each_chat_with_no_turn_running() {
    let (sense, host, _) = start(None);
    let mut a = Ws::client(sense.local_addr(), "app");
    let other = sense.hub().register_session("Other", &[]);
    let busy = a.ok("subscribe", json!({"channel": other}))["snapshot"]["state"]["defaultChat"]
        .as_str()
        .unwrap()
        .to_string();
    a.ok("subscribe", json!({"channel": busy}));
    let queue = |id: &str| {
        json!({"type": "chat/pendingMessageSet", "kind": "queued", "id": id,
            "message": {"text": format!("follow-up {id}"), "origin": {"kind": "user"}}})
    };
    for (seq, chat, action) in [
        (1, PRIMARY_CHAT, prompt("t1", "Plan the trip")),
        (2, PRIMARY_CHAT, queue("q1")),
        (3, PRIMARY_CHAT, queue("q2")),
        (4, busy.as_str(), prompt("b1", "Write a long report")),
        (5, busy.as_str(), queue("b2")),
    ] {
        a.ok(
            "dispatchAction",
            json!({"channel": chat, "clientSeq": seq, "action": action}),
        );
    }
    for id in ["t1", "b1"] {
        assert!(next_inbound(&host).idempotency_key.ends_with(id));
    }
    let mut waiting = |chat: &str| -> Vec<String> {
        let snap = a.ok("subscribe", json!({"channel": chat}));
        let queued = snap["snapshot"]["state"]["queuedMessages"].as_array();
        let ids = queued.into_iter().flatten();
        ids.map(|q| q["id"].as_str().unwrap().to_string()).collect()
    };
    let done = |id: u64, chat: &str| {
        let key = format!("r{id}");
        host_push(&host, id, outbound(chat, &key, "message", None, "Done."));
    };

    sense.hub().set_paused(true);
    done(1, PRIMARY_CHAT);
    assert_eq!(waiting(PRIMARY_CHAT), ["q1", "q2"], "held while paused");

    sense.hub().set_paused(false);
    assert_eq!(waiting(PRIMARY_CHAT), ["q2"], "one starts");
    assert_eq!(waiting(&busy), ["b2"], "its turn is still running");
    assert!(next_inbound(&host).idempotency_key.ends_with(":q1"));

    // Neither another resume nor the turns that follow start it again.
    sense.hub().set_paused(false);
    assert_eq!(waiting(PRIMARY_CHAT), ["q2"]);
    done(2, PRIMARY_CHAT);
    assert!(next_inbound(&host).idempotency_key.ends_with(":q2"));
    done(3, &busy);
    assert!(next_inbound(&host).idempotency_key.ends_with(":b2"));
    sense.shutdown();
}

#[test]
fn a_client_that_stops_reading_never_holds_up_cancels_or_other_clients() {
    let (sense, host, _) = start(None);
    let addr = sense.local_addr();
    let flood_session = sense.hub().register_session("Flood", &[]);
    let mut slow = Ws::client(addr, "slow-app");
    let flood_chat =
        slow.ok("subscribe", json!({"channel": flood_session}))["snapshot"]["state"]["defaultChat"]
            .as_str()
            .unwrap()
            .to_string();
    slow.ok("subscribe", json!({"channel": flood_chat}));
    let mut fast = Ws::client(addr, "fast-app");
    slow.dispatch(1, prompt("t1", "Stream a lot"));
    next_inbound(&host);

    // `slow` stops reading. 20 MB of output for it piles up, yet every host frame is
    // answered at once.
    let chunk = "x".repeat(64 * 1024);
    let began = Instant::now();
    for i in 0..320 {
        host_push(
            &host,
            100 + i,
            outbound(&flood_chat, &format!("f{i}"), "message", None, &chunk),
        );
    }
    // Then a stream of small edits for its own turn: 400 deltas waiting for one part merge.
    let mut text = String::new();
    for i in 0..400 {
        text.push_str(&format!("w{i} "));
        let kind = if i == 0 {
            "stream_start"
        } else {
            "stream_update"
        };
        host_push(
            &host,
            1000 + i,
            outbound(PRIMARY_CHAT, &format!("d{i}"), kind, Some("s1"), &text),
        );
    }
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "the host was held up"
    );

    // Its cancel is still read and acted on while its output is stuck.
    slow.dispatch_now(
        2,
        json!({"type": "chat/turnCancelled", "turnId": "t1", "duration": 1}),
    );
    let barge = host.recv_method(method::BARGE_IN, T);
    assert!(
        barge.is_some(),
        "the cancel reached the host while the client was not reading"
    );
    // Another client is not held up either.
    fast.action("chat/turnCancelled");

    // When `slow` reads again, it gets everything, with the deltas merged in order.
    let (mut deltas, mut merged) = (0, String::new());
    loop {
        let v = slow.next();
        let action = &v["params"]["action"];
        match action["type"].as_str() {
            Some("chat/delta") if v["params"]["channel"] == PRIMARY_CHAT => {
                deltas += 1;
                merged.push_str(action["content"].as_str().unwrap());
            }
            Some("chat/turnCancelled") if v["params"]["channel"] == PRIMARY_CHAT => break,
            _ => {}
        }
    }
    assert_eq!(merged, text);
    assert!(deltas < 400, "{deltas} delta frames: none were merged");
    sense.shutdown();
}

#[test]
fn history_survives_a_restart_and_older_turns_page_in() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("ahp-state.json");
    // A state file as an earlier version wrote it: 60 turns, parts tagged `type`.
    let turns: Vec<Value> = (0..60)
        .map(|i| json!({"id": format!("turn-{i}"), "startedAt": "2026-01-01T00:00:00.000Z",
            "duration": 5, "message": {"text": format!("question {i}"), "origin": {"kind": "user"}},
            "responseParts": [{"type": "markdown", "id": format!("p{i}"), "content": format!("answer {i}")}],
            "state": "complete"}))
        .collect();
    let saved = json!({"version": 1, "ids": 100, "receipts": {}, "sessions": [{
        "uri": PRIMARY_SESSION, "title": "Ouroboros", "provider": "ouroboros",
        "workingDirectories": [], "createdAt": "2026-01-01T00:00:00.000Z",
        "modifiedAt": "2026-01-01T00:00:00.000Z", "defaultChat": PRIMARY_CHAT, "primary": true,
        "chats": [{"uri": PRIMARY_CHAT, "title": "Ouroboros", "modifiedAt": "2026-01-01T00:00:00.000Z",
            "turns": turns, "seen": []}]}]});
    std::fs::write(&state, saved.to_string()).unwrap();

    let (sense, _host, _) = start(Some(&state));
    let mut a = Ws::open(sense.local_addr());
    let r = a.ok(
        "reconnect",
        json!({"channel": "ahp-root://", "clientId": "app", "lastSeenServerSeq": 7,
        "subscriptions": [PRIMARY_CHAT]}),
    );
    let chat = &r["snapshots"][0]["state"];
    let window = chat["turns"].as_array().unwrap();
    assert_eq!(window.len(), 50);
    assert_eq!(window[0]["id"], "turn-10");
    assert_eq!(chat["turnsNextCursor"], "before:turn-10");
    assert_eq!(window[49]["responseParts"][0]["kind"], "markdown");
    window
        .iter()
        .for_each(|t| assert_known_part(&t["responseParts"][0]));

    let bad = a.call(
        "fetchTurns",
        json!({"channel": PRIMARY_CHAT, "cursor": "before:nope"}),
    );
    assert_eq!(bad["error"]["code"], -32602);
    a.ok(
        "fetchTurns",
        json!({"channel": PRIMARY_CHAT, "cursor": "before:turn-10"}),
    );
    let loaded = a.action("chat/turnsLoaded")["action"].clone();
    let older = loaded["turns"].as_array().unwrap();
    assert_eq!((older.len(), older[0]["id"].as_str()), (10, Some("turn-0")));
    assert!(
        loaded.get("turnsNextCursor").is_none(),
        "everything is loaded"
    );
    // A stale cursor for turns already loaded changes nothing.
    a.ok(
        "fetchTurns",
        json!({"channel": PRIMARY_CHAT, "cursor": "before:turn-10"}),
    );

    let sessions = a.ok("listSessions", json!({"channel": "ahp-root://"}));
    assert_eq!(sessions["items"][0]["resource"], PRIMARY_SESSION);
    sense.shutdown();
}

#[test]
fn health_reports_the_link_the_clients_and_the_turns() {
    let (sense, host, connector) = start(None);
    let addr = sense.local_addr();
    let (status, h) = health(addr);
    assert_eq!(status, 200);
    assert_eq!(
        h,
        json!({"ok": true, "connected": false, "clients": 0, "host_connected": true,
            "active_sessions": 0, "last_turn_ms": null, "failed_frames": 0, "paused": false,
            "problem": null})
    );

    let mut a = Ws::client(addr, "app");
    a.send(json!("not an object"));
    a.ok("ping", json!({}));
    a.dispatch(1, prompt("t1", "Hi"));
    next_inbound(&host);
    let (_, h) = health(addr);
    assert_eq!(
        (h["connected"].as_bool(), h["clients"].as_u64()),
        (Some(true), Some(1))
    );
    assert_eq!(h["active_sessions"], 1);
    assert_eq!(h["failed_frames"], 1);
    host_push(
        &host,
        1,
        outbound(PRIMARY_CHAT, "o1", "message", None, "Hello!"),
    );
    a.action("chat/turnComplete");
    let (_, h) = health(addr);
    assert_eq!(h["active_sessions"], 0);
    assert!(h["last_turn_ms"].as_u64().unwrap() > 0);

    // Only loopback callers are answered, as for the WebSocket.
    assert_eq!(get(addr, "/health", "Host: ouro.example\r\n").0, 403);
    let origin = format!("Host: {addr}\r\nOrigin: http://ouro.example\r\n");
    assert_eq!(get(addr, "/health", &origin).0, 403);

    // Losing the host link is a problem the probe sees.
    MockHost::refuse_next(&connector, 1000);
    host.drop_connection();
    let (status, h) = wait_for_health(addr, |h| h["ok"] == false);
    assert_eq!(status, 503, "{h}");
    assert_eq!(h["host_connected"], false);
    assert!(h["problem"].as_str().unwrap().contains("Ouroboros host"));
    sense.shutdown();
}
