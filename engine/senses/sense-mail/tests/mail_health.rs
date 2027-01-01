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
use std::io::{self, BufRead, BufReader, Read, Write};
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

    #[track_caller]
    fn health(&self) -> Answer {
        request(
            self.addr(),
            "GET /health",
            &format!("GET /health HTTP/1.1\r\nHost: {}\r\n", self.addr()),
        )
    }

    /// Asks the sense to email `to` and returns whether it reported the send done.
    fn reply(&self, id: u64, to: &str) -> bool {
        self.send(id, to, &format!("mail-out-{id}"))
    }

    fn send(&self, id: u64, to: &str, key: &str) -> bool {
        let out = OutboundParams {
            meta: self.host.meta(),
            idempotency_key: key.into(),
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
    case: &'static str,
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("{}: invalid JSON", self.case))
    }

    #[track_caller]
    fn assert_json(&self, expected: Value) {
        assert!(self.json() == expected, "{}: unexpected report", self.case);
    }
}

/// Keep the case name independent of the request: even the first line can contain secrets.
#[track_caller]
fn request(addr: SocketAddr, case: &'static str, head: &str) -> Answer {
    let send = || -> io::Result<TcpStream> {
        let timeout = Duration::from_secs(5);
        let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.write_all(format!("{head}\r\n").as_bytes())?;
        Ok(stream)
    };
    let stream = match send() {
        Ok(stream) => stream,
        Err(e) => panic!("{case}: sending request: {:?}", e.kind()),
    };
    match read_answer(stream, case) {
        Ok(answer) => answer,
        Err(why) => panic!("{why}"),
    }
}

fn response_fields(head: &str) -> Result<(u16, usize), &'static str> {
    let mut lines = head.split("\r\n");
    if lines
        .clone()
        .any(|line| line.bytes().any(|b| b.is_ascii_control() && b != b'\t'))
    {
        return Err("invalid control character");
    }
    let status = lines
        .next()
        .and_then(|line| line.strip_prefix("HTTP/1.1 "))
        .and_then(|rest| rest.split_once(' '))
        .filter(|(code, _)| code.len() == 3)
        .and_then(|(code, _)| code.parse::<u16>().ok())
        .filter(|code| (100..=599).contains(code))
        .ok_or("invalid status line")?;
    let mut length = None;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or("malformed header")?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err("malformed header name");
        }
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err("unexpected transfer encoding");
        }
        if name.eq_ignore_ascii_case("content-length") {
            let digits = value.trim_matches([' ', '\t']);
            if length.is_some() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err("duplicate or invalid length");
            }
            length = Some(digits.parse().map_err(|_| "invalid length")?);
        }
    }
    Ok((status, length.ok_or("missing length")?))
}

fn read_answer(input: impl Read, case: &'static str) -> Result<Answer, String> {
    // For #3669 (2026-12-25) reuse sense-mail's MAX_HEAD_BYTES and the daemon's
    // MAX_HEALTH_BODY_BYTES as generous bounds on malformed fixture replies.
    const MAX_HEAD: u64 = 8 * 1024;
    const MAX_BODY: usize = 64 * 1024;
    let mut reader = BufReader::new(input).take(MAX_HEAD);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        let why = match reader.read_line(&mut head) {
            Ok(0) if reader.limit() == 0 => "oversized head".to_string(),
            Ok(0) => "UnexpectedEof".to_string(),
            Err(e) => format!("{:?}", e.kind()),
            Ok(_) => continue,
        };
        let read = MAX_HEAD - reader.limit();
        return Err(format!("{case}: head: {why} after {read} bytes"));
    }
    let fields = head.strip_suffix("\r\n\r\n").unwrap();
    let (status, length) = response_fields(fields)
        .map_err(|why| format!("{case}: {why} after {} head bytes", head.len()))?;
    if length > MAX_BODY {
        return Err(format!("{case}: oversized body ({length} bytes)"));
    }
    // Keep the buffered body bytes and stop at the declared length, not socket close.
    reader.set_limit(length as u64);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).map_err(|e| {
        let read = length as u64 - reader.limit();
        format!(
            "{case}: body: {:?} after {read} of {length} bytes",
            e.kind()
        )
    })?;
    Ok(Answer {
        case,
        status,
        head: fields.to_ascii_lowercase(),
        body: String::from_utf8(body)
            .map_err(|_| format!("{case}: invalid UTF-8 body ({length} bytes)"))?,
    })
}

struct Reset;

impl Read for Reset {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::ConnectionReset, API_TOKEN))
    }
}

#[test]
fn a_complete_health_reply_needs_no_clean_close() {
    let wire = b"HTTP/1.1 503 Unavailable\r\nContent-Length: 3\r\nConnection: close\r\n\r\n{}\n";
    for split in 0..=wire.len() {
        let input = wire[..split].chain(&wire[split..]).chain(Reset);
        let answer = read_answer(input, "GET /health").unwrap();
        assert_eq!(answer.status, 503);
        assert!(answer.body == "{}\n");
    }
    let empty = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
    let answer = read_answer(empty.as_slice().chain(Reset), "GET /health").unwrap();
    assert!(answer.body.is_empty());
}

#[test]
fn a_short_health_reply_fails_even_when_the_json_is_complete() {
    let head = format!("HTTP/1.1 200 OK\r\nPrivate: {API_TOKEN}\r\nContent-Length: 3\r\n\r\n");
    let partial = &head[..head.len() - 1];
    let short = format!("{head}{{}}");
    let case = "GET /health (local origin)";
    for (sent, phase, progress) in [
        ("", "head", "0".to_string()),
        (partial, "head", partial.len().to_string()),
        (short.as_str(), "body", "2 of 3".to_string()),
    ] {
        let bytes = sent.as_bytes();
        for (result, kind) in [
            (read_answer(bytes, case), "UnexpectedEof"),
            (read_answer(bytes.chain(Reset), case), "ConnectionReset"),
        ] {
            let why = result.err().expect("accepted a partial reply");
            assert!(
                why == format!("{case}: {phase}: {kind} after {progress} bytes"),
                "expected safe {phase} progress for {kind}"
            );
        }
    }
}

#[test]
fn malformed_health_replies_are_not_accepted() {
    for head in [
        "bad 200 OK\r\nContent-Length: 0",
        "HTTP/1.1 200 OK",
        "HTTP/1.1 200 OK\r\nContent-Length: +0",
        "HTTP/1.1 200 OK\r\nContent-Length: ",
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\ncontent-length: 1",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 0",
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nbroken",
        "HTTP/1.1 200 OK\r\nContent-Length : 0",
        "HTTP/1.1 200 OK\nContent-Length: 1\r\nContent-Length: 0",
    ] {
        let wire = format!("{head}\r\n\r\n");
        assert!(read_answer(wire.as_bytes(), "GET /health").is_err());
    }
    let huge = b"HTTP/1.1 200 OK\r\nContent-Length: 65537\r\n\r\n";
    let invalid = b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n\xff";
    assert!(read_answer(invalid.as_slice(), "GET /health").is_err());
    let body = read_answer(huge.as_slice(), "GET /health");
    let head = read_answer(io::repeat(b'x').take(8193), "GET /health");
    assert!(body.is_err_and(|e| e.contains("oversized body")));
    assert!(head.is_err_and(|e| e.contains("oversized head")));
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
        assert!(!text.contains(secret), "GET /health exposed private data");
    }
}

#[test]
fn a_local_health_check_reports_the_link_reads_and_arrivals_and_no_secrets() {
    let rig = start(true);
    let fresh = rig.health();
    assert_eq!(fresh.status, 200, "GET /health at startup");
    assert!(
        fresh.head.contains("cache-control: no-store"),
        "GET /health must not be cached"
    );
    assert!(
        fresh.head.contains("content-type: application/json"),
        "GET /health must declare JSON"
    );
    fresh.assert_json(json!({
        "ok": true,
        "connected": true,
        "consecutive_send_failures": 0,
        "last_success_ms": null,
        "last_failure_ms": null,
        "last_poll_ms": null,
        "last_inbound_ms": null,
        "poll_errors": 0,
        "consecutive_poll_failures": 0,
    }));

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
    let served: MailHealthReport = serde_json::from_str(&answer.body)
        .unwrap_or_else(|_| panic!("GET /health: invalid mail report"));
    assert!(
        rig.sense.health() == served,
        "GET /health: report differs from the sense"
    );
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
    assert_eq!(deaf.status, 503, "GET /health after failed reads");
    let report = deaf.json();
    assert!(report["ok"] == false);
    assert!(report["connected"] == true);
    assert!(report["poll_errors"] == 2);
    assert!(report["consecutive_poll_failures"] == 2);
    assert_no_secrets(&deaf.body);

    rig.mail.fail_reads.store(false, Ordering::SeqCst);
    assert_eq!(rig.sense.poll_now().unwrap(), 0);
    let reading = rig.health().json();
    assert!(reading["ok"] == true);
    assert!(reading["consecutive_poll_failures"] == 0);
    assert!(reading["poll_errors"] == 2, "the total since start stays");

    rig.mail.fail_sends.store(true, Ordering::SeqCst);
    assert!(!rig.reply(1, FRIEND));
    assert!(!rig.reply(2, FRIEND));
    let mute = rig.health();
    assert_eq!(mute.status, 503, "GET /health after failed sends");
    let report = mute.json();
    assert!(report["consecutive_send_failures"] == 2);
    assert!(report["last_failure_ms"].as_u64().is_some());
    assert_no_secrets(&mute.body);

    // A send the autonomy policy holds back is the policy working, not a failure.
    rig.mail.fail_sends.store(false, Ordering::SeqCst);
    assert!(!rig.reply(3, "stranger@example.net"));
    assert!(rig.health().json()["consecutive_send_failures"] == 2);

    assert!(rig.reply(4, FRIEND));
    let sent = rig.health();
    assert_eq!(sent.status, 200, "GET /health after a successful send");
    let report = sent.json();
    assert!(report["consecutive_send_failures"] == 0);
    assert!(report["last_success_ms"].as_u64().is_some());
    rig.stop();
}

/// A paused agent still answers whoever mails it, and mail it starts itself waits.
#[test]
fn a_paused_agent_answers_mail_and_starts_none() {
    let rig = start(true);
    let paused = json!({"paused": true});
    assert!(rig.host.push(method::PAUSE, &paused, None));
    assert!(!rig.send(1, FRIEND, "tool:send_message:1"));
    assert!(rig.send(2, FRIEND, "out:mail:mail:question:1"));
    rig.stop();
}

#[test]
fn health_answers_this_machine_only_and_only_get_health() {
    let rig = start(true);
    let local = rig.addr().to_string();
    for (case, extra) in [
        (
            "GET /health (forwarded client)",
            "X-Forwarded-For: 203.0.113.9",
        ),
        ("GET /health (forwarded)", "Forwarded: for=203.0.113.9"),
        (
            "GET /health (forwarded host)",
            "X-Forwarded-Host: mail.example.test",
        ),
        ("GET /health (forwarded scheme)", "X-Forwarded-Proto: https"),
        ("GET /health (real IP)", "X-Real-IP: 203.0.113.9"),
        ("GET /health (CDN client)", "CF-Connecting-IP: 203.0.113.9"),
        ("GET /health (true client)", "True-Client-IP: 203.0.113.9"),
        (
            "GET /health (foreign origin)",
            "Origin: https://evil.example.test",
        ),
        ("GET /health (null origin)", "Origin: null"),
    ] {
        let answer = request(
            rig.addr(),
            case,
            &format!("GET /health HTTP/1.1\r\nHost: {local}\r\n{extra}\r\n"),
        );
        assert_eq!(answer.status, 403, "{case}");
        answer.assert_json(
            json!({"ok": false, "problem": "GET /health answers loopback callers only"}),
        );
    }
    let foreign = request(
        rig.addr(),
        "GET /health (foreign host)",
        "GET /health HTTP/1.1\r\nHost: mail.example.test\r\n",
    );
    assert_eq!(foreign.status, 403);

    let local_names = request(
        rig.addr(),
        "GET /health (local origin)",
        "GET /health?probe=1 HTTP/1.1\r\nHost: localhost\r\nOrigin: http://127.0.0.1:9\r\n",
    );
    assert_eq!(local_names.status, 200, "GET /health (local origin)");

    let post = request(
        rig.addr(),
        "POST /health",
        &format!("POST /health HTTP/1.1\r\nHost: {local}\r\n"),
    );
    assert_eq!(post.status, 405);
    assert!(
        post.head.contains("allow: get"),
        "POST /health must advertise GET"
    );
    let elsewhere = request(
        rig.addr(),
        "GET (other route)",
        &format!("GET /status HTTP/1.1\r\nHost: {local}\r\n"),
    );
    assert_eq!(elsewhere.status, 404);
    assert_eq!(
        request(rig.addr(), "malformed request", "BLAH\r\n").status,
        400
    );
    rig.stop();
}

#[test]
fn a_sense_cut_off_from_the_daemon_answers_503() {
    let rig = start(false);
    let answer = rig.health();
    assert_eq!(answer.status, 503, "GET /health while disconnected");
    assert!(answer.json()["connected"] == false);
    assert!(answer.json()["ok"] == false);
    rig.stop();
}

#[test]
fn a_health_address_off_this_machine_is_refused_before_the_sense_starts() {
    let rig = start(true);
    for listen in ["0.0.0.0:0", "[::]:0", "192.0.2.1:18795"] {
        let err = rig.sense.serve_health(listen).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("is not loopback"));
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
        "missing loopback refusal"
    );
    assert!(stderr.contains("[--health-listen <addr:port>]"));
}

#[test]
fn a_stopped_health_server_frees_its_port() {
    let rig = start(true);
    let addr = rig.addr();
    assert_eq!(rig.health().status, 200);
    rig.stop();
    let deadline = Instant::now() + Duration::from_secs(3);
    while TcpStream::connect(addr).is_ok() {
        assert!(
            Instant::now() < deadline,
            "health port still answers after stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Sends all of `request`, then reads to the end of the reply. A connection that is reset instead
/// of ended is an error.
fn send_then_read(addr: SocketAddr, request: &[u8]) -> io::Result<String> {
    let mut caller = TcpStream::connect(addr)?;
    caller.set_read_timeout(Some(Duration::from_secs(30)))?;
    caller.write_all(request)?;
    let mut reply = String::new();
    caller.read_to_string(&mut reply)?;
    Ok(reply)
}

#[test]
fn a_caller_refused_while_still_sending_reads_the_refusal_and_then_the_end() {
    let rig = start(true);
    let sent = "x".repeat(8 * 1024 * 1024);
    for (request, status, why) in [
        (
            format!("GET /health HTTP/1.1\r\nX-Long: {sent}"),
            "400 Bad Request",
            "bad request",
        ),
        (
            format!(
                "POST /health HTTP/1.1\r\nContent-Length: {}\r\n\r\n{sent}",
                sent.len()
            ),
            "405 Method Not Allowed",
            "use GET",
        ),
    ] {
        let reply = send_then_read(rig.addr(), request.as_bytes())
            .unwrap_or_else(|e| panic!("{status}: {e}"));
        assert!(
            reply.starts_with(&format!("HTTP/1.1 {status}\r\n")),
            "{reply}"
        );
        assert!(
            reply.ends_with(&format!(r#""problem":"{why}"}}"#)),
            "{reply}"
        );
    }
    rig.stop();
}

#[test]
fn a_caller_past_the_connection_limit_reads_why_and_then_the_end() {
    let rig = start(true);
    let _served: Vec<_> = (0..16)
        .map(|_| TcpStream::connect(rig.addr()).unwrap())
        .collect();
    let request = format!(
        "GET /health HTTP/1.1\r\nX-Long: {}",
        "x".repeat(8 * 1024 * 1024)
    );
    let reply = send_then_read(rig.addr(), request.as_bytes()).unwrap();
    assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
    assert!(
        reply.ends_with(r#""problem":"too many callers at once; ask again"}"#),
        "{reply}"
    );
    rig.stop();
}
