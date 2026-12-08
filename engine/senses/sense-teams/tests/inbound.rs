#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::*;
use ouro_sense_sdk::telemetry::NullSink;
use ouro_sense_sdk::{ClientError, ContentBlock, Decision, InboundAck, InboundParams};
use sense_teams::card::ApprovalChoice;
use sense_teams::jwt::{JwtValidator, StaticKeySet};
use sense_teams::{Hub, InboundSink, Stager, StagerConfig, StaticToken, Webhook, WebhookConfig};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Sink {
    events: Mutex<Vec<InboundParams>>,
    saturated: AtomicBool,
}

impl InboundSink for Sink {
    fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        if self.saturated.load(Ordering::SeqCst) {
            return Err(ClientError::Backpressure);
        }
        self.events.lock().unwrap().push(params.clone());
        Ok(InboundAck {
            accepted: true,
            duplicate: false,
            seq: Some(1),
        })
    }
}

impl Sink {
    fn wait_events(&self, n: usize) -> Vec<InboundParams> {
        for _ in 0..200 {
            let e = self.events.lock().unwrap().clone();
            if e.len() >= n {
                return e;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        self.events.lock().unwrap().clone()
    }
}

struct Rig {
    webhook: Webhook,
    sink: Arc<Sink>,
    hub: Arc<Hub>,
    staging: tempfile::TempDir,
}

fn rig(tenants: &[&str], loopback: bool, max_bytes: u64) -> Rig {
    let staging = tempfile::tempdir().unwrap();
    let hub = Arc::new(Hub::new());
    let sink = Arc::new(Sink::default());
    let mut sc = StagerConfig::new(staging.path().to_path_buf());
    sc.allow_loopback_http = true;
    sc.max_bytes = max_bytes;
    let webhook = Webhook::new(
        JwtValidator::new(Arc::new(StaticKeySet::new(vec![key().jwk.clone()])), APP_ID),
        WebhookConfig {
            allowed_tenants: tenants.iter().map(|t| (*t).into()).collect(),
            allow_loopback_http: loopback,
        },
        Arc::clone(&hub),
        Arc::new(Stager::new(sc, Arc::new(StaticToken("bot-token".into())))),
        sink.clone(),
        Arc::new(NullSink),
    );
    Rig {
        webhook,
        sink,
        hub,
        staging,
    }
}

fn post(r: &Rig, act: &Value) -> sense_teams::Reply {
    let svc = act["serviceUrl"].as_str().unwrap().to_string();
    r.webhook
        .handle(Some(&bearer(&svc)), act.to_string().as_bytes())
}

const SVC: &str = "http://127.0.0.1:9";

#[test]
fn text_message_becomes_clean_inbound_with_mention_stripped() {
    let r = rig(&[], true, 1 << 20);
    let mut act = message(SVC, "a1", "<at>Bot</at> what is <at>Pat</at> doing?");
    act["entities"] = json!([
        {"type": "mention", "text": "<at>Bot</at>", "mentioned": {"id": "28:bot-1", "name": "Bot"}},
        {"type": "mention", "text": "<at>Pat</at>", "mentioned": {"id": "29:pat", "name": "Pat"}},
    ]);
    assert_eq!(post(&r, &act).status, 200);
    let ev = r.sink.wait_events(1);
    assert_eq!(ev.len(), 1);
    let p = &ev[0];
    assert_eq!(p.transport, "teams");
    assert_eq!(p.sender_external_id, "aad-user-1");
    assert_eq!(p.conversation_id, "19:conv-1@thread.v2");
    assert_eq!(p.idempotency_key, "teams:19:conv-1@thread.v2:a1");
    assert_eq!(p.sent_at, 1_893_553_445_678);
    assert_eq!(p.thread_id, None);
    assert_eq!(
        p.content_blocks,
        vec![ContentBlock::Text {
            text: "what is @Pat doing?".into()
        }]
    );
    assert_eq!(p.transport_meta["bot_mentioned"], true);
    assert_eq!(p.transport_meta["tenant_id"], "tenant-1");
    assert!(p.attachments.is_empty());
}

#[test]
fn reply_to_id_becomes_thread_and_reply_target() {
    let r = rig(&[], true, 1 << 20);
    let mut act = message(SVC, "a2", "following up");
    act["replyToId"] = json!("root-9");
    post(&r, &act);
    let ev = r.sink.wait_events(1);
    assert_eq!(ev[0].thread_id.as_deref(), Some("root-9"));
    assert_eq!(
        r.hub
            .reply_to("19:conv-1@thread.v2", Some("root-9"))
            .as_deref(),
        Some("a2")
    );
}

#[test]
fn reaction_maps_to_canonical_name() {
    let r = rig(&[], true, 1 << 20);
    let mut act = message(SVC, "a3", "");
    act["type"] = json!("messageReaction");
    act["replyToId"] = json!("bot-msg-1");
    act["reactionsAdded"] = json!([{"type": "like"}, {"type": "customthing"}]);
    act.as_object_mut().unwrap().remove("text");
    assert_eq!(post(&r, &act).status, 200);
    let ev = r.sink.wait_events(1);
    assert_eq!(
        ev[0].content_blocks,
        vec![
            ContentBlock::Reaction {
                target_external_id: "bot-msg-1".into(),
                name: "thumbs_up".into()
            },
            ContentBlock::Reaction {
                target_external_id: "bot-msg-1".into(),
                name: "customthing".into()
            },
        ]
    );
}

#[test]
fn typing_and_conversation_updates_are_ignored_but_acknowledged() {
    let r = rig(&[], true, 1 << 20);
    for kind in ["typing", "conversationUpdate", "installationUpdate"] {
        let mut act = message(SVC, "u1", "");
        act["type"] = json!(kind);
        assert_eq!(post(&r, &act).status, 200);
    }
    assert!(r.sink.events.lock().unwrap().is_empty());
    assert!(
        r.hub.conversation("19:conv-1@thread.v2").is_some(),
        "service url learned"
    );
}

#[test]
fn attachments_are_staged_with_cap_and_allowlist() {
    let fake = Fake::start();
    fake.serve_file("/files/report.pdf", b"%PDF-synthetic");
    fake.serve_file("/files/tool.exe", b"MZ");
    fake.serve_file("/files/big.png", &[0u8; 4096]);
    fake.serve_file("/v3/attachments/img1/views/original", b"\x89PNGsynthetic");
    let r = rig(&[], true, 1024);
    let mut act = message(&fake.url, "att1", "see files");
    act["attachments"] = json!([
        {"contentType": "text/html", "content": "<p>see files</p>"},
        {"contentType": "application/vnd.microsoft.teams.file.download.info", "name": "report.pdf",
         "content": {"downloadUrl": format!("{}/files/report.pdf", fake.url), "fileType": "pdf"}},
        {"contentType": "application/vnd.microsoft.teams.file.download.info", "name": "tool.exe",
         "content": {"downloadUrl": format!("{}/files/tool.exe", fake.url), "fileType": "exe"}},
        {"contentType": "image/png", "name": "big.png", "contentUrl": format!("{}/files/big.png", fake.url)},
        {"contentType": "image/png", "name": "shot.png",
         "contentUrl": format!("{}/v3/attachments/img1/views/original", fake.url)},
    ]);
    assert_eq!(post(&r, &act).status, 200);
    let ev = r.sink.wait_events(1);
    let p = &ev[0];
    let names: Vec<_> = p
        .attachments
        .iter()
        .map(|a| a.name.clone().unwrap())
        .collect();
    assert_eq!(names, ["report.pdf", "shot.png"]);
    let pdf = &p.attachments[0];
    assert_eq!(pdf.handle, "attachment:teams:att1-0");
    assert_eq!(pdf.mime, "application/pdf");
    assert_eq!(pdf.bytes, 14);
    let path = pdf.path.clone().unwrap();
    assert!(path.starts_with(r.staging.path().to_str().unwrap()));
    assert_eq!(std::fs::read(&path).unwrap(), b"%PDF-synthetic");
    let errors = p.transport_meta["attachment_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2);
    assert!(
        errors[0]["reason"]
            .as_str()
            .unwrap()
            .contains("not allowed")
    );
    assert!(
        errors[1]["reason"]
            .as_str()
            .unwrap()
            .contains("larger than")
    );
    // No raw URL is forwarded anywhere in the event.
    assert!(!serde_json::to_string(p).unwrap().contains(&fake.url));
    // Only the connector-hosted inline image gets the bot token; file downloads do not.
    let gets = fake.requests.lock().unwrap().clone();
    let auth_of = |suffix: &str| {
        gets.iter()
            .find(|g| g.path.ends_with(suffix))
            .map(|g| g.auth.clone())
    };
    assert_eq!(auth_of("report.pdf"), Some(None));
    assert_eq!(auth_of("original"), Some(Some("Bearer bot-token".into())));
}

#[test]
fn attachment_only_message_still_reaches_the_host() {
    let fake = Fake::start();
    fake.serve_file("/files/n.txt", b"hello");
    let r = rig(&[], true, 1 << 20);
    let mut act = message(&fake.url, "att2", "");
    act["attachments"] = json!([
        {"contentType": "application/vnd.microsoft.teams.file.download.info", "name": "n.txt",
         "content": {"downloadUrl": format!("{}/files/n.txt", fake.url), "fileType": "txt"}},
    ]);
    post(&r, &act);
    let ev = r.sink.wait_events(1);
    assert_eq!(ev[0].attachments.len(), 1);
    assert_eq!(ev[0].content_blocks.len(), 1);
}

#[test]
fn redelivered_activity_is_forwarded_once() {
    let r = rig(&[], true, 1 << 20);
    let act = message(SVC, "dup1", "hello");
    assert_eq!(post(&r, &act).status, 200);
    assert_eq!(post(&r, &act).status, 200);
    assert_eq!(r.sink.events.lock().unwrap().len(), 1);
    let other = message(SVC, "dup2", "hello");
    post(&r, &other);
    assert_eq!(r.sink.events.lock().unwrap().len(), 2);
}

#[test]
fn backpressure_answers_429_and_a_retry_is_accepted_later() {
    let r = rig(&[], true, 1 << 20);
    r.sink.saturated.store(true, Ordering::SeqCst);
    let act = message(SVC, "bp1", "hello");
    let reply = post(&r, &act);
    assert_eq!(reply.status, 429);
    assert_eq!(reply.retry_after_secs, Some(1));
    r.sink.saturated.store(false, Ordering::SeqCst);
    assert_eq!(post(&r, &act).status, 200);
    assert_eq!(r.sink.events.lock().unwrap().len(), 1);
}

#[test]
fn unauthenticated_and_forbidden_requests_are_rejected() {
    let r = rig(&["tenant-1"], false, 1 << 20);
    let act = message("https://smba.example.test/", "x1", "hi");
    let body = act.to_string();
    assert_eq!(r.webhook.handle(None, body.as_bytes()).status, 401);
    let wrong_service = bearer("https://other.example.test/");
    assert_eq!(
        r.webhook
            .handle(Some(&wrong_service), body.as_bytes())
            .status,
        401
    );
    assert_eq!(
        r.webhook
            .handle(Some(&bearer("https://smba.example.test/")), b"{not json")
            .status,
        400
    );
    assert_eq!(post(&r, &act).status, 200);

    let mut foreign = message("https://smba.example.test/", "x2", "hi");
    foreign["channelData"] = json!({"tenant": {"id": "tenant-evil"}});
    assert_eq!(post(&r, &foreign).status, 403);

    // Plain http service urls are refused unless loopback is explicitly allowed.
    let http = message("http://127.0.0.1:9", "x3", "hi");
    assert_eq!(post(&r, &http).status, 403);
    assert_eq!(r.sink.events.lock().unwrap().len(), 1);

    // SSRF guard rejects private, loopback, and cloud-metadata HTTPS URLs when loopback is off.
    for bad in [
        "https://169.254.169.254/latest/meta-data/",
        "https://127.0.0.1/secret",
        "https://10.0.0.1/internal",
        "https://metadata.google.internal/computeMetadata/v1/",
    ] {
        assert!(
            !sense_teams::activity::url_allowed(bad, false),
            "must block {bad}"
        );
    }

    // Extreme RFC 3339 timestamps return None without arithmetic overflow panics.
    assert_eq!(
        sense_teams::activity::parse_rfc3339_ms("999999999999-01-01T00:00:00Z"),
        None
    );
}

#[test]
fn card_press_round_trips_as_approval_answer() {
    let r = rig(&[], true, 1 << 20);
    let mut act = message(SVC, "c1", "");
    act["value"] = json!({"action_id": "deny", "approval_digest": "d1g3st", "decision": "denied"});
    assert_eq!(post(&r, &act).status, 200);
    let ev = r.sink.wait_events(1);
    assert_eq!(
        ev[0].content_blocks,
        vec![ContentBlock::ApprovalAnswer {
            request_id: "deny".into(),
            digest: "d1g3st".into(),
            decision: Decision::Denied
        }]
    );
    let mut invoke = message(SVC, "c2", "");
    invoke["type"] = json!("invoke");
    invoke["name"] = json!("adaptiveCard/action");
    invoke["value"] = json!({"action": {"type": "Action.Submit", "data": {"action_id": "approve", "approval_digest": "d1g3st"}}});
    let reply = post(&r, &invoke);
    assert_eq!(reply.status, 200);
    assert!(reply.body.unwrap().contains("\"statusCode\":200"));
    let ev = r.sink.wait_events(2);
    assert_eq!(
        ev[1].content_blocks,
        vec![ContentBlock::ApprovalAnswer {
            request_id: "approve".into(),
            digest: "d1g3st".into(),
            decision: Decision::Granted
        }]
    );
}

#[test]
fn numbered_reply_answers_an_offered_option_once() {
    let r = rig(&[], true, 1 << 20);
    r.hub.offer_options(
        "19:conv-1@thread.v2",
        vec![
            Some(ApprovalChoice {
                action_id: "approve".into(),
                digest: "dg".into(),
                decision: Decision::Granted,
            }),
            Some(ApprovalChoice {
                action_id: "deny".into(),
                digest: "dg".into(),
                decision: Decision::Denied,
            }),
        ],
    );
    post(&r, &message(SVC, "n1", "2"));
    post(&r, &message(SVC, "n2", "2"));
    let ev = r.sink.wait_events(2);
    assert!(matches!(
        &ev[0].content_blocks[0],
        ContentBlock::ApprovalAnswer {
            decision: Decision::Denied,
            ..
        }
    ));
    assert_eq!(
        ev[1].content_blocks,
        vec![ContentBlock::Text { text: "2".into() }],
        "options are single-use"
    );
}
