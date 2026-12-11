//! Non-destructive live `/health` self-check for `sense-imessage` surfaced by `ouro-v2 doctor`.
//!
//! When `senses.imessage.enabled` (or `senses.bluebubbles.enabled`) is true, or an `imessage`
//! sense is attached to the daemon's `ouro-sense-host`, `doctor` probes `sense-imessage`'s
//! loopback `GET /health` endpoint with a tight timeout and converts inbound webhook rejections
//! (`rejected_webhooks > 0`) or outbound send failures (`consecutive_send_failures > 0`) into
//! secret-redacted `Warning` diagnostics with concrete repair instructions.

use ouro_core::redact::SecretRedactor;
use ouro_mind::diagnostics::codes;
use ouro_mind::{Bundle, Diagnostic, RepairActor, SenseConfig, Severity};
use ouro_sense_host::host::Host;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Read as _;
use std::time::Duration;

pub const DEFAULT_IMESSAGE_HEALTH_URL: &str = "http://127.0.0.1:18790/health";
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

const MAX_HEALTH_BODY_BYTES: usize = 64 * 1024;
const MAX_DIAGNOSTIC_CHARS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IMessageWebhookRejection {
    pub status: u16,
    pub path: String,
    pub reason: String,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IMessageHealthSnapshot {
    pub ok: bool,
    #[serde(default)]
    pub consecutive_send_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_ms: Option<u64>,
    #[serde(default)]
    pub last_success_ms: Option<u64>,
    #[serde(default)]
    pub last_inbound_ms: Option<u64>,
    #[serde(default)]
    pub rejected_webhooks: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_webhook_rejection: Option<IMessageWebhookRejection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IMessageHealthReport {
    pub url: String,
    pub snapshot: IMessageHealthSnapshot,
    pub diagnostics: Vec<Diagnostic>,
}

impl IMessageHealthReport {
    pub fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "reachable": true,
            "ok": self.snapshot.ok,
            "consecutive_send_failures": self.snapshot.consecutive_send_failures,
            "last_error": self.snapshot.last_error,
            "last_failure_ms": self.snapshot.last_failure_ms,
            "last_success_ms": self.snapshot.last_success_ms,
            "last_inbound_ms": self.snapshot.last_inbound_ms,
            "rejected_webhooks": self.snapshot.rejected_webhooks,
            "last_webhook_rejection": self.snapshot.last_webhook_rejection,
        })
    }
}

/// Returns `true` only for plaintext loopback HTTP URLs (`127.0.0.1`, `localhost`, `[::1]`) with
/// no userinfo segment so `doctor` never makes outbound network requests to external hosts.
pub fn is_loopback_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("http://") {
        return false;
    }
    let rest = &trimmed[7..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if let Some(after_bracket) = authority.strip_prefix("[::1]") {
        return after_bracket.is_empty()
            || after_bracket
                .strip_prefix(':')
                .is_some_and(|p| p.parse::<u16>().is_ok());
    }
    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port) = port_opt
        && port.parse::<u16>().is_err()
    {
        return false;
    }
    host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")
}

fn normalize_health_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else if let Some(port) = trimmed.strip_prefix("0.0.0.0:") {
        format!("http://127.0.0.1:{port}")
    } else if let Some(port) = trimmed.strip_prefix("[::]:") {
        format!("http://[::1]:{port}")
    } else {
        format!("http://{trimmed}")
    };

    if !is_loopback_http_url(&with_scheme) {
        return None;
    }

    let rest = &with_scheme[7..];
    let normalized = match rest.find('/') {
        None => format!("{with_scheme}/health"),
        Some(idx) if &rest[idx..] == "/" => format!("{with_scheme}health"),
        Some(_) => with_scheme,
    };
    is_loopback_http_url(&normalized).then_some(normalized)
}

fn port_from_value(v: &Value) -> Option<u16> {
    if let Some(n) = v.as_u64() {
        return u16::try_from(n).ok().filter(|&p| p > 0);
    }
    v.as_str()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
}

fn url_from_sense_settings(sc: &SenseConfig) -> Option<String> {
    for key in ["health_url", "healthUrl"] {
        if let Some(raw) = sc.settings.get(key).and_then(Value::as_str) {
            return normalize_health_url(raw);
        }
    }
    for key in ["listen", "listen_addr", "listenAddr"] {
        if let Some(raw) = sc.settings.get(key).and_then(Value::as_str) {
            return normalize_health_url(raw);
        }
    }
    for key in ["port", "webhook_port", "webhookPort"] {
        if let Some(val) = sc.settings.get(key) {
            return port_from_value(val).map(|p| format!("http://127.0.0.1:{p}/health"));
        }
    }
    Some(DEFAULT_IMESSAGE_HEALTH_URL.to_string())
}

/// Resolves the loopback `sense-imessage` `/health` URL to probe, or `None` when the bundle
/// neither enables `imessage`/`bluebubbles` nor has an attached `imessage`/`bluebubbles` sense.
pub fn resolve_imessage_health_url(bundle: &Bundle, sense_host: Option<&Host>) -> Option<String> {
    let enabled_cfg = ["imessage", "bluebubbles"]
        .into_iter()
        .find_map(|name| bundle.agent.senses.get(name).filter(|sc| sc.enabled));

    if let Some(sc) = enabled_cfg {
        return url_from_sense_settings(sc);
    }

    let host_connected = sense_host.is_some_and(|h| {
        h.is_connected("imessage")
            || h.health("imessage").is_some()
            || h.is_connected("bluebubbles")
            || h.health("bluebubbles").is_some()
    });
    if host_connected {
        if let Some(sc) = bundle
            .agent
            .senses
            .get("imessage")
            .or_else(|| bundle.agent.senses.get("bluebubbles"))
        {
            return url_from_sense_settings(sc);
        }
        return Some(DEFAULT_IMESSAGE_HEALTH_URL.to_string());
    }

    None
}

/// Probes a loopback `sense-imessage` `GET /health` endpoint non-destructively.
///
/// Parses both `200 OK` and `503 Service Unavailable` JSON bodies (since `sense-imessage` returns
/// `503` with the `SendHealthSnapshot` JSON payload once consecutive outbound send failures reach
/// its unhealthy threshold). Returns `None` if the URL is non-loopback, unreachable, timed out, or
/// does not return a `sense-imessage` health object.
pub fn probe_imessage_health(url: &str, timeout: Duration) -> Option<IMessageHealthSnapshot> {
    if !is_loopback_http_url(url) {
        return None;
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout(timeout)
        .redirects(0)
        .build();
    let resp = match agent.get(url).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(_)) => return None,
    };

    let mut body = Vec::new();
    let limit = (MAX_HEALTH_BODY_BYTES as u64).saturating_add(1);
    if resp
        .into_reader()
        .take(limit)
        .read_to_end(&mut body)
        .is_err()
    {
        return None;
    }
    if body.len() > MAX_HEALTH_BODY_BYTES {
        return None;
    }

    let raw_val: Value = serde_json::from_slice(&body).ok()?;
    let obj = raw_val.as_object()?;
    if !obj.get("ok").is_some_and(Value::is_boolean) {
        return None;
    }
    if !obj.contains_key("rejected_webhooks") && !obj.contains_key("consecutive_send_failures") {
        return None;
    }
    serde_json::from_value(raw_val).ok()
}

/// Evaluates `sense-imessage` `/health` for `bundle` and returns a redacted report + `Warning`
/// diagnostics when `sense-imessage` is enabled/attached and its loopback `/health` is reachable.
pub fn check_bundle_imessage_health(
    bundle: &Bundle,
    sense_host: Option<&Host>,
    redactor: &SecretRedactor,
) -> Option<IMessageHealthReport> {
    let url = resolve_imessage_health_url(bundle, sense_host)?;
    let raw_snap = probe_imessage_health(&url, DEFAULT_PROBE_TIMEOUT)?;
    Some(build_report(url, raw_snap, redactor))
}

pub fn build_report(
    url: String,
    raw_snap: IMessageHealthSnapshot,
    redactor: &SecretRedactor,
) -> IMessageHealthReport {
    let snapshot = redact_snapshot(&raw_snap, redactor);
    let diagnostics = diagnostics_from_imessage_health(&snapshot);
    IMessageHealthReport {
        url,
        snapshot,
        diagnostics,
    }
}

fn redact_snapshot(
    snap: &IMessageHealthSnapshot,
    redactor: &SecretRedactor,
) -> IMessageHealthSnapshot {
    let last_error = snap
        .last_error
        .as_deref()
        .map(|s| sanitize_diagnostic(s, redactor, "BlueBubbles outbound send failed"));
    let last_webhook_rejection =
        snap.last_webhook_rejection
            .as_ref()
            .map(|rej| IMessageWebhookRejection {
                status: rej.status,
                path: sanitize_path(&rej.path, redactor),
                reason: sanitize_diagnostic(&rej.reason, redactor, "webhook rejected"),
                at_ms: rej.at_ms,
            });
    IMessageHealthSnapshot {
        ok: snap.ok,
        consecutive_send_failures: snap.consecutive_send_failures,
        last_error,
        last_failure_ms: snap.last_failure_ms,
        last_success_ms: snap.last_success_ms,
        last_inbound_ms: snap.last_inbound_ms,
        rejected_webhooks: snap.rejected_webhooks,
        last_webhook_rejection,
    }
}

fn diagnostics_from_imessage_health(snap: &IMessageHealthSnapshot) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if snap.rejected_webhooks > 0 {
        let message = match &snap.last_webhook_rejection {
            Some(rej) => format!(
                "sense-imessage rejected {} webhook(s); last rejection: HTTP {} on `{}` ({}) at {}ms",
                snap.rejected_webhooks, rej.status, rej.path, rej.reason, rej.at_ms
            ),
            None => format!(
                "sense-imessage rejected {} webhook(s)",
                snap.rejected_webhooks
            ),
        };
        diagnostics.push(Diagnostic::new(
            Severity::Warning,
            codes::IMESSAGE_WEBHOOK_REJECTED,
            message,
            RepairActor::AgentRunnable,
            "check BlueBubbles webhook URL/secret (verify path is /webhook or /bluebubbles-webhook and X-Ouro-Webhook-Secret / ?secret= / ?ouroWebhook= matches sense-imessage --webhook-secret-file)",
        ));
    }
    if snap.consecutive_send_failures > 0 {
        let message = match &snap.last_error {
            Some(err) => format!(
                "sense-imessage has {} consecutive outbound send failure(s); last error: {err}",
                snap.consecutive_send_failures
            ),
            None => format!(
                "sense-imessage has {} consecutive outbound send failure(s)",
                snap.consecutive_send_failures
            ),
        };
        diagnostics.push(Diagnostic::new(
            Severity::Warning,
            codes::IMESSAGE_SEND_FAILING,
            message,
            RepairActor::AgentRunnable,
            "check BlueBubbles server reachability, password, macOS Messages/Automation permissions, and BlueBubbles webhook URL/secret",
        ));
    }
    diagnostics
}

fn sanitize_path(raw: &str, redactor: &SecretRedactor) -> String {
    let stripped = raw.split(['?', '#']).next().unwrap_or("");
    sanitize_diagnostic(stripped, redactor, "/")
}

fn sanitize_diagnostic(raw: &str, redactor: &SecretRedactor, fallback: &str) -> String {
    let mut cleaned = redact_query_secrets(raw);
    cleaned = redact_bearer_tokens(&cleaned);
    cleaned = redactor.redact(&cleaned);
    let normalized: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return fallback.to_string();
    }
    if normalized.chars().count() > MAX_DIAGNOSTIC_CHARS {
        let mut out: String = normalized
            .chars()
            .take(MAX_DIAGNOSTIC_CHARS.saturating_sub(3))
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
                let Some(ch) = input[i..].chars().next() else {
                    break;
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
                let Some(ch) = input[i..].chars().next() else {
                    break;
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
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn spawn_mock_health_server(
        status: u16,
        reason_phrase: &'static str,
        body: String,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 {status} {reason_phrase}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/health"), handle)
    }

    #[test]
    fn healthy_imessage_health_produces_zero_warnings() {
        let body = json!({
            "ok": true,
            "consecutive_send_failures": 0,
            "last_success_ms": 1_000,
            "last_inbound_ms": 2_000,
            "rejected_webhooks": 0
        })
        .to_string();
        let (url, handle) = spawn_mock_health_server(200, "OK", body);

        let snap = probe_imessage_health(&url, Duration::from_secs(2)).unwrap();
        let report = build_report(url, snap, &SecretRedactor::new());
        handle.join().unwrap();

        assert!(report.snapshot.ok);
        assert_eq!(report.snapshot.rejected_webhooks, 0);
        assert_eq!(report.snapshot.consecutive_send_failures, 0);
        assert!(report.diagnostics.is_empty());
    }

    #[test]
    fn rejected_webhooks_surfaces_redacted_warning_and_concrete_fix() {
        let body = json!({
            "ok": true,
            "consecutive_send_failures": 0,
            "last_success_ms": 1_000,
            "last_inbound_ms": null,
            "rejected_webhooks": 3,
            "last_webhook_rejection": {
                "status": 401,
                "path": "/bluebubbles-webhook?password=bb-secret-val&ouroWebhook=hook-tok-99",
                "reason": "invalid webhook secret for ?ouroWebhook=hook-tok-99 Bearer jwt-abc",
                "at_ms": 42_000
            }
        })
        .to_string();
        let (url, handle) = spawn_mock_health_server(200, "OK", body);

        let redactor = SecretRedactor::new();
        redactor.add_vault_value("vault-only-secret");
        let snap = probe_imessage_health(&url, Duration::from_secs(2)).unwrap();
        let report = build_report(url, snap, &redactor);
        handle.join().unwrap();

        assert_eq!(report.diagnostics.len(), 1);
        let d = &report.diagnostics[0];
        assert_eq!(d.severity, Severity::Warning);
        assert_eq!(d.code, codes::IMESSAGE_WEBHOOK_REJECTED);
        assert_eq!(d.actor, RepairActor::AgentRunnable);
        assert!(d.message.contains("3 webhook(s)"), "{}", d.message);
        assert!(d.message.contains("HTTP 401"), "{}", d.message);
        assert!(d.message.contains("/bluebubbles-webhook"), "{}", d.message);
        assert!(!d.message.contains("bb-secret-val"), "{}", d.message);
        assert!(!d.message.contains("hook-tok-99"), "{}", d.message);
        assert!(!d.message.contains("jwt-abc"), "{}", d.message);
        assert!(
            d.repair.contains("check BlueBubbles webhook URL/secret"),
            "{}",
            d.repair
        );
    }

    #[test]
    fn consecutive_send_failures_on_http_503_and_rejected_webhooks_surface_both_warnings() {
        let body = json!({
            "ok": false,
            "consecutive_send_failures": 2,
            "last_error": "BlueBubbles HTTP 500 on /api/v1/message/text?password=super-secret-pw: AppleEvent -1743",
            "last_failure_ms": 50_000,
            "last_success_ms": 10_000,
            "last_inbound_ms": 49_000,
            "rejected_webhooks": 1,
            "last_webhook_rejection": {
                "status": 404,
                "path": "/wrong-path",
                "reason": "unknown webhook path",
                "at_ms": 48_000
            }
        })
        .to_string();
        let (url, handle) = spawn_mock_health_server(503, "Service Unavailable", body);

        let snap = probe_imessage_health(&url, Duration::from_secs(2)).unwrap();
        let report = build_report(url, snap, &SecretRedactor::new());
        handle.join().unwrap();

        assert!(!report.snapshot.ok);
        assert_eq!(report.diagnostics.len(), 2);

        let webhook_diag = report
            .diagnostics
            .iter()
            .find(|d| d.code == codes::IMESSAGE_WEBHOOK_REJECTED)
            .expect("webhook rejection diagnostic");
        assert_eq!(webhook_diag.severity, Severity::Warning);
        assert!(webhook_diag.message.contains("HTTP 404"));
        assert!(webhook_diag.message.contains("/wrong-path"));
        assert!(
            webhook_diag
                .repair
                .contains("check BlueBubbles webhook URL/secret")
        );

        let send_diag = report
            .diagnostics
            .iter()
            .find(|d| d.code == codes::IMESSAGE_SEND_FAILING)
            .expect("send failing diagnostic");
        assert_eq!(send_diag.severity, Severity::Warning);
        assert!(
            send_diag
                .message
                .contains("2 consecutive outbound send failure(s)")
        );
        assert!(send_diag.message.contains("AppleEvent -1743"));
        assert!(!send_diag.message.contains("super-secret-pw"));
        assert!(send_diag.message.contains("password=[REDACTED]"));
    }

    #[test]
    fn refuses_non_loopback_urls_and_ignores_unrelated_json() {
        assert!(is_loopback_http_url("http://127.0.0.1:18790/health"));
        assert!(is_loopback_http_url("http://localhost:18790/health"));
        assert!(is_loopback_http_url("http://[::1]:18790/health"));
        assert!(!is_loopback_http_url("https://example.com/health"));
        assert!(!is_loopback_http_url("http://10.0.0.5:18790/health"));
        assert!(!is_loopback_http_url(
            "http://127.0.0.1@evil.example/health"
        ));
        assert!(
            probe_imessage_health("https://example.invalid/health", Duration::from_millis(50))
                .is_none()
        );

        let (url, handle) =
            spawn_mock_health_server(200, "OK", json!({"status": "other-service"}).to_string());
        assert!(probe_imessage_health(&url, Duration::from_secs(2)).is_none());
        handle.join().unwrap();
    }
}
