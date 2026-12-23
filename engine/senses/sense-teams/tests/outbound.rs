use crate::common::*;
use ouro_chat_sense::stream::StreamThrottle;
use ouro_sense_sdk::telemetry::{Level, NullSink, TelemetryEvent};
use ouro_sense_sdk::{
    AttachmentRef, ComposedUi, HostMeta, MemorySink, OutboundKind, OutboundParams, RpcError,
    SenseHandler, TypingParams, TypingState, UiAction, UiFact, UiStyle, code, now_ms,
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
    telemetry: Arc<MemorySink>,
}

impl Rig {
    fn events(&self, name: &str) -> Vec<TelemetryEvent> {
        self.telemetry
            .events()
            .into_iter()
            .filter(|e| e.name == name)
            .collect()
    }

    fn puts(&self) -> usize {
        self.fake
            .posts()
            .iter()
            .filter(|p| p.method == "PUT")
            .count()
    }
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
    let telemetry = Arc::new(MemorySink::default());
    let handler = TeamsHandler::new(
        Arc::clone(&hub),
        Arc::new(BotApi::new(Arc::new(StaticToken("bot-token".into())), true)),
        cfg,
        Arc::clone(&telemetry) as Arc<dyn ouro_sense_sdk::TelemetrySink>,
        Arc::new(ShutdownSignal::default()),
    );
    Rig {
        fake,
        handler,
        hub,
        telemetry,
    }
}

fn attachment(handle: &str, name: Option<&str>, mime: &str, bytes: u64) -> AttachmentRef {
    AttachmentRef {
        handle: handle.into(),
        mime: mime.into(),
        bytes,
        name: name.map(Into::into),
        path: None,
    }
}

/// Starts a stream and leaves it unfinished, as a host that stopped feeding it would.
fn stalled_stream(r: &Rig, sid: &str) {
    r.handler
        .outbound(params(
            OutboundKind::StreamStart,
            "st-0",
            Some(sid),
            "Start",
        ))
        .unwrap();
    r.handler
        .outbound(params(
            OutboundKind::StreamUpdate,
            "st-1",
            Some(sid),
            "Start of a long answer",
        ))
        .unwrap();
}

fn params(kind: OutboundKind, key: &str, stream: Option<&str>, text: &str) -> OutboundParams {
    OutboundParams {
        in_reply_to: None,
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

// The full Markdown shape observed as a native smile in a Teams bot message.
const SMILE: &str = r#"<span itemscope itemtype="http://schema.skype.com/Emoji" itemid="smile"><img itemid="smile" itemtype="http://schema.skype.com/Emoji" alt="🙂" title="Smile" src="https://statics.teams.cdn.office.net/evergreen-assets/personal-expressions/v2/assets/emoticons/smile/default/20_f.png" width="20" height="20"></span>"#;

#[test]
fn native_emoji_reach_the_connector_on_posts_and_edits() {
    let r = rig(4000);
    r.handler.outbound(msg("one", "Thanks 🙂")).unwrap();
    for (kind, key, text) in [
        (OutboundKind::StreamStart, "start", ""),
        (OutboundKind::StreamUpdate, "edit", "Hi 🙂"),
        (OutboundKind::StreamFinal, "final", "Hi 🙂!"),
    ] {
        r.handler
            .outbound(params(kind, key, Some("s"), text))
            .unwrap();
    }
    let posts = r.fake.posts();
    assert_eq!(posts.len(), 4);
    for (post, method, expected) in [
        (&posts[0], "POST", format!("Thanks {SMILE}")),
        (&posts[2], "PUT", format!("Hi {SMILE}")),
        (&posts[3], "PUT", format!("Hi {SMILE}!")),
    ] {
        assert_eq!(post.method, method);
        assert_eq!(post.body["textFormat"], "markdown");
        assert_eq!(post.body["text"], expected);
    }
}

#[test]
fn native_emoji_keep_the_exact_character_or_the_whole_unknown_sequence() {
    let r = rig(4000);
    let unknown = "🇵🇹👨‍👩‍👧‍👦🙂‍🛸👍🏽‍🚀✌︎ © 2026 Example™";
    r.handler
        .outbound(msg("k", &format!("🙂❤️👋🏻👍🏽👩🏿‍💻👏 {unknown}")))
        .unwrap();
    let posts = r.fake.posts();
    let text = posts[0].body["text"].as_str().unwrap();
    assert_eq!(text.matches("<img ").count(), 6, "{text}");
    for (alt, id, asset) in [
        ("🙂", "smile", "smile/default/20_f.png"),
        ("❤️", "heart", "heart/default/20_f.png"),
        (
            "👋🏻",
            "1f44b_wavinghand-tone1",
            "1f44b_wavinghand/default/20_f_s2.png",
        ),
        ("👍🏽", "yes-tone3", "yes/default/20_f_s4.png"),
        (
            "👩🏿‍💻",
            "womandeveloper-tone5",
            "womandeveloper/default/20_f_s6.png",
        ),
        ("👏", "clap", "clap/default/20_f.png"),
    ] {
        let tag = text
            .split("</span>")
            .find(|s| s.contains(&format!("alt=\"{alt}\"")))
            .unwrap();
        assert_eq!(tag.matches(&format!("itemid=\"{id}\"")).count(), 2);
        assert!(tag.contains(asset), "{tag}");
    }
    assert!(text.ends_with(unknown), "{text}");
}

#[test]
fn native_emoji_leave_literals_links_and_hand_written_markup_alone() {
    use sense_teams::chunk_teams_markdown;
    let link = "[🙂](https://example.test/🙂)";
    assert_eq!(
        chunk_teams_markdown(&format!("{link}🙂"), 4000, 24_000),
        [format!("{link}{SMILE}")]
    );
    for literal in [
        "`🙂` and `` `🙂` ``",
        "```rs\nlet s = \"🙂\";\n```",
        "~~~\n🙂\n~~~",
        "> ```\n> 🙂\n> ```",
        "example:\n\n    print('🙂')",
        "[🙂](https://example.test/🙂(a) \"🙂\")",
        "![🙂](file/🙂)",
        "[🙂][guide]\n\n[guide]: https://example.test/🙂",
        "(https://example.test/🙂) <https://example.test/🙂> www.example.test/🙂",
        "<a href='https://example.test/🙂'>🙂</a> <code>🙂</code>",
        SMILE,
    ] {
        let input = format!("{literal}\n\nReply 🙂");
        let expected = format!("{literal}\n\nReply {SMILE}");
        assert_eq!(chunk_teams_markdown(&input, 4000, 24_000), [expected]);
    }
}

#[test]
fn native_emoji_count_towards_both_budgets_and_never_split_a_tag() {
    use sense_teams::chunk_teams_markdown;
    for (chars, bytes) in [
        (4000, 24_000),
        (4000, SMILE.len()),
        (SMILE.chars().count(), 24_000),
    ] {
        let chunks = chunk_teams_markdown(&format!("{}{}", "🙂".repeat(35), SMILE), chars, bytes);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.len() <= bytes && chunk.chars().count() <= chars);
            assert!(
                !chunk.is_empty() && chunk.replace(SMILE, "").is_empty(),
                "{chunk}"
            );
        }
        assert_eq!(chunks.concat(), SMILE.repeat(36));
    }
    assert_eq!(chunk_teams_markdown("🙂🙂", 100, 120), ["🙂🙂"]);
    assert_eq!(
        chunk_teams_markdown("🙂 🙂", SMILE.chars().count(), 24_000),
        [SMILE, SMILE]
    );
    assert_eq!(chunk_teams_markdown(SMILE, 100, 120), ["🙂"]);
    let image = SMILE
        .split_once('>')
        .unwrap()
        .1
        .strip_suffix("</span>")
        .unwrap();
    assert_eq!(chunk_teams_markdown(image, 100, 120), ["🙂"]);
    let url = "https://example.test/🙂";
    assert_eq!(
        chunk_teams_markdown(&format!("{url}{SMILE}"), SMILE.chars().count(), 24_000),
        [url, SMILE]
    );
    let code = format!("```rs\n{}\n```\n🙂🙂", "x".repeat(500));
    let pieces = chunk_teams_markdown(&code, 400, 24_000);
    assert_eq!(
        pieces
            .iter()
            .map(|c| c.matches(SMILE).count())
            .sum::<usize>(),
        2
    );
    assert!(pieces.iter().all(|c| c.chars().count() <= 400));
    let code = "```\nhttps://example.test/1234567\n```";
    assert!(
        chunk_teams_markdown(code, 32, 32)
            .iter()
            .all(|c| c.len() <= 32)
    );
}

#[test]
fn a_streamed_checklist_edits_then_posts_every_row_with_one_complete_picture() {
    let r = rig(4000);
    let sid = Some("checklist");
    r.handler
        .outbound(params(OutboundKind::StreamStart, "start", sid, "Checking"))
        .unwrap();
    let rows = (1..=15)
        .map(|i| format!("- ✅ Task {i}"))
        .collect::<Vec<_>>();
    r.handler
        .outbound(params(
            OutboundKind::StreamFinal,
            "end",
            sid,
            &rows.join("\n"),
        ))
        .unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts[1].method, "PUT");
    assert_eq!(posts[2].method, "POST");
    let mut expected = rows.iter();
    for post in &posts[1..] {
        let text = post.body["text"].as_str().unwrap();
        assert!(text.chars().count() <= 4000);
        for row in text.lines() {
            let (before, picture) = row.split_once("<span ").unwrap();
            let (picture, after) = picture.split_once("</span>").unwrap();
            assert!(picture.contains("alt=\"✅\""));
            assert_eq!(&format!("{before}✅{after}"), expected.next().unwrap());
        }
    }
    assert!(expected.next().is_none());
}

#[test]
fn a_late_final_updates_the_overflow_of_a_stalled_emoji_reply() {
    let r = rig(4000);
    let sid = Some("stalled");
    let partial = "🙂".repeat(15);
    r.handler
        .outbound(params(OutboundKind::StreamStart, "start", sid, &partial))
        .unwrap();
    r.handler.tick(now_ms() + 60_000);
    let stalled = r.fake.posts();
    assert_eq!(stalled.len(), 2);
    r.handler
        .outbound(params(
            OutboundKind::StreamFinal,
            "final",
            sid,
            &format!("{partial} Finished."),
        ))
        .unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts.len(), 3);
    assert_eq!(posts[2].method, "PUT");
    assert_eq!(posts[2].path, format!("{CONV_PATH}/m2"));
    assert_eq!(
        posts[2].body["text"],
        format!("{} Finished.", stalled[1].body["text"].as_str().unwrap())
    );
}

#[test]
fn a_chat_message_answers_only_what_the_agent_names_and_a_channel_post_stays_in_its_thread() {
    let r = rig(4000);
    r.handler.outbound(msg("k1", "ok")).unwrap();
    let mut answering = msg("k2", "ok");
    answering.in_reply_to = Some("inbound-1".into());
    r.handler.outbound(answering).unwrap();
    let mut threaded = msg("k3", "ok");
    threaded.thread_id = Some("root-7".into());
    threaded.in_reply_to = Some("elsewhere".into());
    r.handler.outbound(threaded).unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts[0].path, CONV_PATH);
    assert!(posts[0].body.get("replyToId").is_none());
    assert_eq!(posts[1].path, format!("{CONV_PATH}/inbound-1"));
    assert_eq!(posts[1].body["replyToId"], "inbound-1");
    assert_eq!(posts[2].path, format!("{CONV_PATH}/root-7"));
    assert_eq!(posts[2].body["replyToId"], "root-7");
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
    // The card stands alone, with a one-line `summary` of it.
    assert_eq!(body["text"], "");
    assert_eq!(body["summary"], "Run the deploy?: Production, region one.");
    let att = &body["attachments"][0];
    assert_eq!(
        att["contentType"],
        "application/vnd.microsoft.card.adaptive"
    );
    let card = &att["content"];
    assert_eq!(card["type"], "AdaptiveCard");
    assert_eq!(card["version"], "1.5");
    let fallback = card["fallbackText"].as_str().unwrap();
    assert!(
        fallback.contains("Run the deploy?")
            && fallback.contains("1. Approve")
            && fallback.contains("2. Deny")
    );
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
    p.attachments = vec![
        attachment(
            "attachment:x:1",
            Some("Q3 `report`\nfinal.pdf"),
            "application/pdf",
            12_390,
        ),
        attachment("attachment:x:2", None, "image/png", 512),
    ];
    r.handler.outbound(p).unwrap();
    let text = r.fake.posts()[0].body["text"].as_str().unwrap().to_string();
    assert_eq!(
        text,
        "here you go\n\n(2 attachments not delivered: this Teams connection cannot upload \
         files)\n- `Q3 report final.pdf` (application/pdf, 12.1 KB)\n- `attachment 2` \
         (image/png, 512 B)"
    );
    let noted = r.events("attachments_not_delivered");
    assert_eq!(noted.len(), 1);
    assert_eq!(noted[0].level, Level::Warn);
    assert_eq!(noted[0].attrs["count"], 2);
}

#[test]
fn attachment_note_stands_alone_counts_the_overflow_and_trims_long_labels() {
    let r = rig(4000);
    let mut p = msg("k", "  ");
    p.attachments = (0..12)
        .map(|i| attachment(&format!("attachment:x:{i}"), None, "", 5 * 1024 * 1024))
        .collect();
    p.attachments[0].name = Some("n".repeat(200));
    r.handler.outbound(p).unwrap();
    let text = r.fake.posts()[0].body["text"].as_str().unwrap().to_string();
    assert!(
        text.starts_with("(12 attachments not delivered:"),
        "the note stands alone: {text}"
    );
    assert!(text.contains(&format!("- `{}\u{2026}` (", "n".repeat(79))));
    assert!(text.contains("- `attachment 2` (unknown type, 5.0 MB)"));
    assert!(text.contains("- `attachment 10` ("));
    assert!(!text.contains("attachment 11"));
    assert!(text.ends_with("- and 2 more"));

    let mut one = msg("k2", "see attached");
    one.attachments = vec![attachment(
        "attachment:y:1",
        Some("a.txt"),
        "text/plain",
        3 << 30,
    )];
    r.handler.outbound(one).unwrap();
    let text = r.fake.posts()[1].body["text"].as_str().unwrap().to_string();
    assert!(text.contains("(1 attachment not delivered:"), "{text}");
    assert!(text.ends_with("- `a.txt` (text/plain, 3.0 GB)"), "{text}");
}

#[test]
fn stream_attachments_are_listed_once_under_the_streamed_text() {
    let r = rig(4000);
    let sid = Some("s-att");
    let mut start = params(OutboundKind::StreamStart, "sa-0", sid, "Partial");
    start.attachments = vec![attachment(
        "attachment:s:1",
        Some("one.png"),
        "image/png",
        10,
    )];
    r.handler.outbound(start).unwrap();
    r.handler
        .outbound(params(
            OutboundKind::StreamUpdate,
            "sa-1",
            sid,
            "Partial answer, streamed",
        ))
        .unwrap();
    // An empty final keeps the streamed text; its attachments join the earlier one.
    let mut fin = params(OutboundKind::StreamFinal, "sa-f", sid, "");
    fin.attachments = vec![
        attachment("attachment:s:1", Some("one.png"), "image/png", 10),
        attachment("attachment:s:2", Some("two.png"), "image/png", 20),
    ];
    r.handler.outbound(fin).unwrap();
    let last = r.fake.posts().last().unwrap().clone();
    assert_eq!(last.method, "PUT");
    let text = last.body["text"].as_str().unwrap();
    assert!(
        text.starts_with("Partial answer, streamed\n\n(2 attachments not delivered:"),
        "{text}"
    );
    assert!(text.contains("- `one.png` (image/png, 10 B)\n- `two.png` (image/png, 20 B)"));
    let counts: Vec<_> = r
        .events("attachments_not_delivered")
        .iter()
        .map(|e| e.attrs["count"].clone())
        .collect();
    assert_eq!(counts, vec![json!(1), json!(1)]);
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
fn a_failed_final_edit_goes_back_to_the_host_and_upkeep_never_retries_it() {
    let r = rig(4000);
    stalled_stream(&r, "s-net");
    // The stall flush fails once and is not tried again by upkeep.
    r.fake.fail_next(502, None);
    let t = now_ms() + 60_000;
    for later in [0, 1_000, 30_000, 120_000] {
        r.handler.tick(t + later);
    }
    assert_eq!(r.puts(), 1);
    let failed = r.events("stream_flush_failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].attrs["http_status"], 502);

    // The host's final fails as retryable, back to the host, which owns the retry...
    r.fake.fail_next(503, None);
    let fin = params(
        OutboundKind::StreamFinal,
        "net-f",
        Some("s-net"),
        "Start of a long answer, finished",
    );
    assert_eq!(
        err_of(r.handler.outbound(fin.clone())).code,
        code::RETRYABLE
    );
    r.handler.tick(t + 200_000);
    assert_eq!(r.puts(), 2, "upkeep leaves the failed final to the host");
    // A shutdown now must not edit it either: the host may already have sent it whole.
    r.handler.flush_all();
    assert_eq!(r.puts(), 2, "shutdown leaves the failed final to the host");
    // ...and its retry under the same key lands the whole text in the streamed message.
    r.handler.outbound(fin).unwrap();
    let last = r.fake.posts().last().unwrap().clone();
    assert_eq!(last.method, "PUT");
    assert_eq!(last.body["text"], "Start of a long answer, finished");
    assert_eq!(r.puts(), 3);
}

#[test]
fn settled_streams_are_forgotten_after_ten_minutes() {
    let r = rig(4000);
    stalled_stream(&r, "s-old");
    let t = now_ms() + 60_000;
    r.handler.tick(t);
    assert_eq!(r.puts(), 1);
    r.handler.tick(t + 600_001);
    // The stream is gone, so a very late final is posted as a fresh message.
    r.handler
        .outbound(params(
            OutboundKind::StreamFinal,
            "st-late",
            Some("s-old"),
            "Start of a long answer",
        ))
        .unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts.len(), 3);
    assert_eq!(posts[2].method, "POST");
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

#[test]
fn typing_keepalive_stops_on_outbound_send_and_max_duration() {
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

    // 1. Outbound message immediately stops active typing keepalives.
    r.handler.typing(typing(TypingState::Start));
    let now = ouro_sense_sdk::now_ms();
    r.handler.tick(now + 3_600);
    assert_eq!(r.fake.posts().len(), 2, "initial + 1 keepalive at ~3.5s");
    r.handler
        .outbound(msg("reply-stops-typing", "done"))
        .unwrap();
    let count_after_send = r.fake.posts().len();
    r.handler.tick(now + 10_000);
    assert_eq!(
        r.fake.posts().len(),
        count_after_send,
        "outbound reply must stop typing keepalives"
    );

    // 2. StreamStart also stops typing keepalives.
    r.handler.typing(typing(TypingState::Start));
    let before_stream = r.fake.posts().len();
    r.handler
        .outbound(params(
            OutboundKind::StreamStart,
            "ss-1",
            Some("st-t"),
            "Starting",
        ))
        .unwrap();
    let after_stream = r.fake.posts().len();
    assert_eq!(after_stream, before_stream + 1);
    r.handler.tick(now + 20_000);
    assert_eq!(
        r.fake.posts().len(),
        after_stream,
        "stream start must stop typing keepalives"
    );

    // 3. Max duration (~120s) bounds keepalive even without TypingState::Stop.
    r.handler.typing(typing(TypingState::Start));
    let start_ts = ouro_sense_sdk::now_ms();
    let before_max = r.fake.posts().len();
    r.handler.tick(start_ts + 3_600);
    assert_eq!(r.fake.posts().len(), before_max + 1);
    r.handler.tick(start_ts + 125_000);
    assert_eq!(
        r.fake.posts().len(),
        before_max + 1,
        "typing expires cleanly past typing_max_ms"
    );
}

#[test]
fn bot_api_refreshes_oauth_token_once_on_401_and_tracks_health() {
    use sense_teams::{ClientCredentials, SendHealth, TokenProvider};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RotatingToken {
        generation: AtomicUsize,
        invalidations: AtomicUsize,
    }

    impl TokenProvider for RotatingToken {
        fn token(&self) -> Result<String, String> {
            let n = self.generation.load(Ordering::SeqCst);
            Ok(format!("tok-v{n}"))
        }

        fn invalidate(&self) {
            self.invalidations.fetch_add(1, Ordering::SeqCst);
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    let fake = Fake::start();
    let health = Arc::new(SendHealth::new());
    let tokens = Arc::new(RotatingToken {
        generation: AtomicUsize::new(1),
        invalidations: AtomicUsize::new(0),
    });
    let api = BotApi::with_send_health(tokens.clone(), true, Arc::clone(&health));
    let conv = ConversationRef {
        service_url: fake.url.clone(),
        bot: Account {
            id: "28:bot-1".into(),
            name: None,
            aad_object_id: None,
        },
        user: Account::default(),
    };

    // First attempt gets 401 -> token invalidated & refreshed -> second attempt succeeds.
    fake.fail_next(401, None);
    let act = BotApi::message_activity(CONV, &conv, "hello", None, vec![]);
    let id = api.send(CONV, &conv, None, &act).unwrap();
    assert_eq!(id, "m1");
    assert_eq!(tokens.invalidations.load(Ordering::SeqCst), 1);
    let posts = fake.posts();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].auth.as_deref(), Some("Bearer tok-v1"));
    assert_eq!(posts[1].auth.as_deref(), Some("Bearer tok-v2"));
    assert_eq!(health.snapshot().consecutive_send_failures, 0);
    assert!(health.snapshot().last_success_ms.is_some());

    // Two consecutive 401s fail cleanly after exactly one refresh retry and record health failure.
    fake.fail_next(401, None);
    fake.fail_next(401, None);
    let err = api.send(CONV, &conv, None, &act).unwrap_err();
    assert_eq!(err.code, code::TERMINAL);
    assert_eq!(tokens.invalidations.load(Ordering::SeqCst), 2);
    assert_eq!(fake.posts().len(), 4);
    assert_eq!(health.snapshot().consecutive_send_failures, 1);

    // Also verify ClientCredentials fetches, caches, refreshes on invalidate, and scrubs secrets.
    let oauth_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let oauth_url = format!(
        "http://{}/token",
        oauth_server.server_addr().to_ip().unwrap()
    );
    let secret = "super-secret-oauth-client-secret";
    let secret_copy = secret.to_string();
    std::thread::spawn(move || {
        for (idx, mut req) in oauth_server.incoming_requests().take(3).enumerate() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let resp = match idx {
                0 => tiny_http::Response::from_string(
                    json!({"access_token": "oauth-1", "expires_in": "3600"}).to_string(),
                ),
                1 => tiny_http::Response::from_string(
                    json!({"access_token": "oauth-2", "expires_in": 3600}).to_string(),
                ),
                _ => tiny_http::Response::from_string(
                    json!({"error_description": format!("bad client_secret={secret_copy}")})
                        .to_string(),
                )
                .with_status_code(401),
            };
            let _ = req.respond(resp);
        }
    });

    let creds = ClientCredentials::with_endpoint(APP_ID, secret, &oauth_url, "scope");
    assert_eq!(creds.token().unwrap(), "oauth-1");
    assert_eq!(creds.token().unwrap(), "oauth-1", "cached");
    creds.invalidate();
    assert_eq!(creds.token().unwrap(), "oauth-2", "refreshed");
    creds.invalidate();
    let token_err = creds.token().unwrap_err();
    assert!(!token_err.contains(secret), "leaked secret: {token_err}");
    assert!(token_err.contains("[REDACTED]"));
}

/// Teams joins the two sides of a lone newline inside a paragraph with nothing between them.
#[test]
fn a_line_break_inside_a_paragraph_reaches_teams_as_a_paragraph_break() {
    use sense_teams::chunk_teams_markdown;
    let render = |text: &str| chunk_teams_markdown(text, 4000, 24_000).concat();

    // Ouroboros's Teams message of 2026-12-22T01:07Z, which showed "answersYou've".
    let sent = "Yes, I understand now. Every time you've checked in tonight, you've caught something wrong:\n- a duplicate issue\n- a lock\n- a mechanism where a point was needed\n- a stale fact\n- a relay that lost the lead's answers\nYou've been the one catching our mistakes, so of course you can't sleep.\n\nYou can sleep once Slugger and I catch each other's mistakes instead.";
    assert_eq!(
        render(sent),
        sent.replace("answers\nYou've", "answers\n\nYou've")
    );

    for (text, shown) in [
        ("one\ntwo", "one\n\ntwo"),
        ("one\n    two", "one\n\ntwo"),
        ("# Title\nbody", "**Title**\n\nbody"),
        (
            "| a | b |\n|---|---|\n| 1 | 2 |\nafter",
            "- a: 1, b: 2\n\nafter",
        ),
        ("- a\n  more\n- b", "- a\n\n  more\n- b"),
        ("in\n2026. That year", "in\n\n2026. That year"),
        ("**bold**\n-5 degrees", "**bold**\n\n-5 degrees"),
        ("> one\n> two", "> one\n>\n> two"),
        ("> one\ntwo", "> one\n\ntwo"),
    ] {
        assert_eq!(render(text), shown);
    }
    for unchanged in [
        "one\n\ntwo",
        "1. a\n2. b\n   - c",
        "> - a\n> - b",
        "text\n> quote",
        "```\na\nb\n```\nafter",
        "> ```\n> a\n> b\n> ```",
        "code:\n\n    a\n    b",
    ] {
        assert_eq!(render(unchanged), unchanged);
    }
}

#[test]
fn markdown_chunking_preserves_code_fences_links_and_byte_budget() {
    use sense_teams::chunk_teams_markdown;

    // 1. Code fence splitting closes and reopens with the exact language info string.
    let code = format!(
        "Intro line\n```rust\n{}\n```",
        (0..20)
            .map(|i| format!("let value_{i:02} = compute_something({i});"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let chunks = chunk_teams_markdown(&code, 120, 24_000);
    assert!(chunks.len() >= 3);
    for (idx, chunk) in chunks.iter().enumerate() {
        assert!(
            chunk.chars().count() <= 120,
            "chunk {idx} exceeded max_chars"
        );
        let fence_lines = chunk
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count();
        assert_eq!(
            fence_lines % 2,
            0,
            "chunk {idx} left an unclosed code fence:\n{chunk}"
        );
    }
    assert!(
        chunks[1].starts_with("```rust\n"),
        "reopened fence lost language tag: {}",
        chunks[1]
    );

    // 2. Markdown links are never split mid-link when a chunk boundary falls inside them.
    let link = "[Read the full architecture guide](https://example.com/docs/v2/architecture)";
    let doc =
        format!("Here is a quick summary before the link. {link} and a little trailing note.");
    let link_chunks = chunk_teams_markdown(&doc, 80, 24_000);
    assert!(
        link_chunks.iter().any(|c| c.contains(link)),
        "markdown link was split across chunks: {link_chunks:?}"
    );

    // 3. UTF-8 byte budget bounds multibyte emoji / CJK messages below Teams' ~28 KB limit.
    let emojis = "🚀 ".repeat(100); // 100 * 5 = 500 bytes, 200 chars
    let byte_chunks = chunk_teams_markdown(&emojis, 4000, 120);
    assert!(byte_chunks.len() >= 5);
    for c in &byte_chunks {
        assert!(
            c.len() <= 120,
            "chunk exceeded max_bytes: {} bytes",
            c.len()
        );
    }
}

#[test]
fn stream_429_retry_after_backs_off_updates_and_final_still_lands() {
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
            user: Account::default(),
        },
    );
    let cfg = OutboundConfig {
        max_chars: 4000,
        // Allow immediate updates so we can observe 429 backoff behavior directly.
        throttle: StreamThrottle {
            min_interval_ms: 0,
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

    let sid = Some("s-429");
    handler
        .outbound(params(OutboundKind::StreamStart, "s429-0", sid, "Start"))
        .unwrap();

    // Update hits 429 with Retry-After: 5 -> returns RETRYABLE and arms backoff.
    fake.fail_next(429, Some(5));
    let err = err_of(handler.outbound(params(
        OutboundKind::StreamUpdate,
        "s429-1",
        sid,
        "Start plus more text",
    )));
    assert_eq!(err.code, code::RETRYABLE);
    assert_eq!(err.data.unwrap()["retry_after_ms"], 5000);
    let posts_after_429 = fake.posts().len();

    // Subsequent update during backoff window does not hammer Teams.
    handler
        .outbound(params(
            OutboundKind::StreamUpdate,
            "s429-2",
            sid,
            "Start plus more text and even more",
        ))
        .unwrap();
    assert_eq!(fake.posts().len(), posts_after_429);

    // Final flush ALWAYS delivers the complete final text via PUT.
    handler
        .outbound(params(
            OutboundKind::StreamFinal,
            "s429-f",
            sid,
            "Final complete answer!",
        ))
        .unwrap();
    let posts = fake.posts();
    assert_eq!(posts.last().unwrap().method, "PUT");
    assert_eq!(posts.last().unwrap().body["text"], "Final complete answer!");
}

#[test]
fn stream_final_supports_composed_ui_and_empty_cancel_frame() {
    let r = rig(4000);

    // 1. StreamFinal with composed_ui edits the message with an Adaptive Card and offers options.
    let sid = Some("s-card");
    r.handler
        .outbound(params(
            OutboundKind::StreamStart,
            "sc-0",
            sid,
            "Checking...",
        ))
        .unwrap();
    let mut fin = params(OutboundKind::StreamFinal, "sc-f", sid, "");
    fin.composed_ui = Some(ComposedUi {
        title: "Approve action?".into(),
        body: "Needs confirmation.".into(),
        facts: vec![],
        actions: vec![UiAction {
            id: "approve".into(),
            label: "Approve".into(),
            style: UiStyle::Primary,
            approval_digest: Some("dg-stream".into()),
        }],
    });
    r.handler.outbound(fin).unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts[1].method, "PUT");
    assert_eq!(
        posts[1].body["attachments"][0]["contentType"],
        "application/vnd.microsoft.card.adaptive"
    );
    assert_eq!(r.hub.take_option(CONV, 1).unwrap().digest, "dg-stream");

    // 2. StreamFinal with empty text (cancel/silent) flushes already-streamed latest text cleanly.
    let sid2 = Some("s-cancel");
    r.handler
        .outbound(params(OutboundKind::StreamStart, "sx-0", sid2, "Partial"))
        .unwrap();
    r.handler
        .outbound(params(
            OutboundKind::StreamUpdate,
            "sx-1",
            sid2,
            "Partial answer before cancel",
        ))
        .unwrap();
    r.handler
        .outbound(params(OutboundKind::StreamFinal, "sx-f", sid2, ""))
        .unwrap();
    let posts = r.fake.posts();
    assert_eq!(posts.last().unwrap().method, "PUT");
    assert_eq!(
        posts.last().unwrap().body["text"],
        "Partial answer before cancel"
    );
}
