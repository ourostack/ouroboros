//! MiniMax's thinking, the calls it writes out as text and the failures it reports in a reply,
//! over made-up streams. The cases with tags and calls are v1's, from
//! `src/__tests__/heart/core-printed-tool-calls.test.ts` and `core.test.ts`.

use crate::common::*;
use ouro_core::exec::{
    CancelToken, Effort, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelResponse,
    StopReason, ThinkingConfig, collect_response,
};
use ouro_core::message::{ContentBlock, Message};
use ouro_providers::catalog::{NoEffort, effort_taken};
use ouro_providers::{FakeResponse, FakeTransport, OpenAiCompatConfig, OpenAiCompatibleProvider};
use serde_json::{Value, json};
use std::sync::Arc;

/// The reply of ourostack/ouroboros#3770, word for word.
const PRINTED: &str = "]<]minimax[>[<invoke name=\"media_queue]<]minimax[>[</invoke>";
const BARE: &str =
    "<invoke name=\"media_queue\">\n<parameter name=\"limit\">5</parameter>\n</invoke>";

fn minimax(t: &Arc<FakeTransport>) -> OpenAiCompatibleProvider {
    OpenAiCompatibleProvider::new(OpenAiCompatConfig::minimax("test-key", None), t.clone())
}

/// A stream of these deltas that ends with `finish`.
fn stream(deltas: &[Value], finish: &str) -> String {
    let mut sse: String = (deltas.iter())
        .map(|delta| format!("data: {}\n\n", json!({ "choices": [{ "delta": delta }] })))
        .collect();
    let end = json!({ "choices": [{ "delta": {}, "finish_reason": finish }] });
    sse += &format!("data: {end}\n\ndata: [DONE]\n\n");
    sse
}

/// `text` as content deltas of `size` characters.
fn pieces(text: &str, size: usize) -> Vec<Value> {
    let chars: Vec<char> = text.chars().collect();
    (chars.chunks(size))
        .map(|piece| json!({ "content": piece.iter().collect::<String>() }))
        .collect()
}

fn a_call(name: &str, args: &Value) -> Value {
    json!({ "tool_calls": [{ "index": 0, "id": "c1", "function": { "name": name, "arguments": args.to_string() } }] })
}

fn all(deltas: &[Value], finish: &str) -> Vec<ModelEvent> {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&stream(deltas, finish)));
    events(&minimax(&t), &req("MiniMax-M3"))
}

fn reply(deltas: &[Value], finish: &str) -> ModelResponse {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&stream(deltas, finish)));
    let sent = minimax(&t).complete(&req("MiniMax-M3"), &CancelToken::new());
    collect_response(sent.unwrap()).unwrap()
}

fn thought(text: &str) -> ContentBlock {
    ContentBlock::Thinking {
        provider: "minimax".into(),
        thinking: text.into(),
        signature: None,
    }
}

#[test]
fn inline_thinking_is_never_in_the_answer_however_it_is_cut() {
    for (sent, answer, thinking) in [
        (
            "<think>The user asks.</think>Four.",
            "Four.",
            "The user asks.",
        ),
        (
            "<think>a</think>One.<think>b < c</think> Two.",
            "One. Two.",
            "ab < c",
        ),
        (
            "Half <think>still thinking </thi",
            "Half ",
            "still thinking </thi",
        ),
        (
            "a < b, <thin air> and <thi",
            "a < b, <thin air> and <thi",
            "",
        ),
        ("Tag `<think>` opens it.", "Tag `<think>` opens it.", ""),
        ("Ünï<think>é…</think>cödé", "Ünïcödé", "é…"),
        ("No thinking.", "No thinking.", ""),
    ] {
        for size in 1..=sent.chars().count() {
            let r = reply(&pieces(sent, size), "stop");
            assert_eq!(r.text(), answer, "{sent:?} by {size}");
            let blocks: Vec<_> = r.blocks.iter().filter(|b| b.is_thinking()).collect();
            let want = thought(thinking);
            let want: Vec<_> = (!thinking.is_empty())
                .then_some(&want)
                .into_iter()
                .collect();
            assert_eq!(blocks, want, "{sent:?} by {size}");
            assert_eq!(r.stop, StopReason::EndTurn);
        }
    }
}

#[test]
fn thinking_in_its_own_field_is_a_block_before_the_calls_it_led_to() {
    let r = reply(
        &[
            json!({ "reasoning_content": "Look " }),
            json!({ "reasoning_content": "it up." }),
            json!({ "content": "One sec." }),
            a_call("look", &json!({ "at": "queue" })),
        ],
        "tool_calls",
    );
    assert_eq!(
        r.blocks,
        [
            ContentBlock::text("One sec."),
            thought("Look it up."),
            ContentBlock::tool_use("c1", "look", json!({ "at": "queue" })),
        ]
    );
    assert_eq!(r.stop, StopReason::ToolUse);
}

#[test]
fn a_reply_of_only_thinking_is_blank_so_the_turn_asks_again() {
    let r = reply(&pieces("<think>hm", 4), "stop");
    assert_eq!((r.text().as_str(), r.stop), ("", StopReason::EndTurn));
    let r = reply(&[json!({ "reasoning_content": "hm" })], "length");
    assert_eq!((r.text().as_str(), r.stop), ("", StopReason::MaxTokens));
}

/// A request whose turn has made two calls, the first after thinking.
fn mid_turn() -> ModelRequest {
    let step = |id: &str, thinking: Option<ContentBlock>| {
        let mut blocks: Vec<ContentBlock> = thinking.into_iter().collect();
        blocks.push(ContentBlock::tool_use(id, "look", json!({})));
        [
            Message::assistant(blocks),
            Message::user(vec![ContentBlock::tool_result(id, "seen", false)]),
        ]
    };
    let mut r = req("MiniMax-M3");
    r.messages.extend(step("c1", Some(thought("Look first."))));
    r.messages.push(Message::user_text("a note"));
    r.messages.extend(step("c2", None));
    let foreign = ContentBlock::Thinking {
        provider: "anthropic".into(),
        thinking: "Not MiniMax's.".into(),
        signature: Some("sig".into()),
    };
    r.messages.extend(step("c3", Some(foreign)));
    r
}

#[test]
fn its_thinking_goes_back_with_the_step_it_led_to() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&stream(&pieces("ok", 2), "stop")));
    t.push(FakeResponse::sse(&stream(&pieces("ok", 2), "stop")));
    events(&minimax(&t), &mid_turn());
    // What the turn sends once MiniMax has refused the request.
    events(&minimax(&t), &mid_turn().repaired());
    let sent = body(&t, 0);
    assert_eq!(sent["reasoning_split"], true);
    let given: Vec<_> = (sent["messages"].as_array().unwrap().iter())
        .filter(|m| m["role"] == "assistant")
        .map(|m| m.get("reasoning_content").and_then(Value::as_str))
        .collect();
    assert_eq!(given, [Some("Look first."), None, None]);
    assert!(!body(&t, 1).to_string().contains("reasoning_content"));
}

#[test]
fn nothing_changes_for_the_others_on_this_adapter() {
    let sent = format!("<think>a</think>{PRINTED}");
    for config in [
        OpenAiCompatConfig::generic("compat", "https://compat.test/v1", "test-key"),
        OpenAiCompatConfig::openai("test-key"),
    ] {
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(&stream(&pieces(&sent, 5), "stop")));
        let ev = events(
            &OpenAiCompatibleProvider::new(config, t.clone()),
            &mid_turn(),
        );
        assert_eq!(text_of(&ev), sent);
        assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::EndTurn)));
        assert!(!body(&t, 0).to_string().contains("reasoning_"));
    }
}

#[test]
fn a_call_written_out_as_text_is_never_shown_however_it_is_cut() {
    let fenced = format!("```\n{BARE}\n```\n");
    for (sent, shown) in [
        (PRINTED.to_string(), ""),
        (format!("<think>look it up</think>{PRINTED}"), ""),
        (
            "<minimax:tool_call>\n<invoke name=\"look\"></invoke>\n</minimax:tool_call>".into(),
            "",
        ),
        (format!("let me look. {PRINTED}"), "let me look. "),
        (BARE.into(), ""),
        (format!("<think>look it up</think>\n{BARE}"), "\n"),
        (format!("Let me check.\n\n  {BARE}"), "Let me check.\n\n  "),
        (format!("{fenced}{BARE}"), &*fenced),
        (format!("Let me check. {BARE}"), "Let me check. "),
        (
            format!("Let me check.<think>hm</think>{BARE}"),
            "Let me check.",
        ),
        (format!("```ls```\n{BARE}"), "```ls```\n"),
        (format!("```\n~~~\n```\n{BARE}"), "```\n~~~\n```\n"),
    ] {
        for size in 1..=sent.chars().count() {
            for finish in ["stop", "length"] {
                let ev = all(&pieces(&sent, size), finish);
                assert_eq!(text_of(&ev), shown, "{sent:?} by {size}");
                assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::WroteCall)));
            }
        }
    }
}

#[test]
fn an_answer_may_talk_about_a_call_or_show_one_in_code() {
    for answer in [
        "A call starts with <invoke name=\"look\"> and ends with </invoke>.",
        "Like this:\n```xml\n<invoke name=\"look\">\n</invoke>\n```\nThat is all.",
        "````md\n```\n<invoke name=\"look\">\n</invoke>\n```\n````",
        "```\n~~~\n<invoke name=\"look\">\n</invoke>\n```",
        "Written `<invoke name=\"look\"></invoke>` or ``<invoke name=\"look\"></invoke>``, it does nothing.",
        "A backtick in it is fine: `` ` <invoke name=\"look\"></invoke> ``",
        "It may stop at <invoke name=\"look\"> <b>so</b>, or at <invoke name=\"look",
        "A line ends <invoke name=\nthere.",
        "<b>hi</b>\n<invoice name=\"may\">\n<inv",
        "a ]<] in the title, and the last bit: ]<]mini",
    ] {
        for size in 1..=answer.chars().count() {
            let r = reply(&pieces(answer, size), "stop");
            assert_eq!((r.text().as_str(), r.stop), (answer, StopReason::EndTurn));
        }
    }
}

#[test]
fn a_real_call_beside_the_text_still_counts() {
    let look = a_call("look", &json!({ "q": PRINTED }));
    let r = reply(
        &[json!({ "content": format!("checking. {PRINTED}") }), look],
        "tool_calls",
    );
    assert_eq!(
        r.blocks,
        [
            ContentBlock::text("checking. "),
            ContentBlock::tool_use("c1", "look", json!({ "q": PRINTED })),
        ]
    );
    assert_eq!(r.stop, StopReason::ToolUse);
}

#[test]
fn words_for_a_person_that_carry_a_call_are_not_sent() {
    for (tool, args) in [
        (
            "send_message",
            json!({ "conversation_id": "7", "text": format!("one sec {PRINTED}") }),
        ),
        ("send_message", json!({ "text": BARE })),
        ("rest", json!({ "hang_up": format!("Bye {PRINTED}") })),
    ] {
        let r = reply(&[a_call(tool, &args)], "tool_calls");
        assert_eq!(
            (r.blocks, r.stop),
            (vec![], StopReason::WroteCall),
            "{args}"
        );
    }
    for (tool, args) in [
        (
            "send_message",
            json!({ "text": "It writes `<invoke name=\"look\"></invoke>`." }),
        ),
        ("rest", json!({ "reason": PRINTED })),
    ] {
        let r = reply(&[a_call(tool, &args)], "tool_calls");
        assert_eq!(r.blocks, [ContentBlock::tool_use("c1", tool, args)]);
    }
}

#[test]
fn a_failure_in_base_resp_says_what_it_is_streamed_or_not() {
    let failed = |code: i64, words: &str| json!({ "base_resp": { "status_code": code, "status_msg": words } });
    let kind = |error: ModelError| match error {
        ModelError::QuotaExhausted(why) if why.contains("insufficient balance (1008)") => "quota",
        ModelError::SignInRefused { .. } => "sign-in",
        ModelError::RateLimited { .. } => "rate",
        ModelError::Unavailable(why) if why.contains("(2064)") => "unavailable",
        ModelError::ContextOverflow(_) => "overflow",
        ModelError::InvalidRequest(_) => "invalid",
        other => panic!("{other:?}"),
    };
    for (code, words, want) in [
        (1008, "insufficient balance", "quota"),
        (2049, "invalid api key", "sign-in"),
        (1002, "rate limit", "rate"),
        (2064, "high load", "unavailable"),
        (2013, "context window exceeds limit", "overflow"),
        (2013, "invalid params", "invalid"),
    ] {
        let reply = failed(code, words);
        let begun = json!({ "choices": [{ "delta": { "content": "Half" } }] });
        for sent in [
            FakeResponse::json(200, &reply),
            FakeResponse::sse(&format!("data: {reply}\n\n")),
            FakeResponse::sse(&format!("data: {begun}\n\ndata: {reply}\n\n")),
        ] {
            let t = Arc::new(FakeTransport::new());
            t.push(sent);
            assert_eq!(kind(fail(&minimax(&t), &req("MiniMax-M3"))), want, "{code}");
        }
    }
    let mut fine = failed(0, "");
    fine["choices"] = json!([{ "delta": { "content": "ok" }, "finish_reason": "stop" }]);
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&format!(
        "data: {fine}\n\ndata: [DONE]\n\n"
    )));
    assert_eq!(text_of(&events(&minimax(&t), &req("MiniMax-M3"))), "ok");
}

#[test]
fn thinking_in_words_for_a_person_is_taken_out_before_they_are_sent() {
    let args =
        json!({ "text": "<think>they seem upset</think>\n\nHi there.", "sense": "telegram" });
    let response = reply(&[a_call("send_message", &args)], "tool_calls");
    let sent = json!({ "text": "Hi there.", "sense": "telegram" });
    assert_eq!(
        response.blocks,
        [ContentBlock::tool_use("c1", "send_message", sent)]
    );
    // A file about thinking keeps every word.
    let args = json!({ "content": "<think>a</think> b" });
    let response = reply(&[a_call("write_file", &args)], "tool_calls");
    assert_eq!(
        response.blocks,
        [ContentBlock::tool_use("c1", "write_file", args)]
    );
}

#[test]
fn a_stray_backtick_or_a_listed_code_block_hides_no_thinking() {
    for (said, words) in [
        (
            "Press the ` key. <think>secret</think>Done",
            "Press the ` key. Done",
        ),
        (
            "- ```sh\n  ls\n  ```\n<think>secret</think>Done",
            "- ```sh\n  ls\n  ```\nDone",
        ),
        (
            "The tag is `<think>`, as text.",
            "The tag is `<think>`, as text.",
        ),
    ] {
        for size in [1, 3, 200] {
            let response = reply(&pieces(said, size), "stop");
            assert_eq!(response.text(), words, "{size}");
        }
    }
}

#[test]
fn a_listed_example_of_a_call_is_kept_and_a_call_cut_at_its_start_is_not_shown() {
    let example = "1. ```xml\n   <invoke name=\"x\">\n   ```\nThat is the format.";
    let response = reply(&pieces(example, 5), "stop");
    assert_eq!(response.text(), example);
    for said in [
        "Let me look. <invoke name=\"list_files\">",
        "Let me look. <invoke name=\"ls\">{\"path\":\".\"}</invoke>",
        "Let me look. ]<]minimax",
    ] {
        for size in [1, 4, 200] {
            let response = reply(&pieces(said, size), "stop");
            assert_eq!(response.text().trim(), "Let me look.", "{said} {size}");
            assert_eq!(response.stop, StopReason::WroteCall, "{said} {size}");
        }
    }
    // The start of an ordinary comparison is no mark.
    let response = reply(&pieces("It holds for a <", 2), "stop");
    assert_eq!(response.text(), "It holds for a <");
}

#[test]
fn a_refusal_that_breaks_off_is_still_a_refusal() {
    let t = Arc::new(FakeTransport::new());
    let piece = json!({ "choices": [{ "delta": { "refusal": "I can't do that." } }] });
    // A model that had begun to answer before it refused did some work on the request.
    let begun = json!({ "choices": [{ "delta": { "role": "assistant" } }] });
    for (before, worked) in [(String::new(), 0), (format!("data: {begun}\n\n"), 1)] {
        t.push(FakeResponse::sse(&format!("{before}data: {piece}\n\n")));
        let cancel = CancelToken::new();
        let sent = minimax(&t).complete(&req("MiniMax-M3"), &cancel);
        let Err(ModelError::Refused(why)) = collect_response(sent.unwrap()) else {
            panic!("not a refusal");
        };
        let own = ouro_core::Said::Model("I can't do that.".into());
        assert_eq!(why.said(), Some(&own));
        assert_eq!(cancel.model_work().len(), worked);
    }
}

#[test]
fn a_minimax_call_is_recorded_with_what_it_used() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(concat!(
        "data: {\"id\":\"made-up\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],",
        "\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":3}}\n\ndata: [DONE]\n\n"
    )));
    let attempts = Arc::new(Attempts::default());
    let cancel = CancelToken::new().with_model_calls(attempts.clone());
    let sent = minimax(&t).complete(&req("MiniMax-M3"), &cancel);
    collect_response(sent.unwrap()).unwrap();
    let calls = attempts.0.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].response_id.as_deref(), Some("made-up"));
    let usage = calls[0].usage.unwrap();
    assert_eq!(
        (usage.total_input_tokens, usage.output_tokens),
        (Some(17), Some(3))
    );
    assert_eq!(usage.input_tokens, None);
    let priced = usage.measured().unwrap();
    assert_eq!((priced.input_tokens, priced.output_tokens), (17, 3));
}

/// Its prices: <https://platform.minimax.io/docs/guides/pricing-paygo>, 2 January 2027.
#[test]
fn a_reply_partly_read_from_the_cache_costs_what_minimax_asks() {
    let t = Arc::new(FakeTransport::new());
    let end = json!({
        "choices": [{ "delta": { "content": "Four." }, "finish_reason": "stop" }],
        "usage": {
            "prompt_tokens": 300_000,
            "completion_tokens": 10_000,
            "prompt_tokens_details": { "cached_tokens": 200_000 }
        }
    });
    t.push(FakeResponse::sse(&format!(
        "data: {end}\n\ndata: [DONE]\n\n"
    )));
    let sent = minimax(&t).complete(&req("MiniMax-M3"), &CancelToken::new());
    let used = collect_response(sent.unwrap()).unwrap().usage;
    let usd = ouro_providers::prices::list_price("minimax", "MiniMax-M3", &used).unwrap();
    // $0.30 a million for 100,000 new tokens, $0.06 for 200,000 cached, $1.20 for the answer.
    assert!((usd - (0.030 + 0.012 + 0.012)).abs() < 1e-9, "{usd}");
}

/// Its levels: <https://platform.minimax.io/docs/guides/text-models-matrix.md>, 2 January 2027.
#[test]
fn minimax_is_sent_the_effort_it_takes() {
    let sent = |model: &str, effort: Option<Effort>| {
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(&stream(&pieces("Hi.", 9), "stop")));
        let mut r = req(model);
        r.effort = effort;
        r.thinking = Some(ThinkingConfig {
            adaptive: true,
            budget_tokens: None,
        });
        events(&minimax(&t), &r);
        t.last_request().unwrap().body_json().unwrap()
    };
    for asked in ["low", "medium", "high", "xhigh", "max"] {
        let effort = Effort::parse(asked).unwrap();
        for model in [
            "MiniMax-M3.1-Flash",
            "MiniMax-M4",
            "MiniMax-M4-Highspeed",
            "minimax-m4",
        ] {
            let body = sent(model, Some(effort));
            assert_eq!(body["reasoning_effort"], asked, "{model}");
            let told = effort_taken("minimax", model, effort);
            assert_eq!(told.as_deref(), Ok(asked), "{model}");
        }
        // M3 thinks or doesn't. What the others take, nobody has looked up.
        for model in ["MiniMax-M3", "MiniMax-M2.5", "MiniMax-M4.5", "MiniMax-M9"] {
            assert_eq!(sent(model, Some(effort)), sent(model, None), "{model}");
            let told = effort_taken("minimax", model, effort);
            assert_eq!(told, Err(NoEffort::NoSetting), "{model}");
        }
    }
    // Nobody asked, so the model keeps its own default, as `set_effort` says.
    for model in ["MiniMax-M3.1-Flash", "MiniMax-M3"] {
        assert!(sent(model, None).get("reasoning_effort").is_none());
    }
}
