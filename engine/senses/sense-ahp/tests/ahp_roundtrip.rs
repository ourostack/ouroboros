//! A full live loopback round trip: a real WebSocket client against the real server on
//! 127.0.0.1:0, with `MockHost` standing in for the Ouroboros host. Synthetic data only.

use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{ContentBlock, Decision, Frame, InboundParams, Limits, NullSink, method};
use sense_ahp::{AhpSense, AhpSenseConfig, PeerToolError};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tungstenite::{Message, WebSocket};

const T: Duration = Duration::from_secs(60);
static FRAMES: AtomicUsize = AtomicUsize::new(0);

struct Ws {
    ws: WebSocket<TcpStream>,
    queue: VecDeque<Value>,
    next_id: u64,
}

fn connect_stream(addr: std::net::SocketAddr) -> TcpStream {
    let stream = TcpStream::connect_timeout(&addr, T)
        .unwrap_or_else(|e| panic!("failed to connect to {addr} within {T:?}: {e}"));
    stream.set_nodelay(true).unwrap();
    stream.set_read_timeout(Some(T)).unwrap();
    stream.set_write_timeout(Some(T)).unwrap();
    stream
}

fn assert_handshake_rejected_403(
    addr: std::net::SocketAddr,
    host_header: &str,
    origin: Option<&str>,
) {
    let mut builder = tungstenite::http::Request::builder()
        .uri(format!("ws://{addr}/"))
        .header("Host", host_header)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
    if let Some(origin) = origin {
        builder = builder.header("Origin", origin);
    }
    let req = builder.body(()).unwrap();
    let stream = connect_stream(addr);
    let err = tungstenite::client(req, stream)
        .expect_err("server must reject non-loopback Host or Origin");
    match err {
        tungstenite::HandshakeError::Failure(tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), 403);
            assert!(resp.headers().contains_key("content-length"));
            assert_eq!(
                resp.headers()
                    .get("connection")
                    .and_then(|v| v.to_str().ok()),
                Some("close")
            );
        }
        tungstenite::HandshakeError::Interrupted(_) => {
            panic!(
                "timed out waiting for HTTP 403 rejection from {addr} after {T:?} \
                 (Host={host_header:?}, Origin={origin:?})"
            );
        }
        tungstenite::HandshakeError::Failure(tungstenite::Error::Io(io))
            if matches!(
                io.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            panic!(
                "timed out waiting for HTTP 403 rejection from {addr} after {T:?} \
                 (Host={host_header:?}, Origin={origin:?}): {io}"
            );
        }
        other => panic!(
            "expected HTTP 403 rejection (Host={host_header:?}, Origin={origin:?}), got {other:?}"
        ),
    }
}

impl Ws {
    fn connect(addr: std::net::SocketAddr) -> Ws {
        let stream = connect_stream(addr);
        let (ws, _) = tungstenite::client(format!("ws://{addr}"), stream)
            .unwrap_or_else(|e| panic!("WebSocket handshake to {addr} failed within {T:?}: {e}"));
        Ws {
            ws,
            queue: VecDeque::new(),
            next_id: 1,
        }
    }

    fn send_raw(&mut self, text: String) {
        FRAMES.fetch_add(1, Ordering::SeqCst);
        self.ws.send(Message::text(text)).unwrap();
    }

    fn read(&mut self) -> Option<Value> {
        loop {
            match crate::next_message(&mut self.ws) {
                Ok(Message::Text(t)) => {
                    FRAMES.fetch_add(1, Ordering::SeqCst);
                    return Some(serde_json::from_str(t.as_str()).unwrap());
                }
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        let frame = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.send_raw(frame.to_string());
    }

    /// Sends a request and returns its response frame; notifications that arrive first are queued.
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send_raw(frame.to_string());
        loop {
            let v = self.read().expect("connection closed before response");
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

    fn err_code(&mut self, method: &str, params: Value) -> i64 {
        let r = self.call(method, params);
        r["error"]["code"]
            .as_i64()
            .unwrap_or_else(|| panic!("expected an error from {method}, got {r}"))
    }

    /// The next `action` notification whose action type is `kind`.
    fn action(&mut self, kind: &str) -> Value {
        loop {
            let v = match self.queue.pop_front() {
                Some(v) => v,
                None => self
                    .read()
                    .expect("connection closed waiting for an action"),
            };
            if v["method"] == "action" && v["params"]["action"]["type"] == kind {
                return v["params"].clone();
            }
        }
    }

    fn notification(&mut self, method: &str) -> Value {
        loop {
            let v = match self.queue.pop_front() {
                Some(v) => v,
                None => self
                    .read()
                    .expect("connection closed waiting for a notification"),
            };
            if v["method"] == method {
                return v["params"].clone();
            }
        }
    }

    fn dispatch(&mut self, channel: &str, seq: u64, action: Value) -> Value {
        self.call(
            "dispatchAction",
            json!({"channel": channel, "clientSeq": seq, "action": action}),
        )
    }
}

fn host_push(host: &MockHost, id: u64, params: Value) {
    let mut value = params;
    host.stamp(&mut value, &host.meta());
    assert!(host.push_raw(method::OUTBOUND, value, Some(id)));
    let deadline = std::time::Instant::now() + T;
    loop {
        let left = deadline
            .checked_duration_since(std::time::Instant::now())
            .expect("plugin answered the outbound");
        match host.recv(left).expect("plugin answered the outbound") {
            Frame::Response { id: rid, outcome } if rid == id => {
                assert!(outcome.is_ok(), "{outcome:?}");
                return;
            }
            _ => {}
        }
    }
}

fn outbound(chat: &str, key: &str, kind: &str, stream: Option<&str>, text: &str) -> Value {
    let mut v = json!({
        "idempotency_key": key, "transport": "ahp", "conversation_id": chat,
        "kind": kind, "text": text
    });
    if let Some(s) = stream {
        v["stream_id"] = json!(s);
    }
    v
}

fn next_inbound(host: &MockHost) -> InboundParams {
    let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, T) else {
        panic!("expected sense.inbound")
    };
    serde_json::from_value(params).unwrap()
}

fn tool(name: &str) -> Value {
    json!({"name": name, "title": name})
}

fn user_message(text: &str, model_text: Option<&str>) -> Value {
    let mut m = json!({"text": text, "origin": {"kind": "user"}});
    if let Some(mt) = model_text {
        m["_meta"] = json!({"copilot.modelText": mt});
    }
    m
}

#[test]
fn stop_reaches_the_host_before_the_next_queued_message_exactly_once() {
    for paused in [false, true] {
        let (host, connector) = MockHost::new("ahp-token", Limits::default(), true);
        let cfg = AhpSenseConfig::new("ahp-token", "127.0.0.1:0".parse().unwrap());
        let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
        assert!(sense.client().wait_connected(T));
        let chat = sense.hub().primary_chat_uri().to_string();
        let mut app = Ws::connect(sense.local_addr());
        app.ok(
            "initialize",
            json!({"channel": "ahp-root://", "protocolVersions": ["1.0.0"],
                "clientId": "stop-test"}),
        );
        app.ok("subscribe", json!({"channel": chat}));
        app.ok(
            "dispatchAction",
            json!({"channel": chat, "clientSeq": 1, "action": {
                "type": "chat/turnStarted", "turnId": "first",
                "startedAt": "2025-01-01T00:00:00.000Z",
                "message": user_message("first message", None)}}),
        );
        let first = next_inbound(&host);
        assert_eq!(first.idempotency_key, format!("ahp:{chat}:first"));
        app.action("chat/turnStarted");
        app.ok(
            "dispatchAction",
            json!({"channel": chat, "clientSeq": 2, "action": {
                "type": "chat/pendingMessageSet", "kind": "queued", "id": "second",
                "message": user_message("second message", None)}}),
        );
        app.action("chat/pendingMessageSet");
        if paused {
            sense.hub().set_paused(true);
        }
        app.ok(
            "dispatchAction",
            json!({"channel": chat, "clientSeq": 3, "action": {
                "type": "chat/turnCancelled", "turnId": "first", "duration": 0}}),
        );
        let stopped = app.action("chat/turnCancelled");
        assert_eq!(stopped["action"]["turnId"], "first");
        let stop = loop {
            match host.recv(T).expect("Stop reaches the host") {
                Frame::Notification { method: m, params } if m == method::BARGE_IN => {
                    break params;
                }
                Frame::Request {
                    method: m, params, ..
                } if m == method::INBOUND => {
                    panic!("queued message reached the host before Stop: {params}");
                }
                _ => {}
            }
        };
        assert_eq!(stop["call_id"], chat);
        assert_eq!(stop["message"], first.idempotency_key);
        if paused {
            let snapshot = app.ok("subscribe", json!({"channel": chat}));
            assert_eq!(
                snapshot["snapshot"]["state"]["queuedMessages"][0]["id"],
                "second"
            );
            sense.hub().set_paused(false);
        }
        let removed = app.action("chat/pendingMessageRemoved");
        assert_eq!(removed["action"]["id"], "second");
        let started = app.action("chat/turnStarted");
        assert_eq!(started["action"]["queuedMessageId"], "second");
        let second_turn = started["action"]["turnId"].as_str().unwrap();
        let second = next_inbound(&host);
        assert_eq!(second.idempotency_key, format!("ahp:{chat}:pending:second"));
        assert_eq!(
            second.content_blocks,
            vec![ContentBlock::Text {
                text: "second message".into()
            }]
        );
        let mut reply = outbound(&chat, "second-reply", "message", None, "second finished");
        host.stamp(&mut reply, &host.meta());
        assert!(host.push_raw(method::OUTBOUND, reply, Some(900)));
        assert!(host.recv_response(900, T).unwrap().is_ok());
        let completed = app.action("chat/turnComplete");
        assert_eq!(completed["action"]["turnId"], second_turn);
        let snapshot = app.ok("subscribe", json!({"channel": chat}));
        let turns = &snapshot["snapshot"]["state"];
        assert_eq!(turns["turns"].as_array().unwrap().len(), 2);
        assert_eq!(turns["turns"][0]["state"], "cancelled");
        assert_eq!(turns["turns"][1]["state"], "complete");
        println!(
            "synthetic AHP Stop: paused={paused}, stopped={}, queued={} once, states=cancelled/complete",
            first.idempotency_key, second.idempotency_key
        );
        sense.shutdown();
        while let Some(frame) = host.recv(Duration::ZERO) {
            match frame {
                Frame::Request {
                    method: m, params, ..
                } if m == method::INBOUND => {
                    panic!("queued message delivered again: {params}");
                }
                Frame::Notification { method: m, params } if m == method::BARGE_IN => {
                    panic!("unexpected additional Stop: {params}");
                }
                _ => {}
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "child fixture, run by a_short_pause_preserves_the_ahp_connection"]
fn paused_ahp_subject() {
    use crate::paused_process::{input, report};
    assert_eq!(input(), "start");
    let (_host, connector) = MockHost::new("ahp-token", Limits::default(), true);
    let cfg = AhpSenseConfig::new("ahp-token", "127.0.0.1:0".parse().unwrap());
    let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(T));
    report(sense.local_addr());
    assert_eq!(input(), "quit");
    sense.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn a_short_pause_preserves_the_ahp_connection() {
    use crate::paused_process::Subject;
    let subject = Subject::start("ahp_roundtrip::paused_ahp_subject", "start");
    let mut client = Ws::connect(subject.receive().parse().unwrap());
    client.ok(
        "initialize",
        json!({
            "channel": "ahp-root://", "protocolVersions": ["1.0.0"], "clientId": "pause-test"
        }),
    );
    for paused in [false, true] {
        for _ in 0..12 {
            std::thread::sleep(Duration::from_millis(20));
            if paused {
                subject.pause();
            }
            client.ok("ping", json!({}));
        }
    }
    client.ws.close(None).unwrap();
    match client.ws.read() {
        Ok(Message::Close(_))
        | Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed)
        | Err(tungstenite::Error::Protocol(
            tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        )) => {}
        Err(tungstenite::Error::Io(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
            ) => {}
        other => panic!("the closed AHP connection did not terminate: {other:?}"),
    }
    subject.finish();
}

#[test]
fn live_loopback_round_trip() {
    let (host, connector) = MockHost::new("ahp-token", Limits::default(), true);
    let mut cfg = AhpSenseConfig::new("ahp-token", "127.0.0.1:0".parse().unwrap());
    cfg.hub.working_directories = vec!["/work/demo".into()];
    cfg.heartbeat_override = Some(Duration::from_millis(50));
    let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(T));
    let addr = sense.local_addr();
    assert!(addr.ip().is_loopback() && addr.port() != 0);
    let peers = sense.peer_tools();
    let session = sense.hub().primary_session_uri().to_string();
    let chat = sense.hub().primary_chat_uri().to_string();

    // Handshake: ping works before initialize, everything else waits for it.
    let mut a = Ws::connect(addr);
    a.ok("ping", json!({}));
    assert_eq!(
        a.err_code("listSessions", json!({"channel": "ahp-root://"})),
        -32600
    );
    let r = a.call(
        "initialize",
        json!({"channel": "ahp-root://", "protocolVersions": ["9.9.9"], "clientId": "client-a"}),
    );
    assert_eq!(r["error"]["code"], -32005);
    assert!(
        r["error"]["data"]["supportedVersions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "1.0.0")
    );
    assert_eq!(
        a.err_code(
            "initialize",
            json!({"channel": "ahp-root://", "protocolVersions": ["1.0.0"]})
        ),
        -32602
    );
    let init = a.ok(
        "initialize",
        json!({
            "channel": "ahp-root://", "protocolVersions": ["9.9.9", "1.0.0"], "clientId": "client-a",
            "clientInfo": {"name": "synthetic-client"}, "initialSubscriptions": ["ahp-root://"]
        }),
    );
    assert_eq!(init["protocolVersion"], "1.0.0");
    assert_eq!(init["snapshots"].as_array().unwrap().len(), 1);
    assert_eq!(
        a.err_code(
            "initialize",
            json!({"channel": "ahp-root://", "protocolVersions": ["1.0.0"], "clientId": "client-a"})
        ),
        -32600
    );

    // Sessions and subscriptions.
    let list = a.ok("listSessions", json!({"channel": "ahp-root://"}));
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["items"][0]["title"], "Ouroboros");
    assert_eq!(list["items"][0]["resource"], json!(session));
    assert_eq!(
        a.err_code(
            "listSessions",
            json!({"channel": "ahp-root://", "limit": 0})
        ),
        -32602
    );
    assert_eq!(
        a.err_code(
            "listSessions",
            json!({"channel": "ahp-root://", "cursor": "zzz"})
        ),
        -32602
    );
    assert_eq!(a.err_code("frobnicate", json!({})), -32601);
    let snap = a.ok("subscribe", json!({"channel": session}));
    assert_eq!(snap["snapshot"]["resource"], json!(session));
    let snap = a.ok("subscribe", json!({"channel": chat}));
    assert_eq!(snap["snapshot"]["resource"], json!(chat));
    assert_eq!(
        a.err_code("subscribe", json!({"channel": "ahp-chat:/nope"})),
        -32008
    );
    assert_eq!(
        a.err_code("subscribe", json!({"channel": "ahp-session:/nope"})),
        -32001
    );
    assert_eq!(a.err_code("subscribe", json!({})), -32602);

    // A second client that never subscribed may not dispatch actions.
    let mut b = Ws::connect(addr);
    b.ok(
        "initialize",
        json!({"channel": "ahp-root://", "protocolVersions": ["1.0.0"], "clientId": "client-b"}),
    );
    let turn = |id: &str, msg: Value| json!({"type": "chat/turnStarted", "turnId": id, "startedAt": "2025-01-01T00:00:00.000Z", "message": msg});
    assert_eq!(
        b.dispatch(&chat, 1, turn("tb", user_message("hi", None)))["error"]["code"],
        -32009
    );
    assert_eq!(
        b.err_code("createSession", json!({"channel": "ahp-root://"})),
        -32009
    );

    // No client has registered tools yet.
    assert!(matches!(
        peers.call(sense_ahp::PeerToolCall::new(
            "create_session",
            json!({}),
            Duration::from_secs(1)
        )),
        Err(PeerToolError::UnsupportedByPeer { .. })
    ));
    let active = |tools: Vec<Value>, id: &str| json!({"type": "session/activeClientSet", "activeClient": {"clientId": id, "tools": tools}});
    assert_eq!(
        a.dispatch(
            &session,
            1,
            active(vec![tool("send_session_message")], "someone-else")
        )["error"]["code"],
        -32009
    );
    a.ok("dispatchAction", json!({"channel": session, "clientSeq": 2, "action": active(vec![tool("send_session_message"), tool("create_session")], "client-a")}));
    let echoed = a.action("session/activeClientSet");
    assert_eq!(echoed["origin"]["clientId"], "client-a");
    let tools = peers.advertised(None).unwrap();
    assert_eq!(tools.len(), 2);
    assert!(matches!(
        peers.call(sense_ahp::PeerToolCall::new("get_sessions_status", json!({}), Duration::from_secs(1))),
        Err(PeerToolError::UnsupportedByPeer { tool, .. }) if tool == "get_sessions_status"
    ));

    // A peer-relayed prompt reaches the host clean, with attribution.
    let envelope = "<cross_session_message from_session_id=\"sess-77\" from_title=\"Sibling\" kind=\"ask\">\nPlease summarise the plan.\n</cross_session_message>";
    let first = turn("t1", user_message("raw wrapper text", Some(envelope)));
    a.notify(
        "dispatchAction",
        json!({"channel": chat, "clientSeq": 3, "action": first.clone()}),
    );
    let echoed = a.action("chat/turnStarted");
    assert_eq!(echoed["action"]["turnId"], "t1");
    assert_eq!(echoed["origin"]["clientSeq"], 3);
    let inbound = next_inbound(&host);
    assert_eq!(inbound.transport, "ahp");
    assert_eq!(inbound.sender_external_id, "client-a");
    assert_eq!(inbound.conversation_id, chat);
    assert_eq!(inbound.idempotency_key, format!("ahp:{chat}:t1"));
    assert_eq!(
        inbound.content_blocks,
        vec![ContentBlock::Text {
            text: "Please summarise the plan.".into()
        }]
    );
    assert_eq!(inbound.transport_meta["admitted"], true);
    let meta = &inbound.transport_meta["ahp"];
    assert_eq!(meta["peer"]["sender_session_id"], "sess-77");
    assert_eq!(meta["peer"]["sender_title"], "Sibling");
    assert_eq!(meta["peer"]["attributes"]["kind"], "ask");

    // A second turn while the first is open is refused; a retry of the first is a no-op.
    assert_eq!(
        a.dispatch(&chat, 4, turn("t2", user_message("again", None)))["error"]["code"],
        -32004
    );
    a.ok(
        "dispatchAction",
        json!({"channel": chat, "clientSeq": 3, "action": first}),
    );
    assert!(
        host.recv_method(method::INBOUND, Duration::from_millis(200))
            .is_none()
    );

    // The host streams its reply.
    host_push(
        &host,
        101,
        outbound(&chat, "o1", "stream_start", Some("s1"), "Hel"),
    );
    let part = a.action("chat/responsePart");
    assert_eq!(part["action"]["turnId"], "t1");
    let part_id = part["action"]["part"]["id"].as_str().unwrap().to_string();
    assert_eq!(a.action("chat/delta")["action"]["content"], "Hel");
    host_push(
        &host,
        102,
        outbound(&chat, "o2", "stream_update", Some("s1"), "Hello wor"),
    );
    let d = a.action("chat/delta");
    assert_eq!(
        (
            d["action"]["content"].as_str(),
            d["action"]["partId"].as_str()
        ),
        (Some("lo wor"), Some(part_id.as_str()))
    );
    host_push(
        &host,
        103,
        outbound(&chat, "o3", "stream_update", Some("s1"), "Howdy"),
    );
    let replace = a.action("chat/responsePart");
    assert_eq!(replace["action"]["part"]["kind"], "markdown");
    assert_eq!(replace["action"]["part"]["content"], "Howdy");
    assert_eq!(replace["action"]["_meta"]["ouro.replaces"], json!(part_id));
    host_push(
        &host,
        104,
        outbound(&chat, "o4", "stream_final", Some("s1"), "Howdy!"),
    );
    assert_eq!(a.action("chat/delta")["action"]["content"], "!");
    let done = a.action("chat/turnComplete");
    assert_eq!(done["action"]["turnId"], "t1");
    assert!(done["serverSeq"].as_i64().unwrap() > echoed["serverSeq"].as_i64().unwrap());

    // The host asks for approval: a tool call awaiting confirmation whose options keep the
    // host's digests. Approving round-trips the approve option's digest.
    let approval = |key: &str| {
        let mut v = outbound(
            &chat,
            key,
            "message",
            None,
            "Run the deploy? (plain-text copy)",
        );
        v["composed_ui"] = json!({
            "title": "Run the deploy?", "body": "synthetic",
            "actions": [
                {"id": "ok", "label": "Approve", "style": "primary", "approval_digest": "digest-grant"},
                {"id": "no", "label": "Deny", "style": "destructive", "approval_digest": "digest-deny"}
            ]
        });
        v
    };
    host_push(&host, 105, approval("ap1"));
    let ready = a.action("chat/toolCallReady");
    let call_id = ready["action"]["toolCallId"].as_str().unwrap().to_string();
    let turn_id = ready["action"]["turnId"].as_str().unwrap().to_string();
    assert_eq!(ready["action"]["confirmationTitle"], "Run the deploy?");
    assert_eq!(
        ready["action"]["options"],
        json!([{"id": "ok", "label": "Approve", "kind": "approve"},
               {"id": "no", "label": "Deny", "kind": "deny"}])
    );
    let confirm = |approved: bool, option: Option<&str>| {
        let mut a = json!({"type": "chat/toolCallConfirmed", "turnId": turn_id,
            "toolCallId": call_id, "approved": approved});
        if let Some(o) = option {
            a["selectedOptionId"] = json!(o);
        }
        a
    };
    assert_eq!(
        a.err_code("dispatchAction", json!({"channel": chat, "clientSeq": 6, "action": {
            "type": "chat/toolCallConfirmed", "turnId": turn_id, "toolCallId": "unknown", "approved": true}})),
        -32602
    );
    assert_eq!(
        a.err_code(
            "dispatchAction",
            json!({"channel": chat, "clientSeq": 6, "action": confirm(true, Some("no"))})
        ),
        -32602,
        "approving with the deny option is refused"
    );
    a.ok(
        "dispatchAction",
        json!({"channel": chat, "clientSeq": 7, "action": confirm(true, Some("ok"))}),
    );
    let answer = next_inbound(&host);
    assert_eq!(
        answer.content_blocks,
        vec![ContentBlock::ApprovalAnswer {
            request_id: call_id.clone(),
            digest: "digest-grant".into(),
            decision: Decision::Granted
        }]
    );
    assert_eq!(answer.sender_external_id, "client-a");
    assert_eq!(
        a.action("chat/toolCallComplete")["action"]["result"]["success"],
        true
    );
    a.action("chat/turnComplete");
    host_push(&host, 106, approval("ap2"));
    let ready = a.action("chat/toolCallReady");
    let (turn_id, call_id) = (
        ready["action"]["turnId"].as_str().unwrap().to_string(),
        ready["action"]["toolCallId"].as_str().unwrap().to_string(),
    );
    a.ok("dispatchAction", json!({"channel": chat, "clientSeq": 8, "action": {
        "type": "chat/toolCallConfirmed", "turnId": turn_id, "toolCallId": call_id, "approved": false}}));
    let answer = next_inbound(&host);
    assert!(matches!(
        &answer.content_blocks[0],
        ContentBlock::ApprovalAnswer { digest, decision: Decision::Denied, .. } if digest == "digest-deny"
    ));
    a.action("chat/turnComplete");

    // Outbound client tool call: start, ready, the client completes it.
    let caller = {
        let peers = peers.clone();
        std::thread::spawn(move || peers.send_session_message("ahp-session:/peer", "ping peer", T))
    };
    let start = a.action("chat/toolCallStart");
    assert_eq!(start["action"]["toolName"], "send_session_message");
    assert_eq!(start["action"]["contributor"]["clientId"], "client-a");
    let ready = a.action("chat/toolCallReady");
    assert!(
        ready["action"]["toolInput"]
            .as_str()
            .unwrap()
            .contains("ping peer")
    );
    let (turn_id, call_id) = (
        start["action"]["turnId"].as_str().unwrap().to_string(),
        start["action"]["toolCallId"].as_str().unwrap().to_string(),
    );
    let complete = |turn_id: &str, call_id: &str, structured: Value| {
        json!({"type": "chat/toolCallComplete", "turnId": turn_id, "toolCallId": call_id, "result": {
            "success": true, "pastTenseMessage": "Done", "structuredContent": structured}})
    };
    // Only the owner of the call may complete it.
    assert_eq!(
        b.dispatch(&chat, 9, complete(&turn_id, &call_id, json!({})))["error"]["code"],
        -32009
    );
    a.ok("dispatchAction", json!({"channel": chat, "clientSeq": 9, "action": complete(&turn_id, &call_id, json!({"delivered": true}))}));
    let result = caller.join().unwrap().unwrap();
    assert!(result.success);
    assert_eq!(result.structured_content.unwrap()["delivered"], true);
    a.action("chat/turnComplete");

    // create_session lists the spawned session afterwards.
    let spawner = {
        let peers = peers.clone();
        std::thread::spawn(move || peers.create_session("Task: audit", Some("go"), T))
    };
    let start = a.action("chat/toolCallStart");
    assert_eq!(start["action"]["toolName"], "create_session");
    let (turn_id, call_id) = (
        start["action"]["turnId"].as_str().unwrap().to_string(),
        start["action"]["toolCallId"].as_str().unwrap().to_string(),
    );
    a.action("chat/toolCallReady");
    a.ok("dispatchAction", json!({"channel": chat, "clientSeq": 10, "action": complete(&turn_id, &call_id, json!({"title": "Task: audit"}))}));
    let (_, spawned) = spawner.join().unwrap().unwrap();
    let spawned = spawned.expect("session registered");
    let added = a.notification("root/sessionAdded");
    assert_eq!(added["summary"]["resource"], json!(spawned));
    let list = a.ok(
        "listSessions",
        json!({"channel": "ahp-root://", "limit": 1}),
    );
    assert_eq!(list["nextCursor"], "1");
    let list = a.ok(
        "listSessions",
        json!({"channel": "ahp-root://", "cursor": "1"}),
    );
    assert_eq!(list["items"][0]["title"], "Task: audit");

    // A tool call nobody answers times out and its turn is closed.
    assert!(matches!(
        peers.send_session_message("ahp-session:/peer", "late", Duration::from_millis(200)),
        Err(PeerToolError::Timeout { .. })
    ));
    a.action("chat/turnCancelled");

    // Error codes.
    assert_eq!(
        a.err_code("dispatchAction", json!({"channel": chat, "clientSeq": 11})),
        -32602
    );
    assert_eq!(
        a.err_code(
            "dispatchAction",
            json!({"channel": chat, "clientSeq": 11, "action": {"type": "chat/nonsense"}})
        ),
        -32602
    );
    assert_eq!(
        a.err_code("dispatchAction", json!({"channel": "ahp-chat:/missing", "clientSeq": 12, "action": {"type": "chat/turnCancelled", "turnId": "x", "duration": 0}})),
        -32008
    );
    assert_eq!(
        a.err_code("dispatchAction", json!({"channel": "ahp-session:/missing", "clientSeq": 13, "action": active(vec![], "client-a")})),
        -32001
    );
    assert_eq!(
        a.err_code("disposeSession", json!({"channel": session})),
        -32009
    );
    a.notify("dispatchAction", json!({"channel": chat, "clientSeq": 14, "action": {"type": "chat/turnCancelled", "turnId": "nope", "duration": 0}}));
    let rejected = a.action("chat/turnCancelled");
    assert!(rejected["rejectionReason"].is_string(), "{rejected}");

    // Pause refuses new prompts; resume accepts them.
    sense.hub().set_paused(true);
    assert_eq!(
        a.dispatch(&chat, 15, turn("t3", user_message("hold", None)))["error"]["code"],
        -32009
    );
    sense.hub().set_paused(false);
    a.ok("unsubscribe", json!({"channel": session}));
    a.ok(
        "dispatchAction",
        json!({"channel": chat, "clientSeq": 16, "action": turn("t4", user_message("last", None))}),
    );
    assert_eq!(
        next_inbound(&host).idempotency_key,
        format!("ahp:{chat}:t4")
    );

    // Shutdown never leaves a started turn without a terminal action.
    sense.shutdown();
    let cancelled = a.action("chat/turnCancelled");
    assert_eq!(cancelled["action"]["turnId"], "t4");
    assert!(a.read().is_none(), "the server closes the connection");

    let frames = FRAMES.load(Ordering::SeqCst);
    assert!(frames >= 40, "only {frames} frames");
    println!("round trip frames: {frames}");
}

#[test]
fn non_loopback_origin_is_rejected_with_403() {
    let (host, connector) = MockHost::new("tok", Limits::default(), true);
    let cfg = AhpSenseConfig::new("tok", "127.0.0.1:0".parse().unwrap());
    let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
    let addr = sense.local_addr();
    assert_handshake_rejected_403(addr, &addr.to_string(), Some("https://evil.example"));
    sense.shutdown();
    drop(host);
}

#[test]
fn rejected_origin_does_not_wedge_accept_loop_or_immediate_shutdown() {
    for _ in 0..10 {
        let (host, connector) = MockHost::new("tok", Limits::default(), true);
        let cfg = AhpSenseConfig::new("tok", "127.0.0.1:0".parse().unwrap());
        let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
        let addr = sense.local_addr();
        assert_handshake_rejected_403(addr, &addr.to_string(), Some("https://evil.example"));
        assert_handshake_rejected_403(addr, "evil.example", None);
        // A valid loopback client still connects immediately after rejected handshakes.
        let mut ws = Ws::connect(addr);
        ws.ok("ping", json!({}));
        drop(ws);
        // Shut down without waiting for the host handshake while `host` is still alive.
        sense.shutdown();
        drop(host);
    }
}

#[test]
fn a_refused_caller_that_sends_more_reads_why_and_then_the_end() {
    let (_host, connector) = MockHost::new("tok", Limits::default(), true);
    let cfg = AhpSenseConfig::new("tok", "127.0.0.1:0".parse().unwrap());
    let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
    let more = "x".repeat(8 * 1024 * 1024);
    let upgrade = "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                   Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    let loopback = "loopback Host and Origin required";
    for (head, status, why) in [
        (
            format!("GET / HTTP/1.1\r\nHost: evil.example\r\n{upgrade}\r\n"),
            "403",
            loopback,
        ),
        (
            "GET /health HTTP/1.1\r\nHost: evil.example\r\n\r\n".into(),
            "403",
            loopback,
        ),
        (
            format!("GET /health HTTP/1.1\r\nX-Long: {}", "x".repeat(8 * 1024)),
            "431",
            "the request head is over 8 KiB",
        ),
    ] {
        let mut caller = connect_stream(sense.local_addr());
        caller.write_all(head.as_bytes()).unwrap();
        // The refusal has been sent before the caller sends the rest.
        assert_eq!(caller.peek(&mut [0]).unwrap(), 1, "{status}");
        caller.write_all(more.as_bytes()).unwrap();
        let mut reply = String::new();
        caller.read_to_string(&mut reply).unwrap();
        let start = format!("HTTP/1.1 {status} ");
        assert!(reply.starts_with(&start) && reply.contains(why), "{reply}");
    }
    sense.shutdown();
}

#[test]
fn a_caller_past_the_connection_limit_reads_why_and_then_the_end() {
    let (_host, connector) = MockHost::new("tok", Limits::default(), true);
    let cfg = AhpSenseConfig::new("tok", "127.0.0.1:0".parse().unwrap());
    let sense = AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap();
    let addr = sense.local_addr();
    let served: Vec<_> = (0..64).map(|_| connect_stream(addr)).collect();
    let mut caller = connect_stream(addr);
    let request = format!("GET / HTTP/1.1\r\nX-Long: {}", "x".repeat(8 * 1024 * 1024));
    caller.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    caller.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
    assert!(
        reply.ends_with(r#""problem":"too many connections are open"}"#),
        "{reply}"
    );
    drop(served);
    sense.shutdown();
}
