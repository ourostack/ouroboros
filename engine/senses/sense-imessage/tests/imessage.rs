use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{
    ContentBlock, Frame, Limits, NullSink, OutboundKind, OutboundParams, ReactionParams, method,
};
use sense_imessage::event::{ParsedEvent, parse_webhook_event};
use sense_imessage::{IMessageConfig, IMessageSense};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type CallLog = Arc<Mutex<Vec<(String, Value)>>>;

fn start_mock_bb() -> std::io::Result<(std::net::SocketAddr, CallLog)> {
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(std::io::Error::other)?;
    let addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| std::io::Error::other("no ip"))?;
    let seen: CallLog = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let url = req.url().to_string();
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let parsed = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
            seen_clone
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((url.clone(), parsed));
            let reply = if url.starts_with("/api/v1/message/text") {
                json!({"status": 200, "data": {"guid": "bb-sent-1"}}).to_string()
            } else if url.starts_with("/api/v1/message/react") {
                json!({"status": 200, "data": {"guid": "bb-react-1"}}).to_string()
            } else {
                json!({"status": 200}).to_string()
            };
            let _ = req.respond(tiny_http::Response::from_string(reply));
        }
    });
    Ok((addr, seen))
}

#[test]
fn parses_messages_filters_from_me_and_decodes_tapbacks() {
    let from_me = json!({
        "type": "new-message",
        "data": {"guid": "m1", "isFromMe": true, "text": "self", "chatGuid": "iMessage;-;+15550100"}
    });
    assert!(matches!(
        parse_webhook_event(&from_me, 100).unwrap(),
        ParsedEvent::Ignored("from_me_echo")
    ));

    let tapback = json!({
        "type": "new-message",
        "data": {
            "guid": "m2",
            "isFromMe": false,
            "chatGuid": "iMessage;-;+15550100",
            "handle": {"address": "+1 (555) 010-0"},
            "associatedMessageType": 2000,
            "associatedMessageGuid": "p:0/orig-guid-1"
        }
    });
    let ParsedEvent::Inbound { params, .. } = parse_webhook_event(&tapback, 200).unwrap() else {
        panic!("expected inbound tapback");
    };
    assert_eq!(params.transport, "imessage");
    assert_eq!(params.sender_external_id, "+15550100");
    assert_eq!(
        params.content_blocks,
        vec![ContentBlock::Reaction {
            target_external_id: "orig-guid-1".into(),
            name: "heart".into(),
        }]
    );
}

#[test]
fn imessage_sense_roundtrip_webhook_auth_outbound_stream_and_reactions() {
    let (bb_addr, bb_calls) = start_mock_bb().unwrap();
    let (host, connector) = MockHost::new("tok-bb", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    cfg.allow_loopback_http = true;
    let sense =
        IMessageSense::start(cfg, "tok-bb", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(Duration::from_secs(3)));
    let listen = sense.local_addr().unwrap();

    // Unauthenticated webhook rejected with 401.
    let unauth = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-BlueBubbles-Secret", "wrong")
        .send_string("{}");
    assert!(matches!(unauth, Err(ureq::Error::Status(401, _))));

    // Authenticated inbound message reaches MockHost.
    let payload = json!({
        "type": "new-message",
        "data": {
            "guid": "msg-in-1",
            "isFromMe": false,
            "chatGuid": "iMessage;-;+15550199",
            "handle": {"address": "+15550199"},
            "text": "hello from iMessage",
            "threadOriginatorGuid": "root-1"
        }
    });
    let ok = ureq::post(&format!("http://{listen}/webhook"))
        .set("X-BlueBubbles-Secret", "hook-secret")
        .send_string(&payload.to_string())
        .unwrap();
    assert_eq!(ok.status(), 200);

    let frame = host
        .recv_method(method::INBOUND, Duration::from_secs(2))
        .expect("inbound frame should reach host");
    let Frame::Request { params, .. } = frame else {
        panic!("expected request frame");
    };
    assert_eq!(params["transport"], "imessage");
    assert_eq!(params["conversation_id"], "iMessage;-;+15550199");
    assert_eq!(params["thread_id"], "root-1");
    assert_eq!(params["sender_external_id"], "+15550199");

    // Outbound message + reaction roundtrip from host to mock BlueBubbles REST API.
    let out = OutboundParams {
        meta: host.meta(),
        idempotency_key: "out-1".into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550199".into(),
        thread_id: Some("root-1".into()),
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Hello back!".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &out, Some(50)));
    let resp = host.recv(Duration::from_secs(2)).expect("outbound receipt");
    assert!(matches!(
        resp,
        Frame::Response {
            id: 50,
            outcome: Ok(_)
        }
    ));

    let react = ReactionParams {
        meta: host.meta(),
        idempotency_key: "react-1".into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550199".into(),
        target_external_id: "msg-in-1".into(),
        name: "thumbs_up".into(),
    };
    assert!(host.push(method::REACTION, &react, Some(51)));
    let rresp = host.recv(Duration::from_secs(2)).expect("reaction receipt");
    assert!(matches!(
        rresp,
        Frame::Response {
            id: 51,
            outcome: Ok(_)
        }
    ));

    let calls = bb_calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|(u, b)| u.starts_with("/api/v1/message/text")
                && b["selectedMessageGuid"] == "msg-in-1")
    );
    assert!(
        calls
            .iter()
            .any(|(u, b)| u.starts_with("/api/v1/message/react") && b["reaction"] == "like")
    );
    drop(calls);

    // Idempotent replay returns cached receipt without hitting BlueBubbles again.
    let before = bb_calls.lock().unwrap().len();
    assert!(host.push(method::OUTBOUND, &out, Some(52)));
    assert!(matches!(
        host.recv(Duration::from_secs(2)),
        Some(Frame::Response {
            id: 52,
            outcome: Ok(_)
        })
    ));
    assert_eq!(bb_calls.lock().unwrap().len(), before);

    // Stream start -> final edits the message cleanly via BlueBubbles private API.
    let s_start = OutboundParams {
        meta: host.meta(),
        idempotency_key: "st-1".into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550199".into(),
        thread_id: None,
        kind: OutboundKind::StreamStart,
        stream_id: Some("stream-bb-1".into()),
        text: "Thinking...".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &s_start, Some(53)));
    assert!(matches!(
        host.recv(Duration::from_secs(2)),
        Some(Frame::Response {
            id: 53,
            outcome: Ok(_)
        })
    ));
    let s_final = OutboundParams {
        meta: host.meta(),
        idempotency_key: "st-2".into(),
        transport: "imessage".into(),
        conversation_id: "iMessage;-;+15550199".into(),
        thread_id: None,
        kind: OutboundKind::StreamFinal,
        stream_id: Some("stream-bb-1".into()),
        text: "Final complete answer.".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &s_final, Some(54)));
    assert!(matches!(
        host.recv(Duration::from_secs(2)),
        Some(Frame::Response {
            id: 54,
            outcome: Ok(_)
        })
    ));
    assert!(
        bb_calls
            .lock()
            .unwrap()
            .iter()
            .any(|(u, _)| u.contains("/edit"))
    );

    sense.stop();
}

#[test]
fn loopback_http_defaults_true_and_proactive_outbound_sends_to_existing_chat_guid() {
    assert!(sense_imessage::is_loopback_http_url(
        "http://127.0.0.1:1234"
    ));
    assert!(sense_imessage::is_loopback_http_url(
        "http://localhost:1234"
    ));
    assert!(sense_imessage::is_loopback_http_url("http://[::1]:1234"));
    assert!(!sense_imessage::is_loopback_http_url(
        "http://example.test:1234"
    ));
    assert!(!sense_imessage::is_loopback_http_url(
        "https://127.0.0.1:1234"
    ));

    let (bb_addr, bb_calls) = start_mock_bb().unwrap();
    let (host, connector) = MockHost::new("tok-bb-pro", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();

    // IMessageConfig::new defaults allow_loopback_http = true for http://127.0.0.1 / http://localhost!
    let cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://{bb_addr}"),
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    assert!(cfg.allow_loopback_http);

    let remote_http = IMessageConfig::new(
        "127.0.0.1:0",
        "http://example.test:1234",
        "bb-pass",
        "hook-secret",
        staging.path().to_path_buf(),
    );
    assert!(!remote_http.allow_loopback_http);

    let sense =
        IMessageSense::start(cfg, "tok-bb-pro", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(Duration::from_secs(3)));

    // Proactive outbound send (no prior inbound webhook) to an existing chatGuid works cleanly.
    let chat_guid = "iMessage;-;+15550100001";
    let out = OutboundParams {
        meta: host.meta(),
        idempotency_key: "pro-imsg-1".into(),
        transport: "imessage".into(),
        conversation_id: chat_guid.into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Proactive check-in".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &out, Some(77)));
    let resp = host
        .recv(Duration::from_secs(2))
        .expect("proactive receipt");
    match resp {
        Frame::Response {
            id: 77,
            outcome: Ok(v),
        } => {
            assert_eq!(v["external_message_id"], "bb-sent-1");
        }
        other => panic!("expected Ok receipt, got {other:?}"),
    }

    let calls = bb_calls.lock().unwrap();
    let sent = calls
        .iter()
        .find(|(u, _)| u.starts_with("/api/v1/message/text"))
        .expect("POST /api/v1/message/text");
    assert_eq!(sent.1["chatGuid"], chat_guid);
    assert_eq!(sent.1["message"], "Proactive check-in");
    assert!(sent.1.get("selectedMessageGuid").is_none());
    drop(calls);

    sense.stop();
}
