use crate::common::*;
use ouro_core::exec::{
    CancelToken, Effort, ModelError, ModelEvent, StopReason, SystemBlock, ThinkingConfig, Usage,
};
use ouro_core::message::{CacheControl, ContentBlock, Message, ToolDescriptor};
use ouro_providers::{
    AnthropicConfig, AnthropicProvider, FakeResponse, FakeTransport, TransportError,
};
use serde_json::json;
use std::sync::Arc;

const STREAM: &str = include_str!("fixtures/anthropic_thinking_tool.sse");

fn provider(t: &Arc<FakeTransport>) -> AnthropicProvider {
    AnthropicProvider::new(AnthropicConfig::new("test-key"), t.clone())
}

fn broke_off(usage: Usage) -> ouro_core::exec::ModelWork {
    ouro_core::exec::ModelWork {
        usage,
        broke_off: true,
        ..Default::default()
    }
}

#[test]
fn only_a_request_the_model_may_have_worked_on_counts_as_work() {
    let error = |kind: &str| {
        FakeResponse::sse(&format!(
            "data: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\",\"message\":\"synthetic\"}}}}\n\n"
        ))
    };
    for (answer, worked) in [
        (Err(TransportError::Connect("synthetic".into())), false),
        (Err(TransportError::Timeout("synthetic".into())), true),
        (Err(TransportError::Io("synthetic".into())), true),
        (Ok(FakeResponse::new(429, "{}")), false),
        (Ok(FakeResponse::new(401, "{}")), false),
        (Ok(FakeResponse::new(503, "{}")), false),
        (Ok(FakeResponse::new(408, "{}")), true),
        (Ok(FakeResponse::new(504, "{}")), true),
        (Ok(error("overloaded_error")), false),
        (Ok(error("timeout_error")), true),
        (Ok(FakeResponse::sse("")), true),
    ] {
        let t = Arc::new(FakeTransport::new());
        match answer {
            Ok(response) => t.push(response),
            Err(error) => t.push_error(error),
        };
        let cancel = CancelToken::new();
        let answered = provider(&t)
            .complete(&req("m"), &cancel)
            .and_then(ouro_core::collect_response);
        assert!(answered.is_err());
        let expected = if worked {
            vec![broke_off(Usage::default())]
        } else {
            vec![]
        };
        assert_eq!(cancel.model_work(), expected, "{answered:?}");
    }
}

#[test]
fn a_cancelled_stream_keeps_usage_already_received_without_double_counting_completion() {
    let prefix = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":",
        "{\"input_tokens\":11,\"output_tokens\":1,\"cache_read_input_tokens\":3,",
        "\"cache_creation_input_tokens\":2}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,",
        "\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
    );
    let expected = Usage {
        input_tokens: 11,
        output_tokens: 1,
        cache_read_tokens: 3,
        cache_write_tokens: 2,
        ..Default::default()
    };
    for cancelled in [true, false] {
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(prefix));
        let attempts = Arc::new(Attempts::default());
        let cancel = CancelToken::new().with_model_calls(attempts.clone());
        let mut stream = provider(&t).complete(&req("m"), &cancel).unwrap();
        assert_eq!(
            stream.next(),
            Some(Ok(ModelEvent::TextDelta("partial".into())))
        );
        if cancelled {
            cancel.cancel();
        }
        assert!(match stream.next() {
            Some(Err(ModelError::Cancelled)) => cancelled,
            Some(Err(ModelError::Unavailable(_))) => !cancelled,
            _ => false,
        });
        assert_eq!(cancel.model_work(), [broke_off(expected)]);
        assert_eq!(stream.next(), None);
        let calls = attempts.0.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].usage, Some(expected.into()));
    }
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&format!(
        "{prefix}data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":7}}}}\n\ndata: {{\"type\":\"message_stop\"}}\n\n"
    )));
    let response = ouro_core::collect_response(
        provider(&t)
            .complete(&req("m"), &CancelToken::new())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        response.usage,
        Usage {
            output_tokens: 7,
            ..expected
        }
    );
}

#[test]
fn streams_thinking_text_and_tool_use() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM).chunked(37));
    let ev = events(&provider(&t), &req("claude-test"));
    assert_eq!(
        ev,
        vec![
            ModelEvent::ThinkingDelta("Let me ".into()),
            ModelEvent::ThinkingDelta("check.".into()),
            ModelEvent::Block(ContentBlock::Thinking {
                provider: "anthropic".into(),
                thinking: "Let me check.".into(),
                signature: Some("sig-part-1-part-2".into()),
            }),
            ModelEvent::Block(ContentBlock::RedactedThinking {
                provider: "anthropic".into(),
                data: "opaque-redacted".into(),
            }),
            ModelEvent::TextDelta("Looking ".into()),
            ModelEvent::TextDelta("it up.".into()),
            ModelEvent::Block(ContentBlock::tool_use(
                "toolu_1",
                "search",
                json!({"q":"rust"})
            )),
            ModelEvent::Usage(Usage {
                input_tokens: 25,
                output_tokens: 42,
                cache_read_tokens: 100,
                cache_write_tokens: 7,
                ..Default::default()
            }),
            ModelEvent::Stop(StopReason::ToolUse),
        ]
    );
}

#[test]
fn request_is_streaming_with_auth_headers() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut cfg = AnthropicConfig::new("test-key").with_base_url("https://proxy.test/");
    cfg.betas = vec!["beta-a".into(), "beta-b".into()];
    let p = AnthropicProvider::new(cfg, t.clone());
    events(&p, &req("claude-test"));
    let r = t.last_request().unwrap();
    assert_eq!(r.url, "https://proxy.test/v1/messages");
    assert_eq!(r.header("x-api-key"), Some("test-key"));
    assert_eq!(r.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(r.header("anthropic-beta"), Some("beta-a,beta-b"));
    assert_eq!(body(&t, 0)["stream"], json!(true));
    assert!(!format!("{r:?}").contains("test-key"));
}

#[test]
fn max_tokens_stop_reason_is_a_signal_not_an_error() {
    let sse = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3}}}\n\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"cut\"}}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":9}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(sse));
    let ev = events(&provider(&t), &req("claude-test"));
    assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::MaxTokens)));
    assert_eq!(text_of(&ev), "cut");
}

#[test]
fn in_stream_overload_is_outage_error() {
    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(sse));
    assert!(fail(&provider(&t), &req("claude-test")).is_outage());
}

#[test]
fn truncated_stream_is_unavailable() {
    let sse = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{}}}\n\n";
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(sse));
    assert!(matches!(
        fail(&provider(&t), &req("claude-test")),
        ModelError::Unavailable(m) if m.contains("message_stop")
    ));
}

#[test]
fn http_errors_are_mapped() {
    for (status, check) in [
        (401u16, "refused"),
        (402, "quota"),
        (429, "rate"),
        (529, "outage"),
        (400, "overflow"),
    ] {
        let t = Arc::new(FakeTransport::new());
        let body = if status == 400 {
            json!({"error":{"message":"prompt is too long: 300000 tokens > 200000 maximum"}})
        } else {
            json!({"error":{"message":"x"}})
        };
        t.push(FakeResponse::json(status, &body));
        let e = fail(&provider(&t), &req("claude-test"));
        let ok = match check {
            "invalid" => matches!(e, ModelError::Invalid(_)),
            "refused" => matches!(e, ModelError::SignInRefused { .. }),
            "quota" => matches!(e, ModelError::QuotaExhausted(_)),
            "rate" => matches!(e, ModelError::RateLimited { .. }),
            "outage" => matches!(e, ModelError::Unavailable(_)),
            _ => matches!(e, ModelError::ContextOverflow(_)),
        };
        assert!(ok, "{status}: {e:?}");
    }
}

#[test]
fn network_failure_is_unavailable() {
    let t = Arc::new(FakeTransport::new());
    assert!(fail(&provider(&t), &req("claude-test")).is_outage());
}

fn replay_history() -> Vec<Message> {
    vec![
        Message::user_text("first"),
        Message::assistant(vec![
            ContentBlock::Thinking {
                provider: "anthropic".into(),
                thinking: "hmm".into(),
                signature: Some("SIG==".into()),
            },
            ContentBlock::RedactedThinking {
                provider: "anthropic".into(),
                data: "REDACTED==".into(),
            },
            ContentBlock::tool_use("t1", "search", json!({"q":"x"})),
        ]),
        Message::user(vec![ContentBlock::tool_result("t1", "found", false)]),
    ]
}

#[test]
fn thinking_blocks_replay_losslessly_in_order() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.messages = replay_history();
    events(&provider(&t), &r);
    let b = body(&t, 0);
    assert_eq!(
        b["messages"][1]["content"],
        json!([
            {"type":"thinking","thinking":"hmm","signature":"SIG=="},
            {"type":"redacted_thinking","data":"REDACTED=="},
            {"type":"tool_use","id":"t1","name":"search","input":{"q":"x"}},
        ])
    );
    assert_eq!(
        b["messages"][2]["content"],
        json!([{"type":"tool_result","tool_use_id":"t1","content":"found"}])
    );
}

#[test]
fn foreign_or_unsigned_thinking_is_not_replayed() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.messages = vec![
        Message::user_text("q"),
        Message::assistant(vec![
            ContentBlock::Thinking {
                provider: "openai".into(),
                thinking: "x".into(),
                signature: Some("S".into()),
            },
            ContentBlock::Thinking {
                provider: "anthropic".into(),
                thinking: "unsigned".into(),
                signature: None,
            },
            ContentBlock::text("answer"),
        ]),
        Message::user_text("next"),
    ];
    events(&provider(&t), &r);
    assert_eq!(
        body(&t, 0)["messages"][1]["content"],
        json!([{"type":"text","text":"answer"}])
    );
}

#[test]
fn thinking_config_adaptive_and_enabled() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.thinking = Some(ThinkingConfig {
        adaptive: true,
        budget_tokens: None,
    });
    events(&provider(&t), &r);
    r.thinking = Some(ThinkingConfig {
        adaptive: false,
        budget_tokens: Some(2048),
    });
    events(&provider(&t), &r);
    assert_eq!(body(&t, 0)["thinking"], json!({"type":"adaptive"}));
    assert_eq!(
        body(&t, 1)["thinking"],
        json!({"type":"enabled","budget_tokens":2048})
    );
}

#[test]
fn cache_control_placement() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.system = vec![
        SystemBlock::cached("stable"),
        SystemBlock::plain("volatile"),
    ];
    r.tools = vec![
        ToolDescriptor::new("a", "A", json!({"type":"object"})),
        ToolDescriptor::new("b", "B", json!({"type":"object"})),
    ];
    r.messages = vec![
        Message::user(vec![ContentBlock::Text {
            text: "checkpoint".into(),
            cache_control: Some(CacheControl::ephemeral()),
        }]),
        Message::assistant(vec![ContentBlock::tool_use("t", "a", json!({}))]),
        Message::user(vec![ContentBlock::ToolResult {
            tool_use_id: "t".into(),
            content: "ok".into(),
            tool_search: false,
            is_error: true,
            not_run: false,
            cache_control: Some(CacheControl::ephemeral()),
            media: Vec::new(),
        }]),
    ];
    events(&provider(&t), &r);
    let b = body(&t, 0);
    assert_eq!(b["system"][0]["cache_control"], json!({"type":"ephemeral"}));
    assert!(b["system"][1].get("cache_control").is_none());
    assert!(b["tools"][0].get("cache_control").is_none());
    assert_eq!(b["tools"][1]["cache_control"], json!({"type":"ephemeral"}));
    assert_eq!(
        b["messages"][0]["content"][0]["cache_control"],
        json!({"type":"ephemeral"})
    );
    assert_eq!(b["messages"][2]["content"][0]["is_error"], json!(true));
    assert_eq!(
        b["messages"][2]["content"][0]["cache_control"],
        json!({"type":"ephemeral"})
    );
}

#[test]
fn breakpoints_are_capped_at_four_oldest_dropped_first() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.system = vec![SystemBlock::cached("s")];
    r.tools = vec![ToolDescriptor::new("a", "A", json!({}))];
    r.messages = (0..4)
        .map(|i| {
            Message::user(vec![ContentBlock::Text {
                text: format!("m{i}"),
                cache_control: Some(CacheControl::ephemeral()),
            }])
        })
        .collect();
    events(&provider(&t), &r);
    let b = body(&t, 0);
    let msg_bps: Vec<bool> = (0..4)
        .map(|i| {
            b["messages"][i]["content"][0]
                .get("cache_control")
                .is_some()
        })
        .collect();
    assert_eq!(msg_bps, [false, false, true, true]);
}

#[test]
fn a_previous_call_keeps_its_schema_after_its_search_is_trimmed() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.tools = vec![
        ToolDescriptor::new("find_tools", "Search", json!({"type":"object"})),
        ToolDescriptor::new("queue", "Progress", json!({"type":"object"})).deferred(),
        ToolDescriptor::new("other", "Unrelated", json!({})).deferred(),
    ];
    r.messages = vec![
        Message::assistant(vec![ContentBlock::tool_use("q", "queue", json!({}))]),
        Message::user(vec![ContentBlock::tool_result("q", "done", false)]),
        Message::user_text("check again"),
    ];
    events(&provider(&t), &r);
    let tools = &body(&t, 0)["tools"];
    assert!(tools[1].get("defer_loading").is_none());
    assert_eq!(tools[1]["cache_control"]["type"], "ephemeral");
    assert_eq!(tools[2]["defer_loading"], true);

    // Searching for it afterwards leaves the tools as they were, so the cached prefix still holds.
    t.push(FakeResponse::sse(STREAM));
    r.messages.extend([
        Message::assistant(vec![ContentBlock::tool_use(
            "f",
            "find_tools",
            json!({"names":["queue"]}),
        )]),
        Message::user(vec![ContentBlock::tool_result_with_media(
            "f",
            "found",
            false,
            vec![ContentBlock::ToolReference {
                tool_name: "queue".into(),
            }],
        )]),
    ]);
    events(&provider(&t), &r);
    assert_eq!(&body(&t, 1)["tools"], tools);
}

#[test]
fn the_cache_mark_sits_on_the_last_visible_tool() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.tools = vec![
        ToolDescriptor::new("find_tools", "Search", json!({"type":"object"})),
        ToolDescriptor::new("queue", "Check progress", json!({"type":"object"})).deferred(),
    ];
    r.messages = vec![
        Message::assistant(vec![ContentBlock::tool_use(
            "f",
            "find_tools",
            json!({"need":"queue"}),
        )]),
        Message::user(vec![ContentBlock::tool_result_with_media(
            "f",
            "found",
            false,
            vec![
                ContentBlock::ToolReference {
                    tool_name: "queue".into(),
                },
                ContentBlock::ToolReference {
                    tool_name: "removed".into(),
                },
            ],
        )]),
    ];
    events(&provider(&t), &r);
    let b = body(&t, 0);
    assert_eq!(b["tools"][0]["cache_control"]["type"], "ephemeral");
    assert!(b["tools"][1].get("cache_control").is_none());
    assert_eq!(
        b["messages"][1]["content"][0]["content"],
        json!([{"type":"tool_reference","tool_name":"queue"}])
    );
}

/// Anthropic refuses a result that has a reference and anything else ("cannot be mixed with other
/// content"), and wants a message's results before its other blocks.
#[test]
fn a_search_result_is_only_references_and_its_words_follow_every_result() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.tools = vec![
        ToolDescriptor::new("find_tools", "Search", json!({"type":"object"})),
        ToolDescriptor::new("queue", "Check progress", json!({"type":"object"})).deferred(),
    ];
    let reference = ContentBlock::ToolReference {
        tool_name: "queue".into(),
    };
    r.messages = vec![
        Message::assistant(vec![
            ContentBlock::tool_use("f", "find_tools", json!({"need":"queue"})),
            ContentBlock::tool_use("g", "find_tools", json!({"need":"x"})),
        ]),
        Message::user(vec![
            ContentBlock::tool_result_with_media("f", "found", false, vec![reference]),
            ContentBlock::tool_result("g", "nothing", false),
            ContentBlock::Text {
                text: "and hurry".into(),
                cache_control: None,
            },
        ]),
    ];
    events(&provider(&t), &r);
    assert_eq!(
        body(&t, 0)["messages"][1]["content"],
        json!([
            {"type":"tool_result","tool_use_id":"f",
             "content":[{"type":"tool_reference","tool_name":"queue"}]},
            {"type":"tool_result","tool_use_id":"g","content":"nothing"},
            {"type":"text","text":"found"},
            {"type":"text","text":"and hurry"}
        ])
    );
}

#[test]
fn defer_loading_and_tool_reference_and_more_than_eight_tools() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.tools = (0..12)
        .map(|i| {
            let d = ToolDescriptor::new(format!("tool_{i}"), "d", json!({"type":"object"}));
            if i >= 3 { d.deferred() } else { d }
        })
        .collect();
    r.messages = vec![
        Message::user_text("find"),
        Message::assistant(vec![ContentBlock::tool_use("f1", "find_tools", json!({}))]),
        Message::user(vec![
            ContentBlock::tool_result("f1", "found 1", false),
            ContentBlock::ToolReference {
                tool_name: "tool_7".into(),
            },
        ]),
    ];
    events(&provider(&t), &r);
    let b = body(&t, 0);
    let tools = b["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 12);
    assert!(tools[2].get("defer_loading").is_none());
    assert_eq!(tools[3]["defer_loading"], json!(true));
    assert_eq!(
        b["messages"][2]["content"][0]["content"],
        json!([{"type":"tool_reference","tool_name":"tool_7"}])
    );
}

#[test]
fn media_becomes_image_block_and_an_unresolved_handle_a_note() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.messages = vec![Message::user(vec![ContentBlock::Media {
        handle: "data:image/png;base64,AAAA".into(),
        mime_type: "image/png".into(),
        alt_text: None,
    }])];
    events(&provider(&t), &r);
    assert_eq!(
        body(&t, 0)["messages"][0]["content"][0],
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}})
    );
    r.messages = vec![Message::user(vec![ContentBlock::Media {
        handle: "opaque-handle".into(),
        mime_type: "image/png".into(),
        alt_text: None,
    }])];
    t.push(FakeResponse::sse(STREAM));
    events(&provider(&t), &r);
    assert_eq!(
        body(&t, 1)["messages"][0]["content"][0],
        json!({"type":"text","text":"[image/png left out, its handle can't be loaded]"})
    );
}

fn stale_400() -> FakeResponse {
    FakeResponse::json(
        400,
        &json!({"type":"error","error":{"type":"invalid_request_error",
            "message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}),
    )
}

#[test]
fn a_refused_request_comes_back_for_the_turn_to_repair() {
    let t = Arc::new(FakeTransport::new());
    t.push(stale_400());
    let p = provider(&t);
    let mut r = req("claude-test");
    r.messages = replay_history();
    assert_eq!(
        fail(&p, &r),
        ModelError::InvalidRequest(
            "HTTP 400: messages.1.content.0: Invalid `signature` in `thinking` block".into()
        )
    );
    assert_eq!(t.request_count(), 1);
}

#[test]
fn cancelled_before_and_during_stream() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM).chunked(64));
    let p = provider(&t);
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        p.complete(&req("m"), &cancel),
        Err(ModelError::Cancelled)
    ));

    let cancel = CancelToken::new();
    let mut s = p.complete(&req("m"), &cancel).unwrap();
    cancel.cancel();
    assert_eq!(s.next(), Some(Err(ModelError::Cancelled)));
    assert_eq!(s.next(), None);
}

#[test]
fn max_tokens_clamps_to_catalog_limit_and_effort_serializes_when_supported() {
    let t = Arc::new(FakeTransport::new());
    for _ in 0..4 {
        t.push(FakeResponse::sse(STREAM));
    }
    let p = provider(&t);

    // 1. claude-3-5-sonnet has a limit of 8192 and ignores unsupported effort gracefully.
    let mut r1 = req("claude-3-5-sonnet-20241022");
    r1.effort = Some(Effort::High);
    events(&p, &r1);
    assert_eq!(body(&t, 0)["max_tokens"], json!(8_192));
    assert!(body(&t, 0).get("output_config").is_none());

    // 2. claude-3-haiku has a limit of 4096 (and thinking budget stays below it).
    let mut r2 = req("claude-3-haiku-20240307");
    r2.thinking = Some(ThinkingConfig {
        adaptive: false,
        budget_tokens: Some(10_000),
    });
    events(&p, &r2);
    assert_eq!(body(&t, 1)["max_tokens"], json!(4_096));
    assert_eq!(body(&t, 1)["thinking"]["budget_tokens"], json!(4_095));

    // 3. claude-opus-4-6 accepts adaptive thinking + output_config.effort and clamps at 128000.
    let mut r3 = req("claude-opus-4-6");
    r3.max_tokens = Some(200_000);
    r3.effort = Some(Effort::Max);
    r3.thinking = Some(ThinkingConfig {
        adaptive: true,
        budget_tokens: None,
    });
    events(&p, &r3);
    assert_eq!(body(&t, 2)["max_tokens"], json!(128_000));
    assert_eq!(body(&t, 2)["thinking"], json!({"type": "adaptive"}));
    assert_eq!(body(&t, 2)["output_config"], json!({"effort": "max"}));

    // 4. claude-opus-5.5 sends xhigh effort verbatim, with all the output it can write.
    let mut r4 = req("claude-opus-5.5");
    r4.effort = Some(Effort::Xhigh);
    events(&p, &r4);
    assert_eq!(body(&t, 3)["max_tokens"], json!(128_000));
    assert_eq!(body(&t, 3)["output_config"], json!({"effort": "xhigh"}));
}

#[test]
fn tool_result_with_media_serializes_as_multimodal_content_array() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.messages = vec![
        Message::user_text("inspect screen"),
        Message::assistant(vec![
            ContentBlock::tool_use("t_text", "read_file", json!({"path": "a.txt"})),
            ContentBlock::tool_use("t_img", "view_image", json!({"path": "shot.png"})),
        ]),
        Message::user(vec![
            ContentBlock::tool_result("t_text", "hello", false),
            ContentBlock::tool_result_with_media(
                "t_img",
                "Loaded shot.png (image/png, 8 bytes).",
                false,
                vec![ContentBlock::media(
                    "data:image/png;base64,iVBORw0KGgo=",
                    "image/png",
                    Some("shot.png".into()),
                )],
            ),
        ]),
    ];
    events(&provider(&t), &r);
    let results = &body(&t, 0)["messages"][2]["content"];
    assert_eq!(
        results[0],
        json!({
            "type": "tool_result",
            "tool_use_id": "t_text",
            "content": "hello"
        })
    );
    assert_eq!(
        results[1],
        json!({
            "type": "tool_result",
            "tool_use_id": "t_img",
            "content": [
                { "type": "text", "text": "Loaded shot.png (image/png, 8 bytes)." },
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": "iVBORw0KGgo="
                    }
                }
            ]
        })
    );
}

#[test]
fn proactive_outbound_metadata_is_never_sent_on_anthropic_wire() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("claude-test");
    r.messages = vec![
        Message::user_text("hi"),
        Message::assistant_text("[you sent this via send_message] heads up")
            .with_proactive_outbound(),
        Message::user_text("thanks"),
    ];
    events(&provider(&t), &r);
    let wire = body(&t, 0).to_string();
    assert!(
        !wire.contains("proactive_outbound"),
        "Anthropic wire payload must omit proactive_outbound: {wire}"
    );
    assert_eq!(
        body(&t, 0)["messages"][1],
        json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "[you sent this via send_message] heads up" }]
        })
    );
}

use ouro_core::exec::ModelExecutor;
