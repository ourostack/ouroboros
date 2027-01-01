//! Provider resilience: honest `Retry-After` handling and bounded retries, dropped streams that
//! never release a partial tool call, and effort/thinking that each model accepts. Every test
//! is deterministic: fake transports, a manual clock, a counter RNG and a recording sleeper.

use crate::common::*;
use ouro_core::exec::{
    Alive, CancelToken, Effort, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelResponse, ModelStream, SeqRng, StopReason, ThinkingConfig, collect_response_streaming,
};
use ouro_core::message::ContentBlock;
use ouro_core::telemetry::MemorySink;
use ouro_providers::wire::{
    anthropic_effort, anthropic_effort_levels, map_stream_error, retry_after_ms,
};
use ouro_providers::{
    AnthropicConfig, AnthropicProvider, CopilotConfig, CopilotProvider, FailoverChain,
    FailoverEntry, FakeResponse, FakeTransport, HttpRequest, MAX_RETRY_AFTER_MS,
    OpenAiCompatConfig, OpenAiCompatibleProvider, OpenAiResponsesProvider, RecordingSleeper,
    ResponsesConfig, RetryPolicy, RetryingExecutor, Sleeper, ThreadSleeper, map_http_error_at,
    parse_http_date_ms, quota_retry_after_ms, retry_after_hint_ms, retry_after_ms_at,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// `Sun, 06 Nov 1994 08:49:37 GMT`, the RFC 9110 example date, in epoch milliseconds.
const RFC_DATE_MS: u64 = 784_111_777_000;

fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

/// The events before the first error, and that error.
fn drain(exec: &dyn ModelExecutor, r: &ModelRequest) -> (Vec<ModelEvent>, Option<ModelError>) {
    let mut out = Vec::new();
    let stream = match exec.complete(r, &CancelToken::new()) {
        Ok(stream) => stream,
        Err(e) => return (out, Some(e)),
    };
    for item in stream {
        match item {
            Ok(event) => out.push(event),
            Err(e) => return (out, Some(e)),
        }
    }
    (out, None)
}

fn tool_calls(events: &[ModelEvent]) -> Vec<(String, Value)> {
    events
        .iter()
        .filter_map(|e| match e {
            ModelEvent::Block(ContentBlock::ToolUse { name, input, .. }) => {
                Some((name.clone(), input.clone()))
            }
            _ => None,
        })
        .collect()
}

// --- Anthropic stream pieces -------------------------------------------------------------

fn msg_start() -> Value {
    json!({"type":"message_start","message":{"usage":{"input_tokens":5}}})
}

fn text_block(index: u64, text: &str) -> Vec<Value> {
    vec![
        json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":index}),
    ]
}

fn tool_start(index: u64, id: &str, name: &str) -> Value {
    json!({"type":"content_block_start","index":index,
           "content_block":{"type":"tool_use","id":id,"name":name,"input":{}}})
}

fn tool_json(index: u64, partial: &str) -> Value {
    json!({"type":"content_block_delta","index":index,
           "delta":{"type":"input_json_delta","partial_json":partial}})
}

fn block_stop(index: u64) -> Value {
    json!({"type":"content_block_stop","index":index})
}

fn msg_delta(reason: &str) -> Value {
    json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":9}})
}

fn msg_stop() -> Value {
    json!({"type":"message_stop"})
}

fn ok_stream(text: &str) -> String {
    let mut ev = vec![msg_start()];
    ev.extend(text_block(0, text));
    ev.push(msg_delta("end_turn"));
    ev.push(msg_stop());
    sse(&ev)
}

/// Text, then a `shell` tool call whose JSON arrives in `parts`, closed and finished with
/// `stop`.
fn tool_stream(parts: &[&str], stop: &str) -> Vec<Value> {
    let mut ev = vec![msg_start()];
    ev.extend(text_block(0, "Running it."));
    ev.push(tool_start(1, "toolu_1", "shell"));
    ev.extend(parts.iter().map(|p| tool_json(1, p)));
    ev.push(block_stop(1));
    ev.push(msg_delta(stop));
    ev.push(msg_stop());
    ev
}

fn anthropic(t: &Arc<FakeTransport>) -> AnthropicProvider {
    AnthropicProvider::new(AnthropicConfig::new("test-key"), t.clone())
}

// --- Retry-After --------------------------------------------------------------------------

#[test]
fn retry_after_reads_delta_seconds_milliseconds_and_http_dates() {
    assert_eq!(
        retry_after_ms_at(&h(&[("Retry-After", "7")]), 0),
        Some(7_000)
    );
    assert_eq!(
        retry_after_ms_at(&h(&[("retry-after", " 1.5 ")]), 0),
        Some(1_500)
    );
    assert_eq!(
        retry_after_ms_at(&h(&[("retry-after-ms", "250")]), 0),
        Some(250)
    );
    // `retry-after-ms` wins; an unreadable one falls back to `Retry-After`.
    assert_eq!(
        retry_after_ms_at(&h(&[("retry-after", "9"), ("retry-after-ms", "120")]), 0),
        Some(120)
    );
    assert_eq!(
        retry_after_ms_at(&h(&[("retry-after-ms", "soon"), ("retry-after", "4")]), 0),
        Some(4_000)
    );
    // All three HTTP-date forms, 30 s after `now`.
    let now = RFC_DATE_MS - 30_000;
    for date in [
        "Sun, 06 Nov 1994 08:49:37 GMT",
        "Sunday, 06-Nov-94 08:49:37 GMT",
        "Sun Nov  6 08:49:37 1994",
    ] {
        assert_eq!(
            retry_after_ms_at(&h(&[("retry-after", date)]), now),
            Some(30_000),
            "{date}"
        );
    }
    // A response `Date` is the base, so a skewed local clock changes nothing.
    let skewed = h(&[
        ("date", "Sun, 06 Nov 1994 08:49:37 GMT"),
        ("retry-after", "Sun, 06 Nov 1994 08:51:37 GMT"),
    ]);
    assert_eq!(retry_after_ms_at(&skewed, 0), Some(120_000));
    assert_eq!(retry_after_ms_at(&skewed, u64::MAX), Some(120_000));
    // A date already past means now.
    let past = h(&[("retry-after", "Sun, 06 Nov 1994 08:49:37 GMT")]);
    assert_eq!(retry_after_ms_at(&past, RFC_DATE_MS + 5_000), Some(0));
    // Unreadable, negative or non-finite values are ignored, never guessed at.
    for bad in ["soon", "-5", "NaN", "inf", "1e400", "", "Sun, 06 Nov 1994"] {
        assert_eq!(
            retry_after_ms_at(&h(&[("retry-after", bad)]), 0),
            None,
            "{bad}"
        );
    }
    assert_eq!(retry_after_ms_at(&[], 0), None);
    // Huge waits are capped, never overflow and never park anything for days.
    assert_eq!(
        retry_after_ms_at(&h(&[("retry-after", "99999999999")]), 0),
        Some(MAX_RETRY_AFTER_MS)
    );
    assert_eq!(
        retry_after_ms_at(&h(&[("retry-after-ms", "1e300")]), 0),
        Some(MAX_RETRY_AFTER_MS)
    );
    assert_eq!(
        retry_after_ms_at(&h(&[("retry-after", "Fri, 31 Dec 9999 23:59:59 GMT")]), 0),
        Some(MAX_RETRY_AFTER_MS)
    );
    // The system-clock form reads delta-seconds the same way.
    assert_eq!(retry_after_ms(&h(&[("retry-after", "3")])), Some(3_000));
}

#[test]
fn http_dates_are_validated_not_guessed() {
    let ok = [
        ("Sun, 06 Nov 1994 08:49:37 GMT", RFC_DATE_MS),
        ("Sunday, 06-Nov-94 08:49:37 GMT", RFC_DATE_MS),
        ("Sun Nov  6 08:49:37 1994", RFC_DATE_MS),
        ("sun, 06 nov 1994 08:49:37 utc", RFC_DATE_MS),
        ("Thu, 01 Jan 1970 00:00:00 GMT", 0),
        ("Wed, 31 Dec 1969 23:59:59 GMT", 0),
        ("Thu, 29 Feb 2024 00:00:00 GMT", 1_709_164_800_000),
        ("Tue, 29 Feb 2000 00:00:00 GMT", 951_782_400_000),
        ("Sun, 06 Nov 1994 08:49:60 GMT", 784_111_800_000),
        ("Thursday, 01-Jan-70 00:00:00 GMT", 0),
        ("Tuesday, 01-Jan-69 00:00:00 GMT", 3_124_224_000_000),
        ("Saturday, 06-Nov-2094 08:49:37 GMT", 3_939_871_777_000),
    ];
    for (raw, want) in ok {
        assert_eq!(parse_http_date_ms(raw), Some(want), "{raw}");
    }
    let bad = [
        "",
        "garbage",
        "Wed, 29 Feb 2023 00:00:00 GMT",
        "Mon, 29 Feb 2100 00:00:00 GMT",
        "Sun, 31 Apr 1994 08:49:37 GMT",
        "Sun, 00 Nov 1994 08:49:37 GMT",
        "Sun, 06 Foo 1994 08:49:37 GMT",
        "Sun, 06 Nov 1994 24:00:00 GMT",
        "Sun, 06 Nov 1994 08:60:00 GMT",
        "Sun, 06 Nov 1994 08:49 GMT",
        "Sun, 06 Nov 1994 08:49:37:00 GMT",
        "Sun, 06 Nov 1994 08:49:37 PST",
        "Sunday, 06-Nov-94-1 08:49:37 GMT",
        "Sunday, 06-Nov 08:49:37 GMT",
    ];
    for raw in bad {
        assert_eq!(parse_http_date_ms(raw), None, "{raw}");
    }
}

// --- Error mapping ------------------------------------------------------------------------

#[test]
fn waits_fix_rate_limits_and_outages_but_never_credentials_or_overflow() {
    let at =
        |status, headers: &[(&str, &str)], body| map_http_error_at(status, &h(headers), body, 0);

    let limited = at(429, &[("retry-after", "2")], "slow down");
    assert_eq!(
        limited,
        ModelError::RateLimited {
            retry_after_ms: Some(2_000)
        }
    );
    assert!(limited.is_outage());

    let overloaded = at(
        529,
        &[("retry-after", "3")],
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
    );
    assert!(
        matches!(&overloaded, ModelError::Unavailable(m) if m.contains("HTTP 529: Overloaded"))
    );
    assert!(overloaded.is_outage());
    assert_eq!(retry_after_hint_ms(&overloaded), Some(3_000));
    let busy = at(503, &[], "busy");
    assert!(busy.is_outage());
    assert_eq!(retry_after_hint_ms(&busy), None);
    assert!(at(408, &[], "").is_outage());

    let auth = at(401, &[("retry-after", "5")], "invalid x-api-key");
    assert!(matches!(&auth, ModelError::SignInRefused { why, .. } if why.contains("HTTP 401")));
    assert!(!auth.is_outage());
    assert_eq!(retry_after_hint_ms(&auth), None);
    assert!(matches!(at(403, &[], "forbidden"), ModelError::Invalid(m) if m.contains("HTTP 403")));

    let overflow = at(
        400,
        &[],
        "prompt is too long: 250000 tokens > 200000 maximum",
    );
    assert!(matches!(overflow, ModelError::ContextOverflow(_)));
    assert!(!overflow.is_outage());

    let quota = at(402, &[("retry-after", "30")], "pay up");
    assert!(matches!(quota, ModelError::QuotaExhausted(_)));
    assert_eq!(retry_after_hint_ms(&quota), Some(30_000));
    assert_eq!(quota_retry_after_ms(&quota), Some(30_000));
    assert_eq!(
        retry_after_hint_ms(&ModelError::RateLimited {
            retry_after_ms: None
        }),
        None
    );
}

#[test]
fn spend_cap_429_is_a_quota_not_a_short_rate_limit() {
    let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"You have reached your specified API usage limits.","details":{"error_code":"enforced_spend_limit_reached"}}}"#;
    let e = map_http_error_at(429, &h(&[("retry-after", "10")]), body, 0);
    assert!(matches!(e, ModelError::QuotaExhausted(_)), "{e:?}");
}

#[test]
fn github_rate_limit_403_is_a_rate_limit_not_a_refused_token() {
    let now = 1_700_000_000_000;
    let spent = map_http_error_at(
        403,
        &h(&[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1700000100"),
        ]),
        r#"{"message":"API rate limit exceeded for user ID 1."}"#,
        now,
    );
    assert_eq!(
        spent,
        ModelError::RateLimited {
            retry_after_ms: Some(100_000)
        }
    );
    // Secondary limits send `Retry-After`; it wins over the reset time.
    let secondary = map_http_error_at(
        403,
        &h(&[
            ("retry-after", "60"),
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1700000100"),
        ]),
        r#"{"message":"You have exceeded a secondary rate limit."}"#,
        now,
    );
    assert_eq!(
        secondary,
        ModelError::RateLimited {
            retry_after_ms: Some(60_000)
        }
    );
    // The message alone is enough; the reset time already past means now.
    assert_eq!(
        map_http_error_at(403, &[], "API rate limit exceeded", now),
        ModelError::RateLimited {
            retry_after_ms: None
        }
    );
    assert_eq!(
        map_http_error_at(
            403,
            &h(&[
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", "1600000000")
            ]),
            "",
            now,
        ),
        ModelError::RateLimited {
            retry_after_ms: Some(0)
        }
    );
    // A 429 whose quota is spent waits for the reset (epoch or delta seconds), capped.
    assert_eq!(
        map_http_error_at(
            429,
            &h(&[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "30")]),
            "",
            now,
        ),
        ModelError::RateLimited {
            retry_after_ms: Some(30_000)
        }
    );
    assert_eq!(
        map_http_error_at(
            429,
            &h(&[
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", "9999999999")
            ]),
            "",
            now,
        ),
        ModelError::RateLimited {
            retry_after_ms: Some(MAX_RETRY_AFTER_MS)
        }
    );
    // Quota left, or no reset given: no wait is invented.
    assert_eq!(
        map_http_error_at(
            429,
            &h(&[("x-ratelimit-remaining", "12"), ("x-ratelimit-reset", "30")]),
            "",
            now,
        ),
        ModelError::RateLimited {
            retry_after_ms: None
        }
    );
    assert_eq!(
        map_http_error_at(403, &h(&[("x-ratelimit-remaining", "0")]), "", now),
        ModelError::RateLimited {
            retry_after_ms: None
        }
    );
    // A 403 with quota left and no rate-limit words is still a refused credential.
    assert!(matches!(
        map_http_error_at(
            403,
            &h(&[("x-ratelimit-remaining", "4999")]),
            "Resource not accessible",
            now
        ),
        ModelError::Invalid(_)
    ));
}

#[test]
fn in_stream_error_kinds_say_what_a_wait_can_fix() {
    for kind in ["timeout_error", "internal_server_error", "overloaded_error"] {
        assert!(
            matches!(map_stream_error(kind, "x"), ModelError::Unavailable(_)),
            "{kind}"
        );
    }
    assert_eq!(
        map_stream_error("too_many_requests", "x"),
        ModelError::RateLimited {
            retry_after_ms: None
        }
    );
    for kind in ["insufficient_quota", "billing_error"] {
        assert!(
            matches!(map_stream_error(kind, ""), ModelError::QuotaExhausted(_)),
            "{kind}"
        );
    }
    assert!(matches!(
        map_stream_error("authentication_error", "bad key"),
        ModelError::Invalid(_)
    ));
}

// --- Retry policy -------------------------------------------------------------------------

#[test]
fn backoff_doubles_caps_and_jitters_within_a_quarter() {
    let p = RetryPolicy::default();
    assert_eq!(
        (1..=6).map(|n| p.backoff_ms(n, 0)).collect::<Vec<_>>(),
        vec![500, 1_000, 2_000, 4_000, 8_000, 8_000]
    );
    assert_eq!(p.backoff_ms(u32::MAX, 0), 8_000);
    for jitter in (0..2_000).chain([u64::MAX, u64::MAX - 1]) {
        let first = p.backoff_ms(1, jitter);
        assert!((375..=500).contains(&first), "{first}");
        assert_eq!(first, p.backoff_ms(1, jitter), "same jitter, same wait");
        let capped = p.backoff_ms(9, jitter);
        assert!((6_000..=8_000).contains(&capped), "{capped}");
    }
    let zero = RetryPolicy {
        base_delay_ms: 0,
        ..RetryPolicy::default()
    };
    assert_eq!(zero.backoff_ms(3, 12_345), 0);
    assert_eq!(
        zero.wait_ms(&ModelError::Unavailable("down".into()), 0, 0, 0),
        None
    );
}

#[test]
fn policy_retries_only_what_a_wait_can_fix() {
    let p = RetryPolicy::default();
    let limited = |ms| ModelError::RateLimited { retry_after_ms: ms };
    for terminal in [
        ModelError::SignInRefused {
            provider: None,
            why: "HTTP 401: no".into(),
        },
        ModelError::Invalid("authorization rejected (HTTP 403): no".into()),
        ModelError::ContextOverflow("too long".into()),
        ModelError::QuotaExhausted("HTTP 402: pay up".into()),
        ModelError::InvalidRequest("HTTP 400: refused".into()),
        ModelError::Cancelled,
    ] {
        assert_eq!(p.wait_ms(&terminal, 0, 0, 0), None, "{terminal:?}");
    }
    assert_eq!(p.wait_ms(&limited(Some(2_000)), 0, 0, 0), Some(2_000));
    // No wait given (or "now"): the backoff applies.
    assert_eq!(p.wait_ms(&limited(None), 1, 0, 0), Some(1_000));
    assert_eq!(p.wait_ms(&limited(Some(0)), 0, 0, 0), Some(500));
    let unavailable = map_http_error_at(503, &h(&[("retry-after", "4")]), "down", 0);
    assert_eq!(p.wait_ms(&unavailable, 0, 0, 0), Some(4_000));
    // Asked for one second again and again: the backoff takes over.
    assert_eq!(p.wait_ms(&limited(Some(1_000)), 5, 0, 0), Some(8_000));
    // Waits up to the budget, never past it, however long the refusals themselves took.
    assert_eq!(
        p.wait_ms(&limited(Some(60_000)), 0, 60_000, 0),
        Some(60_000)
    );
    assert_eq!(p.wait_ms(&limited(Some(60_000)), 0, 60_001, 0), None);
}

struct Harness {
    transport: Arc<FakeTransport>,
    clock: Arc<ManualClock>,
    sleeper: Arc<RecordingSleeper>,
    sink: Arc<MemorySink>,
    exec: RetryingExecutor,
}

fn harness(policy: RetryPolicy) -> Harness {
    let transport = Arc::new(FakeTransport::new());
    let model = anthropic(&transport);
    harness_for(transport, model, policy)
}

fn harness_for(
    transport: Arc<FakeTransport>,
    model: impl ModelExecutor + 'static,
    policy: RetryPolicy,
) -> Harness {
    let clock = Arc::new(ManualClock::new(0));
    let sleeper = Arc::new(RecordingSleeper::advancing(clock.clone()));
    let sink = Arc::new(MemorySink::default());
    let exec = RetryingExecutor::new(
        Arc::new(model),
        policy,
        clock.clone(),
        Arc::new(SeqRng::default()),
        sleeper.clone(),
        sink.clone(),
    );
    Harness {
        transport,
        clock,
        sleeper,
        sink,
        exec,
    }
}

fn attrs(sink: &MemorySink, name: &str) -> Vec<serde_json::Map<String, Value>> {
    sink.events()
        .into_iter()
        .filter(|e| e.name == name)
        .map(|e| e.attrs.into_iter().collect())
        .collect()
}

#[test]
fn retrying_executor_waits_what_429_and_529_ask_then_succeeds() {
    let started = std::time::Instant::now();
    let x = harness(RetryPolicy::default());
    x.transport.push(
        FakeResponse::new(429, r#"{"error":{"message":"slow down"}}"#)
            .with_header("retry-after", "2"),
    );
    x.transport.push(FakeResponse::new(
        529,
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
    ));
    x.transport
        .push(FakeResponse::sse(&ok_stream("third time")));
    let ev = events(&x.exec, &req("claude-opus-4-7"));
    assert_eq!(text_of(&ev), "third time");
    assert_eq!(x.transport.request_count(), 3);
    // The second wait is the jittered backoff, drawn from the counter RNG's second u64.
    let backoff = x
        .exec
        .policy()
        .backoff_ms(2, u64::from_le_bytes([8, 9, 10, 11, 12, 13, 14, 15]));
    assert!((750..=1_000).contains(&backoff));
    assert_eq!(x.sleeper.waits(), vec![2_000, backoff]);
    assert_eq!(x.sleeper.total_ms(), 2_000 + backoff);
    assert_eq!(x.clock_now(), 2_000 + backoff);
    let retries = attrs(&x.sink, "provider_retry");
    assert_eq!(retries.len(), 2);
    assert_eq!(retries[0]["attempt"], json!(1));
    assert_eq!(retries[0]["wait_ms"], json!(2_000));
    assert_eq!(retries[0]["error"], json!("rate_limited"));
    assert_eq!(retries[0]["model"], json!("claude-opus-4-7"));
    assert_eq!(retries[1]["error"], json!("unavailable"));
    assert!(attrs(&x.sink, "provider_retry_gave_up").is_empty());
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "never really sleeps"
    );
}

impl Harness {
    fn clock_now(&self) -> u64 {
        use ouro_core::exec::Clock;
        self.clock.now_ms()
    }
}

#[test]
fn a_turn_retries_a_failed_connection() {
    let x = harness(RetryPolicy::default());
    x.transport
        .push_error(ouro_providers::TransportError::Connect("DNS".into()))
        .push(FakeResponse::sse(&ok_stream("back online")));
    let ev = events(&x.exec, &req("claude-opus-4-7"));
    assert_eq!(text_of(&ev), "back online");
    assert_eq!(x.sleeper.waits().len(), 1);
}

#[test]
fn a_probe_retries_a_slow_response() {
    let x = harness(RetryPolicy::default());
    x.transport
        .push_error(ouro_providers::TransportError::Timeout(
            "slow response".into(),
        ))
        .push(FakeResponse::sse(&ok_stream("answered")));
    let ev = events(&x.exec.for_probe(), &req("claude-opus-4-7"));
    assert_eq!(text_of(&ev), "answered");
    assert_eq!(x.sleeper.waits().len(), 1);
}

#[test]
fn retrying_executor_never_spends_a_retry_on_auth_overflow_or_quota() {
    for (status, body, check) in [
        (
            401,
            "invalid x-api-key",
            (|e: &ModelError| matches!(e, ModelError::SignInRefused { .. }))
                as fn(&ModelError) -> bool,
        ),
        (403, "forbidden", |e| matches!(e, ModelError::Invalid(_))),
        (400, "prompt is too long: 9 tokens > 8 maximum", |e| {
            matches!(e, ModelError::ContextOverflow(_))
        }),
        (402, "credit balance too low", |e| {
            matches!(e, ModelError::QuotaExhausted(_))
        }),
    ] {
        let x = harness(RetryPolicy::default());
        // A wait the response asks for changes nothing (a 403 asking for one is a rate limit).
        let mut response = FakeResponse::new(status, body);
        if status != 403 {
            response = response.with_header("retry-after", "1");
        }
        // An overflow is asked about once more, with less room to write.
        let asked = if status == 400 { 2 } else { 1 };
        for _ in 0..asked {
            x.transport.push(response.clone());
        }
        let e = fail(&x.exec, &req("claude-opus-4-7"));
        assert!(check(&e), "{status}: {e:?}");
        assert_eq!(x.transport.request_count(), asked, "{status}");
        assert!(x.sleeper.waits().is_empty(), "{status}");
        assert!(x.sink.events().is_empty(), "{status}");
    }
}

#[test]
fn retry_after_longer_than_the_budget_gives_up_at_once() {
    let x = harness(RetryPolicy::default());
    x.transport
        .push(FakeResponse::new(429, "busy").with_header("retry-after", "300"));
    let e = fail(&x.exec, &req("claude-opus-4-7"));
    assert_eq!(
        e.to_string(),
        "rate limited by the model provider, which asked for a 300 s wait"
    );
    assert_eq!(x.transport.request_count(), 1);
    assert!(x.sleeper.waits().is_empty(), "no 300 s stall");
    let gave_up = attrs(&x.sink, "provider_retry_gave_up");
    assert_eq!(gave_up.len(), 1);
    assert_eq!(gave_up[0]["retries"], json!(0));
}

#[test]
fn an_outage_that_outlasts_the_budget_says_what_was_tried() {
    let x = harness(RetryPolicy {
        max_wait_ms: 1_000,
        ..RetryPolicy::default()
    });
    for _ in 0..2 {
        x.transport
            .push(FakeResponse::new(503, "down").with_header("retry-after-ms", "800"));
    }
    let e = fail(&x.exec, &req("claude-opus-4-7"));
    assert!(e.is_outage());
    let said = e.to_string();
    assert!(
        said.starts_with("provider unavailable: HTTP 503: down"),
        "{said}"
    );
    assert!(said.ends_with("; gave up after 2 tries over 0 s"), "{said}");
    assert_eq!(x.sleeper.waits(), vec![800]);
}

struct CancellingSleeper;

impl Sleeper for CancellingSleeper {
    fn sleep(&self, _ms: u64, cancel: &CancelToken) -> bool {
        cancel.cancel();
        false
    }
}

#[test]
fn cancel_stops_retrying_before_and_during_a_wait() {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::new(503, "down"));
    let exec = RetryingExecutor::new(
        Arc::new(anthropic(&t)),
        RetryPolicy::default(),
        Arc::new(ManualClock::new(0)),
        Arc::new(SeqRng::default()),
        Arc::new(CancellingSleeper),
        Arc::new(MemorySink::default()),
    );
    let cancel = CancelToken::new();
    assert!(matches!(
        exec.complete(&req("claude-opus-4-7"), &cancel),
        Err(ModelError::Cancelled)
    ));
    assert_eq!(t.request_count(), 1);
    // Already cancelled: no request at all.
    assert!(matches!(
        exec.complete(&req("claude-opus-4-7"), &cancel),
        Err(ModelError::Cancelled)
    ));
    assert_eq!(t.request_count(), 1);

    let recording = RecordingSleeper::new();
    assert!(!recording.sleep(5, &cancel));
    assert!(recording.waits().is_empty());
    assert!(recording.sleep(5, &CancelToken::new()));
    assert_eq!(recording.waits(), vec![5]);

    assert!(
        !ThreadSleeper.sleep(60_000, &cancel),
        "a cancelled wait returns at once"
    );
    assert!(ThreadSleeper.sleep(0, &CancelToken::new()));
    assert!(ThreadSleeper.sleep(1, &CancelToken::new()));
}

/// Notes what is alive in the turn at every request and every wait.
struct Notes {
    inner: Arc<dyn ModelExecutor>,
    alive: Mutex<Vec<Alive>>,
}

impl ModelExecutor for Notes {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        self.alive.lock().unwrap().push(c.alive_inside());
        self.inner.complete(r, c)
    }
}

impl Sleeper for Notes {
    fn sleep(&self, _ms: u64, c: &CancelToken) -> bool {
        self.alive.lock().unwrap().push(c.alive_inside());
        true
    }
}

#[test]
fn a_reply_asked_for_again_midway_counts_as_alive_while_it_waits_and_is_asked() {
    let t = Arc::new(FakeTransport::new());
    let mut cut = vec![msg_start()];
    cut.extend(text_block(0, "Hello "));
    t.push(FakeResponse::sse(&sse(&cut)));
    t.push(FakeResponse::sse(&ok_stream("world!")));
    let notes = Arc::new(Notes {
        inner: Arc::new(anthropic(&t)),
        alive: Mutex::default(),
    });
    let exec = RetryingExecutor::new(
        notes.clone(),
        RetryPolicy::default(),
        Arc::new(ManualClock::new(0)),
        Arc::new(SeqRng::default()),
        notes.clone(),
        Arc::new(MemorySink::default()),
    );
    let cancel = CancelToken::new();
    let stream = exec.complete(&req("claude-opus-4-7"), &cancel).unwrap();
    // The turn itself holds the first request open, so only the wait and the second one count.
    notes.alive.lock().unwrap().clear();
    let said: Vec<_> = stream.map(Result::unwrap).collect();
    assert_eq!(text_of(&said), "Hello world!");
    let alive = notes.alive.lock().unwrap().clone();
    assert_eq!(alive, [Alive::ModelOpen, Alive::ModelOpen]);
    assert_eq!(cancel.alive_inside(), Alive::Nothing);
}

#[test]
fn stream_dropped_before_any_output_is_retried_and_the_tool_runs_once() {
    let x = harness(RetryPolicy::default());
    // First try: the tool call's block closes, then the connection drops.
    let mut dropped = vec![msg_start(), tool_start(0, "toolu_1", "shell")];
    dropped.push(tool_json(0, r#"{"cmd":"ls"}"#));
    dropped.push(block_stop(0));
    x.transport.push(FakeResponse::sse(&sse(&dropped)));
    // Second try: an overload reported inside the stream before any output.
    x.transport.push(FakeResponse::sse(&sse(&[
        msg_start(),
        json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
    ])));
    let mut whole = vec![msg_start(), tool_start(0, "toolu_2", "shell")];
    whole.push(tool_json(0, r#"{"cmd":"ls"}"#));
    whole.extend([block_stop(0), msg_delta("tool_use"), msg_stop()]);
    x.transport.push(FakeResponse::sse(&sse(&whole)));
    let ev = events(&x.exec, &req("claude-opus-4-7"));
    assert_eq!(
        tool_calls(&ev),
        vec![("shell".to_string(), json!({"cmd":"ls"}))]
    );
    assert_eq!(ev.last(), Some(&ModelEvent::Stop(StopReason::ToolUse)));
    assert_eq!(x.transport.request_count(), 3);
    assert_eq!(x.sleeper.waits().len(), 2);
}

/// A lane as the daemon builds it: retries around a chain of two models.
struct Lane {
    primary: Arc<FakeTransport>,
    backup: Arc<FakeTransport>,
    sleeper: Arc<RecordingSleeper>,
    chain: Arc<FailoverChain>,
    exec: RetryingExecutor,
}

fn lane() -> Lane {
    let (primary, backup) = (
        Arc::new(FakeTransport::new()),
        Arc::new(FakeTransport::new()),
    );
    let clock = Arc::new(ManualClock::new(0));
    let sleeper = Arc::new(RecordingSleeper::advancing(clock.clone()));
    let sink = Arc::new(MemorySink::default());
    let entry = |name: &str, model: &str, t: &Arc<FakeTransport>| {
        FailoverEntry::new("outward", name, model, Arc::new(anthropic(t)))
    };
    let entries = vec![
        entry("anthropic", "claude-opus-4-7", &primary),
        entry("backup", "claude-sonnet-4-6", &backup),
    ];
    let chain =
        Arc::new(FailoverChain::new("outward", entries, sink.clone(), clock.clone()).unwrap());
    let exec = RetryingExecutor::new(
        chain.clone(),
        RetryPolicy::default(),
        clock,
        Arc::new(SeqRng::default()),
        sleeper.clone(),
        sink,
    );
    Lane {
        primary,
        backup,
        sleeper,
        chain,
        exec,
    }
}

fn limited(retry_after: &str) -> FakeResponse {
    FakeResponse::new(429, "busy").with_header("retry-after", retry_after)
}

#[test]
fn a_fallback_that_can_answer_does_so_without_a_wait() {
    let x = lane();
    x.primary.push(limited("1"));
    x.backup.push(FakeResponse::sse(&ok_stream("from backup")));
    let ev = events(&x.exec, &req("claude-opus-4-7"));
    assert_eq!(text_of(&ev), "from backup");
    assert!(x.sleeper.waits().is_empty());
    let moved = x.chain.transitions();
    assert_eq!(moved.len(), 1);
    assert!(
        moved[0].reason.contains("rate limited"),
        "{}",
        moved[0].reason
    );

    let x = lane();
    x.primary.push(FakeResponse::new(401, "invalid x-api-key"));
    x.backup.push(FakeResponse::sse(&ok_stream("from backup")));
    let ev = events(&x.exec, &req("claude-opus-4-7"));
    assert_eq!(text_of(&ev), "from backup");
}

/// Whichever model fails last, the turn hears of the sign-in, by the provider's name: that is what
/// it waits for.
#[test]
fn a_refused_sign_in_is_what_a_lane_that_cannot_answer_reports() {
    let refused = || FakeResponse::new(401, "invalid x-api-key");
    for (first, second) in [(refused(), limited("2")), (limited("2"), refused())] {
        let x = lane();
        x.primary.push(first);
        x.backup.push(second);
        let error = fail(&x.exec, &req("claude-opus-4-7"));
        assert!(
            matches!(
                &error,
                ModelError::SignInRefused {
                    provider: Some(_),
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(x.sleeper.waits().is_empty(), "the turn does the waiting");
    }
}

#[test]
fn a_lane_limited_on_every_model_waits_for_the_soonest_and_answers() {
    let x = lane();
    x.primary.push(limited("2"));
    x.backup.push(limited("300"));
    // A fallback that is gone doesn't hide that the primary only needs a wait.
    x.primary.push(limited("3"));
    x.backup
        .push(FakeResponse::new(402, "credit balance too low"));
    x.primary.push(FakeResponse::sse(&ok_stream("made it")));
    let ev = events(&x.exec, &req("claude-opus-4-7"));
    assert_eq!(text_of(&ev), "made it");
    assert_eq!(x.sleeper.waits(), vec![2_000, 3_000]);
}

#[test]
fn a_lane_that_stays_limited_backs_off_within_one_shared_budget_then_says_so() {
    let x = lane();
    for _ in 0..40 {
        x.primary.push(limited("1"));
        x.backup.push(limited("1"));
    }
    let e = fail(&x.exec, &req("claude-opus-4-7"));
    let (waits, total) = (x.sleeper.waits(), x.sleeper.total_ms());
    assert_eq!(waits[..2], [1_000, 1_000]);
    assert!(waits[5..].iter().all(|w| (6_000..=8_000).contains(w)));
    assert!((112_000..=120_000).contains(&total), "{total}");
    let tries = waits.len() + 1;
    assert_eq!(x.primary.request_count(), tries);
    assert_eq!(x.backup.request_count(), tries);
    assert!(e.is_outage());
    assert_eq!(
        e.to_string(),
        format!(
            "provider unavailable: rate limited by the model provider, which asked for a 1 s \
             wait; gave up after {tries} tries over {} s",
            total / 1000
        )
    );
}

/// Answers as `inner` after `ms` on `clock`.
struct Slow {
    inner: Arc<dyn ModelExecutor>,
    clock: Arc<ManualClock>,
    ms: u64,
}

impl ModelExecutor for Slow {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        self.clock.advance(self.ms);
        self.inner.complete(r, c)
    }
}

/// 2026-12-24: one refusal took 126 s, which used up a budget that counted the attempts' time.
#[test]
fn slow_refusals_use_none_of_the_waiting_budget_and_each_says_how_long_it_took() {
    let t = Arc::new(FakeTransport::new());
    let clock = Arc::new(ManualClock::new(0));
    let sink = Arc::new(MemorySink::default());
    let sleeper = Arc::new(RecordingSleeper::advancing(clock.clone()));
    let slow = Arc::new(Slow {
        inner: Arc::new(anthropic(&t)),
        clock: clock.clone(),
        ms: 126_000,
    });
    let entry = FailoverEntry::new("outward", "anthropic", "claude-opus-4-7", slow);
    let chain = FailoverChain::new("outward", vec![entry], sink.clone(), clock.clone()).unwrap();
    let exec = RetryingExecutor::new(
        Arc::new(chain),
        RetryPolicy::default(),
        clock,
        Arc::new(SeqRng::default()),
        sleeper.clone(),
        sink.clone(),
    );
    for _ in 0..3 {
        t.push(limited("1"));
    }
    t.push(FakeResponse::sse(&ok_stream("made it")));
    let ev = events(&exec, &req("claude-opus-4-7"));
    assert_eq!(text_of(&ev), "made it");
    assert_eq!(sleeper.waits().len(), 3);
    let refused = attrs(&sink, "provider_failover_exhausted");
    assert_eq!(refused.len(), 3);
    assert!(refused.iter().all(|r| r["took_ms"] == json!(126_000)));
}

// --- Dropped streams never release a partial tool call ------------------------------------

#[test]
fn claude_stream_interruption_retries_only_the_unfinished_step() {
    use ouro_core::hooks::Hooks;
    use ouro_core::policy::{MemoryApprovalStore, PolicyEngine};
    use ouro_core::redact::SecretRedactor;
    use ouro_core::turn::{TurnConfig, TurnDeps, TurnOutcome, run_turn_streaming};
    use ouro_core::{Message, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};

    #[derive(Default)]
    struct Reads(Mutex<Vec<String>>);
    impl ToolExecutor for Reads {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![ToolDescriptor::new("read", "Read the result", json!({}))]
        }
        fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
            self.0.lock().unwrap().push(call.id.clone());
            ToolOutcome::ok("ready")
        }
    }

    for end in ["[DONE]\n\n", "[DONE]", "not JSON\n\n", "not JSON"] {
        let (wire, claude) = copilot(vec![]);
        let x = harness_for(wire, claude, RetryPolicy::default());
        x.transport.push(FakeResponse::sse(&sse(&[
            msg_start(),
            tool_start(0, "whole", "read"),
            tool_json(0, "{}"),
            block_stop(0),
            msg_delta("tool_use"),
            msg_stop(),
        ])));
        let mut second = vec![msg_start()];
        second.extend(text_block(0, "The result "));
        second.push(tool_start(1, "partial", "read"));
        second.push(tool_json(1, r#"{"path":"unfin"#));
        x.transport
            .push(FakeResponse::sse(&format!("{}data: {end}", sse(&second))).chunked(3));
        x.transport.push(FakeResponse::sse(&ok_stream("is ready.")));

        let reads = Reads::default();
        let deps = TurnDeps {
            model: &x.exec,
            tools: &reads,
            hooks: &Hooks::empty(),
            policy: &PolicyEngine::default(),
            approvals: &MemoryApprovalStore::default(),
            telemetry: x.sink.as_ref(),
            redactor: &SecretRedactor::new(),
            clock: x.clock.as_ref(),
            rng: &SeqRng::default(),
            cancel: &CancelToken::new(),
        };
        let mut seen = String::new();
        let outcome = run_turn_streaming(
            &deps,
            &TurnConfig::new("test", "chat", "outward", "claude-opus-4.7"),
            &mut Vec::new(),
            Message::user_text("Is it ready?"),
            &mut |delta| seen.push_str(delta),
        )
        .unwrap();
        assert_eq!(seen, "The result is ready.");
        assert!(matches!(outcome, TurnOutcome::Completed { text, steps: 2, .. } if text == seen));
        assert_eq!(*reads.0.lock().unwrap(), ["whole"]);
        assert_eq!(x.sleeper.waits().len(), 1);
        let retry = body(&x.transport, x.transport.request_count() - 1).to_string();
        assert!(retry.contains("The result ") && !retry.contains("unfin"));
    }
}

#[test]
fn claude_stream_done_with_a_stop_reason_finishes_once_even_at_eof() {
    let mut reply = vec![msg_start()];
    reply.extend(text_block(0, "All here."));
    reply.push(msg_delta("end_turn"));
    for end in ["[DONE]\n\ndata: ignored\n\n", "[DONE]"] {
        let body = format!("{}data: {end}", sse(&reply));
        let (_, model) = copilot(vec![("/v1/messages", FakeResponse::sse(&body).chunked(1))]);
        let got = events(&model, &req("claude-opus-4.7"));
        assert!(matches!(
            got.as_slice(),
            [ModelEvent::TextDelta(text), ModelEvent::Usage(usage), ModelEvent::Stop(StopReason::EndTurn)]
                if text == "All here." && usage.input_tokens == 5 && usage.output_tokens == 9
        ));
    }
}

#[test]
fn claude_stream_done_without_a_stop_reason_discards_even_a_closed_call() {
    let closed = sse(&[
        msg_start(),
        tool_start(0, "unconfirmed", "read"),
        tool_json(0, "{}"),
        block_stop(0),
    ]);
    for end in [
        "data: [DONE]".to_string(),
        format!("data: [DONE]\n\n{}", sse(&[msg_stop()])),
        format!("{}data: [DONE]", sse(&[msg_delta(" ")])),
    ] {
        let x = harness(RetryPolicy::default());
        x.transport
            .push(FakeResponse::sse(&format!("{closed}{end}")));
        x.transport
            .push(FakeResponse::sse(&ok_stream("Recovered.")));
        let got = events(&x.exec, &req("claude-opus-4-7"));
        assert!(tool_calls(&got).is_empty());
        assert_eq!(text_of(&got), "Recovered.");
        assert_eq!(body(&x.transport, 0), body(&x.transport, 1));
    }
}

#[test]
fn claude_stream_malformed_events_share_one_wait_budget_and_never_quote_data() {
    let x = harness(RetryPolicy {
        max_wait_ms: 500,
        ..RetryPolicy::default()
    });
    let mut ev = vec![msg_start()];
    ev.extend(text_block(0, "Checking."));
    x.transport.push(FakeResponse::sse(&format!(
        "{}data: private text\n\n",
        sse(&ev)
    )));
    x.transport.push(FakeResponse::sse("data: <private>\n\n"));
    let error = fail(&x.exec, &req("claude-opus-4-7"));
    assert!(error.is_outage(), "{error}");
    let said = error.to_string();
    assert!(
        said.contains("malformed stream event") && said.contains("9 bytes"),
        "{said}"
    );
    assert!(
        said.contains("markup") && !said.contains("private"),
        "{said}"
    );
    assert!(said.contains("gave up after 2 tries"), "{said}");
    assert_eq!(x.transport.request_count(), 2);
    assert_eq!(x.sleeper.waits().len(), 1);
}

#[test]
fn a_malformed_event_after_a_released_tool_never_replays_the_request() {
    let stream =
        include_str!("fixtures/chat_text_tool_calls.sse").replace("[DONE]", "private text");
    let (wire, chat) = copilot(vec![("/chat/completions", FakeResponse::sse(&stream))]);
    let x = harness_for(wire, chat, RetryPolicy::default());
    let (got, error) = drain(&x.exec, &req("gpt-4.1"));
    assert_eq!(tool_calls(&got).len(), 2);
    let error = error.unwrap();
    assert!(error.is_outage() && !error.to_string().contains("private"));
    assert!(x.sleeper.waits().is_empty());
}

fn assert_dropped(events: &[ModelEvent], error: Option<ModelError>, why: &str) {
    assert!(
        tool_calls(events).is_empty(),
        "{why}: a partial tool call escaped: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, ModelEvent::Stop(_))),
        "{why}: a dropped stream must not look finished"
    );
    let error = error.unwrap_or_else(|| panic!("{why}: expected an error"));
    assert!(error.is_outage(), "{why}: {error:?} is not retryable");
}

#[test]
fn anthropic_drop_mid_tool_json_is_a_retryable_outage() {
    let mut ev = vec![msg_start()];
    ev.extend(text_block(0, "Cleaning up."));
    ev.push(tool_start(1, "toolu_1", "shell"));
    ev.push(tool_json(1, r#"{"cmd": "rm -rf /tmp/bu"#));
    let between = sse(&ev);
    let mid_line = between[..between.len() - 12].to_string();
    for (label, body) in [("between events", &between), ("mid-line", &mid_line)] {
        for chunk in [1, 7, 64, 4_096] {
            let t = Arc::new(FakeTransport::new());
            t.push(FakeResponse::sse(body).chunked(chunk));
            let (got, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
            assert_eq!(text_of(&got), "Cleaning up.", "{label}/{chunk}");
            assert_dropped(&got, error, label);
        }
    }
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&mid_line));
    let (_, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
    assert!(matches!(error, Some(ModelError::Unavailable(m)) if m.contains("mid-event")));
}

#[test]
fn anthropic_tool_block_closed_but_message_unfinished_is_held_back() {
    let mut ev = tool_stream(&[r#"{"cmd":"#, r#""ls"}"#], "tool_use");
    ev.truncate(ev.len() - 2); // no message_delta, no message_stop
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&sse(&ev)));
    let (got, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
    assert_dropped(&got, error, "closed block, unfinished message");

    // Only the bare `message_stop` missing: every block closed, so the call is whole.
    let mut ev = tool_stream(&[r#"{"cmd":"ls"}"#], "tool_use");
    ev.pop();
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&sse(&ev)));
    let got = events(&anthropic(&t), &req("claude-opus-4-7"));
    assert_eq!(
        tool_calls(&got),
        vec![("shell".to_string(), json!({"cmd":"ls"}))]
    );
    assert_eq!(got.last(), Some(&ModelEvent::Stop(StopReason::ToolUse)));
}

#[test]
fn anthropic_max_tokens_gives_the_cut_call_as_text_and_refusal_drops_all() {
    let cut = |name: &str, got: &str| (name.to_string(), json!(got));
    // Cut mid-JSON: its input is what had arrived, and the truncation is still reported.
    for parts in [&[r#"{"path": "a"#][..], &[r#"{"path": "a"}"#][..]] {
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(&sse(&tool_stream(parts, "max_tokens"))));
        let got = events(&anthropic(&t), &req("claude-opus-4-7"));
        assert_eq!(
            tool_calls(&got),
            [cut("shell", parts[0])],
            "{parts:?}: {got:?}"
        );
        assert_eq!(got.last(), Some(&ModelEvent::Stop(StopReason::MaxTokens)));
    }
    // Two calls, the second cut: the first, whole, still runs.
    let mut ev = vec![msg_start(), tool_start(0, "toolu_1", "read")];
    ev.push(tool_json(0, r#"{"path":"a.txt"}"#));
    ev.push(block_stop(0));
    ev.push(tool_start(1, "toolu_2", "read"));
    ev.push(tool_json(1, r#"{"path":"b."#));
    // The cut block may be closed or left open.
    for end in [&[block_stop(1)][..], &[]] {
        let end = [end, &[msg_delta("max_tokens"), msg_stop()]].concat();
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(&sse(&[&ev[..], &end[..]].concat())));
        let got = events(&anthropic(&t), &req("claude-opus-4-7"));
        assert_eq!(
            tool_calls(&got),
            [
                ("read".to_string(), json!({"path":"a.txt"})),
                cut("read", r#"{"path":"b."#)
            ]
        );
        assert_eq!(got.last(), Some(&ModelEvent::Stop(StopReason::MaxTokens)));
    }

    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&sse(&tool_stream(
        &[r#"{"cmd":"ls"}"#],
        "refusal",
    ))));
    let (got, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
    assert!(tool_calls(&got).is_empty());
    assert_eq!(error, Some(ModelError::Refused("refusal".into())));
}

#[test]
fn anthropic_open_tool_block_at_message_stop_is_an_outage_and_bad_json_is_invalid() {
    let mut ev = vec![msg_start(), tool_start(0, "toolu_1", "shell")];
    ev.push(tool_json(0, r#"{"cmd":"l"#));
    ev.extend([msg_delta("tool_use"), msg_stop()]);
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&sse(&ev)));
    let (got, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
    assert_dropped(&got, error, "open block at message_stop");

    // A finished message whose arguments are not JSON is the provider's error, not an outage.
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&sse(&tool_stream(
        &["{not json"],
        "tool_use",
    ))));
    let (got, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
    assert!(tool_calls(&got).is_empty());
    assert!(matches!(error, Some(ModelError::Invalid(m)) if m.contains("tool `shell`")));
}

fn r_call(call_id: &str, args: &str, status: Option<&str>) -> Value {
    let mut item = json!({"type":"function_call","id":format!("fc_{call_id}"),
                          "call_id":call_id,"name":"shell","arguments":args});
    if let Some(s) = status {
        item["status"] = json!(s);
    }
    json!({"type":"response.output_item.done","item":item})
}

fn r_text(text: &str) -> Value {
    json!({"type":"response.output_text.delta","delta":text})
}

fn r_completed() -> Value {
    json!({"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":3}}})
}

fn r_incomplete(reason: &str) -> Value {
    json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":reason},
           "usage":{"input_tokens":5,"output_tokens":3}}})
}

fn responses(t: &Arc<FakeTransport>) -> OpenAiResponsesProvider {
    OpenAiResponsesProvider::new(ResponsesConfig::openai("test-key"), t.clone())
}

#[test]
fn responses_drop_before_completed_never_releases_a_call() {
    let ev = [
        r_text("On it."),
        r_call("c1", r#"{"cmd":"ls"}"#, Some("completed")),
    ];
    let between = sse(&ev);
    let mid_line = between[..between.len() - 9].to_string();
    for (label, body) in [("between events", &between), ("mid-line", &mid_line)] {
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(body).chunked(5));
        let (got, error) = drain(&responses(&t), &req("gpt-5"));
        assert_eq!(text_of(&got), "On it.", "{label}");
        assert_dropped(&got, error, label);
    }
}

#[test]
fn responses_release_only_whole_calls() {
    let run = |ev: &[Value]| {
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(&sse(ev)));
        drain(&responses(&t), &req("gpt-5"))
    };
    // Completed: every call but one the response marks incomplete.
    let (got, error) = run(&[
        r_call("c1", r#"{"cmd":"ls"}"#, Some("completed")),
        r_call("c2", r#"{"cmd":"pw"#, Some("incomplete")),
        r_call("c3", "", None),
        r_completed(),
    ]);
    assert!(error.is_none());
    assert_eq!(
        tool_calls(&got),
        vec![
            ("shell".to_string(), json!({"cmd":"ls"})),
            ("shell".to_string(), json!({}))
        ]
    );
    assert_eq!(got.last(), Some(&ModelEvent::Stop(StopReason::ToolUse)));
    // Nothing whole left to run: the turn simply ended.
    let (got, _) = run(&[r_call("c2", r#"{"cmd""#, Some("incomplete")), r_completed()]);
    assert_eq!(got.last(), Some(&ModelEvent::Stop(StopReason::EndTurn)));
    // Completed but not JSON: the provider's error.
    let (_, error) = run(&[r_call("c1", "{nope", Some("completed")), r_completed()]);
    assert!(matches!(error, Some(ModelError::Invalid(m)) if m.contains("tool `shell`")));
    // Cut by max_output_tokens: only calls marked completed with whole arguments run.
    let begun = |id: &str| {
        let mut ev = r_call(id, "", Some("in_progress"));
        ev["type"] = json!("response.output_item.added");
        ev
    };
    let (got, error) = run(&[
        begun("c1"),
        r_call("c1", r#"{"cmd":"ls"}"#, Some("completed")),
        r_call("c2", "{nope", Some("completed")),
        r_call("c3", r#"{"cmd":"ls"}"#, None),
        r_call("c4", r#"{"cmd":"l"#, Some("incomplete")),
        begun("c5"),
        json!({"type":"response.function_call_arguments.delta","delta":"{\"cm"}),
        json!({"type":"response.function_call_arguments.delta","delta":"d"}),
        r_incomplete("max_output_tokens"),
    ]);
    assert!(error.is_none());
    let mut expected = vec![("shell".to_string(), json!({"cmd":"ls"}))];
    let cut = ["{nope", r#"{"cmd":"ls"}"#, r#"{"cmd":"l"#, r#"{"cmd"#];
    expected.extend(cut.map(|got| ("shell".to_string(), json!(got))));
    assert_eq!(tool_calls(&got), expected);
    assert_eq!(got.last(), Some(&ModelEvent::Stop(StopReason::MaxTokens)));
    // Stopped by a content filter: nothing runs.
    let (got, error) = run(&[
        r_call("c1", r#"{"cmd":"ls"}"#, Some("completed")),
        r_incomplete("content_filter"),
    ]);
    assert!(tool_calls(&got).is_empty());
    assert_eq!(error, Some(ModelError::Refused("content_filter".into())));
}

#[test]
fn large_http_policy_decisions_do_not_become_repairable_requests() {
    let rejected = format!(
        r#"{{"error":{{"message":"{}","code":"content_policy_violation"}}}}"#,
        "x".repeat(64 * 1024)
    );
    for status in [400, 403, 422] {
        let t = Arc::new(FakeTransport::new());
        for body in [&rejected[..], r#"{"error":{"message":"interrupted"#] {
            t.push(FakeResponse::new(status, body).chunked(4096));
            let (got, error) = drain(&responses(&t), &req("gpt-5"));
            assert!(got.is_empty());
            if body == rejected {
                assert_eq!(
                    error,
                    Some(ModelError::Refused(
                        ouro_core::Refusal::from("content_policy_violation")
                            .with(ouro_core::Said::Provider("x".repeat(64 * 1024)))
                    ))
                );
            } else {
                assert!(matches!(error, Some(ModelError::Invalid(_))), "{error:?}");
            }
        }
        assert_eq!(t.request_count(), 2);
    }
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::new(
        400,
        &format!(r#"{{"message":"{}"}}"#, "x".repeat(1024 * 1024)),
    ));
    let (_, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
    assert!(matches!(error, Some(ModelError::Invalid(_))), "{error:?}");
}

#[test]
fn plain_json_refusal_after_a_large_field_never_falls_back() {
    let t = Arc::new(FakeTransport::new());
    let body = json!({"content":"x".repeat(64 * 1024),"stop_reason":"refusal"}).to_string();
    t.push(FakeResponse::new(200, &body));
    let (events, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
    assert!(events.is_empty());
    assert_eq!(error, Some(ModelError::Refused("refusal".into())));
    let oversized = json!({"unrelated":"x".repeat(1024 * 1024)}).to_string();
    t.push(FakeResponse::new(200, &oversized));
    let (_, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
    let error = error.unwrap();
    assert!(matches!(error, ModelError::Invalid(_)));
    assert!(!error.fails_over() && !ouro_providers::retry::is_retryable(&error));
    assert_eq!(t.request_count(), 2);
}

#[test]
fn structured_refusals_survive_http_and_plain_json_without_reclassifying_auth_or_outages() {
    let rejected =
        r#"{"error":{"code":"content_policy_violation","reason":"do not copy this sentence"}}"#;
    for (status, body) in [
        (403, rejected),
        (200, rejected),
        (200, "{\n\"stop_reason\":\"refusal\"\n}"),
        (200, r#"{"choices":[{"message":{"refusal":"PRIVATE"}}]}"#),
        (
            200,
            r#"{"output":[{"type":"message","content":[{"type":"refusal","refusal":"PRIVATE"}]}]}"#,
        ),
    ] {
        let wire = Arc::new(FakeTransport::new());
        wire.push(FakeResponse::new(status, body).chunked(3));
        let (events, error) = drain(&anthropic(&wire), &req("claude-opus-4-7"));
        assert!(events.is_empty());
        assert!(
            matches!(error, Some(ModelError::Refused(ref why)) if why == "refusal" || why == "content_policy_violation"),
            "{error:?}"
        );
        assert_eq!(wire.request_count(), 1);
    }
    assert!(matches!(
        map_http_error_at(403, &[], "refusal", 0),
        ModelError::Invalid(_)
    ));
    assert!(matches!(
        map_http_error_at(403, &h(&[("retry-after", "1")]), "slow down", 0),
        ModelError::RateLimited { .. }
    ));
    assert!(matches!(
        map_http_error_at(503, &[], rejected, 0),
        ModelError::Unavailable(_)
    ));
}

/// The categories in the provider's docs, one it may add later, and none at all: which of these it
/// was is the only thing that tells anyone afterwards why a turn was refused.
#[test]
fn a_refusal_keeps_the_category_the_provider_gave() {
    for (category, other, kept) in [
        (json!("cyber"), json!(null), "cyber"),
        (json!("bio"), json!(null), "bio"),
        (json!("frontier_llm"), json!(null), "frontier_llm"),
        (
            json!("reasoning_extraction"),
            json!(null),
            "reasoning_extraction",
        ),
        (json!("general_harms"), json!(null), "general_harms"),
        (json!("cryptanalysis"), json!(null), "cryptanalysis"),
        (json!("PRIVATE new one"), json!(null), "unlisted_category"),
        // A code elsewhere doesn't stand in for the category it gave, only for a missing one.
        (
            json!("PRIVATE new one"),
            json!("policy"),
            "unlisted_category",
        ),
        (json!(null), json!("policy"), "policy"),
        (json!(null), json!(null), "no_category"),
        // It gave a reason nobody here can read, which isn't the same as giving none.
        (json!(null), json!("PRIVATE new one"), "refusal"),
    ] {
        let event = json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":
            {"type":"refusal","category":category,"explanation":"PRIVATE"},"reason":other}});
        let body = format!("data: {event}\n\n");
        let (_, executor) = copilot(vec![("/v1/messages", FakeResponse::sse(&body))]);
        let (_, error) = drain(&executor, &req("claude-opus-4.7"));
        let notice = ouro_core::Said::Provider("PRIVATE".into());
        let why = ouro_core::Refusal::from(kept).with(notice);
        assert!(!format!("{why:?}").contains("PRIVATE"), "logs get no words");
        assert_eq!(error, Some(ModelError::Refused(why)));
        assert_eq!(ModelError::refusal_category(kept), Some(kept));
    }
}

/// A category that came beside another maker's code and that nobody here knows isn't "gave none".
#[test]
fn a_category_nobody_knows_is_kept_apart_from_none_wherever_it_came() {
    let body = |category: &str| {
        json!({"error":{"code":"content_policy_violation","category":category}}).to_string()
    };
    for (given, kept) in [
        ("PRIVATE new one", "unlisted_category"),
        ("general_harms", "general_harms"),
        (" ", "content_policy_violation"),
    ] {
        let got = map_http_error_at(400, &[], &body(given), 0);
        assert_eq!(got, ModelError::Refused(kept.into()), "{given}");
    }
}

/// The whole way over the wire: each block names the next model this sign-in lists, another maker's
/// too, and only the model changes. OpenAI's refusal, which never has a category, goes on to xAI.
/// When nobody is left, the usual model's block stands and everyone asked is named.
#[test]
fn a_blocked_request_is_asked_again_of_the_next_models_with_only_the_model_changed() {
    let model = |id: &str, vendor: &str, path: &str| {
        json!({"id": id, "vendor": vendor, "model_picker_enabled": true,
            "model_picker_category": "powerful", "supported_endpoints": [path],
            "capabilities": {"supports": {"tool_calls": true}}})
    };
    let listed = json!({"data": [
        model("claude-opus-5.6", "Anthropic", "/v1/messages"),
        model("claude-opus-5", "Anthropic", "/v1/messages"),
        model("gpt-6.3-astra", "OpenAI", "/responses"),
        model("grok-4.7", "xAI", "/chat/completions"),
    ]});
    let block = json!({"type":"message_delta","delta":{"stop_reason":"refusal",
        "stop_details":{"type":"refusal","category":"cyber"}}});
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, &listed.to_string()));
    t.route(
        "/v1/messages",
        FakeResponse::sse(&format!("data: {block}\n\n")),
    );
    let no = json!({"type":"response.refusal.done","refusal":"PRIVATE"});
    let no = format!("data: {no}\n\n");
    t.route("/responses", FakeResponse::sse(&no));
    let said = json!({"choices":[{"delta":{"content":"Fine."},"finish_reason":"stop"}]});
    let answer = format!("data: {said}\n\ndata: [DONE]\n\n");
    t.route("/chat/completions", FakeResponse::sse(&answer));
    let clock = Arc::new(ManualClock::new(1_000));
    let p = CopilotProvider::new(CopilotConfig::new("test-key"), t.clone(), clock);
    let mut request = req("claude-opus-5.6");
    let mut order = Vec::new();
    let got = loop {
        let (got, error) = drain(&p, &request);
        match error {
            Some(ModelError::RefusedForNow { category, fallback }) => {
                assert_eq!(category, "cyber");
                order.push(fallback.to.clone());
                request.fallback = Some(*fallback);
            }
            None => break got,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(order, ["claude-opus-5", "gpt-6.3-astra", "grok-4.7"]);
    assert!(
        got.contains(&ModelEvent::TextDelta("Fine.".into())),
        "{got:?}"
    );
    let asked: Vec<Value> = (t.requests().iter())
        .filter(|r| r.url.contains("/v1/messages"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(asked.len(), 2);
    for part in ["messages", "system", "tools"] {
        assert_eq!(asked[0][part], asked[1][part], "{part}");
    }
    // Another model never answers under this one's name.
    request.model = "gpt-5".into();
    let (_, error) = drain(&p, &request);
    assert!(
        matches!(error, Some(ModelError::UnsupportedModel(_))),
        "{error:?}"
    );
}

/// A model writes its refusal a piece at a time. All of it is kept, and a response that breaks off
/// in the middle is still a refusal, never an outage that asks the same model again.
#[test]
fn a_refusal_written_in_pieces_is_kept_whole_and_survives_a_break() {
    let chat = |choice: Value| json!({"choices":[choice]});
    let piece = |words: &str| json!({"type":"response.refusal.delta","delta":words});
    for (model, path, pieces, end) in [
        (
            "gpt-4.1",
            "/chat/completions",
            [
                chat(json!({"delta":{"refusal":"I can't "}})),
                chat(json!({"delta":{"refusal":"do that."}})),
            ],
            chat(json!({"delta":{},"finish_reason":"stop"})),
        ),
        (
            "gpt-5",
            "/responses",
            [piece("I can't "), piece("do that.")],
            json!({"type":"response.refusal.done","refusal":"I can't do that."}),
        ),
    ] {
        let begun: String = pieces.iter().map(|p| format!("data: {p}\n\n")).collect();
        for rest in [
            format!("data: {end}\n\n"),
            String::new(),
            "data: {bad\n\n".into(),
            "data: [DONE]\n\n".into(),
            "data: {\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n".into(),
            "data: {\"error\":{\"code\":\"content_filter\",\"message\":\"filtered\"}}\n\n".into(),
        ] {
            let body = format!("{begun}{rest}");
            let (_, executor) = copilot(vec![(path, FakeResponse::sse(&body))]);
            let (got, error) = drain(&executor, &req(model));
            assert!(got.is_empty(), "{got:?}");
            let Some(ModelError::Refused(why)) = error else {
                panic!("{model} {rest}: {error:?}");
            };
            let category = match rest.contains("content_filter") {
                true => "content_filter",
                false => "refusal",
            };
            let own = ouro_core::Said::Model("I can't do that.".into());
            assert_eq!((&*why, why.said()), (category, Some(&own)));
        }
    }
}

#[test]
fn an_explicit_refusal_beats_tool_release_text_and_a_later_stream_failure() {
    for (model, path, event) in [
        (
            "claude-opus-4.7",
            "/v1/messages",
            json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"category":"safety"}}}),
        ),
        (
            "gpt-4.1",
            "/chat/completions",
            json!({"choices":[{"delta":{"refusal":"PRIVATE","content":"PRIVATE"},"finish_reason":"stop"}]}),
        ),
        (
            "gpt-4.1",
            "/chat/completions",
            json!({"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"{"}}]},"finish_reason":"content_filter"}]}),
        ),
        (
            "gpt-5",
            "/responses",
            json!({"type":"response.refusal.delta","delta":"PRIVATE"}),
        ),
        (
            "gpt-5",
            "/responses",
            json!({"type":"response.refusal.done","refusal":"PRIVATE"}),
        ),
        (
            "gpt-5",
            "/responses",
            json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"refusal","refusal":"PRIVATE"}]}]}}),
        ),
    ] {
        let body = format!("data: {event}\n\ndata: {{bad");
        let (_, executor) = copilot(vec![(path, FakeResponse::sse(&body))]);
        let (got, error) = drain(&executor, &req(model));
        assert!(got.is_empty(), "{got:?}");
        let Some(ModelError::Refused(why)) = error else {
            panic!("expected refusal for {model}: {error:?}");
        };
        assert!(!why.contains("PRIVATE"));
        if model == "claude-opus-4.7" {
            assert_eq!(why, "safety");
        }
    }
    let body = r#"{"error":{"code":"content_policy_violation","message":"PRIVATE"}}"#;
    let refusal = map_http_error_at(400, &[], body, 0);
    let notice = ouro_core::Said::Provider("PRIVATE".into());
    let why = ouro_core::Refusal::from("content_policy_violation").with(notice);
    assert_eq!(refusal, ModelError::Refused(why));
    assert!(!refusal.fails_over() && !refusal.is_outage());
    assert!(matches!(
        map_http_error_at(429, &[], body, 0),
        ModelError::RateLimited { .. }
    ));
    assert!(matches!(
        map_http_error_at(400, &[], "refusal", 0),
        ModelError::InvalidRequest(_)
    ));
    assert!(matches!(
        map_stream_error("invalid_request_error", "refusal"),
        ModelError::InvalidRequest(_)
    ));
}

/// What the turn loop makes of a stream: the response, and the text it streamed to the person
/// (`collect_response_streaming` stops streaming once a tool call arrives).
fn collected(exec: &dyn ModelExecutor, r: &ModelRequest) -> (ModelResponse, String) {
    let stream = exec.complete(r, &CancelToken::new()).unwrap();
    let mut streamed = String::new();
    let response = collect_response_streaming(stream, |d| streamed.push_str(d)).unwrap();
    (response, streamed)
}

#[test]
fn text_after_a_held_tool_call_keeps_its_place() {
    let expected = vec![
        ContentBlock::text("Checking."),
        ContentBlock::tool_use("call_1", "shell", json!({"cmd":"ls"})),
        ContentBlock::text("Then I'll report."),
    ];

    // Anthropic: text, a tool call, then more text in the same message.
    let mut ev = vec![msg_start()];
    ev.extend(text_block(0, "Checking."));
    ev.push(tool_start(1, "call_1", "shell"));
    ev.push(tool_json(1, r#"{"cmd":"ls"}"#));
    ev.push(block_stop(1));
    ev.extend(text_block(2, "Then I'll report."));
    ev.extend([msg_delta("tool_use"), msg_stop()]);
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&sse(&ev)));
    let (response, streamed) = collected(&anthropic(&t), &req("claude-opus-4-7"));
    assert_eq!(response.blocks, expected);
    assert_eq!(response.stop, StopReason::ToolUse);
    assert_eq!(
        streamed, "Checking.",
        "text after a tool call is not streamed"
    );
    // Dropped after the call: neither the call nor the text after it is released.
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&sse(&ev[..ev.len() - 3])));
    let (got, error) = drain(&anthropic(&t), &req("claude-opus-4-7"));
    assert_eq!(text_of(&got), "Checking.");
    assert_dropped(&got, error, "anthropic, text after a call");

    // Responses, with and without the `output_item.added` that opens the call.
    let added = json!({"type":"response.output_item.added",
                       "item":{"type":"function_call","call_id":"call_1","name":"shell"}});
    for opened in [true, false] {
        let mut ev = vec![r_text("Checking.")];
        if opened {
            ev.push(added.clone());
        }
        ev.extend([
            r_call("call_1", r#"{"cmd":"ls"}"#, Some("completed")),
            r_text("Then I'll report."),
            r_completed(),
        ]);
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(&sse(&ev)));
        let (response, streamed) = collected(&responses(&t), &req("gpt-5"));
        assert_eq!(response.blocks, expected, "opened: {opened}");
        assert_eq!(response.stop, StopReason::ToolUse);
        assert_eq!(streamed, "Checking.");
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(&sse(&ev[..ev.len() - 1])));
        let (got, error) = drain(&responses(&t), &req("gpt-5"));
        assert_eq!(text_of(&got), "Checking.");
        assert_dropped(&got, error, "responses, text after a call");
    }
    // A call that never ran leaves only its text, and the turn ends rather than waiting on it.
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&sse(&[
        r_call("call_1", r#"{"cmd""#, Some("incomplete")),
        r_text("Nothing to run."),
        r_completed(),
    ])));
    let got = events(&responses(&t), &req("gpt-5"));
    assert!(tool_calls(&got).is_empty());
    assert_eq!(text_of(&got), "Nothing to run.");
    assert_eq!(got.last(), Some(&ModelEvent::Stop(StopReason::EndTurn)));
}

#[test]
fn chat_drop_mid_event_is_an_outage_too() {
    let first = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function",
        "function":{"name":"shell","arguments":"{\"cmd\":"}}]}}]});
    let body = format!(
        "data: {first}\n\ndata: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":\"\\\"l"
    );
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&body));
    let p = OpenAiCompatibleProvider::new(OpenAiCompatConfig::openai("test-key"), t.clone());
    let (got, error) = drain(&p, &req("gpt-4.1"));
    assert_dropped(&got, error, "chat mid-line");
}

const COPILOT_MODELS: &str = r#"{"data":[
 {"id":"claude-opus-4.7","capabilities":{"limits":{"max_context_window_tokens":200000,"max_output_tokens":64000},"supports":{"tool_calls":true,"vision":true}},"supported_endpoints":["/v1/messages"]},
 {"id":"claude-sonnet-4.5","capabilities":{"limits":{"max_context_window_tokens":200000,"max_output_tokens":64000},"supports":{"tool_calls":true,"vision":true}},"supported_endpoints":["/v1/messages"]},
 {"id":"gpt-5","capabilities":{"limits":{"max_context_window_tokens":400000,"max_output_tokens":128000},"supports":{"tool_calls":true,"vision":true,"reasoning_effort":["low","medium","high"]}},"supported_endpoints":["/responses"]},
 {"id":"gpt-4.1","capabilities":{"limits":{"max_context_window_tokens":1047576,"max_output_tokens":32768},"supports":{"tool_calls":true,"vision":true}},"supported_endpoints":["/chat/completions"]}
]}"#;

fn copilot(routes: Vec<(&str, FakeResponse)>) -> (Arc<FakeTransport>, CopilotProvider) {
    let t = Arc::new(FakeTransport::new());
    t.route("/models", FakeResponse::new(200, COPILOT_MODELS));
    for (path, response) in routes {
        t.route(path, response);
    }
    let p = CopilotProvider::new(
        CopilotConfig::new("test-key"),
        t.clone(),
        Arc::new(ManualClock::new(1_000)),
    );
    (t, p)
}

#[test]
fn copilot_routes_drop_mid_tool_call_as_outages() {
    let mut ev = vec![msg_start(), tool_start(0, "toolu_1", "shell")];
    ev.push(tool_json(0, r#"{"cmd":"rm -r"#));
    let messages_body = sse(&ev);
    let (_, p) = copilot(vec![(
        "/v1/messages",
        FakeResponse::sse(&messages_body).chunked(3),
    )]);
    let (got, error) = drain(&p, &req("claude-opus-4.7"));
    assert_dropped(&got, error, "copilot messages");

    let responses_body = sse(&[r_call("c1", r#"{"cmd":"ls"}"#, Some("completed"))]);
    let cut = responses_body[..responses_body.len() - 4].to_string();
    let (_, p) = copilot(vec![("/responses", FakeResponse::sse(&cut))]);
    let (got, error) = drain(&p, &req("gpt-5"));
    assert_dropped(&got, error, "copilot responses");
}

#[test]
fn copilot_rate_limit_403_is_retryable_not_an_auth_failure() {
    let limited = FakeResponse::new(
        403,
        r#"{"message":"You have exceeded a secondary rate limit."}"#,
    )
    .with_header("retry-after", "30");
    let (t, p) = copilot(vec![("/chat/completions", limited)]);
    let e = fail(&p, &req("gpt-4.1"));
    assert_eq!(
        e,
        ModelError::RateLimited {
            retry_after_ms: Some(30_000)
        }
    );
    assert_eq!(
        t.requests()
            .iter()
            .filter(|r| r.url.contains("/chat/completions"))
            .count(),
        1
    );
}

// --- Effort and thinking parity -----------------------------------------------------------

fn sent_to_anthropic(r: &ModelRequest, config: AnthropicConfig) -> HttpRequest {
    let t = Arc::new(FakeTransport::new());
    t.push(FakeResponse::sse(&ok_stream("ok")));
    events(&AnthropicProvider::new(config, t.clone()), r);
    t.last_request().unwrap()
}

fn anthropic_body(r: &ModelRequest) -> Value {
    sent_to_anthropic(r, AnthropicConfig::new("test-key"))
        .body_json()
        .unwrap()
}

fn with(
    model: &str,
    effort: Option<Effort>,
    thinking: Option<(bool, Option<u32>)>,
) -> ModelRequest {
    let mut r = req(model);
    r.effort = effort;
    r.thinking = thinking.map(|(adaptive, budget_tokens)| ThinkingConfig {
        adaptive,
        budget_tokens,
    });
    r
}

const ADAPTIVE: Option<(bool, Option<u32>)> = Some((true, None));

fn budget(tokens: u32) -> Option<(bool, Option<u32>)> {
    Some((false, Some(tokens)))
}

#[test]
fn anthropic_effort_follows_each_models_ladder() {
    let cases = [
        ("claude-opus-4-7", Effort::Xhigh, Some("xhigh")),
        ("claude-opus-4-7", Effort::Max, Some("max")),
        ("claude-opus-4-8", Effort::Xhigh, Some("xhigh")),
        ("claude-opus-5-5", Effort::Low, Some("low")),
        ("claude-haiku-5-5", Effort::Xhigh, Some("xhigh")),
        ("claude-fable-5-2", Effort::Medium, Some("medium")),
        (
            "us.anthropic.claude-opus-4-7-v1:0",
            Effort::Xhigh,
            Some("xhigh"),
        ),
        ("claude-opus-4-6", Effort::Xhigh, Some("high")),
        ("claude-opus-4-6", Effort::Max, Some("max")),
        ("claude-sonnet-4-6", Effort::Xhigh, Some("high")),
        ("claude-opus-4-5-20251101", Effort::Max, Some("high")),
        ("claude-opus-4-5", Effort::Low, Some("low")),
        // No effort parameter at all: sending one is a 400.
        ("claude-sonnet-4-5-20250929", Effort::High, None),
        ("claude-haiku-4-5", Effort::Low, None),
        ("claude-opus-4-1-20250805", Effort::High, None),
        ("claude-sonnet-4-20250514", Effort::High, None),
        ("claude-3-7-sonnet-20250219", Effort::High, None),
    ];
    for (model, effort, want) in cases {
        let b = anthropic_body(&with(model, Some(effort), None));
        assert_eq!(
            b.pointer("/output_config/effort").and_then(Value::as_str),
            want,
            "{model} {effort:?}"
        );
    }
}

#[test]
fn opus_4_5_effort_carries_its_beta_header() {
    let r = with("claude-opus-4-5", Some(Effort::High), None);
    let sent = sent_to_anthropic(&r, AnthropicConfig::new("test-key"));
    assert_eq!(sent.header("anthropic-beta"), Some("effort-2025-11-24"));
    let mut config = AnthropicConfig::new("test-key");
    config.betas = vec!["tool-search-tool-2025-10-19".into()];
    let sent = sent_to_anthropic(&r, config.clone());
    assert_eq!(
        sent.header("anthropic-beta"),
        Some("tool-search-tool-2025-10-19,effort-2025-11-24")
    );
    config.betas = vec!["effort-2025-11-24".into()];
    let sent = sent_to_anthropic(&r, config);
    assert_eq!(
        sent.header("anthropic-beta"),
        Some("effort-2025-11-24"),
        "no duplicate"
    );
    // GA from 4.6 on, and nothing to unlock without an effort.
    let sent = sent_to_anthropic(
        &with("claude-opus-4-6", Some(Effort::High), None),
        AnthropicConfig::new("test-key"),
    );
    assert_eq!(sent.header("anthropic-beta"), None);
    let sent = sent_to_anthropic(
        &with("claude-opus-4-5", None, None),
        AnthropicConfig::new("test-key"),
    );
    assert_eq!(sent.header("anthropic-beta"), None);
}

#[test]
fn anthropic_thinking_takes_the_shape_each_model_accepts() {
    let thinking = |r: &ModelRequest| anthropic_body(r).get("thinking").cloned();
    let effort = |r: &ModelRequest| {
        anthropic_body(r)
            .pointer("/output_config/effort")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    // 4.7 and later reject `budget_tokens`: adaptive, with the budget's effort.
    for model in [
        "claude-opus-4-7",
        "claude-sonnet-5",
        "claude-fable-5-2",
        "claude-mythos-preview",
    ] {
        let r = with(model, None, budget(8_000));
        assert_eq!(thinking(&r), Some(json!({"type":"adaptive"})), "{model}");
        assert_eq!(effort(&r).as_deref(), Some("medium"), "{model}");
    }
    assert_eq!(
        effort(&with("claude-opus-4-7", None, budget(2_048))).as_deref(),
        Some("low")
    );
    assert_eq!(
        effort(&with("claude-opus-4-7", None, budget(32_000))).as_deref(),
        Some("high")
    );
    // An effort asked for outright wins over the budget's.
    assert_eq!(
        effort(&with("claude-opus-4-7", Some(Effort::Xhigh), budget(2_048))).as_deref(),
        Some("xhigh")
    );
    // Adaptive asked of a 4.7 model adds no effort of its own.
    assert_eq!(effort(&with("claude-opus-4-7", None, ADAPTIVE)), None);

    // Before 4.6 only `budget_tokens`: adaptive becomes half of a limit the lane set, else half of
    // the default one however much more the model can write. Budgets clamp to
    // [1024, max_tokens - 1], and no room for 1024 leaves thinking off.
    // (Claude 3.x caps max_tokens at 8192, so half of it is 4096.)
    for (model, half) in [
        ("claude-sonnet-4-5", 8_192),
        ("claude-haiku-4-5-20251001", 8_192),
        ("claude-3-7-sonnet-latest", 4_096),
    ] {
        assert_eq!(
            thinking(&with(model, None, ADAPTIVE)),
            Some(json!({"type":"enabled","budget_tokens":half})),
            "{model}"
        );
        assert_eq!(effort(&with(model, None, ADAPTIVE)), None, "{model}");
    }
    assert_eq!(
        thinking(&with("claude-sonnet-4-5", None, budget(500))),
        Some(json!({"type":"enabled","budget_tokens":1_024}))
    );
    assert_eq!(
        thinking(&with("claude-sonnet-4-5", None, budget(100_000))),
        Some(json!({"type":"enabled","budget_tokens":63_999}))
    );
    let mut set = with("claude-sonnet-4-5", None, ADAPTIVE);
    set.max_tokens = Some(40_000);
    assert_eq!(
        thinking(&set),
        Some(json!({"type":"enabled","budget_tokens":20_000}))
    );
    let mut tight = with("claude-haiku-4-5", None, ADAPTIVE);
    tight.max_tokens = Some(1_024);
    assert_eq!(thinking(&tight), None);
    let mut roomy = with("claude-haiku-4-5", None, Some((false, None)));
    roomy.max_tokens = Some(1_025);
    assert_eq!(
        thinking(&roomy),
        Some(json!({"type":"enabled","budget_tokens":1_024}))
    );

    // 4.6 takes either, as asked; an unrecognized id is sent as asked too.
    for model in ["claude-opus-4-6", "claude-sonnet-4-6", "claude-test"] {
        assert_eq!(
            thinking(&with(model, None, ADAPTIVE)),
            Some(json!({"type":"adaptive"})),
            "{model}"
        );
        assert_eq!(
            thinking(&with(model, None, budget(4_096))),
            Some(json!({"type":"enabled","budget_tokens":4_096})),
            "{model}"
        );
    }
}

#[test]
fn claude_ids_parse_in_every_form() {
    const ALL: &[&str] = &["low", "medium", "high", "xhigh", "max"];
    const FOUR_SIX: &[&str] = &["low", "medium", "high", "max"];
    let cases: [(&str, Option<&[&str]>); 16] = [
        ("claude-opus-4-7", Some(ALL)),
        ("CLAUDE-OPUS-4-7", Some(ALL)),
        ("claude-opus-5.5", Some(ALL)),
        ("claude-mythos-preview", Some(ALL)),
        ("anthropic/claude-sonnet-4.6", Some(FOUR_SIX)),
        ("claude-opus-4-6[1m]", Some(FOUR_SIX)),
        ("claude-opus-4-5-20251101", Some(&["low", "medium", "high"])),
        ("claude-sonnet-4-5@20250929", Some(&[])),
        ("us.anthropic.claude-opus-4-1-20250805-v1:0", Some(&[])),
        ("claude-opus-41", Some(&[])),
        ("claude-sonnet-4-20250514", Some(&[])),
        ("claude-3-7-sonnet-latest", Some(&[])),
        ("claude-test", None),
        ("claude-2.1", None),
        ("claude-opus-latest", None),
        ("gpt-5", None),
    ];
    for (model, want) in cases {
        assert_eq!(anthropic_effort_levels(model), want, "{model}");
    }
    assert_eq!(anthropic_effort(Effort::Xhigh, "claude-test"), "xhigh");
    assert_eq!(anthropic_effort(Effort::Max, "claude-sonnet-4-5"), "high");
    assert_eq!(
        anthropic_effort(Effort::Medium, "claude-sonnet-4-5"),
        "medium"
    );
}

#[test]
fn effort_and_thinking_map_the_same_way_across_all_three_providers() {
    let (t, copilot_p) = copilot(vec![
        ("/v1/messages", FakeResponse::sse(&ok_stream("ok"))),
        (
            "/responses",
            FakeResponse::sse(&sse(&[r_text("ok"), r_completed()])),
        ),
    ]);
    let via_copilot = |r: &ModelRequest| {
        events(&copilot_p, r);
        t.last_request().unwrap().body_json().unwrap()
    };
    let via_responses = |r: &ModelRequest| {
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::sse(&sse(&[r_text("ok"), r_completed()])));
        events(&responses(&t), r);
        t.last_request().unwrap().body_json().unwrap()
    };

    for (effort, claude, gpt) in [
        (Effort::Low, "low", "low"),
        (Effort::Medium, "medium", "medium"),
        (Effort::High, "high", "high"),
        (Effort::Xhigh, "xhigh", "xhigh"),
        (Effort::Max, "max", "xhigh"),
    ] {
        let direct = anthropic_body(&with("claude-opus-4-7", Some(effort), None));
        assert_eq!(
            direct["output_config"]["effort"],
            json!(claude),
            "{effort:?}"
        );
        let copilot_claude = via_copilot(&with("claude-opus-4.7", Some(effort), None));
        assert_eq!(
            copilot_claude["output_config"]["effort"],
            json!(claude),
            "{effort:?}"
        );
        let openai = via_responses(&with("gpt-5", Some(effort), None));
        assert_eq!(openai["reasoning"]["effort"], json!(gpt), "{effort:?}");
    }
    // Copilot's gpt-5 advertises low/medium/high: higher tiers step down to what it accepts.
    let capped = via_copilot(&with("gpt-5", Some(Effort::Max), None));
    assert_eq!(capped["reasoning"]["effort"], json!("high"));

    // A thinking budget means the same depth everywhere.
    for (tokens, level) in [(2_048, "low"), (8_000, "medium"), (32_000, "high")] {
        let direct = anthropic_body(&with("claude-opus-4-7", None, budget(tokens)));
        assert_eq!(direct["thinking"], json!({"type":"adaptive"}));
        assert_eq!(direct["output_config"]["effort"], json!(level), "{tokens}");
        let copilot_claude = via_copilot(&with("claude-opus-4.7", None, budget(tokens)));
        assert_eq!(copilot_claude["thinking"], json!({"type":"adaptive"}));
        assert_eq!(
            copilot_claude["output_config"]["effort"],
            json!(level),
            "{tokens}"
        );
        let openai = via_responses(&with("gpt-5", None, budget(tokens)));
        assert_eq!(openai["reasoning"]["effort"], json!(level), "{tokens}");
    }
    // Copilot's Sonnet 4.5 gets the budget shape it accepts, never adaptive.
    let sonnet = via_copilot(&with("claude-sonnet-4.5", None, ADAPTIVE));
    assert_eq!(
        sonnet["thinking"],
        json!({"type":"enabled","budget_tokens":8_192})
    );
}

#[test]
fn a_model_the_provider_does_not_offer_is_unsupported_fails_over_and_is_no_outage() {
    let at = |status, body| map_http_error_at(status, &[], body, 0);
    let copilot = at(
        400,
        r#"{"error":{"message":"The requested model is not supported.","code":"model_not_supported"}}"#,
    );
    assert_eq!(
        copilot,
        ModelError::UnsupportedModel("HTTP 400: The requested model is not supported.".into())
    );
    assert_eq!(
        copilot.to_string(),
        "model not offered by the provider: HTTP 400: The requested model is not supported."
    );
    for (status, body) in [
        (
            404,
            r#"{"error":{"message":"The model `gpt-9` does not exist or you do not have access to it.","code":"model_not_found"}}"#,
        ),
        (
            404,
            r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-retired"}}"#,
        ),
        (400, "unknown model: gemini-4-neon"),
    ] {
        let e = at(status, body);
        assert!(matches!(e, ModelError::UnsupportedModel(_)), "{e:?}");
        assert!(!e.is_outage() && e.fails_over(), "{e:?}");
        assert_eq!(retry_after_hint_ms(&e), None);
    }
    // Any other 400 is a refused request and any other 404 is invalid: neither fails over.
    let refused = at(400, "messages: field required");
    assert!(
        matches!(refused, ModelError::InvalidRequest(_)),
        "{refused:?}"
    );
    let missing = at(404, "Not Found");
    assert!(matches!(missing, ModelError::Invalid(_)), "{missing:?}");
    assert!(!refused.fails_over() && !missing.fails_over());
}
