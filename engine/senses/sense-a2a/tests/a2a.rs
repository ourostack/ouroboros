use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{Frame, Limits, NullSink, OutboundKind, OutboundParams, method, now_ms};
use sense_a2a::crypto::{
    A2AIdentity, BindingOptions, BindingOutcome, BindingRejection, FriendsKind, OpenError,
    RotationProof, check_envelope_binding, decode_did_key, open_sealed_envelope, seal_envelope,
    verify_envelope_signature, verify_rotation_proof,
};
use sense_a2a::keystore::{
    A2AKeyStore, DelegatedCommandScope, KeyStoreError, MemoryKeyStore, VaultBackend, VaultKeyStore,
    load_or_mint_seed, reject_plaintext_key_path,
};
use sense_a2a::relay::{RelayClient, RelayConfig, RelayPullOutcome};
use sense_a2a::seen::{FileSeenLedger, MemorySeenLedger, SEEN_RETENTION_MS, SeenLedger};
use sense_a2a::server::RateLimitConfig;
use sense_a2a::{A2AConfig, A2ASense, MAX_A2A_REQUEST_BYTES, PeerEndpoint};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[test]
fn ed25519_x25519_seal_open_binding_replay_and_dual_key_rotation() {
    let alice = A2AIdentity::generate().unwrap();
    let bob = A2AIdentity::generate().unwrap();
    let carol = A2AIdentity::generate().unwrap();

    // did:key roundtrip matches Ed25519 public key.
    assert_eq!(decode_did_key(&alice.did).unwrap(), alice.ed25519_public);

    let now = now_ms();
    let plain = json!({
        "fromAgentId": alice.did,
        "text": "hello sealed world",
        "issuedAtMs": now,
    });
    let sealed = seal_envelope(
        &plain,
        FriendsKind::Message,
        &alice,
        &bob.did,
        &bob.x25519_public,
    )
    .unwrap();

    // Wrong recipient cannot unseal.
    assert_eq!(
        open_sealed_envelope(&sealed, &carol),
        Err(OpenError::UnsealFailed)
    );

    // Intended recipient opens, verifies Ed25519 JCS signature, and checks binding + replay.
    let opened = open_sealed_envelope(&sealed, &bob).unwrap();
    assert_eq!(opened.signer_did, alice.did);
    assert!(verify_envelope_signature(
        &opened.envelope,
        &alice.ed25519_public
    ));
    assert!(!verify_envelope_signature(
        &opened.envelope,
        &carol.ed25519_public
    ));

    let ledger = MemorySeenLedger::default();
    let opts = BindingOptions::default();
    let seen_key = match check_envelope_binding(&opened, &bob.did, &ledger, now, &opts) {
        BindingOutcome::Accepted { seen_key, .. } => seen_key,
        other => panic!("expected accepted binding, got {other:?}"),
    };
    ledger.mark_seen(&seen_key, now);

    // Replay is rejected deterministically.
    assert_eq!(
        check_envelope_binding(&opened, &bob.did, &ledger, now, &opts),
        BindingOutcome::Rejected(BindingRejection::Replayed)
    );

    // Dual-key rotation proof requires both old and new signatures + monotonic timestamp.
    let alice_next = A2AIdentity::generate().unwrap();
    let proof = RotationProof::create(&alice, &alice_next, 5_000);
    assert!(verify_rotation_proof(&proof, 4_000));
    assert!(!verify_rotation_proof(&proof, 5_000));
    let mut forged = proof.clone();
    forged.new_did = carol.did.clone();
    assert!(!verify_rotation_proof(&forged, 1_000));
}

#[test]
fn durable_seen_ledger_persists_across_restarts_and_prunes_expired() {
    let dir = tempfile::tempdir().unwrap();
    let seen_path = dir.path().join("seen");
    {
        let ledger = FileSeenLedger::open(&seen_path, 1_000).unwrap();
        ledger.mark_seen("mid:did:key:alice:nonce1", 1_000);
        assert!(ledger.is_seen("mid:did:key:alice:nonce1"));
    }
    // Reload simulating process restart: replay MUST still be blocked!
    let reloaded = FileSeenLedger::open(&seen_path, 2_000).unwrap();
    assert!(reloaded.is_seen("mid:did:key:alice:nonce1"));

    // Past retention window, pruning cleans it up cleanly.
    let pruned = reloaded.prune_expired(1_000 + SEEN_RETENTION_MS + 1);
    assert_eq!(pruned, 1);
    assert!(!reloaded.is_seen("mid:did:key:alice:nonce1"));
}

#[test]
fn keystore_forbids_plaintext_files_uses_vault_and_narrows_delegated_scope() {
    // Plaintext signing key file paths are strictly rejected (#1692).
    assert!(matches!(
        reject_plaintext_key_path(Path::new("/home/user/.ouro-cli/a2a/client-identity.json")),
        Err(KeyStoreError::PlaintextKeyFileForbidden(_))
    ));

    // MemoryKeyStore + VaultKeyStore roundtrip identically without touching plaintext files.
    let mem = MemoryKeyStore::new();
    let s1 = load_or_mint_seed(&mem, "agent-a").unwrap();
    let s2 = load_or_mint_seed(&mem, "agent-a").unwrap();
    assert_eq!(*s1, *s2);

    #[derive(Default)]
    struct MockVault(Mutex<HashMap<(String, String), String>>);
    impl VaultBackend for MockVault {
        fn get_secret(&self, item: &str, field: &str) -> Result<Option<String>, String> {
            Ok(self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&(item.into(), field.into()))
                .cloned())
        }
        fn set_secret(&self, item: &str, field: &str, val: &str) -> Result<(), String> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert((item.into(), field.into()), val.into());
            Ok(())
        }
        fn delete_secret(&self, item: &str, field: &str) -> Result<(), String> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&(item.into(), field.into()));
            Ok(())
        }
    }
    let vault = VaultKeyStore::new("mac-1", Arc::new(MockVault::default()));
    let vs1 = load_or_mint_seed(&vault, "butler").unwrap();
    let vs2 = load_or_mint_seed(&vault, "butler").unwrap();
    assert_eq!(*vs1, *vs2);
    assert_eq!(vault.backend_name(), "agent-vault");

    // Narrowed DelegatedCommandScope refuses wildcards, denied actions, expired grants, and wrong sessions.
    let scope = DelegatedCommandScope {
        grantee_did: "did:key:zCli".into(),
        allowed_actions: vec!["status_check".into(), "steward_note".into()],
        denied_actions: vec!["daemon_restart".into(), "delete_bundle".into()],
        expires_at_ms: 10_000,
        session_id: Some("sess-1".into()),
    };
    assert!(
        scope
            .permits("did:key:zCli", "status_check", Some("sess-1"), 5_000)
            .is_ok()
    );
    assert_eq!(
        scope.permits("did:key:zCli", "daemon_restart", Some("sess-1"), 5_000),
        Err("action_explicitly_denied")
    );
    assert_eq!(
        scope.permits("did:key:zCli", "status_check", Some("sess-2"), 5_000),
        Err("delegation_session_mismatch")
    );
    assert_eq!(
        scope.permits("did:key:zCli", "status_check", Some("sess-1"), 12_000),
        Err("delegation_grant_expired")
    );
    let bad_wildcard = DelegatedCommandScope {
        grantee_did: "did:key:zCli".into(),
        allowed_actions: vec!["*".into()],
        denied_actions: vec![],
        expires_at_ms: 99_999,
        session_id: None,
    };
    assert_eq!(
        bad_wildcard.permits("did:key:zCli", "anything", None, 5_000),
        Err("wildcard_delegation_forbidden")
    );
}

#[test]
fn a2a_sense_http_edge_hardening_signed_roundtrip_and_relay_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(FileSeenLedger::open(&dir.path().join("seen"), now_ms()).unwrap());
    let server_id = A2AIdentity::generate().unwrap();
    let peer_id = A2AIdentity::generate().unwrap();
    let (host, connector) = MockHost::new("tok-a2a", Limits::default(), true);

    // Mock offline friends-relay for outbound fallback + inbox pull test.
    let relay_srv = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let relay_addr = relay_srv.server_addr().to_ip().unwrap();
    let relay_received = Arc::new(Mutex::new(Vec::<Value>::new()));
    let relay_rec_c = Arc::clone(&relay_received);
    std::thread::spawn(move || {
        for mut req in relay_srv.incoming_requests() {
            let url = req.url().to_string();
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            if url.starts_with("/a2a/") {
                let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                relay_rec_c.lock().unwrap().push(v);
                let _ = req.respond(tiny_http::Response::from_string(r#"{"ok":true}"#));
            } else if url.starts_with("/inbox/") {
                let _ = req.respond(tiny_http::Response::from_string(r#"{"messages":[]}"#));
            }
        }
    });
    let relay = Arc::new(
        RelayClient::new(RelayConfig {
            base_url: format!("http://{relay_addr}"),
            handle: "self-handle".into(),
            inbox_token: "inbox-tok".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap(),
    );
    assert_eq!(
        relay.pull_inbox().unwrap(),
        RelayPullOutcome::Messages(vec![])
    );

    let mut cfg = A2AConfig::new("assistant", "127.0.0.1:0", "http://127.0.0.1");
    cfg.rate_limit = RateLimitConfig {
        max_requests: 50,
        window_ms: 60_000,
    };
    cfg.peers.insert(
        peer_id.did.clone(),
        PeerEndpoint {
            peer_did: peer_id.did.clone(),
            direct_url: None,
            relay_handle: Some("peer-handle".into()),
            relay_send_credential: Some("send-cred".into()),
        },
    );

    let sense = A2ASense::start(
        cfg,
        "tok-a2a",
        server_id.clone(),
        seen,
        Some(relay),
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(Duration::from_secs(3)));
    let listen = sense.local_addr().unwrap();

    // 1. Agent card advertises DID.
    let card: Value = serde_json::from_str(
        &ureq::get(&format!("http://{listen}/.well-known/agent-card.json"))
            .call()
            .unwrap()
            .into_string()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(card["did"], server_id.did);
    assert_eq!(
        card["metadata"]["ouro"],
        json!({
            "machineId": ouro_sense_sdk::read_local_machine_id(),
            "machine": ouro_sense_sdk::read_local_machine_name(),
            "daemonAnswers": true,
        })
    );

    // 2. Oversized body (>128 KiB) rejected with HTTP 413.
    let huge = "a".repeat(MAX_A2A_REQUEST_BYTES + 100);
    let oversize = ureq::post(&format!("http://{listen}/")).send_string(&huge);
    assert!(matches!(oversize, Err(ureq::Error::Status(413, _))));

    // 3. Unsigned plain-text SendMessage rejected at HTTP edge with HTTP 401.
    let unsigned = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "message/send",
        "params": {"message": {"role": "user", "parts": [{"kind": "text", "text": "spoof"}]}}
    });
    let unauth = ureq::post(&format!("http://{listen}/")).send_string(&unsigned.to_string());
    assert!(matches!(unauth, Err(ureq::Error::Status(401, _))));

    // 4. Signed + sealed envelope succeeds and forwards verified sender DID to MockHost.
    let env = json!({
        "fromAgentId": peer_id.did,
        "text": "verified peer hello",
        "issuedAtMs": now_ms(),
    });
    let sealed = seal_envelope(
        &env,
        FriendsKind::Message,
        &peer_id,
        &server_id.did,
        &server_id.x25519_public,
    )
    .unwrap();
    let rpc = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "message/send",
        "params": {
            "message": {
                "kind": "message",
                "role": "ROLE_USER",
                "parts": [{"kind": "data", "data": sealed}]
            }
        }
    });
    let ok = ureq::post(&format!("http://{listen}/"))
        .send_string(&rpc.to_string())
        .unwrap();
    assert_eq!(ok.status(), 200);

    let frame = host
        .recv_method(method::INBOUND, Duration::from_secs(2))
        .expect("verified A2A message should reach host");
    let Frame::Request { params, .. } = frame else {
        panic!("expected request");
    };
    assert_eq!(params["transport"], "a2a");
    assert_eq!(params["sender_external_id"], peer_id.did);
    assert_eq!(params["content_blocks"][0]["text"], "verified peer hello");
    assert_eq!(
        params["transport_meta"]["peer"], true,
        "a peers-file peer is marked"
    );

    // 5. Replaying the exact same sealed RPC is rejected with 409.
    let replay = ureq::post(&format!("http://{listen}/")).send_string(&rpc.to_string());
    assert!(matches!(replay, Err(ureq::Error::Status(409, _))));

    // 6. Outbound reply from host seals to peer's X25519 key and falls back to relay.
    let out = OutboundParams {
        meta: host.meta(),
        idempotency_key: "a2a-out-1".into(),
        transport: "a2a".into(),
        conversation_id: peer_id.did.clone(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "sealed reply back".into(),
        composed_ui: None,
        attachments: vec![],
    };
    assert!(host.push(method::OUTBOUND, &out, Some(80)));
    assert!(matches!(
        host.recv(Duration::from_secs(2)),
        Some(Frame::Response {
            id: 80,
            outcome: Ok(_)
        })
    ));
    assert_eq!(relay_received.lock().unwrap().len(), 1);

    // 7. Sealed ApprovalAnswer envelope maps cleanly to ContentBlock::ApprovalAnswer.
    let ans_env = json!({
        "fromAgentId": peer_id.did,
        "issuedAtMs": now_ms(),
        "approvalAnswer": {
            "requestId": "ap-42",
            "digest": "sha256digest",
            "decision": "denied"
        }
    });
    let ans_sealed = seal_envelope(
        &ans_env,
        FriendsKind::Message,
        &peer_id,
        &server_id.did,
        &server_id.x25519_public,
    )
    .unwrap();
    let ans_rpc = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "message/send",
        "params": {
            "message": {
                "kind": "message",
                "role": "ROLE_USER",
                "parts": [{"kind": "data", "data": ans_sealed}]
            }
        }
    });
    let ok2 = ureq::post(&format!("http://{listen}/"))
        .send_string(&ans_rpc.to_string())
        .unwrap();
    assert_eq!(ok2.status(), 200);
    let f2 = host
        .recv_method(method::INBOUND, Duration::from_secs(2))
        .expect("approval answer should reach host");
    let Frame::Request { params: p2, .. } = f2 else {
        panic!("expected request");
    };
    assert_eq!(p2["content_blocks"][0]["kind"], "approval_answer");
    assert_eq!(p2["content_blocks"][0]["request_id"], "ap-42");
    assert_eq!(p2["content_blocks"][0]["decision"], "denied");

    // 8. A validly signed sender missing from the peers file arrives unmarked.
    let outsider = A2AIdentity::generate().unwrap();
    let out_sealed = seal_envelope(
        &json!({"fromAgentId": outsider.did, "text": "hi", "issuedAtMs": now_ms()}),
        FriendsKind::Message,
        &outsider,
        &server_id.did,
        &server_id.x25519_public,
    )
    .unwrap();
    let out_rpc = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "message/send",
        "params": {"message": {"kind": "message", "role": "ROLE_USER",
            "parts": [{"kind": "data", "data": out_sealed}]}}
    });
    let ok3 = ureq::post(&format!("http://{listen}/"))
        .send_string(&out_rpc.to_string())
        .unwrap();
    assert_eq!(ok3.status(), 200);
    let Some(Frame::Request { params: p3, .. }) =
        host.recv_method(method::INBOUND, Duration::from_secs(2))
    else {
        panic!("the outsider's message should reach host");
    };
    assert_eq!(p3["sender_external_id"], outsider.did);
    assert!(p3["transport_meta"].get("peer").is_none());

    // Extreme ISO-8601 timestamps return None cleanly without integer overflow panics.
    assert_eq!(
        sense_a2a::crypto::parse_iso8601_utc_ms("999999999999-01-01T00:00:00Z"),
        None
    );

    sense.stop();
}

#[test]
fn send_subcommand_discovers_agent_card_seals_envelope_and_prints_peer_reply() {
    let dir = tempfile::tempdir().unwrap();
    let seen = Arc::new(FileSeenLedger::open(&dir.path().join("seen"), now_ms()).unwrap());
    let server_id = A2AIdentity::generate().unwrap();
    let (host, connector) = MockHost::new("tok-a2a-send", Limits::default(), true);
    let cfg = A2AConfig::new("peer-agent", "127.0.0.1:0", "http://127.0.0.1");
    let sense = A2ASense::start(
        cfg,
        "tok-a2a-send",
        server_id.clone(),
        seen,
        None,
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(Duration::from_secs(3)));
    let listen = sense.local_addr().unwrap();

    // Run the compiled `sense-a2a send` CLI with --ephemeral against the live A2A server.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_sense-a2a"))
        .args([
            "send",
            "--to",
            &format!("http://{listen}"),
            "--text",
            "hello peer via cli",
            "--agent-name",
            "caller-agent",
            "--ephemeral",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sense-a2a send failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["result"]["status"]["state"], "TASK_STATE_SUBMITTED");

    let frame = host
        .recv_method(method::INBOUND, Duration::from_secs(2))
        .expect("verified message from sense-a2a send should reach host");
    let Frame::Request { params, .. } = frame else {
        panic!("expected request");
    };
    assert_eq!(params["transport"], "a2a");
    assert!(
        params["sender_external_id"]
            .as_str()
            .unwrap()
            .starts_with("did:key:z")
    );
    assert_eq!(params["content_blocks"][0]["text"], "hello peer via cli");

    // Plaintext key files remain forbidden in `send` subcommand too (#1692).
    let bad = std::process::Command::new(env!("CARGO_BIN_EXE_sense-a2a"))
        .args([
            "send",
            "--to",
            &format!("http://{listen}"),
            "--text",
            "nope",
            "--key-file",
            "/tmp/forbidden.json",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());

    sense.stop();
}

/// `doctor --probe` for a2a: the sense fetches its own agent card from its public address, as a
/// peer would, and it must name this sense's `did`.
#[test]
fn the_probe_fetches_its_own_card_from_its_public_address() {
    use ouro_sense_sdk::SenseHandler;
    use sense_a2a::{A2AHandler, ShutdownSignal};
    let me = A2AIdentity::generate().unwrap();
    let handler = A2AHandler::new(
        me.clone(),
        HashMap::new(),
        None,
        Arc::new(ShutdownSignal::default()),
        Arc::new(NullSink),
    );
    assert_eq!(
        handler.probe().unwrap_err().code,
        ouro_sense_sdk::code::UNSUPPORTED,
        "not serving yet"
    );

    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr().to_ip().unwrap());
    let card_did = Arc::new(Mutex::new(me.did.clone()));
    let served = Arc::clone(&card_did);
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let card = json!({"did": served.lock().unwrap().clone()}).to_string();
            let _ = req.respond(tiny_http::Response::from_string(card));
        }
    });
    handler.set_public_url(&base);
    assert_eq!(
        handler.probe().unwrap(),
        format!("peers reach this sense: its agent card at {base} answers")
    );
    *card_did.lock().unwrap() = "did:key:someone-else".into();
    assert!(
        handler
            .probe()
            .unwrap_err()
            .message
            .contains("serves another agent's card (did:key:someone-else)")
    );

    let unnamed = A2AHandler::new(
        me.clone(),
        HashMap::new(),
        None,
        Arc::new(ShutdownSignal::default()),
        Arc::new(NullSink),
    );
    unnamed.set_public_url("https://no-such-host.invalid:18921");
    assert_eq!(
        unnamed.probe().unwrap(),
        "peers' view unchecked: this machine can't resolve no-such-host.invalid, so it can't fetch its own card the way a peer does"
    );

    let gone = A2AHandler::new(
        me,
        HashMap::new(),
        None,
        Arc::new(ShutdownSignal::default()),
        Arc::new(NullSink),
    );
    gone.set_public_url("http://127.0.0.1:9");
    assert!(
        gone.probe()
            .unwrap_err()
            .message
            .starts_with("peers can't reach this sense")
    );
}
