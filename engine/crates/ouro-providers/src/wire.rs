//! Shared wire plumbing: HTTP status -> `ModelError` mapping, checked sends and the generic
//! SSE-to-`ModelEvent` stream driver.

use crate::catalog;
use crate::sse::{SseEvent, SseParser};
use crate::transport::{HttpRequest, HttpResponse, HttpTransport, TransportError, find_header};
use ouro_core::exec::{
    Alive, AliveWhile, CancelToken, Clock, DEFAULT_MAX_TOKENS, Effort, ModelError, ModelEvent,
    ModelRequest, ModelStream, Said, SystemClock, ThinkingConfig, Usage,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{self, Read};

const ERROR_BODY_LIMIT: u64 = 64 * 1024;
// 1 MiB: Refusal worker 2026-12-24, a policy decision can follow more than 64 KiB
// of JSON; guess based on Copilot search's SEARCH_BODY_LIMIT, not measured.
const JSON_RESPONSE_LIMIT: u64 = 1024 * 1024;
const MESSAGE_LIMIT: usize = 300;
const RETRY_MARKER: &str = " [retry_after_ms=";

/// The longest wait any response can ask for. A larger `Retry-After` (a typo, a far-future
/// date, an adversarial proxy) is capped here so it can never park an account or a lane for
/// days, or overflow a deadline.
pub const MAX_RETRY_AFTER_MS: u64 = 60 * 60 * 1000;

const QUOTA_HINTS: [&str; 10] = [
    "insufficient_quota",
    "exceeded your current quota",
    "credit balance",
    "out of credits",
    "no credits",
    "insufficient credits",
    "credits exhausted",
    "insufficient funds",
    "billing",
    // Anthropic's 429 once an organization reaches its monthly spend cap: no short wait fixes it.
    "enforced_spend_limit_reached",
];

/// Phrasings providers use when the request is larger than the model's context window:
/// OpenAI and compatible servers (`context_length_exceeded`, "maximum context length"),
/// Anthropic ("prompt is too long", "exceed context limit"), the Copilot API
/// (`model_max_prompt_tokens_exceeded`, "prompt token count of N exceeds the limit of M"),
/// Gemini ("input token count ... exceeds the maximum number of tokens"), xAI ("maximum prompt
/// length") and llama.cpp ("exceeds the available context size").
const CONTEXT_HINTS: [&str; 15] = [
    "context_length_exceeded",
    "maximum context length",
    "prompt is too long",
    "context window",
    "too many tokens",
    "input is too long",
    "exceeds the context",
    "context length",
    "context limit",
    "model_max_prompt_tokens_exceeded",
    "prompt token count",
    "exceeds the maximum number of tokens",
    "maximum prompt length",
    "exceeds the available context size",
    "request_too_large",
];

/// Statuses a provider uses for a request that is too large: a bad request, an entity too large
/// or an unprocessable entity. A rate limit (429) or a refused credential (401, 403) is never an
/// overflow, whatever its message says about tokens.
fn overflow_status(status: u16) -> bool {
    matches!(status, 400 | 413 | 422)
}

/// How providers say they do not offer the model asked for (Copilot: "The requested model is
/// not supported"; OpenAI: `model_not_found`, "does not exist or you do not have access").
const UNOFFERED_MODEL_HINTS: [&str; 8] = [
    "model_not_found",
    "model_not_supported",
    "model not found",
    "model not supported",
    "model is not supported",
    "unsupported model",
    "unknown model",
    "does not exist or you do not have access",
];

/// Whether a 400 or 404 says the model itself is not offered. Any 404 naming a model counts:
/// Anthropic answers an unknown model with `not_found_error` and `model: <id>`.
fn names_unoffered_model(status: u16, lower: &str) -> bool {
    match status {
        404 => lower.contains("model"),
        400 => UNOFFERED_MODEL_HINTS.iter().any(|h| lower.contains(h)),
        _ => false,
    }
}

fn has_context_hint(lower: &str) -> bool {
    CONTEXT_HINTS.iter().any(|h| lower.contains(h))
}

/// Whether `err` says the request did not fit the model's context window. Such a request needs
/// compaction, not a retry or another provider: overflow is never an outage, so failover
/// passes it straight back to the caller.
pub fn is_context_overflow(err: &ModelError) -> bool {
    matches!(err, ModelError::ContextOverflow(_))
}

/// `Retry-After-Ms`, or `Retry-After` as delta-seconds or an HTTP-date, in milliseconds from
/// the system clock's now. See [`retry_after_ms_at`].
pub fn retry_after_ms(headers: &[(String, String)]) -> Option<u64> {
    retry_after_ms_at(headers, SystemClock.now_ms())
}

/// The wait a response asks for, in milliseconds, as of `now_ms` (Unix epoch milliseconds):
/// `retry-after-ms` first, then `Retry-After` as delta-seconds or an HTTP-date (RFC 9110
/// section 10.2.3). A date is measured from the response's own `Date` header when it has one,
/// so a skewed local clock can neither stretch nor erase the wait; otherwise from `now_ms`. A
/// date already past means retry now (0). Negative, non-finite or unparseable values are
/// ignored, and every answer is capped at [`MAX_RETRY_AFTER_MS`].
pub fn retry_after_ms_at(headers: &[(String, String)], now_ms: u64) -> Option<u64> {
    if let Some(ms) = find_header(headers, "retry-after-ms").and_then(non_negative) {
        return Some(capped_wait(ms));
    }
    let raw = find_header(headers, "retry-after")?.trim();
    if let Some(secs) = non_negative(raw) {
        return Some(capped_wait(secs * 1000.0));
    }
    let at = parse_http_date_ms(raw)?;
    let base = find_header(headers, "date")
        .and_then(parse_http_date_ms)
        .unwrap_or(now_ms);
    Some(at.saturating_sub(base).min(MAX_RETRY_AFTER_MS))
}

fn non_negative(raw: &str) -> Option<f64> {
    let v: f64 = raw.trim().parse().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

fn capped_wait(ms: f64) -> u64 {
    if ms >= MAX_RETRY_AFTER_MS as f64 {
        MAX_RETRY_AFTER_MS
    } else {
        ms as u64
    }
}

/// Parses an HTTP-date (RFC 9110 section 5.6.7) into Unix epoch milliseconds: the IMF-fixdate
/// form (`Sun, 06 Nov 1994 08:49:37 GMT`) senders must use, and the obsolete RFC 850
/// (`Sunday, 06-Nov-94 08:49:37 GMT`) and asctime (`Sun Nov  6 08:49:37 1994`) forms recipients
/// must accept. Dates before 1970 read as 0. Anything else is `None`.
pub fn parse_http_date_ms(raw: &str) -> Option<u64> {
    let parts: Vec<&str> = raw.split([' ', ',']).filter(|p| !p.is_empty()).collect();
    let gmt = |zone: &str| zone.eq_ignore_ascii_case("GMT") || zone.eq_ignore_ascii_case("UTC");
    let (day, month, year, time): (&str, &str, i64, &str) = match parts.as_slice() {
        [_, day, month, year, time, zone] if gmt(zone) => (day, month, year.parse().ok()?, time),
        [_, date, time, zone] if gmt(zone) => {
            let mut fields = date.split('-');
            let (day, month, year) = (fields.next()?, fields.next()?, fields.next()?);
            if fields.next().is_some() {
                return None;
            }
            let year: i64 = year.parse().ok()?;
            // A two-digit RFC 850 year: 70-99 is the 1900s, 00-69 the 2000s.
            let year = match year {
                0..=69 => 2000 + year,
                70..=99 => 1900 + year,
                _ => year,
            };
            (day, month, year, time)
        }
        [_, month, day, time, year] => (day, month, year.parse().ok()?, time),
        _ => return None,
    };
    let month = month_number(month)?;
    let day: i64 = day.parse().ok()?;
    if !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    let mut hms = time.split(':');
    let (h, m, s) = (hms.next()?, hms.next()?, hms.next()?);
    if hms.next().is_some() {
        return None;
    }
    let (h, m, s): (i64, i64, i64) = (h.parse().ok()?, m.parse().ok()?, s.parse().ok()?);
    if !(0..24).contains(&h) || !(0..60).contains(&m) || !(0..=60).contains(&s) {
        return None;
    }
    let secs = days_from_civil(year, month, day) * 86_400 + h * 3_600 + m * 60 + s;
    Some(u64::try_from(secs).unwrap_or(0).saturating_mul(1000))
}

fn month_number(name: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let lower = name.to_ascii_lowercase();
    MONTHS
        .iter()
        .position(|m| *m == lower)
        .map(|i| i as i64 + 1)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The wait until an exhausted request quota refills, from `x-ratelimit-remaining: 0` plus
/// `x-ratelimit-reset` (GitHub sends epoch seconds; a small number is read as seconds from now).
fn ratelimit_reset_wait_ms(headers: &[(String, String)], now_ms: u64) -> Option<u64> {
    if find_header(headers, "x-ratelimit-remaining")?.trim() != "0" {
        return None;
    }
    let reset: u64 = find_header(headers, "x-ratelimit-reset")?
        .trim()
        .parse()
        .ok()?;
    let wait = if reset < 1_000_000_000 {
        reset.saturating_mul(1000)
    } else {
        reset.saturating_mul(1000).saturating_sub(now_ms)
    };
    Some(wait.min(MAX_RETRY_AFTER_MS))
}

/// GitHub answers a spent or secondary rate limit with 403 as well as 429. A 403 is a rate
/// limit, not a refused credential, when `x-ratelimit-remaining` is 0, the response asks for a
/// wait, or its message says so.
fn forbidden_is_rate_limit(headers: &[(String, String)], lower_body: &str) -> bool {
    find_header(headers, "x-ratelimit-remaining").is_some_and(|v| v.trim() == "0")
        || find_header(headers, "retry-after").is_some()
        || find_header(headers, "retry-after-ms").is_some()
        || lower_body.contains("rate limit")
        || lower_body.contains("rate_limit")
}

fn marker_range(msg: &str) -> Option<std::ops::Range<usize>> {
    let start = msg.rfind(RETRY_MARKER)? + RETRY_MARKER.len();
    Some(start..start + msg[start..].find(']')?)
}

fn marker_ms(msg: &str) -> Option<u64> {
    msg[marker_range(msg)?].parse().ok()
}

/// The Retry-After carried by a `QuotaExhausted` error (`ModelError` has no field for it).
pub fn quota_retry_after_ms(err: &ModelError) -> Option<u64> {
    let ModelError::QuotaExhausted(msg) = err else {
        return None;
    };
    marker_ms(msg)
}

/// The wait the provider asked for along with an error: a rate limit's `retry_after_ms`, or the
/// `Retry-After` a quota or 5xx (`Unavailable`) response carried. `None` when there was none,
/// and always `None` for errors no wait can fix.
pub fn retry_after_hint_ms(err: &ModelError) -> Option<u64> {
    match err {
        ModelError::RateLimited { retry_after_ms } => *retry_after_ms,
        ModelError::QuotaExhausted(msg) | ModelError::Unavailable(msg) => marker_ms(msg),
        _ => None,
    }
}

/// `err` from the exchange of a sign-in for a provider's token, before any model was asked. It
/// names the exchange, and keeps what decides a retry or a move to another provider. A refusal, or
/// a request found wrong, is about the exchange: not a model's answer, nor a turn to repair.
pub(crate) fn exchange_error(err: ModelError) -> ModelError {
    const EXCHANGE: &str = "Copilot token exchange failed";
    match err {
        ModelError::RateLimited { retry_after_ms } => {
            let wait = retry_after_ms.map(|ms| format!("{RETRY_MARKER}{ms}]"));
            ModelError::Unavailable(format!(
                "{EXCHANGE}: GitHub is limiting requests{}",
                wait.unwrap_or_default()
            ))
        }
        ModelError::Unavailable(why) => ModelError::Unavailable(format!("{EXCHANGE}: {why}")),
        ModelError::Unreachable(why) => ModelError::Unreachable(format!("{EXCHANGE}: {why}")),
        ModelError::QuotaExhausted(why) => ModelError::QuotaExhausted(format!("{EXCHANGE}: {why}")),
        ModelError::Refused(_) | ModelError::RefusedForNow { .. } => {
            ModelError::Invalid(format!("{EXCHANGE}: refused by a policy"))
        }
        ModelError::Invalid(why)
        | ModelError::InvalidRequest(why)
        | ModelError::ContextOverflow(why)
        | ModelError::UnsupportedModel(why) => ModelError::Invalid(format!("{EXCHANGE}: {why}")),
        ModelError::SignInRefused { .. }
        | ModelError::SignInMissing { .. }
        | ModelError::Cancelled => err,
    }
}

/// Update only the wait on a cached error, preserving the provider's cause and its type.
pub(crate) fn with_remaining_wait(err: &ModelError, remaining_ms: u64) -> ModelError {
    let mut cached = err.clone();
    match &mut cached {
        ModelError::RateLimited { retry_after_ms } => *retry_after_ms = Some(remaining_ms),
        ModelError::QuotaExhausted(msg) | ModelError::Unavailable(msg) => {
            if let Some(range) = marker_range(msg) {
                msg.replace_range(range, &remaining_ms.to_string());
            }
        }
        _ => {}
    }
    cached
}

fn message_from_body(body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let text = parsed
        .as_ref()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("message"))
                .or_else(|| v.get("error").filter(|e| e.is_string()))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.trim().to_string());
    text.chars().take(MESSAGE_LIMIT).collect()
}

/// Maps an HTTP failure to the provider-neutral error taxonomy. Never includes request data.
/// An HTTP-date `Retry-After` is measured against the system clock; see [`map_http_error_at`].
pub fn map_http_error(status: u16, headers: &[(String, String)], body: &str) -> ModelError {
    map_http_error_at(status, headers, body, SystemClock.now_ms())
}

/// A refusal that a model wrote out itself, which has no category.
pub(crate) fn refused(words: &str) -> ModelError {
    ModelError::Refused(ouro_core::exec::Refusal::from("refusal").saying(words))
}

/// A provider may report the policy category separately from its stop code. Never take
/// conversation text, error messages or the refusal itself as the category: what it explains in
/// words is kept beside it, as the provider's: its check says it, not the model.
pub(crate) fn refusal(code: &str, details: &Value) -> Option<ModelError> {
    let fallback = ModelError::refusal(code)?;
    fn named(value: &Value) -> Option<&str> {
        ModelError::refusal_category(value.as_str()?.trim())
    }
    let given = &details["stop_details"]["category"];
    let category = if given.as_str().is_some_and(|name| !name.trim().is_empty()) {
        // Its own words never leave here, only that it named one.
        Some(named(given).unwrap_or(ModelError::UNLISTED_REFUSAL))
    } else if details["stop_details"]
        .get("category")
        .is_some_and(Value::is_null)
        && details["stop_details"]["reason"].is_null()
        && ["refusal_reason", "category", "reason"]
            .iter()
            .all(|k| details[*k].is_null())
    {
        Some(ModelError::NO_CATEGORY)
    } else {
        [
            &details["stop_details"]["reason"],
            &details["refusal_reason"],
            &details["category"],
            &details["reason"],
        ]
        .into_iter()
        .find_map(named)
        .or_else(|| {
            let given = details["category"].as_str()?;
            (!given.trim().is_empty()).then_some(ModelError::UNLISTED_REFUSAL)
        })
    };
    let ModelError::Refused(why) = fallback else {
        return Some(fallback);
    };
    let words = (details["stop_details"]["explanation"].as_str())
        .or_else(|| details["message"].as_str())
        .unwrap_or_default();
    Some(ModelError::Refused(
        category
            .map_or(why, Into::into)
            .with(Said::Provider(words.into())),
    ))
}

pub(crate) fn policy_error(error: &Value) -> Option<ModelError> {
    ["code", "type"]
        .iter()
        .find_map(|key| refusal(error[*key].as_str()?, error))
}

/// Some gateways answer an SSE request with a single JSON object. Inspect only the
/// protocol's terminal fields and a refusal's own words, never the message text or a tool's arguments.
pub(crate) fn json_refusal(v: &Value) -> Option<ModelError> {
    let choice = &v["choices"][0];
    let details = &v["incomplete_details"];
    let inside = |v: &'_ Value| v.as_array().cloned().unwrap_or_default();
    let written = |item: &Value| {
        let mut parts = std::iter::once(item.clone()).chain(inside(&item["content"]));
        let part = parts.find(|part| part["type"] == "refusal")?;
        Some(part["refusal"].as_str().unwrap_or_default().to_string())
    };
    let words = written(v)
        .or_else(|| inside(&v["output"]).iter().find_map(written))
        .or_else(|| {
            let said = choice["message"]["refusal"].as_str()?;
            (!said.trim().is_empty()).then(|| said.to_string())
        });
    if let Some(words) = words {
        return match refusal("refusal", v)? {
            ModelError::Refused(why) => Some(ModelError::Refused(why.saying(&words))),
            other => Some(other),
        };
    }
    policy_error(&v["error"])
        .or_else(|| policy_error(v))
        .or_else(|| refusal(v["stop_reason"].as_str()?, v))
        .or_else(|| refusal(details["reason"].as_str()?, details))
        .or_else(|| refusal(choice["finish_reason"].as_str()?, choice))
}

/// [`map_http_error`] as of `now_ms`. Only what a wait can fix is an outage: 429 (and a GitHub
/// rate-limit 403) is `RateLimited` with the wait the response asked for, 408 and 5xx (529
/// overloaded included) are `Unavailable` carrying any `Retry-After`, and a spent quota is
/// `QuotaExhausted`. A refused credential (401) is `SignInRefused`: no retry fixes it, but another
/// provider may answer and a turn waits for another credential. Other 403s, a request too large for
/// the context window and any other 4xx are terminal, so no retry or failover is spent on them. A
/// 400 or 422 that is none of those is `InvalidRequest`: the provider refused what was sent, so
/// the turn repairs the request once (see [`ouro_core::exec::ModelRequest::repaired`]).
pub fn map_http_error_at(
    status: u16,
    headers: &[(String, String)],
    body: &str,
    now_ms: u64,
) -> ModelError {
    if matches!(status, 400 | 403 | 422)
        && let Ok(value) = serde_json::from_str::<Value>(body)
        && let Some(error) = json_refusal(&value)
    {
        return error;
    }
    let lower = body.to_ascii_lowercase();
    let message = message_from_body(body);
    let retry = retry_after_ms_at(headers, now_ms);
    let with_retry = |mut m: String| {
        if let Some(ms) = retry {
            m.push_str(&format!("{RETRY_MARKER}{ms}]"));
        }
        m
    };
    if status < 500 && (status == 402 || QUOTA_HINTS.iter().any(|h| lower.contains(h))) {
        return ModelError::QuotaExhausted(with_retry(format!("HTTP {status}: {message}")));
    }
    if overflow_status(status) && (status == 413 || has_context_hint(&lower)) {
        return ModelError::ContextOverflow(message);
    }
    if names_unoffered_model(status, &lower) {
        return ModelError::UnsupportedModel(format!("HTTP {status}: {message}"));
    }
    match status {
        429 => ModelError::RateLimited {
            retry_after_ms: retry.or_else(|| ratelimit_reset_wait_ms(headers, now_ms)),
        },
        403 if forbidden_is_rate_limit(headers, &lower) => ModelError::RateLimited {
            retry_after_ms: retry.or_else(|| ratelimit_reset_wait_ms(headers, now_ms)),
        },
        401 => ModelError::SignInRefused {
            provider: None,
            why: format!("HTTP 401: {message}"),
        },
        403 => ModelError::Invalid(format!("authorization rejected (HTTP 403): {message}")),
        408 | 500..=599 => ModelError::Unavailable(with_retry(format!("HTTP {status}: {message}"))),
        400 | 422 => ModelError::InvalidRequest(format!("HTTP {status}: {message}")),
        _ => ModelError::Invalid(format!("HTTP {status}: {message}")),
    }
}

pub fn map_transport_error(e: TransportError) -> ModelError {
    match e {
        TransportError::Connect(_) => ModelError::Unreachable(e.to_string()),
        _ => ModelError::Unavailable(e.to_string()),
    }
}

/// How providers name the output limit when they refuse a request over it: more than the model can
/// write, or more than the account's credit (OpenRouter) or allowance a minute (OpenAI, Azure)
/// covers. A sum too big for the window needs none of these: it is a context overflow.
const OUTPUT_LIMIT_HINTS: [&str; 5] = [
    "max_tokens",
    "max_completion_tokens",
    "max_output_tokens",
    "output tokens must be reduced",
    "token rate limit",
];

/// A refused request: the error it stands for and all the provider said, which can name a limit
/// where the error doesn't (a gateway's `metadata.raw`, a rate limit's message).
pub(crate) struct Refusal {
    error: ModelError,
    said: String,
}

impl From<ModelError> for Refusal {
    fn from(error: ModelError) -> Self {
        let said = error.to_string();
        Self { error, said }
    }
}

impl Refusal {
    /// Whether a lower output limit may be all it takes.
    fn may_be_the_limit(&self) -> bool {
        let said = self.said.to_ascii_lowercase();
        match self.error {
            ModelError::ContextOverflow(_) => true,
            ModelError::InvalidRequest(_)
            | ModelError::QuotaExhausted(_)
            | ModelError::RateLimited { .. } => {
                OUTPUT_LIMIT_HINTS.iter().any(|hint| said.contains(hint))
            }
            _ => false,
        }
    }
}

/// Asks with all the output the model can write and, if the provider refuses what may be too much
/// of it, before any output, once more with the default limit. A prompt that is itself too long is
/// refused twice, and the second refusal is the answer. A limit the lane set is asked for once.
pub(crate) fn ask_with_room(
    request: &ModelRequest,
    discovered: Option<u32>,
    ask: impl Fn(&ModelRequest) -> Result<ModelStream, Refusal>,
) -> Result<ModelStream, ModelError> {
    let raised = request.max_tokens.is_none()
        && catalog::output_limit(request, discovered) > DEFAULT_MAX_TOKENS;
    let answer = ask(request);
    if !raised {
        return answer.map_err(|refusal| refusal.error);
    }
    let settled = match answer.and_then(refused_in_stream) {
        Err(refusal) if refusal.may_be_the_limit() => ask(&ModelRequest {
            max_tokens: Some(DEFAULT_MAX_TOKENS),
            ..request.clone()
        }),
        answer => answer,
    };
    settled.map_err(|refusal| refusal.error)
}

/// Reads `stream` up to its first output, for a refusal over the limit sent inside it. Everything
/// read, any other error too, leads the returned stream.
fn refused_in_stream(mut stream: ModelStream) -> Result<ModelStream, Refusal> {
    let mut read = Vec::new();
    for event in stream.by_ref() {
        let event = match event {
            Err(error) => {
                let refusal = Refusal::from(error.clone());
                if refusal.may_be_the_limit() {
                    return Err(refusal);
                }
                Err(error)
            }
            event => event,
        };
        let more = matches!(event, Ok(ModelEvent::Usage(_)));
        read.push(event);
        if !more {
            break;
        }
    }
    Ok(Box::new(read.into_iter().chain(stream)))
}

/// Sends and returns the (unread) response for 2xx; maps everything else to an error.
pub fn send_checked(
    transport: &dyn HttpTransport,
    req: HttpRequest,
) -> Result<HttpResponse, ModelError> {
    checked(transport.send(req).map_err(map_transport_error)?)
}

/// [`send_checked`] for a request to a model, which may have worked on one it got but never
/// answered in time. A refusal comes with all the provider said.
pub(crate) fn send_to_model(
    transport: &dyn HttpTransport,
    req: HttpRequest,
    cancel: &CancelToken,
) -> Result<HttpResponse, Refusal> {
    if cancel.is_cancelled() {
        return Err(ModelError::Cancelled.into());
    }
    let sent = transport.send(req);
    // 524 is Cloudflare's own 504.
    let unknown = match &sent {
        Ok(resp) => matches!(resp.status, 408 | 504 | 524),
        Err(error) => !matches!(error, TransportError::Connect(_)),
    };
    if unknown {
        cancel.model_broke_off(Usage::default());
    }
    if sent.is_ok() {
        cancel.heard();
    }
    heard(sent.map_err(map_transport_error)?)
}

/// `resp` as it came (unread) for 2xx, or the error it stands for.
pub(crate) fn checked(resp: HttpResponse) -> Result<HttpResponse, ModelError> {
    heard(resp).map_err(|refusal| refusal.error)
}

fn heard(resp: HttpResponse) -> Result<HttpResponse, Refusal> {
    if (200..300).contains(&resp.status) {
        return Ok(resp);
    }
    let status = resp.status;
    if matches!(status, 400 | 403 | 422) {
        // A cut-off JSON object cannot tell us whether repair is permissible. The
        // diagnostic prefix alone must not turn a policy decision into InvalidRequest.
        let mut bytes = Vec::new();
        if resp
            .body
            .take(JSON_RESPONSE_LIMIT + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > JSON_RESPONSE_LIMIT
        {
            return Err(ModelError::Invalid(format!(
                "HTTP {status}: incomplete or oversized provider response; outcome unknown"
            ))
            .into());
        }
        let body = String::from_utf8_lossy(&bytes);
        if body.trim_start().starts_with('{') && serde_json::from_slice::<Value>(&bytes).is_err() {
            return Err(ModelError::Invalid(format!(
                "HTTP {status}: invalid provider JSON; outcome unknown"
            ))
            .into());
        }
        return Err(Refusal {
            error: map_http_error(status, &resp.headers, &body),
            said: body.into_owned(),
        });
    }
    let headers = resp.headers.clone();
    let body = resp.read_body_capped(ERROR_BODY_LIMIT);
    Err(Refusal {
        error: map_http_error(status, &headers, &body),
        said: body,
    })
}

/// Maps an in-stream provider error object (`type`/`code` + message) to `ModelError`.
pub fn map_stream_error(kind: &str, message: &str) -> ModelError {
    let k = kind.to_ascii_lowercase();
    if let Some(error) = ModelError::refusal(&k) {
        return error;
    }
    match k.as_str() {
        "overloaded_error"
        | "api_error"
        | "server_error"
        | "service_unavailable"
        | "internal_server_error"
        | "timeout_error" => ModelError::Unavailable(format!("{kind}: {message}")),
        "rate_limit_error" | "rate_limit_exceeded" | "too_many_requests" => {
            ModelError::RateLimited {
                retry_after_ms: None,
            }
        }
        "authentication_error" | "permission_error" | "invalid_api_key" => {
            ModelError::Invalid(format!("{kind}: {message}"))
        }
        // The code alone can say it (`context_length_exceeded` with a bare message).
        _ if has_context_hint(&k) => ModelError::ContextOverflow(format!("{kind}: {message}")),
        // Likewise a spent quota (`insufficient_quota`, `billing_error`) with a bare message.
        _ if QUOTA_HINTS.iter().any(|h| k.contains(h)) => {
            ModelError::QuotaExhausted(format!("{kind}: {message}"))
        }
        _ => {
            let mapped = map_http_error(400, &[], message);
            match mapped {
                ModelError::InvalidRequest(_) => {
                    ModelError::InvalidRequest(format!("{kind}: {message}"))
                }
                other => other,
            }
        }
    }
}

pub fn effort_for(thinking: &ThinkingConfig) -> &'static str {
    match thinking.budget_tokens {
        Some(b) if !thinking.adaptive && b < 4096 => "low",
        Some(b) if !thinking.adaptive && b >= 16_384 => "high",
        _ => "medium",
    }
}

/// Maps a unified [`Effort`] onto OpenAI / Responses `reasoning_effort` values.
/// `o3`/`o4` models cap at `"high"`; GPT-5+/6+ models accept `"xhigh"` (with `Max` stepping
/// cleanly to `"xhigh"`).
pub fn openai_effort(effort: Effort, model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    let cap_high = base.starts_with("o3") || base.starts_with("o4");
    match effort {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh | Effort::Max if cap_high => "high",
        Effort::Xhigh | Effort::Max => "xhigh",
    }
}

/// Maps a unified [`Effort`] onto Anthropic `output_config.effort` values, stepping down to the
/// highest level the model accepts (see [`anthropic_effort_levels`]): Claude 4.7 and later take
/// all five tiers verbatim, Opus/Sonnet 4.6 map `Xhigh` to `"high"`, Opus 4.5 caps at `"high"`.
/// An id this table does not recognize passes the tier through verbatim.
pub fn anthropic_effort(effort: Effort, model: &str) -> &'static str {
    let Some(levels) = anthropic_effort_levels(model) else {
        return effort_str(effort);
    };
    // A model without effort support gets no `output_config` at all (the provider checks
    // `anthropic_effort_levels` first); a caller that asks anyway gets a 4.x-safe tier.
    let levels = if levels.is_empty() {
        &["low", "medium", "high"][..]
    } else {
        levels
    };
    effort_ladder(effort)
        .iter()
        .find(|tier| levels.contains(tier))
        .copied()
        .unwrap_or("low")
}

fn effort_str(effort: Effort) -> &'static str {
    match effort {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh => "xhigh",
        Effort::Max => "max",
    }
}

fn effort_ladder(effort: Effort) -> &'static [&'static str] {
    match effort {
        Effort::Max => &["max", "xhigh", "high", "medium", "low"],
        Effort::Xhigh => &["xhigh", "high", "medium", "low"],
        Effort::High => &["high", "medium", "low"],
        Effort::Medium => &["medium", "low"],
        Effort::Low => &["low"],
    }
}

const ALL_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const EFFORTS_4_6: &[&str] = &["low", "medium", "high", "max"];
const EFFORTS_OPUS_4_5: &[&str] = &["low", "medium", "high"];

/// The `output_config.effort` levels a Claude model accepts, from its id
/// (`claude-opus-4-7`, `claude-sonnet-4-5-20250929`, `claude-opus-4.6`,
/// `us.anthropic.claude-opus-4-1-20250805-v1:0`, ...): all five from 4.7 on (Fable and Mythos
/// included), `low|medium|high|max` on Opus and Sonnet 4.6, `low|medium|high` on Opus 4.5, and
/// none (an empty list: sending `effort` is a 400) on Sonnet/Haiku 4.5 and older models. `None`
/// when the id is not a recognizable Claude model, so callers fall back to the catalog.
pub fn anthropic_effort_levels(model: &str) -> Option<&'static [&'static str]> {
    let claude = claude_model(model)?;
    Some(match claude.version {
        v if v >= (4, 7) => ALL_EFFORTS,
        (4, 6) if matches!(claude.family, ClaudeFamily::Opus | ClaudeFamily::Sonnet) => EFFORTS_4_6,
        (4, 5) if claude.family == ClaudeFamily::Opus => EFFORTS_OPUS_4_5,
        _ => &[],
    })
}

/// True when the Messages API accepts `output_config.effort` for `model` only behind the
/// `effort-2025-11-24` beta (Opus 4.5; the parameter is GA from 4.6 on).
pub(crate) fn anthropic_effort_needs_beta(model: &str) -> bool {
    claude_model(model).is_some_and(|c| c.family == ClaudeFamily::Opus && c.version == (4, 5))
}

/// Which `thinking` shapes a Claude model accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThinkingShape {
    /// Claude 4.7 and later (Fable and Mythos included): `budget_tokens` is a 400, so only
    /// `{"type":"adaptive"}` (plus `output_config.effort` for depth).
    AdaptiveOnly,
    /// Opus and Sonnet 4.6: adaptive, or the deprecated `budget_tokens`.
    Either,
    /// Everything before 4.6: `{"type":"enabled","budget_tokens":N}` only.
    BudgetOnly,
}

/// The thinking shape `model` accepts; `None` when the id is not a recognizable Claude model
/// (the request's own shape is then sent as asked).
pub(crate) fn anthropic_thinking_shape(model: &str) -> Option<ThinkingShape> {
    let claude = claude_model(model)?;
    Some(match claude.version {
        v if v >= (4, 7) => ThinkingShape::AdaptiveOnly,
        (4, 6) => ThinkingShape::Either,
        _ => ThinkingShape::BudgetOnly,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeFamily {
    Opus,
    Sonnet,
    Haiku,
    Fable,
    Mythos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClaudeModel {
    family: ClaudeFamily,
    version: (u32, u32),
}

/// Parses a Claude model id, wherever it sits (`anthropic/claude-...`, Bedrock's
/// `us.anthropic.claude-...-v1:0`, Vertex's `claude-...@20250929`), in either word order
/// (`claude-3-7-sonnet`, `claude-sonnet-4-5`) and with dots or dashes (`claude-opus-4.6`). A
/// date stamp ends the version; a lone two-digit number (`claude-opus-41`) is major and minor.
/// Fable and Mythos ids without a number (`claude-mythos-preview`) count as 5.0.
fn claude_model(model: &str) -> Option<ClaudeModel> {
    let lower = model.to_ascii_lowercase();
    let start = lower.rfind("claude-")? + "claude-".len();
    let mut family = None;
    let mut numbers: Vec<u32> = Vec::new();
    let mut version_done = false;
    for token in lower[start..].split(|c: char| !c.is_ascii_alphanumeric()) {
        match token {
            "opus" => family = family.or(Some(ClaudeFamily::Opus)),
            "sonnet" => family = family.or(Some(ClaudeFamily::Sonnet)),
            "haiku" => family = family.or(Some(ClaudeFamily::Haiku)),
            "fable" => family = family.or(Some(ClaudeFamily::Fable)),
            "mythos" => family = family.or(Some(ClaudeFamily::Mythos)),
            t if !version_done && !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) => {
                if t.len() > 2 {
                    version_done = true;
                } else {
                    numbers.push(t.parse().ok()?);
                    version_done = numbers.len() == 2;
                }
            }
            _ => {}
        }
    }
    let family = family?;
    let version = match numbers.as_slice() {
        [major, minor] => (*major, *minor),
        [both] if *both >= 10 => (both / 10, both % 10),
        [major] => (*major, 0),
        _ if matches!(family, ClaudeFamily::Fable | ClaudeFamily::Mythos) => (5, 0),
        _ => return None,
    };
    Some(ClaudeModel { family, version })
}

/// Resolves the OpenAI wire effort string for a request, giving explicit `req.effort`
/// precedence over `req.thinking` and returning `None` for known non-reasoning models.
pub fn resolved_openai_effort(req: &ModelRequest) -> Option<&'static str> {
    if !catalog::model_supports_effort(&req.model) {
        return None;
    }
    if let Some(effort) = req.effort {
        return Some(openai_effort(effort, &req.model));
    }
    req.thinking.as_ref().map(effort_for)
}

/// Joins a base URL, path and query with minimal percent-encoding.
pub fn join_url(base: &str, path: &str, query: &[(String, String)]) -> String {
    let mut url = format!("{}{}", base.trim_end_matches('/'), path);
    for (i, (k, v)) in query.iter().enumerate() {
        url.push(if i == 0 { '?' } else { '&' });
        url.push_str(&encode_component(k));
        url.push('=');
        url.push_str(&encode_component(v));
    }
    url
}

fn encode_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn json_u64(v: &Value, pointer: &str) -> u64 {
    v.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
}

/// `input_total` has what was read from the cache and written to it in it, as OpenAI counts.
pub fn usage_with_cache(input_total: u64, output: u64, cached: u64, cache_write: u64) -> Usage {
    Usage {
        input_tokens: input_total.saturating_sub(cached.saturating_add(cache_write)),
        output_tokens: output,
        cache_read_tokens: cached,
        cache_write_tokens: cache_write,
        ..Default::default()
    }
}

/// Turns SSE events into model events; one implementation per wire protocol.
pub trait Decoder: Send {
    fn on_event(&mut self, event: &SseEvent) -> Result<Vec<ModelEvent>, ModelError>;
    /// A gateway can refuse the request with a single non-streamed response.
    fn on_json(&self, _value: &Value) {}
    /// The stream closed. Emit what is owed or fail if the stream ended prematurely.
    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ModelError>;
    /// True once the terminal event arrived; the driver stops reading.
    fn done(&self) -> bool;
    /// Whether the model has begun a tool call. The call itself only comes out whole.
    fn began_call(&self) -> bool;
    /// Usage already received but not emitted when the response is interrupted.
    fn interrupted_usage(&mut self) -> Usage {
        Usage::default()
    }
    /// The failure this provider reports in a plain JSON reply it sent instead of a stream.
    fn json_failure(&self, _reply: &Value) -> Option<ModelError> {
        None
    }
    /// The refusal whose words are still arriving. However the response ends, it was refused.
    fn refusing(&self) -> Option<ModelError> {
        None
    }
}

pub struct DecodedStream<D: Decoder> {
    reader: Box<dyn Read + Send>,
    parser: SseParser,
    decoder: D,
    pending: VecDeque<Result<ModelEvent, ModelError>>,
    cancel: CancelToken,
    /// Held unless the last thing sent was part of the reply's text. Between passages a healthy
    /// model can think for minutes and send nothing, so only a reply that stops halfway is dead.
    thinking: Option<AliveWhile>,
    finished: bool,
    started: bool,
    /// Whether the model sent anything but a refusal.
    accepted: bool,
}

impl<D: Decoder + 'static> DecodedStream<D> {
    pub fn boxed(reader: Box<dyn Read + Send>, decoder: D, cancel: CancelToken) -> ModelStream {
        Box::new(Self {
            reader,
            parser: SseParser::new(),
            decoder,
            pending: VecDeque::new(),
            cancel,
            thinking: None,
            finished: false,
            started: false,
            accepted: false,
        })
    }

    /// Ends a response that broke off after the model had taken the request on. A model that had
    /// written only a refusal did no work on it.
    fn fail(&mut self, error: ModelError) {
        if self.accepted || self.decoder.refusing().is_none() {
            self.cancel
                .model_broke_off(self.decoder.interrupted_usage());
        }
        self.refused(error);
    }

    /// Ends the response with `error`. Once the model has begun to refuse, that is what it was,
    /// in the model's own words, whatever ended it.
    fn refused(&mut self, error: ModelError) {
        let error = match (error, self.decoder.refusing()) {
            (ModelError::Refused(why), Some(ModelError::Refused(begun))) => {
                ModelError::Refused(match begun.said().cloned() {
                    Some(said) => why.with(said),
                    None => why,
                })
            }
            (ModelError::Cancelled, _) => ModelError::Cancelled,
            (error, begun) => begun.unwrap_or(error),
        };
        self.finished = true;
        self.pending.push_back(Err(error));
    }

    fn decode(&mut self, events: Vec<SseEvent>) {
        for ev in events {
            match self.decoder.on_event(&ev) {
                Ok(out) => {
                    self.accepted |= self.decoder.refusing().is_none();
                    // A long call is written without a word, and isn't silence.
                    if self.decoder.began_call() && !self.cancel.begin() {
                        return self.fail(ModelError::Cancelled);
                    }
                    if matches!(out.last(), Some(ModelEvent::TextDelta(_))) {
                        self.thinking = None;
                    } else if self.thinking.is_none() {
                        self.thinking = Some(self.cancel.alive_while(Alive::ModelOpen));
                    }
                    self.pending.extend(out.into_iter().map(Ok));
                }
                Err(e) => {
                    if self.accepted || !is_json(&ev.data) || timed_out(&e) {
                        self.fail(e);
                    } else {
                        self.refused(e);
                    }
                    return;
                }
            }
            if self.decoder.done() {
                self.finished = true;
                return;
            }
        }
    }

    fn eof(&mut self) {
        let tail = self.parser.finish();
        // A complete last event without its blank line still counts.
        if let Some(ev) = tail.iter().find(|ev| !ev.is_done() && !is_json(&ev.data)) {
            self.fail(ModelError::Unavailable(format!(
                "stream ended mid-event ({})",
                event_shape(&ev.data)
            )));
            return;
        }
        self.decode(tail);
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(refusal) = self.decoder.refusing() {
            return self.fail(refusal);
        }
        match self.decoder.on_eof() {
            Ok(out) => self.pending.extend(out.into_iter().map(Ok)),
            Err(e) => self.fail(e),
        }
    }
}

impl<D: Decoder + 'static> Iterator for DecodedStream<D> {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Some(item);
            }
            if self.finished {
                return None;
            }
            if self.cancel.is_cancelled() {
                self.fail(ModelError::Cancelled);
                continue;
            }
            match self.reader.read(&mut buf) {
                Ok(0) => self.eof(),
                Ok(n) => {
                    // A model can think for long without an event to show for it.
                    self.cancel.heard();
                    if !self.started
                        && let Some(first) = buf[..n].iter().find(|b| !b.is_ascii_whitespace())
                    {
                        self.started = true;
                        if *first == b'{' {
                            let mut body = (&buf[..n])
                                .chain(&mut self.reader)
                                .take(JSON_RESPONSE_LIMIT);
                            let value = serde_json::Deserializer::from_reader(io::BufReader::new(
                                &mut body,
                            ))
                            .into_iter::<Value>()
                            .next();
                            let error = match value {
                                Some(Ok(value)) => {
                                    self.decoder.on_json(&value);
                                    json_refusal(&value)
                                        .or_else(|| self.decoder.json_failure(&value))
                                }
                                _ if body.limit() == 0 => Some(ModelError::Invalid(
                                    "the provider's non-streaming JSON reply exceeded the read limit; its outcome is unknown".into()
                                )),
                                _ => None,
                            };
                            if let Some(error) = error {
                                if timed_out(&error) {
                                    self.fail(error);
                                } else {
                                    self.refused(error);
                                }
                                continue;
                            }
                            self.eof();
                            continue;
                        }
                    }
                    let events = self.parser.feed(&buf[..n]);
                    self.decode(events);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.fail(ModelError::Unavailable(format!("stream read failed: {e}")));
                }
            }
        }
    }
}

/// Whether the provider gave the request to the model and stopped waiting for it.
fn timed_out(error: &ModelError) -> bool {
    matches!(error, ModelError::Unavailable(why) if why.starts_with("timeout_error"))
}

fn is_json(data: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(data).is_ok()
}

/// Pulls the first item so an in-stream outage (e.g. an `overloaded_error` event) surfaces as a
/// start failure that failover chains can act on.
pub fn prime_stream(mut stream: ModelStream) -> Result<ModelStream, ModelError> {
    match stream.next() {
        Some(Err(e)) => Err(e),
        Some(Ok(first)) => Ok(Box::new(std::iter::once(Ok(first)).chain(stream))),
        None => Ok(Box::new(std::iter::empty())),
    }
}

/// A tool call's input, from the JSON text streamed for it. In a response the output token limit
/// `truncated`, text that is not JSON is a call that was cut: its input is that text, so it
/// never runs. In any other response it fails the whole response.
pub(crate) fn call_input(name: &str, args: String, truncated: bool) -> Result<Value, ModelError> {
    if args.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    match serde_json::from_str(&args) {
        Ok(Value::Null) => Ok(serde_json::json!({})),
        Ok(Value::String(text)) => Ok(serde_json::json!({ "value": text })),
        Ok(input) => Ok(input),
        Err(_) if truncated => Ok(Value::String(args)),
        Err(e) => Err(ModelError::Invalid(format!(
            "tool `{name}` arguments are not JSON: {e}"
        ))),
    }
}

// A prefix could be private text or tool input. Describe the framing, never the payload.
fn event_shape(data: &str) -> String {
    let kind = match data.trim_start().as_bytes().first() {
        None => "empty",
        Some(b'<') => "markup",
        Some(b'{') => "object-like",
        Some(b'[') => "array-like",
        _ => "text",
    };
    format!("{kind}, {} bytes", data.len())
}

pub fn parse_json(data: &str) -> Result<Value, ModelError> {
    serde_json::from_str(data).map_err(|e| {
        ModelError::Unavailable(format!(
            "malformed stream event ({}): invalid JSON at line {} column {}",
            event_shape(data),
            e.line(),
            e.column()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends one frame a read, noting what was alive in the turn as the stream asked for it.
    struct Frames(
        std::vec::IntoIter<&'static str>,
        CancelToken,
        std::sync::Arc<std::sync::Mutex<Vec<Alive>>>,
    );

    impl Read for Frames {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.2.lock().unwrap().push(self.1.alive_inside());
            let frame = self.0.next().unwrap_or_default().as_bytes();
            buf[..frame.len()].copy_from_slice(frame);
            Ok(frame.len())
        }
    }

    #[test]
    fn a_silence_is_only_dead_while_the_reply_is_being_written() {
        let cancel = CancelToken::new();
        let seen = std::sync::Arc::default();
        let frames = vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"It is\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ];
        let reader = Frames(
            frames.into_iter(),
            cancel.clone(),
            std::sync::Arc::clone(&seen),
        );
        let decoder = crate::chat::ChatDecoder::default();
        let events: Vec<_> =
            DecodedStream::boxed(Box::new(reader), decoder, cancel.clone()).collect();
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[1..3], [Alive::Nothing, Alive::ModelOpen]);
        assert_eq!(cancel.alive_inside(), Alive::Nothing);
    }

    fn h(k: &str, v: &str) -> Vec<(String, String)> {
        vec![(k.into(), v.into())]
    }

    #[test]
    fn status_mapping() {
        assert!(matches!(
            map_http_error(401, &[], "{}"),
            ModelError::SignInRefused { .. }
        ));
        assert!(matches!(
            map_http_error(403, &[], ""),
            ModelError::Invalid(_)
        ));
        assert!(matches!(
            map_http_error(402, &[], ""),
            ModelError::QuotaExhausted(_)
        ));
        assert_eq!(
            map_http_error(429, &h("Retry-After", "7"), "slow down"),
            ModelError::RateLimited {
                retry_after_ms: Some(7000)
            }
        );
        assert_eq!(
            map_http_error(429, &h("retry-after-ms", "250"), ""),
            ModelError::RateLimited {
                retry_after_ms: Some(250)
            }
        );
        for s in [500, 502, 503, 529] {
            assert!(matches!(
                map_http_error(s, &[], "x"),
                ModelError::Unavailable(_)
            ));
        }
        for s in [400, 422] {
            assert!(matches!(
                map_http_error(s, &[], "bad"),
                ModelError::InvalidRequest(_)
            ));
        }
        assert!(matches!(
            map_http_error(404, &[], "no route"),
            ModelError::Invalid(_)
        ));
    }

    #[test]
    fn quota_hints_beat_status() {
        let body = r#"{"error":{"type":"insufficient_quota","message":"You exceeded your current quota"}}"#;
        assert!(matches!(
            map_http_error(429, &[], body),
            ModelError::QuotaExhausted(_)
        ));
        let anthropic = r#"{"error":{"message":"Your credit balance is too low"}}"#;
        assert!(matches!(
            map_http_error(400, &[], anthropic),
            ModelError::QuotaExhausted(_)
        ));
    }

    #[test]
    fn quota_carries_retry_after() {
        let e = map_http_error(402, &h("retry-after", "30"), "pay up");
        assert_eq!(quota_retry_after_ms(&e), Some(30_000));
        assert_eq!(quota_retry_after_ms(&map_http_error(402, &[], "x")), None);
        assert_eq!(quota_retry_after_ms(&ModelError::Cancelled), None);
    }

    #[test]
    fn context_overflow_hints() {
        let body = r#"{"error":{"code":"context_length_exceeded","message":"maximum context length is 8192"}}"#;
        assert!(matches!(
            map_http_error(400, &[], body),
            ModelError::ContextOverflow(_)
        ));
        assert!(matches!(
            map_http_error(400, &[], "prompt is too long: 250000 tokens"),
            ModelError::ContextOverflow(_)
        ));
        assert!(matches!(
            map_http_error(413, &[], ""),
            ModelError::ContextOverflow(_)
        ));
    }

    #[test]
    fn stream_error_kinds() {
        assert!(map_stream_error("overloaded_error", "busy").is_outage());
        assert!(matches!(
            map_stream_error("rate_limit_error", "x"),
            ModelError::RateLimited { .. }
        ));
        assert_eq!(
            map_stream_error("invalid_request_error", "nope"),
            ModelError::InvalidRequest("invalid_request_error: nope".into())
        );
    }

    #[test]
    fn url_join_encodes_query() {
        assert_eq!(
            join_url(
                "https://h.test/",
                "/x",
                &[("api-version".into(), "2024 06".into())]
            ),
            "https://h.test/x?api-version=2024%2006"
        );
    }

    #[test]
    fn effort_levels() {
        let t = |a, b| ThinkingConfig {
            adaptive: a,
            budget_tokens: b,
        };
        assert_eq!(effort_for(&t(true, None)), "medium");
        assert_eq!(effort_for(&t(false, Some(1024))), "low");
        assert_eq!(effort_for(&t(false, Some(32_000))), "high");
    }
}
