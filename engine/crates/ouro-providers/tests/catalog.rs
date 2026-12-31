use ouro_core::exec::ManualClock;
use ouro_providers::catalog::{DEFAULT_TTL_MS, FAILURE_BACKOFF_MS};
use ouro_providers::{
    AnthropicConfig, AnthropicProvider, DiscoveryConfig, EndpointFamily, FakeResponse,
    FakeTransport, FieldSource, ModelCatalog, OpenAiCompatConfig, OpenAiCompatibleProvider,
};
use serde_json::json;
use std::sync::Arc;

fn catalog(t: &Arc<FakeTransport>, clock: &Arc<ManualClock>) -> ModelCatalog {
    ModelCatalog::new(
        "test",
        Some(DiscoveryConfig {
            url: "https://api.test/models".into(),
            headers: vec![],
        }),
        EndpointFamily::ChatCompletions,
        t.clone(),
        clock.clone(),
    )
}

fn listing(body: serde_json::Value) -> FakeResponse {
    FakeResponse::json(200, &body)
}

#[test]
fn omitted_fields_fall_back_individually_and_reported_fields_stay_authoritative() {
    let t = Arc::new(FakeTransport::new());
    // Reports context + tools but omits max_output_tokens and vision entirely.
    t.push(listing(json!({"data":[{"id":"gpt-4.1",
        "capabilities":{"limits":{"max_context_window_tokens":555000},"supports":{"tool_calls":false}}}]})));
    let c = catalog(&t, &Arc::new(ManualClock::new(0)));
    let info = c.info("gpt-4.1");
    assert_eq!(info.context_window.value, 555_000);
    assert_eq!(info.context_window.source, FieldSource::Discovered);
    assert!(!info.tool_calling.value);
    assert_eq!(info.tool_calling.source, FieldSource::Discovered);
    assert_eq!(info.max_output_tokens.value, 32_768);
    assert_eq!(info.max_output_tokens.source, FieldSource::StaticFallback);
    assert!(info.vision.value);
    assert_eq!(info.vision.source, FieldSource::StaticFallback);
    assert_eq!(
        info.fallback_fields(),
        [
            "max_output_tokens",
            "vision",
            "reasoning_effort",
            "endpoint"
        ]
    );
}

#[test]
fn discovered_false_beats_a_static_true() {
    let t = Arc::new(FakeTransport::new());
    t.push(listing(json!({"data":[{"id":"gpt-4.1","capabilities":{
        "limits":{"max_output_tokens":1000},"supports":{"vision":false,"reasoning_effort":[]}}}]})));
    let info = catalog(&t, &Arc::new(ManualClock::new(0))).info("gpt-4.1");
    assert!(!info.vision.value);
    assert_eq!(info.vision.source, FieldSource::Discovered);
    assert!(!info.reasoning_effort.value);
    assert_eq!(info.reasoning_effort.source, FieldSource::Discovered);
    assert_eq!(info.max_output_tokens.value, 1000);
}

#[test]
fn alternative_listing_shapes_are_understood() {
    let t = Arc::new(FakeTransport::new());
    t.push(listing(json!({"data":[
        {"id":"or-model","context_length":64000,"top_provider":{"max_completion_tokens":8000},
         "architecture":{"input_modalities":["text","image"]},"supported_parameters":["tools","reasoning"]},
        {"id":"claude-listed","max_input_tokens":200000,"max_tokens":64000,
         "capabilities":{"image_input":{"supported":true},"thinking":{"supported":true}}}
    ]})));
    let c = catalog(&t, &Arc::new(ManualClock::new(0)));
    let a = c.info("or-model");
    assert_eq!(
        (a.context_window.value, a.max_output_tokens.value),
        (64_000, 8_000)
    );
    assert!(a.vision.value && a.tool_calling.value && a.reasoning_effort.value);
    assert_eq!(a.vision.source, FieldSource::Discovered);
    let b = c.info("claude-listed");
    assert_eq!(
        (b.context_window.value, b.max_output_tokens.value),
        (200_000, 64_000)
    );
    assert!(b.vision.value && b.reasoning_effort.value);
    assert_eq!(c.list().len(), 2);
}

#[test]
fn endpoint_choice_follows_preference_and_unknown_endpoints_are_ignored() {
    let t = Arc::new(FakeTransport::new());
    t.route(
        "/models",
        listing(json!({"data":[
            {"id":"both","supported_endpoints":["/chat/completions","/responses"]},
            {"id":"odd","supported_endpoints":["/embeddings"]}
        ]})),
    );
    let clock = Arc::new(ManualClock::new(0));
    let c = catalog(&t, &clock);
    assert_eq!(c.info("both").endpoint.value, EndpointFamily::Responses);
    assert_eq!(c.info("odd").endpoint.source, FieldSource::StaticFallback);
    let chat_first = catalog(&t, &clock).with_endpoint_preference(vec![
        EndpointFamily::ChatCompletions,
        EndpointFamily::Responses,
    ]);
    assert_eq!(
        chat_first.info("both").endpoint.value,
        EndpointFamily::ChatCompletions
    );
}

#[test]
fn failed_or_missing_discovery_falls_back_for_every_field() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::new(500, "down"));
    let c = catalog(&t, &Arc::new(ManualClock::new(0)));
    let info = c.info("claude-sonnet-4.5");
    assert_eq!(info.fallback_fields().len(), 6);
    assert_eq!(info.context_window.value, 200_000);
    assert!(c.status().last_error.is_some());

    let none = ModelCatalog::new(
        "nodisc",
        None,
        EndpointFamily::Messages,
        t.clone(),
        Arc::new(ManualClock::new(0)),
    );
    let info = none.info("some-unknown-model");
    assert_eq!(info.fallback_fields().len(), 6);
    assert_eq!(info.endpoint.value, EndpointFamily::Messages);
    assert!(none.refresh().is_err());
    assert!(!none.status().has_discovery);
}

#[test]
fn ttl_cache_refetches_only_after_expiry_without_sleeping() {
    let t = Arc::new(FakeTransport::new());
    t.route(
        "/models",
        listing(json!({"data":[{"id":"m","context_window":1234}]})),
    );
    let clock = Arc::new(ManualClock::new(10));
    let c = catalog(&t, &clock);
    c.info("m");
    c.info("m");
    assert_eq!(t.request_count(), 1);
    clock.advance(DEFAULT_TTL_MS - 1);
    c.info("m");
    assert_eq!(t.request_count(), 1);
    assert!(!c.status().expired);
    clock.advance(1);
    assert!(c.status().expired);
    c.info("m");
    assert_eq!(t.request_count(), 2);
}

#[test]
fn custom_ttl_and_manual_refresh() {
    let t = Arc::new(FakeTransport::new());
    t.route("/models", listing(json!({"data":[{"id":"a"},{"id":"b"}]})));
    let clock = Arc::new(ManualClock::new(0));
    let c = catalog(&t, &clock).with_ttl_ms(1000);
    assert_eq!(c.refresh().unwrap(), 2);
    assert_eq!(c.status().discovered_models, 2);
    c.info("a");
    assert_eq!(t.request_count(), 1);
    assert_eq!(c.refresh().unwrap(), 2);
    assert_eq!(t.request_count(), 2);
    clock.advance(1000);
    c.info("a");
    assert_eq!(t.request_count(), 3);
}

#[test]
fn failed_fetch_backs_off_then_retries_and_keeps_last_good_listing() {
    let t = Arc::new(FakeTransport::new());
    let clock = Arc::new(ManualClock::new(0));
    let c = catalog(&t, &clock).with_ttl_ms(1000);
    t.push(listing(json!({"data":[{"id":"m","context_window":4242}]})));
    assert_eq!(c.info("m").context_window.value, 4242);
    clock.advance(1000);
    // A metadata-only catalog keeps its ordinary backoff, independent of Copilot routing.
    t.push(FakeResponse::new(503, "down").with_header("retry-after", "90"));
    let info = c.info("m");
    assert_eq!(info.context_window.source, FieldSource::Discovered);
    assert_eq!(t.request_count(), 2);
    c.info("m");
    assert_eq!(
        t.request_count(),
        2,
        "backoff must not hammer a dead endpoint"
    );
    clock.advance(FAILURE_BACKOFF_MS);
    t.push(listing(json!({"data":[{"id":"m","context_window":9999}]})));
    assert_eq!(c.info("m").context_window.value, 9999);
    assert!(c.status().last_error.is_none());
}

#[test]
fn provider_catalog_helpers_target_their_models_endpoints() {
    let t = Arc::new(FakeTransport::new());
    t.route(
        "/v1/models",
        listing(json!({"data":[{"id":"claude-listed","max_input_tokens":123456}]})),
    );
    let a = AnthropicProvider::new(AnthropicConfig::new("test-key"), t.clone());
    let c = a.model_catalog(Arc::new(ManualClock::new(0)));
    assert_eq!(c.info("claude-listed").context_window.value, 123_456);
    assert_eq!(
        c.info("claude-listed").endpoint.value,
        EndpointFamily::Messages
    );
    let r = t.last_request().unwrap();
    assert!(r.url.starts_with("https://api.anthropic.com/v1/models"));
    assert_eq!(r.header("x-api-key"), Some("test-key"));

    let o = OpenAiCompatibleProvider::new(
        OpenAiCompatConfig::generic("g", "https://g.test/v1", "test-key"),
        t.clone(),
    );
    t.route("g.test/v1/models", listing(json!({"data":[{"id":"x"}]})));
    assert_eq!(
        o.model_catalog(Arc::new(ManualClock::new(0)))
            .refresh()
            .unwrap(),
        1
    );
}

#[test]
fn offered_asks_now_and_lists_the_endpoint_and_its_ids() {
    let t = Arc::new(FakeTransport::new());
    t.push(listing(
        json!({"data":[{"id":"gpt-5"},{"id":"claude-sonnet-4.5"}]}),
    ));
    t.push(FakeResponse::new(503, "down"));
    let c = catalog(&t, &Arc::new(ManualClock::new(0)));
    assert_eq!(
        c.offered().unwrap(),
        (
            "https://api.test/models".to_string(),
            vec!["claude-sonnet-4.5".to_string(), "gpt-5".to_string()]
        )
    );
    // It never answers from the cache: an endpoint that is down is an error.
    assert!(c.offered().unwrap_err().is_outage());
}
