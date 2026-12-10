//! Outbound send health tracker for `sense-teams`.
//!
//! Tracks consecutive Teams Bot Framework connector send and OAuth token failures so
//! `GET /health` stops claiming `200 OK` when outbound Teams delivery is persistently broken.

use crate::hub::lock;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// Consecutive outbound send/token failures required before `GET /health` reports `503 Service
/// Unavailable`. A single transient blip keeps health `200 OK` while sustained breakage fails
/// loudly.
pub const UNHEALTHY_CONSECUTIVE_FAILURES: u32 = 2;

const MAX_LAST_ERROR_CHARS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendHealthSnapshot {
    pub ok: bool,
    pub consecutive_send_failures: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_failure_ms: Option<u64>,
    pub last_success_ms: Option<u64>,
}

#[derive(Debug, Default)]
struct SendHealthState {
    consecutive_send_failures: u32,
    last_error: Option<String>,
    last_failure_ms: Option<u64>,
    last_success_ms: Option<u64>,
    redacted_secrets: Vec<String>,
}

/// Thread-safe tracker for Teams Bot Framework connector send and token health.
#[derive(Debug, Default)]
pub struct SendHealth {
    state: Mutex<SendHealthState>,
}

impl SendHealth {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a secret string (such as the Bot Framework app secret or sense token) so it is
    /// always scrubbed from stored `last_error` diagnostics.
    pub fn register_secret(&self, secret: &str) {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut s = lock(&self.state);
        if !s
            .redacted_secrets
            .iter()
            .any(|existing| existing == trimmed)
        {
            s.redacted_secrets.push(trimmed.to_string());
        }
    }

    /// Records a successful outbound send, immediately resetting consecutive failures and clearing
    /// `last_error`.
    pub fn record_ok(&self, now_ms: u64) {
        let mut s = lock(&self.state);
        s.consecutive_send_failures = 0;
        s.last_error = None;
        s.last_success_ms = Some(now_ms);
    }

    /// Records a failed outbound send or token fetch with a sanitized error message.
    pub fn record_failure(&self, now_ms: u64, err: &str) {
        let mut s = lock(&self.state);
        let sanitized = sanitize_error_message(err, &s.redacted_secrets);
        s.consecutive_send_failures = s.consecutive_send_failures.saturating_add(1);
        s.last_error = Some(sanitized);
        s.last_failure_ms = Some(now_ms);
    }

    /// Returns whether outbound sending is currently healthy.
    pub fn is_healthy(&self) -> bool {
        lock(&self.state).consecutive_send_failures < UNHEALTHY_CONSECUTIVE_FAILURES
    }

    /// Scrubs all registered secrets, sensitive query params, bearer tokens, and JWTs from `raw`.
    pub fn sanitize(&self, raw: &str) -> String {
        let secrets = lock(&self.state).redacted_secrets.clone();
        sanitize_error_message(raw, &secrets)
    }

    /// Captures a point-in-time health snapshot suitable for JSON serialization on `GET /health`.
    pub fn snapshot(&self) -> SendHealthSnapshot {
        let s = lock(&self.state);
        SendHealthSnapshot {
            ok: s.consecutive_send_failures < UNHEALTHY_CONSECUTIVE_FAILURES,
            consecutive_send_failures: s.consecutive_send_failures,
            last_error: s.last_error.clone(),
            last_failure_ms: s.last_failure_ms,
            last_success_ms: s.last_success_ms,
        }
    }
}

/// Scrubs known secret literals, sensitive query/form parameters, `Bearer` tokens, and raw JWTs
/// from diagnostic strings, then normalizes whitespace and bounds length.
pub(crate) fn sanitize_error_message(raw: &str, secrets: &[String]) -> String {
    let mut cleaned = raw.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            cleaned = cleaned.replace(secret.as_str(), "[REDACTED]");
        }
    }
    cleaned = redact_query_secrets(&cleaned);
    cleaned = redact_bearer_tokens(&cleaned);
    cleaned = redact_jwts(&cleaned);

    let normalized: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");

    if normalized.is_empty() {
        return "Teams outbound send failed".to_string();
    }

    if normalized.chars().count() > MAX_LAST_ERROR_CHARS {
        let mut out: String = normalized
            .chars()
            .take(MAX_LAST_ERROR_CHARS.saturating_sub(3))
            .collect();
        out.push_str("...");
        out
    } else {
        normalized
    }
}

fn redact_query_secrets(input: &str) -> String {
    const KEYS: [&str; 9] = [
        "client_secret=",
        "access_token=",
        "password=",
        "secret=",
        "token=",
        "api_key=",
        "apikey=",
        "key=",
        "authorization=",
    ];
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        let matched = KEYS.iter().find(|key| {
            rest.len() >= key.len()
                && rest.is_char_boundary(key.len())
                && rest[..key.len()].eq_ignore_ascii_case(key)
                && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
        });
        if let Some(key) = matched {
            out.push_str(&rest[..key.len()]);
            out.push_str("[REDACTED]");
            i += key.len();
            while i < input.len() {
                let ch = match input[i..].chars().next() {
                    Some(c) => c,
                    None => break,
                };
                if ch.is_whitespace() || matches!(ch, '&' | '"' | '\'' | ')' | ']' | '}' | ',') {
                    break;
                }
                i += ch.len_utf8();
            }
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn redact_bearer_tokens(input: &str) -> String {
    const PREFIX: &str = "bearer ";
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        if rest.len() >= PREFIX.len()
            && rest.is_char_boundary(PREFIX.len())
            && rest[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
        {
            out.push_str(&rest[..PREFIX.len()]);
            out.push_str("[REDACTED]");
            i += PREFIX.len();
            while i < input.len() {
                let ch = match input[i..].chars().next() {
                    Some(c) => c,
                    None => break,
                };
                if ch.is_whitespace() || matches!(ch, '"' | '\'' | ')' | ']' | '}' | ',') {
                    break;
                }
                i += ch.len_utf8();
            }
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn redact_jwts(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        let at_boundary = i == 0 || !is_jwt_char(bytes[i - 1]);
        if at_boundary && rest.starts_with("eyJ") {
            let mut end = i;
            let mut dots = 0usize;
            while end < bytes.len() && is_jwt_char(bytes[end]) {
                if bytes[end] == b'.' {
                    dots += 1;
                }
                end += 1;
            }
            if dots == 2 && end - i >= 20 {
                out.push_str("[REDACTED]");
                i = end;
                continue;
            }
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn is_jwt_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
}
