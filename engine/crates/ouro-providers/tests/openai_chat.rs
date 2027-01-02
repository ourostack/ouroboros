use crate::common::*;
use ouro_core::exec::{
    CancelToken, Effort, ModelError, ModelEvent, ModelExecutor, StopReason, SystemBlock,
    ThinkingConfig, Usage,
};
use ouro_core::message::{ContentBlock, Message, ToolDescriptor};
use ouro_providers::{
    AzureConfig, FakeResponse, FakeTransport, OpenAiCompatConfig, OpenAiCompatibleProvider,
};
use serde_json::json;
use std::sync::Arc;

const STREAM: &str = include_str!("fixtures/chat_text_tool_calls.sse");

fn provider(t: &Arc<FakeTransport>) -> OpenAiCompatibleProvider {
    OpenAiCompatibleProvider::new(
        OpenAiCompatConfig::generic("compat", "https://compat.test/v1", "test-key"),
        t.clone(),
    )
}

#[test]
fn interrupted_chat_keeps_known_usage_without_double_counting_completion() {
    let prefix = concat!(
        "data: {\"usage\":{\"prompt_tokens\":14,\"completion_tokens\":7,",
        "\"prompt_tokens_details\":{\"cached_tokens\":3}},",
        "\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
    );
    let expected = Usage {
        input_tokens: 11,
        output_tokens: 7,
        cache_read_tokens: 3,
        cache_write_tokens: 0,
        ..Default::default()
    };
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(prefix));
    let cancel = CancelToken::new();
    let mut stream = provider(&t).complete(&req("m"), &cancel).unwrap();
    assert_eq!(
        stream.next(),
        Some(Ok(ModelEvent::TextDelta("partial".into())))
    );
    cancel.cancel();
    assert_eq!(stream.next(), Some(Err(ModelError::Cancelled)));
    assert_eq!(stream.next(), None);
    let work = cancel.model_work();
    assert_eq!(work.len(), 1);
    assert_eq!((work[0].usage, work[0].broke_off), (expected, true));
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&format!(
        "{prefix}data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    )));
    assert_eq!(
        ouro_core::collect_response(
            provider(&t)
                .complete(&req("m"), &CancelToken::new())
                .unwrap()
        )
        .unwrap()
        .usage,
        expected
    );
}

#[test]
fn assembles_text_and_parallel_tool_calls_across_chunks() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM).chunked(23));
    let ev = events(&provider(&t), &req("m"));
    assert_eq!(text_of(&ev), "Checking both.");
    assert_eq!(
        ev[2..],
        [
            ModelEvent::Block(ContentBlock::tool_use(
                "call_a",
                "read_file",
                json!({"path":"a.txt"})
            )),
            ModelEvent::Block(ContentBlock::tool_use("call_b", "list_dir", json!({}))),
            ModelEvent::Usage(Usage {
                input_tokens: 100,
                output_tokens: 30,
                cache_read_tokens: 20,
                cache_write_tokens: 0,
                ..Default::default()
            }),
            ModelEvent::Stop(StopReason::ToolUse),
        ]
    );
}

#[test]
fn finish_reason_length_is_max_tokens_not_error() {
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n\
data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n\
data: [DONE]\n\n";
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(sse));
    let ev = events(&provider(&t), &req("m"));
    assert_eq!(text_of(&ev), "partial");
    assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::MaxTokens)));
}

#[test]
fn a_call_cut_under_length_is_given_as_text_and_complete_ones_are_kept() {
    let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[\
{\"index\":0,\"id\":\"c0\",\"function\":{\"name\":\"ok\",\"arguments\":\"{}\"}},\
{\"index\":1,\"id\":\"c1\",\"function\":{\"name\":\"cut\",\"arguments\":\"{\\\"a\\\":\"}}]}}]}\n\n\
data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n\
data: [DONE]\n\n";
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(sse));
    let ev = events(&provider(&t), &req("m"));
    assert_eq!(
        ev[..2],
        [
            ModelEvent::Block(ContentBlock::tool_use("c0", "ok", json!({}))),
            ModelEvent::Block(ContentBlock::tool_use("c1", "cut", json!("{\"a\":"))),
        ]
    );
    assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::MaxTokens)));
}

#[test]
fn a_call_cut_before_its_first_argument_is_still_cut() {
    let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[\
{\"index\":0,\"id\":\"c0\",\"function\":{\"name\":\"cut\",\"arguments\":\"\"}}]}}]}\n\n\
data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n";
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(sse));
    assert_eq!(
        events(&provider(&t), &req("m"))[0],
        ModelEvent::Block(ContentBlock::tool_use("c0", "cut", json!("")))
    );
}

#[test]
fn malformed_tool_arguments_without_truncation_are_invalid() {
    let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"t\",\"arguments\":\"{bad\"}}]}}]}\n\n\
data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n";
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(sse));
    assert!(matches!(
        fail(&provider(&t), &req("m")),
        ModelError::Invalid(_)
    ));
}

#[test]
fn stream_closing_without_finish_is_unavailable_and_done_not_required() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n",
    ));
    assert!(fail(&provider(&t), &req("m")).is_outage());

    // A server that closes after finish_reason without `[DONE]` still completes.
    t.push(FakeResponse::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"x\"},\"finish_reason\":\"stop\"}]}\n\n",
    ));
    let ev = events(&provider(&t), &req("m"));
    assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::EndTurn)));
}

#[test]
fn in_stream_error_object_maps() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(
        "data: {\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}\n\n",
    ));
    assert!(fail(&provider(&t), &req("m")).is_outage());
}

#[test]
fn only_the_front_tools_are_sent_in_full() {
    let t = Arc::new(FakeTransport::new());
    let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"q\",\"function\":{\"name\":\"use_tool\",\"arguments\":\"{\\\"name\\\":\\\"queue\\\",\\\"input\\\":{\\\"record\\\":42}}\"}}]}}]}\n\n\
        data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
        data: [DONE]\n\n";
    t.push(FakeResponse::sse(sse));
    let mut r = req("m");
    r.tools = vec![
        ToolDescriptor::new("find_tools", "Search", json!({"type":"object"})),
        ToolDescriptor::new("queue", "Progress", json!({"required":["record"]})).deferred(),
        ToolDescriptor::new("other", "Unrelated", json!({})).deferred(),
    ];
    r.messages = vec![
        Message::assistant(vec![ContentBlock::tool_use(
            "f",
            "find_tools",
            json!({"need":"progress"}),
        )]),
        Message::user(vec![ContentBlock::tool_result_with_media(
            "f",
            "found",
            false,
            vec![ContentBlock::ToolReference {
                tool_name: "queue".into(),
            }],
        )]),
    ];
    let decoded = events(&provider(&t), &r);
    let b = body(&t, 0);
    assert_eq!(b["tools"].as_array().unwrap().len(), 2);
    assert_eq!(b["tools"][1]["function"]["name"], "use_tool");
    let result = b["messages"][1]["content"].as_str().unwrap();
    assert!(result.contains("record") && !result.contains("Unrelated"));
    assert!(decoded.contains(&ModelEvent::Block(ContentBlock::tool_use(
        "q",
        "queue",
        json!({"record":42})
    ))));
}

#[test]
fn use_tool_restores_front_targets_and_passes_a_bad_call_on_to_be_answered() {
    let mut r = req("m");
    r.tools = vec![
        ToolDescriptor::new("find_tools", "Find", json!({})),
        ToolDescriptor::new("read_file", "Read", json!({})),
        ToolDescriptor::new("queue", "Progress", json!({})).deferred(),
    ];
    let sent = |args: serde_json::Value| {
        let t = Arc::new(FakeTransport::new());
        let chunk = json!({"choices":[{"delta":{"tool_calls":[{"index":0, "id":"t", "function":{"name":"use_tool", "arguments":args.to_string()}}]}}]});
        t.push(FakeResponse::sse(&format!("data: {chunk}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n")));
        provider(&t)
    };
    let visible = sent(json!({"name":"read_file","input":{"path":"a"}}));
    assert!(
        events(&visible, &r).contains(&ModelEvent::Block(ContentBlock::tool_use(
            "t",
            "read_file",
            json!({"path":"a"})
        )))
    );
    // An error here would end the turn, so the model could never put its call right.
    for (bad, name, input) in [
        (json!({"name":"queue"}), "queue", json!({})),
        (json!({"name":"queue","input":null}), "queue", json!({})),
        (
            json!({"name":"queue","record":42}),
            "queue",
            json!({"record":42}),
        ),
        (
            json!({"name":"queue","input":"{\"record\":42}"}),
            "queue",
            json!({"record":42}),
        ),
        (json!({"name":"queue","input":42}), "queue", json!(42)),
        // A plain string would read as a call cut off at the output limit.
        (
            json!({"name":"queue","input":"42 now"}),
            "queue",
            json!({"value":"42 now"}),
        ),
        (
            json!({"name":"queue","input":"\"42\""}),
            "queue",
            json!({"value":"\"42\""}),
        ),
        (json!({"name":"  ","input":{}}), "find_tools", json!({})),
        (json!({"input":{"record":42}}), "find_tools", json!({})),
        (json!([]), "find_tools", json!({})),
    ] {
        assert!(
            events(&sent(bad.clone()), &r)
                .contains(&ModelEvent::Block(ContentBlock::tool_use("t", name, input))),
            "{bad}"
        );
    }
}

#[test]
fn request_body_streams_with_more_than_eight_tools() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("m");
    r.system = vec![SystemBlock::cached("sys a"), SystemBlock::plain("sys b")];
    r.tools = (0..15)
        .map(|i| ToolDescriptor::new(format!("t{i}"), "d", json!({"type":"object"})).deferred())
        .collect();
    events(&provider(&t), &r);
    let b = body(&t, 0);
    assert_eq!(b["stream"], json!(true));
    assert_eq!(b["stream_options"], json!({"include_usage": true}));
    assert_eq!(b["tools"].as_array().unwrap().len(), 15);
    assert_eq!(b["tools"][0]["function"]["name"], "t0");
    assert_eq!(
        b["messages"][0],
        json!({"role":"system","content":"sys a\n\nsys b"})
    );
    assert_eq!(b["max_tokens"], json!(16384));
    assert!(b.get("reasoning_effort").is_none());
    let req0 = t.last_request().unwrap();
    assert_eq!(req0.url, "https://compat.test/v1/chat/completions");
    assert_eq!(req0.header("authorization"), Some("Bearer test-key"));
}

#[test]
fn history_with_tool_calls_and_results_serializes_for_chat() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("m");
    r.messages = vec![
        Message::user_text("go"),
        Message::assistant(vec![
            ContentBlock::Thinking {
                provider: "anthropic".into(),
                thinking: "x".into(),
                signature: Some("s".into()),
            },
            ContentBlock::text("calling"),
            ContentBlock::tool_use("c1", "f", json!({"a":1})),
        ]),
        Message::user(vec![
            ContentBlock::tool_result("c1", "result", false),
            ContentBlock::text("and also"),
        ]),
    ];
    events(&provider(&t), &r);
    let m = &body(&t, 0)["messages"];
    assert_eq!(
        m[1],
        json!({"role":"assistant","content":"calling","tool_calls":[
            {"id":"c1","type":"function","function":{"name":"f","arguments":"{\"a\":1}"}}]})
    );
    assert_eq!(
        m[2],
        json!({"role":"tool","tool_call_id":"c1","content":"result"})
    );
    assert_eq!(m[3], json!({"role":"user","content":"and also"}));
    assert!(!m.to_string().contains("thinking"));
}

#[test]
fn reasoning_effort_only_when_configured() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("o3");
    r.thinking = Some(ThinkingConfig {
        adaptive: false,
        budget_tokens: Some(30_000),
    });
    events(&provider(&t), &r);
    assert!(body(&t, 0).get("reasoning_effort").is_none());
    let openai = OpenAiCompatibleProvider::new(OpenAiCompatConfig::openai("test-key"), t.clone());
    events(&openai, &r);
    let b = body(&t, 1);
    assert_eq!(b["reasoning_effort"], "high");
    assert!(b.get("max_tokens").is_none());
    assert_eq!(b["max_completion_tokens"], json!(100_000));
}

#[test]
fn effort_and_max_tokens_clamp_for_openai_chat_and_ignore_unsupported() {
    let t = Arc::new(FakeTransport::new());
    for _ in 0..4 {
        t.push(FakeResponse::sse(STREAM));
    }
    let openai = OpenAiCompatibleProvider::new(OpenAiCompatConfig::openai("test-key"), t.clone());

    // 1. GPT-5 accepts xhigh reasoning_effort and clamps oversized max_tokens to 128000.
    let mut r1 = req("gpt-5");
    r1.effort = Some(Effort::Xhigh);
    r1.max_tokens = Some(250_000);
    events(&openai, &r1);
    assert_eq!(body(&t, 0)["reasoning_effort"], "xhigh");
    assert_eq!(body(&t, 0)["max_completion_tokens"], json!(128_000));

    // 2. o3 caps Max effort cleanly at "high".
    let mut r2 = req("o3");
    r2.effort = Some(Effort::Max);
    events(&openai, &r2);
    assert_eq!(body(&t, 1)["reasoning_effort"], "high");

    // 3. gpt-4o ignores effort gracefully and clamps max_tokens to 16384.
    let mut r3 = req("gpt-4o");
    r3.effort = Some(Effort::High);
    r3.max_tokens = Some(65_536);
    events(&openai, &r3);
    assert!(body(&t, 2).get("reasoning_effort").is_none());
    assert_eq!(body(&t, 2)["max_completion_tokens"], json!(16_384));

    // 4. Generic OpenAI-compatible provider ignores effort gracefully.
    let mut r4 = req("gpt-5");
    r4.effort = Some(Effort::High);
    events(&provider(&t), &r4);
    assert!(body(&t, 3).get("reasoning_effort").is_none());
}

#[test]
fn azure_uses_deployment_path_api_version_and_api_key_header() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let azure = OpenAiCompatibleProvider::azure(
        &AzureConfig {
            endpoint: "https://res.openai.azure.test".into(),
            deployment: "my-gpt".into(),
            api_version: "2024-10-21".into(),
            api_key: "test-key".into(),
        },
        t.clone(),
    );
    events(&azure, &req("gpt-4o"));
    let r = t.last_request().unwrap();
    assert_eq!(
        r.url,
        "https://res.openai.azure.test/openai/deployments/my-gpt/chat/completions?api-version=2024-10-21"
    );
    assert_eq!(r.header("api-key"), Some("test-key"));
    assert!(r.header("authorization").is_none());
}

#[test]
fn minimax_config_streams_with_configurable_base_url() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    t.push(FakeResponse::sse(STREAM));
    let mm =
        OpenAiCompatibleProvider::new(OpenAiCompatConfig::minimax("test-key", None), t.clone());
    let custom = OpenAiCompatibleProvider::new(
        OpenAiCompatConfig::minimax("test-key", Some("https://mm.internal.test/v1")),
        t.clone(),
    );
    assert_eq!(mm.name(), "minimax");
    events(&mm, &req("MiniMax-M2"));
    events(&custom, &req("MiniMax-M2"));
    assert!(t.requests()[0].url.ends_with("/v1/chat/completions"));
    assert_eq!(
        t.requests()[1].url,
        "https://mm.internal.test/v1/chat/completions"
    );
}

#[test]
fn reasoning_content_surfaces_as_thinking_delta() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n\n\
data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n",
    ));
    let ev = events(&provider(&t), &req("m"));
    assert_eq!(ev[0], ModelEvent::ThinkingDelta("hmm".into()));
}

#[test]
fn http_status_mapping_through_adapter() {
    let cases: [(u16, serde_json::Value); 5] = [
        (401, json!({"error":{"message":"bad key"}})),
        (
            429,
            json!({"error":{"type":"insufficient_quota","message":"You exceeded your current quota"}}),
        ),
        (429, json!({"error":{"message":"slow"}})),
        (503, json!({})),
        (
            400,
            json!({"error":{"code":"context_length_exceeded","message":"too long"}}),
        ),
    ];
    let mut kinds = Vec::new();
    for (status, body) in cases {
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::json(status, &body).with_header("retry-after", "2"));
        kinds.push(match fail(&provider(&t), &req("m")) {
            ModelError::SignInRefused { .. } => "refused",
            ModelError::QuotaExhausted(_) => "quota",
            ModelError::RateLimited {
                retry_after_ms: Some(2000),
            } => "rate",
            ModelError::Unavailable(_) => "unavailable",
            ModelError::ContextOverflow(_) => "overflow",
            other => panic!("{other:?}"),
        });
    }
    assert_eq!(
        kinds,
        ["refused", "quota", "rate", "unavailable", "overflow"]
    );
}

#[test]
fn inbound_media_and_tool_result_media_serialize_valid_chat_payload() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("gpt-4o");
    r.messages = vec![
        Message::user(vec![
            ContentBlock::text("compare these"),
            ContentBlock::media(
                "data:image/jpeg;base64,/9j/4AAQ",
                "image/jpeg",
                Some("inbound.jpg".into()),
            ),
        ]),
        Message::assistant(vec![
            ContentBlock::tool_use("c1", "read_file", json!({"path": "a.txt"})),
            ContentBlock::tool_use("c2", "view_image", json!({"path": "shot.png"})),
        ]),
        Message::user(vec![
            ContentBlock::tool_result("c1", "text contents", false),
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
    let m = &body(&t, 0)["messages"];
    // Inbound user message carries text + image_url cleanly.
    assert_eq!(
        m[0],
        json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "compare these" },
                { "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,/9j/4AAQ" } }
            ]
        })
    );
    // All role:"tool" messages directly follow assistant tool_calls with string content only.
    assert_eq!(
        m[2],
        json!({"role": "tool", "tool_call_id": "c1", "content": "text contents"})
    );
    assert_eq!(
        m[3],
        json!({"role": "tool", "tool_call_id": "c2", "content": "Loaded shot.png"})
    );
    // Tool-result image attaches as a trailing role:"user" multimodal message (no image_url inside role:"tool").
    assert_eq!(m[4]["role"], "user");
    assert_eq!(
        m[4]["content"][1],
        json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}})
    );
}

#[test]
fn proactive_outbound_metadata_is_never_sent_on_chat_wire() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(STREAM));
    let mut r = req("gpt-4o");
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
        "Chat wire payload must omit proactive_outbound: {wire}"
    );
}
