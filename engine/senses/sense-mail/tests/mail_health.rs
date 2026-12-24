//! sense-mail's `GET /health` (`--health-listen`), over loopback HTTP: it binds and answers
//! this machine only, reports the link to the daemon, sends and mailbox reads failing in a
//! row and when mail last arrived, and never a token, an address or an error's text.

use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{
    Frame, Limits, NullSink, OutboundKind, OutboundParams, RpcError, code, method, now_ms,
};
use sense_mail::adapters::{MailAdapter, MailOutboundRequest, MailPoll, MailPollItem};
use sense_mail::contract::{
    MailAuthenticationState, MailAuthenticationSummary, MailAutonomyPolicy, MailAutonomyRateLimit,
    MailCompartmentKind, MailPlacement, MailSenderPolicyAction, MailSenderPolicyMatch,
    MailSenderPolicyRecord, PrivateMailEnvelope, ResolvedMailAddress, SenderPolicyMatchKind,
};
use sense_mail::{HealthServer, MailHealthReport, MailSense, MailSenseConfig};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAILBOX: &str = "assistant@ouro.bot";
const FRIEND: &str = "friend@example.com";
const SENSE_TOKEN: &str = "sense-token-SECRET-mail-0451";
const API_TOKEN: &str = "work-substrate-api-token-SECRET-0451";

/// A mail service that fails reads or sends on demand, with the API token in its errors the
/// way a careless HTTP client would put it.
#[derive(Default)]
struct FlakyMail {
    inbox: Mutex<Vec<MailPollItem>>,
    fail_reads: AtomicBool,
    fail_sends: AtomicBool,
}

impl MailAdapter for FlakyMail {
    fn name(&self) -> &'static str {
        "flaky"
    }

    fn poll_inbound(&self) -> Result<MailPoll, RpcError> {
        if self.fail_reads.load(Ordering::SeqCst) {
            return Err(RpcError::new(
                code::RETRYABLE,
                format!("GET /mail?token={API_TOKEN} answered 401 (Bearer {API_TOKEN})"),
            ));
        }
        Ok(MailPoll {
            messages: self.inbox.lock().unwrap().clone(),
            sender_policies: vec![MailSenderPolicyRecord {
                schema_version: 1,
                policy_id: "allow-friend".into(),
                agent_id: "assistant".into(),
                scope: "native".into(),
                matcher: MailSenderPolicyMatch {
                    kind: SenderPolicyMatchKind::Email,
                    value: FRIEND.into(),
                },
                action: MailSenderPolicyAction::Allow,
                reason: "known".into(),
                created_at: "2026-12-08T00:00:00Z".into(),
            }],
        })
    }

    fn send_outbound(&self, req: &MailOutboundRequest) -> Result<String, RpcError> {
        if self.fail_sends.load(Ordering::SeqCst) {
            return Err(RpcError::new(
                code::RETRYABLE,
                format!("send to {} failed: Bearer {API_TOKEN} expired", req.to[0]),
            ));
        }
        Ok(format!("sent:{}", req.idempotency_key))
    }
}

fn mail_from_friend(id: &str) -> MailPollItem {
    MailPollItem {
        message_id: id.into(),
        sender: FRIEND.into(),
        recipient: MAILBOX.into(),
        received_at_ms: 1_700_000_000_000,
        raw_size: 400,
        authentication: Some(MailAuthenticationSummary {
            spf: MailAuthenticationState::Pass,
            dkim: MailAuthenticationState::Pass,
            dmarc: MailAuthenticationState::Pass,
            arc: MailAuthenticationState::None,
        }),
        encrypted: None,
        plaintext: Some(PrivateMailEnvelope {
            message_id: Some(format!("<{id}@example.com>")),
            in_reply_to: None,
            references: None,
            from: vec![FRIEND.into()],
            to: vec![MAILBOX.into()],
            cc: vec![],
            subject: "Private subject line".into(),
            date: None,
            text: "Private body text".into(),
            html: None,
            snippet: "Private body text".into(),
            attachments: vec![],
            untrusted_content_warning: "untrusted".into(),
        }),
    }
}

fn config() -> MailSenseConfig {
    MailSenseConfig {
        resolved_mailbox: ResolvedMailAddress {
            address: MAILBOX.into(),
            agent_id: "assistant".into(),
            mailbox_id: "mb-1".into(),
            compartment_kind: MailCompartmentKind::Native,
            compartment_id: "native".into(),
            key_id: "k1".into(),
            public_key_pem: String::new(),
            default_placement: MailPlacement::Screener,
            source: None,
        },
        private_keys: BTreeMap::new(),
        autonomy_policy: Some(MailAutonomyPolicy {
            schema_version: 1,
            policy_id: "auto".into(),
            agent_id: "assistant".into(),
            mailbox_address: MAILBOX.into(),
            enabled: true,
            kill_switch: false,
            allowed_recipients: vec![FRIEND.into()],
            allowed_domains: vec![],
            max_recipients_per_message: 1,
            rate_limit: MailAutonomyRateLimit {
                max_sends: 50,
                window_ms: 60_000,
            },
        }),
        poll_interval: Duration::ZERO,
        embedded_smtp_enabled: false,
        threads_file: None,
    }
}

struct Rig {
    host: MockHost,
    sense: MailSense,
    mail: Arc<FlakyMail>,
    server: HealthServer,
}

/// A running sense serving `/health` on a free loopback port. `connects` false starts it with
/// a token the daemon refuses, so its link never comes up.
fn start(connects: bool) -> Rig {
    let (host, connector) = MockHost::new(SENSE_TOKEN, Limits::default(), true);
    let mail = Arc::new(FlakyMail::default());
    let token = if connects {
        SENSE_TOKEN
    } else {
        "a-token-the-daemon-refuses"
    };
    let sense = MailSense::start(
        config(),
        token,
        Arc::new(connector),
        mail.clone(),
        Arc::new(NullSink),
    )
    .unwrap();
    if connects {
        assert!(sense.client().wait_connected(Duration::from_secs(3)));
    }
    let server = sense.serve_health("127.0.0.1:0").unwrap();
    Rig {
        host,
        sense,
        mail,
        server,
    }
}

impl Rig {
    fn addr(&self) -> SocketAddr {
        self.server.local_addr()
    }

    fn health(&self) -> Answer {
        request(
            self.addr(),
            &format!("GET /health HTTP/1.1\r\nHost: {}\r\n", self.addr()),
        )
    }

    /// Asks the sense to email `to` and returns whether it reported the send done.
    fn reply(&self, id: u64, to: &str) -> bool {
        let out = OutboundParams {
            meta: self.host.meta(),
            idempotency_key: format!("mail-out-{id}"),
            transport: "mail".into(),
            conversation_id: to.into(),
            thread_id: None,
            in_reply_to: None,
            kind: OutboundKind::Message,
            stream_id: None,
            text: "Seven works.".into(),
            composed_ui: None,
            attachments: vec![],
        };
        assert!(self.host.push(method::OUTBOUND, &out, Some(id)));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline
                .checked_duration_since(Instant::now())
                .expect("no response to the outbound");
            match self.host.recv(left) {
                Some(Frame::Response { id: got, outcome }) if got == id => return outcome.is_ok(),
                Some(_) => {}
                None => panic!("no response to the outbound"),
            }
        }
    }

    fn stop(self) {
        self.server.stop();
        self.sense.stop();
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

/// Sends `head` (a request line and header lines, without the blank line) over a fresh socket.
fn request(addr: SocketAddr, head: &str) -> Answer {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(format!("{head}\r\n").as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    Answer {
        status: head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        head: head.to_ascii_lowercase(),
        body: body.to_string(),
    }
}

fn assert_no_secrets(text: &str) {
    for secret in [
        SENSE_TOKEN,
        API_TOKEN,
        "Bearer",
        FRIEND,
        "Private subject",
        "Private body",
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

#[test]
fn a_local_health_check_reports_the_link_reads_and_arrivals_and_no_secrets() {
    let rig = start(true);
    let fresh = rig.health();
    assert_eq!(fresh.status, 200, "{}", fresh.body);
    assert!(
        fresh.head.contains("cache-control: no-store"),
        "{}",
        fresh.head
    );
    assert!(
        fresh.head.contains("content-type: application/json"),
        "{}",
        fresh.head
    );
    assert_eq!(
        fresh.json(),
        json!({
            "ok": true,
            "connected": true,
            "consecutive_send_failures": 0,
            "last_success_ms": null,
            "last_failure_ms": null,
            "last_poll_ms": null,
            "last_inbound_ms": null,
            "poll_errors": 0,
            "consecutive_poll_failures": 0,
        })
    );

    let before = now_ms();
    rig.mail.inbox.lock().unwrap().push(mail_from_friend("m1"));
    assert_eq!(rig.sense.poll_now().unwrap(), 1);
    assert!(
        rig.host
            .recv_method(method::INBOUND, Duration::from_secs(3))
            .is_some()
    );
    let answer = rig.health();
    let report = answer.json();
    assert!(report["last_poll_ms"].as_u64().unwrap() >= before);
    assert!(report["last_inbound_ms"].as_u64().unwrap() >= before);
    let served: MailHealthReport = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(rig.sense.health(), served);
    assert_no_secrets(&answer.body);
    rig.stop();
}

#[test]
fn failing_reads_or_sends_in_a_row_turn_health_503_without_their_error_text() {
    let rig = start(true);
    rig.mail.fail_reads.store(true, Ordering::SeqCst);
    assert!(rig.sense.poll_now().is_err());
    assert_eq!(rig.health().status, 200, "one failed read is a blip");
    assert!(rig.sense.poll_now().is_err());
    let deaf = rig.health();
    assert_eq!(deaf.status, 503, "{}", deaf.body);
    let report = deaf.json();
    assert_eq!(report["ok"], false);
    assert_eq!(report["connected"], true);
    assert_eq!(report["poll_errors"], 2);
    assert_eq!(report["consecutive_poll_failures"], 2);
    assert_no_secrets(&deaf.body);

    rig.mail.fail_reads.store(false, Ordering::SeqCst);
    assert_eq!(rig.sense.poll_now().unwrap(), 0);
    let reading = rig.health().json();
    assert_eq!(reading["ok"], true);
    assert_eq!(reading["consecutive_poll_failures"], 0);
    assert_eq!(reading["poll_errors"], 2, "the total since start stays");

    rig.mail.fail_sends.store(true, Ordering::SeqCst);
    assert!(!rig.reply(1, FRIEND));
    assert!(!rig.reply(2, FRIEND));
    let mute = rig.health();
    assert_eq!(mute.status, 503, "{}", mute.body);
    let report = mute.json();
    assert_eq!(report["consecutive_send_failures"], 2);
    assert!(report["last_failure_ms"].as_u64().is_some());
    assert_no_secrets(&mute.body);

    // A send the autonomy policy holds back is the policy working, not a failure.
    rig.mail.fail_sends.store(false, Ordering::SeqCst);
    assert!(!rig.reply(3, "stranger@example.net"));
    assert_eq!(rig.health().json()["consecutive_send_failures"], 2);

    assert!(rig.reply(4, FRIEND));
    let sent = rig.health();
    assert_eq!(sent.status, 200, "{}", sent.body);
    let report = sent.json();
    assert_eq!(report["consecutive_send_failures"], 0);
    assert!(report["last_success_ms"].as_u64().is_some());
    rig.stop();
}

#[test]
fn health_answers_this_machine_only_and_only_get_health() {
    let rig = start(true);
    let local = rig.addr().to_string();
    for extra in [
        "X-Forwarded-For: 203.0.113.9",
        "Forwarded: for=203.0.113.9",
        "X-Forwarded-Host: mail.example.test",
        "X-Forwarded-Proto: https",
        "X-Real-IP: 203.0.113.9",
        "CF-Connecting-IP: 203.0.113.9",
        "True-Client-IP: 203.0.113.9",
        "Origin: https://evil.example.test",
        "Origin: null",
    ] {
        let answer = request(
            rig.addr(),
            &format!("GET /health HTTP/1.1\r\nHost: {local}\r\n{extra}\r\n"),
        );
        assert_eq!(answer.status, 403, "{extra}: {}", answer.body);
        assert_eq!(
            answer.json(),
            json!({"ok": false, "problem": "GET /health answers loopback callers only"})
        );
    }
    let foreign = request(
        rig.addr(),
        "GET /health HTTP/1.1\r\nHost: mail.example.test\r\n",
    );
    assert_eq!(foreign.status, 403);

    let local_names = request(
        rig.addr(),
        "GET /health?probe=1 HTTP/1.1\r\nHost: localhost\r\nOrigin: http://127.0.0.1:9\r\n",
    );
    assert_eq!(local_names.status, 200, "{}", local_names.body);

    let post = request(
        rig.addr(),
        &format!("POST /health HTTP/1.1\r\nHost: {local}\r\n"),
    );
    assert_eq!(post.status, 405);
    assert!(post.head.contains("allow: get"), "{}", post.head);
    let elsewhere = request(
        rig.addr(),
        &format!("GET /status HTTP/1.1\r\nHost: {local}\r\n"),
    );
    assert_eq!(elsewhere.status, 404);
    assert_eq!(request(rig.addr(), "BLAH\r\n").status, 400);
    rig.stop();
}

#[test]
fn a_sense_cut_off_from_the_daemon_answers_503() {
    let rig = start(false);
    let answer = rig.health();
    assert_eq!(answer.status, 503, "{}", answer.body);
    assert_eq!(answer.json()["connected"], false);
    assert_eq!(answer.json()["ok"], false);
    rig.stop();
}

#[test]
fn a_health_address_off_this_machine_is_refused_before_the_sense_starts() {
    let rig = start(true);
    for listen in ["0.0.0.0:0", "[::]:0", "192.0.2.1:18795"] {
        let err = rig.sense.serve_health(listen).err().unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{listen}");
        assert!(err.to_string().contains("is not loopback"), "{err}");
    }
    rig.stop();

    // The binary refuses it first, before it reads a token or reaches the daemon.
    let out = Command::new(env!("CARGO_BIN_EXE_sense-mail"))
        .args(["--health-listen", "0.0.0.0:18795", "--stdio"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--health-listen `0.0.0.0:18795` is not loopback"),
        "{stderr}"
    );
    assert!(stderr.contains("[--health-listen <addr:port>]"), "{stderr}");
}

#[test]
fn a_stopped_health_server_frees_its_port() {
    let rig = start(true);
    let addr = rig.addr();
    assert_eq!(rig.health().status, 200);
    rig.stop();
    let deadline = Instant::now() + Duration::from_secs(3);
    while TcpStream::connect(addr).is_ok() {
        assert!(Instant::now() < deadline, "{addr} still answers after stop");
        std::thread::sleep(Duration::from_millis(20));
    }
}
