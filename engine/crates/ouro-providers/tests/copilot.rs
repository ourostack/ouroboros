use crate::common::*;
use ouro_core::ModelExecutor;
use ouro_core::exec::{
    Effort, ManualClock, ModelError, ModelEvent, SeqRng, StopReason, ThinkingConfig,
};
use ouro_core::message::{ContentBlock, Message};
use ouro_core::telemetry::NullSink;
use ouro_providers::catalog::{DEFAULT_TTL_MS, FAILURE_BACKOFF_MS};
use ouro_providers::{
    BuildContext, CopilotConfig, CopilotProvider, EndpointFamily, FakeResponse, FakeTransport,
    FieldSource, HttpRequest, HttpResponse, HttpTransport, ModelCatalog, ProviderSettings,
    RecordingSleeper, RetryPolicy, RetryingExecutor, TransportError, model_catalog,
    retry_after_hint_ms,
};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const MODELS: &str = include_str!("fixtures/copilot_models.json");
const CHAT_SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"via chat\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
const RESP_SSE: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"via responses\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n";
const MSG_SSE: &str = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{}}}\n\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"via messages\"}}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";

fn setup() -> (Arc<FakeTransport>, Arc<ManualClock>, CopilotProvider) {
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, MODELS));
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    t.route("/responses", FakeResponse::sse(RESP_SSE));
    t.route("/v1/messages", FakeResponse::sse(MSG_SSE));
    let clock = Arc::new(ManualClock::new(1_000));
    let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock.clone());
    (t, clock, p)
}

fn last_path(t: &FakeTransport) -> String {
    let url = t.last_request().unwrap().url;
    url.strip_prefix("https://api.githubcopilot.com")
        .unwrap()
        .to_string()
}

#[test]
fn routes_every_family_from_discovered_metadata() {
    let (t, _, p) = setup();
    let cases = [
        ("gpt-4.1", "/chat/completions", "via chat"),
        ("gpt-5", "/responses", "via responses"),
        ("gpt-5-codex", "/responses", "via responses"),
        ("claude-sonnet-4.5", "/v1/messages", "via messages"),
        ("gemini-2.5-pro", "/chat/completions", "via chat"),
        ("gemini-4-neon", "/chat/completions", "via chat"),
        ("grok-code-fast-1", "/chat/completions", "via chat"),
        ("mai-code-2", "/chat/completions", "via chat"),
        ("auto", "/chat/completions", "via chat"),
    ];
    for (model, path, text) in cases {
        let ev = events(&p, &req(model));
        assert_eq!(last_path(&t), path, "{model}");
        assert_eq!(text_of(&ev), text, "{model}");
        assert!(
            matches!(ev.last(), Some(ModelEvent::Stop(StopReason::EndTurn))),
            "{model}"
        );
    }
    // Discovery ran once for all eight completions.
    let models_calls = t
        .requests()
        .iter()
        .filter(|r| r.url.ends_with("/models"))
        .count();
    assert_eq!(models_calls, 1);
}

#[test]
fn routing_does_not_depend_on_model_name() {
    // A model named like a Claude model but advertising only chat completions routes to chat.
    let t = Arc::new(FakeTransport::new());
    t.route(
        "/models",
        FakeResponse::json(
            200,
            &json!({"data":[
                {"id":"claude-weird","supported_endpoints":["/chat/completions"]},
                {"id":"gpt-weird","supported_endpoints":["/v1/messages"]}
            ]}),
        ),
    );
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    t.route("/v1/messages", FakeResponse::sse(MSG_SSE));
    let p = CopilotProvider::new(
        CopilotConfig::new("test-key"),
        t.clone(),
        Arc::new(ManualClock::new(0)),
    );
    events(&p, &req("claude-weird"));
    assert!(last_path(&t).ends_with("/chat/completions"));
    events(&p, &req("gpt-weird"));
    assert!(last_path(&t).ends_with("/v1/messages"));
}

#[test]
fn unlisted_model_keeps_its_explicit_static_route() {
    let (_, _, p) = setup();
    let info = p.route("gpt-5-codex-preview");
    assert_eq!(info.endpoint.value, EndpointFamily::Responses);
    assert_eq!(info.endpoint.source, FieldSource::StaticFallback);
}

#[test]
fn a_missing_discovery_configuration_is_distinct_from_a_failed_listing() {
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(404, "no listing"));
    t.route("/responses", FakeResponse::sse(RESP_SSE));
    let clock = Arc::new(ManualClock::new(0));
    let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock.clone());
    assert!(matches!(
        fail(&p, &req("unlisted")),
        ModelError::Invalid(message) if message.contains("HTTP 404")
    ));
    assert_eq!(t.request_count(), 1);

    let catalog = ModelCatalog::new("test", None, EndpointFamily::Responses, t.clone(), clock);
    let p = p.with_catalog(catalog);
    assert!(p.catalog().refresh().is_err());
    assert_eq!(text_of(&events(&p, &req("unlisted"))), "via responses");
    assert_eq!(t.request_count(), 2);
}

#[test]
fn copilot_retries_a_missing_route_after_a_failed_refresh_of_a_fresh_listing() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::new(200, MODELS));
    t.push(FakeResponse::new(503, "down"));
    t.push(FakeResponse::json(
        200,
        &json!({"data":[
            {"id":"gpt-4.1","supported_endpoints":["/chat/completions"]},
            {"id":"new-model","supported_endpoints":["/responses"]}
        ]}),
    ));
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    t.route("/responses", FakeResponse::sse(RESP_SSE));
    let clock = Arc::new(ManualClock::new(0));
    let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock.clone());
    p.catalog().refresh().unwrap();
    let down = p.catalog().refresh().unwrap_err();
    assert!(!p.catalog().status().expired);
    assert_eq!(fail(&p, &req("new-model")), down);
    clock.advance(FAILURE_BACKOFF_MS - 1);
    assert_eq!(fail(&p, &req("new-model")), down);
    assert_eq!(t.request_count(), 2);
    clock.advance(1);
    assert_eq!(
        p.route("new-model").endpoint.source,
        FieldSource::StaticFallback
    );
    assert_eq!(
        t.request_count(),
        2,
        "metadata still uses the fresh listing"
    );
    assert_eq!(text_of(&events(&p, &req("gpt-4.1"))), "via chat");
    assert_eq!(t.request_count(), 3, "the cached route needs no refresh");
    assert_eq!(text_of(&events(&p, &req("new-model"))), "via responses");
    assert_eq!(text_of(&events(&p, &req("new-model"))), "via responses");
    assert_eq!(t.request_count(), 6, "only one new listing");
    assert!(p.catalog().status().last_error.is_none());
}

fn throttled_then_listed(
    model: &str,
    wait: &str,
) -> (Arc<FakeTransport>, Arc<ManualClock>, CopilotProvider) {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::new(429, "busy").with_header("retry-after", wait));
    t.push(FakeResponse::json(
        200,
        &json!({"data":[{"id":model,"supported_endpoints":["/responses"]}]}),
    ));
    t.route("/responses", FakeResponse::sse(RESP_SSE));
    let clock = Arc::new(ManualClock::new(0));
    let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock.clone());
    (t, clock, p)
}

#[test]
fn a_turn_without_a_backup_retries_the_listing_after_the_requested_second() {
    let model = "gpt-6.1-sol";
    let (t, clock, p) = throttled_then_listed(model, "1");
    let sleeper = Arc::new(RecordingSleeper::advancing(clock.clone()));
    let turn = RetryingExecutor::new(
        Arc::new(p),
        RetryPolicy::default(),
        clock,
        Arc::new(SeqRng::default()),
        sleeper.clone(),
        Arc::new(NullSink),
    );
    assert_eq!(text_of(&events(&turn, &req(model))), "via responses");
    assert_eq!(sleeper.waits(), [1_000]);
    let requests = t.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[..2]
            .iter()
            .all(|r| r.method == "GET" && r.url.ends_with("/models"))
    );
    assert_eq!(requests[2].method, "POST");
    assert!(requests[2].url.ends_with("/responses"));
    assert_eq!(requests[2].body_json().unwrap()["model"], model);
}

#[test]
fn copilot_waits_out_a_listing_retry_after_longer_than_the_catalog_backoff() {
    let model = "gpt-6.1-sol";
    let (t, clock, p) = throttled_then_listed(model, "90");
    let limited = ModelError::RateLimited {
        retry_after_ms: Some(90_000),
    };
    assert_eq!(fail(&p, &req(model)), limited);
    assert_eq!(p.catalog().status().last_error, Some(limited.to_string()));
    assert_eq!(
        p.route(model).context_window.source,
        FieldSource::StaticFallback
    );
    clock.advance(60_000);
    assert_eq!(p.route(model).endpoint.source, FieldSource::StaticFallback);
    assert!(p.catalog().list().is_empty());
    assert_eq!(t.request_count(), 1, "metadata shares the listing deadline");
    assert_eq!(
        fail(&p, &req(model)),
        ModelError::RateLimited {
            retry_after_ms: Some(30_000)
        }
    );
    clock.advance(29_999);
    assert_eq!(
        fail(&p, &req(model)),
        ModelError::RateLimited {
            retry_after_ms: Some(1)
        }
    );
    assert_eq!(t.request_count(), 1);
    clock.advance(1);
    assert_eq!(text_of(&events(&p, &req(model))), "via responses");
    assert!(p.catalog().status().last_error.is_none());
    assert_eq!(
        t.requests()
            .iter()
            .map(|r| r.url.as_str())
            .collect::<Vec<_>>(),
        [
            "https://api.githubcopilot.com/models",
            "https://api.githubcopilot.com/models",
            "https://api.githubcopilot.com/responses",
        ]
    );
}

#[test]
fn cached_listing_outages_and_quota_keep_their_cause_and_count_down() {
    for status in [503, 402] {
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::new(200, MODELS));
        t.push(FakeResponse::new(status, "listing paused").with_header("retry-after", "90"));
        t.push(FakeResponse::json(
            200,
            &json!({"data":[{"id":"new-model","supported_endpoints":["/responses"]}]}),
        ));
        t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
        t.route("/responses", FakeResponse::sse(RESP_SSE));
        let clock = Arc::new(ManualClock::new(0));
        let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock.clone());
        p.catalog().refresh().unwrap();
        clock.advance(DEFAULT_TTL_MS);
        let first = fail(&p, &req("new-model"));
        assert_eq!(retry_after_hint_ms(&first), Some(90_000));
        clock.advance(60_000);
        assert_eq!(text_of(&events(&p, &req("gpt-4.1"))), "via chat");
        assert_eq!(t.request_count(), 3, "a known route needs no early refresh");
        let cached = fail(&p, &req("new-model"));
        assert!(matches!(
            (status, &cached),
            (503, ModelError::Unavailable(_)) | (402, ModelError::QuotaExhausted(_))
        ));
        assert!(cached.to_string().contains("listing paused"));
        assert_eq!(retry_after_hint_ms(&cached), Some(30_000));
        assert_eq!(p.catalog().status().last_error, Some(first.to_string()));
        clock.advance(30_000);
        assert_eq!(text_of(&events(&p, &req("new-model"))), "via responses");
        assert_eq!(t.request_count(), 5);
    }
}

#[test]
fn copilot_keeps_cached_routes_only_for_models_that_have_one() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::new(200, MODELS));
    t.push(FakeResponse::new(503, "down"));
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    t.route("/responses", FakeResponse::sse(RESP_SSE));
    let clock = Arc::new(ManualClock::new(0));
    let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock.clone());
    p.catalog().refresh().unwrap();
    clock.advance(DEFAULT_TTL_MS);
    assert_eq!(text_of(&events(&p, &req("gpt-5"))), "via responses");
    assert_eq!(text_of(&events(&p, &req("gpt-4.1"))), "via chat");
    assert!(p.catalog().status().last_error.is_some());
    // One model is in the listing without an endpoint; the other isn't listed.
    for model in ["mai-code-2", "claude-sonnet-5.5"] {
        assert!(matches!(fail(&p, &req(model)), ModelError::Unavailable(_)));
    }
    assert_eq!(t.request_count(), 4);
}

#[test]
fn vision_header_only_with_media_and_supported_model() {
    let (t, _, p) = setup();
    let media = |m: &str| {
        let mut r = req(m);
        r.messages = vec![Message::user(vec![
            ContentBlock::text("look"),
            ContentBlock::Media {
                handle: "data:image/png;base64,AAAA".into(),
                mime_type: "image/png".into(),
                alt_text: None,
            },
        ])];
        r
    };
    events(&p, &req("gpt-4.1"));
    assert!(
        t.last_request()
            .unwrap()
            .header("copilot-vision-request")
            .is_none()
    );

    events(&p, &media("gpt-4.1"));
    let r = t.last_request().unwrap();
    assert_eq!(r.header("copilot-vision-request"), Some("true"));
    assert_eq!(
        r.body_json().unwrap()["messages"][0]["content"][1]["image_url"]["url"],
        "data:image/png;base64,AAAA"
    );

    events(&p, &media("claude-sonnet-4.5"));
    assert_eq!(
        t.last_request().unwrap().header("copilot-vision-request"),
        Some("true")
    );
    assert!(last_path(&t).ends_with("/v1/messages"));

    // grok is discovered as vision:false -> explicit error, nothing sent.
    let before = t.request_count();
    assert!(matches!(
        fail(&p, &media("grok-code-fast-1")),
        ModelError::InvalidRequest(_)
    ));
    assert_eq!(t.request_count(), before);

    // mai does not report vision at all: the static guess does not block the request.
    events(&p, &media("mai-code-2"));
    assert_eq!(
        t.last_request().unwrap().header("copilot-vision-request"),
        Some("true")
    );
}

#[test]
fn reasoning_effort_sent_when_model_supports_it() {
    let t = Arc::new(FakeTransport::new());
    t.route(
        "/models",
        FakeResponse::json(
            200,
            &json!({"data":[
                {"id":"thinker","supported_endpoints":["/chat/completions"],
                 "capabilities":{"supports":{"reasoning_effort":["low","high"]}}},
                {"id":"plain","supported_endpoints":["/chat/completions"],
                 "capabilities":{"supports":{"reasoning_effort":[]}}}
            ]}),
        ),
    );
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    let p = CopilotProvider::new(
        CopilotConfig::new("test-key"),
        t.clone(),
        Arc::new(ManualClock::new(0)),
    );
    let think = |m: &str| {
        let mut r = req(m);
        r.thinking = Some(ThinkingConfig {
            adaptive: true,
            budget_tokens: None,
        });
        r
    };
    events(&p, &think("thinker"));
    assert_eq!(
        t.last_request().unwrap().body_json().unwrap()["reasoning_effort"],
        "medium"
    );
    events(&p, &think("plain"));
    assert!(
        t.last_request()
            .unwrap()
            .body_json()
            .unwrap()
            .get("reasoning_effort")
            .is_none()
    );
    events(&p, &req("thinker"));
    assert!(
        t.last_request()
            .unwrap()
            .body_json()
            .unwrap()
            .get("reasoning_effort")
            .is_none()
    );
}

#[test]
fn responses_route_sends_effort_and_auth_headers() {
    let (t, _, p) = setup();
    let mut r = req("gpt-5");
    r.thinking = Some(ThinkingConfig {
        adaptive: false,
        budget_tokens: Some(1024),
    });
    events(&p, &r);
    let sent = t.last_request().unwrap();
    assert_eq!(
        sent.body_json().unwrap()["reasoning"],
        json!({"effort":"low"})
    );
    assert_eq!(sent.header("authorization"), Some("Bearer test-key"));
    assert_eq!(
        sent.header("copilot-integration-id"),
        Some("copilot-developer-cli")
    );
    assert!(!format!("{sent:?}").contains("test-key"));
}

#[test]
fn integration_id_override_is_preserved() {
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, MODELS));
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    let p = CopilotProvider::new(
        CopilotConfig::new("test-key").with_integration_id("vscode-chat"),
        t.clone(),
        Arc::new(ManualClock::new(0)),
    );
    events(&p, &req("gpt-4.1"));
    assert_eq!(
        t.requests()[0].header("copilot-integration-id"),
        Some("vscode-chat")
    );
    assert_eq!(
        t.last_request().unwrap().header("copilot-integration-id"),
        Some("vscode-chat")
    );
}

#[test]
fn messages_route_replays_tool_loop_thinking_and_adds_version_header() {
    let (t, _, p) = setup();
    let mut r = req("claude-sonnet-4.5");
    r.messages = vec![
        Message::user_text("a"),
        Message::assistant(vec![
            ContentBlock::Thinking {
                provider: "anthropic".into(),
                thinking: "t".into(),
                signature: Some("SIG".into()),
            },
            ContentBlock::tool_use("call_1", "lookup", serde_json::json!({})),
        ]),
        Message::user(vec![ContentBlock::tool_result("call_1", "b", false)]),
    ];
    events(&p, &r);
    let sent = t.last_request().unwrap();
    assert_eq!(sent.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        sent.body_json().unwrap()["messages"][1]["content"][0]["signature"],
        "SIG"
    );
}

#[test]
fn custom_base_url_is_honoured() {
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, MODELS));
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    let p = CopilotProvider::new(
        CopilotConfig::new("test-key").with_base_url("https://ghe.copilot.test"),
        t.clone(),
        Arc::new(ManualClock::new(0)),
    );
    events(&p, &req("gpt-4.1"));
    assert_eq!(t.requests()[0].url, "https://ghe.copilot.test/models");
    assert_eq!(
        t.last_request().unwrap().url,
        "https://ghe.copilot.test/chat/completions"
    );
}

#[test]
fn github_token_exchange_caches_uses_discovered_endpoint_and_refreshes_on_expiry() {
    let t = Arc::new(FakeTransport::new());
    let clock = Arc::new(ManualClock::new(1_000_000));
    t.push(FakeResponse::json(
        200,
        &json!({
            "token": "tid=short-lived-1",
            "expires_at": 1300,
            "endpoints": { "api": "https://api.individual.githubcopilot.com" }
        }),
    ));
    t.route("/models", FakeResponse::new(200, MODELS));
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));

    let cfg = CopilotConfig::auto("gho_fake_oauth_token");
    assert!(!format!("{cfg:?}").contains("gho_fake_oauth_token"));
    let p = CopilotProvider::new(cfg, t.clone(), clock.clone());

    assert_eq!(p.cached_token_expiry_ms(), None);
    assert!(t.requests().is_empty());
    let ev = events(&p, &req("gpt-4.1"));
    assert_eq!(text_of(&ev), "via chat");
    assert_eq!(p.cached_token_expiry_ms(), Some(1_300_000));
    let reqs = t.requests();
    assert_eq!(
        reqs[0].url,
        "https://api.github.com/copilot_internal/v2/token"
    );
    assert_eq!(
        reqs[0].header("authorization"),
        Some("token gho_fake_oauth_token")
    );
    assert_eq!(
        reqs.last().unwrap().url,
        "https://api.individual.githubcopilot.com/chat/completions"
    );
    assert_eq!(
        reqs.last().unwrap().header("authorization"),
        Some("Bearer tid=short-lived-1")
    );

    // Second call within TTL reuses cached bearer token (no extra exchange).
    events(&p, &req("gpt-4.1"));
    let exchanges = t
        .requests()
        .iter()
        .filter(|r| r.url.contains("copilot_internal/v2/token"))
        .count();
    assert_eq!(exchanges, 1);

    // Advance clock into refresh margin -> triggers a fresh exchange.
    clock.advance(250_000);
    t.push(FakeResponse::json(
        200,
        &json!({
            "token": "tid=short-lived-2",
            "expires_at": 2000,
            "endpoints": { "api": "https://api.individual.githubcopilot.com" }
        }),
    ));
    events(&p, &req("gpt-4.1"));
    let exchanges = t
        .requests()
        .iter()
        .filter(|r| r.url.contains("copilot_internal/v2/token"))
        .count();
    assert_eq!(exchanges, 2);
    assert_eq!(p.cached_token_expiry_ms(), Some(2_000_000));
    assert_eq!(
        t.last_request().unwrap().header("authorization"),
        Some("Bearer tid=short-lived-2")
    );
}

#[test]
fn a_rejected_listing_does_not_trigger_a_completion_token_refresh() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::json(200, &json!({"token":"test-bearer"})));
    t.route("/models", FakeResponse::new(401, "unauthorized"));
    let clock = Arc::new(ManualClock::new(0));
    let p = CopilotProvider::new(
        CopilotConfig::from_github_token("test-key"),
        t.clone(),
        clock.clone(),
    );
    let retry = RetryingExecutor::new(
        Arc::new(p),
        RetryPolicy::default(),
        clock.clone(),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::advancing(clock)),
        Arc::new(NullSink),
    );
    let attempts = Arc::new(Attempts::default());
    let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
    assert!(matches!(
        cancel.call_model(&retry, &req("gpt-6.1-sol"), None),
        Err(ModelError::SignInRefused { why, .. }) if why.contains("HTTP 401")
    ));
    assert_eq!(t.request_count(), 2, "one exchange and one listing");
    assert!(attempts.0.lock().unwrap().is_empty());
}

#[test]
fn a_child_keeps_call_accounting_but_not_its_parents_tool_grant() {
    let (_, _, provider) = setup();
    let attempts = Arc::new(Attempts::default());
    let turn = ouro_core::CancelToken::for_approval(|| Ok(())).with_model_calls(attempts.clone());
    let granted = turn.for_call(true);
    let child = granted.child().for_provider("synthetic");
    assert!(granted.is_granted());
    assert!(!turn.is_granted());
    assert!(!child.is_granted());
    assert!(turn.weak_turn().matches(&child));
    child
        .call_model(&provider, &req("gpt-4.1"), None)
        .and_then(ouro_core::collect_response)
        .unwrap();
    let calls = attempts.0.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].account.as_deref(), Some("synthetic"));
}

#[test]
fn a_rejected_model_route_is_not_a_provider_attempt() {
    let (wire, _, copilot) = setup();
    let anthropic = ouro_providers::AnthropicProvider::new(
        ouro_providers::AnthropicConfig::new("test-key"),
        wire.clone(),
    );
    let mut request = req("other");
    request.fallback = Some(ouro_core::ModelFallback {
        from: "original".into(),
        to: "alternate".into(),
        ..ouro_core::ModelFallback::default()
    });
    let attempts = Arc::new(Attempts::default());
    let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
    for provider in [&copilot as &dyn ModelExecutor, &anthropic] {
        assert!(matches!(
            cancel.call_model(provider, &request, None),
            Err(ModelError::UnsupportedModel(_))
        ));
    }
    assert_eq!(wire.request_count(), 0);
    assert!(attempts.0.lock().unwrap().is_empty());
}

#[test]
fn interrupted_messages_keep_each_attempts_usage_when_the_reply_continues() {
    let wire = Arc::new(FakeTransport::new());
    wire.push(FakeResponse::sse(concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"first\",\"usage\":{\"input_tokens\":7}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"One \"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\" \"},\"usage\":{\"output_tokens\":1}}\n\n",
        "data: [DONE]\n\n"
    ))).push(FakeResponse::sse(concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"second\",\"usage\":{\"input_tokens\":11}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"two\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
        "data: [DONE]\n\n"
    )));
    let provider = ouro_providers::AnthropicProvider::new(
        ouro_providers::AnthropicConfig::new("synthetic"),
        wire,
    );
    let clock = Arc::new(ManualClock::new(0));
    let retry = RetryingExecutor::new(
        Arc::new(provider),
        RetryPolicy::default(),
        clock.clone(),
        Arc::new(SeqRng::default()),
        Arc::new(RecordingSleeper::advancing(clock)),
        Arc::new(NullSink),
    );
    let attempts = Arc::new(Attempts::default());
    let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
    let reply = cancel
        .call_model(&retry, &req("claude-test"), Some("test"))
        .and_then(ouro_core::collect_response)
        .unwrap();
    assert_eq!(reply.text(), "One two");
    let calls = attempts.0.lock().unwrap();
    let counts: Vec<_> = calls
        .iter()
        .map(|call| {
            let usage = call.usage.unwrap();
            (
                call.response_id.as_deref(),
                usage.input_tokens,
                usage.output_tokens,
            )
        })
        .collect();
    assert_eq!(
        counts,
        [
            (Some("first"), Some(7), Some(1)),
            (Some("second"), Some(11), Some(2))
        ]
    );
}

#[test]
fn only_reported_token_counts_distinguish_zero_usage_from_unknown() {
    let wire = Arc::new(FakeTransport::new());
    wire.route("/models", FakeResponse::new(200, MODELS));
    let provider = CopilotProvider::new(
        CopilotConfig::new("test-key"),
        wire.clone(),
        Arc::new(ManualClock::new(0)),
    );
    for (fields, measured) in [
        (json!({}), false),
        (json!({"usage":null}), false),
        (json!({"usage":{}}), false),
        (
            json!({"usage":{"input_tokens":null,"cache_creation":{}}}),
            false,
        ),
        (json!({"usage":{"input_tokens":0,"output_tokens":0}}), true),
    ] {
        let mut refusal = fields.clone();
        refusal["stop_reason"] = json!("refusal");
        let mut failed = fields.clone();
        failed["error"] = json!({"code":"server_error"});
        let mut delta = fields.clone();
        delta["type"] = json!("message_delta");
        delta["delta"] = json!({"stop_reason":"refusal"});
        for (model, response) in [
            (
                "gpt-5",
                FakeResponse::sse(&format!(
                    "data: {{\"type\":\"response.failed\",\"response\":{failed}}}\n\n"
                )),
            ),
            ("gpt-4.1", FakeResponse::sse(&format!("data: {failed}\n\n"))),
            ("claude-sonnet-4.5", FakeResponse::json(200, &refusal)),
            (
                "claude-sonnet-4.5",
                FakeResponse::sse(&format!(
                    "data: {{\"type\":\"message_start\",\"message\":{fields}}}\n\ndata: {delta}\n\n"
                )),
            ),
        ] {
            wire.push(response);
            let attempts = Arc::new(Attempts::default());
            let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
            let error = cancel
                .call_model(&provider, &req(model), None)
                .and_then(ouro_core::collect_response)
                .unwrap_err();
            assert!(
                matches!(error, ModelError::Unavailable(_) | ModelError::Refused(_)),
                "{error:?}"
            );
            let calls = attempts.0.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].usage.is_some(), measured, "{model}: {fields}");
            if let Some(usage) = calls[0].usage {
                assert_eq!(usage.output_tokens, Some(0));
                assert_eq!(usage.total_input_tokens.or(usage.input_tokens), Some(0));
                assert_eq!(usage.cache_read_tokens, None);
            }
        }
    }
}

#[test]
fn a_chat_error_preserves_the_reporting_model_and_usage() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(
        "data: {\"id\":\"partial\",\"model\":\"served\",\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":3},\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}\n\n",
    )).push(FakeResponse::sse(concat!(
        "data: {\"id\":\"partial\",\"model\":\"served\",\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":3},\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n",
        "data: {\"usage\":{},\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}\n\n"
    )));
    let provider = ouro_providers::OpenAiCompatibleProvider::new(
        ouro_providers::OpenAiCompatConfig::openai("synthetic"),
        t,
    );
    let attempts = Arc::new(Attempts::default());
    let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
    for _ in 0..2 {
        let result = cancel
            .call_model(&provider, &req("asked"), None)
            .and_then(ouro_core::collect_response);
        assert!(matches!(result, Err(error) if error.is_outage()));
    }
    let calls = attempts.0.lock().unwrap();
    assert_eq!(calls.len(), 2);
    for call in calls.iter() {
        assert_eq!(call.response_id.as_deref(), Some("partial"));
        assert_eq!(call.actual_model.as_deref(), Some("served"));
        let usage = call.usage.unwrap();
        assert_eq!(
            (usage.total_input_tokens, usage.output_tokens),
            (Some(17), Some(3))
        );
        assert_eq!(usage.input_tokens, None);
    }
}

#[test]
fn a_plain_json_refusal_still_reports_the_answering_model_and_usage() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::json(200, &json!({
        "id":"response", "model":"served", "choices":[{"finish_reason":"content_filter"}],
        "usage":{"prompt_tokens":100,"prompt_tokens_details":{"cached_tokens":80},"completion_tokens":3}
    })));
    let provider = ouro_providers::OpenAiCompatibleProvider::new(
        ouro_providers::OpenAiCompatConfig::openai("synthetic"),
        t,
    );
    let attempts = Arc::new(Attempts::default());
    let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
    let result = provider
        .complete(&req("asked"), &cancel)
        .and_then(ouro_core::collect_response);
    assert!(matches!(result, Err(ModelError::Refused(_))));
    let calls = attempts.0.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].response_id.as_deref(), Some("response"));
    assert_eq!(calls[0].actual_model.as_deref(), Some("served"));
    let usage = calls[0].usage.unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.cache_read_tokens,
            usage.output_tokens
        ),
        (Some(20), Some(80), Some(3))
    );
}

#[test]
fn github_token_exchange_retries_once_on_401() {
    let t = Arc::new(FakeTransport::new());
    let clock = Arc::new(ManualClock::new(1_000_000));
    t.route("/models", FakeResponse::new(200, MODELS));
    // 1) Initial token exchange
    t.push(FakeResponse::json(
        200,
        &json!({ "token": "tid=stale", "expires_at": 5000 }),
    ));
    // 2) First completion rejected with 401
    t.push(FakeResponse::json(
        401,
        &json!({"message": "token expired"}),
    ));
    // 3) Re-exchange
    t.push(FakeResponse::json(
        200,
        &json!({ "token": "tid=fresh", "expires_at": 9000 }),
    ));
    // 4) Retry succeeds
    t.push(FakeResponse::sse(CHAT_SSE));

    let p = CopilotProvider::new(
        CopilotConfig::from_github_token("ghu_test_user"),
        t.clone(),
        clock,
    );
    let attempts = Arc::new(Attempts::default());
    let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
    let ev = p
        .complete(&req("gpt-4.1"), &cancel)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(text_of(&ev), "via chat");
    let calls = attempts.0.lock().unwrap();
    assert_eq!(
        calls.len(),
        2,
        "only the rejected and successful completions"
    );
    assert_ne!(calls[0].id, calls[1].id);
    assert_eq!(
        t.last_request().unwrap().header("authorization"),
        Some("Bearer tid=fresh")
    );
}

#[test]
fn gemini_4_neon_routes_to_chat_completions_with_reasoning_and_static_fallback() {
    // 1. Live /models discovery path: routes to /chat/completions and forwards reasoning_effort + vision.
    let (t, _, p) = setup();
    let info = p.route("gemini-4-neon");
    assert_eq!(info.endpoint.value, EndpointFamily::ChatCompletions);
    assert_eq!(info.endpoint.source, FieldSource::Discovered);
    assert_eq!(info.context_window.value, 1_048_576);
    assert_eq!(info.max_output_tokens.value, 65_536);
    assert!(info.vision.value);
    assert!(info.reasoning_effort.value);

    let mut r = req("gemini-4-neon");
    r.thinking = Some(ThinkingConfig {
        adaptive: false,
        budget_tokens: Some(32_768),
    });
    r.messages = vec![Message::user(vec![
        ContentBlock::text("inspect"),
        ContentBlock::Media {
            handle: "data:image/png;base64,AAAA".into(),
            mime_type: "image/png".into(),
            alt_text: None,
        },
    ])];
    let ev = events(&p, &r);
    assert_eq!(text_of(&ev), "via chat");
    let sent = t.last_request().unwrap();
    assert!(sent.url.ends_with("/chat/completions"));
    assert_eq!(sent.header("copilot-vision-request"), Some("true"));
    assert_eq!(sent.body_json().unwrap()["model"], "gemini-4-neon");
    assert_eq!(sent.body_json().unwrap()["reasoning_effort"], "high");

    // 2. Static fallback path (e.g., /models unavailable): still resolves 1M context, 65536 max_output,
    //    vision, reasoning_effort, and /chat/completions routing cleanly.
    let t_down = Arc::new(FakeTransport::new());
    t_down.route("/models", FakeResponse::new(503, "down"));
    t_down.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    let p_down = CopilotProvider::new(
        CopilotConfig::new("test-key"),
        t_down.clone(),
        Arc::new(ManualClock::new(0)),
    );
    let fallback_info = p_down.route("gemini-4-neon");
    assert_eq!(
        fallback_info.endpoint.value,
        EndpointFamily::ChatCompletions
    );
    assert_eq!(fallback_info.endpoint.source, FieldSource::StaticFallback);
    assert_eq!(fallback_info.context_window.value, 1_048_576);
    assert_eq!(fallback_info.max_output_tokens.value, 65_536);
    assert!(fallback_info.vision.value);
    assert!(fallback_info.reasoning_effort.value);

    let mut r2 = req("gemini-4-neon");
    r2.thinking = Some(ThinkingConfig {
        adaptive: true,
        budget_tokens: None,
    });
    let ev2 = events(&p_down, &r2);
    assert_eq!(text_of(&ev2), "via chat");
    assert_eq!(
        t_down.last_request().unwrap().body_json().unwrap()["reasoning_effort"],
        "medium"
    );
}

#[test]
fn json_credential_direct_ghe_uses_bearer_without_token_exchange_for_gemini_4_neon() {
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, MODELS));
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));

    let raw = json!({
        "token": "gho_ghe_direct_oauth_token_12345",
        "base_url": "https://copilot-api.example.ghe.com/"
    })
    .to_string();
    let cfg = CopilotConfig::from_credential_str(&raw).unwrap();
    assert_eq!(cfg.base_url, "https://copilot-api.example.ghe.com");
    assert_eq!(cfg.integration_id, "copilot-developer-cli");
    assert!(!format!("{cfg:?}").contains("gho_ghe_direct_oauth_token_12345"));

    let p = CopilotProvider::new(cfg, t.clone(), Arc::new(ManualClock::new(0)));
    let ev = events(&p, &req("gemini-4-neon"));
    assert_eq!(text_of(&ev), "via chat");

    let reqs = t.requests();
    assert_eq!(reqs.len(), 2, "only /models and /chat/completions");
    assert!(
        reqs.iter()
            .all(|r| !r.url.contains("copilot_internal/v2/token")),
        "direct GHE auth must never call api.github.com token exchange: {reqs:?}"
    );
    assert_eq!(reqs[0].url, "https://copilot-api.example.ghe.com/models");
    assert_eq!(
        reqs[0].header("authorization"),
        Some("Bearer gho_ghe_direct_oauth_token_12345")
    );
    assert_eq!(
        reqs[0].header("copilot-integration-id"),
        Some("copilot-developer-cli")
    );
    assert_eq!(
        reqs[1].url,
        "https://copilot-api.example.ghe.com/chat/completions"
    );
    assert_eq!(
        reqs[1].header("authorization"),
        Some("Bearer gho_ghe_direct_oauth_token_12345")
    );
    assert_eq!(
        reqs[1].header("copilot-integration-id"),
        Some("copilot-developer-cli")
    );
    assert_eq!(reqs[1].body_json().unwrap()["model"], "gemini-4-neon");

    // Also verify camelCase keys (`githubToken`, `baseUrl`, `integration_id`) and CopilotConfig::direct.
    let camel = json!({
        "githubToken": "ghu_enterprise_token_98765",
        "baseUrl": "https://api.enterprise.githubcopilot.com",
        "integration_id": "custom-cli"
    })
    .to_string();
    let camel_cfg = CopilotConfig::from_credential_str(&camel).unwrap();
    assert_eq!(
        camel_cfg.base_url,
        "https://api.enterprise.githubcopilot.com"
    );
    assert_eq!(camel_cfg.integration_id, "custom-cli");
    assert_eq!(camel_cfg.credential_token(), "ghu_enterprise_token_98765");

    let direct_cfg =
        CopilotConfig::direct("gho_direct_helper", "https://copilot-api.example.ghe.com");
    assert_eq!(direct_cfg.integration_id, "copilot-developer-cli");
    assert_eq!(direct_cfg.base_url, "https://copilot-api.example.ghe.com");
}

#[test]
fn from_credential_str_rejects_non_https_non_loopback_base_urls_fail_closed() {
    let secret = "gho_must_not_leak_in_errors_999";
    let bad_urls = [
        "http://copilot-api.example.ghe.com",
        "http://api.enterprise.githubcopilot.com",
        "http://10.0.0.5:8080",
        "http://169.254.169.254",
        "http://127.0.0.1@evil.example",
        "http://localhost@evil.example",
        "http://[::1]@evil.example",
        "http://[::1]evil.example",
        "http://localhost.evil.example",
        "https://user:pass@copilot-api.example.ghe.com",
        "https://copilot-api.example.ghe.com?foo=bar",
        "https://copilot-api.example.ghe.com#frag",
        "ftp://copilot-api.example.ghe.com",
        "copilot-api.example.ghe.com",
        "https://",
        "https:///chat",
        "http://127.0.0.1:0",
        "http://127.0.0.1:notaport",
        "https://copilot-api.example.ghe.com\r\nX-Injected: 1",
    ];
    for url in bad_urls {
        let raw = json!({"token": secret, "base_url": url}).to_string();
        let err = CopilotConfig::from_credential_str(&raw)
            .expect_err(&format!("expected rejection for base_url `{url}`"));
        assert!(matches!(err, ModelError::Invalid(_)), "{url}: {err:?}");
        assert!(
            !err.to_string().contains(secret),
            "error must not leak token for `{url}`: {err}"
        );
    }

    // Missing token / empty / malformed JSON also fail closed.
    for bad_raw in [
        "",
        "   ",
        "{not-json",
        r#"{"base_url":"https://copilot-api.example.ghe.com"}"#,
        r#"{"token":"","base_url":"https://copilot-api.example.ghe.com"}"#,
        r#"{"token":"gho_ok","base_url":""}"#,
        r#"{"token":"gho_ok","integration_id":""}"#,
    ] {
        assert!(
            CopilotConfig::from_credential_str(bad_raw).is_err(),
            "expected error for `{bad_raw}`"
        );
    }

    // Loopback HTTP and remote HTTPS are allowed.
    for ok_url in [
        "https://copilot-api.example.ghe.com",
        "https://api.individual.githubcopilot.com:443",
        "http://127.0.0.1:8080",
        "http://localhost:8080",
        "http://[::1]:8080",
    ] {
        let raw = json!({"token": secret, "base_url": ok_url}).to_string();
        assert!(
            CopilotConfig::from_credential_str(&raw).is_ok(),
            "expected `{ok_url}` to be accepted"
        );
    }
}

#[test]
fn plain_github_token_falls_back_to_direct_bearer_when_exchange_returns_401_or_403() {
    // 1. Exchange returns 401 -> falls back to direct Bearer, succeeds, and caches direct mode.
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, MODELS));
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    t.push(FakeResponse::json(
        401,
        &json!({"message": "Bad credentials"}),
    ));

    let cfg = CopilotConfig::from_credential_str("gho_cli_direct_token").unwrap();
    let p = CopilotProvider::new(cfg, t.clone(), Arc::new(ManualClock::new(1_000)));

    let ev = events(&p, &req("gemini-4-neon"));
    assert_eq!(text_of(&ev), "via chat");

    let reqs = t.requests();
    assert_eq!(
        reqs[0].url,
        "https://api.github.com/copilot_internal/v2/token"
    );
    assert_eq!(reqs[1].url, "https://api.githubcopilot.com/models");
    assert_eq!(
        reqs[1].header("authorization"),
        Some("Bearer gho_cli_direct_token")
    );
    assert_eq!(
        reqs[1].header("copilot-integration-id"),
        Some("copilot-developer-cli")
    );
    assert_eq!(
        reqs[2].url,
        "https://api.githubcopilot.com/chat/completions"
    );
    assert_eq!(
        reqs[2].header("authorization"),
        Some("Bearer gho_cli_direct_token")
    );

    // Subsequent call uses cached direct mode without re-hitting /copilot_internal/v2/token.
    events(&p, &req("gemini-4-neon"));
    let exchanges = t
        .requests()
        .iter()
        .filter(|r| r.url.contains("copilot_internal/v2/token"))
        .count();
    assert_eq!(exchanges, 1);

    // 2. Exchange returns 403 AND direct Bearer also returns 401 -> clean error, no retry loop.
    let t2 = Arc::new(FakeTransport::new());
    t2.route("/models", FakeResponse::new(401, "unauthorized"));
    t2.push(FakeResponse::json(403, &json!({"message": "Forbidden"})));
    t2.push(FakeResponse::json(
        401,
        &json!({"message": "Invalid token"}),
    ));
    let p2 = CopilotProvider::new(
        CopilotConfig::auto("gho_bad_token"),
        t2.clone(),
        Arc::new(ManualClock::new(1_000)),
    );
    let err = fail(&p2, &req("gemini-4-neon"));
    assert!(matches!(err, ModelError::SignInRefused { ref why, .. } if why.contains("HTTP 401")));
    let exchanges2 = t2
        .requests()
        .iter()
        .filter(|r| r.url.contains("copilot_internal/v2/token"))
        .count();
    assert_eq!(
        exchanges2, 1,
        "must not retry exchange after direct fallback fails"
    );
}

/// GitHub answers 404 for a token kind it doesn't exchange, such as a fine-grained one.
#[test]
fn a_token_github_does_not_exchange_is_used_as_it_is() {
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, MODELS));
    t.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    t.push(FakeResponse::json(404, &json!({"message": "Not Found"})));
    let cfg = CopilotConfig::from_credential_str("github_pat_made_up").unwrap();
    let p = CopilotProvider::new(cfg, t.clone(), Arc::new(ManualClock::new(1_000)));
    for _ in 0..2 {
        assert_eq!(text_of(&events(&p, &req("gemini-4-neon"))), "via chat");
    }
    let reqs = t.requests();
    let sent = |path: &str| reqs.iter().filter(|r| r.url.contains(path)).count();
    assert_eq!(sent("copilot_internal/v2/token"), 1);
    for r in &reqs[1..] {
        assert_eq!(r.header("authorization"), Some("Bearer github_pat_made_up"));
    }

    // A search remembers it too.
    let t = Arc::new(FakeTransport::new());
    t.route(
        "/responses",
        FakeResponse::json(200, &json!({"output": []})),
    );
    t.push(FakeResponse::json(404, &json!({"message": "Not Found"})));
    let cfg = CopilotConfig::auto("github_pat_made_up");
    let p = CopilotProvider::new(cfg, t.clone(), Arc::new(ManualClock::new(1_000)));
    let attempts = Arc::new(Attempts::default());
    let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
    for _ in 0..2 {
        p.web_search_in_turn("made up", 3, &cancel, "search")
            .unwrap();
    }
    assert_eq!(t.requests().len(), 3, "one exchange, two searches");
    assert_eq!(
        attempts.0.lock().unwrap().len(),
        2,
        "only the searches count"
    );

    // A 404 from the model call is still about the model.
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, MODELS));
    t.push(FakeResponse::json(404, &json!({"message": "Not Found"})));
    t.push(FakeResponse::json(404, &json!({"message": "Not Found"})));
    let cfg = CopilotConfig::auto("github_pat_made_up");
    let p = CopilotProvider::new(cfg, t, Arc::new(ManualClock::new(1_000)));
    let err = fail(&p, &req("gemini-4-neon")).to_string();
    assert_eq!(err, "invalid request or response: HTTP 404: Not Found");
}

#[test]
fn a_failed_exchange_names_the_exchange_and_asks_no_model() {
    let policy = r#"{"error":{"code":"content_policy_violation","message":"no"}}"#;
    for (answer, retried, asked_wait, says) in [
        (FakeResponse::new(503, "down"), true, None, "HTTP 503: down"),
        (
            FakeResponse::new(429, "busy").with_header("retry-after", "7"),
            true,
            Some(7_000),
            "GitHub is limiting requests",
        ),
        (
            FakeResponse::new(403, "secondary rate limit"),
            true,
            None,
            "GitHub is limiting requests",
        ),
        (
            FakeResponse::new(403, policy),
            false,
            None,
            "refused by a policy",
        ),
        // The status counts, not one that the answer quotes.
        (
            FakeResponse::new(409, "saw HTTP 403"),
            false,
            None,
            "HTTP 409",
        ),
        (FakeResponse::new(200, "{}"), false, None, "no `token`"),
    ] {
        let t = Arc::new(FakeTransport::new());
        t.push(answer);
        let cfg = CopilotConfig::auto("github_pat_made_up");
        let p = CopilotProvider::new(cfg, t.clone(), Arc::new(ManualClock::new(1_000)));
        let err = fail(&p, &req("gemini-4-neon"));
        let text = err.to_string();
        assert!(text.contains("Copilot token exchange failed: "), "{text}");
        assert!(text.contains(says) && !text.contains("made_up"), "{text}");
        assert_eq!(err.is_outage(), retried, "{text}");
        assert!(!matches!(err, ModelError::InvalidRequest(_)), "{text}");
        let wait = ouro_providers::wire::retry_after_hint_ms(&err);
        assert_eq!(wait, asked_wait, "{text}");
        assert_eq!(t.requests().len(), 1, "{text}");
    }
}

#[test]
fn copilot_clamps_max_tokens_and_negotiates_discovered_effort_across_routes() {
    let (t, _, p) = setup();

    // 1. gemini-4-neon supports ["low","medium","high","xhigh"] and max_output_tokens 65536.
    let mut r_neon = req("gemini-4-neon");
    r_neon.effort = Some(Effort::Max);
    r_neon.max_tokens = Some(100_000);
    events(&p, &r_neon);
    let b = t.last_request().unwrap().body_json().unwrap();
    assert_eq!(b["reasoning_effort"], "xhigh");
    assert_eq!(b["max_tokens"], json!(65_536));

    // 2. gpt-5 on /responses supports ["low","medium","high"] -> Xhigh negotiates cleanly to "high".
    let mut r_gpt5 = req("gpt-5");
    r_gpt5.effort = Some(Effort::Xhigh);
    r_gpt5.max_tokens = Some(200_000);
    events(&p, &r_gpt5);
    let b = t.last_request().unwrap().body_json().unwrap();
    assert_eq!(b["reasoning"], json!({"effort": "high"}));
    assert_eq!(b["max_output_tokens"], json!(128_000));

    // 3. gpt-4.1 does not support reasoning_effort -> effort ignored gracefully.
    let mut r_41 = req("gpt-4.1");
    r_41.effort = Some(Effort::High);
    events(&p, &r_41);
    let b = t.last_request().unwrap().body_json().unwrap();
    assert!(b.get("reasoning_effort").is_none());

    // 4. grok-code-fast-1 advertises max_output_tokens 10000 -> asked for by default.
    events(&p, &req("grok-code-fast-1"));
    let b = t.last_request().unwrap().body_json().unwrap();
    assert_eq!(b["max_tokens"], json!(10_000));

    // 5. claude-sonnet-4.5 on /v1/messages clamps oversized max_tokens to discovered 64000 and
    //    sends output_config.effort when supported.
    let mut r_claude = req("claude-sonnet-4.5");
    r_claude.max_tokens = Some(100_000);
    r_claude.effort = Some(Effort::High);
    events(&p, &r_claude);
    let b = t.last_request().unwrap().body_json().unwrap();
    assert_eq!(b["max_tokens"], json!(64_000));
    assert_eq!(b["output_config"], json!({"effort": "high"}));
}

#[test]
fn tool_result_media_sets_vision_header_and_routes_across_all_three_families() {
    let (t, _, p) = setup();
    let make_req = |model: &str| {
        let mut r = req(model);
        r.messages = vec![
            Message::user_text("check screenshot"),
            Message::assistant(vec![ContentBlock::tool_use(
                "v1",
                "view_image",
                json!({"path": "shot.png"}),
            )]),
            Message::user(vec![ContentBlock::tool_result_with_media(
                "v1",
                "Loaded shot.png",
                false,
                vec![ContentBlock::media(
                    "data:image/png;base64,iVBORw0KGgo=",
                    "image/png",
                    Some("shot.png".into()),
                )],
            )]),
        ];
        r
    };

    // 1. Messages route (Claude): tool_result content array with image block + vision header.
    events(&p, &make_req("claude-sonnet-4.5"));
    let r_msg = t.last_request().unwrap();
    assert!(r_msg.url.ends_with("/v1/messages"));
    assert_eq!(r_msg.header("copilot-vision-request"), Some("true"));
    assert_eq!(
        r_msg.body_json().unwrap()["messages"][2]["content"][0]["content"][1]["type"],
        "image"
    );

    // 2. Chat Completions route (GPT-4.1): role:"tool" string + trailing role:"user" image_url + vision header.
    events(&p, &make_req("gpt-4.1"));
    let r_chat = t.last_request().unwrap();
    assert!(r_chat.url.ends_with("/chat/completions"));
    assert_eq!(r_chat.header("copilot-vision-request"), Some("true"));
    let chat_msgs = &r_chat.body_json().unwrap()["messages"];
    assert_eq!(chat_msgs[2]["role"], "tool");
    assert_eq!(chat_msgs[2]["content"], "Loaded shot.png");
    assert_eq!(chat_msgs[3]["role"], "user");
    assert_eq!(
        chat_msgs[3]["content"][1]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );

    // 3. Responses route (GPT-5): function_call_output string + trailing user message input_image + vision header.
    events(&p, &make_req("gpt-5"));
    let r_resp = t.last_request().unwrap();
    assert!(r_resp.url.ends_with("/responses"));
    assert_eq!(r_resp.header("copilot-vision-request"), Some("true"));
    let resp_input = &r_resp.body_json().unwrap()["input"];
    assert_eq!(resp_input[2]["type"], "function_call_output");
    assert_eq!(resp_input[2]["output"], "Loaded shot.png");
    assert_eq!(resp_input[3]["role"], "user");
    assert_eq!(
        resp_input[3]["content"][1]["image_url"],
        "data:image/png;base64,iVBORw0KGgo="
    );

    // 4. Discovered vision:false model refuses tool-result images before hitting the network.
    let before = t.request_count();
    let err = fail(&p, &make_req("grok-code-fast-1"));
    assert!(
        matches!(err, ModelError::InvalidRequest(ref m) if m.contains("does not support image input"))
    );
    assert_eq!(t.request_count(), before);
}

#[test]
fn model_catalog_signs_in_first_and_lists_the_accounts_own_endpoint() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::json(
        200,
        &json!({
            "token": "tid=short-lived-1",
            "expires_at": 9_999_999_999u64,
            "endpoints": { "api": "https://copilot-api.ghe.test" }
        }),
    ));
    t.route(
        "/models",
        FakeResponse::json(
            200,
            &json!({"data":[{"id":"gpt-5"},{"id":"claude-sonnet-4.5"}]}),
        ),
    );
    let ctx = BuildContext {
        transport: t.clone(),
        clock: Arc::new(ManualClock::new(1_000)),
        sink: Arc::new(NullSink),
    };
    let settings = ProviderSettings::Copilot(CopilotConfig::from_github_token("ghu_test_user"));
    let (url, ids) = model_catalog(settings, &ctx).unwrap().offered().unwrap();
    assert_eq!(url, "https://copilot-api.ghe.test/models");
    assert_eq!(ids, ["claude-sonnet-4.5", "gpt-5"]);
    assert_eq!(
        t.last_request().unwrap().header("authorization"),
        Some("Bearer tid=short-lived-1")
    );

    // A sign-in the network refuses is an error, never an empty listing.
    let down = Arc::new(FakeTransport::new());
    down.push(FakeResponse::new(503, "down"));
    let ctx = BuildContext {
        transport: down,
        ..ctx
    };
    let settings = ProviderSettings::Copilot(CopilotConfig::from_github_token("ghu_test_user"));
    assert!(model_catalog(settings, &ctx).is_err());
}

fn search_provider() -> (Arc<FakeTransport>, CopilotProvider) {
    let t = Arc::new(FakeTransport::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock);
    (t, p)
}

fn search_body(text: &str) -> serde_json::Value {
    json!({"output": [
        {"type": "web_search_call", "action": {"query": "q", "sources": [
            {"type": "url", "url": "https://a.example/1"},
            {"type": "url", "url": "javascript:alert(1)"},
            {"type": "url", "url": "https://b.example/2"}
        ]}},
        {"type": "message", "content": [{"type": "output_text", "text": text}]}
    ]})
}

#[test]
fn web_search_posts_the_hosted_tool_and_parses_the_model_json() {
    let (t, p) = search_provider();
    t.push(FakeResponse::json(
        200,
        &search_body(
            "```json\n[{\"title\":\"Rust\",\"url\":\"https://rust-lang.org/\",\"snippet\":\"A language\"},{\"title\":\"\",\"url\":\"https://docs.rs/\"},{\"url\":\"ftp://x\"}]\n```",
        ),
    ));
    let hits = p.web_search("rust site:rust-lang.org", 5).unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].title, "Rust");
    assert_eq!(hits[0].snippet, "A language");
    assert_eq!(hits[1].title, "https://docs.rs/");
    let req = t.last_request().unwrap();
    assert_eq!(req.url, "https://api.githubcopilot.com/responses");
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer test-key")
    );
    assert!(
        req.headers
            .iter()
            .any(|(k, _)| k == "copilot-integration-id")
    );
    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["model"], ouro_providers::COPILOT_SEARCH_MODELS[0]);
    assert_eq!(body["tools"], json!([{"type": "web_search"}]));
    assert_eq!(body["include"], json!(["web_search_call.action.sources"]));
    assert_eq!(body["input"], "rust site:rust-lang.org");
    assert_eq!(body["stream"], false);
    assert_eq!(body["store"], false);
}

#[test]
fn web_search_falls_back_to_sources_when_the_reply_is_not_json() {
    let (t, p) = search_provider();
    t.push(FakeResponse::json(
        200,
        &search_body("Sorry, here you go: none"),
    ));
    let hits = p.web_search("q", 1).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].url, "https://a.example/1");
    assert_eq!(hits[0].title, "https://a.example/1");
    assert_eq!(hits[0].snippet, "");
    // An empty JSON array also falls back to the sources.
    let hits = ouro_providers::parse_copilot_search(&search_body("[]"), 5);
    assert_eq!(hits.len(), 2);
    assert!(ouro_providers::parse_copilot_search(&json!({}), 5).is_empty());
}

#[test]
fn web_search_moves_to_the_next_model_when_one_is_retired() {
    let (t, p) = search_provider();
    t.push(FakeResponse::json(
        400,
        &json!({"error": {"code": "model_deprecated", "message": "gpt-5.4-nano is deprecated"}}),
    ));
    t.push(FakeResponse::json(
        400,
        &json!({"error": {"code": "model_not_supported", "message": "The requested model is not supported"}}),
    ));
    let mut answer =
        search_body("[{\"title\":\"T\",\"url\":\"https://t.example/\",\"snippet\":\"s\"}]");
    answer["model"] = json!("served");
    answer["usage"] = json!({"input_tokens":100,"output_tokens":8});
    t.push(FakeResponse::json(200, &answer));
    let attempts = Arc::new(Attempts::default());
    let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
    let hits = p.web_search_in_turn("q", 5, &cancel, "second").unwrap();
    let calls = attempts.0.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[2].requested_model.as_deref(),
        Some(calls[0].model.as_str())
    );
    assert_eq!(calls[2].account.as_deref(), Some("second"));
    assert_eq!(calls[2].actual_model.as_deref(), Some("served"));
    assert_eq!(calls[2].usage.unwrap().total_input_tokens, Some(100));
    assert_eq!(hits[0].url, "https://t.example/");
    let models: Vec<String> = t
        .requests()
        .iter()
        .map(|r| {
            serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["model"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(models, ouro_providers::COPILOT_SEARCH_MODELS.to_vec());

    // Every model retired -> one error naming them all.
    let (t, p) = search_provider();
    for _ in 0..3 {
        t.push(FakeResponse::json(
            400,
            &json!({"error": {"code": "model_deprecated"}}),
        ));
    }
    let err = p.web_search("q", 5).unwrap_err();
    assert!(matches!(err, ModelError::UnsupportedModel(_)), "{err:?}");
    assert!(err.to_string().contains("gpt-6-luna"), "{err}");

    // Other errors stop at once.
    let (t, p) = search_provider();
    t.push(FakeResponse::json(
        401,
        &json!({"error": {"message": "bad token"}}),
    ));
    let err = p.web_search("q", 5).unwrap_err();
    assert!(matches!(err, ModelError::SignInRefused { .. }), "{err:?}");
    assert_eq!(t.request_count(), 1);

    let (t, p) = search_provider();
    t.push(FakeResponse::new(200, "not json"));
    let err = p.web_search("q", 5).unwrap_err();
    assert!(err.to_string().contains("invalid JSON"), "{err}");
}

#[test]
fn cancelled_search_stops_before_setup_dispatch_refresh_or_fallback() {
    struct CancelAt {
        wire: FakeTransport,
        cancel: ouro_core::CancelToken,
        after: usize,
    }

    impl HttpTransport for CancelAt {
        fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
            let response = self.wire.send(req);
            if self.wire.request_count() == self.after {
                self.cancel.cancel();
            }
            response
        }
    }

    for (after, retired) in [(0, false), (1, false), (2, false), (2, true), (3, false)] {
        let attempts = Arc::new(Attempts::default());
        let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
        let transport = Arc::new(CancelAt {
            wire: FakeTransport::new(),
            cancel: cancel.clone(),
            after,
        });
        let exchange = || FakeResponse::json(200, &json!({"token":"test", "expires_at":9000}));
        transport.wire.push(exchange());
        transport.wire.push(if retired {
            FakeResponse::json(400, &json!({"error":{"code":"model_deprecated"}}))
        } else {
            FakeResponse::new(401, "token expired")
        });
        transport.wire.push(exchange());
        let p = CopilotProvider::new(
            CopilotConfig::from_github_token("test-key"),
            transport.clone(),
            Arc::new(ManualClock::new(1_000)),
        );
        if after == 0 {
            cancel.cancel();
        }
        let result = p.web_search_in_turn("q", 5, &cancel, "search");
        assert!(matches!(result, Err(ModelError::Cancelled)));
        assert_eq!(transport.wire.request_count(), after);
        assert_eq!(attempts.0.lock().unwrap().len(), usize::from(after >= 2));
    }
}

#[test]
fn web_search_re_exchanges_a_refused_github_token_once() {
    let t = Arc::new(FakeTransport::new());
    let clock = Arc::new(ManualClock::new(1_000_000));
    t.push(FakeResponse::json(
        200,
        &json!({ "token": "tid=stale", "expires_at": 5000 }),
    ));
    t.push(FakeResponse::json(
        401,
        &json!({"message": "token expired"}),
    ));
    t.push(FakeResponse::json(
        200,
        &json!({ "token": "tid=fresh", "expires_at": 9000 }),
    ));
    t.push(FakeResponse::json(
        200,
        &search_body("[{\"title\":\"T\",\"url\":\"https://t.example/\",\"snippet\":\"\"}]"),
    ));
    let p = CopilotProvider::new(
        CopilotConfig::from_github_token("ghu_test_user"),
        t.clone(),
        clock,
    );
    let attempts = Arc::new(Attempts::default());
    let cancel = ouro_core::CancelToken::new().with_model_calls(attempts.clone());
    let hits = p.web_search_in_turn("q", 5, &cancel, "search").unwrap();
    assert_eq!(hits.len(), 1);
    let calls = attempts.0.lock().unwrap();
    assert_eq!(calls.len(), 2, "the refused search and its retry");
    assert_ne!(calls[0].id, calls[1].id);
    assert_eq!(
        t.last_request().unwrap().header("authorization"),
        Some("Bearer tid=fresh")
    );
}

/// What `set_effort` tells the agent has to be what its next request carries.
#[test]
fn the_effort_an_agent_is_told_is_the_one_sent() {
    use ouro_providers::catalog::{NoEffort, effort_taken};
    let (chat, claude) = ("/chat/completions", "/v1/messages");
    let listed = json!({"data":[
        {"id":"told-tiers","supported_endpoints":[chat],
         "capabilities":{"supports":{"reasoning_effort":["low","medium","high"]}}},
        {"id":"told-tall","supported_endpoints":[chat],
         "capabilities":{"supports":{"reasoning_effort":["medium","high"]}}},
        {"id":"told-none","supported_endpoints":[chat],
         "capabilities":{"supports":{"reasoning_effort":[]}}},
        {"id":"told-silent","supported_endpoints":[chat]},
        {"id":"claude-opus-4.6","supported_endpoints":[claude]}
    ]});
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::json(200, &listed));
    t.route(chat, FakeResponse::sse(CHAT_SSE));
    t.route(claude, FakeResponse::sse(MSG_SSE));
    let clock = Arc::new(ManualClock::new(0));
    let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock);
    let models = [
        "told-tiers",
        "told-tall",
        "told-none",
        "told-silent",
        "told-unlisted",
        "claude-opus-4.6",
    ];
    for model in models {
        for asked in [Effort::Low, Effort::Medium, Effort::Xhigh, Effort::Max] {
            let mut r = req(model);
            r.effort = Some(asked);
            events(&p, &r);
            let body = t.last_request().unwrap().body_json().unwrap();
            let sent = body
                .get("reasoning_effort")
                .or(body.pointer("/output_config/effort"))
                .and_then(|level| level.as_str().map(str::to_string));
            for provider in ["github-copilot", "copilot"] {
                let told = effort_taken(provider, model, asked);
                assert_eq!(told.ok(), sent, "{model} at {asked:?}");
            }
        }
    }
    assert_eq!(
        effort_taken("copilot", "told-tall", Effort::Low),
        Err(NoEffort::NoneSoLow(vec!["medium".into(), "high".into()]))
    );
    for model in ["told-none", "told-silent", "told-unlisted"] {
        assert_eq!(
            effort_taken("copilot", model, Effort::High),
            Err(NoEffort::NoSetting)
        );
    }
    // Copilot's levels for a model are not another provider's.
    let codex = effort_taken("openai-codex", "told-tiers", Effort::Max);
    assert_eq!(codex.as_deref(), Ok("xhigh"));
}

/// Its first `/models` says nothing until its test lets it.
struct StuckListing {
    fake: FakeTransport,
    stuck: AtomicBool,
    asked: mpsc::Sender<()>,
    let_go: Mutex<mpsc::Receiver<()>>,
    /// What that one comes to then.
    late: FakeTransport,
}

impl HttpTransport for StuckListing {
    fn send(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        if request.url.ends_with("/models") && self.stuck.swap(false, Ordering::SeqCst) {
            self.asked.send(()).unwrap();
            let _ = self.let_go.lock().unwrap().recv();
            return self.late.send(request);
        }
        self.fake.send(request)
    }
}

#[test]
fn a_stuck_listing_holds_up_neither_a_chats_second_request_nor_the_next_one() {
    for (expired, late_lists) in [(false, false), (false, true), (true, false)] {
        let (asked, listing_asked) = mpsc::channel();
        let late = FakeTransport::new();
        if late_lists {
            late.route("/models", FakeResponse::json(200, &json!({"data":[]})));
        }
        let (release, let_go) = mpsc::channel();
        let fake = FakeTransport::new();
        fake.route("/models", FakeResponse::new(200, MODELS));
        fake.route("/responses", FakeResponse::sse(RESP_SSE));
        let t = Arc::new(StuckListing {
            fake,
            stuck: AtomicBool::new(!expired),
            asked,
            let_go: Mutex::new(let_go),
            late,
        });
        let clock = Arc::new(ManualClock::new(1_000));
        let copilot = Arc::new(CopilotProvider::new(
            CopilotConfig::new("test-key"),
            t.clone(),
            clock.clone(),
        ));
        if expired {
            copilot.catalog().refresh().unwrap();
            clock.advance(DEFAULT_TTL_MS);
            t.stuck.store(true, Ordering::SeqCst);
        }
        let executor = RetryingExecutor::new(
            copilot.clone(),
            RetryPolicy::default(),
            clock.clone(),
            Arc::new(SeqRng::default()),
            Arc::new(RecordingSleeper::new()),
            Arc::new(NullSink),
        );
        let (answer, answered) = mpsc::channel();
        std::thread::spawn(move || {
            let mut request = req("gpt-5");
            request.silent_chat = Some("synthetic-chat".into());
            let _ = answer.send(text_of(&events(&executor, &request)));
        });
        let watchdog = Duration::from_secs(5);
        listing_asked.recv_timeout(watchdog).unwrap();
        let reads = || {
            let asked = t.fake.requests();
            asked.iter().filter(|r| r.url.ends_with("/models")).count()
        };
        let before = reads();
        clock.advance(29_000);
        assert!(answered.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(reads(), before);
        clock.advance(1_000);
        assert_eq!(answered.recv_timeout(watchdog).unwrap(), "via responses");
        assert_eq!(
            text_of(&events(copilot.as_ref(), &req("gpt-5"))),
            "via responses"
        );
        // The last listing still says where the model is, so nobody reads another beside the stuck one.
        assert_eq!(reads(), before + usize::from(!expired));

        // What the stuck one comes to at last takes nothing from the newest listing.
        release.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(copilot.catalog().status().last_error.is_some(), expired);
        assert_eq!(
            copilot.route("gpt-5").endpoint.source,
            FieldSource::Discovered
        );
    }
}

/// Whichever request the listing holds up, and whether it was read before or not.
#[test]
fn a_request_beside_another_reads_no_listing_for_a_route_that_is_known() {
    for (model, read_before) in [("gpt-5", true), ("gpt-5-codex", false)] {
        let (t, clock, copilot) = setup();
        if read_before {
            copilot.catalog().refresh().unwrap();
            clock.advance(DEFAULT_TTL_MS);
        }
        let before = t.requests().len();
        let mut request = req(model);
        request.beside_another = true;
        assert_eq!(text_of(&events(&copilot, &request)), "via responses");
        assert_eq!(t.requests().len(), before + 1);
    }
}

#[test]
fn a_listing_somebody_is_reading_is_waited_for_and_used() {
    let (asked, listing_asked) = mpsc::channel();
    let (release, let_go) = mpsc::channel();
    let (fake, late) = (FakeTransport::new(), FakeTransport::new());
    fake.route("/models", FakeResponse::new(200, MODELS));
    fake.route("/responses", FakeResponse::sse(RESP_SSE));
    fake.route("/chat/completions", FakeResponse::sse(CHAT_SSE));
    let moved = json!({"data":[{"id":"gpt-5","supported_endpoints":["/chat/completions"]}]});
    late.route("/models", FakeResponse::json(200, &moved));
    let t = Arc::new(StuckListing {
        fake,
        stuck: AtomicBool::new(false),
        asked,
        let_go: Mutex::new(let_go),
        late,
    });
    let clock = Arc::new(ManualClock::new(1_000));
    let copilot = Arc::new(CopilotProvider::new(
        CopilotConfig::new("test-key"),
        t.clone(),
        clock.clone(),
    ));
    copilot.catalog().refresh().unwrap();
    clock.advance(DEFAULT_TTL_MS);
    t.stuck.store(true, Ordering::SeqCst);
    let (answer, answered) = mpsc::channel();
    let ask = || {
        let (copilot, answer) = (Arc::clone(&copilot), answer.clone());
        std::thread::spawn(move || {
            let _ = answer.send(text_of(&events(copilot.as_ref(), &req("gpt-5"))));
        });
    };
    let watchdog = Duration::from_secs(5);
    ask();
    listing_asked.recv_timeout(watchdog).unwrap();
    ask();
    assert!(answered.recv_timeout(Duration::from_millis(100)).is_err());
    release.send(()).unwrap();
    for _ in 0..2 {
        assert_eq!(answered.recv_timeout(watchdog).unwrap(), "via chat");
    }
}
