use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::testing::{MockHost, PATIENCE};
use ouro_sense_sdk::{
    Frame, Limits, MemorySink, NullSink, OutboundKind, OutboundParams, RpcError, code, method,
};
use rsa::pkcs8::DecodePublicKey;
use sense_mail::adapters::{
    HeyAdapter, ImapAdapter, ImapConfig, ImapStream, MailAdapter, MailOutboundRequest, MailPoll,
    WorkSubstrateAdapter, WorkSubstrateConfig,
};
use sense_mail::contract::{
    EncryptedPayload, EnvelopeAlgorithm, InboundMailInput, InboundMailOutcome,
    MailAuthenticationState, MailAuthenticationSummary, MailAutonomyDecisionCode,
    MailAutonomyPolicy, MailAutonomyRateLimit, MailCompartmentKind, MailConfigError, MailPlacement,
    MailSenderPolicyAction, MailSenderPolicyMatch, MailSenderPolicyRecord, PrivateMailEnvelope,
    ResolvedMailAddress, SenderPolicyMatchKind, evaluate_autonomy_policy, evaluate_inbound_mail,
    normalize_mail_address, reject_embedded_smtp,
};
use sense_mail::crypto::{
    CryptoError, decrypt_mail_payload, encrypt_for_mail_key, generate_rsa_keypair,
};
use sense_mail::{MailSense, MailSenseConfig};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{self, Cursor, Read, Write};
use std::sync::Arc;
use std::time::Duration;

fn sample_mailbox(key_id: &str, pub_pem: &str) -> ResolvedMailAddress {
    ResolvedMailAddress {
        address: "assistant@ouro.bot".into(),
        agent_id: "assistant".into(),
        mailbox_id: "mb-1".into(),
        compartment_kind: MailCompartmentKind::Native,
        compartment_id: "native".into(),
        key_id: key_id.into(),
        public_key_pem: pub_pem.into(),
        default_placement: MailPlacement::Screener,
        source: None,
    }
}

#[test]
fn rsa_oaep_sha256_roundtrip_and_pkcs1_v15_rejection() {
    let (key_id, pub_pem, priv_pem) = generate_rsa_keypair("assistant").unwrap();
    let sealed = encrypt_for_mail_key(b"hello secret mail", &pub_pem, &key_id).unwrap();
    let plain = decrypt_mail_payload(&sealed, &priv_pem).unwrap();
    assert_eq!(plain, b"hello secret mail");

    // Tampered ciphertext must fail authentication.
    let mut tampered = sealed.clone();
    tampered.ciphertext = STANDARD.encode(b"tampered-ciphertext");
    assert_eq!(
        decrypt_mail_payload(&tampered, &priv_pem),
        Err(CryptoError::Authentication)
    );

    // PKCS#1 v1.5 wrapped key MUST be rejected (never silently accepted).
    let pub_key = rsa::PublicKey::from_public_key_pem(&pub_pem).unwrap();
    let pkcs1_wrapped = pub_key.pkcs1v15_encrypt(&[7u8; 32]).unwrap();
    let bad_pad = EncryptedPayload {
        algorithm: EnvelopeAlgorithm::RsaOaepSha256A256Gcm,
        key_id,
        wrapped_key: STANDARD.encode(pkcs1_wrapped),
        iv: sealed.iv,
        auth_tag: sealed.auth_tag,
        ciphertext: sealed.ciphertext,
    };
    assert!(matches!(
        decrypt_mail_payload(&bad_pad, &priv_pem),
        Err(CryptoError::Unwrap(_))
    ));
}

#[test]
fn auth_failure_quarantines_before_policy_or_body_parsing_and_screener_is_body_safe() {
    let (key_id, pub_pem, priv_pem) = generate_rsa_keypair("assistant").unwrap();
    let mailbox = sample_mailbox(&key_id, &pub_pem);
    let mut keys = BTreeMap::new();
    keys.insert(key_id.clone(), priv_pem);

    let allow_policy = MailSenderPolicyRecord {
        schema_version: 1,
        policy_id: "pol-allow".into(),
        agent_id: "assistant".into(),
        scope: "native".into(),
        matcher: MailSenderPolicyMatch {
            kind: SenderPolicyMatchKind::Email,
            value: "friend@example.com".into(),
        },
        action: MailSenderPolicyAction::Allow,
        reason: "trusted sender".into(),
        created_at: "2026-12-08T00:00:00Z".into(),
    };

    let bad_auth = MailAuthenticationSummary {
        spf: MailAuthenticationState::Fail,
        dkim: MailAuthenticationState::Fail,
        dmarc: MailAuthenticationState::Fail,
        arc: MailAuthenticationState::None,
    };
    // Even with an allow policy AND malformed encrypted payload, auth failure MUST win and
    // quarantine BEFORE decrypting or parsing the body!
    let malformed_enc = EncryptedPayload {
        algorithm: EnvelopeAlgorithm::RsaOaepSha256A256Gcm,
        key_id: "missing-key".into(),
        wrapped_key: "not-base64!!!".into(),
        iv: "bad".into(),
        auth_tag: "bad".into(),
        ciphertext: "bad".into(),
    };
    let res = evaluate_inbound_mail(&InboundMailInput {
        sender_policies: std::slice::from_ref(&allow_policy),
        resolved: &mailbox,
        sender: "friend@example.com",
        authentication: Some(&bad_auth),
        raw_size: 500,
        encrypted: Some(&malformed_enc),
        plaintext_fallback: None,
        private_keys: &keys,
    })
    .unwrap();
    assert!(matches!(
        res,
        InboundMailOutcome::QuarantinedBeforeParse {
            reason: "authentication_failed",
            ..
        }
    ));

    // Unknown sender enters Screener without decrypting or leaking body.
    let good_auth = MailAuthenticationSummary {
        spf: MailAuthenticationState::Pass,
        dkim: MailAuthenticationState::Pass,
        dmarc: MailAuthenticationState::Pass,
        arc: MailAuthenticationState::None,
    };
    let screener = evaluate_inbound_mail(&InboundMailInput {
        sender_policies: std::slice::from_ref(&allow_policy),
        resolved: &mailbox,
        sender: "stranger@example.org",
        authentication: Some(&good_auth),
        raw_size: 500,
        encrypted: Some(&malformed_enc),
        plaintext_fallback: None,
        private_keys: &keys,
    })
    .unwrap();
    assert!(matches!(
        screener,
        InboundMailOutcome::ScreenerCandidate {
            subject_redacted: true,
            ..
        }
    ));

    // Verified allowlisted sender decrypts cleanly and lands in Imbox.
    let env = PrivateMailEnvelope {
        message_id: Some("<m1@example.com>".into()),
        in_reply_to: None,
        references: None,
        from: vec!["friend@example.com".into()],
        to: vec!["assistant@ouro.bot".into()],
        cc: vec![],
        subject: "Dinner Friday".into(),
        date: None,
        text: "See you at 7!".into(),
        html: None,
        snippet: "See you at 7!".into(),
        attachments: vec![],
        untrusted_content_warning: "untrusted".into(),
    };
    let enc = encrypt_for_mail_key(&serde_json::to_vec(&env).unwrap(), &pub_pem, &key_id).unwrap();
    let imbox = evaluate_inbound_mail(&InboundMailInput {
        sender_policies: &[allow_policy],
        resolved: &mailbox,
        sender: "Friend <FRIEND@example.com>",
        authentication: Some(&good_auth),
        raw_size: 500,
        encrypted: Some(&enc),
        plaintext_fallback: None,
        private_keys: &keys,
    })
    .unwrap();
    match imbox {
        InboundMailOutcome::DeliveredToImbox { envelope, .. } => {
            assert_eq!(envelope.subject, "Dinner Friday");
            assert_eq!(envelope.text, "See you at 7!");
        }
        other => panic!("expected Imbox delivery, got {other:?}"),
    }

    assert_eq!(
        normalize_mail_address("Alice <ALICE@Example.COM>").unwrap(),
        "alice@example.com"
    );
    assert_eq!(
        reject_embedded_smtp(true),
        Err(MailConfigError::EmbeddedSmtpRemoved)
    );
}

#[test]
fn autonomy_policy_gate_and_hey_and_imap_adapters() {
    let policy = MailAutonomyPolicy {
        schema_version: 1,
        policy_id: "pol-auto".into(),
        agent_id: "assistant".into(),
        mailbox_address: "assistant@ouro.bot".into(),
        enabled: true,
        kill_switch: false,
        allowed_recipients: vec!["friend@example.com".into()],
        allowed_domains: vec!["trusted.example".into()],
        max_recipients_per_message: 2,
        rate_limit: MailAutonomyRateLimit {
            max_sends: 2,
            window_ms: 60_000,
        },
    };
    assert!(
        evaluate_autonomy_policy(
            &policy,
            "assistant",
            "assistant@ouro.bot",
            &["friend@example.com".into()],
            &[],
            100_000,
        )
        .allowed
    );
    assert_eq!(
        evaluate_autonomy_policy(
            &policy,
            "assistant",
            "assistant@ouro.bot",
            &["unknown@evil.invalid".into()],
            &[],
            100_000,
        )
        .code,
        MailAutonomyDecisionCode::RecipientNotAllowed
    );
    assert_eq!(
        evaluate_autonomy_policy(
            &policy,
            "assistant",
            "assistant@ouro.bot",
            &["friend@example.com".into()],
            &[90_000, 95_000],
            100_000,
        )
        .code,
        MailAutonomyDecisionCode::AutonomousRateLimit
    );

    // HEY structured JSON parsing.
    let hey_items = HeyAdapter::parse_hey_json(
        r#"[{"id":"42","from":"person@example.com","subject":"Hi","body":"Hello via HEY"}]"#,
        "human@hey.com",
    )
    .unwrap();
    assert_eq!(hey_items.len(), 1);
    assert_eq!(hey_items[0].message_id, "hey:42");
    assert_eq!(
        hey_items[0].plaintext.as_ref().unwrap().text,
        "Hello via HEY"
    );

    // Deterministic mock IMAP4rev1 session.
    struct MockImapStream {
        resp: Cursor<Vec<u8>>,
        written: Vec<u8>,
    }
    impl Read for MockImapStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.resp.read(buf)
        }
    }
    impl Write for MockImapStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let script = concat!(
        "* OK IMAP ready\r\n",
        "A1 OK logged in\r\n",
        "A2 OK selected\r\n",
        "* SEARCH 101\r\n",
        "A3 OK search done\r\n",
        "* 1 FETCH (BODY[] {68}\r\n",
        "From: bob@example.com\r\n",
        "To: assistant@ouro.bot\r\n",
        "Subject: Hi\r\n",
        "\r\n",
        "IMAP body\r\n",
        ")\r\n",
        "A4 OK fetch done\r\n",
        "A9 OK bye\r\n",
    )
    .as_bytes()
    .to_vec();
    let imap = ImapAdapter::new(
        ImapConfig {
            username: "u".into(),
            password: "p".into(),
            mailbox: "INBOX".into(),
            recipient_address: "assistant@ouro.bot".into(),
            max_fetch: 10,
        },
        Box::new(move || {
            Ok(Box::new(MockImapStream {
                resp: Cursor::new(script.clone()),
                written: Vec::new(),
            }) as Box<dyn ImapStream>)
        }),
    );
    let polled = imap.poll_inbound().unwrap().messages;
    assert_eq!(polled.len(), 1);
    assert_eq!(polled[0].sender, "bob@example.com");
    assert_eq!(polled[0].plaintext.as_ref().unwrap().text, "IMAP body");
}

#[test]
fn mail_sense_work_substrate_encrypted_roundtrip_to_mock_host() {
    let (key_id, pub_pem, priv_pem) = generate_rsa_keypair("assistant").unwrap();
    let env = PrivateMailEnvelope {
        message_id: Some("ws-1".into()),
        in_reply_to: None,
        references: None,
        from: vec!["friend@example.com".into()],
        to: vec!["assistant@ouro.bot".into()],
        cc: vec![],
        subject: "Encrypted Subject".into(),
        date: None,
        text: "Decrypted body text".into(),
        html: None,
        snippet: "Decrypted".into(),
        attachments: vec![],
        untrusted_content_warning: "untrusted".into(),
    };
    let enc = encrypt_for_mail_key(&serde_json::to_vec(&env).unwrap(), &pub_pem, &key_id).unwrap();

    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let body = json!({
        "messages": [{
            "messageId": "ws-1",
            "sender": "friend@example.com",
            "recipient": "assistant@ouro.bot",
            "receivedAtMs": 1700000000000u64,
            "rawSize": 400,
            "authentication": {"spf": "pass", "dkim": "pass", "dmarc": "pass", "arc": "none"},
            "encrypted": enc
        }],
        "senderPolicies": [{
            "schemaVersion": 1,
            "policyId": "pol-1",
            "agentId": "assistant",
            "scope": "native",
            "match": {"kind": "email", "value": "friend@example.com"},
            "action": "allow",
            "actor": {"kind": "agent", "agentId": "assistant"},
            "reason": "allow",
            "createdAt": "2026-12-08T00:00:00Z"
        }]
    })
    .to_string();
    let (path_tx, path_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok(req) = server.recv() {
            let _ = path_tx.send(req.url().to_string());
            let _ = req.respond(tiny_http::Response::from_string(body));
        }
    });

    let (host, connector) = MockHost::new("tok-mail", Limits::default(), true);
    let mut private_keys = BTreeMap::new();
    private_keys.insert(key_id.clone(), priv_pem);
    let cfg = MailSenseConfig {
        resolved_mailbox: sample_mailbox(&key_id, &pub_pem),
        private_keys,
        autonomy_policy: None,
        poll_interval: Duration::ZERO,
        embedded_smtp_enabled: false,
        threads_file: None,
    };
    let adapter = Arc::new(
        WorkSubstrateAdapter::new(WorkSubstrateConfig {
            base_url: format!("http://{addr}"),
            bearer_token: "substrate-tok".into(),
            agent_id: "assistant".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap(),
    );
    let sense = MailSense::start(
        cfg,
        "tok-mail",
        Arc::new(connector),
        adapter,
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(PATIENCE));
    assert_eq!(sense.poll_now().unwrap(), 1);
    // The mail worker's read door (ouro-work-substrate apps/mail-worker/src/control.ts).
    assert_eq!(path_rx.recv().unwrap(), "/v1/mail/assistant/messages");

    let frame = host
        .next_method(method::INBOUND)
        .expect("decrypted Imbox mail should reach host");
    let Frame::Request { params, .. } = frame else {
        panic!("expected request");
    };
    assert_eq!(params["transport"], "mail");
    assert_eq!(params["sender_external_id"], "friend@example.com");
    assert!(
        params["content_blocks"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Decrypted body text")
    );
    sense.stop();
}

#[test]
fn mail_sense_logs_why_a_read_failed() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    std::thread::spawn(move || {
        if let Ok(req) = server.recv() {
            let body = r#"{"ok":false,"error":"not   found"}"#;
            let _ = req.respond(tiny_http::Response::from_string(body).with_status_code(404));
        }
    });
    let (_host, connector) = MockHost::new("tok-mail", Limits::default(), true);
    let adapter = Arc::new(
        WorkSubstrateAdapter::new(WorkSubstrateConfig {
            base_url: format!("http://{addr}"),
            bearer_token: "substrate-tok".into(),
            agent_id: "assistant".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap(),
    );
    let cfg = MailSenseConfig {
        resolved_mailbox: sample_mailbox("k1", ""),
        private_keys: BTreeMap::new(),
        autonomy_policy: None,
        poll_interval: Duration::ZERO,
        embedded_smtp_enabled: false,
        threads_file: None,
    };
    let sink = Arc::new(MemorySink::default());
    let sense =
        MailSense::start(cfg, "tok-mail", Arc::new(connector), adapter, sink.clone()).unwrap();
    let err = sense.poll_now().unwrap_err();
    let reason =
        format!("work-substrate read http://{addr}/v1/mail/assistant/messages HTTP 404: not found");
    assert_eq!(err.message, reason);
    let failed = sink
        .events()
        .into_iter()
        .find(|e| e.name == "poll_failed")
        .unwrap();
    assert_eq!(failed.attrs["error"], reason);
    assert_eq!(failed.attrs["adapter"], "ouro-work-substrate");
    assert!(!format!("{:?}", sink.events()).contains("substrate-tok"));
    sense.stop();

    // Nothing listening: retryable, and the log names the door it could not reach.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let closed = near.local_addr().unwrap();
    let unreachable = WorkSubstrateAdapter::new(WorkSubstrateConfig {
        base_url: format!("http://{closed}"),
        bearer_token: "substrate-tok".into(),
        agent_id: "assistant".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(2),
    })
    .unwrap();
    let err = unreachable.poll_inbound().unwrap_err();
    assert_eq!(err.code, ouro_sense_sdk::code::RETRYABLE);
    assert!(err.message.starts_with(&format!(
        "work-substrate read http://{closed}/v1/mail/assistant/messages unreachable: "
    )));
}

#[test]
fn mail_sense_rejects_embedded_smtp_config_and_enforces_outbound_autonomy_gate() {
    use ouro_sense_sdk::{OutboundKind, OutboundParams};
    use sense_mail::adapters::{MailOutboundRequest, MailPoll};
    use sense_mail::contract::{MailAutonomyPolicy, MailAutonomyRateLimit};

    struct StaticAdapter;
    impl MailAdapter for StaticAdapter {
        fn name(&self) -> &'static str {
            "static"
        }
        fn poll_inbound(&self) -> Result<MailPoll, ouro_sense_sdk::RpcError> {
            Ok(MailPoll::default())
        }
        fn send_outbound(
            &self,
            req: &MailOutboundRequest,
        ) -> Result<String, ouro_sense_sdk::RpcError> {
            Ok(format!("sent:{}", req.idempotency_key))
        }
    }

    let (_, pub_pem, _) = generate_rsa_keypair("smtp-check").unwrap();
    let bad_cfg = MailSenseConfig {
        resolved_mailbox: sample_mailbox("k1", &pub_pem),
        private_keys: BTreeMap::new(),
        autonomy_policy: None,
        poll_interval: Duration::ZERO,
        embedded_smtp_enabled: true,
        threads_file: None,
    };
    assert_eq!(
        bad_cfg.validate(),
        Err(MailConfigError::EmbeddedSmtpRemoved)
    );

    // Outbound to non-allowlisted recipient is blocked with FORBIDDEN (requires CONFIRM_SEND).
    let (host, connector) = MockHost::new("tok-mail-2", Limits::default(), true);
    let cfg = MailSenseConfig {
        resolved_mailbox: sample_mailbox("k1", &pub_pem),
        private_keys: BTreeMap::new(),
        autonomy_policy: Some(MailAutonomyPolicy {
            schema_version: 1,
            policy_id: "p1".into(),
            agent_id: "assistant".into(),
            mailbox_address: "assistant@ouro.bot".into(),
            enabled: true,
            kill_switch: false,
            allowed_recipients: vec!["friend@example.com".into()],
            allowed_domains: vec![],
            max_recipients_per_message: 1,
            rate_limit: MailAutonomyRateLimit {
                max_sends: 5,
                window_ms: 60_000,
            },
        }),
        poll_interval: Duration::ZERO,
        embedded_smtp_enabled: false,
        threads_file: None,
    };
    let sense = MailSense::start(
        cfg,
        "tok-mail-2",
        Arc::new(connector),
        Arc::new(StaticAdapter),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(PATIENCE));

    let blocked = OutboundParams {
        asked_by: None,
        meta: host.meta(),
        idempotency_key: "m-out-blocked".into(),
        transport: "mail".into(),
        conversation_id: "stranger@untrusted.invalid".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Should require confirm".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &blocked, Some(90)));
    assert!(matches!(
        host.next(),
        Some(Frame::Response {
            id: 90,
            outcome: Err(_)
        })
    ));

    let allowed = OutboundParams {
        asked_by: None,
        meta: host.meta(),
        idempotency_key: "m-out-ok".into(),
        transport: "mail".into(),
        conversation_id: "friend@example.com".into(),
        thread_id: Some("Thread 1".into()),
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Hello allowed friend!".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &allowed, Some(91)));
    assert!(matches!(
        host.next(),
        Some(Frame::Response {
            id: 91,
            outcome: Ok(_)
        })
    ));
    sense.stop();
}

#[derive(Debug)]
struct CapturedRequest {
    method: String,
    url: String,
    authorization: Option<String>,
    content_type: Option<String>,
    body: serde_json::Value,
}

#[allow(clippy::unwrap_used)]
fn spawn_single_response_server(
    expected_path: &'static str,
    status: u16,
    response_body: String,
) -> (
    std::net::SocketAddr,
    std::sync::mpsc::Receiver<CapturedRequest>,
) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok(mut req) = server.recv() {
            let method = req.method().as_str().to_string();
            let url = req.url().to_string();
            let authorization = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Authorization"))
                .map(|h| h.value.as_str().to_string());
            let content_type = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Content-Type"))
                .map(|h| h.value.as_str().to_string());
            let mut raw = String::new();
            let _ = req.as_reader().read_to_string(&mut raw);
            let body = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
            let _ = tx.send(CapturedRequest {
                method: method.clone(),
                url: url.clone(),
                authorization,
                content_type,
                body,
            });
            let (resp_status, resp_body) = if method == "POST" && url == expected_path {
                (status, response_body)
            } else {
                (404, r#"{"ok":false,"error":"not found"}"#.to_string())
            };
            let _ = req
                .respond(tiny_http::Response::from_string(resp_body).with_status_code(resp_status));
        }
    });
    (addr, rx)
}

#[test]
fn work_substrate_send_outbound_posts_canonical_v1_outbound_send_and_accepts_202() {
    use sense_mail::adapters::MailOutboundRequest;

    // 1. Base URL without trailing slash + reply threading fields + HTTP 202 Accepted.
    let (addr, rx) = spawn_single_response_server(
        "/v1/outbound/send",
        202,
        json!({
            "ok": true,
            "provider": "cloudflare-email-sending",
            "messageId": "cf-msg-001",
        })
        .to_string(),
    );
    let adapter = WorkSubstrateAdapter::new(WorkSubstrateConfig {
        base_url: format!("http://{addr}"),
        bearer_token: "substrate-tok".into(),
        agent_id: "assistant".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    })
    .unwrap();
    let msg_id = adapter
        .send_outbound(&MailOutboundRequest {
            idempotency_key: "idem-1".into(),
            from: "Assistant <ASSISTANT@ouro.bot>".into(),
            to: vec!["Friend <FRIEND@example.com>".into()],
            subject: "Re: Dinner Friday".into(),
            text: "Seven works.".into(),
            in_reply_to: Some("<m1@example.com>".into()),
            references: vec!["<m0@example.com>".into(), "<m1@example.com>".into()],
        })
        .unwrap();
    assert_eq!(msg_id, "cf-msg-001");
    let captured = rx.recv_timeout(PATIENCE).unwrap();
    assert_eq!(captured.method, "POST");
    assert_eq!(captured.url, "/v1/outbound/send");
    assert_eq!(
        captured.authorization.as_deref(),
        Some("Bearer substrate-tok")
    );
    assert_eq!(captured.content_type.as_deref(), Some("application/json"));
    assert_eq!(captured.body["idempotencyKey"], "idem-1");
    assert_eq!(captured.body["from"], "assistant@ouro.bot");
    assert_eq!(captured.body["to"], json!(["friend@example.com"]));
    assert_eq!(captured.body["subject"], "Re: Dinner Friday");
    assert_eq!(captured.body["text"], "Seven works.");
    assert_eq!(captured.body["inReplyTo"], "<m1@example.com>");
    assert_eq!(
        captured.body["references"],
        json!(["<m0@example.com>", "<m1@example.com>"])
    );

    // 2. Trailing slash + non-reply omits threading keys + empty messageId falls back to key.
    let (addr, rx) = spawn_single_response_server(
        "/v1/outbound/send",
        202,
        json!({
            "ok": true,
            "provider": "cloudflare-email-sending",
            "messageId": "",
        })
        .to_string(),
    );
    let adapter = WorkSubstrateAdapter::new(WorkSubstrateConfig {
        base_url: format!("http://{addr}/"),
        bearer_token: "substrate-tok".into(),
        agent_id: "assistant".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    })
    .unwrap();
    let msg_id = adapter
        .send_outbound(&MailOutboundRequest {
            idempotency_key: "idem-2".into(),
            from: "assistant@ouro.bot".into(),
            to: vec!["friend@example.com".into()],
            subject: "Message from agent".into(),
            text: "Checking in.".into(),
            in_reply_to: None,
            references: vec![],
        })
        .unwrap();
    assert_eq!(msg_id, "idem-2");
    let captured = rx.recv_timeout(PATIENCE).unwrap();
    assert_eq!(captured.url, "/v1/outbound/send");
    assert!(captured.body.get("inReplyTo").is_none());
    assert!(captured.body.get("references").is_none());

    // 3. Base URL with subpath resolves relative to the prefix.
    let (addr, rx) = spawn_single_response_server(
        "/mail/v1/outbound/send",
        202,
        json!({
            "ok": true,
            "provider": "cloudflare-email-sending",
            "messageId": "cf-subpath-1",
        })
        .to_string(),
    );
    let adapter = WorkSubstrateAdapter::new(WorkSubstrateConfig {
        base_url: format!("http://{addr}/mail"),
        bearer_token: "substrate-tok".into(),
        agent_id: "assistant".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    })
    .unwrap();
    let msg_id = adapter
        .send_outbound(&MailOutboundRequest {
            idempotency_key: "idem-3".into(),
            from: "assistant@ouro.bot".into(),
            to: vec!["friend@example.com".into()],
            subject: "Hello".into(),
            text: "Via prefix.".into(),
            in_reply_to: None,
            references: vec![],
        })
        .unwrap();
    assert_eq!(msg_id, "cf-subpath-1");
    let captured = rx.recv_timeout(PATIENCE).unwrap();
    assert_eq!(captured.url, "/mail/v1/outbound/send");
}

#[test]
fn work_substrate_send_outbound_classifies_http_errors_and_surfaces_detail() {
    use ouro_sense_sdk::code;
    use sense_mail::adapters::MailOutboundRequest;

    let sample_req = MailOutboundRequest {
        idempotency_key: "idem-err".into(),
        from: "assistant@ouro.bot".into(),
        to: vec!["friend@example.com".into()],
        subject: "Status check".into(),
        text: "Hello".into(),
        in_reply_to: None,
        references: vec![],
    };

    let cases = [
        (
            302u16,
            String::new(),
            code::TERMINAL,
            "work-substrate send HTTP 302",
        ),
        (
            400,
            r#"{"ok":false,"error":"subject must be a non-empty string"}"#.to_string(),
            code::TERMINAL,
            "work-substrate send HTTP 400: subject must be a non-empty string",
        ),
        (
            401,
            r#"{"ok":false,"error":"unauthorized"}"#.to_string(),
            code::TERMINAL,
            "work-substrate send HTTP 401: unauthorized",
        ),
        (
            404,
            r#"{"ok":false,"error":"not found"}"#.to_string(),
            code::TERMINAL,
            "work-substrate send HTTP 404: not found",
        ),
        (
            429,
            r#"{"ok":false,"error":"rate limited"}"#.to_string(),
            code::RETRYABLE,
            "work-substrate send HTTP 429: rate limited",
        ),
        (
            500,
            r#"{"ok":false,"error":"Cloudflare Email Sending failed: upstream error"}"#.to_string(),
            code::UNCONFIRMED,
            "work-substrate send HTTP 500: Cloudflare Email Sending failed: upstream error",
        ),
        (
            501,
            r#"{"ok":false,"error":"outbound mail sender is not configured"}"#.to_string(),
            code::UNCONFIRMED,
            "work-substrate send HTTP 501: outbound mail sender is not configured",
        ),
        (
            502,
            "<html>Bad Gateway</html>".to_string(),
            code::UNCONFIRMED,
            "work-substrate send HTTP 502",
        ),
    ];

    for (status, body, expected_code, expected_message) in cases {
        let (addr, rx) = spawn_single_response_server("/v1/outbound/send", status, body);
        let adapter = WorkSubstrateAdapter::new(WorkSubstrateConfig {
            base_url: format!("http://{addr}"),
            bearer_token: "substrate-tok".into(),
            agent_id: "assistant".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        let err = adapter.send_outbound(&sample_req).unwrap_err();
        assert_eq!(err.code, expected_code, "HTTP {status}: {err:?}");
        assert_eq!(err.message, expected_message, "HTTP {status}");
        let captured = rx.recv_timeout(PATIENCE).unwrap();
        assert_eq!(captured.url, "/v1/outbound/send");
    }

    // Connection refused / unreachable endpoint classifies as RETRYABLE.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let closed_addr = near.local_addr().unwrap();
    let adapter = WorkSubstrateAdapter::new(WorkSubstrateConfig {
        base_url: format!("http://{closed_addr}"),
        bearer_token: "substrate-tok".into(),
        agent_id: "assistant".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(2),
    })
    .unwrap();
    let err = adapter.send_outbound(&sample_req).unwrap_err();
    assert_eq!(err.code, ouro_sense_sdk::code::RETRYABLE);
    assert!(
        err.message.starts_with("work-substrate send failed: "),
        "{err:?}"
    );
    assert_eq!(err.data, Some(json!({"may_have_arrived": false})));
}

#[test]
fn mail_sense_outbound_end_to_end_matches_mail_worker_contract() {
    use ouro_sense_sdk::{OutboundKind, OutboundParams};

    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok(mut req) = server.recv() {
            let method = req.method().as_str().to_string();
            let url = req.url().to_string();
            let auth = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Authorization"))
                .map(|h| h.value.as_str().to_string());
            let mut raw = String::new();
            let _ = req.as_reader().read_to_string(&mut raw);
            let body: serde_json::Value =
                serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
            let _ = tx.send((method.clone(), url.clone(), body.clone()));

            // Mirrors `apps/mail-worker/src/control.ts` + `validateOutboundMessage`.
            let (status, resp) = if method != "POST" || url != "/v1/outbound/send" {
                (404, json!({"ok": false, "error": "not found"}))
            } else if auth.as_deref() != Some("Bearer worker-admin-tok") {
                (401, json!({"ok": false, "error": "unauthorized"}))
            } else {
                let from_ok = body["from"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("@ouro.bot") && !s.contains(' '));
                let to_ok = body["to"].as_array().is_some_and(|arr| {
                    !arr.is_empty()
                        && arr.iter().all(|v| {
                            v.as_str()
                                .is_some_and(|s| s.contains('@') && s.contains('.'))
                        })
                });
                let subject_ok = body["subject"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty());
                let text_ok = body["text"].as_str().is_some_and(|s| !s.is_empty());
                if !from_ok || !to_ok || !subject_ok || !text_ok {
                    (
                        400,
                        json!({"ok": false, "error": "invalid outbound message"}),
                    )
                } else {
                    (
                        202,
                        json!({
                            "ok": true,
                            "provider": "cloudflare-email-sending",
                            "messageId": "cf-e2e-42",
                        }),
                    )
                }
            };
            let _ = req.respond(
                tiny_http::Response::from_string(resp.to_string()).with_status_code(status),
            );
        }
    });

    let (_, pub_pem, _) = generate_rsa_keypair("e2e-send").unwrap();
    let (host, connector) = MockHost::new("tok-mail-e2e", Limits::default(), true);
    let cfg = MailSenseConfig {
        resolved_mailbox: sample_mailbox("k1", &pub_pem),
        private_keys: BTreeMap::new(),
        autonomy_policy: Some(MailAutonomyPolicy {
            schema_version: 1,
            policy_id: "p-e2e".into(),
            agent_id: "assistant".into(),
            mailbox_address: "assistant@ouro.bot".into(),
            enabled: true,
            kill_switch: false,
            allowed_recipients: vec!["friend@example.com".into()],
            allowed_domains: vec![],
            max_recipients_per_message: 1,
            rate_limit: MailAutonomyRateLimit {
                max_sends: 5,
                window_ms: 60_000,
            },
        }),
        poll_interval: Duration::ZERO,
        embedded_smtp_enabled: false,
        threads_file: None,
    };
    let adapter = Arc::new(
        WorkSubstrateAdapter::new(WorkSubstrateConfig {
            base_url: format!("http://{addr}"),
            bearer_token: "worker-admin-tok".into(),
            agent_id: "assistant".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap(),
    );
    let sense = MailSense::start(
        cfg,
        "tok-mail-e2e",
        Arc::new(connector),
        adapter,
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(PATIENCE));

    let outbound = OutboundParams {
        asked_by: None,
        meta: host.meta(),
        idempotency_key: "m-e2e-1".into(),
        transport: "mail".into(),
        conversation_id: "friend@example.com".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Hello from sense-mail!".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &outbound, Some(77)));
    match host.next() {
        Some(Frame::Response {
            id: 77,
            outcome: Ok(val),
        }) => {
            assert_eq!(val["external_message_id"], "cf-e2e-42");
        }
        other => panic!("expected Ok delivery receipt, got {other:?}"),
    }

    let (method, url, body) = rx.recv_timeout(PATIENCE).unwrap();
    assert_eq!(method, "POST");
    assert_eq!(url, "/v1/outbound/send");
    assert_eq!(body["from"], "assistant@ouro.bot");
    assert_eq!(body["to"], json!(["friend@example.com"]));
    assert_eq!(body["subject"], "Message from agent");
    assert_eq!(body["text"], "Hello from sense-mail!");

    let health = sense.health();
    assert!(health.ok);
    assert_eq!(health.consecutive_send_failures, 0);
    assert!(health.last_success_ms.is_some());
    sense.stop();
}

#[test]
fn a_sender_decision_goes_to_the_mail_worker_and_its_answer_comes_back() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // The mail worker's decision door (ouro-work-substrate apps/mail-worker/src/control.ts).
        for (status, answer) in [
            (200, r#"{"ok":true,"changed":true}"#),
            (400, r#"{"ok":false,"error":"Invalid email address: bo"}"#),
            (200, "<html>"),
        ] {
            let mut req = server.recv().unwrap();
            let mut raw = String::new();
            req.as_reader().read_to_string(&mut raw).unwrap();
            let body: serde_json::Value = serde_json::from_str(&raw).unwrap();
            tx.send((req.method().to_string(), req.url().to_string(), body))
                .unwrap();
            let resp = tiny_http::Response::from_string(answer).with_status_code(status);
            req.respond(resp).unwrap();
        }
    });
    let door = |base_url: String| {
        WorkSubstrateAdapter::new(WorkSubstrateConfig {
            base_url,
            bearer_token: "substrate-tok".into(),
            agent_id: "assistant".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap()
    };
    let mail = door(format!("http://{addr}"));
    let allow = MailSenderPolicyAction::Allow;
    assert!(
        mail.decide_sender("bo/x@example.com", allow, "Ari asked")
            .unwrap()
    );
    let (method, url, body) = rx.recv().unwrap();
    assert_eq!(method, "PUT");
    assert_eq!(url, "/v1/mail/assistant/senders/bo%2Fx@example.com");
    assert_eq!(body, json!({"action": "allow", "reason": "Ari asked"}));

    let refused = mail.decide_sender("bo", allow, "x").unwrap_err();
    assert!(refused.message.contains("Invalid email address: bo"));
    let unclear = mail
        .decide_sender("bo@example.com", allow, "x")
        .unwrap_err();
    assert!(unclear.message.contains("safe to repeat"), "{unclear:?}");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let closed_addr = near.local_addr().unwrap();
    let away = door(format!("http://{closed_addr}"));
    let away = away
        .decide_sender("bo@example.com", allow, "x")
        .unwrap_err();
    assert!(away.message.contains("didn't answer"), "{away:?}");

    // A mailbox read some other way says so.
    let hey = HeyAdapter::new("hey", "ari@example.com");
    let hey = hey.decide_sender("bo@example.com", allow, "x").unwrap_err();
    assert!(hey.message.contains("only a hosted mailbox"), "{hey:?}");
}

#[test]
fn one_senders_waiting_mail_is_read_a_part_at_a_time() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // `waitingMailFrom` in ouro-work-substrate apps/mail-worker/src/control.ts.
        let message = r#"{"messageId":"m1","sender":"bo@example.com","recipient":"assistant@ouro.bot","receivedAtMs":7,"rawSize":42,"authentication":null,"encrypted":null}"#;
        for (status, answer) in [
            (
                200,
                format!(r#"{{"ok":true,"messages":[{message}],"next":"81__native__m1.json"}}"#),
            ),
            (200, r#"{"ok":true,"messages":[],"next":null}"#.to_string()),
            (404, r#"{"ok":false,"error":"not found"}"#.to_string()),
        ] {
            let req = server.recv().unwrap();
            tx.send(req.url().to_string()).unwrap();
            let resp = tiny_http::Response::from_string(answer).with_status_code(status);
            req.respond(resp).unwrap();
        }
    });
    let mail = WorkSubstrateAdapter::new(WorkSubstrateConfig {
        base_url: format!("http://{addr}"),
        bearer_token: "substrate-tok".into(),
        agent_id: "assistant".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    })
    .unwrap();
    let first = mail.waiting_from("bo@example.com", None).unwrap();
    assert_eq!(first.messages[0].message_id, "m1");
    let door = "/v1/mail/assistant/senders/bo@example.com/messages";
    assert_eq!(rx.recv().unwrap(), door);
    let rest = mail.waiting_from("bo@example.com", first.next.as_deref());
    assert_eq!(rest.unwrap().next, None);
    assert_eq!(
        rx.recv().unwrap(),
        format!("{door}?after=81__native__m1.json")
    );
    let refused = mail.waiting_from("bo@example.com", None).unwrap_err();
    assert!(
        refused.message.contains("HTTP 404: not found"),
        "{refused:?}"
    );

    let hey = HeyAdapter::new("hey", "ari@example.com");
    let hey = hey.waiting_from("bo@example.com", None).unwrap_err();
    assert!(hey.message.contains("only a hosted mailbox"), "{hey:?}");
}

struct HeyStandIn {
    sent: Arc<std::sync::Mutex<Vec<String>>>,
    fail_after_send: bool,
}

struct TerminalOnceAdapter {
    calls: Arc<std::sync::Mutex<usize>>,
}

impl MailAdapter for TerminalOnceAdapter {
    fn name(&self) -> &'static str {
        "terminal-once"
    }

    fn poll_inbound(&self) -> Result<MailPoll, RpcError> {
        Ok(MailPoll::default())
    }

    fn send_outbound(&self, req: &MailOutboundRequest) -> Result<String, RpcError> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 1 {
            Err(RpcError::new(
                code::TERMINAL,
                "recipient refused the message",
            ))
        } else {
            Ok(format!("sent:{}", req.idempotency_key))
        }
    }
}

impl MailAdapter for HeyStandIn {
    fn name(&self) -> &'static str {
        "hey-stand-in"
    }

    fn poll_inbound(&self) -> Result<MailPoll, RpcError> {
        Ok(MailPoll::default())
    }

    fn send_outbound(&self, req: &MailOutboundRequest) -> Result<String, RpcError> {
        self.sent.lock().unwrap().push(req.idempotency_key.clone());
        if self.fail_after_send {
            return Err(RpcError::new(
                code::RETRYABLE,
                "the stand-in delivered the message but lost its confirmation",
            ));
        }
        Ok(format!("hey-sent:{}", req.idempotency_key))
    }
}

fn mail_outbound(host: &MockHost, key: &str) -> OutboundParams {
    OutboundParams {
        meta: host.meta(),
        idempotency_key: key.into(),
        transport: "mail".into(),
        conversation_id: "friend@example.com".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Hello from the stand-in".into(),
        composed_ui: None,
        attachments: vec![],
        asked_by: None,
    }
}

fn start_mail_with_receipt_path(
    receipt_path: &std::path::Path,
    connector: impl ouro_sense_sdk::transport::Connector + 'static,
    adapter: Arc<dyn MailAdapter>,
) -> MailSense {
    let (_, pub_pem, _) = generate_rsa_keypair("receipt-test").unwrap();
    let cfg = MailSenseConfig {
        resolved_mailbox: sample_mailbox("k1", &pub_pem),
        private_keys: BTreeMap::new(),
        autonomy_policy: Some(MailAutonomyPolicy {
            schema_version: 1,
            policy_id: "p-receipt".into(),
            agent_id: "assistant".into(),
            mailbox_address: "assistant@ouro.bot".into(),
            enabled: true,
            kill_switch: false,
            allowed_recipients: vec!["friend@example.com".into()],
            allowed_domains: vec![],
            max_recipients_per_message: 1,
            rate_limit: MailAutonomyRateLimit {
                max_sends: 5,
                window_ms: 60_000,
            },
        }),
        poll_interval: Duration::ZERO,
        embedded_smtp_enabled: false,
        threads_file: Some(receipt_path.to_path_buf()),
    };
    MailSense::start(
        cfg,
        "tok-mail-receipt",
        Arc::new(connector),
        adapter,
        Arc::new(NullSink),
    )
    .unwrap()
}

fn send_mail(host: &MockHost, id: u64, key: &str) -> Result<serde_json::Value, RpcError> {
    assert!(host.push(method::OUTBOUND, &mail_outbound(host, key), Some(id)));
    loop {
        match host.recv(Duration::from_secs(3)) {
            Some(Frame::Response { id: got, outcome }) if got == id => return outcome,
            Some(_) => {}
            None => panic!("the mail sense gave no outbound response"),
        }
    }
}

#[test]
fn a_receipt_survives_a_restart_when_the_host_loses_the_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let receipt_path = dir.path().join("threads.json");
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let adapter = Arc::new(HeyStandIn {
        sent: sent.clone(),
        fail_after_send: false,
    });

    let (first_host, first_connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
    let first = start_mail_with_receipt_path(&receipt_path, first_connector, adapter.clone());
    assert!(first.client().wait_connected(Duration::from_secs(3)));
    // The external send completes, but its reply is discarded to model a lost confirmation.
    assert!(send_mail(&first_host, 81, "lost-confirmation").is_ok());
    first.stop();

    let (second_host, second_connector) =
        MockHost::new("tok-mail-receipt", Limits::default(), true);
    let second = start_mail_with_receipt_path(&receipt_path, second_connector, adapter);
    assert!(second.client().wait_connected(Duration::from_secs(3)));
    let replay = send_mail(&second_host, 82, "lost-confirmation").unwrap();
    assert_eq!(replay["external_message_id"], "hey-sent:lost-confirmation");
    assert_eq!(sent.lock().unwrap().as_slice(), ["lost-confirmation"]);
    second.stop();
}

#[test]
fn an_unconfirmed_hey_send_is_not_retried_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let receipt_path = dir.path().join("threads.json");
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let adapter = Arc::new(HeyStandIn {
        sent: sent.clone(),
        fail_after_send: true,
    });

    let (first_host, first_connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
    let first = start_mail_with_receipt_path(&receipt_path, first_connector, adapter.clone());
    assert!(first.client().wait_connected(Duration::from_secs(3)));
    let first_error = send_mail(&first_host, 83, "uncertain-send").unwrap_err();
    assert_eq!(first_error.code, code::UNCONFIRMED);
    assert!(first_error.message.contains("Do not resend"));
    first.stop();

    let (second_host, second_connector) =
        MockHost::new("tok-mail-receipt", Limits::default(), true);
    let second = start_mail_with_receipt_path(&receipt_path, second_connector, adapter);
    assert!(second.client().wait_connected(Duration::from_secs(3)));
    let replay_error = send_mail(&second_host, 84, "uncertain-send").unwrap_err();
    assert_eq!(replay_error.code, code::UNCONFIRMED);
    assert!(replay_error.message.contains("Do not resend"));
    assert_eq!(sent.lock().unwrap().as_slice(), ["uncertain-send"]);
    second.stop();
}

#[test]
fn a_definitive_mail_refusal_does_not_poison_the_idempotency_key() {
    let dir = tempfile::tempdir().unwrap();
    let receipt_path = dir.path().join("threads.json");
    let calls = Arc::new(std::sync::Mutex::new(0));
    let adapter = Arc::new(TerminalOnceAdapter {
        calls: calls.clone(),
    });

    let (first_host, first_connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
    let first = start_mail_with_receipt_path(&receipt_path, first_connector, adapter.clone());
    assert!(first.client().wait_connected(Duration::from_secs(3)));
    let refused = send_mail(&first_host, 85, "definitive-refusal").unwrap_err();
    assert_eq!(refused.code, code::TERMINAL);
    first.stop();

    let (second_host, second_connector) =
        MockHost::new("tok-mail-receipt", Limits::default(), true);
    let second = start_mail_with_receipt_path(&receipt_path, second_connector, adapter);
    assert!(second.client().wait_connected(Duration::from_secs(3)));
    let receipt = send_mail(&second_host, 86, "definitive-refusal").unwrap();
    assert_eq!(receipt["external_message_id"], "sent:definitive-refusal");
    assert_eq!(*calls.lock().unwrap(), 2);
    second.stop();
}

fn fake_hey(dir: &std::path::Path, confirmed: bool) -> std::path::PathBuf {
    let log = dir.join("sent.txt");
    let exit = if confirmed { 0 } else { 1 };
    #[cfg(windows)]
    let (name, script) = (
        "hey-stand-in.cmd",
        format!(
            "@echo off\r\necho sent>>\"{}\"\r\nexit /b {exit}\r\n",
            log.display()
        ),
    );
    #[cfg(not(windows))]
    let (name, script) = (
        "hey-stand-in",
        format!(
            "#!/bin/sh\nprintf 'sent\\n' >> '{}'\nexit {exit}\n",
            log.display().to_string().replace('\'', "'\\''")
        ),
    );
    let binary = dir.join(name);
    std::fs::write(&binary, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    binary
}

#[test]
fn the_real_hey_adapter_preserves_confirmed_and_uncertain_sends_across_restart() {
    for confirmed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_hey(dir.path(), confirmed);
        let receipts = dir.path().join("threads.json");
        let adapter = Arc::new(HeyAdapter::new(
            binary.to_str().unwrap(),
            "assistant@example.invalid",
        ));
        let (host, connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
        let first = start_mail_with_receipt_path(&receipts, connector, adapter.clone());
        assert!(first.client().wait_connected(PATIENCE));
        let result = send_mail(&host, 91, "real-hey-boundary");
        if confirmed {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert_eq!(result.unwrap_err().code, code::UNCONFIRMED);
        }
        first.stop();
        let (host, connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
        let second = start_mail_with_receipt_path(&receipts, connector, adapter);
        assert!(second.client().wait_connected(PATIENCE));
        let result = send_mail(&host, 92, "real-hey-boundary");
        if confirmed {
            assert_eq!(
                result.unwrap()["external_message_id"],
                "hey-sent:real-hey-boundary"
            );
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, code::UNCONFIRMED);
            assert!(error.message.contains("Do not resend"));
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sent.txt"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        second.stop();
    }
}

#[test]
fn a_hey_command_that_could_not_start_remains_safely_retryable_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let receipts = dir.path().join("threads.json");
    let absent = dir.path().join("absent-hey");
    let adapter = Arc::new(HeyAdapter::new(
        absent.to_str().unwrap(),
        "assistant@example.invalid",
    ));
    let (host, connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
    let first = start_mail_with_receipt_path(&receipts, connector, adapter);
    assert!(first.client().wait_connected(PATIENCE));
    let error = send_mail(&host, 93, "not-started").unwrap_err();
    assert_eq!(error.code, code::RETRYABLE);
    assert_eq!(error.data, Some(json!({"may_have_arrived": false})));
    first.stop();
    let binary = fake_hey(dir.path(), true);
    let adapter = Arc::new(HeyAdapter::new(
        binary.to_str().unwrap(),
        "assistant@example.invalid",
    ));
    let (host, connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
    let second = start_mail_with_receipt_path(&receipts, connector, adapter);
    assert!(second.client().wait_connected(PATIENCE));
    assert!(send_mail(&host, 94, "not-started").is_ok());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sent.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    second.stop();
}

struct ExitAfterHey(HeyAdapter);

impl MailAdapter for ExitAfterHey {
    fn name(&self) -> &'static str {
        "hey-crash-fixture"
    }
    fn poll_inbound(&self) -> Result<MailPoll, RpcError> {
        Ok(MailPoll::default())
    }
    fn send_outbound(&self, req: &MailOutboundRequest) -> Result<String, RpcError> {
        self.0.send_outbound(req)?;
        std::process::exit(0);
    }
}

#[test]
#[ignore = "subprocess fixture invoked by the restart test"]
fn hey_crash_child() {
    let dir = std::env::current_dir().unwrap();
    #[cfg(windows)]
    let binary = dir.join("hey-stand-in.cmd");
    #[cfg(not(windows))]
    let binary = dir.join("hey-stand-in");
    let adapter = Arc::new(ExitAfterHey(HeyAdapter::new(
        binary.to_str().unwrap(),
        "assistant@example.invalid",
    )));
    let (host, connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
    let sense = start_mail_with_receipt_path(&dir.join("threads.json"), connector, adapter);
    assert!(sense.client().wait_connected(PATIENCE));
    let _ = send_mail(&host, 95, "crash-before-receipt");
    panic!("the fixture did not exit at the crash boundary");
}

#[test]
fn a_process_exit_after_hey_sends_but_before_saving_confirmation_cannot_duplicate_mail() {
    let dir = tempfile::tempdir().unwrap();
    let binary = fake_hey(dir.path(), true);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "mail::hey_crash_child",
            "--ignored",
            "--nocapture",
        ])
        .current_dir(dir.path())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + PATIENCE;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the owned crash fixture exceeded its deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "{status}");
    let adapter = Arc::new(HeyAdapter::new(
        binary.to_str().unwrap(),
        "assistant@example.invalid",
    ));
    let (host, connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
    let second = start_mail_with_receipt_path(&dir.path().join("threads.json"), connector, adapter);
    assert!(second.client().wait_connected(PATIENCE));
    let error = send_mail(&host, 96, "crash-before-receipt").unwrap_err();
    assert_eq!(error.code, code::UNCONFIRMED);
    assert!(error.message.contains("Do not resend"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sent.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    second.stop();
}

fn receipt_handler(
    path: Option<std::path::PathBuf>,
    adapter: Arc<dyn MailAdapter>,
) -> sense_mail::MailHandler {
    let cfg = MailSenseConfig {
        resolved_mailbox: sample_mailbox("unused", ""),
        private_keys: BTreeMap::new(),
        autonomy_policy: None,
        poll_interval: Duration::ZERO,
        embedded_smtp_enabled: false,
        threads_file: path,
    };
    sense_mail::MailHandler::new(
        adapter,
        &cfg,
        Arc::new(sense_mail::threads::ThreadBook::in_memory()),
        Arc::new(sense_mail::sense::ShutdownSignal::default()),
        Arc::new(NullSink),
    )
    .unwrap()
}

#[test]
fn confirmed_mail_is_not_forgotten_when_many_other_sends_complete() {
    use ouro_sense_sdk::SenseHandler;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("threads.json");
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let adapter = Arc::new(HeyStandIn {
        sent: sent.clone(),
        fail_after_send: false,
    });
    let (host, _) = MockHost::new("tok", Limits::default(), true);
    let first = receipt_handler(Some(path.clone()), adapter.clone());
    first
        .outbound(mail_outbound(&host, "lost-old-confirmation"))
        .unwrap();
    for n in 0..512 {
        first
            .outbound(mail_outbound(&host, &format!("other-{n}")))
            .unwrap();
    }
    drop(first);
    let second = receipt_handler(Some(path), adapter);
    second
        .outbound(mail_outbound(&host, "lost-old-confirmation"))
        .unwrap();
    assert_eq!(
        sent.lock()
            .unwrap()
            .iter()
            .filter(|key| *key == "lost-old-confirmation")
            .count(),
        1
    );
}

#[test]
fn the_nonpersistent_control_repeats_a_send_after_restart() {
    use ouro_sense_sdk::SenseHandler;
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let adapter = Arc::new(HeyStandIn {
        sent: sent.clone(),
        fail_after_send: false,
    });
    let (host, _) = MockHost::new("tok", Limits::default(), true);
    for _ in 0..2 {
        receipt_handler(None, adapter.clone())
            .outbound(mail_outbound(&host, "control"))
            .unwrap();
    }

    assert_eq!(sent.lock().unwrap().as_slice(), ["control", "control"]);
}

#[test]
fn definitely_unsent_hosted_mail_can_be_sent_after_restart() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let closed = near.local_addr().unwrap();
    let config = |address| WorkSubstrateConfig {
        base_url: format!("http://{address}"),
        bearer_token: "synthetic-token".into(),
        agent_id: "assistant".into(),
        allow_loopback_http: true,
        timeout: PATIENCE,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("threads.json");
    let (host, connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
    let first = start_mail_with_receipt_path(
        &path,
        connector,
        Arc::new(WorkSubstrateAdapter::new(config(closed)).unwrap()),
    );
    assert!(first.client().wait_connected(PATIENCE));
    assert_eq!(
        send_mail(&host, 97, "closed-provider").unwrap_err().code,
        code::RETRYABLE
    );
    first.stop();
    let (address, received) = spawn_single_response_server(
        "/v1/outbound/send",
        202,
        r#"{"messageId":"synthetic-sent"}"#.into(),
    );
    let (host, connector) = MockHost::new("tok-mail-receipt", Limits::default(), true);
    let second = start_mail_with_receipt_path(
        &path,
        connector,
        Arc::new(WorkSubstrateAdapter::new(config(address)).unwrap()),
    );
    assert!(second.client().wait_connected(PATIENCE));
    assert_eq!(
        send_mail(&host, 98, "closed-provider").unwrap()["external_message_id"],
        "synthetic-sent"
    );
    received.recv_timeout(PATIENCE).unwrap();
    second.stop();
}
