use ouro_core::telemetry::MemorySink;
use ouro_sense_sdk::gate::{ActionGate, Admission, ReplayGuard};
use ouro_sense_sdk::testing::{MockConnector, MockHost, frame_method};
use ouro_sense_sdk::*;
use serde_json::json;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const T: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Recorder {
    outbound: Mutex<Vec<OutboundParams>>,
    paused: Mutex<Vec<bool>>,
    executed: Mutex<Vec<String>>,
    live: std::sync::atomic::AtomicUsize,
}

impl SenseHandler for Recorder {
    fn live(&self) -> usize {
        self.live.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.outbound.lock().unwrap().push(p);
        Ok(DeliveryReceipt {
            external_message_id: "m1".into(),
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
    fn pause(&self, paused: bool) {
        self.paused.lock().unwrap().push(paused);
    }
    fn execute_action(&self, r: &ActionRequest) -> ActionResult {
        self.executed.lock().unwrap().push(r.request_id.clone());
        ActionResult::ok(&r.request_id, json!({"done": true}))
    }
}

fn caps() -> Capabilities {
    Capabilities {
        actions: vec!["voice_pass".into(), "voice_send_dtmf".into()],
        ..Capabilities::default()
    }
}

fn start(
    token: &str,
    limits: Limits,
    auto_ack: bool,
) -> (
    MockHost,
    MockConnector,
    Arc<Recorder>,
    SenseClient,
    Arc<MemorySink>,
) {
    let (host, connector) = MockHost::new("secret", limits, auto_ack);
    let handler = Arc::new(Recorder::default());
    let sink = Arc::new(MemorySink::default());
    let mut cfg = ClientConfig::new("voice", token, caps());
    cfg.reconnect = ReconnectPolicy {
        base: Duration::from_millis(10),
        max: Duration::from_millis(40),
    };
    cfg.heartbeat_override = Some(Duration::from_millis(20));
    cfg.request_timeout = Duration::from_millis(300);
    let client = SenseClient::start(
        cfg,
        Arc::new(connector_clone(&connector)),
        handler.clone(),
        sink.clone(),
    );
    (host, connector, handler, client, sink)
}

fn connector_clone(c: &MockConnector) -> impl ouro_sense_sdk::transport::Connector + use<> {
    c.share()
}

fn inbound(key: &str) -> InboundParams {
    InboundParams {
        idempotency_key: key.into(),
        transport: "voice".into(),
        conversation_id: "c1".into(),
        thread_id: None,
        sender_external_id: "+15550100".into(),
        sent_at: 1,
        content_blocks: vec![ContentBlock::Text { text: "hi".into() }],
        attachments: vec![],
        transport_meta: json!({}),
    }
}

#[test]
fn an_old_hosts_unmarked_replay_cannot_reach_a_handler_requiring_recovery() {
    use ouro_sense_sdk::transport::{Connection, FrameReader, FrameWriter, duplex};
    let handler = Arc::new(Recorder::default());
    let mut config = ClientConfig::new("imessage", "test-token", caps());
    config.require_outbound_recovery = true;
    let (answer, response) = std::sync::mpsc::channel();
    let connector =
        move || -> std::io::Result<Connection> {
            let (plugin, host) = duplex();
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut frames = FrameReader::new(host.reader, 1024 * 1024);
                let mut out = FrameWriter::new(host.writer);
                let hello = frames.next_frame().unwrap().unwrap();
                assert_eq!(frame_method(&hello), Some(method::HANDSHAKE));
                out.send(&Frame::ok(
                    0,
                    &json!({
                        "agent_id": "test", "session_nonce":"old", "limits": Limits::default()
                    }),
                ))
                .unwrap();
                out.send(&Frame::request(1, method::OUTBOUND, &json!({
                "nonce":"old", "seq":1, "idempotency_key":"maybe-sent", "transport":"imessage",
                "conversation_id":"test", "kind":"message", "text":"hello"
            }))).unwrap();
                let _ = answer.send(frames.next_frame().unwrap().unwrap());
            });
            Ok(plugin)
        };
    let client = SenseClient::start(
        config,
        Arc::new(connector),
        handler.clone(),
        Arc::new(NullSink),
    );
    let Frame::Response { outcome, .. } = response.recv_timeout(T).unwrap() else {
        panic!("no response to the old host")
    };
    assert_eq!(outcome.unwrap_err().code, code::UNCONFIRMED);
    assert!(handler.outbound.lock().unwrap().is_empty());
    client.shutdown();
}

#[test]
fn handshake_sends_token_and_declared_capabilities_only() {
    let (host, _c, _h, client, _s) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    let hello = host.handshakes.lock().unwrap().recv_timeout(T).unwrap();
    assert_eq!(hello.sense_id, "voice");
    assert_eq!(hello.token, "secret");
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
    assert_eq!(client.handshake().unwrap().agent_id, "mock-agent");
    assert_eq!(client.health().0, HealthStatus::Ready);
}

#[test]
fn wrong_token_is_rejected_and_reported_as_error_health() {
    let (_host, _c, _h, client, sink) = start("nope", Limits::default(), true);
    assert!(!client.wait_connected(Duration::from_millis(200)));
    std::thread::sleep(Duration::from_millis(50));
    let (status, detail) = client.health();
    assert_eq!(status, HealthStatus::Error);
    assert!(detail.unwrap().contains("handshake"));
    assert!(sink.events().iter().any(|e| e.name == "handshake_rejected"));
}

#[test]
fn inbound_is_acked_and_heartbeats_flow() {
    let (host, _c, _h, client, _s) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    let ack = client.send_inbound(&inbound("k1")).unwrap();
    assert!(ack.accepted);
    let hb = host.recv_method(method::HEALTH, T).unwrap();
    assert_eq!(frame_method(&hb), Some(method::HEALTH));
}

/// The host forgets the last report when a sense reconnects, and an update must not take that for "no call".
#[test]
fn a_live_call_is_reported_as_soon_as_the_sense_connects_and_at_each_change() {
    let (host, connector) = MockHost::new("secret", Limits::default(), true);
    let handler = Arc::new(Recorder::default());
    handler.live.store(1, std::sync::atomic::Ordering::SeqCst);
    let mut cfg = ClientConfig::new("voice", "secret", caps());
    cfg.heartbeat_override = Some(Duration::from_secs(3600));
    let _client = SenseClient::start(
        cfg,
        Arc::new(connector_clone(&connector)),
        handler.clone(),
        Arc::new(MemorySink::default()),
    );
    let Some(Frame::Notification { params, .. }) = host.recv_method(method::HEALTH, T) else {
        panic!("the host must hear of the call before the first heartbeat is due");
    };
    assert_eq!(params["live"], 1);

    // And so is its end, or an update would go on waiting for it.
    handler.live.store(0, std::sync::atomic::Ordering::SeqCst);
    let Some(Frame::Notification { params, .. }) = host.recv_method(method::HEALTH, T) else {
        panic!("the host must hear that the call is over");
    };
    assert!(params["live"].is_null(), "{params}");

    // One that begins while the sense is connected is what an update must not cut off.
    handler.live.store(1, std::sync::atomic::Ordering::SeqCst);
    let Some(Frame::Notification { params, .. }) = host.recv_method(method::HEALTH, T) else {
        panic!("the host must hear of the next call");
    };
    assert_eq!(params["live"], 1);
}

#[test]
fn backpressure_fails_fast_when_credit_is_exhausted() {
    let limits = Limits {
        max_inflight: 1,
        ..Limits::default()
    };
    let (host, _c, _h, client, sink) = start("secret", limits, false);
    assert!(client.wait_connected(T));
    let client = Arc::new(client);
    let first = {
        let client = Arc::clone(&client);
        std::thread::spawn(move || client.send_inbound(&inbound("k1")))
    };
    host.recv_method(method::INBOUND, T).unwrap();
    assert_eq!(
        client.send_inbound(&inbound("k2")),
        Err(ClientError::Backpressure)
    );
    let heartbeat = || {
        let Frame::Notification { params, .. } = host.recv_method(method::HEALTH, T).unwrap()
        else {
            panic!("expected a heartbeat");
        };
        params
    };
    let start = std::time::Instant::now();
    loop {
        let busy = heartbeat();
        if busy["counters"]["inbound_refused"] == 1 {
            assert!(busy["counters"]["inbound_busy_since_ms"].is_u64());
            break;
        }
        assert!(start.elapsed() < T);
    }
    assert_eq!(first.join().unwrap(), Err(ClientError::Timeout));
    let start = std::time::Instant::now();
    while heartbeat()["counters"]["inbound_refused"].is_number() {
        assert!(start.elapsed() < T);
    }
    assert!(sink.events().iter().any(|e| e.name == "backpressure"));
    assert_eq!(client.counters().get("backpressure"), Some(&1));
}

/// Its `outbound` says it started, then waits to be let go.
struct Busy {
    started: Mutex<Sender<()>>,
    go: Mutex<Receiver<()>>,
    shut_down: Mutex<Option<String>>,
}

impl SenseHandler for Busy {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.started.lock().unwrap().send(()).unwrap();
        self.go.lock().unwrap().recv().unwrap();
        Err(RpcError::new(code::RETRYABLE, "too late"))
    }
    fn shutdown(&self, reason: &str) {
        *self.shut_down.lock().unwrap() = Some(reason.into());
    }
}

/// A client whose handler is busy in `outbound` until the sender lets it go.
fn start_busy(host: &MockHost, connector: &MockConnector) -> (SenseClient, Sender<()>, Arc<Busy>) {
    let (started, has_started) = mpsc::channel();
    let (go, wait_go) = mpsc::channel();
    let handler = Arc::new(Busy {
        started: Mutex::new(started),
        go: Mutex::new(wait_go),
        shut_down: Mutex::default(),
    });
    let mut cfg = ClientConfig::new("voice", "secret", caps());
    cfg.reconnect.base = Duration::from_millis(10);
    let client = SenseClient::start(
        cfg,
        Arc::new(connector_clone(connector)),
        handler.clone(),
        Arc::new(MemorySink::default()),
    );
    // Dropped before the client if this fails, so stopping never waits on a held handler.
    let go = go;
    assert!(client.wait_connected(T));
    let send = OutboundParams {
        asked_by: None,
        meta: host.meta(),
        idempotency_key: "o1".into(),
        transport: "voice".into(),
        conversation_id: "c1".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "hello".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &send, Some(1)));
    has_started.recv_timeout(T).unwrap();
    (client, go, handler)
}

#[test]
fn a_dropped_connection_fails_what_waits_while_a_handler_is_busy() {
    let (host, connector) = MockHost::new("secret", Limits::default(), false);
    let (client, go, _handler) = start_busy(&host, &connector);
    std::thread::scope(|s| {
        // A request that timed out instead would answer `Timeout`.
        let (tell, told) = mpsc::channel();
        let sender = &client;
        s.spawn(move || tell.send(sender.send_inbound(&inbound("k1"))));
        let sent = host.recv_method(method::INBOUND, T).is_some();
        host.drop_connection();
        let waited = told.recv_timeout(T);
        go.send(()).unwrap();
        assert!(sent);
        assert_eq!(waited, Ok(Err(ClientError::Disconnected)));
    });
    // It comes back once the handler is done.
    let deadline = std::time::Instant::now() + T;
    while !client.counters().contains_key("reconnects") {
        assert!(std::time::Instant::now() < deadline, "never reconnected");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(client.wait_connected(T));
}

#[test]
fn a_busy_handler_holds_up_no_answer_and_loses_nothing_said_meanwhile() {
    let (host, connector) = MockHost::new("secret", Limits::default(), true);
    let (client, go, handler) = start_busy(&host, &connector);
    std::thread::scope(|s| {
        let (tell, told) = mpsc::channel();
        let sender = &client;
        s.spawn(move || tell.send(sender.send_inbound(&inbound("k1")).is_ok()));
        let answered = told.recv_timeout(T);
        host.push(method::SHUTDOWN, &json!({"reason": "restart"}), None);
        go.send(()).unwrap();
        assert_eq!(answered, Ok(true));
    });
    let deadline = std::time::Instant::now() + T;
    while handler.shut_down.lock().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "shutdown was lost");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn reconnects_after_host_drop_with_backoff() {
    let (host, connector, _h, client, _s) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    MockHost::refuse_next(&connector, 2);
    host.drop_connection();
    std::thread::sleep(Duration::from_millis(400));
    assert!(client.wait_connected(T));
    assert!(host.is_connected());
    assert!(client.counters().get("reconnects").copied().unwrap_or(0) >= 2);
}

#[test]
fn somebody_waiting_cuts_a_long_back_off_short() {
    let (_host, connector) = MockHost::new("secret", Limits::default(), true);
    MockHost::refuse_next(&connector, 1);
    let sink = Arc::new(MemorySink::default());
    let mut cfg = ClientConfig::new("voice", "secret", caps());
    cfg.reconnect = ReconnectPolicy {
        base: Duration::from_secs(600),
        max: Duration::from_secs(600),
    };
    let handler = Arc::new(Recorder::default());
    let client = SenseClient::start(cfg, Arc::new(connector), handler, sink);
    assert!(!client.wait_connected(Duration::from_millis(200)));
    client.connect_now();
    assert!(client.wait_connected(T));
}

/// The host came back while the client waits to try again, and the sense is about to stop.
#[test]
fn a_client_in_a_hurry_does_not_wait_out_its_backoff() {
    let (host, connector) = MockHost::new("secret", Limits::default(), true);
    let mut cfg = ClientConfig::new("voice", "secret", caps());
    cfg.reconnect = ReconnectPolicy {
        base: Duration::from_millis(500),
        max: Duration::from_secs(3_600),
    };
    MockHost::refuse_next(&connector, 3);
    let handler = Arc::new(Recorder::default());
    let sink = Arc::new(MemorySink::default());
    let client = SenseClient::start(cfg, Arc::new(connector), handler, sink);
    let refused = || client.counters().get("reconnects").copied();
    let end = std::time::Instant::now() + T;
    while refused() < Some(3) {
        assert!(std::time::Instant::now() < end, "never refused");
        std::thread::sleep(Duration::from_millis(5));
    }
    // It waits two seconds now.
    client.hurry();
    assert!(client.wait_connected(Duration::from_secs(1)));
    assert!(host.is_connected());
    client.shutdown();
}

/// A frozen daemon keeps its socket open and sends nothing. One built before daemons answered
/// heartbeats sends nothing either, and stays connected.
#[test]
fn a_host_that_stops_answering_heartbeats_is_dropped_unless_it_never_did() {
    let (host, _c, _r, client, sink) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    std::thread::sleep(Duration::from_millis(400));
    let dropped = || sink.names().iter().any(|n| n.ends_with("host_silent"));
    assert!(client.wait_connected(Duration::ZERO) && !dropped());

    assert!(host.push(method::HEALTH, &json!({}), None));
    let deadline = std::time::Instant::now() + T;
    while !dropped() {
        assert!(std::time::Instant::now() < deadline, "still connected");
        std::thread::sleep(Duration::from_millis(5));
    }
    client.shutdown();
}

/// The mock host's handshake says nothing is paused, as a real one does after a resume.
#[test]
fn a_reconnect_tells_the_handler_of_a_resume_it_missed() {
    let limits = Limits {
        max_inflight: 1,
        ..Limits::default()
    };
    let (host, _c, handler, client, _s) = start("secret", limits, false);
    assert!(client.wait_connected(T));
    let told = |expected: &[bool]| {
        let end = std::time::Instant::now() + T;
        while *handler.paused.lock().unwrap() != expected {
            assert!(
                std::time::Instant::now() < end,
                "told {:?}, not {expected:?}",
                handler.paused.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    assert!(host.push(method::PAUSE, &json!({"paused": true}), None));
    told(&[true]);
    std::thread::scope(|s| {
        let pending = s.spawn(|| client.send_inbound(&inbound("before-reconnect")));
        host.recv_method(method::INBOUND, T).unwrap();
        assert_eq!(
            client.send_inbound(&inbound("no-credit")),
            Err(ClientError::Backpressure)
        );
        let end = std::time::Instant::now() + T;
        loop {
            let Frame::Notification { params, .. } = host.recv_method(method::HEALTH, T).unwrap()
            else {
                panic!("expected a heartbeat");
            };
            if params["counters"]["inbound_refused"] == 1 {
                break;
            }
            assert!(std::time::Instant::now() < end);
        }
        host.drop_connection();
        assert_eq!(pending.join().unwrap(), Err(ClientError::Disconnected));
    });
    told(&[true, false]);
    assert!(!client.is_paused());
    let end = std::time::Instant::now() + T;
    loop {
        let Frame::Notification { params, .. } = host.recv_method(method::HEALTH, T).unwrap()
        else {
            panic!("expected a heartbeat");
        };
        if params["counters"]["inbound_busy_since_ms"].is_null() {
            assert!(params["counters"]["inbound_refused"].is_null());
            assert_eq!(params["inflight"], 0);
            break;
        }
        assert!(std::time::Instant::now() < end);
    }
    std::thread::scope(|s| {
        let pending = s.spawn(|| client.send_inbound(&inbound("after-reconnect")));
        let Frame::Request { id, .. } = host.recv_method(method::INBOUND, T).unwrap() else {
            panic!("expected an inbound request");
        };
        assert!(host.answer(id, &json!({"accepted": true, "duplicate": false, "seq": 2})));
        assert!(pending.join().unwrap().unwrap().accepted);
    });
    client.shutdown();
}

#[test]
fn health_the_plugin_set_survives_a_reconnect() {
    let (host, _c, _h, client, _s) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    assert_eq!(client.health(), (HealthStatus::Ready, None));
    client.set_health(HealthStatus::Error, Some("peers can't reach me"));
    host.drop_connection();
    let end = std::time::Instant::now() + T;
    while client.counters().get("reconnects").copied().unwrap_or(0) == 0 {
        assert!(std::time::Instant::now() < end, "never reconnected");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(client.wait_connected(T));
    assert_eq!(
        client.health(),
        (HealthStatus::Error, Some("peers can't reach me".into()))
    );
}

#[test]
fn outbound_request_reaches_handler_and_replies_with_receipt() {
    let (host, _c, handler, client, _s) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    let params = json!({
        "idempotency_key": "o1", "transport": "voice", "conversation_id": "c1",
        "kind": "message", "text": "hello"
    });
    let mut value = params;
    host.stamp(&mut value, &host.meta());
    assert!(host.push_raw(method::OUTBOUND, value, Some(77)));
    let reply = host.recv(T).unwrap();
    let Frame::Response { id, outcome } = reply else {
        panic!("expected response")
    };
    assert_eq!(id, 77);
    assert_eq!(outcome.unwrap()["external_message_id"], "m1");
    assert_eq!(handler.outbound.lock().unwrap()[0].text, "hello");
}

#[test]
fn a_sense_without_a_round_trip_or_a_repair_answers_unsupported() {
    let (host, _c, _h, client, _s) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    for (n, m) in [(5, method::PROBE), (6, method::REPAIR)] {
        let mut v = json!({});
        host.stamp(&mut v, &host.meta());
        assert!(host.push_raw(m, v, Some(n)));
        let Frame::Response { id, outcome } = host.recv(T).unwrap() else {
            panic!("expected response")
        };
        assert_eq!(id, n);
        assert_eq!(
            outcome.unwrap_err().code,
            ouro_sense_sdk::protocol::code::UNSUPPORTED
        );
    }
}

#[test]
fn replayed_and_foreign_nonce_frames_are_dropped() {
    let (host, _c, handler, client, _s) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    let m = host.meta();
    let mut v = json!({"paused": true});
    host.stamp(&mut v, &m);
    assert!(host.push_raw(method::PAUSE, v.clone(), None));
    assert!(host.push_raw(method::PAUSE, v, None));
    let foreign = json!({"paused": false, "nonce": "other", "seq": 99});
    assert!(host.push_raw(method::PAUSE, foreign, None));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(*handler.paused.lock().unwrap(), vec![true]);
    assert!(client.is_paused());
    assert_eq!(client.counters().get("replay_rejected"), Some(&2));
}

#[test]
fn consequential_action_runs_only_after_matching_authorization() {
    let (host, _c, handler, client, _s) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    let deadline = now_ms() + 60_000;
    let req = |meta| ActionRequest {
        meta,
        request_id: "a1".into(),
        action: ActionName::VoicePass,
        args: json!({"to": "agent-b"}),
        deadline,
    };
    let request = req(host.meta());
    assert!(host.push(method::ACTION_REQUEST, &request, None));
    std::thread::sleep(Duration::from_millis(100));
    assert!(handler.executed.lock().unwrap().is_empty());

    let auth = ActionAuthorize {
        meta: host.meta(),
        request_id: "a1".into(),
        decision: Decision::Granted,
        approval_digest: Some(request.digest()),
        expires_at: deadline,
    };
    assert!(host.push(method::ACTION_AUTHORIZE, &auth, None));
    let result = host.recv_method(method::ACTION_RESULT, T).unwrap();
    let Frame::Notification { params, .. } = result else {
        panic!()
    };
    let r: ActionResult = serde_json::from_value(params).unwrap();
    assert_eq!(r.status, ActionStatus::Ok);
    assert_eq!(*handler.executed.lock().unwrap(), vec!["a1".to_string()]);
}

#[test]
fn undeclared_action_is_refused_without_reaching_the_handler() {
    let (host, _c, handler, client, _s) = start("secret", Limits::default(), true);
    assert!(client.wait_connected(T));
    let req = ActionRequest {
        meta: host.meta(),
        request_id: "a2".into(),
        action: ActionName::ChannelDelete,
        args: json!({}),
        deadline: now_ms() + 60_000,
    };
    assert!(host.push(method::ACTION_REQUEST, &req, None));
    let Frame::Notification { params, .. } = host.recv_method(method::ACTION_RESULT, T).unwrap()
    else {
        panic!()
    };
    let r: ActionResult = serde_json::from_value(params).unwrap();
    assert_eq!(r.status, ActionStatus::Error);
    assert_eq!(r.error.unwrap().code, code::UNSUPPORTED);
    assert!(handler.executed.lock().unwrap().is_empty());
}

#[test]
fn gate_refuses_wrong_digest_denied_expired_and_unknown() {
    let mut gate = ActionGate::default();
    let mk = |id: &str| ActionRequest {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        request_id: id.into(),
        action: ActionName::VoicePass,
        args: json!({"to": "b"}),
        deadline: 1_000,
    };
    let auth = |id: &str, d: Decision, digest: Option<String>, exp| ActionAuthorize {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 2,
        },
        request_id: id.into(),
        decision: d,
        approval_digest: digest,
        expires_at: exp,
    };
    assert_eq!(
        gate.admit(mk("x"), &caps(), 10),
        Admission::AwaitAuthorization
    );
    let e = gate
        .authorize(&auth("x", Decision::Granted, Some("bad".into()), 900), 10)
        .unwrap_err();
    assert_eq!(e.code, code::FORBIDDEN);
    assert_eq!(gate.pending_len(), 0);

    gate.admit(mk("y"), &caps(), 10);
    assert!(
        gate.authorize(&auth("y", Decision::Denied, None, 900), 10)
            .is_err()
    );
    gate.admit(mk("z"), &caps(), 10);
    let d = mk("z").digest();
    assert!(
        gate.authorize(&auth("z", Decision::Granted, Some(d), 5), 10)
            .is_err()
    );
    assert!(
        gate.authorize(&auth("q", Decision::Granted, None, 900), 10)
            .is_err()
    );
    assert!(matches!(
        gate.admit(mk("late"), &caps(), 2_000),
        Admission::Refuse(_)
    ));
    gate.admit(mk("c"), &caps(), 10);
    assert!(gate.cancel("c"));
    assert!(!gate.cancel("c"));
}

#[test]
fn replay_guard_requires_strictly_increasing_sequence() {
    let mut g = ReplayGuard::new("n");
    let m = |seq| HostMeta {
        nonce: "n".into(),
        seq,
    };
    assert!(g.check(&m(1)).is_ok());
    assert!(g.check(&m(1)).is_err());
    assert!(g.check(&m(3)).is_ok());
    assert!(g.check(&m(2)).is_err());
}

/// A plugin end connected to `connector` and past the handshake, writing frames by hand.
fn raw_plugin(connector: &MockConnector) -> ouro_sense_sdk::transport::FrameWriter {
    use ouro_sense_sdk::transport::{Connector, FrameReader, FrameWriter};
    let conn = connector.connect().unwrap();
    let mut writer = FrameWriter::new(conn.writer);
    let mut reader = FrameReader::new(conn.reader, 1 << 20);
    let hello = HandshakeParams {
        sense_id: "voice".into(),
        protocol_version: PROTOCOL_VERSION.into(),
        capabilities: caps(),
        max_inflight: 4,
        token: "secret".into(),
    };
    writer
        .send(&Frame::request(1, method::HANDSHAKE, &hello))
        .unwrap();
    assert!(matches!(
        reader.next_frame(),
        Ok(Some(Frame::Response { outcome: Ok(_), .. }))
    ));
    writer
}

#[test]
fn a_request_sent_before_a_response_is_kept_for_the_next_recv() {
    let (host, connector) = MockHost::new("secret", Limits::default(), false);
    let mut plugin = raw_plugin(&connector);
    // As a sense does when answering a host push starts its next turn: the new turn's inbound
    // is written before the push's response.
    plugin
        .send(&Frame::request(2, method::INBOUND, &inbound("next")))
        .unwrap();
    plugin
        .send(&Frame::notification(method::HEALTH, &json!({})))
        .unwrap();
    plugin.send(&Frame::ok(7, &json!({"ok": true}))).unwrap();
    assert_eq!(host.recv_response(7, T), Some(Ok(json!({"ok": true}))));
    let Some(Frame::Request { params, .. }) = host.recv_method(method::INBOUND, T) else {
        panic!("the inbound read past was dropped")
    };
    assert_eq!(params["idempotency_key"], "next");
    // Held frames come back once, in the order they arrived.
    let Some(Frame::Notification { method: m, .. }) = host.recv(T) else {
        panic!("the heartbeat read past was dropped")
    };
    assert_eq!(m, method::HEALTH);
    assert!(host.recv(Duration::from_millis(50)).is_none());
    assert_eq!(host.recv_response(8, Duration::from_millis(50)), None);
}

#[test]
fn a_heartbeat_does_not_stand_in_for_the_next_frame() {
    let (host, connector) = MockHost::new("secret", Limits::default(), false);
    let mut plugin = raw_plugin(&connector);
    plugin
        .send(&Frame::notification(method::HEALTH, &json!({})))
        .unwrap();
    plugin.send(&Frame::ok(7, &json!({"ok": true}))).unwrap();
    assert!(matches!(host.next(), Some(Frame::Response { id: 7, .. })));
}

#[test]
fn shutdown_during_handshake_does_not_hang_when_host_replies_or_stalls() {
    use ouro_sense_sdk::transport::{Connection, FrameReader, FrameWriter, duplex};
    use std::sync::mpsc;

    for reply_after_shutdown_starts in [true, false] {
        let (hs_seen_tx, hs_seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let hs_seen_tx = Mutex::new(Some(hs_seen_tx));
        let release_rx = Mutex::new(Some(release_rx));
        let done_rx = Mutex::new(Some(done_rx));
        let connector = move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let hs_seen = hs_seen_tx.lock().unwrap().take();
            let release = release_rx.lock().unwrap().take();
            let done = done_rx.lock().unwrap().take();
            std::thread::spawn(move || {
                let Connection { reader, writer, .. } = host_end;
                let mut frames = FrameReader::new(reader, 1 << 20);
                let mut writer = FrameWriter::new(writer);
                let Ok(Some(Frame::Request { id, .. })) = frames.next_frame() else {
                    return;
                };
                if let Some(tx) = hs_seen {
                    let _ = tx.send(());
                }
                if let Some(rx) = release {
                    let _ = rx.recv_timeout(T);
                }
                if reply_after_shutdown_starts {
                    let result = HandshakeResult {
                        agent_id: "slow-agent".into(),
                        session_nonce: "slow-nonce".into(),
                        limits: Limits::default(),
                        paused: false,
                        outbound_recovery: false,
                    };
                    let _ = writer.send(&Frame::ok(id, &result));
                }
                // Keep the host's writer open (as MockHost does before drop) so shutdown must
                // interrupt the client's own reader rather than waiting for peer EOF.
                if let Some(rx) = done {
                    let _ = rx.recv_timeout(T);
                }
            });
            Ok(plugin_end)
        };
        let cfg = ClientConfig::new("ahp", "secret", caps());
        let client = SenseClient::start(
            cfg,
            Arc::new(connector),
            Arc::new(Recorder::default()),
            Arc::new(MemorySink::default()),
        );
        hs_seen_rx
            .recv_timeout(T)
            .expect("client sent handshake request");
        let (stopped_tx, stopped_rx) = mpsc::channel();
        let stopper = std::thread::spawn(move || {
            client.shutdown();
            let _ = stopped_tx.send(());
        });
        if reply_after_shutdown_starts {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = release_tx.send(());
        let finished = stopped_rx.recv_timeout(Duration::from_secs(2));
        let _ = done_tx.send(());
        assert!(
            finished.is_ok(),
            "SenseClient::shutdown hung during handshake (reply={reply_after_shutdown_starts})"
        );
        stopper.join().unwrap();
    }
}

#[test]
fn immediate_shutdown_racing_mock_host_handshake_completes_promptly() {
    use std::sync::mpsc;

    for i in 0..30 {
        let (host, connector) = MockHost::new("secret", Limits::default(), true);
        let client = SenseClient::start(
            ClientConfig::new("ahp", "secret", caps()),
            Arc::new(connector),
            Arc::new(Recorder::default()),
            Arc::new(MemorySink::default()),
        );
        let (done_tx, done_rx) = mpsc::channel();
        let stopper = std::thread::spawn(move || {
            client.shutdown();
            let _ = done_tx.send(());
        });
        let finished = done_rx.recv_timeout(Duration::from_secs(2));
        drop(host);
        assert!(
            finished.is_ok(),
            "SenseClient::shutdown hung racing MockHost handshake on iteration {i}"
        );
        stopper.join().unwrap();
    }
}

/// Holds typing, a pause and every send to the chat "held" until let go, and keeps the words of every send it began.
struct HeldChat {
    began: Mutex<Vec<String>>,
    started: Mutex<Sender<()>>,
    go: Mutex<Receiver<()>>,
}

impl HeldChat {
    fn hold(&self) {
        self.started.lock().unwrap().send(()).unwrap();
        let _ = self.go.lock().unwrap().recv();
    }
}

impl SenseHandler for HeldChat {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.began.lock().unwrap().push(p.text.clone());
        if p.conversation_id == "held" {
            self.hold();
        }
        Ok(DeliveryReceipt {
            external_message_id: p.text,
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }

    fn typing(&self, _: TypingParams) {
        self.hold();
    }

    fn pause(&self, _: bool) {
        self.hold();
    }
}

struct Chats {
    host: MockHost,
    client: SenseClient,
    handler: Arc<HeldChat>,
    started: Receiver<()>,
    go: Sender<()>,
}

impl Chats {
    fn start() -> Self {
        let (host, connector) = MockHost::new("secret", Limits::default(), true);
        let (tell, started) = mpsc::channel();
        let (go, wait_go) = mpsc::channel();
        let handler = Arc::new(HeldChat {
            began: Mutex::default(),
            started: Mutex::new(tell),
            go: Mutex::new(wait_go),
        });
        let mut cfg = ClientConfig::new("voice", "secret", caps());
        cfg.reconnect.base = Duration::from_millis(10);
        cfg.chats_beside = true;
        let sink = Arc::new(MemorySink::default());
        let client = SenseClient::start(cfg, Arc::new(connector), handler.clone(), sink);
        assert!(client.wait_connected(T));
        Self {
            host,
            client,
            handler,
            started,
            go,
        }
    }

    fn send(&self, id: u64, chat: &str, text: &str, start_within_ms: Option<u64>) {
        let mut send = json!({
            "idempotency_key": text, "transport": "voice", "conversation_id": chat,
            "kind": "message", "text": text
        });
        if let Some(ms) = start_within_ms {
            send[START_WITHIN] = json!(ms);
        }
        assert!(self.host.push(method::OUTBOUND, &send, Some(id)));
    }

    fn began(&self) -> Vec<String> {
        self.handler.began.lock().unwrap().clone()
    }
}

#[test]
fn a_held_send_holds_up_its_own_chat_and_no_other() {
    let c = Chats::start();
    c.send(1, "held", "first", None);
    c.started.recv_timeout(T).unwrap();
    c.send(2, "held", "second", None);
    c.send(3, "free", "other", None);
    let other = c.host.recv_response(3, T);
    let meanwhile = c.began();
    c.go.send(()).unwrap();
    c.go.send(()).unwrap();
    assert!(matches!(other, Some(Ok(_))), "{other:?}");
    assert_eq!(meanwhile, ["first", "other"]);
    for id in [1, 2] {
        assert!(matches!(c.host.recv_response(id, T), Some(Ok(_))));
    }
    assert_eq!(c.began(), ["first", "other", "second"]);
}

#[test]
fn a_send_whose_turn_comes_too_late_is_refused_and_goes_once_when_asked_again() {
    let c = Chats::start();
    c.send(1, "held", "first", Some(60_000));
    c.started.recv_timeout(T).unwrap();
    c.send(2, "held", "late", Some(1));
    // A send on another chat is answered only once the one before it has been read.
    c.send(3, "free", "other", None);
    let other = c.host.recv_response(3, T);
    std::thread::sleep(Duration::from_millis(20));
    c.go.send(()).unwrap();
    assert!(matches!(other, Some(Ok(_))), "{other:?}");
    let late = c.host.recv_response(2, T).unwrap().unwrap_err();
    assert_eq!(late, RpcError::too_late());
    assert_eq!(c.began(), ["first", "other"]);
    // Asked again under the same key, it goes out, and only then.
    c.send(4, "held", "late", None);
    c.go.send(()).unwrap();
    assert!(matches!(c.host.recv_response(4, T), Some(Ok(_))));
    assert_eq!(c.began(), ["first", "other", "late"]);
}

#[test]
fn the_time_a_send_waits_to_be_handed_over_counts() {
    let c = Chats::start();
    assert!(c.host.push(method::PAUSE, &json!({"paused": true}), None));
    c.started.recv_timeout(T).unwrap();
    c.send(1, "free", "late", Some(1));
    // Its ack is read after the send.
    let read = c.client.send_inbound(&inbound("m1"));
    std::thread::sleep(Duration::from_millis(20));
    c.go.send(()).unwrap();
    read.unwrap();
    let late = c.host.recv_response(1, T).unwrap().unwrap_err();
    assert_eq!(late, RpcError::too_late());
    assert!(c.began().is_empty());
}

#[test]
fn a_slow_typing_call_holds_up_no_message_in_its_chat() {
    let c = Chats::start();
    let typing = json!({"transport": "voice", "conversation_id": "free", "state": "start"});
    assert!(c.host.push(method::TYPING, &typing, None));
    c.started.recv_timeout(T).unwrap();
    c.send(1, "free", "words", None);
    let sent = c.host.recv_response(1, T);
    c.go.send(()).unwrap();
    assert!(matches!(sent, Some(Ok(_))), "{sent:?}");
}

#[test]
fn a_send_still_waiting_when_the_connection_ends_is_never_made() {
    let c = Chats::start();
    c.send(1, "held", "first", None);
    c.started.recv_timeout(T).unwrap();
    c.send(2, "held", "told it failed", None);
    c.send(3, "free", "other", None);
    let other = c.host.recv_response(3, T);
    c.host.drop_connection();
    let deadline = std::time::Instant::now() + T;
    while !c.client.counters().contains_key("reconnects") && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let back = c.client.wait_connected(T);
    // What is asked on the new connection waits for the send the old one began.
    c.send(4, "held", "again", None);
    c.go.send(()).unwrap();
    c.go.send(()).unwrap();
    assert!(back && matches!(other, Some(Ok(_))), "{other:?}");
    assert!(matches!(c.host.recv_response(4, T), Some(Ok(_))));
    assert_eq!(c.began(), ["first", "other", "again"]);
}

#[test]
fn stopping_waits_for_a_send_that_has_begun() {
    let c = Chats::start();
    c.send(1, "held", "first", None);
    c.started.recv_timeout(T).unwrap();
    std::thread::scope(|s| {
        let (tell, stopped) = mpsc::channel();
        let client = &c.client;
        s.spawn(move || {
            client.shutdown();
            let _ = tell.send(());
        });
        let early = stopped.recv_timeout(Duration::from_millis(200));
        c.go.send(()).unwrap();
        assert!(early.is_err(), "stopped in the middle of a send");
        stopped.recv_timeout(T).unwrap();
    });
}
