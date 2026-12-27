//! Health of `sense-teams`, as `GET /health` reports it.
//!
//! Tracks consecutive Teams Bot Framework connector send and OAuth token failures so
//! `GET /health` stops claiming `200 OK` when outbound Teams delivery is persistently broken,
//! alongside when Teams last reached the webhook and secret-redacted webhook rejections, so
//! "why is my bot silent?" has an answer on one loopback URL.

use crate::hub::lock;
use ouro_sense_sdk::{HealthPublisher, SenseClient};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Consecutive outbound send/token failures required before `GET /health` reports `503 Service
/// Unavailable`. A single transient blip keeps health `200 OK` while sustained breakage fails
/// loudly.
pub const UNHEALTHY_CONSECUTIVE_FAILURES: u32 = 2;

const MAX_LAST_ERROR_CHARS: usize = 256;

/// A webhook request the sense refused: status, path (query stripped) and why, all scrubbed of
/// secrets.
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
    /// When Teams last delivered a verified activity the webhook accepted.
    pub last_inbound_ms: Option<u64>,
    /// Webhook requests refused since start (bad token, wrong path or method, foreign tenant...).
    pub rejected_webhooks: u64,
    pub last_webhook_rejection: Option<WebhookRejection>,
}

/// The `GET /health` body: [`SendHealthSnapshot`]'s counters plus the live link facts.
/// `ok` holds only when the sense is linked to the host, outbound sends are healthy and the
/// agent's model provider doesn't refuse its sign-in, since any one of them leaves Teams
/// unanswered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReport {
    pub ok: bool,
    /// The Sense Protocol link to the Ouroboros host is up.
    pub connected: bool,
    /// The link and the sends to Teams work, whatever the model does.
    #[serde(default)]
    pub teams_ok: bool,
    /// The agent's model provider refuses its sign-in, as the host said in its last heartbeat
    /// answer: messages are taken in and wait unanswered.
    #[serde(default)]
    pub model_login_rejected: bool,
    /// Conversation references saved to the conversations file, so proactive sends survive a
    /// restart (0 when no file is configured).
    pub persisted_routes: usize,
    pub consecutive_send_failures: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_failure_ms: Option<u64>,
    pub last_success_ms: Option<u64>,
    pub last_inbound_ms: Option<u64>,
    pub rejected_webhooks: u64,
    pub last_webhook_rejection: Option<WebhookRejection>,
    /// The Microsoft app id of the bot this sense serves.
    #[serde(default)]
    pub app_id: String,
    /// The latest probe nonces that reached the webhook ([`Probes`]), oldest first.
    #[serde(default)]
    pub probes: Vec<String>,
}

impl HealthReport {
    pub fn new(
        send: SendHealthSnapshot,
        connected: bool,
        model_login_rejected: bool,
        persisted_routes: usize,
    ) -> Self {
        let teams_ok = send.ok && connected;
        Self {
            ok: teams_ok && !model_login_rejected,
            connected,
            teams_ok,
            model_login_rejected,
            persisted_routes,
            consecutive_send_failures: send.consecutive_send_failures,
            last_error: send.last_error,
            last_failure_ms: send.last_failure_ms,
            last_success_ms: send.last_success_ms,
            last_inbound_ms: send.last_inbound_ms,
            rejected_webhooks: send.rejected_webhooks,
            last_webhook_rejection: send.last_webhook_rejection,
            app_id: String::new(),
            probes: Vec::new(),
        }
    }
}

/// How many probe nonces are kept.
const PROBES_KEPT: usize = 32;

/// Nonces the daemon sent through this machine's public address (`X-Ouro-Probe` on a `GET` of
/// the webhook). Seeing its own nonce in the loopback report tells the daemon that the address
/// reaches this sense, before it points the bot there.
#[derive(Debug, Default)]
pub struct Probes(Mutex<VecDeque<String>>);

impl Probes {
    /// Keeps `nonce` when it looks like one: 16 to 64 hex digits.
    pub fn record(&self, nonce: &str) {
        let nonce = nonce.trim();
        if !(16..=64).contains(&nonce.len()) || !nonce.chars().all(|c| c.is_ascii_hexdigit()) {
            return;
        }
        let mut kept = lock(&self.0);
        kept.push_back(nonce.to_string());
        while kept.len() > PROBES_KEPT {
            kept.pop_front();
        }
    }

    pub fn recent(&self) -> Vec<String> {
        lock(&self.0).iter().cloned().collect()
    }
}

/// Everything `GET /health` reads: the send and webhook counters, plus three live probes (is the
/// host link up, does the model's provider refuse the sign-in, how many conversation references
/// persist). The probes are closures, so the
/// listener holds no strong reference to the protocol client or the hub.
pub struct HealthSources {
    pub send: Arc<SendHealth>,
    pub connected: Box<dyn Fn() -> bool + Send + Sync>,
    pub model_login_rejected: Box<dyn Fn() -> bool + Send + Sync>,
    pub persisted_routes: Box<dyn Fn() -> usize + Send + Sync>,
    pub app_id: String,
    pub probes: Probes,
}

impl HealthSources {
    pub fn report(&self) -> HealthReport {
        let mut report = HealthReport::new(
            self.send.snapshot(),
            (self.connected)(),
            (self.model_login_rejected)(),
            (self.persisted_routes)(),
        );
        report.app_id.clone_from(&self.app_id);
        report.probes = self.probes.recent();
        report
    }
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

/// Thread-safe tracker for Teams Bot Framework connector send and token health.
#[derive(Debug, Default)]
pub struct SendHealth {
    state: Mutex<SendHealthState>,
    publisher: HealthPublisher,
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
        drop(s);
        self.publish();
    }

    /// Records a failed outbound send or token fetch with a sanitized error message.
    pub fn record_failure(&self, now_ms: u64, err: &str) {
        let mut s = lock(&self.state);
        let sanitized = sanitize_error_message(err, &s.redacted_secrets);
        s.consecutive_send_failures = s.consecutive_send_failures.saturating_add(1);
        s.last_error = Some(sanitized);
        s.last_failure_ms = Some(now_ms);
        drop(s);
        self.publish();
    }

    /// From now on, tells the daemon over `client` when sends to Teams fail in a row, and when
    /// they work again ([`SendHealth::problem`]).
    pub fn publish_to(&self, client: &Arc<SenseClient>) {
        self.publisher.attach(client);
    }

    fn publish(&self) {
        self.publisher.publish(|| self.problem());
    }

    /// What the daemon is told while sends to Teams (or the bot token they need) fail in a row:
    /// people on Teams aren't hearing back. `None` while sending works.
    pub fn problem(&self) -> Option<String> {
        let s = lock(&self.state);
        (s.consecutive_send_failures >= UNHEALTHY_CONSECUTIVE_FAILURES).then(|| {
            format!(
                "{} sends to Teams failed in a row, so people on Teams aren't hearing back (last error: {})",
                s.consecutive_send_failures,
                s.last_error.as_deref().unwrap_or("none given")
            )
        })
    }

    /// Records a verified activity the webhook accepted (`200 OK`).
    pub fn record_inbound_ok(&self, now_ms: u64) {
        lock(&self.state).last_inbound_ms = Some(now_ms);
    }

    /// Records a refused webhook request with the query and fragment stripped from
    /// `path_or_url` and every secret scrubbed from both it and `reason`; returns what was kept.
    pub fn record_webhook_rejection(
        &self,
        now_ms: u64,
        status: u16,
        path_or_url: &str,
        reason: &str,
    ) -> WebhookRejection {
        let mut s = lock(&self.state);
        let path = path_or_url.split(['?', '#']).next().unwrap_or_default();
        let rejection = WebhookRejection {
            status,
            path: sanitize_diagnostic(path, &s.redacted_secrets, "/"),
            reason: sanitize_diagnostic(reason, &s.redacted_secrets, "webhook rejected"),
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
            last_inbound_ms: s.last_inbound_ms,
            rejected_webhooks: s.rejected_webhooks,
            last_webhook_rejection: s.last_webhook_rejection.clone(),
        }
    }
}

/// Scrubs known secret literals, sensitive query/form parameters, `Bearer` tokens, and raw JWTs
/// from diagnostic strings, then normalizes whitespace and bounds length.
pub(crate) fn sanitize_error_message(raw: &str, secrets: &[String]) -> String {
    sanitize_diagnostic(raw, secrets, "Teams outbound send failed")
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
    cleaned = redact_jwts(&cleaned);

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
