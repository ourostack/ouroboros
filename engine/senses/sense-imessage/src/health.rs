//! Outbound send health and inbound webhook observability tracker for `sense-imessage`.
//!
//! Tracks consecutive BlueBubbles `send_text` / reply / edit failures so `GET /health` stops
//! claiming `200 OK` when outbound delivery is persistently broken (for example when macOS
//! revokes Apple Events TCC permission with `-1743` or BlueBubbles times out repeatedly),
//! alongside inbound webhook delivery timestamps and secret-redacted webhook rejection
//! diagnostics.
//!
//! The last failure is kept on disk, because the daemon restarts this sense with itself: a new
//! process has proved nothing, so only a send that worked, or a message received after the
//! failure, clears it.

use crate::outbound::lock;
use ouro_sense_sdk::OffsetFile;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;

/// Consecutive outbound send failures required before `GET /health` reports `503 Service
/// Unavailable`. A single transient blip keeps health `200 OK` while sustained breakage fails
/// loudly.
pub const UNHEALTHY_CONSECUTIVE_FAILURES: u32 = 2;

const MAX_LAST_ERROR_CHARS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookRejection {
    pub status: u16,
    pub path: String,
    pub reason: String,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendHealthSnapshot {
    pub ok: bool,
    pub consecutive_send_failures: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_failure_ms: Option<u64>,
    pub last_success_ms: Option<u64>,
    pub last_inbound_ms: Option<u64>,
    pub rejected_webhooks: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_webhook_rejection: Option<WebhookRejection>,
}

#[derive(Debug, Default)]
struct SendHealthState {
    consecutive_send_failures: u32,
    last_error: Option<String>,
    last_failure_ms: Option<u64>,
    last_success_ms: Option<u64>,
    last_inbound_ms: Option<u64>,
    rejected_webhooks: u64,
    last_webhook_rejection: Option<WebhookRejection>,
    redacted_secrets: Vec<String>,
}

/// What outlives the process: the failures nothing has disproved yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Failing {
    consecutive_send_failures: u32,
    last_error: Option<String>,
    last_failure_ms: Option<u64>,
}

/// Thread-safe tracker for BlueBubbles outbound `send_text` / reply / edit health.
#[derive(Default)]
pub struct SendHealth {
    state: Mutex<SendHealthState>,
    file: Option<OffsetFile<Failing>>,
}

impl SendHealth {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts from the failures an earlier run left in `path`, and keeps them there.
    pub fn kept_in(path: PathBuf) -> Self {
        let file = OffsetFile::<Failing>::new(path);
        let failing = file.load().unwrap_or_else(|e| {
            eprintln!("sense-imessage: the last send failure can't be read: {e}");
            None
        });
        let failing = failing.unwrap_or_default();
        Self {
            state: Mutex::new(SendHealthState {
                consecutive_send_failures: failing.consecutive_send_failures,
                last_error: failing.last_error,
                last_failure_ms: failing.last_failure_ms,
                ..SendHealthState::default()
            }),
            file: Some(file),
        }
    }

    fn keep(&self, s: &SendHealthState) {
        let Some(file) = &self.file else { return };
        let failing = Failing {
            consecutive_send_failures: s.consecutive_send_failures,
            last_error: s.last_error.clone(),
            last_failure_ms: s.last_failure_ms,
        };
        if let Err(e) = file.save(&failing) {
            eprintln!("sense-imessage: the last send failure can't be kept: {e}");
        }
    }

    fn clear(&self, s: &mut SendHealthState) {
        if s.consecutive_send_failures > 0 {
            s.consecutive_send_failures = 0;
            s.last_error = None;
            self.keep(s);
        }
    }

    /// Registers a secret string (such as the BlueBubbles server password or webhook secret) so it
    /// is always scrubbed from stored `last_error` diagnostics.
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
        self.clear(&mut s);
        s.last_success_ms = Some(now_ms);
    }

    /// Records a failed outbound send with a sanitized error message.
    pub fn record_failure(&self, now_ms: u64, err: &str) {
        let mut s = lock(&self.state);
        let sanitized = sanitize_error_message(err, &s.redacted_secrets);
        s.consecutive_send_failures = s.consecutive_send_failures.saturating_add(1);
        s.last_error = Some(sanitized);
        s.last_failure_ms = Some(now_ms);
        self.keep(&s);
    }

    /// Records a person's message that reached the agent. One sent after the last failure shows
    /// iMessage works again; one sent before it, and only delivered now, shows nothing.
    pub fn record_received(&self, sent_at_ms: u64) {
        let mut s = lock(&self.state);
        if Some(sent_at_ms) > s.last_failure_ms {
            self.clear(&mut s);
        }
    }

    /// Records an authenticated inbound webhook handled cleanly (`200 OK`).
    pub fn record_inbound_ok(&self, now_ms: u64) {
        let mut s = lock(&self.state);
        s.last_inbound_ms = Some(now_ms);
    }

    /// Records a rejected inbound webhook (`401` / `404`) with query strings stripped from `path`
    /// and all secrets scrubbed via `sanitize_error_message`, returning the sanitized record.
    pub fn record_webhook_rejection(
        &self,
        now_ms: u64,
        status: u16,
        path_or_url: &str,
        reason: &str,
    ) -> WebhookRejection {
        let mut s = lock(&self.state);
        let stripped_path = path_or_url.split(['?', '#']).next().unwrap_or("");
        let clean_path = sanitize_diagnostic(stripped_path, &s.redacted_secrets, "/");
        let clean_reason = sanitize_diagnostic(reason, &s.redacted_secrets, "webhook rejected");
        let rejection = WebhookRejection {
            status,
            path: clean_path,
            reason: clean_reason,
            at_ms: now_ms,
        };
        s.rejected_webhooks = s.rejected_webhooks.saturating_add(1);
        s.last_webhook_rejection = Some(rejection.clone());
        rejection
    }

    /// Returns whether outbound sending is currently healthy.
    pub fn is_healthy(&self) -> bool {
        lock(&self.state).consecutive_send_failures < UNHEALTHY_CONSECUTIVE_FAILURES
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
            last_inbound_ms: s.last_inbound_ms,
            rejected_webhooks: s.rejected_webhooks,
            last_webhook_rejection: s.last_webhook_rejection.clone(),
        }
    }
}

/// Scrubs known secret literals, sensitive query parameters (`password=...`, `secret=...`,
/// `ouroWebhook=...`, `token=...`, etc.), and `Bearer` tokens from diagnostic strings, then
/// normalizes whitespace and bounds length.
pub(crate) fn sanitize_error_message(raw: &str, secrets: &[String]) -> String {
    sanitize_diagnostic(raw, secrets, "BlueBubbles outbound send failed")
}

fn sanitize_diagnostic(raw: &str, secrets: &[String], fallback: &str) -> String {
    let mut cleaned = raw.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            cleaned = cleaned.replace(secret.as_str(), "[REDACTED]");
        }
    }
    cleaned = redact_query_secrets(&cleaned);
    cleaned = redact_bearer_tokens(&cleaned);

    let normalized: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");

    if normalized.is_empty() {
        return fallback.to_string();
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
    const KEYS: [&str; 8] = [
        "password=",
        "secret=",
        "ourowebhook=",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_rejection_tracks_count_keeps_ok_and_redacts_secrets() {
        let health = SendHealth::new();
        health.register_secret("bb-pass-123");
        health.register_secret("hook-secret-456");

        let rej = health.record_webhook_rejection(
            1_000,
            404,
            "/bad-path?password=bb-pass-123&secret=wrong-sec&ouroWebhook=wrong-legacy",
            "rejected ?ouroWebhook=wrong-legacy&password=bb-pass-123 Bearer jwt-tok",
        );
        assert_eq!(rej.status, 404);
        assert_eq!(rej.path, "/bad-path");
        assert_eq!(rej.at_ms, 1_000);
        assert!(!rej.path.contains("bb-pass-123"));
        assert!(!rej.path.contains("wrong-sec"));
        assert!(!rej.path.contains("wrong-legacy"));
        assert!(!rej.reason.contains("bb-pass-123"));
        assert!(!rej.reason.contains("wrong-legacy"));
        assert!(!rej.reason.contains("jwt-tok"));
        assert!(rej.reason.contains("ouroWebhook=[REDACTED]"));
        assert!(rej.reason.contains("password=[REDACTED]"));

        let rej2 = health.record_webhook_rejection(
            2_000,
            401,
            "/bluebubbles-webhook/hook-secret-456#frag",
            "invalid webhook secret",
        );
        assert_eq!(rej2.path, "/bluebubbles-webhook/[REDACTED]");

        health.record_inbound_ok(3_000);
        let snap = health.snapshot();
        assert!(snap.ok);
        assert_eq!(snap.rejected_webhooks, 2);
        assert_eq!(snap.last_inbound_ms, Some(3_000));
        assert_eq!(snap.last_success_ms, None);
        assert_eq!(snap.last_webhook_rejection, Some(rej2));
    }

    #[test]
    fn sanitize_error_message_redacts_ourowebhook_query_param() {
        let cleaned = sanitize_error_message(
            "POST /bluebubbles-webhook?password=pw1&ouroWebhook=wh2&other=visible",
            &[],
        );
        assert!(!cleaned.contains("pw1"));
        assert!(!cleaned.contains("wh2"));
        assert!(cleaned.contains("password=[REDACTED]"));
        assert!(cleaned.contains("ouroWebhook=[REDACTED]"));
        assert!(cleaned.contains("other=visible"));
    }
}
