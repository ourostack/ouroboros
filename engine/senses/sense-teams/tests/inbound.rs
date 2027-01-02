use crate::common::*;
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
    // Channel posts thread by their root; chats stay one conversation (see teams_delight.rs).
    act["conversation"]["conversationType"] = json!("channel");
    act["replyToId"] = json!("root-9");
    post(&r, &act);
    let ev = r.sink.wait_events(1);
    assert_eq!(ev[0].thread_id.as_deref(), Some("root-9"));
    assert_eq!(ev[0].transport_meta["message_id"], "a2");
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
fn attachments_of_any_type_are_staged_within_the_cap() {
    let fake = Fake::start();
    fake.serve_file("/files/report.pdf", b"%PDF-synthetic");
    fake.serve_file("/files/tool.exe", b"MZ");
    fake.serve_file("/files/big.png", &[0u8; 4096]);
    fake.serve_file(
        "/v3/attachments/img1/views/original",
        b"\x89PNG\r\n\x1a\nsynthetic",
    );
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
    assert_eq!(names, ["report.pdf", "tool.exe", "shot.png"]);
    let pdf = &p.attachments[0];
    assert_eq!(pdf.handle, "attachment:teams:att1-0");
    assert_eq!(pdf.mime, "application/pdf");
    assert_eq!(pdf.bytes, 14);
    let path = pdf.path.clone().unwrap();
    assert!(path.starts_with(r.staging.path().to_str().unwrap()));
    assert_eq!(std::fs::read(&path).unwrap(), b"%PDF-synthetic");
    let errors = p.transport_meta["attachment_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0]["reason"]
            .as_str()
            .unwrap()
            .contains("larger than")
    );
    // No raw URL is forwarded anywhere in the event, apart from where the chat itself is.
    let mut said = p.clone();
    let route = said.transport_meta["route"].take();
    assert_eq!(route["service_url"], fake.url);
    assert!(!serde_json::to_string(&said).unwrap().contains(&fake.url));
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
    assert_eq!(ev[0].transport_meta["attachment_placeholder"], true);
    act["id"] = json!("captioned");
    act["text"] = json!("[attachment]");
    post(&r, &act);
    let ev = r.sink.wait_events(2);
    assert_ne!(ev[1].transport_meta["attachment_placeholder"], true);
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

#[test]
fn inline_images_stage_wildcard_mimes_magic_bytes_html_img_and_401_retry() {
    use sense_teams::TokenProvider;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RotatingToken(AtomicUsize);
    impl TokenProvider for RotatingToken {
        fn token(&self) -> Result<String, String> {
            Ok(format!("tok-{}", self.0.load(Ordering::SeqCst)))
        }
        fn invalidate(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let fake = Fake::start();
    // Real magic headers for PNG, JPEG, WebP, GIF, PDF, plus an executable disguised as image/*.
    fake.serve_file(
        "/v3/attachments/img-png/views/original",
        b"\x89PNG\r\n\x1a\npayload",
    );
    fake.serve_file(
        "/v3/attachments/img-jpg/views/original",
        &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10],
    );
    fake.serve_file(
        "/v3/attachments/img-webp/views/original",
        b"RIFF\x24\x00\x00\x00WEBPdata",
    );
    fake.serve_file("/v3/attachments/img-gif/views/original", b"GIF89a\x01\x00");
    fake.serve_file("/files/deck.pdf", b"%PDF-1.7\nbody");
    fake.serve_file(
        "/v3/attachments/fake-img/views/original",
        b"MZ\x90\x00not-an-image",
    );
    // First GET returns 401 -> stager invalidates token and retries with refreshed token.
    fake.fail_next_get(401);

    let staging = tempfile::tempdir().unwrap();
    let hub = Arc::new(Hub::new());
    let sink = Arc::new(Sink::default());
    let mut sc = StagerConfig::new(staging.path().to_path_buf());
    sc.allow_loopback_http = true;
    let tokens = Arc::new(RotatingToken(AtomicUsize::new(1)));
    let webhook = Webhook::new(
        JwtValidator::new(Arc::new(StaticKeySet::new(vec![key().jwk.clone()])), APP_ID),
        WebhookConfig {
            allowed_tenants: vec![],
            allow_loopback_http: true,
        },
        Arc::clone(&hub),
        Arc::new(Stager::new(sc, tokens.clone())),
        sink.clone(),
        Arc::new(NullSink),
    );

    let mut act = message(&fake.url, "img-all", "check these screenshots");
    act["attachments"] = json!([
        // Inline PNG with Teams' literal `image/*` wildcard and no filename.
        {"contentType": "image/*", "contentUrl": format!("{}/v3/attachments/img-png/views/original", fake.url)},
        // Mislabeled `image/png; charset=utf-8` whose real bytes are JPEG.
        {"contentType": "image/png; charset=utf-8", "name": "photo.jpg",
         "contentUrl": format!("{}/v3/attachments/img-jpg/views/original", fake.url)},
        // Inline GIF with uppercase MIME.
        {"contentType": "IMAGE/GIF", "name": "anim.gif",
         "contentUrl": format!("{}/v3/attachments/img-gif/views/original", fake.url)},
        // File download missing `fileType` — falls back to filename extension + magic bytes.
        {"contentType": "application/vnd.microsoft.teams.file.download.info", "name": "deck.pdf",
         "content": {"downloadUrl": format!("{}/files/deck.pdf", fake.url)}},
        // Inline WebP embedded ONLY in `text/html` `<img src="...">` (plus a duplicate PNG that must not be fetched twice).
        {"contentType": "text/html",
         "content": format!(
             "<p><img src=\"{}/v3/attachments/img-webp/views/original\"><img src=\"{}/v3/attachments/img-png/views/original\"></p>",
             fake.url, fake.url
         )},
        // Executable disguised as `image/*` must be rejected after magic inspection.
        {"contentType": "image/*", "contentUrl": format!("{}/v3/attachments/fake-img/views/original", fake.url)},
    ]);

    let reply = webhook.handle(Some(&bearer(&fake.url)), act.to_string().as_bytes());
    assert_eq!(reply.status, 200);
    let ev = sink.wait_events(1);
    assert_eq!(ev.len(), 1);
    let p = &ev[0];

    let mimes: Vec<&str> = p.attachments.iter().map(|a| a.mime.as_str()).collect();
    assert_eq!(
        mimes,
        vec![
            "image/png",
            "image/jpeg",
            "image/gif",
            "application/pdf",
            "image/webp"
        ]
    );
    assert!(
        p.attachments[0].name.as_deref().unwrap().ends_with(".png"),
        "unnamed wildcard image gets .png extension: {:?}",
        p.attachments[0].name
    );
    assert!(p.attachments[4].name.as_deref().unwrap().ends_with(".webp"));
    for att in &p.attachments {
        let path = att.path.as_deref().expect("staged path");
        assert!(std::path::Path::new(path).is_file());
    }
    // Disguised executable rejected cleanly into attachment_errors.
    let errs = p.transport_meta["attachment_errors"].as_array().unwrap();
    assert_eq!(errs.len(), 1);
    assert_eq!(
        errs[0]["reason"],
        "its content is not the image/* it claims to be"
    );
    // 401 triggered a single token refresh.
    assert_eq!(tokens.0.load(Ordering::SeqCst), 2);
}

#[test]
fn reactions_avoid_message_id_collision_and_suppress_blank_turns() {
    let r = rig(&[], true, 1 << 20);

    // 1. User sends message with id "msg-42".
    let user_msg = message(SVC, "msg-42", "hello team");
    assert_eq!(post(&r, &user_msg).status, 200);
    assert_eq!(r.sink.wait_events(1).len(), 1);

    // 2. Reaction reusing the SAME activity id "msg-42" (real Teams behavior) is NOT dropped as a
    //    duplicate of the message.
    let mut rxn_like = message(SVC, "msg-42", "");
    rxn_like["type"] = json!("messageReaction");
    rxn_like["replyToId"] = json!("msg-42");
    rxn_like["reactionsAdded"] = json!([{"type": "like"}]);
    rxn_like.as_object_mut().unwrap().remove("text");
    assert_eq!(post(&r, &rxn_like).status, 200);
    assert_eq!(r.sink.wait_events(2).len(), 2);

    // Exact retry of the same reaction IS deduplicated.
    assert_eq!(post(&r, &rxn_like).status, 200);
    assert_eq!(r.sink.events.lock().unwrap().len(), 2);

    // Distinct reaction ("heart") on the same message id "msg-42" IS delivered.
    let mut rxn_heart = rxn_like.clone();
    rxn_heart["reactionsAdded"] = json!([{"type": "heart"}]);
    assert_eq!(post(&r, &rxn_heart).status, 200);
    assert_eq!(r.sink.wait_events(3).len(), 3);

    // 3. Removal-only reaction produces ZERO inbound events (no spurious blank turn).
    let mut rxn_removed = message(SVC, "msg-42", "");
    rxn_removed["type"] = json!("messageReaction");
    rxn_removed["replyToId"] = json!("msg-42");
    rxn_removed["reactionsAdded"] = json!([]);
    rxn_removed["reactionsRemoved"] = json!([{"type": "like"}]);
    rxn_removed.as_object_mut().unwrap().remove("text");
    assert_eq!(post(&r, &rxn_removed).status, 200);

    // 4. Empty reaction kind & mention-only / zero-width-space messages produce ZERO turns.
    let mut rxn_blank = message(SVC, "msg-42", "");
    rxn_blank["type"] = json!("messageReaction");
    rxn_blank["replyToId"] = json!("msg-42");
    rxn_blank["reactionsAdded"] = json!([{"type": "   "}]);
    rxn_blank.as_object_mut().unwrap().remove("text");
    assert_eq!(post(&r, &rxn_blank).status, 200);

    let mut mention_only = message(SVC, "blank-1", "<at>Bot</at>\u{200b}  \u{feff}");
    mention_only["entities"] = json!([
        {"type": "mention", "text": "<at>Bot</at>", "mentioned": {"id": "28:bot-1", "name": "Bot"}},
    ]);
    assert_eq!(post(&r, &mention_only).status, 200);

    // Still only 3 events total (message + like + heart).
    assert_eq!(r.sink.events.lock().unwrap().len(), 3);
}

/// The html Teams writes for a smiley: the shape captured in
/// <https://github.com/NousResearch/hermes-agent/pull/100699>, `src` on the test's own server.
fn smiley(kind: &str, src: &str, alt: &str) -> String {
    format!(
        r#"<span title="Oui" class="animated-emoticon-20-yes" itemscope=""><img itemscope="" itemtype="http://schema.skype.com/{kind}" itemid="yes" src="{src}/20_f.png" title="Oui" alt="{alt}" style="width:20px; height:20px"></span>"#
    )
}

#[test]
fn a_teams_smiley_is_words_where_it_was_written_and_never_a_picture() {
    let fake = Fake::start();
    let png = b"\x89PNG\r\n\x1a\nsynthetic";
    fake.serve_file("/v3/emoticons/yes/default/100_f.png", png);
    fake.serve_file("/v3/attachments/photo/views/original", png);
    let r = rig(&[], true, 1 << 20);
    let yes = format!("{}/v3/emoticons/yes/default", fake.url);
    let reply = format!(
        r#"<blockquote itemtype="http://schema.skype.com/Reply" itemid="1"><p>so {}</p></blockquote><p>fine</p>"#,
        smiley("Emoji", &yes, "\u{1f44d}")
    );
    let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    let cases = [
        // The smiley sits between the words around it, past a mention and an entity.
        (
            "<at>Bot</at> OK &amp; good  Pas grave",
            format!(
                "<p><at id=\"0\">Bot</at> OK &amp; good {}&nbsp;Pas grave</p>",
                smiley("Emoji", &yes, "\u{1f44d}")
            ),
            "OK &amp; good \u{1f44d} Pas grave",
        ),
        ("", smiley("Emoji", &yes, "\u{1f44d}"), "\u{1f44d}"),
        // Right after a mention, which is still read as one.
        (
            "<at>Bot</at> ",
            format!(
                "<p><at id=\"0\">Bot</at>&nbsp;{}</p>",
                smiley("Emoji", &yes, "\u{1f44d}")
            ),
            "\u{1f44d}",
        ),
        // Words that answer a card still do.
        (
            "Approve",
            format!("<p>Approve {}</p>", smiley("Emoji", &yes, "\u{1f44d}")),
            "Approve",
        ),
        // A character made of several stays whole.
        (
            "us",
            format!("<p>us {}</p>", smiley("Emoji", &yes, family)),
            &format!("us {family}"),
        ),
        // A custom one has only a name, which is no word they typed: not even an answer.
        (
            "",
            smiley("CustomEmoji", &yes, "approve"),
            "[approve emoji]",
        ),
        // Text the html doesn't match keeps its smiley, at the end.
        (
            "other words",
            format!("<p>words {}</p>", smiley("Emoji", &yes, "\u{1f44d}")),
            "other words \u{1f44d}",
        ),
        // One in the message they quote is not theirs.
        ("<quoted messageId=\"1\"/>fine", reply, "fine"),
    ];
    for (i, (text, html, said)) in cases.iter().enumerate() {
        let mut act = message(&fake.url, &format!("e{i}"), text);
        act["entities"] = json!([
            {"type": "mention", "text": "<at>Bot</at>", "mentioned": {"id": "28:bot-1", "name": "Bot"}},
        ]);
        act["attachments"] = json!([
            {"contentType": "image/*", "contentUrl": format!("{yes}/100_f.png")},
            {"contentType": "text/html", "content": html},
        ]);
        assert_eq!(post(&r, &act).status, 200);
        let events = r.sink.wait_events(i + 1);
        let words = ContentBlock::Text {
            text: (*said).to_string(),
        };
        assert_eq!(events[i].content_blocks, [words], "{html}");
        assert!(events[i].attachments.is_empty(), "{html}");
    }

    // A photo beside a smiley is still a photo, and plain text after it is itself.
    let mut act = message(&fake.url, "photo", "look");
    act["attachments"] = json!([
        {"contentType": "image/*", "contentUrl": format!("{yes}/100_f.png")},
        {"contentType": "image/*", "contentUrl": format!("{}/v3/attachments/photo/views/original", fake.url)},
        {"contentType": "text/html", "content": format!(
            r#"<p>look {}<img itemtype="http://schema.skype.com/AMSImage" src="{}/v3/attachments/photo/views/original" alt="image"></p>"#,
            smiley("Emoji", &yes, "\u{1f44d}"), fake.url
        )},
    ]);
    post(&r, &act);
    post(&r, &message(&fake.url, "after", "what do you think?"));
    let events = r.sink.wait_events(cases.len() + 2);
    let find = |id: &str| {
        let found = events.iter().find(|e| e.transport_meta["message_id"] == id);
        found.unwrap()
    };
    let words = |text: &str| [ContentBlock::Text { text: text.into() }];
    assert_eq!(find("photo").content_blocks, words("look \u{1f44d}"));
    assert_eq!(find("photo").attachments.len(), 1);
    assert_eq!(find("after").content_blocks, words("what do you think?"));
    let fetched = fake.requests.lock().unwrap();
    assert!(!fetched.iter().any(|g| g.path.contains("/emoticons/")));
}
