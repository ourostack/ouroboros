//! Shared wire plumbing: HTTP status -> `ModelError` mapping, checked sends and the generic
//! SSE-to-`ModelEvent` stream driver.

use crate::catalog;
use crate::sse::{SseEvent, SseParser};
use crate::transport::{HttpRequest, HttpResponse, HttpTransport, TransportError, find_header};
use ouro_core::exec::{
    CancelToken, Effort, ModelError, ModelEvent, ModelRequest, ModelStream, ThinkingConfig, Usage,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{self, Read};

const ERROR_BODY_LIMIT: u64 = 64 * 1024;
const MESSAGE_LIMIT: usize = 300;
const RETRY_MARKER: &str = " [retry_after_ms=";

const QUOTA_HINTS: [&str; 9] = [
    "insufficient_quota",
    "exceeded your current quota",
    "credit balance",
    "out of credits",
    "no credits",
    "insufficient credits",
    "credits exhausted",
    "insufficient funds",
    "billing",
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

fn has_context_hint(lower: &str) -> bool {
    CONTEXT_HINTS.iter().any(|h| lower.contains(h))
}

/// Whether `err` says the request did not fit the model's context window. Such a request needs
/// compaction, not a retry or another provider: overflow is never an outage, so failover and
/// account pools pass it straight back to the caller.
pub fn is_context_overflow(err: &ModelError) -> bool {
    matches!(err, ModelError::ContextOverflow(_))
}

/// `Retry-After` (seconds) or `Retry-After-Ms`, as milliseconds.
pub fn retry_after_ms(headers: &[(String, String)]) -> Option<u64> {
    if let Some(ms) = find_header(headers, "retry-after-ms").and_then(|v| v.trim().parse().ok()) {
        return Some(ms);
    }
    let secs: f64 = find_header(headers, "retry-after")?.trim().parse().ok()?;
    (secs.is_finite() && secs >= 0.0).then_some((secs * 1000.0) as u64)
}

/// The Retry-After carried by a `QuotaExhausted` error (`ModelError` has no field for it).
pub fn quota_retry_after_ms(err: &ModelError) -> Option<u64> {
    let ModelError::QuotaExhausted(msg) = err else {
        return None;
    };
    let start = msg.rfind(RETRY_MARKER)? + RETRY_MARKER.len();
    let rest = &msg[start..];
    rest[..rest.find(']')?].parse().ok()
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
pub fn map_http_error(status: u16, headers: &[(String, String)], body: &str) -> ModelError {
    let lower = body.to_ascii_lowercase();
    let message = message_from_body(body);
    let retry = retry_after_ms(headers);
    let quota = |msg: &str| {
        let mut m = format!("HTTP {status}: {msg}");
        if let Some(ms) = retry {
            m.push_str(&format!("{RETRY_MARKER}{ms}]"));
        }
        ModelError::QuotaExhausted(m)
    };
    if status < 500 && (status == 402 || QUOTA_HINTS.iter().any(|h| lower.contains(h))) {
        return quota(&message);
    }
    if overflow_status(status) && (status == 413 || has_context_hint(&lower)) {
        return ModelError::ContextOverflow(message);
    }
    match status {
        401 | 403 => ModelError::Invalid(format!(
            "authentication or authorization rejected (HTTP {status}): {message}"
        )),
        429 => ModelError::RateLimited {
            retry_after_ms: retry,
        },
        408 | 500..=599 => ModelError::Unavailable(format!("HTTP {status}: {message}")),
        _ => ModelError::Invalid(format!("HTTP {status}: {message}")),
    }
}

pub fn map_transport_error(e: TransportError) -> ModelError {
    ModelError::Unavailable(e.to_string())
}

/// Sends and returns the (unread) response for 2xx; maps everything else to an error.
pub fn send_checked(
    transport: &dyn HttpTransport,
    req: HttpRequest,
) -> Result<HttpResponse, ModelError> {
    let resp = transport.send(req).map_err(map_transport_error)?;
    if (200..300).contains(&resp.status) {
        return Ok(resp);
    }
    let status = resp.status;
    let headers = resp.headers.clone();
    let body = resp.read_body_capped(ERROR_BODY_LIMIT);
    Err(map_http_error(status, &headers, &body))
}

/// Maps an in-stream provider error object (`type`/`code` + message) to `ModelError`.
pub fn map_stream_error(kind: &str, message: &str) -> ModelError {
    let k = kind.to_ascii_lowercase();
    match k.as_str() {
        "overloaded_error" | "api_error" | "server_error" | "service_unavailable" => {
            ModelError::Unavailable(format!("{kind}: {message}"))
        }
        "rate_limit_error" | "rate_limit_exceeded" => ModelError::RateLimited {
            retry_after_ms: None,
        },
        "authentication_error" | "permission_error" | "invalid_api_key" => {
            ModelError::Invalid(format!("{kind}: {message}"))
        }
        // The code alone can say it (`context_length_exceeded` with a bare message).
        _ if has_context_hint(&k) => ModelError::ContextOverflow(format!("{kind}: {message}")),
        _ => {
            let mapped = map_http_error(400, &[], message);
            match mapped {
                ModelError::Invalid(_) => ModelError::Invalid(format!("{kind}: {message}")),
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

/// Maps a unified [`Effort`] onto Anthropic `output_config.effort` values.
/// Claude 4.x accepts `low | medium | high | max` (mapping `Xhigh` to `"high"`); Claude 5.x+
/// passes all five tiers through verbatim.
pub fn anthropic_effort(effort: Effort, model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    let claude_4 = base.starts_with("claude-opus-4")
        || base.starts_with("claude-sonnet-4")
        || base.starts_with("claude-haiku-4");
    match effort {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh if claude_4 => "high",
        Effort::Xhigh => "xhigh",
        Effort::Max => "max",
    }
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

pub fn usage_with_cache(input_total: u64, output: u64, cached: u64) -> Usage {
    Usage {
        input_tokens: input_total.saturating_sub(cached),
        output_tokens: output,
        cache_read_tokens: cached,
        cache_write_tokens: 0,
    }
}

/// Turns SSE events into model events; one implementation per wire protocol.
pub trait Decoder: Send {
    fn on_event(&mut self, event: &SseEvent) -> Result<Vec<ModelEvent>, ModelError>;
    /// The stream closed. Emit what is owed or fail if the stream ended prematurely.
    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ModelError>;
    /// True once the terminal event arrived; the driver stops reading.
    fn done(&self) -> bool;
}

pub struct DecodedStream<D: Decoder> {
    reader: Box<dyn Read + Send>,
    parser: SseParser,
    decoder: D,
    pending: VecDeque<Result<ModelEvent, ModelError>>,
    cancel: CancelToken,
    finished: bool,
}

impl<D: Decoder + 'static> DecodedStream<D> {
    pub fn boxed(reader: Box<dyn Read + Send>, decoder: D, cancel: CancelToken) -> ModelStream {
        Box::new(Self {
            reader,
            parser: SseParser::new(),
            decoder,
            pending: VecDeque::new(),
            cancel,
            finished: false,
        })
    }

    fn decode(&mut self, events: Vec<SseEvent>) {
        for ev in events {
            match self.decoder.on_event(&ev) {
                Ok(out) => self.pending.extend(out.into_iter().map(Ok)),
                Err(e) => {
                    self.pending.push_back(Err(e));
                    self.finished = true;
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
        self.decode(tail);
        if self.finished {
            return;
        }
        self.finished = true;
        match self.decoder.on_eof() {
            Ok(out) => self.pending.extend(out.into_iter().map(Ok)),
            Err(e) => self.pending.push_back(Err(e)),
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
                self.finished = true;
                return Some(Err(ModelError::Cancelled));
            }
            match self.reader.read(&mut buf) {
                Ok(0) => self.eof(),
                Ok(n) => {
                    let events = self.parser.feed(&buf[..n]);
                    self.decode(events);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.finished = true;
                    return Some(Err(ModelError::Unavailable(format!(
                        "stream read failed: {e}"
                    ))));
                }
            }
        }
    }
}

/// Pulls the first item so an in-stream outage (e.g. an `overloaded_error` event) surfaces as a
/// start failure that pools and failover chains can act on.
pub fn prime_stream(mut stream: ModelStream) -> Result<ModelStream, ModelError> {
    match stream.next() {
        Some(Err(e)) => Err(e),
        Some(Ok(first)) => Ok(Box::new(std::iter::once(Ok(first)).chain(stream))),
        None => Ok(Box::new(std::iter::empty())),
    }
}

pub fn parse_json(data: &str) -> Result<Value, ModelError> {
    serde_json::from_str(data)
        .map_err(|e| ModelError::Invalid(format!("malformed stream event: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(k: &str, v: &str) -> Vec<(String, String)> {
        vec![(k.into(), v.into())]
    }

    #[test]
    fn status_mapping() {
        assert!(matches!(
            map_http_error(401, &[], "{}"),
            ModelError::Invalid(m) if m.contains("authentication")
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
        assert!(matches!(
            map_http_error(400, &[], "bad"),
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
        assert!(matches!(
            map_stream_error("invalid_request_error", "nope"),
            ModelError::Invalid(_)
        ));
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
