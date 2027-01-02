//! Outbound A2A delivery is judged by the peer's own answer, replies route back through the
//! peer directory in the same conversation, and the directory itself is loaded from a file.

use ouro_sense_sdk::telemetry::TelemetryEvent;
use ouro_sense_sdk::testing::{MockHost, PATIENCE};
use ouro_sense_sdk::{
    AskedBy, Frame, HostMeta, Limits, MemorySink, OutboundKind, OutboundParams, RpcError,
    SenseHandler, code, method,
};
use sense_a2a::crypto::message_id;
use sense_a2a::seen::{FileSeenLedger, MemorySeenLedger, SeenLedger};
use sense_a2a::{
    A2AConfig, A2AHandler, A2AIdentity, A2ASense, PeerEndpoint, RelayClient, ShutdownSignal,
    board_file_in, bundle_state_dir, load_peers_file, peers_file_in, publish_own_did,
    published_own_did, relay_in, resolve_peers_file,
};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zeroize::Zeroizing;

/// What a mock server was sent, as JSON.
pub(crate) type Log = Arc<Mutex<Vec<Value>>>;

/// A peer that answers requests in order from `script`. `$ID` in an answer becomes the
/// request's JSON-RPC id, so the answer is the peer's reply to that very request.
pub(crate) fn peer(script: Vec<(u16, &str)>) -> (String, Log) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let mut script: VecDeque<(u16, String)> = script
        .into_iter()
        .map(|(status, body)| (status, body.to_string()))
        .collect();
    let log: Log = Arc::default();
    let seen = Arc::clone(&log);
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let (status, answer) = script
                .pop_front()
                .unwrap_or((500, "the script ran out".into()));
            let answer = answer.replace("$ID", &request["id"].to_string());
            seen.lock().unwrap().push(request);
            let response = tiny_http::Response::from_string(answer)
                .with_status_code(tiny_http::StatusCode(status));
            let _ = req.respond(response);
        }
    });
    (format!("http://{addr}/"), log)
}

/// A relay that answers every enqueue with `status` and logs where each one went.
fn relay(status: u16) -> (Arc<RelayClient>, Log) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let log: Log = Arc::default();
    let seen = Arc::clone(&log);
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            seen.lock().unwrap().push(json!({
                "path": req.url(),
                "body": serde_json::from_str::<Value>(&body).unwrap_or(Value::Null),
            }));
            let response =
                tiny_http::Response::from_string(r#"{"taskId":"q1","state":"submitted"}"#)
                    .with_status_code(tiny_http::StatusCode(status));
            let _ = req.respond(response);
        }
    });
    let me = A2AIdentity::generate().unwrap();
    let client = RelayClient::new(&format!("http://{addr}"), &me).unwrap();
    (Arc::new(client), log)
}

fn did() -> String {
    A2AIdentity::generate().unwrap().did
}

pub(crate) fn endpoint(did: &str, url: Option<&str>) -> PeerEndpoint {
    PeerEndpoint {
        peer_did: did.into(),
        name: None,
        direct_url: url.map(str::to_string),
    }
}

pub(crate) fn message(conversation_id: &str, key: &str) -> OutboundParams {
    OutboundParams {
        asked_by: None,
        in_reply_to: None,
        meta: HostMeta {
            nonce: "nonce".into(),
            seq: 1,
        },
        idempotency_key: key.into(),
        transport: "a2a".into(),
        conversation_id: conversation_id.into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "hello, peer".into(),
        composed_ui: None,
        attachments: vec![],
    }
}

/// The sealed envelope a direct request carried.
pub(crate) fn sealed_in(request: &Value) -> &Value {
    &request["params"]["message"]["parts"][0]["data"]
}

/// One handler with one peer, and what it reported.
struct Rig {
    handler: A2AHandler,
    telemetry: Arc<MemorySink>,
    peer_did: String,
}

impl Rig {
    fn new(url: Option<&str>, relay: Option<Arc<RelayClient>>) -> Self {
        Self::with_identity(url, relay, A2AIdentity::generate().unwrap(), None, None)
    }

    fn with_identity(
        url: Option<&str>,
        relay: Option<Arc<RelayClient>>,
        identity: A2AIdentity,
        receipts_file: Option<&Path>,
        peer_did: Option<String>,
    ) -> Self {
        let peer_did = peer_did.unwrap_or_else(did);
        let telemetry = Arc::new(MemorySink::default());
        let mut handler = A2AHandler::new(
            identity,
            HashMap::from([(peer_did.clone(), endpoint(&peer_did, url))]),
            relay,
            Arc::new(ShutdownSignal::default()),
            telemetry.clone(),
        );
        if let Some(path) = receipts_file {
            handler.open_outbound_receipts(path.to_path_buf()).unwrap();
        }
        Self {
            handler,
            telemetry,
            peer_did,
        }
    }

    fn send(&self, key: &str) -> Result<String, RpcError> {
        self.handler
            .outbound(message(&self.peer_did, key))
            .map(|receipt| receipt.external_message_id)
    }

    fn events(&self, name: &str) -> Vec<TelemetryEvent> {
        named(&self.telemetry.events(), name)
    }
}

#[test]
fn a_receipt_lookup_only_reads_the_matching_peers_acknowledgment() {
    let (url, asked) = peer(vec![(
        200,
        r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"TASK_STATE_SUBMITTED"}}}"#,
    )]);
    let rig = Rig::new(Some(&url), None);
    let params = message(&rig.peer_did, "accepted");
    assert_eq!(
        rig.handler
            .outbound_receipt(params.clone())
            .unwrap_err()
            .code,
        code::UNCONFIRMED
    );
    assert!(asked.lock().unwrap().is_empty());
    let receipt = rig.handler.outbound(params.clone()).unwrap();
    for _ in 0..2 {
        assert_eq!(
            rig.handler.outbound_receipt(params.clone()).unwrap(),
            receipt
        );
    }
    let mut other = params.clone();
    other.conversation_id = did();
    assert_eq!(
        rig.handler.outbound_receipt(other).unwrap_err().code,
        code::UNCONFIRMED
    );
    let mut unknown = params;
    unknown.idempotency_key = "never-sent".into();
    assert_eq!(
        rig.handler.outbound_receipt(unknown).unwrap_err().code,
        code::UNCONFIRMED
    );
    assert_eq!(asked.lock().unwrap().len(), 1);
}

fn named(events: &[TelemetryEvent], name: &str) -> Vec<TelemetryEvent> {
    events.iter().filter(|e| e.name == name).cloned().collect()
}

#[test]
fn a_direct_send_carries_our_card_address_and_a_refusal_names_the_peers() {
    let (url, asked) = peer(vec![(
        200,
        r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32003,"message":"untrusted_source"}}"#,
    )]);
    let rig = Rig::new(Some(&url), None);
    rig.handler.set_public_url("https://me.example:18921/a2a");

    let err = rig.send("out-1").unwrap_err();
    assert!(
        err.message
            .contains(&format!("at {url} refused the message: untrusted_source")),
        "{}",
        err.message
    );
    let asked = asked.lock().unwrap();
    assert_eq!(
        asked[0]["params"]["message"]["metadata"],
        json!({"senderCardUrl": "https://me.example:18921/.well-known/agent-card.json"})
    );
}

#[test]
fn json_rpc_error_on_http_200_is_a_refusal_and_never_relayed() {
    let (url, asked) = peer(vec![(
        200,
        r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32001,"message":"signature did not verify"}}"#,
    )]);
    let (relay, queued) = relay(200);
    let rig = Rig::new(Some(&url), Some(relay));

    let err = rig.send("out-1").unwrap_err();
    assert_eq!(err.code, code::TERMINAL);
    assert!(
        err.message
            .contains("refused the message: signature did not verify"),
        "{}",
        err.message
    );
    assert_eq!(
        err.data,
        Some(json!({"verdict": "refused", "peer_code": -32001, "may_have_arrived": false}))
    );
    assert_eq!(asked.lock().unwrap().len(), 1);
    assert!(
        queued.lock().unwrap().is_empty(),
        "a refusal is never relayed"
    );
    assert_eq!(rig.events("a2a_refused")[0].attrs["peer_code"], -32001);
    assert!(rig.events("a2a_delivered").is_empty());
}

#[test]
fn a_task_the_peer_turned_down_is_refused_and_a_taken_one_is_delivered() {
    let (url, asked) = peer(vec![
        (
            200,
            r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"TASK_STATE_REJECTED"}}}"#,
        ),
        (
            200,
            r#"{"jsonrpc":"2.0","id":$ID,"result":{"task":{"status":{"state":"failed"}}}}"#,
        ),
        (
            200,
            r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"canceled"}}}"#,
        ),
        (
            200,
            r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"TASK_STATE_SUBMITTED"}}}"#,
        ),
        (
            200,
            r#"{"jsonrpc":"2.0","id":$ID,"result":{"kind":"message","parts":[]}}"#,
        ),
    ]);
    let (relay, queued) = relay(200);
    let rig = Rig::new(Some(&url), Some(relay));

    for (key, said) in [
        (
            "k-rejected",
            "rejected the message (task state `TASK_STATE_REJECTED`)",
        ),
        (
            "k-failed",
            "could not process the message (task state `failed`)",
        ),
        ("k-canceled", "canceled the message (task state `canceled`)"),
    ] {
        let err = rig.send(key).unwrap_err();
        assert_eq!(err.code, code::TERMINAL, "{key}");
        assert!(err.message.contains(said), "{key}: {}", err.message);
    }

    assert_eq!(rig.send("k-submitted").unwrap(), "direct:k-submitted");
    assert_eq!(rig.send("k-message").unwrap(), "direct:k-message");
    let states: Vec<Value> = rig
        .events("a2a_delivered")
        .into_iter()
        .map(|e| e.attrs["state"].clone())
        .collect();
    assert_eq!(states, [json!("TASK_STATE_SUBMITTED"), json!("message")]);
    assert!(queued.lock().unwrap().is_empty());

    // A delivered message keeps its receipt: asking again sends nothing.
    assert_eq!(rig.send("k-submitted").unwrap(), "direct:k-submitted");
    assert_eq!(asked.lock().unwrap().len(), 5);

    // Every request is in the shape a friends peer (the TypeScript harness) reads: the data
    // part names its recipient, and the peer is asked to answer once it has the message.
    let first = asked.lock().unwrap()[0].clone();
    assert_eq!(sealed_in(&first)["recipientDid"], rig.peer_did.as_str());
    assert_eq!(sealed_in(&first)["v"], 1);
    assert_eq!(first["params"]["configuration"]["returnImmediately"], true);
    assert_eq!(first["params"]["configuration"]["blocking"], false);
}

#[test]
fn a_peer_that_only_knows_send_message_gets_the_same_sealed_message_again() {
    let unknown =
        r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32601,"message":"unsupported method"}}"#;
    let (url, asked) = peer(vec![
        (400, unknown),
        (
            200,
            r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"TASK_STATE_SUBMITTED"}}}"#,
        ),
        (400, unknown),
        (400, unknown),
    ]);
    let rig = Rig::new(Some(&url), None);

    assert_eq!(rig.send("k-1").unwrap(), "direct:k-1");
    // A peer that knows neither name refuses: it is asked twice, not forever.
    let err = rig.send("k-2").unwrap_err();
    assert_eq!(err.code, code::TERMINAL);
    assert!(
        err.message.contains("unsupported method"),
        "{}",
        err.message
    );

    let asked = asked.lock().unwrap();
    let methods: Vec<&str> = asked
        .iter()
        .map(|r| r["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        ["message/send", "SendMessage", "message/send", "SendMessage"]
    );
    assert_eq!(asked[0]["id"], "k-1");
    assert_eq!(sealed_in(&asked[0]), sealed_in(&asked[1]));
    assert_ne!(sealed_in(&asked[0]), sealed_in(&asked[2]));
}

#[test]
fn an_id_is_the_same_for_each_try_and_new_for_any_other_message() {
    let id = |to, key, text| message_id("did:key:me", to, key, text);
    let first = id("did:key:peer", "k-1", "hello");
    assert_eq!(first, id("did:key:peer", "k-1", "hello"));
    for other in [
        id("did:key:peer", "k-2", "hello"),
        id("did:key:peer", "k-1", "hello again"),
        id("did:key:else", "k-1", "hello"),
        message_id("did:key:you", "did:key:peer", "k-1", "hello"),
    ] {
        assert_ne!(first, other);
    }
}

#[test]
fn a_v1_peer_that_says_replayed_may_have_refused_it_before_so_it_is_not_delivered() {
    let (url, _) = peer(vec![(
        400,
        r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32003,"message":"A2A share rejected: replayed. this message was already received. Next: Nothing to do if it was delivered; otherwise send it again as a new message"}}"#,
    )]);
    let err = Rig::new(Some(&url), None).send("k-1").unwrap_err();
    assert_eq!(err.code, code::TERMINAL);
    assert!(err.message.contains("already received"), "{}", err.message);
    assert_eq!(err.data.unwrap()["may_have_arrived"], true);
}

#[test]
fn an_unrecognized_acknowledgement_is_uncertain_and_never_relayed() {
    let (url, asked) = peer(vec![
        (503, "<html>tunnel offline</html>"),
        (502, "bad gateway"),
        (
            200,
            r#"{"jsonrpc":"2.0","id":"someone-else","result":{"status":{"state":"completed"}}}"#,
        ),
        (
            200,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"bad request"}}"#,
        ),
    ]);
    let (relay, queued) = relay(200);
    let rig = Rig::new(Some(&url), Some(relay));

    for key in ["k-page", "k-gateway", "k-other-id", "k-null-id"] {
        let error = rig.send(key).unwrap_err();
        assert_eq!(error.code, code::UNCONFIRMED);
        assert!(error.message.contains("Do not resend"), "{error:?}");
    }
    let asked = asked.lock().unwrap();
    let queued = queued.lock().unwrap();
    assert_eq!(asked.len(), 4);
    assert!(queued.is_empty());
    assert!(rig.events("a2a_delivered").is_empty());
}

#[test]
fn an_unreached_peer_without_a_relay_is_retryable_and_says_whether_it_may_have_arrived() {
    // A port nothing listens on: the request never left this machine. It's the near end of an open
    // connection, so no other test can be given it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let closed = format!("http://{}/", near.local_addr().unwrap());
    let rig = Rig::new(Some(&closed), None);
    let err = rig.send("k-closed").unwrap_err();
    assert_eq!(err.code, code::RETRYABLE);
    assert!(
        err.message
            .contains("and this sense uses no relay; it was not delivered"),
        "{}",
        err.message
    );
    assert_eq!(
        err.data,
        Some(json!({"verdict": "unreached", "may_have_arrived": false}))
    );

    // A gateway timeout may come after the peer took it.
    let (url, _) = peer(vec![(504, "gateway timeout")]);
    let rig = Rig::new(Some(&url), None);
    let err = rig.send("k-timeout").unwrap_err();
    assert_eq!(err.code, code::UNCONFIRMED);
    for said in [
        "HTTP 504 that is not a JSON-RPC answer",
        "it may have been delivered",
    ] {
        assert!(err.message.contains(said), "{}", err.message);
    }
    assert_eq!(
        err.data,
        Some(json!({"verdict": "unreached", "may_have_arrived": true}))
    );

    // A registered peer with no way in at all (the peers file refuses one).
    let rig = Rig::new(None, None);
    let err = rig.send("k-nowhere").unwrap_err();
    assert!(
        err.message
            .contains("not reachable directly (it has no url), and this sense uses no relay"),
        "{}",
        err.message
    );
}

#[test]
fn a_busy_peer_is_retryable_and_never_relayed() {
    let (url, _) = peer(vec![
        (
            429,
            r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32012,"message":"host backpressure"}}"#,
        ),
        (
            503,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32010,"message":"host unavailable"}}"#,
        ),
    ]);
    let (relay, queued) = relay(200);
    let rig = Rig::new(Some(&url), Some(relay));

    let err = rig.send("k-busy").unwrap_err();
    assert_eq!(err.code, code::RETRYABLE);
    assert!(
        err.message
            .contains("is busy and did not take the message: host backpressure"),
        "{}",
        err.message
    );
    assert_eq!(
        err.data,
        Some(json!({"verdict": "refused", "peer_code": -32012, "whole_message": true}))
    );
    let err = rig.send("k-down").unwrap_err();
    assert_eq!(err.code, code::RETRYABLE);
    assert!(err.message.contains("host unavailable"), "{}", err.message);
    assert!(queued.lock().unwrap().is_empty());
}

/// `no` rules a delivery out. `again` doesn't, but the same key may still go again, which it
/// never may after `yes`.
#[test]
fn a_failed_send_says_whether_the_peer_may_have_taken_it() {
    let refused = |code: i64, data: Value| {
        json!({"jsonrpc":"2.0","id":"$ID","error":{"code":code,"message":"no","data":data}})
            .to_string()
            .replace("\"$ID\"", "$ID")
    };
    let state = |state: &str| {
        format!(r#"{{"jsonrpc":"2.0","id":$ID,"result":{{"status":{{"state":"{state}"}}}}}}"#)
    };
    for (status, body, arrived) in [
        (503, refused(-32010, Value::Null), "again"),
        (503, refused(-32001, Value::Null), "again"),
        (503, "tunnel offline".into(), "yes"),
        (408, "too slow".into(), "yes"),
        (
            503,
            refused(-32010, json!({"may_have_arrived": false})),
            "no",
        ),
        (
            503,
            refused(-32010, json!({"may_have_arrived": true})),
            "yes",
        ),
        (403, refused(-32002, Value::Null), "no"),
        (429, r#"{"error":"rate_limited"}"#.into(), "no"),
        (413, "too large".into(), "no"),
        (200, state("rejected"), "no"),
        (200, state("failed"), "yes"),
        (200, refused(-32603, Value::Null), "yes"),
        (200, refused(-32000, Value::Null), "yes"),
        (502, refused(-32010, Value::Null), "yes"),
        (500, "crashed".into(), "yes"),
        (200, "cut sho".into(), "yes"),
    ] {
        let (url, _) = peer(vec![(status, &body)]);
        let err = Rig::new(Some(&url), None).send("k").unwrap_err();
        let said = err.data.clone().unwrap();
        let why = format!("{status} {body}: {said}");
        assert_eq!(said["may_have_arrived"], arrived != "no", "{why}");
        assert_eq!(err.may_go_again(), arrived != "yes", "{why}");
    }
}

#[test]
fn a_peer_that_stays_down_does_not_make_this_sense_unwell() {
    let down = r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32010,"message":"host unavailable"}}"#;
    let (url, _) = peer(vec![(503, down); 3]);
    let rig = Rig::new(Some(&url), None);
    for key in ["one", "two", "three"] {
        rig.send(key).unwrap_err();
    }
    let report = rig.handler.health().report(true);
    assert_eq!(report.consecutive_send_failures, 0);
}

#[test]
fn busy_requires_a_correlated_whole_refusal_and_does_not_break_local_health() {
    let busy = r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32012,"message":"busy"}}"#;
    let (url, _) = peer(vec![
        (429, busy),
        (429, busy),
        (
            429,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32012,"message":"busy"}}"#,
        ),
        (
            429,
            r#"{"jsonrpc":"2.0","id":$ID,"result":{},"error":{"code":-32012,"message":"busy"}}"#,
        ),
        (
            429,
            r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32012,"message":"busy","data":{"partial":true}}}"#,
        ),
        (
            429,
            r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32012,"message":"busy","partial":true}}"#,
        ),
        (429, r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32012}}"#),
        (200, busy),
    ]);
    let rig = Rig::new(Some(&url), None);
    for key in ["one", "two"] {
        let err = rig.send(key).unwrap_err();
        assert_eq!(err.data.unwrap()["whole_message"], true);
    }
    assert_eq!(
        rig.handler.health().report(true).consecutive_send_failures,
        0
    );
    for key in [
        "no-id",
        "both",
        "partial",
        "extra",
        "incomplete",
        "wrong-status",
    ] {
        let err = rig.send(key).unwrap_err();
        assert_ne!(err.data.unwrap()["whole_message"], true);
    }
}

#[test]
fn a_relay_that_fails_too_is_reported_with_both_rungs() {
    let (url, _) = peer(vec![(404, "not found")]);
    let (relay, queued) = relay(503);
    let rig = Rig::new(Some(&url), Some(relay));

    let err = rig.send("k").unwrap_err();
    assert_eq!(err.code, code::UNCONFIRMED);
    assert!(
        err.message.contains(
            "not reachable directly (HTTP 404 that is not a JSON-RPC answer) or through the relay"
        ) && err
            .message
            .contains("(it answered HTTP 503); it may have been delivered"),
        "{}",
        err.message
    );
    assert_eq!(
        err.data,
        Some(json!({"verdict": "unreached", "may_have_arrived": true}))
    );
    assert_eq!(queued.lock().unwrap().len(), 1);
}

/// The host's answer to request `id`.
fn answer(host: &MockHost, id: u64) -> Result<Value, RpcError> {
    host.next_response(id)
        .unwrap_or_else(|| panic!("no answer to request {id}"))
}

/// A running sense and the host it talks to.
struct Agent {
    host: MockHost,
    sense: A2ASense,
    telemetry: Arc<MemorySink>,
}

impl Agent {
    fn start() -> Self {
        Self::of(A2AIdentity::generate().unwrap())
    }

    fn of(identity: A2AIdentity) -> Self {
        Self::configured(identity, None)
    }

    fn configured(identity: A2AIdentity, state: Option<&Path>) -> Self {
        Self::with_ack(identity, state, true)
    }

    fn with_ack(identity: A2AIdentity, state: Option<&Path>, auto_ack: bool) -> Self {
        let (host, connector) = MockHost::new("tok", Limits::default(), auto_ack);
        let telemetry = Arc::new(MemorySink::default());
        let mut config = A2AConfig::new("agent", "127.0.0.1:0", "http://127.0.0.1");
        let seen: Arc<dyn SeenLedger> = if let Some(state) = state {
            config.outbound_receipts_file = Some(state.join("receipts.json"));
            Arc::new(FileSeenLedger::open(&state.join("seen"), ouro_sense_sdk::now_ms()).unwrap())
        } else {
            Arc::new(MemorySeenLedger::default())
        };
        let sense = A2ASense::start(
            config,
            "tok",
            identity,
            seen,
            None,
            Arc::new(connector),
            telemetry.clone(),
        )
        .unwrap();
        assert!(sense.client().wait_connected(PATIENCE));
        Self {
            host,
            sense,
            telemetry,
        }
    }

    fn did(&self) -> String {
        self.sense.identity().did.clone()
    }

    fn contact(&self) -> PeerEndpoint {
        let url = format!("http://{}/", self.sense.local_addr().unwrap());
        endpoint(&self.did(), Some(&url))
    }

    /// Has this agent's host send `text`, and returns the receipt's message id.
    fn say(&self, to: &str, thread: Option<&str>, key: &str, text: &str) -> String {
        let mut out = message(to, key);
        out.meta = self.host.meta();
        out.thread_id = thread.map(str::to_string);
        out.text = text.into();
        static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_REQUEST.fetch_add(1, Ordering::SeqCst);
        assert!(self.host.push(method::OUTBOUND, &out, Some(id)));
        let receipt = answer(&self.host, id).unwrap();
        receipt["external_message_id"].as_str().unwrap().to_string()
    }

    /// The next message this agent's host was given.
    fn heard(&self) -> Value {
        match self.host.next_method(method::INBOUND) {
            Some(Frame::Request { params, .. }) => params,
            other => panic!("expected an inbound message, got {other:?}"),
        }
    }
}

#[test]
fn a_daemon_that_drops_out_while_taking_a_message_may_have_it() {
    let alice = Agent::start();
    let bob = Agent::with_ack(A2AIdentity::generate().unwrap(), None, false);
    alice.sense.handler().register_peer(bob.contact());
    let mut out = message(&bob.did(), "a-1");
    out.meta = alice.host.meta();
    assert!(alice.host.push(method::OUTBOUND, &out, Some(9_001)));
    bob.heard();
    bob.host.drop_connection();

    let err = answer(&alice.host, 9_001).unwrap_err();
    assert_eq!(
        err.data,
        Some(json!({"verdict": "refused", "peer_code": -32010, "may_have_arrived": true}))
    );
    alice.sense.stop();
    bob.sense.stop();
}

#[test]
fn two_senses_hold_a_threaded_conversation_and_each_reply_finds_its_way_back() {
    let alice = Agent::start();
    let bob = Agent::start();
    alice.sense.handler().register_peer(bob.contact());
    bob.sense.handler().register_peer(alice.contact());

    // A new conversation: Bob hears Alice, with no thread.
    assert_eq!(
        alice.say(&bob.did(), None, "a-1", "hello bob"),
        "direct:a-1"
    );
    let heard = bob.heard();
    assert_eq!(heard["conversation_id"], alice.did().as_str());
    assert_eq!(heard["sender_external_id"], alice.did().as_str());
    assert!(heard["thread_id"].is_null(), "{heard}");
    assert_eq!(heard["content_blocks"][0]["text"], "hello bob");

    // His reply goes to the conversation he heard it in, which is Alice.
    assert_eq!(bob.say(&alice.did(), None, "b-1", "hi alice"), "direct:b-1");
    let heard = alice.heard();
    assert_eq!(heard["conversation_id"], bob.did().as_str());
    assert_eq!(heard["content_blocks"][0]["text"], "hi alice");

    // A thread (friends' conversation id) goes there and back unchanged.
    let thread = "6f1c2c1e-1e7d-4c1b-9a43-2f9e3b0b7d11";
    alice.say(&bob.did(), Some(thread), "a-2", "about the report");
    let heard = bob.heard();
    assert_eq!(heard["conversation_id"], alice.did().as_str());
    assert_eq!(heard["thread_id"], thread);
    bob.say(&alice.did(), Some(thread), "b-2", "on it");
    let heard = alice.heard();
    assert_eq!(heard["conversation_id"], bob.did().as_str());
    assert_eq!(heard["thread_id"], thread);
    assert_eq!(heard["content_blocks"][0]["text"], "on it");

    let delivered = named(&alice.telemetry.events(), "a2a_delivered");
    assert_eq!(delivered.len(), 2);
    assert_eq!(delivered[0].attrs["rung"], "direct");
    assert_eq!(delivered[0].attrs["state"], "TASK_STATE_SUBMITTED");

    alice.sense.stop();
    bob.sense.stop();
}

#[test]
fn a_message_carries_the_board_only_to_a_peer_it_is_for_and_only_a_known_peers_is_kept() {
    let (alice, bob, stranger) = (Agent::start(), Agent::start(), Agent::start());
    for to in [&bob, &stranger] {
        alice.sense.handler().register_peer(to.contact());
    }
    let dir = tempfile::tempdir().unwrap();
    let file = board_file_in(&dir.path().join("peers.json"));
    alice.sense.handler().set_board_file(file.clone());
    let board = json!({"cards": [{"id": "home/boat", "next": "Book it"}]});
    let leave = |to: &[String]| {
        let boards: serde_json::Map<_, _> =
            to.iter().map(|did| (did.clone(), board.clone())).collect();
        std::fs::write(&file, json!({"boards": boards}).to_string()).unwrap();
    };

    // No file yet, then one that is for Bob alone. He doesn't have Alice in his peers file.
    alice.say(&bob.did(), None, "a-1", "hello");
    assert!(bob.heard()["transport_meta"]["board"].is_null());
    leave(&[bob.did()]);
    alice.say(&bob.did(), None, "a-2", "hello again");
    assert!(bob.heard()["transport_meta"]["board"].is_null());
    bob.sense.handler().register_peer(alice.contact());
    alice.say(&bob.did(), None, "a-3", "hello once more");
    let heard = bob.heard();
    assert_eq!(heard["transport_meta"]["board"], board);
    assert_eq!(heard["content_blocks"][0]["text"], "hello once more");

    stranger.sense.handler().register_peer(alice.contact());
    alice.say(&stranger.did(), None, "a-4", "hello stranger");
    assert!(stranger.heard()["transport_meta"]["board"].is_null());
    for agent in [alice, bob, stranger] {
        agent.sense.stop();
    }
}

/// Who asked, and where, is for Family's agents: any other hears how far they are trusted.
#[test]
fn a_message_says_whose_ask_it_is_and_names_them_only_to_a_family_peer() {
    let (alice, bob, other) = (Agent::start(), Agent::start(), Agent::start());
    let dir = tempfile::tempdir().unwrap();
    let file = board_file_in(&dir.path().join("peers.json"));
    alice.sense.handler().set_board_file(file.clone());
    std::fs::write(&file, json!({"boards": {(bob.did()): {}}}).to_string()).unwrap();
    let kit = json!({
        "name": "Kit", "trust": "friend", "chat": "imessage", "message": "m-12", "who": "a1",
    });
    let mut key = 0;
    let mut heard = |to: &Agent, asked: &Value| {
        key += 1;
        let mut out = message(&to.did(), &format!("ask-{key}"));
        // An agent told nothing of who asked knows them by the message, and keeps that to itself.
        out.asked_by = AskedBy::read(asked).map(|asked| asked.known_by("ask"));
        alice.sense.handler().outbound(out).unwrap();
        to.heard()["transport_meta"]["asked_by"].clone()
    };
    for to in [&bob, &other] {
        alice.sense.handler().register_peer(to.contact());
        assert_eq!(heard(to, &Value::Null), Value::Null);
    }
    assert_eq!(heard(&bob, &kit), kit);
    assert_eq!(heard(&other, &kit), json!({"trust": "friend", "who": "a1"}));
    let unsaid = json!({"trust": "friend"});
    for to in [&bob, &other] {
        assert_eq!(heard(to, &unsaid), unsaid);
    }
    for agent in [alice, bob, other] {
        agent.sense.stop();
    }
}

#[test]
fn a_message_sent_again_after_a_restart_is_heard_once() {
    // One agent started three times, each time knowing nothing of what it sent before.
    let runs = [(); 3].map(|()| Agent::of(A2AIdentity::from_seed(Zeroizing::new([7; 32]))));
    let bob = Agent::start();
    let key = "out:a2a:hello:1";
    // Other words under the same key are another message: they are heard, never dropped.
    for (run, text) in runs.iter().zip(["on it", "on it", "may I send it?"]) {
        run.sense.handler().register_peer(bob.contact());
        assert_eq!(
            run.say(&bob.did(), None, key, text),
            format!("direct:{key}")
        );
    }
    assert_eq!(bob.heard()["content_blocks"][0]["text"], "on it");
    assert_eq!(bob.heard()["content_blocks"][0]["text"], "may I send it?");
    let sent = named(&runs[1].telemetry.events(), "a2a_delivered");
    assert_eq!(sent[0].attrs["state"], "replayed_envelope");

    for agent in runs.into_iter().chain([bob]) {
        agent.sense.stop();
    }
}

#[test]
fn a_contactless_sender_gets_no_reply_attempt_and_no_lost_reply() {
    let (watchdog, bob) = (Agent::start(), Agent::start());
    watchdog.sense.handler().register_peer(bob.contact());
    watchdog.say(&bob.did(), None, "w-1", "fleet sync is behind");
    assert_eq!(bob.heard()["sender_external_id"], watchdog.did().as_str());
    // Bob's answer and notices are set down, not failed, so his host files no lost reply.
    for key in ["out:t:1", "notice:t:1:1"] {
        let receipt = bob.say(&watchdog.did(), None, key, "on it");
        assert_eq!(receipt, format!("a2a-no-reply:{key}"));
    }
    let tried = watchdog
        .host
        .recv_method(method::INBOUND, Duration::from_millis(300));
    assert!(tried.is_none(), "no reply was attempted: {tried:?}");
    // A deliberate send there still fails, and says how to add a way back.
    let err = bob
        .sense
        .handler()
        .outbound(message(&watchdog.did(), "tool:x"))
        .unwrap_err();
    assert_eq!(err.code, code::TERMINAL);
    assert!(
        err.message
            .contains("is unknown here: add it to the peers file")
    );
    watchdog.sense.stop();
    bob.sense.stop();
}

#[test]
fn an_agent_added_to_the_peers_file_while_this_runs_gets_its_answer() {
    let (alice, bob) = (Agent::start(), Agent::start());
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("peers.json");
    alice.sense.handler().set_peers_file(file.clone());
    assert_eq!(
        alice.say(&bob.did(), None, "out:t:1", "hi"),
        "a2a-no-reply:out:t:1"
    );

    let contact = bob.contact();
    let peers = json!([{"did": contact.peer_did, "name": "bob", "url": contact.direct_url}]);
    std::fs::write(&file, peers.to_string()).unwrap();
    assert_eq!(
        alice.say(&bob.did(), None, "out:t:2", "hi bob"),
        "direct:out:t:2"
    );
    assert_eq!(bob.heard()["content_blocks"][0]["text"], "hi bob");
    assert_eq!(alice.sense.health().registered_peers, 1);

    // A slip in the file costs nobody their answers, and is said once.
    std::fs::write(&file, "{").unwrap();
    for key in ["out:t:3", "out:t:4"] {
        assert_eq!(
            alice.say(&bob.did(), None, key, key),
            format!("direct:{key}")
        );
    }
    let slips = named(&alice.telemetry.events(), "peers_file_unreadable");
    assert_eq!(slips.len(), 1);
    alice.sense.stop();
    bob.sense.stop();
}

fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    path
}

#[test]
fn the_peers_file_takes_either_shape_and_names_each_peer_by_did() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, c) = (did(), did(), did());
    let wrapped = json!({"relay": "https://relay.example", "peers": [
        {"name": "Research assistant", "did": a, "url": "https://a.example/a2a"},
        {"peerDid": b, "relayHandle": "old", "relaySendCredential": "old"},
        {
            "peer_did": format!("  {c}  "),
            "direct_url": "http://127.0.0.1:4100/"
        },
    ]});
    let file = write(dir.path(), "wrapped.json", &wrapped.to_string());
    let peers = load_peers_file(&file).unwrap();
    assert_eq!(
        relay_in(&file).unwrap().as_deref(),
        Some("https://relay.example")
    );
    assert_eq!(peers.len(), 3);
    assert_eq!(
        peers[&a].direct_url.as_deref(),
        Some("https://a.example/a2a")
    );
    assert_eq!(peers[&a].name.as_deref(), Some("Research assistant"));
    assert_eq!(peers[&b].direct_url, None);
    assert_eq!(peers[&c].peer_did, c);
    assert_eq!(
        peers[&c].direct_url.as_deref(),
        Some("http://127.0.0.1:4100/")
    );

    let bare = json!([
        {"did": a, "directUrl": "http://localhost:4100/a2a"},
        {"did": b, "url": "http://[::1]:4100/"},
    ]);
    let peers = load_peers_file(&write(dir.path(), "bare.json", &bare.to_string())).unwrap();
    assert_eq!(peers.len(), 2);
    assert!(
        load_peers_file(&write(dir.path(), "empty.json", "[]"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn the_peers_file_refuses_anything_that_would_leave_a_peer_silently_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    let a = did();
    let cases = [
        ("not json".to_string(), "is not valid JSON"),
        (json!({"friends": []}).to_string(), "needs a list of peers"),
        (
            json!([{"url": "https://a.example"}]).to_string(),
            "missing field `did`",
        ),
        (
            json!([{"did": a, "url": "https://a.example", "handle": "x"}]).to_string(),
            "unknown field `handle`",
        ),
        (
            json!([{"did": "did:key:zNotAKey", "url": "https://a.example"}]).to_string(),
            "peer `did:key:zNotAKey` is not an Ed25519 did:key",
        ),
        (
            json!([{"did": a, "url": "http://a.example/a2a"}]).to_string(),
            "is plain http; use https",
        ),
        (
            json!([{"did": a, "url": "ftp://a.example/"}]).to_string(),
            "uses `ftp`; use https",
        ),
        (
            json!([{"did": a, "url": "not a url"}]).to_string(),
            "url `not a url` is not valid",
        ),
        (
            json!({"relay": ["https://a.example"], "peers": []}).to_string(),
            "`relay` must be the relay's URL",
        ),
        (
            json!([{"did": a, "name": "lonely"}]).to_string(),
            "has no url and the file names no relay, so nothing can reach it",
        ),
        (
            json!([{"did": a, "url": "https://a.example"}, {"did": a, "url": "https://b.example"}])
                .to_string(),
            "is listed twice",
        ),
    ];
    for (i, (body, said)) in cases.iter().enumerate() {
        let path = write(dir.path(), &format!("case-{i}.json"), body);
        let err = load_peers_file(&path).unwrap_err();
        assert!(err.contains(said), "case {i}: {err}");
        assert!(
            err.contains(&path.display().to_string()),
            "case {i} names the file: {err}"
        );
    }
    let err = load_peers_file(&dir.path().join("missing.json")).unwrap_err();
    assert!(err.contains("cannot read peers file"), "{err}");
}

#[test]
fn the_peers_file_is_found_from_the_flag_the_state_dir_or_the_bundle_layout() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("agent.ouro").join("state");
    let token = state.join("sense-tokens").join("a2a.token");
    let socket = state.join("sense.sock");
    let explicit = dir.path().join("elsewhere.json");

    assert_eq!(bundle_state_dir(Some(&token), None), Some(state.clone()));
    assert_eq!(bundle_state_dir(None, Some(&socket)), Some(state.clone()));
    assert_eq!(
        bundle_state_dir(Some(&dir.path().join("a2a.token")), None),
        None
    );

    // The flag wins even before its file exists, so a typo fails when it is loaded.
    assert_eq!(
        resolve_peers_file(Some(&explicit), Some(&state), Some(&token), None),
        Some(explicit.clone())
    );
    // No file under the state directory yet means no peers, not an error.
    assert_eq!(
        resolve_peers_file(None, None, Some(&token), Some(&socket)),
        None
    );

    let default = peers_file_in(&state);
    assert_eq!(default, state.join("senses").join("a2a").join("peers.json"));
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, "[]").unwrap();
    for found in [
        resolve_peers_file(None, None, Some(&token), None),
        resolve_peers_file(None, None, None, Some(&socket)),
        resolve_peers_file(None, Some(&state), None, None),
    ] {
        assert_eq!(found.as_deref(), Some(default.as_path()));
    }
    // A --state-dir somewhere else is not the bundle's.
    assert_eq!(
        resolve_peers_file(None, Some(dir.path()), Some(&token), None),
        None
    );
}

/// The events a sense reports as it starts with `peers`.
fn started(
    peers: HashMap<String, PeerEndpoint>,
    relay: Option<Arc<RelayClient>>,
) -> Vec<TelemetryEvent> {
    let (_host, connector) = MockHost::new("tok", Limits::default(), true);
    let telemetry = Arc::new(MemorySink::default());
    let mut cfg = A2AConfig::new("agent", "127.0.0.1:0", "http://127.0.0.1");
    cfg.peers = peers;
    let sense = A2ASense::start(
        cfg,
        "tok",
        A2AIdentity::generate().unwrap(),
        Arc::new(MemorySeenLedger::default()),
        relay,
        Arc::new(connector),
        telemetry.clone(),
    )
    .unwrap();
    // Stopping before the host handshake finishes leaves the client waiting on it.
    assert!(sense.client().wait_connected(PATIENCE));
    sense.stop();
    telemetry.events()
}

#[test]
fn startup_says_who_can_be_messaged() {
    let events = started(HashMap::new(), None);
    assert_eq!(named(&events, "peers_loaded")[0].attrs["count"], 0);
    let warned = &named(&events, "no_peers")[0];
    assert!(
        warned.attrs["detail"]
            .as_str()
            .unwrap()
            .contains("ouro a2a onboard"),
        "{warned:?}"
    );

    let (a, b) = (did(), did());
    let peers = HashMap::from([
        (a.clone(), endpoint(&a, Some("https://a.example/a2a"))),
        (b.clone(), endpoint(&b, None)),
    ]);
    let (relay, _) = relay(200);
    let url = relay.url().to_string();
    let events = started(peers, Some(relay));
    let loaded = &named(&events, "peers_loaded")[0];
    assert_eq!(loaded.attrs["count"], 2);
    assert_eq!(loaded.attrs["direct"], 1);
    assert_eq!(loaded.attrs["relay"], url);
    assert!(named(&events, "no_peers").is_empty());
}

#[test]
fn the_binary_refuses_a_bad_peers_file_before_it_opens_the_keychain() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("agent.ouro").join("state");
    let token = state.join("sense-tokens").join("a2a.token");
    std::fs::create_dir_all(token.parent().unwrap()).unwrap();
    std::fs::write(&token, "tok").unwrap();
    // A seen directory that cannot be made: should a peers file ever pass by mistake, the run
    // still stops at the seen ledger, before the keychain.
    let blocker = write(dir.path(), "blocker", "");
    let run = |extra: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_sense-a2a"))
            .arg("--stdio")
            .arg("--token-file")
            .arg(&token)
            .args(["--agent-name", "a2a-test", "--listen", "127.0.0.1:0"])
            .args(["--public-url", "http://127.0.0.1", "--seen-dir"])
            .arg(blocker.join("seen"))
            .args(extra)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let missing = dir.path().join("missing.json");
    let (status, err) = run(&["--peers-file", missing.to_str().unwrap()]);
    assert_eq!(status, Some(2));
    assert!(err.contains("cannot read peers file"), "{err}");

    // Without the flag, the bundle's own peers file is the one read.
    let default = peers_file_in(&state);
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(
        &default,
        r#"[{"did": "did:key:zBogus", "url": "https://a.example"}]"#,
    )
    .unwrap();
    let (status, err) = run(&[]);
    assert_eq!(status, Some(2));
    assert!(err.contains("is not an Ed25519 did:key"), "{err}");
    assert!(err.contains(&default.display().to_string()), "{err}");

    // A good peers file gets as far as the seen ledger.
    std::fs::write(&default, "[]").unwrap();
    let (status, err) = run(&[]);
    assert_eq!(status, Some(2));
    assert!(err.contains("cannot open seen ledger"), "{err}");
}

#[test]
fn the_sense_publishes_its_own_did_in_its_bundle_for_buddies_to_read_over_ssh() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("slugger.ouro").join("state");
    std::fs::create_dir_all(&state).unwrap();
    let file = dir.path().join("slugger.ouro/a2a/public-identity.json");
    let read =
        || -> Value { serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap() };

    // A re-minted key replaces a stale published DID, and an unchanged one is left alone.
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "{\"did\": \"did:key:z6MkOld\"}").unwrap();
    assert!(publish_own_did(&state, "did:key:z6MkNew").unwrap());
    assert_eq!(read()["did"], "did:key:z6MkNew");
    assert!(!publish_own_did(&state, "did:key:z6MkNew").unwrap());
    assert_eq!(
        published_own_did(&state).as_deref(),
        Some("did:key:z6MkNew")
    );

    // A state directory that isn't a bundle's `state` publishes nothing.
    let loose = dir.path().join("elsewhere");
    std::fs::create_dir_all(&loose).unwrap();
    assert!(!publish_own_did(&loose, "did:key:z6MkNew").unwrap());
    assert!(!dir.path().join("a2a").exists());
    assert_eq!(published_own_did(&loose), None);
}

/// A paused agent still answers a peer, and what it starts itself waits.
#[test]
fn a_paused_agent_answers_a_peer_and_starts_nothing() {
    let took = r#"{"jsonrpc":"2.0","id":$ID,"result":{"kind":"message","parts":[]}}"#;
    let (url, asked) = peer(vec![(200, took)]);
    let rig = Rig::new(Some(&url), None);
    rig.handler.pause(true);
    assert!(rig.send("tool:send_message:1").unwrap_err().is_paused());
    assert!(asked.lock().unwrap().is_empty());
    rig.send("out:a2a:a2a:question:1").unwrap();
    assert_eq!(asked.lock().unwrap().len(), 1);
}

#[test]
fn an_a2a_receipt_survives_a_restart() {
    let (url, asked) = peer(vec![(
        200,
        r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"TASK_STATE_SUBMITTED"}}}"#,
    )]);
    let dir = tempfile::tempdir().unwrap();
    let receipts = dir.path().join("outbound-receipts.json");
    let identity = A2AIdentity::generate().unwrap();
    let first = Rig::with_identity(Some(&url), None, identity.clone(), Some(&receipts), None);
    let peer_did = first.peer_did.clone();

    assert_eq!(first.send("after-restart").unwrap(), "direct:after-restart");
    drop(first);

    let second = Rig::with_identity(Some(&url), None, identity, Some(&receipts), Some(peer_did));
    assert_eq!(
        second.send("after-restart").unwrap(),
        "direct:after-restart"
    );
    assert_eq!(asked.lock().unwrap().len(), 1);
}

#[test]
fn a_no_reply_receipt_survives_a_restart_after_a_peer_is_added() {
    let (url, asked) = peer(vec![(
        200,
        r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"TASK_STATE_SUBMITTED"}}}"#,
    )]);
    let dir = tempfile::tempdir().unwrap();
    let receipts = dir.path().join("outbound-receipts.json");
    let identity = A2AIdentity::generate().unwrap();
    let peer_did = did();
    let key = "out:t:skip";
    let params = message(&peer_did, key);

    let mut first = A2AHandler::new(
        identity.clone(),
        HashMap::new(),
        None,
        Arc::new(ShutdownSignal::default()),
        Arc::new(MemorySink::default()),
    );
    first.open_outbound_receipts(receipts.clone()).unwrap();
    let skipped = first.outbound(params.clone()).unwrap();
    assert_eq!(skipped.external_message_id, format!("a2a-no-reply:{key}"));
    drop(first);

    let mut second = A2AHandler::new(
        identity,
        HashMap::from([(peer_did.clone(), endpoint(&peer_did, Some(&url)))]),
        None,
        Arc::new(ShutdownSignal::default()),
        Arc::new(MemorySink::default()),
    );
    second.open_outbound_receipts(receipts).unwrap();
    assert_eq!(second.outbound(params).unwrap(), skipped);
    assert!(
        asked.lock().unwrap().is_empty(),
        "the receipt avoids delivery"
    );
}

#[test]
fn uncertain_a2a_delivery_is_not_repeated_after_a_restart_or_relayed() {
    for (status, body) in [
        (504, "acknowledgement lost"),
        (200, "broken acknowledgement"),
    ] {
        let (url, asked) = peer(vec![(status, body)]);
        let (relay, queued) = relay(200);
        let dir = tempfile::tempdir().unwrap();
        let receipts = dir.path().join("receipts.json");
        let identity = A2AIdentity::generate().unwrap();
        let first = Rig::with_identity(
            Some(&url),
            Some(relay.clone()),
            identity.clone(),
            Some(&receipts),
            None,
        );
        let peer_did = first.peer_did.clone();
        let error = first.send("uncertain").unwrap_err();
        assert_eq!(error.code, code::UNCONFIRMED);
        assert!(error.message.contains("Do not resend"), "{error:?}");
        drop(first);
        let second = Rig::with_identity(
            Some(&url),
            Some(relay),
            identity,
            Some(&receipts),
            Some(peer_did),
        );
        let error = second.send("uncertain").unwrap_err();
        assert_eq!(error.code, code::UNCONFIRMED);
        assert!(error.message.contains("Do not resend"), "{error:?}");
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(queued.lock().unwrap().is_empty());
    }
}

#[test]
fn a_refused_a2a_send_can_be_attempted_after_a_restart() {
    let (url, asked) = peer(vec![
        (
            200,
            r#"{"jsonrpc":"2.0","id":$ID,"error":{"code":-32003,"message":"refused"}}"#,
        ),
        (
            200,
            r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"TASK_STATE_SUBMITTED"}}}"#,
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let receipts = dir.path().join("receipts.json");
    let identity = A2AIdentity::generate().unwrap();
    let first = Rig::with_identity(Some(&url), None, identity.clone(), Some(&receipts), None);
    let peer_did = first.peer_did.clone();
    assert_eq!(first.send("refused").unwrap_err().code, code::TERMINAL);
    drop(first);
    let second = Rig::with_identity(Some(&url), None, identity, Some(&receipts), Some(peer_did));
    assert_eq!(second.send("refused").unwrap(), "direct:refused");
    assert_eq!(asked.lock().unwrap().len(), 2);
}

#[test]
fn an_isolated_durable_peer_accepts_once_when_its_acknowledgement_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let peer_state = dir.path().join("peer");
    let identity = A2AIdentity::generate().unwrap();
    let bob = Agent::configured(identity.clone(), Some(&peer_state));
    let contact = bob.contact();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}/", server.server_addr().to_ip().unwrap());
    let peer_url = contact.direct_url.clone().unwrap();
    let proxy = std::thread::spawn(move || {
        let mut request = server.recv().unwrap();
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        let accepted = ureq::post(&peer_url)
            .set("Content-Type", "application/json")
            .send_string(&body)
            .unwrap();
        let answer: Value = serde_json::from_str(&accepted.into_string().unwrap()).unwrap();
        assert_eq!(answer["result"]["status"]["state"], "TASK_STATE_SUBMITTED");
        request
            .respond(tiny_http::Response::from_string("acknowledgement lost").with_status_code(504))
            .unwrap();
    });
    let receipts = dir.path().join("sender-receipts.json");
    let sender = A2AIdentity::generate().unwrap();
    let first = Rig::with_identity(
        Some(&proxy_url),
        None,
        sender.clone(),
        Some(&receipts),
        Some(contact.peer_did.clone()),
    );
    let error = first.send("lost-peer-ack").unwrap_err();
    assert_eq!(error.code, code::UNCONFIRMED);
    assert_eq!(bob.heard()["content_blocks"][0]["text"], "hello, peer");
    proxy.join().unwrap();
    drop(first);
    bob.sense.stop();
    let restarted = Agent::configured(identity, Some(&peer_state));
    let contact = restarted.contact();
    let second = Rig::with_identity(
        contact.direct_url.as_deref(),
        None,
        sender,
        Some(&receipts),
        Some(contact.peer_did),
    );
    let error = second.send("lost-peer-ack").unwrap_err();
    assert_eq!(error.code, code::UNCONFIRMED);
    assert!(error.message.contains("previous A2A send"), "{error:?}");
    assert_eq!(
        FileSeenLedger::open(&peer_state.join("seen"), ouro_sense_sdk::now_ms())
            .unwrap()
            .len(),
        1
    );
    restarted.sense.stop();
}

#[test]
fn a_receipt_write_failure_after_peer_acceptance_keeps_the_pending_send() {
    let dir = tempfile::tempdir().unwrap();
    let receipts = dir.path().join("receipts.json");
    let blocked_write = receipts.with_extension("tmp");
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", server.server_addr().to_ip().unwrap());
    let peer = std::thread::spawn(move || {
        let mut request = server.recv().unwrap();
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        let body: Value = serde_json::from_str(&body).unwrap();
        std::fs::create_dir(&blocked_write).unwrap();
        request.respond(tiny_http::Response::from_string(json!({
            "jsonrpc": "2.0", "id": body["id"], "result": {"status": {"state": "TASK_STATE_SUBMITTED"}}
        }).to_string())).unwrap();
    });
    let identity = A2AIdentity::generate().unwrap();
    let first = Rig::with_identity(Some(&url), None, identity.clone(), Some(&receipts), None);
    let peer_did = first.peer_did.clone();
    assert_eq!(
        first.send("accepted-before-write").unwrap_err().code,
        code::UNCONFIRMED
    );
    peer.join().unwrap();
    drop(first);
    let second = Rig::with_identity(Some(&url), None, identity, Some(&receipts), Some(peer_did));
    let error = second.send("accepted-before-write").unwrap_err();
    assert_eq!(error.code, code::UNCONFIRMED);
    assert!(error.message.contains("previous A2A send"), "{error:?}");
}

#[test]
fn a_definitely_unsent_relay_attempt_remains_retryable_after_restart() {
    for full_inbox in [true, false] {
        let script = if full_inbox {
            vec![
                (507, r#"{"error":"inbox_full"}"#),
                (200, r#"{"taskId":"accepted"}"#),
            ]
        } else {
            vec![(200, r#"{"taskId":"accepted"}"#)]
        };
        let (working_url, asked) = peer(script);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let closed = format!("http://{}/", near.local_addr().unwrap());
        let first_url = if full_inbox { &working_url } else { &closed };
        let identity = A2AIdentity::generate().unwrap();
        let first_relay = Arc::new(RelayClient::new(first_url, &identity).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let receipts = dir.path().join("receipts.json");
        let first = Rig::with_identity(
            None,
            Some(first_relay),
            identity.clone(),
            Some(&receipts),
            None,
        );
        let peer_did = first.peer_did.clone();
        let error = first.send("unsent-relay").unwrap_err();
        assert_eq!(error.code, code::RETRYABLE);
        assert_eq!(error.data.as_ref().unwrap()["may_have_arrived"], false);
        drop(first);
        let second_relay = Arc::new(RelayClient::new(&working_url, &identity).unwrap());
        let second = Rig::with_identity(
            None,
            Some(second_relay),
            identity,
            Some(&receipts),
            Some(peer_did),
        );
        assert_eq!(second.send("unsent-relay").unwrap(), "relay:unsent-relay");
        assert_eq!(asked.lock().unwrap().len(), if full_inbox { 2 } else { 1 });
    }
}

#[test]
fn confirmed_delivery_is_not_repeated_after_both_isolated_senses_restart() {
    let dir = tempfile::tempdir().unwrap();
    let peer_state = dir.path().join("peer");
    let sender_state = dir.path().join("sender");
    let peer_identity = A2AIdentity::generate().unwrap();
    let sender_identity = A2AIdentity::generate().unwrap();
    let bob = Agent::configured(peer_identity.clone(), Some(&peer_state));
    let alice = Agent::configured(sender_identity.clone(), Some(&sender_state));
    alice.sense.handler().register_peer(bob.contact());
    let receipt = alice.say(&bob.did(), None, "confirmed-restart", "synthetic hello");
    assert_eq!(bob.heard()["content_blocks"][0]["text"], "synthetic hello");
    alice.sense.stop();
    bob.sense.stop();
    let bob = Agent::configured(peer_identity, Some(&peer_state));
    let alice = Agent::configured(sender_identity, Some(&sender_state));
    alice.sense.handler().register_peer(bob.contact());
    assert_eq!(
        alice.say(&bob.did(), None, "confirmed-restart", "synthetic hello"),
        receipt
    );
    while let Some(frame) = bob.host.recv(Duration::ZERO) {
        assert!(
            !matches!(frame, Frame::Request { method: name, .. } if name == method::INBOUND),
            "no second inbound message"
        );
    }
    assert_eq!(
        FileSeenLedger::open(&peer_state.join("seen"), ouro_sense_sdk::now_ms())
            .unwrap()
            .len(),
        1
    );
    alice.sense.stop();
    bob.sense.stop();
}

#[test]
fn a_refusal_from_an_isolated_peer_remains_unsent_after_both_sides_restart() {
    let dir = tempfile::tempdir().unwrap();
    let peer_state = dir.path().join("peer");
    let receipts = dir.path().join("sender-receipts.json");
    let peer_identity = A2AIdentity::generate().unwrap();
    let sender_identity = A2AIdentity::generate().unwrap();
    let bob = Agent::with_ack(peer_identity.clone(), Some(&peer_state), false);
    let contact = bob.contact();
    let first = Rig::with_identity(
        contact.direct_url.as_deref(),
        None,
        sender_identity.clone(),
        Some(&receipts),
        Some(contact.peer_did),
    );
    let error = std::thread::scope(|scope| {
        let send = scope.spawn(|| first.send("refused-real-peer"));
        let Some(Frame::Request { id, .. }) = bob.host.next_method(method::INBOUND) else {
            panic!("the peer never asked its host");
        };
        assert!(
            bob.host
                .refuse(id, RpcError::new(code::FORBIDDEN, "synthetic refusal"))
        );
        send.join().unwrap().unwrap_err()
    });
    assert_eq!(error.code, code::RETRYABLE);
    assert_eq!(error.data.as_ref().unwrap()["verdict"], "refused");
    drop(first);
    bob.sense.stop();
    let bob = Agent::configured(peer_identity, Some(&peer_state));
    assert_eq!(
        FileSeenLedger::open(&peer_state.join("seen"), ouro_sense_sdk::now_ms())
            .unwrap()
            .len(),
        0
    );
    let contact = bob.contact();
    let second = Rig::with_identity(
        contact.direct_url.as_deref(),
        None,
        sender_identity,
        Some(&receipts),
        Some(contact.peer_did),
    );
    assert_eq!(
        second.send("refused-real-peer").unwrap(),
        "direct:refused-real-peer"
    );
    assert_eq!(bob.heard()["content_blocks"][0]["text"], "hello, peer");
    bob.sense.stop();
}
