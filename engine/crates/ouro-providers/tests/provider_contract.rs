//! The offline half of the provider contract: every stored-history shape in
//! `contract/shapes.rs`, once `ModelRequest::sendable()` has normalized it, keeps every rule a
//! provider holds requests to, and builds on every wire. The live half sends the same shapes
//! to real providers daily (`examples/provider_contract.rs`); its runner is tested here
//! against a fake transport.

use crate::contract::invariants::violations;
use crate::contract::live::{self, Outcome, Target};
use crate::contract::shapes::{self, shapes};
use ouro_core::message::{ContentBlock, Message};
use ouro_providers::chat::{ChatOptions, MaxTokensField};
use ouro_providers::{FakeResponse, FakeTransport, HttpTransport};
use serde_json::{Value, json};
use std::sync::Arc;

#[test]
fn every_shape_is_sendable_after_normalizing() {
    let mut broken = Vec::new();
    for shape in shapes() {
        let sent = shapes::request("claude-test", &shape).sendable();
        for v in violations(&sent.messages) {
            broken.push(format!("{}: {v}", shape.name));
        }
    }
    assert!(
        broken.is_empty(),
        "shapes a provider would refuse:\n{}",
        broken.join("\n")
    );
}

#[test]
fn the_shapes_hold_what_they_are_named_for() {
    // A shape that no longer breaks a rule before normalizing tests nothing.
    let raw_broken: Vec<&str> = shapes()
        .iter()
        .filter(|s| !violations(&s.messages).is_empty())
        .map(|s| s.name)
        .collect();
    for name in [
        "blank_assistant_text",
        "whitespace_assistant_text",
        "tool_call_without_result_then_user_text",
        "tool_result_whose_call_is_gone",
        "duplicate_tool_ids",
        "dotted_tool_id",
        "null_tool_input",
        "string_tool_input",
        "blank_tool_result",
        "unloadable_media_handle",
        "image_over_ten_mb_of_base64",
        "block_type_from_a_newer_version",
    ] {
        assert!(
            raw_broken.contains(&name),
            "{name} breaks no rule as stored"
        );
    }
}

fn chat_options() -> ChatOptions {
    ChatOptions {
        max_tokens_field: MaxTokensField::MaxTokens,
        reasoning_effort: None,
        max_output_tokens_limit: None,
    }
}

#[test]
fn every_shape_builds_on_every_wire() {
    for shape in shapes() {
        let req = shapes::request("claude-test", &shape);
        let anthropic = ouro_providers::anthropic::build_body(&req)
            .unwrap_or_else(|e| panic!("{}: anthropic: {e}", shape.name));
        assert_eq!(
            anthropic["messages"].as_array().unwrap().last().unwrap()["role"],
            "user"
        );
        ouro_providers::chat::build_body(&req, &chat_options())
            .unwrap_or_else(|e| panic!("{}: chat: {e}", shape.name));
        ouro_providers::responses::build_body(&req, None)
            .unwrap_or_else(|e| panic!("{}: responses: {e}", shape.name));
    }
}

#[test]
fn the_rules_catch_each_kind_of_break() {
    let call = |id: &str, input: Value| ContentBlock::tool_use(id, "lookup", input);
    let found = violations(&[
        Message::user(vec![]),
        Message::user(vec![ContentBlock::text(" ")]),
        Message::assistant(vec![call("a.b", json!(null)), call("a.b", json!({}))]),
        Message::assistant(vec![call("c", json!({}))]),
        Message::user(vec![
            ContentBlock::text("x"),
            ContentBlock::media("data:image/heic;base64,AAAA", "image/heic", None),
            ContentBlock::tool_result("c", "\n", false),
            ContentBlock::tool_result("gone", "y", false),
            ContentBlock::tool_use("u", "lookup", json!({})),
        ]),
        Message::user(vec![
            ContentBlock::Unknown(json!({"type": "later"})),
            ContentBlock::media("media-1", "image/png", None),
        ]),
        Message::assistant(vec![call("d", json!({}))]),
    ])
    .join("\n");
    for expected in [
        "message 0 has no content",
        "message 1 block 0: blank text",
        "is not [A-Za-z0-9_-]+",
        "\"a.b\" is used twice",
        "input is not an object",
        "message 3: tool calls [\"a.b\", \"a.b\"] have no result before it",
        "blank tool result",
        "tool result after other content",
        "\"gone\" answers no call",
        "tool call \"u\" in a user message",
        "message 4: tool calls [\"u\"] have no result in it",
        "message 5 block 0: block type \"later\" no provider knows",
        "message 5 block 1: media handle that can't be loaded",
        "ends with unanswered tool calls [\"d\"]",
        "image type image/heic providers refuse",
    ] {
        assert!(
            found.contains(expected),
            "missing {expected:?} in:\n{found}"
        );
    }
}

#[test]
fn the_secret_names_its_providers_and_says_what_it_skips() {
    let (targets, notes) = live::targets(&json!({
        "providerCheck": { "provider": "anthropic", "model": "ignored", "config": { "apiKey": "k" } },
        "providerContract": [
            { "provider": "anthropic", "model": "claude-a", "config": { "setupToken": " s " } },
            { "provider": "copilot", "model": "gpt-c", "config": { "githubToken": "g", "baseUrl": "https://api.example" } },
            { "provider": "openai-codex", "model": "gpt-r", "config": { "oauthAccessToken": "o" } },
            { "provider": "azure", "model": "x", "config": { "apiKey": "k" } },
            { "provider": "minimax", "model": "m", "config": {} },
            { "provider": "openai" }
        ]
    }));
    let got: Vec<(&str, &str, &str)> = targets
        .iter()
        .map(|t| (t.provider.as_str(), t.model.as_str(), t.credential.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("anthropic", "claude-a", "s"),
            (
                "github-copilot",
                "gpt-c",
                r#"{"baseUrl":"https://api.example","token":"g"}"#
            ),
            ("openai-codex", "gpt-r", "o"),
        ]
    );
    assert_eq!(
        notes,
        [
            "skip azure: the v2 engine has no adapter for it",
            "skip minimax: its entry has no credential",
            "entry 5: needs `provider` and `model`",
            "skip openai: no credentials for it in the secret (add a `providerContract` entry)",
        ]
    );
    for t in &targets {
        live::settings(t).unwrap();
    }
    let (only_check, _) = live::targets(&json!({
        "providerCheck": { "provider": "github-copilot", "model": "m", "config": { "token": "t" } }
    }));
    assert_eq!(only_check[0].credential, "t");
    assert!(live::targets(&json!({})).0.is_empty());
    let unknown = Target {
        provider: "azure".into(),
        model: "m".into(),
        credential: "k".into(),
    };
    assert!(live::settings(&unknown).is_err());
}

const SSE_OK: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

fn anthropic() -> Target {
    Target {
        provider: "anthropic".into(),
        model: "claude-test".into(),
        credential: "sk-secret".into(),
    }
}

#[test]
fn a_refusal_is_reported_with_whether_the_repaired_retry_passes() {
    let t = FakeTransport::new();
    t.push(FakeResponse::json(
        400,
        &json!({"type":"error","error":{"type":"invalid_request_error","message":"bad block sk-secret"}}),
    ));
    t.push(FakeResponse::sse(SSE_OK));
    let transport: Arc<dyn HttpTransport> = Arc::new(t);
    let shape = &shapes()[0];
    let outcome = live::check(&anthropic(), transport.clone(), shape);
    let Outcome::Refused {
        status,
        detail,
        repaired,
    } = &outcome
    else {
        panic!("expected a refusal, got {outcome:?}");
    };
    assert_eq!(*status, 400);
    assert!(detail.contains("bad block [redacted]"), "{detail}");
    assert!(*repaired);

    let report = live::Report {
        target: anthropic(),
        outcomes: vec![
            ("refused_shape", outcome.clone()),
            (
                "refused_twice",
                Outcome::Refused {
                    status: 422,
                    detail: "no".into(),
                    repaired: false,
                },
            ),
            ("accepted_shape", Outcome::Accepted),
            ("unchecked_shape", Outcome::Unchecked("rate limited".into())),
        ],
    };
    let lines = live::render(std::slice::from_ref(&report), &["skip x: why".into()]).join("\n");
    assert!(lines.contains("### anthropic / claude-test: 2 of 4 shapes refused"));
    assert!(lines.contains("- REFUSED `refused_shape`: HTTP 400"));
    assert!(lines.contains("repaired retry is accepted"));
    assert!(lines.contains(
        "- REFUSED `refused_twice`: HTTP 422: no (the turn's one repaired retry is refused too)"
    ));
    assert!(lines.contains("- PASS `accepted_shape`"));
    assert!(lines.contains("- UNCHECKED `unchecked_shape`: rate limited"));
    assert!(lines.contains("- skip x: why"));
    assert!(live::failed(std::slice::from_ref(&report)));
}

#[test]
fn accepted_shapes_pass_and_a_dead_credential_fails_the_run() {
    let ok = FakeTransport::new();
    for _ in shapes() {
        ok.push(FakeResponse::sse(SSE_OK));
    }
    let report = live::run(&anthropic(), Arc::new(ok));
    assert!(report.outcomes.iter().all(|(_, o)| *o == Outcome::Accepted));
    assert!(!live::failed(&[report]));

    let denied = FakeTransport::new();
    for _ in shapes() {
        denied.push(FakeResponse::json(
            401,
            &json!({"error":{"message":"bad key"}}),
        ));
    }
    let report = live::run(&anthropic(), Arc::new(denied));
    assert!(report.all_unchecked());
    assert!(
        live::render(std::slice::from_ref(&report), &[])[0].ends_with(
            "claude-test: not checked, every request failed before the provider judged it"
        )
    );
    assert_eq!(report.refused(), 0);
    assert!(live::failed(&[report]));

    let bad_copilot = Target {
        provider: "github-copilot".into(),
        model: "m".into(),
        credential: "{\"nope\":1}".into(),
    };
    let outcome = live::check(&bad_copilot, Arc::new(FakeTransport::new()), &shapes()[0]);
    assert!(matches!(outcome, Outcome::Unchecked(_)));
}

#[test]
fn a_change_of_effort_sends_the_earlier_thinking_back() {
    let thinks = [
        json!({"type":"message_start","message":{"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"synthetic"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"c2ln"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ]
    .iter()
    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
    .collect::<String>();
    let target = Target {
        model: "claude-opus-4-6".into(),
        ..anthropic()
    };
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&thinks));
    t.push(FakeResponse::sse(SSE_OK));
    t.push(FakeResponse::sse(SSE_OK));
    assert_eq!(
        live::effort_change(&target, t.clone()),
        Some(("effort_changed_mid_turn_after_thinking", Outcome::Accepted))
    );
    let sent: Vec<Value> = t
        .requests()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    let efforts: Vec<&Value> = sent.iter().map(|b| &b["output_config"]["effort"]).collect();
    assert_eq!(efforts, ["high", "low", "max"]);
    for body in &sent[1..] {
        assert_eq!(body["messages"][1]["content"][0]["signature"], "c2ln");
    }

    let refuses = Arc::new(FakeTransport::new());
    refuses.push(FakeResponse::sse(&thinks));
    refuses.push(FakeResponse::json(400, &json!({"error":{"message":"no"}})));
    refuses.push(FakeResponse::sse(SSE_OK));
    let (_, outcome) = live::effort_change(&target, refuses).unwrap();
    assert!(matches!(
        outcome,
        Outcome::Refused {
            status: 400,
            repaired: true,
            ..
        }
    ));
}
