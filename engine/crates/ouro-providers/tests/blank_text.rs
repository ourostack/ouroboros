#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! A history holding whitespace-only text (a silent turn stored as "\n", an empty assistant
//! message) must still serialize to a request every provider accepts: Anthropic answers a
//! blank text block with HTTP 400 and the whole conversation stops answering.

use ouro_core::exec::{ModelRequest, SystemBlock};
use ouro_core::message::{CompactionKind, ContentBlock, Message};
use ouro_providers::chat::{ChatOptions, MaxTokensField};
use serde_json::Value;

fn blank_history() -> ModelRequest {
    ModelRequest::new(
        "outward",
        "claude-test",
        vec![
            Message::user_text("hi"),
            Message::assistant_text("\n"),
            Message::user_text("  "),
            Message::assistant(vec![]),
            Message::user(vec![
                ContentBlock::text("there"),
                ContentBlock::text(" \n\t"),
            ]),
            Message::assistant(vec![
                ContentBlock::text(" "),
                ContentBlock::tool_use("t1", "noop", serde_json::json!({})),
            ]),
            Message::user(vec![ContentBlock::tool_result("t1", "\n", false)]),
        ],
    )
}

/// Every string a provider reads as text (`text`, a message's or tool result's `content`, a
/// function call's `output`, `instructions`), wherever it sits in the body.
fn texts(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                if matches!(k.as_str(), "text" | "content" | "output" | "instructions")
                    && let Value::String(s) = x
                {
                    out.push(s.clone());
                }
                texts(x, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| texts(x, out)),
        _ => {}
    }
}

fn assert_no_blank_text(body: &Value) {
    let mut found = Vec::new();
    texts(body, &mut found);
    assert!(
        found.iter().all(|t| !t.trim().is_empty()),
        "blank text block in {body:#}"
    );
}

#[test]
fn anthropic_drops_blank_text_and_messages_left_empty() {
    let body = ouro_providers::anthropic::build_body(&blank_history()).unwrap();
    assert_no_blank_text(&body);
    let msgs = body["messages"].as_array().unwrap();
    assert!(
        msgs.iter()
            .all(|m| !m["content"].as_array().unwrap().is_empty())
    );
    let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "user", "assistant", "user"]);
}

#[test]
fn chat_drops_blank_text_and_messages_left_empty() {
    let body = ouro_providers::chat::build_body(
        &blank_history(),
        &ChatOptions {
            max_tokens_field: MaxTokensField::MaxTokens,
            reasoning_effort: None,
            max_output_tokens_limit: None,
        },
    )
    .unwrap();
    let msgs = body["messages"].as_array().unwrap();
    assert_no_blank_text(&body);
    let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "user", "assistant", "tool"]);
    assert_eq!(msgs[2]["content"], Value::Null);
}

#[test]
fn responses_drops_blank_text_and_messages_left_empty() {
    let body = ouro_providers::responses::build_body(&blank_history(), None).unwrap();
    assert_no_blank_text(&body);
    let kinds: Vec<String> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            format!(
                "{}:{}",
                i["type"].as_str().unwrap_or(""),
                i["role"].as_str().unwrap_or("")
            )
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "message:user",
            "message:user",
            "function_call:",
            "function_call_output:"
        ]
    );
}

/// The shape of the iMessage group history that kept failing with HTTP 400 on 2026-12-20:
/// every role, block kind, id and whitespace-only text exactly as stored (73 silent turns kept
/// as "\n", tool calls, a compaction summary, images), with every written word replaced by a
/// placeholder. Then the two messages that failed.
fn group_history() -> ModelRequest {
    let raw = include_str!("fixtures/group-chat-history-shape.json");
    let mut messages: Vec<Message> = serde_json::from_str(raw).unwrap();
    let blank = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(|b| matches!(b, ContentBlock::Text { text, .. } if text.trim().is_empty()))
        .count();
    assert_eq!(blank, 73, "the fixture keeps the stored blank blocks");
    messages.push(Message::user_text("user text failed 1"));
    messages.push(Message::user_text("user text failed 2"));
    let mut req = ModelRequest::new("outward", "claude-opus-5.5", messages);
    req.system = vec![SystemBlock::cached("system"), SystemBlock::plain(" \n")];
    req
}

#[test]
fn the_failing_group_history_builds_with_no_blank_text_for_every_wire() {
    let req = group_history();
    let anthropic = ouro_providers::anthropic::build_body(&req).unwrap();
    assert_no_blank_text(&anthropic);
    assert_eq!(anthropic["system"].as_array().unwrap().len(), 1);
    let last = anthropic["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"][0]["text"], "user text failed 2");

    let chat = ouro_providers::chat::build_body(
        &req,
        &ChatOptions {
            max_tokens_field: MaxTokensField::MaxTokens,
            reasoning_effort: None,
            max_output_tokens_limit: None,
        },
    )
    .unwrap();
    assert_no_blank_text(&chat);

    let responses = ouro_providers::responses::build_body(&req, None).unwrap();
    assert_no_blank_text(&responses);
}

#[test]
fn blank_tool_results_summaries_and_system_blocks_never_reach_a_wire() {
    let mut req = ModelRequest::new(
        "outward",
        "claude-test",
        vec![
            Message::user(vec![ContentBlock::CompactionSummary {
                kind: CompactionKind::Mechanical,
                model: None,
                text: "\n".into(),
            }]),
            Message::user_text("hi"),
            Message::assistant(vec![ContentBlock::tool_use(
                "t1",
                "noop",
                serde_json::json!({}),
            )]),
            Message::user(vec![ContentBlock::tool_result_with_media(
                "t1",
                " ",
                false,
                vec![ContentBlock::text("\n")],
            )]),
        ],
    );
    req.system = vec![SystemBlock::plain("\t")];
    let anthropic = ouro_providers::anthropic::build_body(&req).unwrap();
    assert_no_blank_text(&anthropic);
    assert!(anthropic.get("system").is_none());
    let result = &anthropic["messages"][2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["content"], ouro_core::message::EMPTY_TOOL_RESULT);
    for body in [
        ouro_providers::chat::build_body(
            &req,
            &ChatOptions {
                max_tokens_field: MaxTokensField::MaxTokens,
                reasoning_effort: None,
                max_output_tokens_limit: None,
            },
        )
        .unwrap(),
        ouro_providers::responses::build_body(&req, None).unwrap(),
    ] {
        assert_no_blank_text(&body);
    }
}
