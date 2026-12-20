#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! A history holding whitespace-only text (a silent turn stored as "\n", an empty assistant
//! message) must still serialize to a request every provider accepts: Anthropic answers a
//! blank text block with HTTP 400 and the whole conversation stops answering.

use ouro_core::exec::ModelRequest;
use ouro_core::message::{ContentBlock, Message};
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

/// Every string under a `text` key, wherever it sits in the body.
fn texts(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                if k == "text"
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
    for m in msgs {
        if let Value::String(s) = &m["content"]
            && m["role"] != "tool"
        {
            assert!(!s.trim().is_empty(), "blank content in {m}");
        }
    }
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
