#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::*;
use ouro_sense_sdk::telemetry::{Level, NullSink};
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{
    ComposedUi, ContentBlock, Decision, HostMeta, InboundParams, Limits, MemorySink, OutboundKind,
    OutboundParams, UiAction, UiStyle,
};
use sense_teams::activity::Account;
use sense_teams::connector::ConversationRef;
use sense_teams::hub::MAX_CONVERSATIONS;
use sense_teams::jwt::StaticKeySet;
use sense_teams::{
    Hub, StaticToken, TeamsConfig, TeamsSense, bundle_state_dir, conversations_file_in,
    resolve_conversations_file,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const T: Duration = Duration::from_secs(10);

struct Stack {
    host: MockHost,
    sense: TeamsSense,
    fake: Fake,
    url: String,
    _staging: tempfile::TempDir,
}

fn stack() -> Stack {
    let (host, connector) = MockHost::new("secret", Limits::default(), true);
    let fake = Fake::start();
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = TeamsConfig::new(APP_ID, "127.0.0.1:0", staging.path().to_path_buf());
    cfg.allow_loopback_http = true;
    let sense = TeamsSense::start(
        cfg,
        "secret",
        Arc::new(connector),
        Arc::new(StaticKeySet::new(vec![key().jwk.clone()])),
        Arc::new(StaticToken("bot-token".into())),
        Arc::new(NullSink),
    )
    .unwrap();
    // Stopping a sense before its host handshake finishes leaves the client waiting on it.
    assert!(sense.client().wait_connected(T));
    let url = format!("http://{}/api/messages", sense.local_addr().unwrap());
    Stack {
        host,
        sense,
        fake,
        url,
        _staging: staging,
    }
}

fn webhook_post(url: &str, auth: Option<&str>, body: &Value) -> u16 {
    let mut req = ureq::post(url)
        .timeout(T)
        .set("Content-Type", "application/json");
    if let Some(a) = auth {
        req = req.set("Authorization", a);
    }
    match req.send_string(&body.to_string()) {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(s, _)) => s,
        Err(e) => panic!("transport error: {e}"),
    }
}

fn next_inbound(host: &MockHost) -> InboundParams {
    let frame = host.recv_method("sense.inbound", T).expect("inbound frame");
    let ouro_sense_sdk::Frame::Request { params, .. } = frame else {
        panic!("inbound is a request")
    };
    serde_json::from_value(params).expect("clean InboundParams")
}

fn outbound(text: &str, key: &str, ui: Option<ComposedUi>) -> OutboundParams {
    OutboundParams {
        in_reply_to: None,
        meta: HostMeta {
            nonce: String::new(),
            seq: 0,
        },
        idempotency_key: key.into(),
        transport: "teams".into(),
        conversation_id: "19:conv-1@thread.v2".into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: text.into(),
        composed_ui: ui,
        attachments: vec![],
    }
}

#[test]
fn signed_activity_reaches_host_and_reply_reaches_teams() {
    let s = stack();
    let act = message(&s.fake.url, "e1", "hello there");
    assert_eq!(webhook_post(&s.url, Some(&bearer(&s.fake.url)), &act), 200);
    let inbound = next_inbound(&s.host);
    assert_eq!(inbound.transport, "teams");
    assert_eq!(inbound.sender_external_id, "aad-user-1");
    assert_eq!(
        inbound.content_blocks,
        vec![ContentBlock::Text {
            text: "hello there".into()
        }]
    );

    // A webhook retry is absorbed.
    assert_eq!(webhook_post(&s.url, Some(&bearer(&s.fake.url)), &act), 200);

    let params = outbound("hi back", "o1", None);
    assert!(s.host.push("sense.outbound", &params, Some(900)));
    let posts = s.fake.wait_posts(1);
    assert_eq!(posts[0].body["text"], "hi back");
    assert!(
        posts[0].body.get("replyToId").is_none(),
        "a chat reply stays top-level"
    );
    assert_eq!(posts[0].auth.as_deref(), Some("Bearer bot-token"));
    s.sense.stop();
}

#[test]
fn bad_or_missing_token_never_reaches_the_host() {
    let s = stack();
    let act = message(&s.fake.url, "e2", "sneaky");
    assert_eq!(webhook_post(&s.url, None, &act), 401);
    let forged = sign_with(rogue_key(), "k1", &claims(&s.fake.url));
    assert_eq!(
        webhook_post(&s.url, Some(&format!("Bearer {forged}")), &act),
        401
    );
    assert!(
        s.host
            .recv_method("sense.inbound", Duration::from_millis(300))
            .is_none()
    );
    s.sense.stop();
}

#[test]
fn card_button_press_comes_back_as_approval_answer_with_same_digest() {
    let s = stack();
    let auth = bearer(&s.fake.url);
    assert_eq!(
        webhook_post(&s.url, Some(&auth), &message(&s.fake.url, "e3", "deploy?")),
        200
    );
    next_inbound(&s.host);

    let ui = ComposedUi {
        title: "Deploy?".into(),
        body: "Synthetic change".into(),
        facts: vec![],
        actions: vec![UiAction {
            id: "approve".into(),
            label: "Approve".into(),
            style: UiStyle::Primary,
            approval_digest: Some("digest-abc".into()),
        }],
    };
    assert!(
        s.host
            .push("sense.outbound", &outbound("", "o2", Some(ui)), Some(901))
    );
    let posts = s.fake.wait_posts(1);
    let data = posts[0].body["attachments"][0]["content"]["actions"][0]["data"].clone();

    let mut press = message(&s.fake.url, "e4", "");
    press["value"] = data;
    assert_eq!(webhook_post(&s.url, Some(&auth), &press), 200);
    let inbound = next_inbound(&s.host);
    assert_eq!(
        inbound.content_blocks,
        vec![ContentBlock::ApprovalAnswer {
            request_id: "approve".into(),
            digest: "digest-abc".into(),
            decision: Decision::Granted
        }]
    );
    s.sense.stop();
}

#[test]
fn conversations_file_enables_proactive_outbound_on_boot_and_persists_verified_inbound() {
    let (host, connector) = MockHost::new("secret", Limits::default(), true);
    let fake = Fake::start();
    let staging = tempfile::tempdir().unwrap();
    let conv_file = staging.path().join("conversations.json");
    let preseeded_id = "19:preseeded@thread.v2";
    std::fs::write(
        &conv_file,
        serde_json::json!({
            preseeded_id: {
                "service_url": fake.url,
                "bot_id": "28:bot-pre",
                "bot_name": "Agent",
                "tenant_id": "tenant-pre"
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut cfg = TeamsConfig::new(APP_ID, "127.0.0.1:0", staging.path().to_path_buf());
    cfg.allow_loopback_http = true;
    cfg.conversations_file = Some(conv_file.clone());
    let telemetry = Arc::new(MemorySink::default());
    let sense = TeamsSense::start(
        cfg,
        "secret",
        Arc::new(connector),
        Arc::new(StaticKeySet::new(vec![key().jwk.clone()])),
        Arc::new(StaticToken("bot-token".into())),
        Arc::clone(&telemetry) as Arc<dyn ouro_sense_sdk::TelemetrySink>,
    )
    .unwrap();
    let loaded: Vec<_> = telemetry
        .events()
        .into_iter()
        .filter(|e| e.name == "conversations_loaded")
        .collect();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].attrs["count"], 1);
    assert!(sense.client().wait_connected(T));
    let url = format!("http://{}/api/messages", sense.local_addr().unwrap());

    // Proactive outbound works IMMEDIATELY on boot without waiting for an inbound message.
    let mut proactive = outbound("proactive hello on boot", "pro-boot-1", None);
    proactive.conversation_id = preseeded_id.into();
    assert!(host.push("sense.outbound", &proactive, Some(905)));
    let posts = fake.wait_posts(1);
    assert_eq!(posts[0].body["text"], "proactive hello on boot");
    assert_eq!(posts[0].body["from"]["id"], "28:bot-pre");

    // Unauthenticated inbound webhook MUST NOT persist into conversations_file.
    let mut bad_act = message(&fake.url, "e-bad", "spoof");
    bad_act["conversation"]["id"] = serde_json::json!("19:untrusted@thread.v2");
    assert_eq!(webhook_post(&url, None, &bad_act), 401);

    // Verified inbound webhook atomically persists the newly seen conversation to disk.
    let act = message(&fake.url, "e-new", "hello verified");
    assert_eq!(webhook_post(&url, Some(&bearer(&fake.url)), &act), 200);
    next_inbound(&host);

    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&conv_file).unwrap()).unwrap();
    assert_eq!(saved[preseeded_id]["service_url"], fake.url);
    assert_eq!(saved["19:conv-1@thread.v2"]["service_url"], fake.url);
    assert_eq!(saved["19:conv-1@thread.v2"]["bot_id"], "28:bot-1");
    assert_eq!(saved["19:conv-1@thread.v2"]["tenant_id"], "tenant-1");
    assert!(saved.get("19:untrusted@thread.v2").is_none());

    sense.stop();
}

#[test]
fn conversations_persist_by_default_under_the_bundle_state_dir() {
    let bundle = tempfile::tempdir().unwrap();
    let state = bundle.path().join("state");
    let token = state.join("sense-tokens").join("teams.token");
    let socket = state.join("sense.sock");
    let default_file = conversations_file_in(&state);
    assert_eq!(
        default_file,
        state
            .join("senses")
            .join("teams")
            .join("conversations.json")
    );

    // The daemon's canonical token or socket path reveals the bundle state dir.
    assert_eq!(bundle_state_dir(Some(&token), None), Some(state.clone()));
    assert_eq!(bundle_state_dir(None, Some(&socket)), Some(state.clone()));
    assert_eq!(
        bundle_state_dir(Some(Path::new("t/teams.token")), Some(&socket)),
        Some(state.clone()),
        "a non-canonical token path falls back to the socket"
    );
    let elsewhere = bundle.path().join("tokens").join("teams.token");
    for (token, socket) in [
        (Some(elsewhere.as_path()), None),
        (Some(Path::new("sense-tokens/teams.token")), None),
        (None, Some(bundle.path().join("other.sock"))),
        (None, Some(bundle.path().join("run").join("sense.sock"))),
        (None, Some(PathBuf::from("sense.sock"))),
        (None, None),
    ] {
        assert_eq!(bundle_state_dir(token, socket.as_deref()), None);
    }

    // Precedence: explicit file, then --state-dir, then the bundle state dir.
    let explicit = bundle.path().join("mine.json");
    let custom_state = bundle.path().join("custom");
    let resolve = |e: Option<&Path>, sd: Option<&Path>, t: Option<&Path>| {
        resolve_conversations_file(e, sd, t, Some(&socket))
    };
    assert_eq!(
        resolve(Some(&explicit), Some(&custom_state), Some(&token)),
        Some(explicit.clone())
    );
    assert_eq!(
        resolve(None, Some(&custom_state), Some(&token)),
        Some(conversations_file_in(&custom_state))
    );
    assert_eq!(
        resolve(None, None, Some(&token)),
        Some(default_file.clone())
    );
    assert_eq!(
        resolve_conversations_file(None, None, Some(&elsewhere), None),
        None
    );

    // Without any state location the sense still runs, in memory, and says so.
    let (_host, connector) = MockHost::new("secret", Limits::default(), true);
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = TeamsConfig::new(APP_ID, "127.0.0.1:0", staging.path().to_path_buf());
    cfg.allow_loopback_http = true;
    let telemetry = Arc::new(MemorySink::default());
    let sense = TeamsSense::start(
        cfg,
        "secret",
        Arc::new(connector),
        Arc::new(StaticKeySet::new(vec![key().jwk.clone()])),
        Arc::new(StaticToken("bot-token".into())),
        Arc::clone(&telemetry) as Arc<dyn ouro_sense_sdk::TelemetrySink>,
    )
    .unwrap();
    let warned: Vec<_> = telemetry
        .events()
        .into_iter()
        .filter(|e| e.name == "conversations_not_persisted")
        .collect();
    assert_eq!(warned.len(), 1);
    assert_eq!(warned[0].level, Level::Warn);
    assert!(sense.client().wait_connected(T));
    sense.stop();
}

#[test]
fn conversations_file_is_bounded_like_the_in_memory_map() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("conversations.json");
    let seeded: serde_json::Map<String, Value> = (0..=MAX_CONVERSATIONS)
        .map(|i| {
            (
                format!("19:c{i:05}@thread.v2"),
                serde_json::json!({"service_url": "https://smba.trafficmanager.net/amer/"}),
            )
        })
        .collect();
    std::fs::write(&file, Value::Object(seeded).to_string()).unwrap();
    let hub = Hub::with_conversations_file(file.clone(), false, Some("28:bot")).unwrap();
    assert_eq!(hub.persisted_count(), MAX_CONVERSATIONS);
    assert!(hub.conversation("19:c00000@thread.v2").is_none());
    assert!(hub.conversation("19:c00001@thread.v2").is_some());

    hub.remember_verified(
        "19:new@thread.v2",
        ConversationRef {
            service_url: "https://smba.trafficmanager.net/emea/".into(),
            bot: Account {
                id: "28:bot".into(),
                name: None,
                aad_object_id: None,
            },
            user: Account::default(),
        },
        Some("tenant-1"),
    )
    .unwrap();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let saved = saved.as_object().unwrap();
    assert_eq!(saved.len(), MAX_CONVERSATIONS);
    assert!(saved.contains_key("19:new@thread.v2"));
    assert!(!saved.contains_key("19:c00001@thread.v2"), "oldest dropped");
    assert!(saved.contains_key("19:c00002@thread.v2"));
}

fn get_health(addr: std::net::SocketAddr) -> Result<(u16, Value), String> {
    let url = format!("http://{addr}/health");
    match ureq::get(&url).call() {
        Ok(resp) => {
            if resp.content_type() != "application/json" {
                return Err(format!(
                    "expected application/json, got {}",
                    resp.content_type()
                ));
            }
            let status = resp.status();
            let text = resp.into_string().map_err(|e| e.to_string())?;
            let json = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            Ok((status, json))
        }
        Err(ureq::Error::Status(status, resp)) => {
            if resp.content_type() != "application/json" {
                return Err(format!(
                    "expected application/json, got {}",
                    resp.content_type()
                ));
            }
            let text = resp.into_string().map_err(|e| e.to_string())?;
            let json = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            Ok((status, json))
        }
        Err(e) => Err(format!("GET /health failed: {e}")),
    }
}

#[test]
fn health_endpoint_tracks_connector_and_token_failures_with_recovery_and_secret_redaction() {
    use ouro_sense_sdk::{Frame, code};
    use sense_teams::{SendHealth, TokenProvider};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FlakyToken {
        fail: AtomicBool,
        secret: String,
    }
    impl TokenProvider for FlakyToken {
        fn token(&self) -> Result<String, String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(format!(
                    "token endpoint answered 401: client_secret={} Bearer leaked_tok_999",
                    self.secret
                ));
            }
            Ok("bot-token".into())
        }
    }

    let app_secret = "teams-super-secret-app-key-777";
    let (host, connector) = MockHost::new("sense-secret-888", Limits::default(), true);
    let fake = Fake::start();
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = TeamsConfig::new(APP_ID, "127.0.0.1:0", staging.path().to_path_buf());
    cfg.allow_loopback_http = true;
    cfg.redact_secrets.push(app_secret.into());
    let tokens = Arc::new(FlakyToken {
        fail: AtomicBool::new(false),
        secret: app_secret.into(),
    });
    let sense = TeamsSense::start(
        cfg,
        "sense-secret-888",
        Arc::new(connector),
        Arc::new(StaticKeySet::new(vec![key().jwk.clone()])),
        tokens.clone(),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(T));
    let listen = sense.local_addr().unwrap();
    let url = format!("http://{listen}/api/messages");

    // Seed conversation via verified inbound activity.
    assert_eq!(
        webhook_post(
            &url,
            Some(&bearer(&fake.url)),
            &message(&fake.url, "h1", "hi")
        ),
        200
    );
    next_inbound(&host);

    // 1. Initially 200 OK with 0 consecutive failures.
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["consecutive_send_failures"], 0);
    assert!(body["last_success_ms"].is_null());
    assert!(body.get("last_error").is_none());

    // Non-GET /health returns 405.
    assert_eq!(
        webhook_post(
            &format!("http://{listen}/health"),
            None,
            &serde_json::json!({})
        ),
        405
    );

    // 2. First connector 500 echoes secret + bearer + JWT -> health stays 200 with count 1 and redacts all secrets.
    let fake_jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.sig_secret_value_12345";
    fake.fail_next_with_body(
        500,
        None,
        &serde_json::json!({
            "error": {
                "message": format!("upstream failed with {app_secret} Bearer bot_tok_abc {fake_jwt}")
            }
        })
        .to_string(),
    );
    assert!(host.push(
        "sense.outbound",
        &outbound("try 1", "hf-1", None),
        Some(910)
    ));
    let Frame::Response {
        id: 910,
        outcome: Err(err1),
    } = host.recv(T).unwrap()
    else {
        panic!("expected retryable error");
    };
    assert_eq!(err1.code, code::RETRYABLE);
    assert!(!err1.message.contains(app_secret));
    assert!(!err1.message.contains("bot_tok_abc"));
    assert!(!err1.message.contains(fake_jwt));

    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["consecutive_send_failures"], 1);
    let last_err = body["last_error"].as_str().unwrap();
    assert!(!last_err.contains(app_secret), "leaked secret: {last_err}");
    assert!(
        !last_err.contains("bot_tok_abc"),
        "leaked bearer: {last_err}"
    );
    assert!(!last_err.contains(fake_jwt), "leaked jwt: {last_err}");
    assert!(last_err.contains("[REDACTED]"));

    // 3. Second consecutive failure (token outage) flips /health to 503 Service Unavailable.
    tokens.fail.store(true, Ordering::SeqCst);
    assert!(host.push(
        "sense.outbound",
        &outbound("try 2", "hf-2", None),
        Some(911)
    ));
    let Frame::Response {
        id: 911,
        outcome: Err(err2),
    } = host.recv(T).unwrap()
    else {
        panic!("expected token error");
    };
    assert_eq!(err2.code, code::RETRYABLE);
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 503);
    assert_eq!(body["ok"], false);
    assert_eq!(body["consecutive_send_failures"], 2);
    assert!(body["last_failure_ms"].as_u64().is_some());
    let tok_err = body["last_error"].as_str().unwrap();
    assert!(!tok_err.contains(app_secret), "leaked secret: {tok_err}");
    assert!(
        !tok_err.contains("leaked_tok_999"),
        "leaked bearer: {tok_err}"
    );
    assert!(tok_err.contains("[REDACTED]"));

    // 4. Subsequent successful send resets /health immediately to 200 OK and clears last_error.
    tokens.fail.store(false, Ordering::SeqCst);
    assert!(host.push(
        "sense.outbound",
        &outbound("try 3", "hf-3", None),
        Some(912)
    ));
    let Frame::Response {
        id: 912,
        outcome: Ok(_),
    } = host.recv(T).unwrap()
    else {
        panic!("expected ok receipt");
    };
    let (status, body) = get_health(listen).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["consecutive_send_failures"], 0);
    assert!(body.get("last_error").is_none());
    assert!(body["last_success_ms"].as_u64().is_some());

    // Direct SendHealth unit check for query/form secrets & JWTs.
    let direct = SendHealth::new();
    direct.register_secret("my-secret");
    direct.record_failure(
        100,
        "err access_token=abc123&client_secret=xyz987 my-secret eyJhbGciOiJIUzI1NiJ9.eyJ4IjoxfQ.abcdef123456",
    );
    let msg = direct.snapshot().last_error.unwrap();
    assert!(!msg.contains("abc123") && !msg.contains("xyz987") && !msg.contains("my-secret"));
    assert!(!msg.contains("abcdef123456"));

    sense.stop();
}

#[test]
fn typing_keepalive_cleans_up_on_host_disconnect() {
    use ouro_sense_sdk::{TypingParams, TypingState};
    use sense_teams::OutboundConfig;

    let (host, connector) = MockHost::new("secret", Limits::default(), true);
    let connector_handle = connector.share();
    let fake = Fake::start();
    let staging = tempfile::tempdir().unwrap();
    let mut cfg = TeamsConfig::new(APP_ID, "127.0.0.1:0", staging.path().to_path_buf());
    cfg.allow_loopback_http = true;
    cfg.outbound = OutboundConfig {
        typing_refresh_ms: 400,
        ..OutboundConfig::default()
    };
    let sense = TeamsSense::start(
        cfg,
        "secret",
        Arc::new(connector),
        Arc::new(StaticKeySet::new(vec![key().jwk.clone()])),
        Arc::new(StaticToken("bot-token".into())),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(T));
    let url = format!("http://{}/api/messages", sense.local_addr().unwrap());

    assert_eq!(
        webhook_post(
            &url,
            Some(&bearer(&fake.url)),
            &message(&fake.url, "t1", "hi")
        ),
        200
    );
    next_inbound(&host);

    let tp = TypingParams {
        meta: HostMeta {
            nonce: String::new(),
            seq: 0,
        },
        transport: "teams".into(),
        conversation_id: "19:conv-1@thread.v2".into(),
        thread_id: None,
        state: TypingState::Start,
    };
    assert!(host.push("sense.typing", &tp, None));
    assert!(
        fake.wait_posts(2)
            .iter()
            .filter(|p| p.body["type"] == "typing")
            .count()
            >= 2,
        "typing keepalive should refresh while host is connected"
    );

    // Simulate host crash/disconnect; upkeep thread must clear typing keepalives cleanly.
    MockHost::refuse_next(&connector_handle, 99);
    host.drop_connection();
    for _ in 0..120 {
        if sense.client().health().0 == ouro_sense_sdk::HealthStatus::Error {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        sense.client().health().0,
        ouro_sense_sdk::HealthStatus::Error
    );
    // Wait past one 500ms upkeep cycle so stop_all_typing() has definitely run.
    std::thread::sleep(Duration::from_millis(700));
    let count_after_disconnect = fake
        .posts()
        .iter()
        .filter(|p| p.body["type"] == "typing")
        .count();
    std::thread::sleep(Duration::from_millis(1_100));
    let count_later = fake
        .posts()
        .iter()
        .filter(|p| p.body["type"] == "typing")
        .count();
    assert_eq!(
        count_after_disconnect, count_later,
        "typing keepalives must stop after host disconnect"
    );

    sense.stop();
}
