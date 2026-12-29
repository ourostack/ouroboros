//! Markdown emphasis arrives as real iMessage formatting in a blue-bubble chat, on exactly the
//! words it marked however the reply splits, and as the same words plain everywhere else.

use ouro_sense_sdk::{HostMeta, NullSink, OutboundKind, OutboundParams, SenseHandler};
use sense_imessage::{
    BlueBubblesApi, BlueBubblesConfig, Bubble, IMessageHandler, OutboundConfig, ShutdownSignal,
    Style, format_for_imessage, render_imessage,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Each formatted run of a message, read back out of its UTF-16 text as Apple's code does.
fn runs(bubble: &Bubble) -> Vec<(String, Style)> {
    let units: Vec<u16> = bubble.text.encode_utf16().collect();
    bubble
        .formatting
        .iter()
        .flat_map(|r| {
            let run = String::from_utf16(&units[r.start..r.start + r.length])
                .expect("a range never cuts a character in half");
            r.styles.iter().map(move |s| (run.clone(), *s))
        })
        .collect()
}

fn one(markdown: &str) -> (String, Vec<(String, Style)>) {
    let mut bubbles = render_imessage(markdown, 2_000);
    assert_eq!(bubbles.len(), 1);
    let bubble = bubbles.remove(0);
    let found = runs(&bubble);
    (bubble.text, found)
}

fn styled(runs: &[(&str, Style)]) -> Vec<(String, Style)> {
    runs.iter().map(|(t, s)| ((*t).to_string(), *s)).collect()
}

use Style::{Bold, Italic, Strikethrough, Underline};

#[test]
fn each_marker_becomes_its_style_on_exactly_its_words() {
    let (text, found) =
        one("**Bold** __too__, *italic* _too_, ~~struck~~, <u>under</u> <U>lined</U>.");
    assert_eq!(text, "Bold too, italic too, struck, under lined.");
    assert_eq!(
        found,
        styled(&[
            ("Bold", Bold),
            ("too", Bold),
            ("italic", Italic),
            ("too", Italic),
            ("struck", Strikethrough),
            ("under", Underline),
            ("lined", Underline),
        ])
    );
}

#[test]
fn nested_markers_stack() {
    let (text, found) = one("***both*** and **bold with *italic* inside**");
    assert_eq!(text, "both and bold with italic inside");
    assert_eq!(
        found,
        styled(&[
            ("both", Bold),
            ("both", Italic),
            ("bold with italic inside", Bold),
            ("italic", Italic),
        ])
    );
}

#[test]
fn offsets_count_utf16_units_so_emoji_before_a_range_dont_shift_it() {
    let bubble = render_imessage("👍🏽 naïve **重要** 🎉 *ok*", 2_000).remove(0);
    assert_eq!(runs(&bubble), styled(&[("重要", Bold), ("ok", Italic)]));
    // 👍🏽 is four UTF-16 units.
    assert_eq!(bubble.formatting[0].start, 11);
    assert_eq!(
        json!(bubble.formatting[0]),
        json!({"start": 11, "length": 2, "styles": ["bold"]})
    );
}

#[test]
fn headings_are_bold_and_links_lists_and_tables_keep_their_text() {
    let (text, found) = one(
        "## Plan for *Friday*\n- **Dinner** at 6\n  - [the *menu*](https://example.com/m)\n\n\
         | Env | Result |\n|---|---|\n| prod | **ok** |\n\nNotes\n=====\nBye",
    );
    assert_eq!(
        text,
        "Plan for Friday\n- Dinner at 6\n  - the menu (https://example.com/m)\n\n\
         - Env: prod, Result: ok\n\nNotes\nBye"
    );
    assert_eq!(
        found,
        styled(&[
            ("Plan for Friday", Bold),
            ("Friday", Italic),
            ("Dinner", Bold),
            ("menu", Italic),
            ("ok", Bold),
            ("Notes", Bold),
        ])
    );
}

#[test]
fn what_only_looks_like_markup_stays_plain() {
    for text in [
        "snake_case_name, 2 * 3 * 4 and 2**3 + 4**2",
        "Streaming **half a thought",
        "an open <u>tag and a stray </u",
        "<u></u> with nothing in it",
        "a <ul> list",
    ] {
        assert_eq!(one(text), (text.to_string(), vec![]));
    }
    let (text, found) = one("\\*not italic\\*, `**code**`\n```\n**code** <u>x</u>\n```");
    assert_eq!(text, "*not italic*, **code**\n\n**code** <u>x</u>");
    assert_eq!(found, vec![]);
}

#[test]
fn formatting_that_runs_across_a_split_carries_on_in_the_next_message() {
    let bubbles = render_imessage(
        "Start here. **This part is bold and long enough to cross the split.** Then *the end*.",
        40,
    );
    let texts: Vec<&str> = bubbles.iter().map(|b| b.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "Start here.",
            "This part is bold and long enough to",
            "cross the split. Then the end."
        ]
    );
    let found: Vec<_> = bubbles.iter().map(runs).collect();
    assert_eq!(
        found,
        [
            vec![],
            styled(&[("This part is bold and long enough to", Bold)]),
            styled(&[("cross the split.", Bold), ("the end", Italic)]),
        ]
    );
}

/// Every letter knows the style it was written in: capitals only inside `**`, digits only inside
/// `*`. Whatever the split, each one arrives in its style and nothing else gets any.
#[test]
fn any_split_keeps_every_character_in_its_own_style() {
    let tokens = [
        "**BOLD**",
        "**LONGER BOLD WORDS HERE**",
        "*12 34 5*",
        "**ÜÑÎ 👍🏽 CODE**",
        "plain",
        "🇺🇸",
        "naïve.",
        "日本語。",
        "https://example.com/a_b?c=x",
        "\n",
        "\n\n",
        "- ",
    ];
    let mut seed: u64 = 0x1dea;
    let mut next = |n: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) as usize) % n
    };
    for _ in 0..3_000 {
        let markdown: String = (0..1 + next(30))
            .map(|_| format!("{} ", tokens[next(tokens.len())]))
            .collect();
        for limit in [16, 23, 40, 100] {
            for bubble in render_imessage(&markdown, limit) {
                let units: Vec<u16> = bubble.text.encode_utf16().collect();
                let mut at = 0;
                for c in bubble.text.chars() {
                    let here: Vec<Style> = bubble
                        .formatting
                        .iter()
                        .filter(|r| r.start <= at && at < r.start + r.length)
                        .flat_map(|r| r.styles.clone())
                        .collect();
                    let want: &[Style] = if c.is_uppercase() {
                        &[Bold]
                    } else if c.is_ascii_digit() {
                        &[Italic]
                    } else if c.is_lowercase() {
                        &[]
                    } else {
                        at += c.len_utf16();
                        continue;
                    };
                    assert_eq!(here, want, "{c:?} in {bubble:?} from {markdown:?}");
                    at += c.len_utf16();
                }
                for r in &bubble.formatting {
                    assert!(r.length > 0 && r.start + r.length <= units.len());
                }
            }
        }
    }
}

// ---- what goes to BlueBubbles -----------------------------------------------------------------

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// A BlueBubbles stand-in. Chats list `services` as their people's; a formatted send answers
/// `formatted_status`.
fn bluebubbles(services: Value, formatted_status: u16) -> (IMessageHandler, Calls) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr().to_ip().unwrap());
    let calls: Calls = Arc::default();
    let log = Arc::clone(&calls);
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let body: Value = serde_json::from_str(&body).unwrap_or_default();
            let people: Vec<Value> = services
                .as_array()
                .unwrap()
                .iter()
                .map(|s| json!({"address": "+15550100123", "service": s}))
                .collect();
            let status = if body.get("textFormatting").is_some() {
                formatted_status
            } else {
                200
            };
            let path = req.url().split('?').next().unwrap_or_default().to_string();
            log.lock().unwrap().push((path, body.clone()));
            let error = if status == 400 {
                "Text formatting is only supported on macOS Sequoia (15) and newer"
            } else {
                "scripted"
            };
            let reply = json!({"status": status, "error": {"message": error}, "data": if status == 200 { json!({
                "guid": format!("m-{}", log.lock().unwrap().len()), "participants": people,
                "chats": [{"guid": body["chatGuid"]}], "text": body["message"],
                "isFromMe": true, "isDelivered": false, "error": 0
            }) } else { Value::Null }});
            let _ = req.respond(
                tiny_http::Response::from_string(reply.to_string()).with_status_code(status),
            );
        }
    });
    let api = BlueBubblesApi::new(BlueBubblesConfig {
        base_url: url,
        password: "pass".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    })
    .unwrap();
    let handler = IMessageHandler::new(
        Arc::new(api),
        no_lookup(),
        Arc::new(NullSink),
        Arc::new(ShutdownSignal::default()),
    );
    (handler, calls)
}

fn message(chat: &str, text: &str) -> OutboundParams {
    OutboundParams {
        in_reply_to: None,
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        idempotency_key: "k".into(),
        transport: "imessage".into(),
        conversation_id: chat.into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: text.into(),
        composed_ui: None,
        attachments: vec![],
    }
}

/// The message texts sent, each with its `textFormatting`.
fn sent(calls: &Calls) -> Vec<(String, Value)> {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.ends_with("/message/text"))
        .map(|(_, b)| {
            (
                b["message"].as_str().unwrap().to_string(),
                b["textFormatting"].clone(),
            )
        })
        .collect()
}

#[test]
fn only_a_blue_bubble_chat_is_sent_formatting() {
    let bold = json!([{"start": 7, "length": 4, "styles": ["bold"]}]);
    let cases = [
        ("iMessage;-;+15550100123", json!([]), true),
        ("any;-;+15550100123", json!(["iMessage"]), true),
        ("any;+;trip", json!(["iMessage", "iMessage"]), true),
        // One green bubble makes the whole group green.
        ("any;+;trip", json!(["iMessage", "SMS"]), false),
        ("any;-;+15550100123", json!(["SMS"]), false),
        ("any;-;+15550100123", json!([]), false),
        ("SMS;-;+15550100123", json!(["iMessage"]), false),
        ("RCS;-;+15550100123", json!(["iMessage"]), false),
    ];
    for (chat, services, blue) in cases {
        let (handler, calls) = bluebubbles(services.clone(), 200);
        handler.outbound(message(chat, "Lunch, **noon**?")).unwrap();
        let want = if blue { bold.clone() } else { Value::Null };
        assert_eq!(
            sent(&calls),
            [("Lunch, noon?".to_string(), want)],
            "{chat} {services}"
        );
    }
}

#[test]
fn an_unformatted_message_asks_nothing_extra_of_the_server() {
    let (handler, calls) = bluebubbles(json!(["iMessage"]), 200);
    handler
        .outbound(message("any;-;+15550100123", "On my way"))
        .unwrap();
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(sent(&calls), [("On my way".to_string(), Value::Null)]);
}

#[test]
fn a_server_that_refuses_formatting_still_delivers_the_words_once() {
    let chat = "iMessage;-;+15550100123";
    let (handler, calls) = bluebubbles(json!([]), 400);
    handler.outbound(message(chat, "**Yes**")).unwrap();
    let sends = sent(&calls);
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1], ("Yes".to_string(), Value::Null));

    // A failure that can pass may have sent it: the host's retry decides, not a second send.
    let (handler, calls) = bluebubbles(json!([]), 500);
    assert!(handler.outbound(message(chat, "**Yes**")).is_err());
    assert_eq!(sent(&calls).len(), 1);
    let retry = handler
        .recover_outbound(message(chat, "**Yes**"))
        .unwrap_err();
    assert_eq!(retry.code, ouro_sense_sdk::code::UNCONFIRMED);
    assert_eq!(
        sent(&calls).len(),
        1,
        "an HTTP 500 alone cannot justify a second post"
    );
}

#[test]
fn a_long_reply_sends_each_part_with_its_own_ranges() {
    let (handler, calls) = bluebubbles(json!([]), 200);
    let text = format!("{}\n\n**Second** part", "a".repeat(1_995));
    handler
        .outbound(message("iMessage;-;+15550100123", &text))
        .unwrap();
    let sends = sent(&calls);
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].1, Value::Null);
    assert_eq!(
        sends[1],
        (
            "Second part".to_string(),
            json!([{"start": 0, "length": 6, "styles": ["bold"]}])
        )
    );
    assert_eq!(format_for_imessage("**Second** part"), "Second part");
}

/// A send that doesn't then ask what became of the text, for a stand-in server that counts calls.
fn no_lookup() -> OutboundConfig {
    OutboundConfig {
        verdict_wait: Duration::ZERO,
        ..OutboundConfig::default()
    }
}
