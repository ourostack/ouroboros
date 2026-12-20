#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Prompt-cache accounting and context-overflow classification on the wire: Anthropic, GitHub
//! Copilot (all three of its routes) and OpenAI Responses, then through failover and pools.

mod common;

use common::*;
use ouro_core::exec::{ManualClock, ModelError, ModelEvent, ModelExecutor, StopReason, Usage};
use ouro_core::telemetry::MemorySink;
use ouro_providers::wire::{is_context_overflow, map_http_error, map_stream_error};
use ouro_providers::{
    AnthropicConfig, AnthropicProvider, CopilotConfig, CopilotProvider, FailoverChain,
    FailoverEntry, FakeResponse, FakeTransport, OpenAiResponsesProvider, PooledExecutor,
    ResponsesConfig,
};
use serde_json::{Value, json};
use std::sync::Arc;

const MODELS: &str = include_str!("fixtures/copilot_models.json");

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("data: {e}\n\n"))
        .collect::<String>()
}

/// The one usage report of a completed stream.
fn usage_of(events: &[ModelEvent]) -> Usage {
    let reports: Vec<Usage> = events
        .iter()
        .filter_map(|e| match e {
            ModelEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .collect();
    assert_eq!(reports.len(), 1, "one usage report per stream");
    reports[0]
}

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
    }
}

fn assert_overflow(err: &ModelError) {
    assert!(
        matches!(err, ModelError::ContextOverflow(_)),
        "expected an overflow, got {err:?}"
    );
    assert!(is_context_overflow(err));
    assert!(!err.is_outage());
}

// ---------------------------------------------------------------------------------------------
// Anthropic
// ---------------------------------------------------------------------------------------------

/// An Anthropic stream that says "hi", with the given `usage` on `message_start` and
/// `message_delta`.
fn anthropic_stream(start_usage: Value, delta_usage: Value) -> String {
    sse(&[
        json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-x", "usage": start_usage}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": delta_usage}),
        json!({"type": "message_stop"}),
    ])
}

fn anthropic_usage(start_usage: Value, delta_usage: Value) -> Usage {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&anthropic_stream(
        start_usage,
        delta_usage,
    )));
    let p = AnthropicProvider::new(AnthropicConfig::new("test-key"), t);
    let ev = events(&p, &req("claude-x"));
    assert_eq!(text_of(&ev), "hi");
    usage_of(&ev)
}

#[test]
fn anthropic_cache_counts_survive_a_message_delta_that_repeats_them_as_zero() {
    let got = anthropic_usage(
        json!({"input_tokens": 12, "cache_read_input_tokens": 4_096, "cache_creation_input_tokens": 512, "output_tokens": 1}),
        json!({"input_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0, "output_tokens": 7}),
    );
    assert_eq!(got, usage(12, 7, 4_096, 512));
    // A delta that leaves them out keeps them too.
    let got = anthropic_usage(
        json!({"input_tokens": 12, "cache_read_input_tokens": 4_096, "cache_creation_input_tokens": 512, "output_tokens": 1}),
        json!({"output_tokens": 7}),
    );
    assert_eq!(got, usage(12, 7, 4_096, 512));
}

#[test]
fn anthropic_counts_are_cumulative_so_the_later_larger_ones_win() {
    // Server tools (web search, say) can grow the input between start and delta.
    let got = anthropic_usage(
        json!({"input_tokens": 10, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0, "output_tokens": 1}),
        json!({"input_tokens": 250, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 40, "output_tokens": 55}),
    );
    assert_eq!(got, usage(250, 55, 300, 40));
}

#[test]
fn anthropic_cache_writes_come_from_the_per_ttl_breakdown_when_only_it_is_sent() {
    let got = anthropic_usage(
        json!({"input_tokens": 20, "cache_creation": {"ephemeral_5m_input_tokens": 300, "ephemeral_1h_input_tokens": 200}, "output_tokens": 1}),
        json!({"output_tokens": 9}),
    );
    assert_eq!(got, usage(20, 9, 0, 500));
    // The total, when sent, is the number; the breakdown is not added on top of it.
    let got = anthropic_usage(
        json!({"input_tokens": 20, "cache_creation_input_tokens": 500, "cache_creation": {"ephemeral_5m_input_tokens": 300, "ephemeral_1h_input_tokens": 200}, "output_tokens": 1}),
        json!({"output_tokens": 9}),
    );
    assert_eq!(got, usage(20, 9, 0, 500));
}

fn anthropic_failure(response: FakeResponse) -> ModelError {
    let t = Arc::new(FakeTransport::new());
    t.push(response);
    let p = AnthropicProvider::new(AnthropicConfig::new("test-key"), t);
    fail(&p, &req("claude-x"))
}

#[test]
fn anthropic_overflow_is_classified_over_http_and_in_the_stream() {
    // "exceed context limit" is the wording for input plus max_tokens over the window.
    assert_overflow(&anthropic_failure(FakeResponse::json(
        400,
        &json!({"type": "error", "error": {"type": "invalid_request_error", "message": "input length and `max_tokens` exceed context limit: 197000 + 8192 > 200000, decrease input length or `max_tokens` and try again"}}),
    )));
    assert_overflow(&anthropic_failure(FakeResponse::json(
        400,
        &json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 210000 tokens > 200000 maximum"}}),
    )));
    assert_overflow(&anthropic_failure(FakeResponse::json(
        413,
        &json!({"type": "error", "error": {"type": "request_too_large", "message": "Request exceeds the maximum allowed number of bytes."}}),
    )));
    assert_overflow(&anthropic_failure(FakeResponse::sse(&sse(&[
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 210000 tokens > 200000 maximum"}}),
    ]))));
}

// ---------------------------------------------------------------------------------------------
// GitHub Copilot: chat completions, Responses and Anthropic messages
// ---------------------------------------------------------------------------------------------

fn copilot(routes: &[(&str, FakeResponse)]) -> (Arc<FakeTransport>, CopilotProvider) {
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, MODELS));
    for (path, response) in routes {
        t.route(path, response.clone());
    }
    let clock = Arc::new(ManualClock::new(1_000));
    let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock);
    (t, p)
}

#[test]
fn copilot_reports_cached_tokens_on_every_route() {
    let chat = sse(&[
        json!({"choices": [{"delta": {"content": "via chat"}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 1_200, "completion_tokens": 30, "prompt_tokens_details": {"cached_tokens": 1_024}}}),
    ]) + "data: [DONE]\n\n";
    let responses = sse(&[
        json!({"type": "response.output_text.delta", "delta": "via responses"}),
        json!({"type": "response.completed", "response": {"usage": {"input_tokens": 900, "output_tokens": 12, "input_tokens_details": {"cached_tokens": 768}}}}),
    ]);
    let messages = anthropic_stream(
        json!({"input_tokens": 40, "cache_read_input_tokens": 2_048, "cache_creation_input_tokens": 256, "output_tokens": 1}),
        json!({"output_tokens": 5}),
    );
    let (t, p) = copilot(&[
        ("/chat/completions", FakeResponse::sse(&chat)),
        ("/responses", FakeResponse::sse(&responses)),
        ("/v1/messages", FakeResponse::sse(&messages)),
    ]);
    let cases = [
        ("gpt-4.1", "/chat/completions", usage(176, 30, 1_024, 0)),
        ("gpt-5", "/responses", usage(132, 12, 768, 0)),
        (
            "claude-sonnet-4.5",
            "/v1/messages",
            usage(40, 5, 2_048, 256),
        ),
    ];
    for (model, path, expected) in cases {
        let ev = events(&p, &req(model));
        assert!(t.last_request().unwrap().url.ends_with(path), "{model}");
        assert_eq!(usage_of(&ev), expected, "{model}");
    }
}

#[test]
fn copilot_overflow_is_classified_on_every_route() {
    // Chat completions: the Copilot API's own code and wording.
    let (_, p) = copilot(&[(
        "/chat/completions",
        FakeResponse::json(
            400,
            &json!({"error": {"message": "prompt token count of 140213 exceeds the limit of 128000", "code": "model_max_prompt_tokens_exceeded"}}),
        ),
    )]);
    assert_overflow(&fail(&p, &req("gpt-4.1")));

    // Responses: a failed response whose code alone says it.
    let (_, p) = copilot(&[(
        "/responses",
        FakeResponse::sse(&sse(&[json!({
            "type": "response.failed",
            "response": {"error": {"code": "context_length_exceeded", "message": "Please reduce the length of the messages."}}
        })])),
    )]);
    assert_overflow(&fail(&p, &req("gpt-5")));

    // Anthropic messages, relayed.
    let (_, p) = copilot(&[(
        "/v1/messages",
        FakeResponse::json(
            400,
            &json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 201000 tokens > 200000 maximum"}}),
        ),
    )]);
    assert_overflow(&fail(&p, &req("claude-sonnet-4.5")));
}

// ---------------------------------------------------------------------------------------------
// OpenAI Responses
// ---------------------------------------------------------------------------------------------

fn responses_provider(response: FakeResponse) -> OpenAiResponsesProvider {
    let t = Arc::new(FakeTransport::new());
    t.push(response);
    OpenAiResponsesProvider::new(ResponsesConfig::openai("test-key"), t)
}

fn responses_stream(terminal: Value) -> FakeResponse {
    FakeResponse::sse(&sse(&[
        json!({"type": "response.output_text.delta", "delta": "hi"}),
        terminal,
    ]))
}

#[test]
fn responses_reports_cached_input_tokens_on_completed_and_incomplete_responses() {
    let p = responses_provider(responses_stream(json!({
        "type": "response.completed",
        "response": {"usage": {
            "input_tokens": 2_000,
            "input_tokens_details": {"cached_tokens": 1_536},
            "output_tokens": 40,
            "output_tokens_details": {"reasoning_tokens": 10}
        }}
    })));
    assert_eq!(
        usage_of(&events(&p, &req("gpt-5"))),
        usage(464, 40, 1_536, 0)
    );

    let p = responses_provider(responses_stream(json!({
        "type": "response.incomplete",
        "response": {
            "incomplete_details": {"reason": "max_output_tokens"},
            "usage": {"input_tokens": 3_000, "input_tokens_details": {"cached_tokens": 2_048}, "output_tokens": 64}
        }
    })));
    let ev = events(&p, &req("gpt-5"));
    assert_eq!(usage_of(&ev), usage(952, 64, 2_048, 0));
    assert!(matches!(
        ev.last(),
        Some(ModelEvent::Stop(StopReason::MaxTokens))
    ));
}

#[test]
fn responses_counts_cached_tokens_when_a_gateway_relays_the_chat_names() {
    let p = responses_provider(responses_stream(json!({
        "type": "response.completed",
        "response": {"usage": {
            "prompt_tokens": 2_000,
            "completion_tokens": 40,
            "prompt_tokens_details": {"cached_tokens": 1_536}
        }}
    })));
    assert_eq!(
        usage_of(&events(&p, &req("gpt-5"))),
        usage(464, 40, 1_536, 0)
    );
}

#[test]
fn responses_overflow_is_classified_over_http_and_in_the_stream() {
    let p = responses_provider(FakeResponse::json(
        400,
        &json!({"error": {
            "message": "Your input exceeds the context window of this model. Please adjust your input and try again.",
            "type": "invalid_request_error",
            "param": "input",
            "code": "context_length_exceeded"
        }}),
    ));
    assert_overflow(&fail(&p, &req("gpt-5")));

    let p = responses_provider(FakeResponse::sse(&sse(&[json!({
        "type": "response.failed",
        "response": {"error": {"code": "context_length_exceeded", "message": ""}}
    })])));
    assert_overflow(&fail(&p, &req("gpt-5")));
}

// ---------------------------------------------------------------------------------------------
// Classification
// ---------------------------------------------------------------------------------------------

fn http(status: u16, message: &str) -> ModelError {
    map_http_error(
        status,
        &[],
        &json!({"error": {"message": message}}).to_string(),
    )
}

#[test]
fn every_known_overflow_wording_is_an_overflow() {
    for (status, message) in [
        (
            400,
            "This model's maximum context length is 128000 tokens. However, your messages resulted in 130000 tokens.",
        ),
        (
            400,
            "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).",
        ),
        (
            400,
            "the request exceeds the available context size, try increasing it",
        ),
        (
            422,
            "This model's maximum prompt length is 131072 but the request contains 140000 tokens.",
        ),
        (400, "Input is too long for requested model."),
        (413, "Payload Too Large"),
    ] {
        assert_overflow(&http(status, message));
    }
    // An empty 413 body is still too large.
    assert_overflow(&map_http_error(413, &[], ""));
}

#[test]
fn a_rate_limit_a_refusal_or_a_quota_is_never_an_overflow() {
    let limited = map_http_error(
        429,
        &[("retry-after".into(), "3".into())],
        &json!({"error": {"message": "Request too large for this tier: context length limited to 30000 tokens per minute", "type": "rate_limit_exceeded"}}).to_string(),
    );
    assert_eq!(
        limited,
        ModelError::RateLimited {
            retry_after_ms: Some(3_000)
        }
    );
    for status in [401, 403] {
        let refused = http(status, "prompt is too long for this plan");
        assert!(matches!(refused, ModelError::Invalid(_)), "{refused:?}");
    }
    let quota = http(400, "insufficient_quota: the context window costs credits");
    assert!(matches!(quota, ModelError::QuotaExhausted(_)), "{quota:?}");
    let other = http(400, "invalid tool schema");
    assert!(matches!(other, ModelError::InvalidRequest(_)), "{other:?}");
    assert!(!is_context_overflow(&other));
}

#[test]
fn in_stream_errors_are_classified_by_their_code_then_their_words() {
    assert_overflow(&map_stream_error("context_length_exceeded", ""));
    assert_overflow(&map_stream_error(
        "invalid_request_error",
        "prompt is too long: 210000 tokens > 200000 maximum",
    ));
    // A rate limit that talks about tokens is still a rate limit.
    assert_eq!(
        map_stream_error("rate_limit_exceeded", "too many tokens per minute"),
        ModelError::RateLimited {
            retry_after_ms: None
        }
    );
    assert!(matches!(
        map_stream_error("overloaded_error", "Overloaded"),
        ModelError::Unavailable(_)
    ));
    assert!(matches!(
        map_stream_error("invalid_request_error", "unknown field"),
        ModelError::InvalidRequest(_)
    ));
}

// ---------------------------------------------------------------------------------------------
// Failover and account pools
// ---------------------------------------------------------------------------------------------

fn anthropic_over(response: FakeResponse) -> (Arc<FakeTransport>, Arc<dyn ModelExecutor>) {
    let t = Arc::new(FakeTransport::new());
    t.push(response);
    let p: Arc<dyn ModelExecutor> = Arc::new(AnthropicProvider::new(
        AnthropicConfig::new("test-key"),
        t.clone(),
    ));
    (t, p)
}

fn ok_stream() -> FakeResponse {
    FakeResponse::sse(&anthropic_stream(
        json!({"input_tokens": 3, "output_tokens": 1}),
        json!({"output_tokens": 2}),
    ))
}

fn too_long_http() -> FakeResponse {
    FakeResponse::json(
        400,
        &json!({"type": "error", "error": {"type": "invalid_request_error", "message": "prompt is too long: 210000 tokens > 200000 maximum"}}),
    )
}

fn too_long_in_stream() -> FakeResponse {
    FakeResponse::sse(&sse(&[json!({
        "type": "error",
        "error": {"type": "invalid_request_error", "message": "input length and `max_tokens` exceed context limit: 197000 + 8192 > 200000"}
    })]))
}

#[test]
fn an_overflow_from_the_wire_never_fails_over_to_the_next_provider() {
    for too_long in [too_long_http(), too_long_in_stream()] {
        let (_, first) = anthropic_over(too_long);
        let (spare_wire, spare) = anthropic_over(ok_stream());
        let sink = Arc::new(MemorySink::default());
        let chain = FailoverChain::new(
            "outward",
            vec![
                FailoverEntry::new("outward", "anthropic", "claude-x", first),
                FailoverEntry::new("outward", "anthropic-spare", "claude-y", spare),
            ],
            sink.clone(),
            Arc::new(ManualClock::new(5)),
        )
        .unwrap();
        assert_overflow(&fail(&chain, &req("claude-x")));
        assert_eq!(spare_wire.request_count(), 0);
        assert!(chain.transitions().is_empty());
        assert!(sink.events().is_empty());
    }
}

#[test]
fn an_overflow_never_cools_an_account_down_but_a_rate_limit_does() {
    let pool = |first: Arc<dyn ModelExecutor>, second: Arc<dyn ModelExecutor>| {
        PooledExecutor::new(
            vec![("first".into(), first), ("second".into(), second)],
            Arc::new(ManualClock::new(0)),
            10_000,
            Arc::new(MemorySink::default()),
        )
    };
    let (_, first) = anthropic_over(too_long_http());
    let (second_wire, second) = anthropic_over(ok_stream());
    let p = pool(first, second);
    assert_overflow(&fail(&p, &req("claude-x")));
    assert_eq!(p.pool().cooldown_remaining_ms(0), 0);
    assert_eq!(second_wire.request_count(), 0);

    // A 429 that mentions context length is a rate limit: the account cools down and the
    // next one answers.
    let (_, first) = anthropic_over(
        FakeResponse::json(
            429,
            &json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Request too large for this tier: context length limited to 30000 tokens per minute"}}),
        )
        .with_header("retry-after", "7"),
    );
    let (second_wire, second) = anthropic_over(ok_stream());
    let p = pool(first, second);
    assert_eq!(text_of(&events(&p, &req("claude-x"))), "hi");
    assert_eq!(p.pool().cooldown_remaining_ms(0), 7_000);
    assert_eq!(second_wire.request_count(), 1);
}
