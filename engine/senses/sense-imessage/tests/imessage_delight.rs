//! How replies read on a phone, what a tapback keeps about the message it reacted to, and that
//! the typing indicator never outlives the work it shows.

use ouro_sense_sdk::{
    ContentBlock, HostMeta, MemorySink, OutboundKind, OutboundParams, SenseHandler, TelemetrySink,
    TypingParams, TypingState, now_ms,
};
use sense_imessage::event::{ParsedEvent, SNIPPET_CHARS, parse_webhook_event};
use sense_imessage::outbound::{MAX_TYPING_CLEAR_ATTEMPTS, TYPING_CLEAR_RETRY_BASE_MS};
use sense_imessage::{
    BlueBubblesApi, BlueBubblesConfig, IMessageHandler, OutboundConfig, ShutdownSignal,
    chunk_imessage, format_for_imessage,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CHAT: &str = "iMessage;-;+15550100123";

// ---- clean text on a phone ----------------------------------------------------------------

#[test]
fn an_approval_shows_its_command_as_written() {
    let card = "**Approval needed**\n\nRun `shell`\n\n```\n{\"command\":\"rm *_old* | wc\"}\n```\n\n- Needs: Family trust or higher\n\nReply 1 to Approve";
    assert_eq!(
        format_for_imessage(card),
        "Approval needed\n\nRun shell\n\n{\"command\":\"rm *_old* | wc\"}\n\n- Needs: Family trust or higher\n\nReply 1 to Approve"
    );
}

#[test]
fn markdown_markers_come_off_and_the_words_stay() {
    let md = "## Plan for **Friday**\n\
              ***All set***, _really_ __truly__ ~~maybe~~ done.\n\
              Use `npm test`, then `` a ` tick ``.";
    assert_eq!(
        format_for_imessage(md),
        "Plan for Friday\nAll set, really truly maybe done.\nUse npm test, then a ` tick."
    );

    // Names, math, globs and approximations that only look like markup stay as written.
    let kept = "snake_case_name, 2 * 3 * 4, 2*3*4, 2**3 + 4**2, file_*.log, ~5 min, C:\\Users\\me";
    assert_eq!(format_for_imessage(kept), kept);

    assert_eq!(
        format_for_imessage("\\*not italic\\* and \\_not either\\_"),
        "*not italic* and _not either_"
    );
    assert_eq!(format_for_imessage("**重要**的事情"), "重要的事情");
    assert_eq!(
        format_for_imessage("Streaming **half a thought"),
        "Streaming **half a thought"
    );
}

#[test]
fn links_read_as_label_then_url_without_repeating_the_url() {
    let f = format_for_imessage;
    assert_eq!(
        f("See [Release PR #42](https://github.com/ourostack/ouroboros/pull/42) for details."),
        "See Release PR #42 (https://github.com/ourostack/ouroboros/pull/42) for details."
    );
    assert_eq!(
        f("[https://example.com/a](https://example.com/a)"),
        "https://example.com/a"
    );
    assert_eq!(
        f("[example.com](https://www.example.com/)"),
        "https://www.example.com/"
    );
    assert_eq!(
        f("[Docs](https://example.com/docs \"The docs\")"),
        "Docs (https://example.com/docs)"
    );
    assert_eq!(
        f("![Build chart](https://example.com/chart.png)"),
        "Build chart (https://example.com/chart.png)"
    );
    assert_eq!(
        f("Open <https://example.com/a_b_c> now"),
        "Open https://example.com/a_b_c now"
    );
    assert_eq!(
        f("Write [me](mailto:me@example.com) or <you@example.com>"),
        "Write me (me@example.com) or you@example.com"
    );
    assert_eq!(f("Jump to [setup](#setup)"), "Jump to setup");
    assert_eq!(
        f("**[Runbook](https://example.com/runbook)**"),
        "Runbook (https://example.com/runbook)"
    );
    assert_eq!(
        f("[Wiki](https://en.wikipedia.org/wiki/Tilde_(disambiguation))"),
        "Wiki (https://en.wikipedia.org/wiki/Tilde_(disambiguation))"
    );
    assert_eq!(
        f("[Spec](<https://example.com/a b> 'hover text')"),
        "Spec (https://example.com/a b)"
    );
    // Brackets that are not a link stay, and so does every URL in them.
    assert_eq!(
        f("[1](see https://example.com/a) and [2](x > https://example.com/b)"),
        "[1](see https://example.com/a) and [2](x > https://example.com/b)"
    );

    // Bare URLs keep their underscores and stars, even inside emphasis.
    let bare = "Logs: https://example.com/runs/a_b_c/*/latest?x=1&y=2_3";
    assert_eq!(f(bare), bare);
    assert_eq!(f("**https://example.com/x_y**"), "https://example.com/x_y");
    assert_eq!(
        f("_see https://example.com/a_b and more_"),
        "see https://example.com/a_b and more"
    );
}

#[test]
fn code_blocks_keep_every_line_and_indent_set_apart_by_blank_lines() {
    let md = "Run this:\n\
              ```bash\n  npm test\n\n  echo \"**not bold**\" # `kept`\n```\n\
              Then:\n~~~\nlet _x = [a](b);\n~~~";
    assert_eq!(
        format_for_imessage(md),
        "Run this:\n\n  npm test\n\n  echo \"**not bold**\" # `kept`\n\nThen:\n\nlet _x = [a](b);"
    );
    // A reply still streaming, its fence not yet closed.
    assert_eq!(
        format_for_imessage("Here:\n```\nfn main() {"),
        "Here:\n\nfn main() {"
    );
    // A fence indented under a list item gives its code that indent back.
    assert_eq!(
        format_for_imessage("- Step one:\n  ```\n  cargo test\n    --all\n  ```"),
        "- Step one:\n\ncargo test\n  --all"
    );
}

#[test]
fn lists_tables_quotes_and_headings_stay_legible() {
    let md = "Steps\n=====\n\
              * one\n* two\n  + nested *detail*\n1. first\n2) second\n\n---\n\n\
              > **Note:** keep the quote\n\n\
              | Env | Result | Notes |\n|:---|:---:|---|\n| prod | **ok** | |\n\
              | staging | `failed` | retry \\| later |\n\n\
              | Owner | Status |\n| --- | --- |";
    assert_eq!(
        format_for_imessage(md),
        "Steps\n- one\n- two\n  - nested detail\n1. first\n2) second\n\n\
         > Note: keep the quote\n\n\
         - Env: prod, Result: ok\n- Env: staging, Result: failed, Notes: retry | later\n\n\
         Owner, Status"
    );
    // A heading opens a new paragraph; a line of pipes with no divider is just text.
    assert_eq!(
        format_for_imessage("Intro line\n### Details\nA | B"),
        "Intro line\n\nDetails\nA | B"
    );
    assert_eq!(
        format_for_imessage("# Learning C#\n## Steps ##"),
        "Learning C#\n\nSteps"
    );
    assert_eq!(
        format_for_imessage("  \n\n  Leading spaces\n\n\n\nnext  "),
        "Leading spaces\n\nnext"
    );
}

#[test]
fn any_markdown_formats_without_losing_a_url() {
    let tokens = [
        "*",
        "**",
        "***",
        "_",
        "__",
        "~",
        "~~",
        "`",
        "``",
        "```",
        "~~~",
        "\\",
        "[",
        "]",
        "(",
        ")",
        "![",
        "](",
        "<",
        ">",
        "|",
        "| --- |",
        "#",
        "## ",
        "> ",
        "- ",
        "* ",
        "1. ",
        "=====",
        "---",
        "word",
        "naïve",
        "日本語",
        "🇺🇸",
        "👍🏽",
        "e\u{301}",
        "snake_case",
        "2*3",
        "https://example.com/a_b?c=1",
        "mailto:me@example.com",
        "\n",
        "\n\n",
        "    ",
        " ",
    ];
    let url = "https://example.com/a_b?c=1";
    let mut seed: u64 = 0xf0f0;
    let mut next = |n: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) as usize) % n
    };
    for _ in 0..20_000 {
        let len = 1 + next(40);
        let text: String = (0..len).map(|_| tokens[next(tokens.len())]).collect();
        let formatted = format_for_imessage(&text);
        // Every URL that stands on its own (not glued to the token after it) comes out whole.
        // Two places may drop one, and this alphabet only rules out the first: a code fence's
        // info string, which Markdown never shows either, and the header of a table column
        // empty in every row, which goes with its column.
        let standalone = text
            .lines()
            .filter(|l| !l.trim_start().starts_with("```") && !l.trim_start().starts_with("~~~"))
            .flat_map(|l| l.split(char::is_whitespace))
            .filter(|w| *w == url)
            .count();
        assert!(
            formatted.matches(url).count() >= standalone,
            "lost a URL formatting {text:?} into {formatted:?}"
        );
        let _ = chunk_imessage(&formatted, 16 + next(64));
    }
}

// ---- long replies, split well ---------------------------------------------------------------

#[test]
fn long_replies_split_at_paragraph_breaks_first() {
    let text = "Alpha paragraph has a few words.\n\n\
                Bravo paragraph has a few more words in it.\n\n\
                Charlie ends it.";
    assert_eq!(
        chunk_imessage(text, 50),
        vec![
            "Alpha paragraph has a few words.",
            "Bravo paragraph has a few more words in it.",
            "Charlie ends it.",
        ]
    );
}

#[test]
fn a_long_paragraph_splits_where_a_sentence_ends() {
    let text = "Dr. Lee reviewed the plan with Mr. Park today. They agreed on e.g. the rollout \
                order. Shipping starts Monday.";
    assert_eq!(
        chunk_imessage(text, 60),
        vec![
            "Dr. Lee reviewed the plan with Mr. Park today.",
            "They agreed on e.g. the rollout order.",
            "Shipping starts Monday.",
        ]
    );
    let japanese = "今日は晴れです。明日は雨が降るでしょう。週末は曇りです。";
    assert_eq!(
        chunk_imessage(japanese, 20),
        vec![
            "今日は晴れです。明日は雨が降るでしょう。",
            "週末は曇りです。"
        ]
    );
}

#[test]
fn the_last_message_is_never_a_stray_word() {
    let text = "one two three four five six seven eight nine ten eleven";
    let chunks = chunk_imessage(text, 50);
    assert_eq!(
        chunks,
        vec!["one two three four five six seven eight", "nine ten eleven"]
    );

    // A list whose last item would go out alone moves one more item with it.
    let list: String = (1..=9).map(|i| format!("- item number {i}\n")).collect();
    let chunks = chunk_imessage(list.trim_end(), 130);
    assert_eq!(chunks.len(), 2, "{chunks:?}");
    assert!(chunks.iter().all(|c| c.lines().count() >= 2), "{chunks:?}");
}

#[test]
fn urls_are_never_split_even_when_longer_than_a_message() {
    let url = "https://example.com/reports/2026/q4/summary?team=imessage&view=full";
    let text = format!("The quarterly report is ready for review at {url} whenever you can.");
    for limit in [16, 20, 30, 40, 50, 60, 70, 80, 120] {
        let chunks = chunk_imessage(&text, limit);
        assert!(
            chunks.iter().any(|c| c.contains(url)),
            "URL split at limit {limit}: {chunks:?}"
        );
        let glued = chunk_imessage(&format!("报告在这里{url}请查看。"), limit);
        assert!(glued.iter().any(|c| c.contains(url)), "{glued:?}");
        for c in &chunks {
            assert!(
                c.chars().count() <= limit || c == url,
                "chunk over {limit}: {c:?}"
            );
        }
    }
    // Label-then-URL links keep the URL whole too.
    let formatted = format_for_imessage(&format!("Read [the report]({url}) when you can."));
    let chunks = chunk_imessage(&formatted, 40);
    assert!(chunks.iter().any(|c| c.contains(url)), "{chunks:?}");
}

#[test]
fn emoji_flags_and_accents_are_never_cut_in_half() {
    let cases = [
        ("👍🏽".repeat(30), 2),
        ("🇺🇸🇯🇵".repeat(10), 2),
        ("👨\u{200D}👩\u{200D}👧".repeat(10), 5),
        ("e\u{301}".repeat(30), 2),
        ("1\u{FE0F}\u{20E3}".repeat(12), 3),
    ];
    for (text, unit) in cases {
        let chunks = chunk_imessage(&text, 17);
        assert!(chunks.len() > 1);
        assert_eq!(chunks.concat(), text);
        for c in &chunks {
            assert!(c.chars().count() <= 17, "{c:?}");
            assert_eq!(
                c.chars().count() % unit,
                0,
                "split inside a character: {c:?}"
            );
        }
    }
}

#[test]
fn a_message_that_starts_a_new_line_keeps_its_indentation() {
    let text = "Here is the config:\n\n    key: value\n    other: thing\n    third: entry";
    assert_eq!(
        chunk_imessage(text, 40),
        vec![
            "Here is the config:",
            "    key: value\n    other: thing",
            "    third: entry",
        ]
    );
}

#[test]
fn any_text_splits_within_the_limit_and_loses_nothing_but_spaces() {
    let tokens = [
        "word",
        "a",
        "longerword",
        "naïve",
        "日本語。",
        "🇺🇸",
        "👍🏽",
        "e\u{301}",
        "Dr.",
        "end.",
        "why?",
        "(aside)",
        "**bold**",
        "https://example.com/a_b?c=1",
        "https://example.org/x",
        "\n",
        "\n\n",
        "    indented",
        "-",
        "1.",
        "\u{2026}",
    ];
    let mut seed: u64 = 0x5eed;
    let mut next = |n: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) as usize) % n
    };
    for _ in 0..300 {
        let len = 1 + next(120);
        let mut text = String::new();
        for _ in 0..len {
            text.push_str(tokens[next(tokens.len())]);
            if next(3) > 0 {
                text.push(' ');
            }
        }
        for limit in [16, 23, 40, 64, 100] {
            let chunks = chunk_imessage(&text, limit);
            let squeeze = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
            assert_eq!(
                squeeze(&chunks.concat()),
                squeeze(&text),
                "{text:?} @ {limit}"
            );
            for c in &chunks {
                let single_url = c.starts_with("http") && !c.contains(char::is_whitespace);
                assert!(
                    c.chars().count() <= limit || single_url,
                    "{c:?} over {limit} in {text:?}"
                );
                assert!(!c.trim().is_empty() || chunks.len() == 1, "{chunks:?}");
            }
            for url in ["https://example.com/a_b?c=1", "https://example.org/x"] {
                let whole = text.matches(url).count();
                let kept: usize = chunks.iter().map(|c| c.matches(url).count()).sum();
                assert_eq!(kept, whole, "{url} split in {chunks:?}");
            }
        }
    }
}

// ---- tapbacks -------------------------------------------------------------------------------

/// A webhook for a tapback on `msg-target` from +1 555-010-0123, with `extra` fields.
fn tapback(event_type: &str, extra: Value) -> ParsedEvent {
    let mut data = json!({
        "guid": "tap-1",
        "isFromMe": false,
        "chatGuid": CHAT,
        "handle": {"address": "+1 (555) 010-0123"},
        "dateCreated": 1_700_000_000_000u64,
        "associatedMessageGuid": "p:0/msg-target",
    });
    for (k, v) in extra.as_object().unwrap() {
        data[k] = v.clone();
    }
    parse_webhook_event(&json!({"type": event_type, "data": data}), 1_000).unwrap()
}

fn reaction_of(parsed: &ParsedEvent) -> (String, Value) {
    let ParsedEvent::Inbound { params, .. } = parsed else {
        panic!("expected a reaction, got {parsed:?}");
    };
    let [
        ContentBlock::Reaction {
            target_external_id,
            name,
        },
    ] = params.content_blocks.as_slice()
    else {
        panic!(
            "expected one reaction block, got {:?}",
            params.content_blocks
        );
    };
    assert_eq!(target_external_id, "msg-target");
    assert!(
        params.transport_meta.get("reply_to").is_none(),
        "a tapback is not a reply"
    );
    assert_eq!(params.transport_meta["reaction"]["name"], json!(name));
    (name.clone(), params.transport_meta["reaction"].clone())
}

#[test]
fn a_tapback_keeps_the_text_it_reacted_to() {
    let parsed = tapback(
        "new-message",
        json!({"associatedMessageType": 2000, "text": "Loved \u{201C}See you at 6?\u{201D}"}),
    );
    let (name, reaction) = reaction_of(&parsed);
    assert_eq!(name, "heart");
    assert_eq!(
        reaction,
        json!({"name": "heart", "target": {"message_id": "msg-target", "text": "See you at 6?"}})
    );
    let ParsedEvent::Inbound { params, .. } = parsed else {
        unreachable!()
    };
    assert_eq!(params.sender_external_id, "+15550100123");
    assert_eq!(params.idempotency_key, "bb:reaction:tap-1");
}

#[test]
fn every_classic_tapback_has_its_canonical_name_however_it_is_sent() {
    let classic = [
        (2000, "love", "heart"),
        (2001, "like", "thumbs_up"),
        (2002, "dislike", "thumbs_down"),
        (2003, "laugh", "laugh"),
        (2004, "emphasize", "emphasize"),
        (2005, "question", "question"),
    ];
    for (code, bluebubbles_name, canonical) in classic {
        for kind in [
            json!(code),
            json!(code.to_string()),
            json!(bluebubbles_name),
        ] {
            let parsed = tapback(
                "new-message",
                json!({"associatedMessageType": kind, "text": "Reacted to \u{201C}hi\u{201D}"}),
            );
            let (name, reaction) = reaction_of(&parsed);
            assert_eq!(name, canonical, "{kind}");
            assert_eq!(reaction["target"]["text"], "hi");
        }
    }
}

#[test]
fn an_emoji_tapback_names_its_emoji() {
    let cases = [
        (
            "Reacted \u{1F389} to \u{201C}Shipped it \u{1F680}\u{201D}",
            "🎉",
            "🎉",
        ),
        ("Reacted 👍🏽 to \u{201C}ok\u{201D}", "thumbs_up", "👍🏽"),
        ("Reacted ❤️ to \u{201C}ok\u{201D}", "heart", "❤️"),
        (
            "Reacted 1\u{FE0F}\u{20E3} to \u{201C}pick one\u{201D}",
            "1\u{FE0F}\u{20E3}",
            "1\u{FE0F}\u{20E3}",
        ),
        ("Reacted 🇯🇵 to \u{201C}trip\u{201D}", "🇯🇵", "🇯🇵"),
        (
            "Reacted 🧑\u{200D}💻 to \u{201C}deploy\u{201D}",
            "🧑\u{200D}💻",
            "🧑\u{200D}💻",
        ),
        ("\u{201C}trip\u{201D} — 🔥", "🔥", "🔥"),
    ];
    for (summary, canonical, emoji) in cases {
        let parsed = tapback(
            "new-message",
            json!({"associatedMessageType": "2006", "text": summary}),
        );
        let (name, reaction) = reaction_of(&parsed);
        assert_eq!(name, canonical, "{summary}");
        assert_eq!(reaction["emoji"], emoji, "{summary}");
    }
    let named = tapback(
        "new-message",
        json!({"associatedMessageType": 2006, "associatedMessageEmoji": "👀", "text": "Reacted to an image"}),
    );
    let (name, reaction) = reaction_of(&named);
    assert_eq!(name, "eyes");
    assert_eq!(reaction["emoji"], "👀");
    assert!(reaction["target"].get("text").is_none());

    let unknown = tapback("new-message", json!({"associatedMessageType": "emoji"}));
    let (name, reaction) = reaction_of(&unknown);
    assert_eq!(name, "emoji");
    assert!(reaction.get("emoji").is_none());
}

#[test]
fn the_target_text_is_one_line_capped_and_found_in_any_quote_style() {
    let text_of = |extra: Value| {
        let mut extra = extra;
        extra["associatedMessageType"] = json!("love");
        reaction_of(&tapback("new-message", extra)).1["target"]
            .get("text")
            .cloned()
    };
    assert_eq!(
        text_of(
            json!({"associatedMessageText": "Lunch at noon?", "text": "Loved \u{201C}other\u{201D}"})
        ),
        Some(json!("Lunch at noon?"))
    );
    assert_eq!(
        text_of(
            json!({"text": "Loved \u{201C}line one\n\nline   two with \u{201C}inner\u{201D} quotes\u{201D}"})
        ),
        Some(json!("line one line two with \u{201C}inner\u{201D} quotes"))
    );
    assert_eq!(
        text_of(json!({"text": "Gefällt mir: \u{201E}Bis später\u{201C}"})),
        Some(json!("Bis später"))
    );
    assert_eq!(
        text_of(json!({"text": "A aimé \u{AB} À demain \u{BB}"})),
        Some(json!("À demain"))
    );
    assert_eq!(
        text_of(json!({"text": "\u{300C}了解\u{300D}に反応しました"})),
        Some(json!("了解"))
    );
    assert_eq!(
        text_of(json!({"text": "Loved \"plain quotes\""})),
        Some(json!("plain quotes"))
    );
    assert_eq!(text_of(json!({"text": "Loved an image"})), None);

    let long = "word ".repeat(100);
    let capped = text_of(json!({"text": format!("Loved \u{201C}{long}\u{201D}")})).unwrap();
    let capped = capped.as_str().unwrap();
    assert_eq!(capped.chars().count(), SNIPPET_CHARS);
    assert!(capped.ends_with('\u{2026}'));
}

#[test]
fn a_removed_tapback_is_ignored_never_read_as_a_message() {
    let removals = [
        json!(3000),
        json!(3001),
        json!(3002),
        json!(3003),
        json!(3004),
        json!(3005),
        json!("3001"),
        json!("-love"),
        json!("-question"),
        json!(3006),
        json!("3006"),
        json!(3007),
        json!("3007"),
    ];
    for kind in removals {
        for event_type in ["new-message", "updated-message"] {
            let parsed = tapback(
                event_type,
                json!({
                    "associatedMessageType": kind,
                    "text": "Removed a heart from \u{201C}See you at 6?\u{201D}",
                }),
            );
            assert_eq!(parsed, ParsedEvent::Ignored("removed_tapback"), "{kind}");
        }
    }
}

#[test]
fn a_tapback_resent_as_updated_message_is_not_recorded_twice() {
    let key = |event_type| {
        let ParsedEvent::Inbound { params, .. } =
            tapback(event_type, json!({"associatedMessageType": "like"}))
        else {
            panic!("expected a reaction");
        };
        (
            params.idempotency_key,
            params.transport_meta["event_type"].clone(),
        )
    };
    let (new_key, new_type) = key("new-message");
    let (updated_key, updated_type) = key("updated-message");
    assert_eq!(new_key, updated_key);
    assert_eq!(
        (new_type, updated_type),
        (json!("new-message"), json!("updated-message"))
    );
}

#[test]
fn a_message_resent_as_updated_message_keeps_one_key() {
    let key = |event_type| {
        let data = json!({
            "guid": "msg-1",
            "isFromMe": false,
            "chatGuid": CHAT,
            "handle": {"address": "+1 (555) 010-0123"},
            "text": "See you at 6?",
        });
        let parsed = parse_webhook_event(&json!({"type": event_type, "data": data}), 1_000);
        let Ok(ParsedEvent::Inbound { params, .. }) = parsed else {
            panic!("expected a message, got {parsed:?}");
        };
        params.idempotency_key
    };
    assert_eq!(key("new-message"), "bb:msg:msg-1");
    assert_eq!(key("updated-message"), "bb:msg:msg-1");
}

#[test]
fn stickers_still_arrive_as_messages_about_the_one_they_sit_on() {
    for kind in [json!(1000), json!("sticker"), json!(2007), json!("2007")] {
        let parsed = tapback(
            "new-message",
            json!({
                "associatedMessageType": kind,
                "attachments": [{"guid": "att-sticker", "mimeType": "image/png", "totalBytes": 10}],
            }),
        );
        let ParsedEvent::Inbound {
            params,
            pending_attachments,
        } = parsed
        else {
            panic!("expected the sticker as a message");
        };
        assert!(
            !params
                .content_blocks
                .iter()
                .any(|b| matches!(b, ContentBlock::Reaction { .. })),
            "{kind}"
        );
        assert_eq!(pending_attachments.len(), 1);
        assert_eq!(
            params.transport_meta["reply_to"]["message_id"],
            "msg-target"
        );
    }
}

// ---- typing never outlives the work ---------------------------------------------------------

/// How the BlueBubbles stand-in answers one call: with `status`, and, when `hold_until` names a
/// method, only once a later call with that method has arrived.
#[derive(Clone, Copy)]
struct Reply {
    status: u16,
    hold_until: Option<&'static str>,
}

const fn status(status: u16) -> Reply {
    Reply {
        status,
        hold_until: None,
    }
}

type Script = Arc<Mutex<Vec<(&'static str, &'static str, VecDeque<Reply>)>>>;

/// A BlueBubbles stand-in. It records every call as it arrives, answers each with the reply
/// queued for its method and path (200 once the queue is empty), and keeps whether a typing
/// indicator would be on the person's screen, applying each typing call as it is answered.
struct BlueBubbles {
    addr: SocketAddr,
    calls: Arc<Mutex<Vec<(String, String, Value)>>>,
    script: Script,
    typing_shown: Arc<Mutex<bool>>,
}

impl BlueBubbles {
    fn start() -> BlueBubbles {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let bb = BlueBubbles {
            addr,
            calls: Arc::default(),
            script: Arc::default(),
            typing_shown: Arc::default(),
        };
        let (calls, script, shown) = (
            Arc::clone(&bb.calls),
            Arc::clone(&bb.script),
            Arc::clone(&bb.typing_shown),
        );
        std::thread::spawn(move || {
            let mut texts = 0;
            let mut failed = Vec::new();
            for mut req in server.incoming_requests() {
                let method = req.method().to_string();
                let path = req.url().split('?').next().unwrap_or("").to_string();
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                let body = serde_json::from_str(&body).unwrap_or(Value::Null);
                let sent = body.clone();
                let arrived = {
                    let mut calls = calls.lock().unwrap();
                    calls.push((method.clone(), path.clone(), body));
                    calls.len()
                };
                let reply = script
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .find(|(m, p, q)| *m == method && path.ends_with(p) && !q.is_empty())
                    .and_then(|(_, _, q)| q.pop_front())
                    .unwrap_or(status(200));
                if path.ends_with("/message/text") {
                    texts += 1;
                }
                // As BlueBubbles 1.9.9 does: a text that Messages put an error on is only in its chat.
                let payload = if path.ends_with("/message/text") && reply.status == 500 {
                    failed.push(
                        json!({"guid": format!("bb-text-{texts}"), "text": sent["message"],
                        "isFromMe": true, "error": 33, "dateCreated": now_ms(), "attachments": [],
                        "dateDelivered": null, "dateRead": null, "isDelivered": false,
                        "chats": [{"guid": sent["chatGuid"]}]}),
                    );
                    json!({"status": 500, "message": "Message Send Error", "error": {
                        "type": "iMessage Error",
                        "message": "[500] Message sent with an error. See attached message"}})
                } else if path.starts_with("/api/v1/chat/") && path.ends_with("/message") {
                    json!({"status": 200, "data": failed})
                } else {
                    json!({"status": reply.status, "message": "scripted",
                        "data": {"guid": format!("bb-text-{texts}"), "error": 0}})
                }
                .to_string();
                let (shown, log) = (Arc::clone(&shown), Arc::clone(&calls));
                let answer = move || {
                    if let Some(awaited) = reply.hold_until {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while Instant::now() < deadline
                            && !log.lock().unwrap()[arrived..]
                                .iter()
                                .any(|(m, _, _)| m == awaited)
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    if path.ends_with("/typing") && reply.status == 200 {
                        *shown.lock().unwrap() = method == "POST";
                    }
                    let _ = req.respond(
                        tiny_http::Response::from_string(payload)
                            .with_status_code(tiny_http::StatusCode(reply.status)),
                    );
                };
                if reply.hold_until.is_some() {
                    std::thread::spawn(answer);
                } else {
                    answer();
                }
            }
        });
        bb
    }

    /// Queues replies for calls of `method` to paths ending in `path`.
    fn script(&self, method: &'static str, path: &'static str, replies: &[Reply]) {
        self.script
            .lock()
            .unwrap()
            .push((method, path, replies.iter().copied().collect()));
    }

    fn handler(&self, cfg: OutboundConfig, telemetry: Arc<dyn TelemetrySink>) -> IMessageHandler {
        let api = BlueBubblesApi::new(BlueBubblesConfig {
            base_url: format!("http://{}", self.addr),
            password: "pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        IMessageHandler::new(
            Arc::new(api),
            cfg,
            telemetry,
            Arc::new(ShutdownSignal::default()),
        )
    }

    fn count(&self, method: &str, path: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p, _)| m == method && p.ends_with(path))
            .count()
    }

    fn typing_shown(&self) -> bool {
        *self.typing_shown.lock().unwrap()
    }

    /// The text of each message sent, in order.
    fn texts(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p, _)| p.ends_with("/message/text"))
            .map(|(_, _, body)| body["message"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

fn typing(state: TypingState) -> TypingParams {
    TypingParams {
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
        },
        transport: "imessage".into(),
        conversation_id: CHAT.into(),
        thread_id: None,
        state,
    }
}

fn message(key: &str, text: &str) -> OutboundParams {
    OutboundParams {
        in_reply_to: None,
        meta: HostMeta {
            nonce: "n".into(),
            seq: 2,
        },
        idempotency_key: key.into(),
        transport: "imessage".into(),
        conversation_id: CHAT.into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: text.into(),
        composed_ui: None,
        attachments: vec![],
    }
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_send_that_fails_clears_typing_at_once() {
    let bb = BlueBubbles::start();
    bb.script("POST", "/message/text", &[status(500)]);
    let handler = bb.handler(OutboundConfig::default(), Arc::new(MemorySink::default()));

    handler.typing(typing(TypingState::Start));
    assert!(bb.typing_shown());
    assert!(handler.outbound(message("k-fails", "On it")).is_err());
    assert_eq!(bb.count("DELETE", "/typing"), 1);
    assert!(
        !bb.typing_shown(),
        "a failed send left the typing indicator up"
    );

    handler.tick(now_ms() + 30_000);
    assert_eq!(
        bb.count("POST", "/typing"),
        1,
        "typing came back after the failed send"
    );

    // A send with no typing showing makes no typing call at all.
    assert!(handler.outbound(message("k-quiet", "Hello")).is_ok());
    assert_eq!(bb.count("DELETE", "/typing"), 1);
}

#[test]
fn a_turn_that_ends_without_a_reply_clears_typing() {
    let bb = BlueBubbles::start();
    let handler = bb.handler(OutboundConfig::default(), Arc::new(MemorySink::default()));

    handler.typing(typing(TypingState::Start));
    handler.tick(now_ms() + 4_500);
    assert_eq!(bb.count("POST", "/typing"), 2);
    handler.typing(typing(TypingState::Stop));
    assert_eq!(bb.count("DELETE", "/typing"), 1);
    assert!(!bb.typing_shown());

    handler.tick(now_ms() + 30_000);
    assert_eq!(
        bb.count("POST", "/typing"),
        2,
        "no refresh after the turn ended"
    );
    assert_eq!(bb.count("DELETE", "/typing"), 1);
}

#[test]
fn a_typing_clear_bluebubbles_fails_is_retried_with_backoff_until_it_lands() {
    let bb = BlueBubbles::start();
    bb.script("DELETE", "/typing", &[status(503), status(503)]);
    let sink = Arc::new(MemorySink::default());
    let handler = bb.handler(OutboundConfig::default(), sink.clone());

    handler.typing(typing(TypingState::Start));
    let t0 = now_ms();
    handler.typing(typing(TypingState::Stop));
    assert_eq!(bb.count("DELETE", "/typing"), 1);
    assert!(bb.typing_shown(), "the first clear failed");

    handler.tick(t0 + TYPING_CLEAR_RETRY_BASE_MS / 2);
    assert_eq!(
        bb.count("DELETE", "/typing"),
        1,
        "retried before its backoff ended"
    );
    handler.tick(t0 + 10_000);
    assert_eq!(bb.count("DELETE", "/typing"), 2);
    handler.tick(t0 + 10_000 + 2 * TYPING_CLEAR_RETRY_BASE_MS + 1);
    assert_eq!(bb.count("DELETE", "/typing"), 3);
    assert!(!bb.typing_shown(), "the retried clear landed");

    handler.tick(t0 + 120_000);
    assert_eq!(
        bb.count("DELETE", "/typing"),
        3,
        "nothing owed once it landed"
    );
    assert_eq!(bb.count("POST", "/typing"), 1);
    let failed = sink
        .names()
        .iter()
        .filter(|n| *n == "typing_clear_failed")
        .count();
    assert_eq!(failed, 2);
}

#[test]
fn a_typing_clear_that_keeps_failing_stops_after_its_attempts() {
    let bb = BlueBubbles::start();
    bb.script("DELETE", "/typing", &[status(503); 8]);
    let sink = Arc::new(MemorySink::default());
    let handler = bb.handler(OutboundConfig::default(), sink.clone());

    handler.typing(typing(TypingState::Start));
    handler.typing(typing(TypingState::Stop));
    let mut now = now_ms();
    for _ in 0..10 {
        now += 60_000;
        handler.tick(now);
    }
    assert_eq!(
        bb.count("DELETE", "/typing"),
        MAX_TYPING_CLEAR_ATTEMPTS as usize
    );
    assert_eq!(
        sink.names().last().map(String::as_str),
        Some("typing_clear_abandoned")
    );

    // A refusal that can't pass (here 404) isn't retried at all.
    let bb = BlueBubbles::start();
    bb.script("DELETE", "/typing", &[status(404)]);
    let handler = bb.handler(OutboundConfig::default(), Arc::new(MemorySink::default()));
    handler.typing(typing(TypingState::Stop));
    handler.tick(now_ms() + 60_000);
    assert_eq!(bb.count("DELETE", "/typing"), 1);
}

#[test]
fn typing_again_cancels_a_clear_still_owed() {
    let bb = BlueBubbles::start();
    bb.script("DELETE", "/typing", &[status(503)]);
    let handler = bb.handler(OutboundConfig::default(), Arc::new(MemorySink::default()));

    handler.typing(typing(TypingState::Start));
    handler.typing(typing(TypingState::Stop));
    handler.typing(typing(TypingState::Start));
    handler.tick(now_ms() + 2_000);
    assert_eq!(
        bb.count("DELETE", "/typing"),
        1,
        "cleared a chat that is typing"
    );
    assert!(bb.typing_shown());
}

#[test]
fn a_keepalive_refresh_that_crosses_the_stop_is_cleared_once_it_lands() {
    let bb = BlueBubbles::start();
    // The start's indicator goes up at once; the refresh is held at BlueBubbles until the stop's
    // clear has arrived, so the two always cross.
    bb.script(
        "POST",
        "/typing",
        &[
            status(200),
            Reply {
                status: 200,
                hold_until: Some("DELETE"),
            },
        ],
    );
    let handler = Arc::new(bb.handler(OutboundConfig::default(), Arc::new(MemorySink::default())));

    handler.typing(typing(TypingState::Start));
    let refresh_at = now_ms() + 4_500;
    let upkeep = {
        let handler = Arc::clone(&handler);
        std::thread::spawn(move || handler.tick(refresh_at))
    };
    wait_until("the refresh to reach BlueBubbles", || {
        bb.count("POST", "/typing") == 2
    });
    // The turn ends while the refresh is in flight: its clear lands before the refresh does.
    handler.typing(typing(TypingState::Stop));
    upkeep.join().unwrap();

    assert!(
        !bb.typing_shown(),
        "a late refresh left the typing indicator up"
    );
    assert_eq!(bb.count("DELETE", "/typing"), 2);
}

#[test]
fn a_long_reply_retried_after_a_part_fails_sends_only_the_missing_parts() {
    let bb = BlueBubbles::start();
    bb.script("POST", "/message/text", &[status(200), status(500)]);
    let handler = bb.handler(
        OutboundConfig {
            max_chars: 40,
            ..OutboundConfig::default()
        },
        Arc::new(MemorySink::default()),
    );
    let text = "First part of the reply is here.\n\n\
                Second part of the reply follows.\n\n\
                Third part ends the reply.";

    assert!(handler.outbound(message("k-long", text)).is_err());
    let receipt = handler.outbound(message("k-long", text)).unwrap();
    assert_eq!(
        bb.texts(),
        vec![
            "First part of the reply is here.",
            "Second part of the reply follows.",
            "Second part of the reply follows.",
            "Third part ends the reply.",
        ]
    );
    assert_eq!(receipt.external_message_id, "bb-text-1");
    // A reply to a later part names that part.
    assert_eq!(receipt.other_message_ids.len(), 2);

    // The host's retry of a message that went out whole is answered from the receipt.
    let again = handler.outbound(message("k-long", text)).unwrap();
    assert_eq!(again.external_message_id, "bb-text-1");
    assert_eq!(bb.texts().len(), 4);
}
