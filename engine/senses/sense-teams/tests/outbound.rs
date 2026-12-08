#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::*;
use ouro_chat_sense::stream::StreamThrottle;
use ouro_sense_sdk::telemetry::NullSink;
use ouro_sense_sdk::{
    ComposedUi, HostMeta, OutboundKind, OutboundParams, RpcError, SenseHandler, TypingParams,
    TypingState, UiAction, UiFact, UiStyle, code,
};
use sense_teams::activity::Account;
use sense_teams::connector::ConversationRef;
use sense_teams::{
    BotApi, Hub, OutboundConfig, ShutdownSignal, StaticToken, TeamsHandler, capabilities,
};
use serde_json::json;
use std::sync::Arc;

const CONV: &str = "19:conv-1@thread.v2";
const CONV_PATH: &str = "/v3/conversations/19%3Aconv-1%40thread.v2/activities";

struct Rig {
    fake: Fake,
    handler: TeamsHandler,
    hub: Arc<Hub>,
}

fn rig(max_chars: usize) -> Rig {
    let fake = Fake::start();
    let hub = Arc::new(Hub::new());
    hub.remember(
        CONV,
        ConversationRef {
            service_url: fake.url.clone(),
            bot: Account {
                id: "28:bot-1".into(),
                name: Some("Bot".into()),
                aad_object_id: None,
            },
            user: Account {
                id: "29:user-1".into(),
                name: Some("Sam Example".into()),
                aad_object_id: None,
            },
        },
    );
    let cfg = OutboundConfig {
        max_chars,
        // One early edit, then nothing until the final: makes throttling observable.
        throttle: StreamThrottle {
            min_interval_ms: 3_600_000,
            min_delta_chars: 1,
            stall_ms: 15_000,
        },
        ..OutboundConfig::default()
    };
    let handler = TeamsHandler::new(
        Arc::clone(&hub),
        Arc::new(BotApi::new(Arc::new(StaticToken("bot-token".into())), true)),
        cfg,
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );
    Rig { fake, handler, hub }
}

fn params(kind: OutboundKind, key: &str, stream: Option<&str>, text: &str) -> OutboundParams {
    OutboundParams {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        idempotency_key: key.into(),
        transport: "teams".into(),
        conversation_id: CONV.into(),
        thread_id: None,
        kind,
        stream_id: stream.map(Into::into),
        text: text.into(),
        composed_ui: None,
        attachments: vec![],
    }
}

fn msg(key: &str, text: &str) -> OutboundParams {
    params(OutboundKind::Message, key, None, text)
}

fn err_of(r: Result<ouro_sense_sdk::DeliveryReceipt, RpcError>) -> RpcError {
    r.unwrap_err()
}

#[test]
fn capabilities_are_declared_honestly() {
    let c = capabilities();
    assert!(c.threading && c.typing && c.streaming_edits && c.composed_ui);
    assert!(!c.reactions && !c.media_upload && !c.voice_realtime);
}

#[test]
fn long_text_is_chunked_and_posted_in_order_with_bot_token() {
    let r = rig(100);
    let words: Vec<String> = (0..60).map(|i| format!("word{i}")).collect();
    let receipt = r.handler.outbound(msg("k1", &words.join(" "))).unwrap();
    assert_eq!(receipt.external_message_id, "m1");
    let posts = r.fake.posts();
    assert!(posts.len() >= 3, "got {}", posts.len());
    let rejoined: Vec<String> = posts
        .iter()
        .map(|p| {
            assert_eq!(p.method, "POST");
            assert_eq!(p.path, CONV_PATH);
            assert_eq!(p.auth.as_deref(), Some("Bearer bot-token"));
            assert_eq!(p.body["type"], "message");
            assert_eq!(p.body["from"]["id"], "28:bot-1");
            assert_eq!(p.body["recipient"]["id"], "29:user-1");
            let t = p.body["text"].as_str().unwrap().to_string();
            assert!(t.chars().count() <= 100);
            t
        })
        .collect();
    assert_eq!(rejoined.join(" "), words.join(" "));
}

#[test]
fn tables_are_flattened_for_mobile() {
    let r = rig(4000);
    r.handler
        .outbound(msg("k1", "| a | b |\n|---|---|\n| 1 | 2 |"))
        .unwrap();
    assert_eq!(r.fake.posts()[0].body["text"], "- a: 1, b: 2");
}

#[test]
fn replies_target_the_latest_inbound_message() {
    let r = rig(4000);
    r.hub.observe_reply(CONV, None, "inbound-7");
    r.handler.outbound(msg("k1", "ok")).unwrap();
    let p = &r.fake.posts()[0];
    assert_eq!(p.path, format!("{CONV_PATH}/inbound-7"));
    assert_eq!(p.body["replyToId"], "inbound-7");
}

#[test]
fn composed_ui_becomes_an_adaptive_card_with_text_fallback() {
    let r = rig(4000);
    let mut p = msg("k1", "ignored when a card is present");
    p.composed_ui = Some(ComposedUi {
        title: "Run the deploy?".into(),
        body: "Production, region one.".into(),
        facts: vec![UiFact {
            label: "Target".into(),
            value: "prod".into(),
        }],
        actions: vec![
            UiAction {
                id: "approve".into(),
                label: "Approve".into(),
                style: UiStyle::Primary,
                approval_digest: Some("dg1".into()),
            },
            UiAction {
                id: "deny".into(),
                label: "Deny".into(),
                style: UiStyle::Destructive,
                approval_digest: Some("dg1".into()),
            },
        ],
    });
    r.handler.outbound(p).unwrap();
    let body = &r.fake.posts()[0].body;
    let text = body["text"].as_str().unwrap();
    assert!(
        text.contains("Run the deploy?") && text.contains("1. Approve") && text.contains("2. Deny")
    );
    let att = &body["attachments"][0];
    assert_eq!(
        att["contentType"],
        "application/vnd.microsoft.card.adaptive"
    );
    let card = &att["content"];
    assert_eq!(card["type"], "AdaptiveCard");
    assert_eq!(card["version"], "1.4");
    assert_eq!(card["body"][0]["type"], "TextBlock");
    assert_eq!(card["body"][0]["text"], "Run the deploy?");
    assert_eq!(card["body"][2]["type"], "FactSet");
    assert_eq!(
        card["body"][2]["facts"][0],
        json!({"title": "Target", "value": "prod"})
    );
    assert_eq!(card["actions"][0]["type"], "Action.Submit");
    assert_eq!(card["actions"][0]["title"], "Approve");
    assert_eq!(
        card["actions"][0]["data"],
        json!({"action_id": "approve", "approval_digest": "dg1", "decision": "granted"})
    );
    assert_eq!(card["actions"][1]["data"]["decision"], "denied");
    // The numbered fallback is answerable.
    let choice = r.hub.take_option(CONV, 2).unwrap();
    assert_eq!(choice.action_id, "deny");
}

#[test]
fn http_statuses_map_to_retryable_and_terminal() {
    let r = rig(4000);
    r.fake.fail_next(429, Some(7));
    let e = err_of(r.handler.outbound(msg("a", "x")));
    assert_eq!(e.code, code::RETRYABLE);
    assert_eq!(e.data.unwrap()["retry_after_ms"], 7000);
    r.fake.fail_next(503, None);
    assert_eq!(
        err_of(r.handler.outbound(msg("b", "x"))).code,
        code::RETRYABLE
    );
    r.fake.fail_next(400, None);
    assert_eq!(
        err_of(r.handler.outbound(msg("c", "x"))).code,
        code::TERMINAL
    );
    r.fake.fail_next(403, None);
    assert_eq!(
        err_of(r.handler.outbound(msg("d", "x"))).code,
        code::TERMINAL
    );
}

#[test]
fn unreachable_connector_is_retryable() {
    let r = rig(4000);
    r.hub.remember(
        "19:gone",
        ConversationRef {
            service_url: "http://127.0.0.1:1".into(),
            bot: Account::default(),
            user: Account::default(),
        },
    );
    let mut p = msg("k", "x");
    p.conversation_id = "19:gone".into();
    assert_eq!(err_of(r.handler.outbound(p)).code, code::RETRYABLE);
}

#[test]
fn replayed_idempotency_key_returns_the_same_receipt_without_resending() {
    let r = rig(4000);
    let first = r.handler.outbound(msg("same", "hello")).unwrap();
    let again = r.handler.outbound(msg("same", "hello")).unwrap();
    assert_eq!(first, again);
    assert_eq!(r.fake.posts().len(), 1);
}

#[test]
fn retry_after_partial_delivery_sends_only_the_missing_chunks() {
    let r = rig(100);
    let text = (0..60)
        .map(|i| format!("w{i:02}"))
        .collect::<Vec<_>>()
        .join(" ");
    r.fake.fail_next(200, None);
    r.fake.fail_next(500, None);
    assert_eq!(
        err_of(r.handler.outbound(msg("multi", &text))).code,
        code::RETRYABLE
    );
    let receipt = r.handler.outbound(msg("multi", &text)).unwrap();
    assert_eq!(receipt.external_message_id, "m1");
    let ok: Vec<String> = r
        .fake
        .posts()
        .iter()
        .map(|p| p.body["text"].as_str().unwrap().to_string())
        .collect();
    // Posts: chunk 1 ok, chunk 2 failed, then chunk 2.. again; chunk 1 is never repeated.
    assert_eq!(
        ok[0],
        ok.iter().find(|t| t.starts_with("w00")).unwrap().clone()
    );
    assert_eq!(ok.iter().filter(|t| t.starts_with("w00")).count(), 1);
    assert_eq!(ok[1], ok[2]);
}

#[test]
fn unknown_conversation_empty_text_and_pause_are_refused_clearly() {
    let r = rig(4000);
    let mut p = msg("k", "x");
    p.conversation_id = "19:never-seen".into();
    assert_eq!(err_of(r.handler.outbound(p)).code, code::TERMINAL);
    assert_eq!(
        err_of(r.handler.outbound(msg("e", "  "))).code,
        code::TERMINAL
    );
    r.handler.pause(true);
    assert_eq!(
        err_of(r.handler.outbound(msg("p", "x"))).code,
        code::RETRYABLE
    );
    r.handler.pause(false);
    assert!(r.handler.outbound(msg("p", "x")).is_ok());
}

#[test]
fn outbound_attachments_are_noted_not_silently_dropped() {
    let r = rig(4000);
    let mut p = msg("k", "here you go");
    p.attachments = vec![ouro_sense_sdk::AttachmentRef {
        handle: "attachment:x:1".into(),
        mime: "image/png".into(),
        bytes: 1,
        name: None,
        path: None,
    }];
    r.handler.outbound(p).unwrap();
    assert!(
        r.fake.posts()[0].body["text"]
            .as_str()
            .unwrap()
            .contains("not delivered")
    );
}

#[test]
fn stream_edits_are_throttled_and_the_final_always_lands() {
    let r = rig(4000);
    let sid = Some("s1");
    let start = r
        .handler
        .outbound(params(OutboundKind::StreamStart, "s1-0", sid, "Hel"))
        .unwrap();
    assert_eq!(start.external_message_id, "m1");
    for (i, t) in ["Hello", "Hello wor", "Hello world"].iter().enumerate() {
        let u = r
            .handler
            .outbound(params(
                OutboundKind::StreamUpdate,
                &format!("s1-{}", i + 1),
                sid,
                t,
            ))
            .unwrap();
        assert_eq!(u.external_message_id, "m1");
    }
    assert!(
        r.fake.posts().iter().all(|p| p.method == "POST"),
        "updates were throttled away"
    );
    let fin = r
        .handler
        .outbound(params(
            OutboundKind::StreamFinal,
            "s1-9",
            sid,
            "Hello world!",
        ))
        .unwrap();
    assert_eq!(fin.external_message_id, "m1");
    let posts = r.fake.posts();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[1].method, "PUT");
    assert_eq!(posts[1].path, format!("{CONV_PATH}/m1"));
    assert_eq!(posts[1].body["text"], "Hello world!");
    assert_eq!(posts[1].body["id"], "m1");
}

#[test]
fn stream_final_failure_is_retryable_and_a_retry_lands() {
    let r = rig(4000);
    let sid = Some("s2");
    r.handler
        .outbound(params(OutboundKind::StreamStart, "s2-0", sid, "Hi"))
        .unwrap();
    r.fake.fail_next(502, None);
    let fin = params(OutboundKind::StreamFinal, "s2-f", sid, "Hi there");
    assert_eq!(
        err_of(r.handler.outbound(fin.clone())).code,
        code::RETRYABLE
    );
    r.handler.outbound(fin).unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts.last().unwrap().body["text"], "Hi there");
    assert_eq!(posts.last().unwrap().method, "PUT");
}

#[test]
fn stalled_stream_is_flushed_and_a_late_final_does_not_repeat_it() {
    let r = rig(4000);
    let sid = Some("s3");
    r.handler
        .outbound(params(OutboundKind::StreamStart, "s3-0", sid, "Start"))
        .unwrap();
    r.handler
        .outbound(params(
            OutboundKind::StreamUpdate,
            "s3-1",
            sid,
            "Start of a long answer",
        ))
        .unwrap();
    r.handler.tick(ouro_sense_sdk::now_ms() + 60_000);
    let posts = r.fake.posts();
    assert_eq!(posts.len(), 2, "flush edit landed");
    assert_eq!(posts[1].body["text"], "Start of a long answer");
    r.handler
        .outbound(params(
            OutboundKind::StreamFinal,
            "s3-f",
            sid,
            "Start of a long answer",
        ))
        .unwrap();
    assert_eq!(r.fake.posts().len(), 2, "text already on screen");
}

#[test]
fn shutdown_settles_open_streams() {
    let r = rig(4000);
    let sid = Some("s4");
    r.handler
        .outbound(params(OutboundKind::StreamStart, "s4-0", sid, "Half"))
        .unwrap();
    r.handler
        .outbound(params(
            OutboundKind::StreamUpdate,
            "s4-1",
            sid,
            "Half a thought, finished",
        ))
        .unwrap();
    r.handler.shutdown("test");
    assert_eq!(
        r.fake.posts().last().unwrap().body["text"],
        "Half a thought, finished"
    );
}

#[test]
fn oversized_final_edits_the_first_chunk_and_posts_the_rest() {
    let r = rig(100);
    let sid = Some("s5");
    r.handler
        .outbound(params(OutboundKind::StreamStart, "s5-0", sid, "short"))
        .unwrap();
    let long = (0..60)
        .map(|i| format!("w{i:02}"))
        .collect::<Vec<_>>()
        .join(" ");
    r.handler
        .outbound(params(OutboundKind::StreamFinal, "s5-f", sid, &long))
        .unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts[1].method, "PUT");
    assert!(posts[2..].iter().all(|p| p.method == "POST"));
    assert!(posts.len() >= 4);
}

#[test]
fn final_without_a_known_stream_still_delivers() {
    let r = rig(4000);
    r.handler
        .outbound(params(
            OutboundKind::StreamFinal,
            "orphan",
            Some("gone"),
            "the answer",
        ))
        .unwrap();
    let p = &r.fake.posts()[0];
    assert_eq!(p.method, "POST");
    assert_eq!(p.body["text"], "the answer");
    assert_eq!(
        err_of(
            r.handler
                .outbound(params(OutboundKind::StreamUpdate, "u", Some("gone"), "x"))
        )
        .code,
        code::TERMINAL
    );
}

#[test]
fn typing_sends_keepalives_until_stopped_and_not_while_paused() {
    let r = rig(4000);
    let typing = |state| TypingParams {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        transport: "teams".into(),
        conversation_id: CONV.into(),
        thread_id: None,
        state,
    };
    r.handler.typing(typing(TypingState::Start));
    assert_eq!(r.fake.posts().len(), 1);
    assert_eq!(r.fake.posts()[0].body["type"], "typing");
    let now = ouro_sense_sdk::now_ms();
    r.handler.tick(now + 1_000);
    assert_eq!(r.fake.posts().len(), 1, "not due yet");
    r.handler.tick(now + 4_000);
    assert_eq!(r.fake.posts().len(), 2, "keepalive");
    r.handler.typing(typing(TypingState::Stop));
    r.handler.tick(now + 8_000);
    assert_eq!(r.fake.posts().len(), 2);
    r.handler.pause(true);
    r.handler.typing(typing(TypingState::Start));
    assert_eq!(r.fake.posts().len(), 2);
}
