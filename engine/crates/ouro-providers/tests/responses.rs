use crate::common::*;
use ouro_core::exec::SystemBlock;
use ouro_core::exec::{Effort, ModelError, ModelEvent, StopReason, ThinkingConfig, Usage};
use ouro_core::message::{ContentBlock, Message, ToolDescriptor};
use ouro_providers::{FakeResponse, FakeTransport, OpenAiResponsesProvider, ResponsesConfig};
use serde_json::json;
use std::sync::Arc;

const STREAM: &str = include_str!("fixtures/responses_tool.sse");

fn provider(t: &Arc<FakeTransport>) -> OpenAiResponsesProvider {
    OpenAiResponsesProvider::new(ResponsesConfig::openai("test-key"), t.clone())
}

#[test]
fn a_tool_still_works_when_its_search_is_no_longer_in_the_chat() {
    let t = Arc::new(FakeTransport::new());
    let sse = "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"q\",\"name\":\"use_tool\",\"arguments\":\"{\\\"name\\\":\\\"queue\\\",\\\"input\\\":{\\\"fields\\\":[\\\"time\\\",\\\"state\\\"]}}\"}}\n\n\
        data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
    t.push(FakeResponse::sse(sse));
    let mut r = req("gpt-5");
    r.tools = vec![
        ToolDescriptor::new("find_tools", "Search", json!({"type":"object"})),
        ToolDescriptor::new("queue", "Progress", json!({"type":"object"})).deferred(),
    ];
    let decoded = events(&provider(&t), &r);
    assert!(decoded.contains(&ModelEvent::Block(ContentBlock::tool_use(
        "q",
        "queue",
        json!({"fields":["time","state"]})
    ))));
    let b = body(&t, 0);
    assert_eq!(b["tools"][1]["name"], "use_tool");
    assert_eq!(b["tools"][1]["strict"], false);
    assert!(!b.to_string().contains("Progress"));
}

#[test]
fn streams_text_reasoning_and_function_call() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM).chunked(31));
    let ev = events(&provider(&t), &req("gpt-5-codex"));
    assert_eq!(
        ev,
        vec![
            ModelEvent::ThinkingDelta("Thinking about it".into()),
            ModelEvent::TextDelta("Sure, ".into()),
            ModelEvent::TextDelta("running.".into()),
            ModelEvent::Block(ContentBlock::tool_use("call_9", "run", json!({"cmd":"ls"}))),
            ModelEvent::Usage(Usage {
                input_tokens: 40,
                output_tokens: 12,
                cache_read_tokens: 10,
                cache_write_tokens: 0,
                ..Default::default()
            }),
            ModelEvent::Stop(StopReason::ToolUse),
        ]
    );
}

#[test]
fn incomplete_max_output_tokens_is_max_tokens() {
    let sse = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n\
data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n";
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(sse));
    let ev = events(&provider(&t), &req("gpt-5"));
    assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::MaxTokens)));
}

#[test]
fn plain_completion_is_end_turn_and_failure_maps_error() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
    ));
    let ev = events(&provider(&t), &req("gpt-5"));
    assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::EndTurn)));

    t.push(FakeResponse::sse(
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\",\"message\":\"x\"}}}\n\n",
    ));
    assert!(fail(&provider(&t), &req("gpt-5")).is_outage());

    t.push(FakeResponse::sse(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n",
    ));
    assert!(matches!(
        fail(&provider(&t), &req("gpt-5")),
        ModelError::Unavailable(_)
    ));
}

#[test]
fn request_body_shape() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("gpt-5-codex");
    r.system = vec![SystemBlock::plain("be brief")];
    r.max_tokens = Some(999);
    r.thinking = Some(ThinkingConfig {
        adaptive: true,
        budget_tokens: None,
    });
    r.tools = (0..10)
        .map(|i| ToolDescriptor::new(format!("t{i}"), "d", json!({"type":"object"})))
        .collect();
    r.messages = vec![
        Message::user_text("go"),
        Message::assistant(vec![
            ContentBlock::text("ok"),
            ContentBlock::tool_use("c1", "t1", json!({"a":1})),
        ]),
        Message::user(vec![ContentBlock::tool_result("c1", "done", false)]),
    ];
    events(&provider(&t), &r);
    let b = body(&t, 0);
    assert_eq!(b["stream"], json!(true));
    assert_eq!(b["instructions"], "be brief");
    assert_eq!(b["max_output_tokens"], json!(999));
    assert_eq!(b["reasoning"], json!({"effort":"medium"}));
    assert_eq!(b["tools"].as_array().unwrap().len(), 10);
    for tool in b["tools"].as_array().unwrap() {
        assert_eq!(
            tool["strict"],
            json!(false),
            "left out, optional fields become required"
        );
    }
    assert_eq!(b["input"][2]["type"], "function_call");
    assert_eq!(b["input"][2]["arguments"], "{\"a\":1}");
    assert_eq!(
        b["input"][3],
        json!({"type":"function_call_output","call_id":"c1","output":"done"})
    );
    let url = t.last_request().unwrap().url;
    assert_eq!(url, "https://api.openai.com/v1/responses");
}

#[test]
fn effort_and_max_output_tokens_clamp_on_responses() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    t.push(FakeResponse::sse(STREAM));
    let p = provider(&t);

    let mut r1 = req("gpt-5-codex");
    r1.effort = Some(Effort::Xhigh);
    r1.max_tokens = Some(200_000);
    events(&p, &r1);
    assert_eq!(body(&t, 0)["reasoning"], json!({"effort": "xhigh"}));
    assert_eq!(body(&t, 0)["max_output_tokens"], json!(128_000));

    let mut r2 = req("gpt-4.1");
    r2.effort = Some(Effort::High);
    r2.max_tokens = Some(100_000);
    events(&p, &r2);
    assert!(body(&t, 1).get("reasoning").is_none());
    assert_eq!(body(&t, 1)["max_output_tokens"], json!(32_768));
}

#[test]
fn inbound_media_and_tool_result_media_serialize_valid_responses_payload() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("gpt-5");
    r.messages = vec![
        Message::user(vec![
            ContentBlock::text("look at inbound"),
            ContentBlock::media(
                "data:image/webp;base64,UklGRg==",
                "image/webp",
                Some("in.webp".into()),
            ),
        ]),
        Message::assistant(vec![
            ContentBlock::tool_use("c1", "read_file", json!({"path": "x"})),
            ContentBlock::tool_use("c2", "view_image", json!({"path": "shot.png"})),
        ]),
        Message::user(vec![
            ContentBlock::tool_result("c1", "plain text", false),
            ContentBlock::tool_result_with_media(
                "c2",
                "Loaded shot.png",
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
    let inp = &body(&t, 0)["input"];
    assert_eq!(
        inp[0],
        json!({
            "type": "message",
            "role": "user",
            "content": [
                { "type": "input_text", "text": "look at inbound" },
                { "type": "input_image", "image_url": "data:image/webp;base64,UklGRg==" }
            ]
        })
    );
    // function_call_output items come first with pure string output.
    assert_eq!(
        inp[3],
        json!({"type": "function_call_output", "call_id": "c1", "output": "plain text"})
    );
    assert_eq!(
        inp[4],
        json!({"type": "function_call_output", "call_id": "c2", "output": "Loaded shot.png"})
    );
    // Trailing user message carries the tool-result input_image.
    assert_eq!(inp[5]["type"], "message");
    assert_eq!(inp[5]["role"], "user");
    assert_eq!(
        inp[5]["content"][1],
        json!({"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="})
    );
}

#[test]
fn proactive_outbound_metadata_is_never_sent_on_responses_wire() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("gpt-5");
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
        "Responses wire payload must omit proactive_outbound: {wire}"
    );
}
