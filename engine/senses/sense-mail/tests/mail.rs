use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{Frame, Limits, NullSink, method};
use rsa::Pkcs1v15Encrypt;
use rsa::pkcs8::DecodePublicKey;
use sense_mail::adapters::{
    HeyAdapter, ImapAdapter, ImapConfig, ImapStream, MailAdapter, WorkSubstrateAdapter,
    WorkSubstrateConfig,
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
    let pub_key = rsa::RsaPublicKey::from_public_key_pem(&pub_pem).unwrap();
    let mut rng = rand::rngs::OsRng;
    let pkcs1_wrapped = pub_key
        .encrypt(&mut rng, Pkcs1v15Encrypt, &[7u8; 32])
        .unwrap();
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
    let polled = imap.poll_inbound().unwrap();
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
        }]
    })
    .to_string();
    std::thread::spawn(move || {
        if let Ok(req) = server.recv() {
            let _ = req.respond(tiny_http::Response::from_string(body));
        }
    });

    let (host, connector) = MockHost::new("tok-mail", Limits::default(), true);
    let mut private_keys = BTreeMap::new();
    private_keys.insert(key_id.clone(), priv_pem);
    let cfg = MailSenseConfig {
        resolved_mailbox: sample_mailbox(&key_id, &pub_pem),
        sender_policies: vec![MailSenderPolicyRecord {
            schema_version: 1,
            policy_id: "pol-1".into(),
            agent_id: "assistant".into(),
            scope: "native".into(),
            matcher: MailSenderPolicyMatch {
                kind: SenderPolicyMatchKind::Email,
                value: "friend@example.com".into(),
            },
            action: MailSenderPolicyAction::Allow,
            reason: "allow".into(),
            created_at: "2026-12-08T00:00:00Z".into(),
        }],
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
    assert!(sense.client().wait_connected(Duration::from_secs(3)));
    assert_eq!(sense.poll_now().unwrap(), 1);

    let frame = host
        .recv_method(method::INBOUND, Duration::from_secs(2))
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
fn mail_sense_rejects_embedded_smtp_config_and_enforces_outbound_autonomy_gate() {
    use ouro_sense_sdk::{OutboundKind, OutboundParams};
    use sense_mail::adapters::{MailOutboundRequest, MailPollItem};
    use sense_mail::contract::{MailAutonomyPolicy, MailAutonomyRateLimit};

    struct StaticAdapter;
    impl MailAdapter for StaticAdapter {
        fn name(&self) -> &'static str {
            "static"
        }
        fn poll_inbound(&self) -> Result<Vec<MailPollItem>, ouro_sense_sdk::RpcError> {
            Ok(vec![])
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
        sender_policies: vec![],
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
        sender_policies: vec![],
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
    assert!(sense.client().wait_connected(Duration::from_secs(3)));

    let blocked = OutboundParams {
        meta: host.meta(),
        idempotency_key: "m-out-blocked".into(),
        transport: "mail".into(),
        conversation_id: "stranger@untrusted.invalid".into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Should require confirm".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &blocked, Some(90)));
    assert!(matches!(
        host.recv(Duration::from_secs(2)),
        Some(Frame::Response {
            id: 90,
            outcome: Err(_)
        })
    ));

    let allowed = OutboundParams {
        meta: host.meta(),
        idempotency_key: "m-out-ok".into(),
        transport: "mail".into(),
        conversation_id: "friend@example.com".into(),
        thread_id: Some("Thread 1".into()),
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Hello allowed friend!".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &allowed, Some(91)));
    assert!(matches!(
        host.recv(Duration::from_secs(2)),
        Some(Frame::Response {
            id: 91,
            outcome: Ok(_)
        })
    ));
    sense.stop();
}
