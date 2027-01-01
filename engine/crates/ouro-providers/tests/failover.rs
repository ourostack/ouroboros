use crate::common::*;
use ouro_core::exec::{
    Alive, CancelToken, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason,
};
use ouro_core::telemetry::{Level, MemorySink};
use ouro_providers::{
    AnthropicConfig, AnthropicProvider, CopilotConfig, CopilotProvider, FailoverChain,
    FailoverEntry, FakeResponse, FakeTransport, OpenAiCompatConfig, OpenAiCompatibleProvider,
    map_http_error,
};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

type Outcome = Result<Vec<Result<ModelEvent, ModelError>>, ModelError>;

/// Executor that replays scripted outcomes and records the model each call asked for.
struct Scripted {
    outcomes: Mutex<VecDeque<Outcome>>,
    models: Mutex<Vec<String>>,
}

impl Scripted {
    fn new(outcomes: Vec<Outcome>) -> Arc<Self> {
        Arc::new(Self {
            outcomes: Mutex::new(outcomes.into()),
            models: Mutex::new(Vec::new()),
        })
    }

    fn ok(text: &str) -> Outcome {
        Ok(vec![
            Ok(ModelEvent::TextDelta(text.into())),
            Ok(ModelEvent::Stop(StopReason::EndTurn)),
        ])
    }

    fn calls(&self) -> usize {
        self.models.lock().unwrap().len()
    }
}

impl ModelExecutor for Scripted {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.models.lock().unwrap().push(request.model.clone());
        let next = self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(ModelError::Unavailable("script exhausted".into())));
        next.map(|events| Box::new(events.into_iter()) as ModelStream)
    }
}

fn chain(entries: Vec<FailoverEntry>) -> (FailoverChain, Arc<MemorySink>) {
    let sink = Arc::new(MemorySink::default());
    let c = FailoverChain::new(
        "outward",
        entries,
        sink.clone(),
        Arc::new(ManualClock::new(77)),
    )
    .unwrap();
    (c, sink)
}

fn entry(provider: &str, model: &str, exec: &Arc<Scripted>) -> FailoverEntry {
    FailoverEntry::new("outward", provider, model, exec.clone())
}

#[test]
fn outage_fails_over_logs_and_records_transition() {
    let a = Scripted::new(vec![Err(ModelError::Unavailable("503".into()))]);
    let b = Scripted::new(vec![Scripted::ok("from b")]);
    let (c, sink) = chain(vec![
        entry("copilot", "gpt-5", &a),
        entry("anthropic", "claude-x", &b),
    ]);
    let ev = events(&c, &req("ignored-model"));
    assert_eq!(text_of(&ev), "from b");
    assert_eq!(a.models.lock().unwrap().as_slice(), ["gpt-5"]);
    assert_eq!(b.models.lock().unwrap().as_slice(), ["claude-x"]);

    let t = c.transitions();
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].from_provider, "copilot");
    assert_eq!(t[0].to_provider.as_deref(), Some("anthropic"));
    assert_eq!(t[0].at_ms, 77);
    assert!(t[0].describe().contains("switched to anthropic/claude-x"));
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].name, "provider_failover");
    assert_eq!(events[0].level, Level::Warn);
    assert_eq!(events[0].attrs["lane"], json!("outward"));
    assert_eq!(events[0].attrs["to_model"], json!("claude-x"));
    assert_eq!(c.take_transitions().len(), 1);
    assert!(c.transitions().is_empty());
}

#[test]
fn every_outage_class_triggers_failover() {
    for err in [
        ModelError::RateLimited {
            retry_after_ms: None,
        },
        ModelError::QuotaExhausted("out".into()),
        ModelError::Unavailable("x".into()),
    ] {
        let a = Scripted::new(vec![Err(err)]);
        let b = Scripted::new(vec![Scripted::ok("b")]);
        let (c, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
        assert_eq!(text_of(&events(&c, &req("x"))), "b");
    }
}

#[test]
fn a_rate_limited_copilot_listing_lets_the_next_configured_model_answer() {
    let limited = ModelError::RateLimited {
        retry_after_ms: Some(1_000),
    };
    let primary = Scripted::new(vec![Err(limited.clone()), Err(limited.clone())]);
    let transport = Arc::new(FakeTransport::new());
    transport
        .route(
            "/models",
            FakeResponse::new(429, "busy").with_header("retry-after", "7"),
        )
        .route(
            "/chat/completions",
            FakeResponse::new(400, ENDPOINT_REFUSAL),
        );
    let copilot = Arc::new(CopilotProvider::new(
        CopilotConfig::new("test-key"),
        transport.clone(),
        Arc::new(ManualClock::new(0)),
    ));
    let backup = Scripted::new(vec![
        Scripted::ok("from the next model"),
        Err(limited.clone()),
    ]);
    let (c, _) = chain(vec![
        entry("github-copilot", "claude-opus-5.6", &primary),
        FailoverEntry::new("outward", "github-copilot", "gpt-6.1-sol", copilot),
        entry("github-copilot", "claude-sonnet-5.5", &backup),
    ]);
    assert_eq!(
        text_of(&events(&c, &req("claude-opus-5.6"))),
        "from the next model"
    );
    assert_eq!(transport.request_count(), 1);
    assert!(transport.requests()[0].url.ends_with("/models"));
    let moved = c.transitions();
    assert_eq!(moved.len(), 2);
    assert_eq!(
        moved[1].reason,
        ModelError::RateLimited {
            retry_after_ms: Some(7_000)
        }
        .to_string()
    );
    // When all three are busy, the caller gets the shortest wait, not a made-up answer.
    assert_eq!(fail(&c, &req("claude-opus-5.6")), limited);
    assert_eq!(backup.calls(), 2);
    assert_eq!(transport.request_count(), 1);
}

const ENDPOINT_REFUSAL: &str =
    r#"model "gpt-6.1-sol" is not accessible via the /chat/completions endpoint"#;

#[test]
fn non_outage_errors_never_fail_over() {
    let refused = map_http_error(400, &[], ENDPOINT_REFUSAL);
    assert!(matches!(&refused, ModelError::InvalidRequest(_)));
    for err in [
        ModelError::Invalid("bad".into()),
        ModelError::ContextOverflow("big".into()),
        refused,
        ModelError::Cancelled,
    ] {
        let a = Scripted::new(vec![Err(err.clone())]);
        let b = Scripted::new(vec![Scripted::ok("b")]);
        let (c, sink) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
        assert_eq!(fail(&c, &req("x")), err);
        assert_eq!(b.calls(), 0);
        assert!(c.transitions().is_empty() && sink.events().is_empty());
    }
}

#[test]
fn a_model_the_provider_does_not_offer_fails_over_to_the_next_entry() {
    let unoffered =
        ModelError::UnsupportedModel("HTTP 400: The requested model is not supported.".into());
    let a = Scripted::new(vec![Err(unoffered.clone())]);
    let b = Scripted::new(vec![Scripted::ok("from b")]);
    let (c, sink) = chain(vec![
        entry("github-copilot", "gemini-4-neon", &a),
        entry("github-copilot", "gpt-5", &b),
    ]);
    assert_eq!(text_of(&events(&c, &req("x"))), "from b");
    assert_eq!(b.models.lock().unwrap().as_slice(), ["gpt-5"]);
    let t = c.transitions();
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].reason, unoffered.to_string());
    assert_eq!(sink.events()[0].name, "provider_failover");

    // With nothing left to try, the caller hears the provider's own refusal.
    let a = Scripted::new(vec![Err(unoffered.clone())]);
    let (c, _) = chain(vec![entry("github-copilot", "gemini-4-neon", &a)]);
    assert_eq!(fail(&c, &req("x")), unoffered);
}

#[test]
fn in_stream_outage_before_first_event_fails_over() {
    let a = Scripted::new(vec![Ok(vec![Err(ModelError::Unavailable(
        "overloaded".into(),
    ))])]);
    let b = Scripted::new(vec![Scripted::ok("b")]);
    let (c, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    assert_eq!(text_of(&events(&c, &req("x"))), "b");
    assert_eq!(c.transitions().len(), 1);
}

/// The answer names the older model, so nobody else gives it, and its outage is told as one.
#[test]
fn a_blocked_turns_older_model_is_not_replaced_by_the_next_provider() {
    let down = || Err(ModelError::QuotaExhausted("spent".into()));
    let a = Scripted::new(vec![down()]);
    let b = Scripted::new(vec![Scripted::ok("b")]);
    let (c, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    let mut request = req("x");
    request.fallback = Some(ouro_core::ModelFallback {
        from: "m1".into(),
        to: "m0".into(),
        answered: false,
        tried: Vec::new(),
        then: Vec::new(),
    });
    assert!(matches!(fail(&c, &request), ModelError::QuotaExhausted(_)));
    assert_eq!((a.calls(), b.calls()), (1, 0));
    let moves = c.transitions();
    assert_eq!(moves.len(), 1);
    assert!(moves[0].to_model.is_none(), "{moves:?}");

    // One passed over before it doesn't stand in for its outage either.
    let (a, b) = (Scripted::new(vec![]), Scripted::new(vec![spent_until()]));
    let (c, _) = chain(vec![entry("a", "m2", &a), entry("b", "m1", &b)]);
    let told = fail(&c, &request);
    assert!(matches!(told, ModelError::QuotaExhausted(_)), "{told:?}");
    assert_eq!((a.calls(), b.calls()), (0, 1));
}

/// A spent quota whose answer says when to ask again.
fn spent_until() -> Result<Vec<Result<ModelEvent, ModelError>>, ModelError> {
    let headers = [("retry-after".to_string(), "60".to_string())];
    Err(ouro_providers::map_http_error(402, &headers, "{}"))
}

#[test]
fn lane_guard_blocks_cross_lane_requests_and_entries() {
    let a = Scripted::new(vec![Scripted::ok("a")]);
    let (c, _) = chain(vec![entry("a", "m1", &a)]);
    let mut inner = req("x");
    inner.lane = "inner".into();
    assert!(matches!(fail(&c, &inner), ModelError::Invalid(m) if m.contains("lane")));
    assert_eq!(a.calls(), 0);

    let wrong = FailoverEntry::new("inner", "p", "m", a.clone());
    let built = FailoverChain::new(
        "outward",
        vec![entry("a", "m1", &a), wrong],
        Arc::new(MemorySink::default()),
        Arc::new(ManualClock::new(0)),
    );
    assert!(matches!(built, Err(ModelError::Invalid(m)) if m.contains("never fall back")));
    assert!(
        FailoverChain::new(
            "outward",
            vec![],
            Arc::new(MemorySink::default()),
            Arc::new(ManualClock::new(0))
        )
        .is_err()
    );
}

#[test]
fn exhausted_chain_returns_the_error_that_can_be_retried_soonest_and_logs() {
    let a = Scripted::new(vec![Err(ModelError::Unavailable("a down".into()))]);
    let b = Scripted::new(vec![Err(ModelError::RateLimited {
        retry_after_ms: Some(5),
    })]);
    let (c, sink) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    assert_eq!(
        fail(&c, &req("x")),
        ModelError::Unavailable("a down".into())
    );
    assert_eq!(
        sink.names(),
        ["provider_failover", "provider_failover_exhausted"]
    );
    assert_eq!(c.transitions()[1].to_provider, None);
    assert!(c.transitions()[1].describe().contains("no fallback left"));
}

#[test]
fn a_cancelled_request_is_no_failure_of_its_provider() {
    struct CancelledMidway;
    impl ModelExecutor for CancelledMidway {
        fn complete(&self, _: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
            c.cancel();
            Err(ModelError::Unavailable("connection closed".into()))
        }
    }
    let b = Scripted::new(vec![Scripted::ok("unwanted")]);
    let (c, sink) = chain(vec![
        FailoverEntry::new("outward", "a", "m1", Arc::new(CancelledMidway)),
        entry("b", "m2", &b),
    ]);
    assert!(c.complete(&req("x"), &CancelToken::new()).is_err());
    assert_eq!(b.calls(), 0);
    assert!(c.transitions().is_empty());
    assert!(sink.events().is_empty());
}

#[test]
fn moving_to_the_next_provider_is_heard_as_a_beat() {
    let a = Scripted::new(vec![Err(ModelError::Unreachable("a down".into()))]);
    let b = Scripted::new(vec![Scripted::ok("from b")]);
    let (c, _) = chain(vec![entry("a", "m1", &a), entry("b", "m2", &b)]);
    let cancel = CancelToken::new();
    assert!(c.complete(&req("x"), &cancel).is_ok());
    assert_eq!(cancel.beats(), 1);
}

#[test]
fn a_lone_provider_never_fails_over_by_itself() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::json(503, &json!({})));
    let p = AnthropicProvider::new(AnthropicConfig::new("test-key"), t.clone());
    assert!(fail(&p, &req("claude-x")).is_outage());
    assert_eq!(t.request_count(), 1);
}

#[test]
fn chain_over_real_adapters_falls_from_anthropic_outage_to_compat() {
    let ta = Arc::new(FakeTransport::new());
    ta.push(FakeResponse::json(
        529,
        &json!({"error":{"message":"overloaded"}}),
    ));
    let tb = Arc::new(FakeTransport::new());
    tb.push(FakeResponse::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"backup\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    ));
    let a: Arc<dyn ModelExecutor> =
        Arc::new(AnthropicProvider::new(AnthropicConfig::new("test-key"), ta));
    let b: Arc<dyn ModelExecutor> = Arc::new(OpenAiCompatibleProvider::new(
        OpenAiCompatConfig::generic("g", "https://g.test/v1", "test-key"),
        tb.clone(),
    ));
    let sink = Arc::new(MemorySink::default());
    let c = FailoverChain::new(
        "inner",
        vec![
            FailoverEntry::new("inner", "anthropic", "claude-x", a),
            FailoverEntry::new("inner", "compat", "other-model", b),
        ],
        sink.clone(),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap();
    let mut r = req("whatever");
    r.lane = "inner".into();
    assert_eq!(text_of(&events(&c, &r)), "backup");
    assert_eq!(body(&tb, 0)["model"], "other-model");
    assert_eq!(sink.names(), ["provider_failover"]);
}

#[test]
fn mid_stream_outage_after_partial_text_fails_over_and_continues() {
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::TextDelta("Hello ".into())),
        Err(ModelError::Unavailable(
            "connection reset mid-stream".into(),
        )),
    ])]);
    let b = Scripted::new(vec![Scripted::ok("world!")]);
    let (c, sink) = chain(vec![entry("primary", "m1", &a), entry("backup", "m2", &b)]);
    let ev = events(&c, &req("ignored"));
    assert_eq!(text_of(&ev), "Hello world!");
    let t = c.transitions();
    assert_eq!(t.len(), 1);
    assert!(t[0].mid_stream);
    assert!(t[0].describe().contains("(mid-stream)"));
    assert_eq!(sink.events()[0].attrs["mid_stream"], json!(true));
}

#[test]
fn the_next_model_counts_as_alive_while_it_is_asked_midway_through_a_reply() {
    struct Notes(Mutex<Option<Alive>>);
    impl ModelExecutor for Notes {
        fn complete(&self, _: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
            *self.0.lock().unwrap() = Some(c.alive_inside());
            Ok(Box::new(Scripted::ok("world!")?.into_iter()))
        }
    }
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::TextDelta("Hello ".into())),
        Err(ModelError::Unavailable("connection reset".into())),
    ])]);
    let b = Arc::new(Notes(Mutex::default()));
    let (c, _) = chain(vec![
        entry("primary", "m1", &a),
        FailoverEntry::new("outward", "backup", "m2", b.clone()),
    ]);
    let cancel = CancelToken::new();
    let said: Vec<_> = c.complete(&req("ignored"), &cancel).unwrap().collect();
    assert!(said.iter().all(Result::is_ok), "{said:?}");
    assert_eq!(*b.0.lock().unwrap(), Some(Alive::ModelOpen));
    assert_eq!(cancel.alive_inside(), Alive::Nothing);
}

#[test]
fn mid_stream_outage_after_tool_use_does_not_fail_over() {
    use ouro_core::message::ContentBlock;
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::Block(ContentBlock::tool_use(
            "t1",
            "write_file",
            json!({}),
        ))),
        Err(ModelError::Unavailable("drop after tool use".into())),
    ])]);
    let b = Scripted::new(vec![Scripted::ok("should not run")]);
    let (c, _) = chain(vec![entry("primary", "m1", &a), entry("backup", "m2", &b)]);
    let stream = c.complete(&req("x"), &CancelToken::new()).unwrap();
    let collected: Vec<_> = stream.collect();
    assert!(collected.iter().any(|r| r.is_err()));
    assert_eq!(b.calls(), 0, "never duplicate after tool use emitted");
}

#[test]
fn mid_stream_non_outage_error_does_not_fail_over() {
    let a = Scripted::new(vec![Ok(vec![
        Ok(ModelEvent::TextDelta("start".into())),
        Err(ModelError::Invalid(
            "tool `read` arguments are not JSON".into(),
        )),
    ])]);
    let b = Scripted::new(vec![Scripted::ok("never")]);
    let (c, _) = chain(vec![entry("primary", "m1", &a), entry("backup", "m2", &b)]);
    let stream = c.complete(&req("x"), &CancelToken::new()).unwrap();
    let collected: Vec<_> = stream.collect();
    assert!(matches!(
        collected.last(),
        Some(Err(ModelError::Invalid(_)))
    ));
    assert_eq!(b.calls(), 0);
}
