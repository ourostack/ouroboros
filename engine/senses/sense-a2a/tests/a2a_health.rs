//! sense-a2a's `GET /health`, over loopback HTTP: it answers this machine only, reports the
//! link to the daemon, the peers it can reply to, sends failing in a row, the last message in
//! and the deliveries it refused, and never a key, a token or a credential.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::transport::{Connector, FrameWriter, duplex};
use ouro_sense_sdk::{
    Frame, HealthStatus, Limits, NullSink, OutboundKind, OutboundParams, RpcError, code, method,
    now_ms,
};
use sense_a2a::crypto::{FriendsKind, seal_envelope};
use sense_a2a::seen::MemorySeenLedger;
use sense_a2a::server::RateLimitConfig;
use sense_a2a::{A2AConfig, A2AHealthReport, A2AIdentity, A2ASense, DaemonProgram, PeerEndpoint};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SENSE_TOKEN: &str = "sense-token-SECRET-a2a-0451";

#[path = "../../reset-tests.rs"]
mod reset_tests;

#[test]
fn resets_leave_a2a_answering() {
    reset_tests::check_resets("a2a_health::reset_fixture");
}

#[test]
#[ignore = "runs in a subprocess with the fatal panic hook"]
fn reset_fixture() {
    ouro_sense_sdk::version_asked("sense-a2a", env!("OURO_BUILD_COMMIT"));
    let rig = start(1000, None);
    reset_tests::fixture_ready(rig.listen);
    rig.sense.stop();
}

struct Rig {
    host: MockHost,
    sense: A2ASense,
    me: A2AIdentity,
    peer: A2AIdentity,
    listen: SocketAddr,
}

fn start(max_requests: u32, peer_url: Option<String>) -> Rig {
    let (host, connector) = MockHost::new(SENSE_TOKEN, Limits::default(), true);
    let rig = start_with(max_requests, peer_url, host, connector);
    assert!(rig.sense.client().wait_connected(Duration::from_secs(60)));
    rig
}

/// A running sense with one peer.
fn start_with(
    max_requests: u32,
    peer_url: Option<String>,
    host: MockHost,
    connector: impl Connector + 'static,
) -> Rig {
    let me = A2AIdentity::generate().unwrap();
    let peer = A2AIdentity::generate().unwrap();
    let mut cfg = A2AConfig::new("assistant", "127.0.0.1:0", "https://agent.example.test/a2a");
    cfg.rate_limit = RateLimitConfig {
        max_requests,
        window_ms: 60_000,
    };
    cfg.peers.insert(
        peer.did.clone(),
        PeerEndpoint {
            peer_did: peer.did.clone(),
            direct_url: peer_url,
            name: None,
        },
    );
    let sense = A2ASense::start(
        cfg,
        SENSE_TOKEN,
        me.clone(),
        Arc::new(MemorySeenLedger::default()),
        None,
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    let listen = sense.local_addr().unwrap();
    Rig {
        host,
        sense,
        me,
        peer,
        listen,
    }
}

struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

/// One HTTP/1.1 request over a fresh loopback socket, sent as written: `host` is the `Host`
/// header and `extra` are more header lines.
fn request(
    addr: SocketAddr,
    verb: &str,
    path: &str,
    host: &str,
    extra: &[&str],
    body: &str,
) -> Answer {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let mut head = format!(
        "{verb} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for line in extra {
        head.push_str(line);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    Answer {
        status: head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        head: head.to_ascii_lowercase(),
        body: body.to_string(),
    }
}

fn health(rig: &Rig) -> Answer {
    request(
        rig.listen,
        "GET",
        "/health",
        &rig.listen.to_string(),
        &[],
        "",
    )
}

fn post(rig: &Rig, path: &str, body: &str) -> u16 {
    request(rig.listen, "POST", path, "agent.example.test", &[], body).status
}

/// The JSON-RPC request a peer sends: its message sealed to this sense.
fn sealed_message(rig: &Rig, text: &str) -> String {
    let plain = json!({"fromAgentId": rig.peer.did, "text": text, "issuedAtMs": now_ms()});
    let sealed = seal_envelope(
        &plain,
        FriendsKind::Message,
        &rig.peer,
        &rig.me.did,
        &rig.me.x25519_public,
    )
    .unwrap();
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "message/send",
        "params": {"message": {"kind": "message", "role": "ROLE_AGENT",
            "parts": [{"kind": "data", "data": sealed}]}}
    })
    .to_string()
}

/// Asks the sense to send `text` to `to` and returns whether it reported the send done.
fn reply(rig: &Rig, id: u64, to: &str) -> bool {
    let out = OutboundParams {
        asked_by: None,
        meta: rig.host.meta(),
        idempotency_key: format!("a2a-out-{id}"),
        transport: "a2a".into(),
        conversation_id: to.into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "on my way".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(rig.host.push(method::OUTBOUND, &out, Some(id)));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("no response to the outbound");
        match rig.host.recv(left) {
            Some(Frame::Response { id: got, outcome }) if got == id => return outcome.is_ok(),
            Some(_) => {}
            None => panic!("no response to the outbound"),
        }
    }
}

/// A peer that takes every message, answering each request by its own id.
fn accepting_peer() -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let id = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null)["id"].clone();
            let answer = json!({"jsonrpc": "2.0", "id": id,
                "result": {"status": {"state": "TASK_STATE_SUBMITTED"}}});
            let _ = req.respond(tiny_http::Response::from_string(answer.to_string()));
        }
    });
    format!("http://{addr}/")
}

fn assert_no_secrets(rig: &Rig, text: &str) {
    let seed = URL_SAFE_NO_PAD.encode(rig.me.ed25519_seed());
    for secret in [SENSE_TOKEN, seed.as_str(), "QUERY-SECRET"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

#[test]
fn a_local_health_check_reports_the_link_and_peers_and_no_secrets() {
    let rig = start(60, None);
    let answer = health(&rig);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(
        answer.head.contains("cache-control: no-store"),
        "{}",
        answer.head
    );
    assert!(
        answer.head.contains("content-type: application/json"),
        "{}",
        answer.head
    );
    assert_eq!(
        answer.json(),
        json!({
            "ok": true,
            "connected": true,
            "registered_peers": 1,
            "consecutive_send_failures": 0,
            "last_success_ms": null,
            "last_failure_ms": null,
            "last_inbound_ms": null,
            "rejected_requests": 0,
            "last_rejection": null,
            "last_peer_failure": null,
            "relay": null,
            "routes": {},
        })
    );
    let served: A2AHealthReport = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(rig.sense.health(), served);
    assert_no_secrets(&rig, &answer.body);
    // `localhost` and `[::1]`-style names for this machine are local too.
    let named = request(
        rig.listen,
        "GET",
        "/health",
        "localhost",
        &["Origin: http://127.0.0.1:9"],
        "",
    );
    assert_eq!(named.status, 200, "{}", named.body);
    rig.sense.stop();
}

#[test]
fn health_answers_this_machine_only_and_counts_no_one_who_knocks() {
    let rig = start(60, None);
    let local = rig.listen.to_string();
    for (host, extra) in [
        (local.as_str(), "X-Forwarded-For: 203.0.113.9"),
        (local.as_str(), "Forwarded: for=203.0.113.9"),
        (local.as_str(), "CF-Connecting-IP: 203.0.113.9"),
        (local.as_str(), "True-Client-IP: 203.0.113.9"),
        (local.as_str(), "X-Real-IP: 203.0.113.9"),
        (local.as_str(), "Origin: https://evil.example.test"),
        ("agent.example.test", "Accept: */*"),
    ] {
        let answer = request(rig.listen, "GET", "/health", host, &[extra], "");
        assert_eq!(answer.status, 403, "{host} {extra}: {}", answer.body);
        assert_eq!(
            answer.json(),
            json!({"ok": false, "problem": "GET /health answers loopback callers only"})
        );
        assert!(answer.head.contains("cache-control: no-store"));
    }
    // A scanner's GET and a method no peer uses are refused, and not counted as deliveries.
    assert_eq!(
        request(rig.listen, "GET", "/wp-login.php", &local, &[], "").status,
        404
    );
    assert_eq!(
        request(rig.listen, "PUT", "/health", &local, &[], "").status,
        405
    );
    let after = health(&rig).json();
    assert_eq!(after["rejected_requests"], 0);
    assert_eq!(after["last_rejection"], Value::Null);
    rig.sense.stop();
}

#[test]
fn refused_deliveries_are_counted_with_scrubbed_paths_and_a_verified_one_is_seen() {
    let rig = start(60, None);
    let unsigned = json!({"jsonrpc": "2.0", "id": 1, "method": "message/send",
        "params": {"message": {"parts": [{"kind": "text", "text": "spoof"}]}}});
    assert_eq!(post(&rig, "/a2a", &unsigned.to_string()), 401);
    assert_eq!(
        post(
            &rig,
            &format!("/a2a/{SENSE_TOKEN}?token=QUERY-SECRET"),
            "{not json"
        ),
        400
    );
    let answer = health(&rig);
    assert_eq!(answer.status, 200, "refusals alone leave the sense ok");
    let report = answer.json();
    assert_eq!(report["rejected_requests"], 2);
    let last = &report["last_rejection"];
    assert_eq!(last["status"], 400);
    assert_eq!(last["path"], "/a2a/[REDACTED]");
    assert_eq!(last["reason"], "invalid_json");
    assert!(last["at_ms"].as_u64().unwrap() > 0);
    assert_no_secrets(&rig, &answer.body);
    // Junk from anyone is counted here but doesn't tell the daemon the sense is in trouble.
    assert_ne!(rig.sense.client().health().0, HealthStatus::Error);

    let before = now_ms();
    let message = sealed_message(&rig, "hello from a peer");
    assert_eq!(post(&rig, "/a2a", &message), 200);
    assert!(
        rig.host
            .recv_method(method::INBOUND, Duration::from_secs(60))
            .is_some(),
        "the verified message reached the daemon"
    );
    let report = health(&rig).json();
    assert!(report["last_inbound_ms"].as_u64().unwrap() >= before);
    assert_eq!(
        report["rejected_requests"], 2,
        "a taken message is not a refusal"
    );
    assert_ne!(rig.sense.client().health().0, HealthStatus::Error);

    // The same envelope again is a replay: refused, and counted with its own reason.
    assert_eq!(post(&rig, "/a2a", &message), 409);
    let report = health(&rig).json();
    assert_eq!(report["rejected_requests"], 3);
    assert_eq!(report["last_rejection"]["status"], 409);
    assert_eq!(report["last_rejection"]["reason"], "replayed_envelope");
    assert_ne!(rig.sense.client().health().0, HealthStatus::Error);
    rig.sense.stop();
}

#[test]
fn sends_failing_in_a_row_turn_health_503_until_one_gets_through() {
    let rig = start(60, Some(accepting_peer()));
    let stranger = A2AIdentity::generate().unwrap().did;
    assert!(
        !reply(&rig, 1, &stranger),
        "an unknown peer cannot be sent to"
    );
    assert_eq!(health(&rig).status, 200, "one failure is a blip");
    assert_ne!(rig.sense.client().health().0, HealthStatus::Error);
    assert!(!reply(&rig, 2, &stranger));
    assert_eq!(
        rig.sense.client().health(),
        (
            HealthStatus::Error,
            Some("2 sends to other agents failed in a row, so they aren't hearing from you".into())
        )
    );
    let failing = health(&rig);
    assert_eq!(failing.status, 503, "{}", failing.body);
    let report = failing.json();
    assert_eq!(report["ok"], false);
    assert_eq!(report["connected"], true);
    assert_eq!(report["consecutive_send_failures"], 2);
    assert!(report["last_failure_ms"].as_u64().is_some());
    assert_eq!(report["last_success_ms"], Value::Null);

    let peer = rig.peer.did.clone();
    assert!(reply(&rig, 3, &peer), "the peer takes the message");
    let recovered = health(&rig);
    assert_eq!(recovered.status, 200, "{}", recovered.body);
    let report = recovered.json();
    assert_eq!(report["consecutive_send_failures"], 0);
    assert!(report["last_success_ms"].as_u64().is_some());
    assert_no_secrets(&rig, &recovered.body);
    assert_eq!(rig.sense.client().health(), (HealthStatus::Running, None));
    rig.sense.stop();
}

#[test]
fn a_sense_cut_off_from_the_daemon_answers_503() {
    // Hold the first handshake open. A rejection replaces the SDK's local health detail
    // until it reconnects, so let it land only after we've checked the peer's refusal.
    let (first, daemon) = duplex();
    let pending = Mutex::new(Some(first));
    let limits = Limits {
        heartbeat_interval_ms: 20,
        ..Limits::default()
    };
    let (host, connector) = MockHost::new(SENSE_TOKEN, limits, true);
    let rig = start_with(60, None, host, move || {
        match pending.lock().unwrap().take() {
            Some(link) => Ok(link),
            None => connector.connect(),
        }
    });
    let answer = health(&rig);
    assert_eq!(answer.status, 503, "{}", answer.body);
    let report = answer.json();
    assert_eq!(report["ok"], false);
    assert_eq!(report["connected"], false);
    assert_eq!(report["consecutive_send_failures"], 0);

    // A real peer's message the daemon can't take: the sense is in trouble, and says so.
    let message = sealed_message(&rig, "are you there?");
    assert_eq!(post(&rig, "/a2a", &message), 503);
    let report = health(&rig).json();
    assert_eq!(report["last_peer_failure"]["status"], 503);
    assert_eq!(report["last_peer_failure"]["reason"], "host_unavailable");
    let (status, detail) = rig.sense.client().health();
    assert_eq!(status, HealthStatus::Error);
    let detail = detail.unwrap();
    assert!(detail.contains("(503 host_unavailable)"), "{detail}");

    // The first heartbeat after the failed handshake must carry that same refusal.
    FrameWriter::new(daemon.writer)
        .send(&Frame::err(
            0,
            RpcError::new(code::UNAUTHENTICATED, "bad token"),
        ))
        .unwrap();
    let Some(Frame::Notification { params, .. }) = rig
        .host
        .recv_method(method::HEALTH, Duration::from_secs(60))
    else {
        panic!("no heartbeat after reconnect")
    };
    assert_eq!(params["status"], "error");
    assert_eq!(params["detail"], detail);

    // A refused delivery isn't a replay. Once the daemon takes it, the error clears.
    assert_eq!(health(&rig).status, 200);
    assert_eq!(post(&rig, "/a2a", &message), 200);
    assert_eq!(rig.sense.client().health(), (HealthStatus::Running, None));
    rig.sense.stop();
}

/// 2026-12-31: security software removed `ouro-v2`, and only the senses were left to say so.
#[test]
fn the_card_says_when_the_daemons_program_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let exe = |name: &str| {
        dir.path()
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
    };
    std::fs::write(exe("sense-mail"), "").unwrap();
    std::fs::write(
        dir.path().join("launchd.log"),
        "2026-12-31 03:10:45.1 (gui/501/bot.ouro.v2.assistant [7]) <Notice>: exited due to SIGKILL | sent by wdavdaemon[88], ran for 5ms\n",
    )
    .unwrap();
    let mut cfg = A2AConfig::new("assistant", "127.0.0.1:0", "https://agent.example.test/a2a");
    cfg.daemon_program = Arc::new(DaemonProgram::at(
        Some(dir.path().into()),
        dir.path(),
        "assistant",
    ));
    // The daemon's first link is held and never answers. The next waits until it is back.
    let (link, daemon) = duplex();
    let link = Mutex::new(Some(link));
    let (host, connector) = MockHost::new(SENSE_TOKEN, Limits::default(), true);
    let up = Arc::new(AtomicBool::new(false));
    let answers = Arc::clone(&up);
    let sense = A2ASense::start(
        cfg,
        SENSE_TOKEN,
        A2AIdentity::generate().unwrap(),
        Arc::new(MemorySeenLedger::default()),
        None,
        Arc::new(move || match link.lock().unwrap().take() {
            Some(link) => Ok(link),
            None if answers.load(Ordering::SeqCst) => connector.connect(),
            None => Err(std::io::ErrorKind::ConnectionRefused.into()),
        }),
        Arc::new(NullSink),
    )
    .unwrap();
    let listen = sense.local_addr().unwrap();
    let ouro = || {
        let path = "/.well-known/agent-card.json";
        request(listen, "GET", path, "localhost", &[], "").json()["metadata"]["ouro"].take()
    };
    let gone = ouro();
    assert_eq!(gone["daemonAnswers"], false);
    assert_eq!(gone["daemonProgramGone"], true);
    assert_eq!(gone["daemonKilledBy"], "wdavdaemon");
    std::fs::write(exe("ouro-v2"), "").unwrap();
    let back = ouro();
    assert_eq!(back["daemonAnswers"], false);
    assert!(back.get("daemonProgramGone").is_none() && back.get("daemonKilledBy").is_none());

    // A later loss isn't blamed on who caused an earlier one, however quickly that was mended.
    std::fs::remove_file(exe("ouro-v2")).unwrap();
    assert_eq!(ouro()["daemonKilledBy"], "wdavdaemon");
    std::fs::write(exe("ouro-v2"), "").unwrap();
    up.store(true, Ordering::SeqCst);
    drop(daemon);
    assert!(sense.client().wait_connected(crate::patience::PATIENCE));
    assert_eq!(ouro()["daemonAnswers"], true);
    std::fs::write(dir.path().join("launchd.log"), "").unwrap();
    std::fs::remove_file(exe("ouro-v2")).unwrap();
    up.store(false, Ordering::SeqCst);
    host.drop_connection();
    let until = Instant::now() + crate::patience::PATIENCE;
    let later = loop {
        let card = ouro();
        if card["daemonAnswers"] == false || Instant::now() > until {
            break card;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(later["daemonProgramGone"], true);
    assert!(later.get("daemonKilledBy").is_none(), "{later}");
    sense.stop();
}

#[test]
fn the_rate_limit_counts_refused_peers_but_never_blocks_a_local_health_check() {
    let rig = start(1, None);
    assert_eq!(
        post(&rig, "/a2a", "{not json"),
        400,
        "the one request this window"
    );
    assert_eq!(post(&rig, "/a2a", "{not json"), 429);
    let local = rig.listen.to_string();
    assert_eq!(
        request(
            rig.listen,
            "GET",
            "/.well-known/agent-card.json",
            &local,
            &[],
            ""
        )
        .status,
        429,
        "the rate limit still covers everything else"
    );
    for _ in 0..3 {
        let answer = health(&rig);
        assert_eq!(answer.status, 200, "{}", answer.body);
        let last = &answer.json()["last_rejection"];
        assert_eq!(last["status"], 429);
        assert_eq!(last["reason"], "rate_limited");
    }
    // A caller that is not local is held to the limit too, before it is refused.
    let remote = request(rig.listen, "GET", "/health", "agent.example.test", &[], "");
    assert_eq!(remote.status, 429);
    rig.sense.stop();
}
