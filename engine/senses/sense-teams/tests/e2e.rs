#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::*;
use ouro_sense_sdk::telemetry::NullSink;
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{
    ComposedUi, ContentBlock, Decision, HostMeta, InboundParams, Limits, OutboundKind,
    OutboundParams, UiAction, UiStyle,
};
use sense_teams::jwt::StaticKeySet;
use sense_teams::{StaticToken, TeamsConfig, TeamsSense};
use serde_json::Value;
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
    assert_eq!(posts[0].body["replyToId"], "e1");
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
