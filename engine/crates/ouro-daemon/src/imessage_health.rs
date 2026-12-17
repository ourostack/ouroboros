//! Non-destructive live self-checks surfaced by `ouro-v2 doctor` and `ouro-v2 status`.
//!
//! - **sense-imessage `/health`.** When `senses.imessage.enabled` (or `senses.bluebubbles.enabled`)
//!   is true, or an `imessage` sense is attached to the daemon's `ouro-sense-host`, `doctor`
//!   probes `sense-imessage`'s loopback `GET /health` endpoint with a tight timeout and converts
//!   inbound webhook rejections (`rejected_webhooks > 0`) or outbound send failures
//!   (`consecutive_send_failures > 0`) into secret-redacted `Warning` diagnostics with concrete
//!   repair instructions.
//! - **sense-ahp `/health`.** When `senses.ahp.enabled` is true, `doctor` probes the Copilot app
//!   sense's loopback `GET /health` at the address `senses.ahp.listen` names (the one sense-ahp
//!   was started with, `--listen`) and warns when nothing answers there, when the sense is not
//!   connected to the daemon, when it reports a problem, or when it refused frames
//!   (`failed_frames > 0`).
//! - **sense-teams `/health`.** When `senses.teams.enabled` is true, `doctor` probes the Teams
//!   sense's loopback `GET /health` at the address `senses.teams.listen` names (the `--listen`
//!   sense-teams was started with; `0.0.0.0:<port>` is probed at `127.0.0.1:<port>`) and warns
//!   when nothing answers there, when the sense is not connected to the daemon
//!   (`connected == false`), when it refused webhook requests (`rejected_webhooks > 0`), or when
//!   its sends to Teams are failing (`consecutive_send_failures > 0`).
//! - **sense-mail `/health`.** When `senses.mail.enabled` is true, `doctor` probes the mail
//!   sense's loopback `GET /health` at the address `senses.mail.health_listen` names (the
//!   `--health-listen` sense-mail was started with) and warns when nothing answers there, when
//!   the sense is not connected to the daemon, when its mailbox reads are failing
//!   (`consecutive_poll_failures > 0`), or when its sends are failing
//!   (`consecutive_send_failures > 0`).
//! - **sense-a2a `/health`.** When `senses.a2a.enabled` is true, `doctor` probes the
//!   agent-to-agent sense's loopback `GET /health` at the address `senses.a2a.listen` names (the
//!   `--listen` sense-a2a was started with; `0.0.0.0:<port>` is probed at `127.0.0.1:<port>`)
//!   and warns when nothing answers there, when the sense is not connected to the daemon, when it
//!   refused requests from other agents (`rejected_requests > 0`), or when its sends to them are
//!   failing (`consecutive_send_failures > 0`).
//! - **Runtime self-healing scorecard.** Counts read from `state/ouro.db` through a read-only
//!   SQLite connection: sense turns still incomplete, outbound sends with no receipt, and active
//!   habits whose last runs all failed, beside the live senses' rejected webhooks and send
//!   failures. A counter past its [`SelfHealingThresholds`] becomes a `Warning` an agent can
//!   repair. The scorecard's JSON holds numbers only: no message text, error text or payload.

use crate::Daemon;
use crate::sense_bridge::{default_sense_socket_path, sense_token_path};
use ouro_arc::{QueryOptions, bundle_db_path, query_readonly_sql};
use ouro_core::redact::SecretRedactor;
use ouro_mind::{Bundle, Diagnostic, RepairActor, SenseConfig, Severity};
use ouro_sense_host::host::Host;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

/// The diagnostic codes these checks raise. The iMessage codes belong to `ouro_mind` and are
/// re-exported so every code `doctor` adds from here is named in one place.
pub mod codes {
    pub use ouro_mind::diagnostics::codes::{IMESSAGE_SEND_FAILING, IMESSAGE_WEBHOOK_REJECTED};

    /// Nothing answered sense-ahp's `/health` at the address `senses.ahp` names.
    pub const AHP_SENSE_UNREACHABLE: &str = "ahp_sense_unreachable";
    /// sense-ahp answered, but its link to the daemon is down.
    pub const AHP_SENSE_DISCONNECTED: &str = "ahp_sense_disconnected";
    /// sense-ahp answered not ok for another reason: it is shutting down, or its state file does
    /// not save.
    pub const AHP_SENSE_UNHEALTHY: &str = "ahp_sense_unhealthy";
    /// sense-ahp refused frames it could not parse or route.
    pub const AHP_FRAMES_FAILING: &str = "ahp_frames_failing";
    /// `senses.ahp` is enabled but names no fixed loopback address, so `/health` cannot be found.
    pub const AHP_HEALTH_UNCONFIGURED: &str = "ahp_health_unconfigured";
    /// Nothing answered sense-teams' `/health` at the address `senses.teams` names.
    pub const TEAMS_SENSE_UNREACHABLE: &str = "teams_sense_unreachable";
    /// sense-teams answered, but its link to the daemon is down.
    pub const TEAMS_SENSE_DISCONNECTED: &str = "teams_sense_disconnected";
    /// sense-teams answered not ok, and neither its link nor its sends say why.
    pub const TEAMS_SENSE_UNHEALTHY: &str = "teams_sense_unhealthy";
    /// sense-teams refused webhook requests: a token that did not verify, a path other than
    /// `/api/messages`, a tenant it does not allow.
    pub const TEAMS_WEBHOOK_REJECTED: &str = "teams_webhook_rejected";
    /// sense-teams' sends to Teams are failing, the latest ones in a row.
    pub const TEAMS_SEND_FAILING: &str = "teams_send_failing";
    /// `senses.teams` is enabled but names no address on this machine, so `/health` cannot be
    /// found.
    pub const TEAMS_HEALTH_UNCONFIGURED: &str = "teams_health_unconfigured";
    /// Nothing answered sense-mail's `/health` at the address `senses.mail` names.
    pub const MAIL_SENSE_UNREACHABLE: &str = "mail_sense_unreachable";
    /// sense-mail answered, but its link to the daemon is down.
    pub const MAIL_SENSE_DISCONNECTED: &str = "mail_sense_disconnected";
    /// sense-mail answered not ok, and neither its link, its mailbox reads nor its sends say why.
    pub const MAIL_SENSE_UNHEALTHY: &str = "mail_sense_unhealthy";
    /// sense-mail's reads of the mailbox are failing, the latest ones in a row.
    pub const MAIL_POLL_FAILING: &str = "mail_poll_failing";
    /// sense-mail's sends are failing, the latest ones in a row.
    pub const MAIL_SEND_FAILING: &str = "mail_send_failing";
    /// `senses.mail` is enabled but names no `/health` address on this machine's loopback.
    pub const MAIL_HEALTH_UNCONFIGURED: &str = "mail_health_unconfigured";
    /// Nothing answered sense-a2a's `/health` at the address `senses.a2a` names.
    pub const A2A_SENSE_UNREACHABLE: &str = "a2a_sense_unreachable";
    /// sense-a2a answered, but its link to the daemon is down.
    pub const A2A_SENSE_DISCONNECTED: &str = "a2a_sense_disconnected";
    /// sense-a2a answered not ok, and neither its link nor its sends say why.
    pub const A2A_SENSE_UNHEALTHY: &str = "a2a_sense_unhealthy";
    /// sense-a2a refused requests from other agents: unsigned or unverifiable messages, replays,
    /// a caller over its rate limit, or a daemon too busy to take them.
    pub const A2A_REQUESTS_REJECTED: &str = "a2a_requests_rejected";
    /// sense-a2a's sends to other agents are failing, the latest ones in a row.
    pub const A2A_SEND_FAILING: &str = "a2a_send_failing";
    /// `senses.a2a` is enabled but names no address on this machine, so `/health` cannot be
    /// found.
    pub const A2A_HEALTH_UNCONFIGURED: &str = "a2a_health_unconfigured";
    /// Sense turns stayed incomplete past the stuck-turn threshold.
    pub const TURN_STUCK: &str = "turn_stuck";
    /// Outbound sends stayed without a receipt past the stuck-send threshold.
    pub const OUTBOUND_SEND_UNRESOLVED: &str = "outbound_send_unresolved";
    /// Active habits failed their last runs, as many in a row as the streak threshold or more.
    pub const HABIT_FAILING_REPEATEDLY: &str = "habit_failing_repeatedly";
    /// Turns failed within the recent-failure window; the latest one's error says why.
    pub const TURN_FAILED_RECENTLY: &str = "turn_failed_recently";
    /// `state/ouro.db` exists but could not be read.
    pub const RUNTIME_STATE_UNREADABLE: &str = "runtime_state_unreadable";
}

pub const DEFAULT_IMESSAGE_HEALTH_URL: &str = "http://127.0.0.1:18790/health";
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// The Copilot app sense's id: its key under `senses` and the id it registers with the host.
pub const AHP_SENSE_ID: &str = "ahp";
/// The Teams sense's id: its key under `senses` and the id it registers with the host.
pub const TEAMS_SENSE_ID: &str = "teams";
/// The mail sense's id: its key under `senses` and the id it registers with the host.
pub const MAIL_SENSE_ID: &str = "mail";
/// The agent-to-agent sense's id: its key under `senses` and the id it registers with the host.
pub const A2A_SENSE_ID: &str = "a2a";
/// The `schema` of [`SelfHealingScorecard::to_json`].
pub const SELF_HEALING_SCHEMA: &str = "ouro.self_healing.v1";

const MAX_HEALTH_BODY_BYTES: usize = 64 * 1024;
const MAX_DIAGNOSTIC_CHARS: usize = 256;
/// Habits the repeated-failure warning names one by one before it counts the rest.
const MAX_NAMED_HABITS: usize = 5;
/// How many recently failed turns `doctor` and `status` show.
const MAX_NAMED_FAILED_TURNS: usize = 5;
/// Habit receipt outcomes that count as a failed run. Any other outcome ends a failure streak.
const FAILED_RUN_OUTCOMES: [&str; 6] = [
    "failed",
    "timed_out",
    "loop_broken",
    "budget_exceeded",
    "abandoned",
    "undelivered",
];

/// The last webhook request a sense refused, as its `/health` reports it. sense-imessage and
/// sense-teams report the same shape, and so does sense-a2a for the last request it refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookRejection {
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
    pub last_webhook_rejection: Option<WebhookRejection>,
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

/// The `host:port` part of a URL [`is_loopback_http_url`] accepted.
fn url_authority(url: &str) -> &str {
    let rest = url.get(7..).unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

fn normalize_health_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if let Some(rest) = trimmed
        .get(..5)
        .filter(|scheme| scheme.eq_ignore_ascii_case("ws://"))
        .and_then(|_| trimmed.get(5..))
    {
        format!("http://{rest}")
    } else if trimmed.contains("://") {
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
    // Port 0 asks the sense to pick a free port, so it names no address anything could probe.
    let port = url_authority(&with_scheme).rsplit_once(':').map(|(_, p)| p);
    if port.is_some_and(|p| p.parse::<u16>() == Ok(0)) {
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

/// The `/health` URL a sense's settings name, from the first of `health_url`, the `listen`
/// address, or `port` that is set. `None` when they name none; `Some(None)` when the one they
/// name is not a fixed loopback address.
fn configured_health_url(sc: &SenseConfig) -> Option<Option<String>> {
    for key in [
        "health_url",
        "healthUrl",
        "listen",
        "listen_addr",
        "listenAddr",
    ] {
        if let Some(raw) = sc.settings.get(key).and_then(Value::as_str) {
            return Some(normalize_health_url(raw));
        }
    }
    for key in ["port", "webhook_port", "webhookPort"] {
        if let Some(val) = sc.settings.get(key) {
            return Some(port_from_value(val).map(|p| format!("http://127.0.0.1:{p}/health")));
        }
    }
    None
}

fn url_from_sense_settings(sc: &SenseConfig) -> Option<String> {
    configured_health_url(sc).unwrap_or_else(|| Some(DEFAULT_IMESSAGE_HEALTH_URL.to_string()))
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

/// GETs a loopback `/health` URL within `timeout` and returns its JSON body whatever the status,
/// since senses answer `503` with the same report when they are unhealthy. `Err` says in a few
/// words why no JSON came back.
fn fetch_loopback_health_json(url: &str, timeout: Duration) -> Result<Value, String> {
    if !is_loopback_http_url(url) {
        return Err("not a loopback http:// address".into());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout(timeout)
        .redirects(0)
        .build();
    let no_answer = || format!("no complete answer within {} ms", timeout.as_millis());
    let resp = match agent.get(url).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(t)) => {
            return Err(match t.kind() {
                ureq::ErrorKind::ConnectionFailed => "could not connect".into(),
                ureq::ErrorKind::Io => no_answer(),
                other => format!("the request failed: {other}"),
            });
        }
    };

    let mut body = Vec::new();
    let limit = (MAX_HEALTH_BODY_BYTES as u64).saturating_add(1);
    if resp
        .into_reader()
        .take(limit)
        .read_to_end(&mut body)
        .is_err()
    {
        return Err(no_answer());
    }
    if body.len() > MAX_HEALTH_BODY_BYTES {
        return Err("the answer was too large to be a health report".into());
    }
    serde_json::from_slice(&body).map_err(|_| "the answer was not JSON".into())
}

/// Probes a loopback `sense-imessage` `GET /health` endpoint non-destructively.
///
/// Parses both `200 OK` and `503 Service Unavailable` JSON bodies (since `sense-imessage` returns
/// `503` with the `SendHealthSnapshot` JSON payload once consecutive outbound send failures reach
/// its unhealthy threshold). Returns `None` if the URL is non-loopback, unreachable, timed out, or
/// does not return a `sense-imessage` health object.
pub fn probe_imessage_health(url: &str, timeout: Duration) -> Option<IMessageHealthSnapshot> {
    let raw_val = fetch_loopback_health_json(url, timeout).ok()?;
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
    let last_webhook_rejection = snap
        .last_webhook_rejection
        .as_ref()
        .map(|rej| redact_rejection(rej, redactor));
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

// ---- sense-ahp /health ------------------------------------------------------------------------

/// sense-ahp's `GET /health` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AhpHealthSnapshot {
    pub ok: bool,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub clients: u64,
    pub host_connected: bool,
    #[serde(default)]
    pub active_sessions: u64,
    #[serde(default)]
    pub last_turn_ms: Option<u64>,
    pub failed_frames: u64,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub problem: Option<String>,
}

/// What probing sense-ahp's `/health` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AhpProbe {
    /// `senses.ahp` names no fixed loopback address, so there was nothing to probe.
    Unconfigured,
    /// Nothing answered at `url` with sense-ahp's report; `reason` says what happened.
    Unreachable { url: String, reason: String },
    /// sense-ahp answered at `url`.
    Reachable {
        url: String,
        snapshot: AhpHealthSnapshot,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AhpHealthReport {
    pub probe: AhpProbe,
    pub diagnostics: Vec<Diagnostic>,
}

impl AhpHealthReport {
    /// Whether `senses.ahp` named an address to probe.
    pub fn probed(&self) -> bool {
        !matches!(self.probe, AhpProbe::Unconfigured)
    }

    /// Whether the probe found nothing at `Warning` or worse.
    pub fn healthy(&self) -> bool {
        !self.diagnostics.iter().any(is_finding)
    }

    pub fn to_json(&self) -> Value {
        match &self.probe {
            AhpProbe::Unconfigured => json!({"probed": false}),
            AhpProbe::Unreachable { url, reason } => json!({
                "probed": true,
                "url": url,
                "reachable": false,
                "reason": reason,
            }),
            AhpProbe::Reachable { url, snapshot: s } => json!({
                "probed": true,
                "url": url,
                "reachable": true,
                "ok": s.ok,
                "connected": s.connected,
                "clients": s.clients,
                "host_connected": s.host_connected,
                "active_sessions": s.active_sessions,
                "last_turn_ms": s.last_turn_ms,
                "failed_frames": s.failed_frames,
                "paused": s.paused,
                "problem": s.problem,
            }),
        }
    }
}

/// The loopback `/health` URL `senses.ahp` names: its `health_url`, the `listen` address
/// sense-ahp was started with (`ws://127.0.0.1:<port>` or `127.0.0.1:<port>`), or its `port`.
/// `None` when it names none, or none that is a fixed loopback address. sense-ahp picks a free
/// port unless started with `--listen`, so there is no default to fall back on.
pub fn resolve_ahp_health_url(bundle: &Bundle) -> Option<String> {
    bundle
        .agent
        .senses
        .get(AHP_SENSE_ID)
        .and_then(configured_health_url)
        .flatten()
}

/// Probes sense-ahp's loopback `GET /health`, which answers `200` when ok and `503` with the
/// same report when not. `Err` says why there is no report: nothing listening, no answer in
/// time, or an answer that is not sense-ahp's.
pub fn probe_ahp_health(url: &str, timeout: Duration) -> Result<AhpHealthSnapshot, String> {
    let raw = fetch_loopback_health_json(url, timeout)?;
    let not_ahp = || "something answered, but not with sense-ahp's health report".to_string();
    let shaped = raw.get("ok").is_some_and(Value::is_boolean)
        && raw.get("host_connected").is_some_and(Value::is_boolean)
        && raw.get("failed_frames").is_some_and(Value::is_u64);
    if !shaped {
        return Err(not_ahp());
    }
    serde_json::from_value(raw).map_err(|_| not_ahp())
}

/// Checks sense-ahp's `/health` when `senses.ahp.enabled` is true; `None` otherwise.
pub fn check_bundle_ahp_health(
    bundle: &Bundle,
    redactor: &SecretRedactor,
) -> Option<AhpHealthReport> {
    bundle
        .agent
        .senses
        .get(AHP_SENSE_ID)
        .filter(|sc| sc.enabled)?;
    let probe = match resolve_ahp_health_url(bundle) {
        None => AhpProbe::Unconfigured,
        Some(url) => match probe_ahp_health(&url, DEFAULT_PROBE_TIMEOUT) {
            Ok(snapshot) => AhpProbe::Reachable { url, snapshot },
            Err(reason) => AhpProbe::Unreachable { url, reason },
        },
    };
    Some(build_ahp_report(bundle.root(), probe, redactor))
}

/// Redacts the probe's `problem` text and turns the probe into diagnostics whose repairs name
/// this bundle's sense socket, token and state file.
pub fn build_ahp_report(
    bundle_root: &Path,
    probe: AhpProbe,
    redactor: &SecretRedactor,
) -> AhpHealthReport {
    let probe = match probe {
        AhpProbe::Reachable { url, mut snapshot } => {
            snapshot.problem = snapshot
                .problem
                .as_deref()
                .map(|p| sanitize_diagnostic(p, redactor, "no reason given"));
            AhpProbe::Reachable { url, snapshot }
        }
        other => other,
    };
    let diagnostics = ahp_diagnostics(bundle_root, &probe);
    AhpHealthReport { probe, diagnostics }
}

/// Where the daemon keeps sense `id`'s token, as a repair names it.
fn token_file_text(bundle_root: &Path, id: &str) -> String {
    sense_token_path(bundle_root, id).map_or_else(
        |_| format!("<bundle>/state/sense-tokens/{id}.token"),
        |p| p.display().to_string(),
    )
}

fn ahp_diagnostics(bundle_root: &Path, probe: &AhpProbe) -> Vec<Diagnostic> {
    let root = bundle_root.display();
    let socket = default_sense_socket_path(bundle_root);
    let token = token_file_text(bundle_root, AHP_SENSE_ID);
    let state_file = bundle_root
        .join("state")
        .join("senses")
        .join(AHP_SENSE_ID)
        .join("state.json");
    let start = |url: &str| {
        format!(
            "`sense-ahp --sense-socket {} --token-file {token} --listen {} --state-file {}`",
            socket.display(),
            url_authority(url),
            state_file.display()
        )
    };
    let mut out = Vec::new();
    match probe {
        AhpProbe::Unconfigured => out.push(Diagnostic::new(
            Severity::Info,
            codes::AHP_HEALTH_UNCONFIGURED,
            "`senses.ahp` is enabled but names no fixed loopback address, so doctor cannot find sense-ahp's /health (without `--listen`, sense-ahp picks a free port)",
            RepairActor::AgentRunnable,
            "start sense-ahp with `--listen 127.0.0.1:<port>` and set `senses.ahp.listen` in agent.json to the same address",
        )),
        AhpProbe::Unreachable { url, reason } => out.push(Diagnostic::new(
            Severity::Warning,
            codes::AHP_SENSE_UNREACHABLE,
            format!(
                "sense-ahp did not answer at {url}: {reason}, so the Copilot app cannot reach the agent"
            ),
            RepairActor::AgentRunnable,
            format!(
                "start the daemon (`ouro-v2 up --bundle {root}`), then sense-ahp: {}; if sense-ahp runs on another port, set `senses.ahp.listen` to the address it printed",
                start(url)
            ),
        )),
        AhpProbe::Reachable { url, snapshot } => {
            if !snapshot.host_connected {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::AHP_SENSE_DISCONNECTED,
                    format!(
                        "sense-ahp at {url} is running but not connected to the daemon, so prompts from the Copilot app cannot reach the agent"
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "start the daemon (`ouro-v2 up --bundle {root}`) and run doctor again; if sense-ahp is still not connected, restart it: {}",
                        start(url)
                    ),
                ));
            } else if !snapshot.ok {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::AHP_SENSE_UNHEALTHY,
                    format!(
                        "sense-ahp at {url} reports a problem: {}",
                        snapshot.problem.as_deref().unwrap_or("no reason given")
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "restart sense-ahp: {}; if the problem names its state file, make sure that file's folder exists and is writable",
                        start(url)
                    ),
                ));
            }
            if snapshot.failed_frames > 0 {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::AHP_FRAMES_FAILING,
                    format!(
                        "sense-ahp at {url} refused {} message(s) from the Copilot app that it could not parse or route",
                        snapshot.failed_frames
                    ),
                    RepairActor::AgentRunnable,
                    "check that the Copilot app is up to date (sense-ahp speaks AHP 1.0) and reconnect it; the count resets only when sense-ahp restarts, so a count that keeps rising points at the client",
                ));
            }
        }
    }
    out
}

// ---- sense-teams /health ----------------------------------------------------------------------

/// sense-teams' `GET /health` report. `connected` and `persisted_routes` are `None` from a
/// sense-teams too old to report them, so an older sense reads as silent on its link, not down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamsHealthSnapshot {
    pub ok: bool,
    /// Its link to the daemon is up.
    #[serde(default)]
    pub connected: Option<bool>,
    /// Conversations it can still reach after a restart.
    #[serde(default)]
    pub persisted_routes: Option<u64>,
    pub consecutive_send_failures: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_failure_ms: Option<u64>,
    #[serde(default)]
    pub last_success_ms: Option<u64>,
    /// When Teams last delivered a request the webhook accepted.
    #[serde(default)]
    pub last_inbound_ms: Option<u64>,
    /// Webhook deliveries it refused since it started.
    #[serde(default)]
    pub rejected_webhooks: u64,
    #[serde(default)]
    pub last_webhook_rejection: Option<WebhookRejection>,
}

/// What probing sense-teams' `/health` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeamsProbe {
    /// `senses.teams` names no address on this machine's loopback, so there was nothing to probe.
    Unconfigured,
    /// Nothing answered at `url` with sense-teams' report; `reason` says what happened.
    Unreachable { url: String, reason: String },
    /// sense-teams answered at `url`.
    Reachable {
        url: String,
        snapshot: TeamsHealthSnapshot,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamsHealthReport {
    pub probe: TeamsProbe,
    pub diagnostics: Vec<Diagnostic>,
}

impl TeamsHealthReport {
    /// Whether `senses.teams` named an address to probe.
    pub fn probed(&self) -> bool {
        !matches!(self.probe, TeamsProbe::Unconfigured)
    }

    /// Whether the probe found nothing at `Warning` or worse.
    pub fn healthy(&self) -> bool {
        !self.diagnostics.iter().any(is_finding)
    }

    pub fn to_json(&self) -> Value {
        match &self.probe {
            TeamsProbe::Unconfigured => json!({"probed": false}),
            TeamsProbe::Unreachable { url, reason } => json!({
                "probed": true,
                "url": url,
                "reachable": false,
                "reason": reason,
            }),
            TeamsProbe::Reachable { url, snapshot: s } => json!({
                "probed": true,
                "url": url,
                "reachable": true,
                "ok": s.ok,
                "connected": s.connected,
                "persisted_routes": s.persisted_routes,
                "consecutive_send_failures": s.consecutive_send_failures,
                "last_error": s.last_error,
                "last_failure_ms": s.last_failure_ms,
                "last_success_ms": s.last_success_ms,
                "last_inbound_ms": s.last_inbound_ms,
                "rejected_webhooks": s.rejected_webhooks,
                "last_webhook_rejection": s.last_webhook_rejection,
            }),
        }
    }
}

/// The loopback `/health` URL `senses.teams` names: its `health_url`, the `--listen` address
/// sense-teams runs with (`0.0.0.0:<port>` is probed at `127.0.0.1:<port>` and `[::]:<port>` at
/// `[::1]:<port>`), or its `port`. `None` when it names none, or none on this machine's
/// loopback. sense-teams has no default port, so there is nothing to fall back on.
pub fn resolve_teams_health_url(bundle: &Bundle) -> Option<String> {
    bundle
        .agent
        .senses
        .get(TEAMS_SENSE_ID)
        .and_then(configured_health_url)
        .flatten()
}

/// The `--listen` address a sense's settings name, as written; `None` when they name none, or
/// name a URL rather than an `addr:port`.
fn configured_listen(sc: &SenseConfig) -> Option<&str> {
    ["listen", "listen_addr", "listenAddr"]
        .into_iter()
        .find_map(|key| sc.settings.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|listen| !listen.is_empty() && !listen.contains("://"))
}

/// Probes sense-teams' loopback `GET /health`, which answers `200` when ok and `503` with the
/// same report when not. `Err` says why there is no report: nothing listening, no answer in
/// time, or an answer that is not sense-teams' report, such as the `403` it gives a request
/// that came through a proxy.
pub fn probe_teams_health(url: &str, timeout: Duration) -> Result<TeamsHealthSnapshot, String> {
    let raw = fetch_loopback_health_json(url, timeout)?;
    let shaped = raw.get("ok").is_some_and(Value::is_boolean)
        && raw
            .get("consecutive_send_failures")
            .is_some_and(Value::is_u64);
    if !shaped {
        return Err(not_its_report("sense-teams'", &raw));
    }
    serde_json::from_value(raw).map_err(|_| not_its_report("sense-teams'", &Value::Null))
}

/// Why an answer at a sense's `/health` address is not usable: something answered, but not
/// with `whose` health report. A `problem` it gave, such as a sense's refusal of a proxied
/// request, is quoted.
fn not_its_report(whose: &str, raw: &Value) -> String {
    let not_it = format!("something answered, but not with {whose} health report");
    match raw.get("problem").and_then(Value::as_str) {
        Some(problem) => format!("{not_it} (it said: {problem})"),
        None => not_it,
    }
}

/// Checks sense-teams' `/health` when `senses.teams.enabled` is true; `None` otherwise.
pub fn check_bundle_teams_health(
    bundle: &Bundle,
    redactor: &SecretRedactor,
) -> Option<TeamsHealthReport> {
    let sense = bundle
        .agent
        .senses
        .get(TEAMS_SENSE_ID)
        .filter(|sc| sc.enabled)?;
    let probe = match resolve_teams_health_url(bundle) {
        None => TeamsProbe::Unconfigured,
        Some(url) => match probe_teams_health(&url, DEFAULT_PROBE_TIMEOUT) {
            Ok(snapshot) => TeamsProbe::Reachable { url, snapshot },
            Err(reason) => TeamsProbe::Unreachable { url, reason },
        },
    };
    Some(build_teams_report(
        bundle.root(),
        configured_listen(sense),
        probe,
        redactor,
    ))
}

/// Redacts what the probe brought back (the last send error, the refused request's path and
/// reason, and why nothing usable answered) and turns the probe into diagnostics whose repairs
/// name this bundle's sense socket and token, and `listen` as sense-teams' `--listen` (the
/// probed address when `listen` is `None`).
pub fn build_teams_report(
    bundle_root: &Path,
    listen: Option<&str>,
    probe: TeamsProbe,
    redactor: &SecretRedactor,
) -> TeamsHealthReport {
    let probe = match probe {
        TeamsProbe::Reachable { url, mut snapshot } => {
            snapshot.last_error = snapshot
                .last_error
                .as_deref()
                .map(|e| sanitize_diagnostic(e, redactor, "Teams outbound send failed"));
            snapshot.last_webhook_rejection = snapshot
                .last_webhook_rejection
                .as_ref()
                .map(|rej| redact_rejection(rej, redactor));
            TeamsProbe::Reachable { url, snapshot }
        }
        TeamsProbe::Unreachable { url, reason } => TeamsProbe::Unreachable {
            url,
            reason: sanitize_diagnostic(&reason, redactor, "no reason given"),
        },
        TeamsProbe::Unconfigured => TeamsProbe::Unconfigured,
    };
    let diagnostics = teams_diagnostics(bundle_root, listen, &probe);
    TeamsHealthReport { probe, diagnostics }
}

fn teams_diagnostics(
    bundle_root: &Path,
    listen: Option<&str>,
    probe: &TeamsProbe,
) -> Vec<Diagnostic> {
    let root = bundle_root.display();
    let socket = default_sense_socket_path(bundle_root);
    let token = token_file_text(bundle_root, TEAMS_SENSE_ID);
    let staging = bundle_root
        .join("state")
        .join("senses")
        .join("teams-staging");
    let start = |url: &str| {
        format!(
            "`sense-teams --sense-socket {} --token-file {token} --listen {} --app-id <bot-app-id> --app-secret-file <vault-rendered-secret-file> --staging-dir {}`",
            socket.display(),
            listen.unwrap_or_else(|| url_authority(url)),
            staging.display()
        )
    };
    let mut out = Vec::new();
    match probe {
        TeamsProbe::Unconfigured => out.push(Diagnostic::new(
            Severity::Info,
            codes::TEAMS_HEALTH_UNCONFIGURED,
            "`senses.teams` is enabled but names no address on this machine, so doctor cannot read sense-teams' /health (sense-teams has no default port, and /health answers loopback callers only)",
            RepairActor::AgentRunnable,
            "set `senses.teams.listen` in agent.json to the `--listen` address sense-teams runs with, such as `127.0.0.1:3978` or `0.0.0.0:3978`",
        )),
        TeamsProbe::Unreachable { url, reason } => out.push(Diagnostic::new(
            Severity::Warning,
            codes::TEAMS_SENSE_UNREACHABLE,
            format!(
                "sense-teams did not answer at {url}: {reason}; if it is not running, messages from Teams cannot reach the agent"
            ),
            RepairActor::AgentRunnable,
            format!(
                "start the daemon (`ouro-v2 up --bundle {root}`), then sense-teams: {}; if a proxy or tunnel answers at this address, set `senses.teams.listen` to sense-teams' own `--listen` address",
                start(url)
            ),
        )),
        TeamsProbe::Reachable { url, snapshot: s } => {
            let disconnected = s.connected == Some(false);
            if disconnected {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::TEAMS_SENSE_DISCONNECTED,
                    format!(
                        "sense-teams at {url} is running but not connected to the daemon, so messages from Teams cannot reach the agent"
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "start the daemon (`ouro-v2 up --bundle {root}`) and run doctor again; if sense-teams is still not connected, restart it: {}",
                        start(url)
                    ),
                ));
            }
            if s.rejected_webhooks > 0 {
                out.push(teams_webhook_rejected(url, s));
            }
            if s.consecutive_send_failures > 0 {
                let message = match &s.last_error {
                    Some(err) => format!(
                        "sense-teams at {url} has {} consecutive outbound send failure(s); last error: {err}",
                        s.consecutive_send_failures
                    ),
                    None => format!(
                        "sense-teams at {url} has {} consecutive outbound send failure(s)",
                        s.consecutive_send_failures
                    ),
                };
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::TEAMS_SEND_FAILING,
                    message,
                    RepairActor::AgentRunnable,
                    "check that the secret in `--app-secret-file` is the Azure Bot's current client secret, and that this machine reaches login.microsoftonline.com and the conversation's service URL; the count clears at the next send that succeeds",
                ));
            }
            if !s.ok && !disconnected && s.consecutive_send_failures == 0 {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::TEAMS_SENSE_UNHEALTHY,
                    format!(
                        "sense-teams at {url} reports it is not ok, and neither its link to the daemon nor its sends say why"
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "restart sense-teams: {}; if it stays not ok, its stderr has a JSON line for each event that says what failed",
                        start(url)
                    ),
                ));
            }
        }
    }
    out
}

/// The warning for webhook deliveries sense-teams refused, with the repair the last refusal's
/// status points at.
fn teams_webhook_rejected(url: &str, s: &TeamsHealthSnapshot) -> Diagnostic {
    let message = match &s.last_webhook_rejection {
        Some(rej) => format!(
            "sense-teams at {url} refused {} webhook request(s); the last: HTTP {} on `{}` ({}) at {}ms",
            s.rejected_webhooks, rej.status, rej.path, rej.reason, rej.at_ms
        ),
        None => format!(
            "sense-teams at {url} refused {} webhook request(s)",
            s.rejected_webhooks
        ),
    };
    let fix = match s.last_webhook_rejection.as_ref().map(|rej| rej.status) {
        Some(401) => {
            "check that `--app-id` is the Azure Bot's Microsoft App ID (Teams signs each request for that app) and that this machine's clock is right; a request Teams did not sign, such as a scanner's, needs no fix"
        }
        Some(403) => {
            "if the refused tenant is one the agent serves, add it with `--allowed-tenant <tenant-id>` and restart sense-teams; a service URL that is not public HTTPS (the Bot Framework Emulator's localhost one) is refused on purpose"
        }
        Some(404) => {
            "set the Azure Bot's messaging endpoint to `https://<public host>/api/messages`; a path Teams never uses, such as a scanner's, needs no fix"
        }
        Some(503) => {
            "check that this machine reaches login.botframework.com, where sense-teams fetches the keys Teams signs requests with"
        }
        _ => {
            "check that the Azure Bot's messaging endpoint is `https://<public host>/api/messages` and that only Teams posts to it"
        }
    };
    Diagnostic::new(
        Severity::Warning,
        codes::TEAMS_WEBHOOK_REJECTED,
        message,
        RepairActor::AgentRunnable,
        format!(
            "{fix}; the count resets only when sense-teams restarts, so run doctor again to see whether it still rises"
        ),
    )
}

// ---- sense-mail /health -----------------------------------------------------------------------

/// sense-mail's `GET /health` report: counts and times only, never an address, a subject or an
/// error's text. `consecutive_poll_failures` is `0` from a sense-mail that does not report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailHealthSnapshot {
    pub ok: bool,
    /// Its link to the daemon is up.
    pub connected: bool,
    /// Sends the mail service refused, the latest ones in a row.
    pub consecutive_send_failures: u32,
    #[serde(default)]
    pub last_success_ms: Option<u64>,
    #[serde(default)]
    pub last_failure_ms: Option<u64>,
    /// When it last read the mailbox.
    #[serde(default)]
    pub last_poll_ms: Option<u64>,
    /// When mail last reached the agent.
    #[serde(default)]
    pub last_inbound_ms: Option<u64>,
    /// Mailbox reads that failed since it started.
    pub poll_errors: u64,
    /// Mailbox reads that failed, the latest ones in a row.
    #[serde(default)]
    pub consecutive_poll_failures: u32,
}

/// What probing sense-mail's `/health` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailProbe {
    /// `senses.mail` names no `/health` address on this machine's loopback, so there was nothing
    /// to probe.
    Unconfigured,
    /// Nothing answered at `url` with sense-mail's report; `reason` says what happened.
    Unreachable { url: String, reason: String },
    /// sense-mail answered at `url`.
    Reachable {
        url: String,
        snapshot: MailHealthSnapshot,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailHealthReport {
    pub probe: MailProbe,
    pub diagnostics: Vec<Diagnostic>,
}

impl MailHealthReport {
    /// Whether `senses.mail` named an address to probe.
    pub fn probed(&self) -> bool {
        !matches!(self.probe, MailProbe::Unconfigured)
    }

    /// Whether the probe found nothing at `Warning` or worse.
    pub fn healthy(&self) -> bool {
        !self.diagnostics.iter().any(is_finding)
    }

    pub fn to_json(&self) -> Value {
        match &self.probe {
            MailProbe::Unconfigured => json!({"probed": false}),
            MailProbe::Unreachable { url, reason } => json!({
                "probed": true,
                "url": url,
                "reachable": false,
                "reason": reason,
            }),
            MailProbe::Reachable { url, snapshot: s } => json!({
                "probed": true,
                "url": url,
                "reachable": true,
                "ok": s.ok,
                "connected": s.connected,
                "consecutive_send_failures": s.consecutive_send_failures,
                "last_success_ms": s.last_success_ms,
                "last_failure_ms": s.last_failure_ms,
                "last_poll_ms": s.last_poll_ms,
                "last_inbound_ms": s.last_inbound_ms,
                "poll_errors": s.poll_errors,
                "consecutive_poll_failures": s.consecutive_poll_failures,
            }),
        }
    }
}

/// The loopback `/health` URL `senses.mail` names: its `health_url`, or the `--health-listen`
/// address sense-mail runs with (`health_listen`). `None` when it names none, or none on this
/// machine's loopback. sense-mail serves `/health` only when started with `--health-listen`, so
/// there is no default to fall back on.
pub fn resolve_mail_health_url(bundle: &Bundle) -> Option<String> {
    let sense = bundle.agent.senses.get(MAIL_SENSE_ID)?;
    ["health_url", "healthUrl", "health_listen", "healthListen"]
        .into_iter()
        .find_map(|key| sense.settings.get(key).and_then(Value::as_str))
        .and_then(normalize_health_url)
}

/// Probes sense-mail's loopback `GET /health`, which answers `200` when ok and `503` with the
/// same report when not. `Err` says why there is no report: nothing listening, no answer in
/// time, or an answer that is not sense-mail's report.
pub fn probe_mail_health(url: &str, timeout: Duration) -> Result<MailHealthSnapshot, String> {
    let raw = fetch_loopback_health_json(url, timeout)?;
    let shaped = raw.get("ok").is_some_and(Value::is_boolean)
        && raw
            .get("consecutive_send_failures")
            .is_some_and(Value::is_u64)
        && raw.get("poll_errors").is_some_and(Value::is_u64);
    if !shaped {
        return Err(not_its_report("sense-mail's", &raw));
    }
    serde_json::from_value(raw).map_err(|_| not_its_report("sense-mail's", &Value::Null))
}

/// Checks sense-mail's `/health` when `senses.mail.enabled` is true; `None` otherwise.
pub fn check_bundle_mail_health(
    bundle: &Bundle,
    redactor: &SecretRedactor,
) -> Option<MailHealthReport> {
    bundle
        .agent
        .senses
        .get(MAIL_SENSE_ID)
        .filter(|sc| sc.enabled)?;
    let probe = match resolve_mail_health_url(bundle) {
        None => MailProbe::Unconfigured,
        Some(url) => match probe_mail_health(&url, DEFAULT_PROBE_TIMEOUT) {
            Ok(snapshot) => MailProbe::Reachable { url, snapshot },
            Err(reason) => MailProbe::Unreachable { url, reason },
        },
    };
    Some(build_mail_report(bundle.root(), probe, redactor))
}

/// Redacts why nothing usable answered (sense-mail's own report holds no text) and turns the
/// probe into diagnostics whose repairs name this bundle's sense socket and token.
pub fn build_mail_report(
    bundle_root: &Path,
    probe: MailProbe,
    redactor: &SecretRedactor,
) -> MailHealthReport {
    let probe = match probe {
        MailProbe::Unreachable { url, reason } => MailProbe::Unreachable {
            url,
            reason: sanitize_diagnostic(&reason, redactor, "no reason given"),
        },
        other => other,
    };
    let diagnostics = mail_diagnostics(bundle_root, &probe);
    MailHealthReport { probe, diagnostics }
}

fn mail_diagnostics(bundle_root: &Path, probe: &MailProbe) -> Vec<Diagnostic> {
    let root = bundle_root.display();
    let socket = default_sense_socket_path(bundle_root);
    let token = token_file_text(bundle_root, MAIL_SENSE_ID);
    // Every flag sense-mail runs with, so a restart keeps its sender and autonomy policies.
    let start = |url: &str| {
        format!(
            "`sense-mail --sense-socket {} --token-file {token} --agent-id <agent-id> --mailbox <mailbox-address> --work-substrate-url <work-substrate-url> --api-token-file <vault-rendered-token-file> --private-key-id <key-id> --private-key-file <vault-rendered-key-file> --sender-policies-file <sender-policies.json> --autonomy-policy-file <autonomy-policy.json> --health-listen {}`",
            socket.display(),
            url_authority(url)
        )
    };
    let mut out = Vec::new();
    match probe {
        MailProbe::Unconfigured => out.push(Diagnostic::new(
            Severity::Info,
            codes::MAIL_HEALTH_UNCONFIGURED,
            "`senses.mail` is enabled but names no /health address on this machine, so doctor cannot read sense-mail's /health (sense-mail serves it only when started with `--health-listen`)",
            RepairActor::AgentRunnable,
            "restart sense-mail with `--health-listen 127.0.0.1:<port>` added to its flags, and set `senses.mail.health_listen` in agent.json to the same address",
        )),
        MailProbe::Unreachable { url, reason } => out.push(Diagnostic::new(
            Severity::Warning,
            codes::MAIL_SENSE_UNREACHABLE,
            format!(
                "sense-mail did not answer at {url}: {reason}; if it is not running, new mail does not reach the agent and its replies are not sent"
            ),
            RepairActor::AgentRunnable,
            format!(
                "start the daemon (`ouro-v2 up --bundle {root}`), then sense-mail: {}; if sense-mail runs with another `--health-listen`, set `senses.mail.health_listen` to that address",
                start(url)
            ),
        )),
        MailProbe::Reachable { url, snapshot: s } => {
            if !s.connected {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::MAIL_SENSE_DISCONNECTED,
                    format!(
                        "sense-mail at {url} is running but not connected to the daemon, so new mail does not reach the agent and its replies are not sent"
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "start the daemon (`ouro-v2 up --bundle {root}`) and run doctor again; if sense-mail is still not connected, restart it: {}",
                        start(url)
                    ),
                ));
            }
            if s.consecutive_poll_failures > 0 {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::MAIL_POLL_FAILING,
                    format!(
                        "sense-mail at {url} failed its last {} mailbox read(s) in a row ({} since it started), so new mail is not reaching the agent",
                        s.consecutive_poll_failures, s.poll_errors
                    ),
                    RepairActor::AgentRunnable,
                    "check that `--api-token-file` holds the mailbox's current work-substrate token (`ouro connect mail --agent <agent>` provisions it) and that this machine reaches `--work-substrate-url`, or, with `--hey-bin`, that the `hey` CLI is signed in; the count clears at the next read that succeeds",
                ));
            }
            if s.consecutive_send_failures > 0 {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::MAIL_SEND_FAILING,
                    format!(
                        "sense-mail at {url} has {} consecutive outbound send failure(s), so the agent's emails are not going out",
                        s.consecutive_send_failures
                    ),
                    RepairActor::AgentRunnable,
                    "check that `--api-token-file` holds a current work-substrate token that may send from the mailbox and that this machine reaches `--work-substrate-url`, or, with `--hey-bin`, that the `hey` CLI is signed in; a send the autonomy policy holds back is not counted, and the count clears at the next send that succeeds",
                ));
            }
            let explained =
                !s.connected || s.consecutive_poll_failures > 0 || s.consecutive_send_failures > 0;
            if !s.ok && !explained {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::MAIL_SENSE_UNHEALTHY,
                    format!(
                        "sense-mail at {url} reports it is not ok, and neither its link to the daemon, its mailbox reads nor its sends say why"
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "restart sense-mail: {}; if it stays not ok, its stderr has a JSON line for each event that says what failed",
                        start(url)
                    ),
                ));
            }
        }
    }
    out
}

// ---- sense-a2a /health ------------------------------------------------------------------------

/// sense-a2a's `GET /health` report: counts, times and the last refused request, whose path the
/// sense has already scrubbed of tokens and credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A2aHealthSnapshot {
    pub ok: bool,
    /// Its link to the daemon is up.
    pub connected: bool,
    /// The agents it can message.
    pub registered_peers: u64,
    /// Sends to other agents that failed, the latest ones in a row.
    pub consecutive_send_failures: u32,
    #[serde(default)]
    pub last_success_ms: Option<u64>,
    #[serde(default)]
    pub last_failure_ms: Option<u64>,
    /// When another agent's message last reached the agent.
    #[serde(default)]
    pub last_inbound_ms: Option<u64>,
    /// Requests from other agents it refused since it started.
    pub rejected_requests: u64,
    #[serde(default)]
    pub last_rejection: Option<WebhookRejection>,
}

/// What probing sense-a2a's `/health` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum A2aProbe {
    /// `senses.a2a` names no address on this machine's loopback, so there was nothing to probe.
    Unconfigured,
    /// Nothing answered at `url` with sense-a2a's report; `reason` says what happened.
    Unreachable { url: String, reason: String },
    /// sense-a2a answered at `url`.
    Reachable {
        url: String,
        snapshot: A2aHealthSnapshot,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A2aHealthReport {
    pub probe: A2aProbe,
    pub diagnostics: Vec<Diagnostic>,
}

impl A2aHealthReport {
    /// Whether `senses.a2a` named an address to probe.
    pub fn probed(&self) -> bool {
        !matches!(self.probe, A2aProbe::Unconfigured)
    }

    /// Whether the probe found nothing at `Warning` or worse.
    pub fn healthy(&self) -> bool {
        !self.diagnostics.iter().any(is_finding)
    }

    pub fn to_json(&self) -> Value {
        match &self.probe {
            A2aProbe::Unconfigured => json!({"probed": false}),
            A2aProbe::Unreachable { url, reason } => json!({
                "probed": true,
                "url": url,
                "reachable": false,
                "reason": reason,
            }),
            A2aProbe::Reachable { url, snapshot: s } => json!({
                "probed": true,
                "url": url,
                "reachable": true,
                "ok": s.ok,
                "connected": s.connected,
                "registered_peers": s.registered_peers,
                "consecutive_send_failures": s.consecutive_send_failures,
                "last_success_ms": s.last_success_ms,
                "last_failure_ms": s.last_failure_ms,
                "last_inbound_ms": s.last_inbound_ms,
                "rejected_requests": s.rejected_requests,
                "last_rejection": s.last_rejection,
            }),
        }
    }
}

/// The loopback `/health` URL `senses.a2a` names: its `health_url`, the `--listen` address
/// sense-a2a runs with (`0.0.0.0:<port>` is probed at `127.0.0.1:<port>` and `[::]:<port>` at
/// `[::1]:<port>`), or its `port`. `None` when it names none, or none on this machine's
/// loopback. sense-a2a has no default port, so there is nothing to fall back on.
pub fn resolve_a2a_health_url(bundle: &Bundle) -> Option<String> {
    bundle
        .agent
        .senses
        .get(A2A_SENSE_ID)
        .and_then(configured_health_url)
        .flatten()
}

/// Probes sense-a2a's loopback `GET /health`, which answers `200` when ok and `503` with the
/// same report when not. `Err` says why there is no report: nothing listening, no answer in
/// time, or an answer that is not sense-a2a's report, such as the `403` it gives a request that
/// came through a proxy.
pub fn probe_a2a_health(url: &str, timeout: Duration) -> Result<A2aHealthSnapshot, String> {
    let raw = fetch_loopback_health_json(url, timeout)?;
    let shaped = raw.get("ok").is_some_and(Value::is_boolean)
        && raw
            .get("consecutive_send_failures")
            .is_some_and(Value::is_u64)
        && raw.get("rejected_requests").is_some_and(Value::is_u64);
    if !shaped {
        return Err(not_its_report("sense-a2a's", &raw));
    }
    serde_json::from_value(raw).map_err(|_| not_its_report("sense-a2a's", &Value::Null))
}

/// Checks sense-a2a's `/health` when `senses.a2a.enabled` is true; `None` otherwise.
pub fn check_bundle_a2a_health(
    bundle: &Bundle,
    redactor: &SecretRedactor,
) -> Option<A2aHealthReport> {
    let sense = bundle
        .agent
        .senses
        .get(A2A_SENSE_ID)
        .filter(|sc| sc.enabled)?;
    let probe = match resolve_a2a_health_url(bundle) {
        None => A2aProbe::Unconfigured,
        Some(url) => match probe_a2a_health(&url, DEFAULT_PROBE_TIMEOUT) {
            Ok(snapshot) => A2aProbe::Reachable { url, snapshot },
            Err(reason) => A2aProbe::Unreachable { url, reason },
        },
    };
    Some(build_a2a_report(
        bundle.root(),
        configured_listen(sense),
        probe,
        redactor,
    ))
}

/// Redacts what the probe brought back (the refused request's path and reason, and why nothing
/// usable answered) and turns the probe into diagnostics whose repairs name this bundle's sense
/// socket, token and seen ledger, and `listen` as sense-a2a's `--listen` (the probed address
/// when `listen` is `None`).
pub fn build_a2a_report(
    bundle_root: &Path,
    listen: Option<&str>,
    probe: A2aProbe,
    redactor: &SecretRedactor,
) -> A2aHealthReport {
    let probe = match probe {
        A2aProbe::Reachable { url, mut snapshot } => {
            snapshot.last_rejection = snapshot
                .last_rejection
                .as_ref()
                .map(|rej| redact_rejection(rej, redactor));
            A2aProbe::Reachable { url, snapshot }
        }
        A2aProbe::Unreachable { url, reason } => A2aProbe::Unreachable {
            url,
            reason: sanitize_diagnostic(&reason, redactor, "no reason given"),
        },
        A2aProbe::Unconfigured => A2aProbe::Unconfigured,
    };
    let diagnostics = a2a_diagnostics(bundle_root, listen, &probe);
    A2aHealthReport { probe, diagnostics }
}

fn a2a_diagnostics(bundle_root: &Path, listen: Option<&str>, probe: &A2aProbe) -> Vec<Diagnostic> {
    let root = bundle_root.display();
    let socket = default_sense_socket_path(bundle_root);
    let token = token_file_text(bundle_root, A2A_SENSE_ID);
    let seen = bundle_root
        .join("state")
        .join("senses")
        .join(A2A_SENSE_ID)
        .join("seen");
    let start = |url: &str| {
        format!(
            "`sense-a2a --sense-socket {} --token-file {token} --agent-name <agent-name> --listen {} --public-url <public-url> --seen-dir {}`",
            socket.display(),
            listen.unwrap_or_else(|| url_authority(url)),
            seen.display()
        )
    };
    let mut out = Vec::new();
    match probe {
        A2aProbe::Unconfigured => out.push(Diagnostic::new(
            Severity::Info,
            codes::A2A_HEALTH_UNCONFIGURED,
            "`senses.a2a` is enabled but names no address on this machine, so doctor cannot read sense-a2a's /health (sense-a2a has no default port, and /health answers loopback callers only)",
            RepairActor::AgentRunnable,
            "set `senses.a2a.listen` in agent.json to the `--listen` address sense-a2a runs with, such as `127.0.0.1:<port>` or `0.0.0.0:<port>`",
        )),
        A2aProbe::Unreachable { url, reason } => out.push(Diagnostic::new(
            Severity::Warning,
            codes::A2A_SENSE_UNREACHABLE,
            format!(
                "sense-a2a did not answer at {url}: {reason}; if it is not running, other agents cannot reach this one and its messages to them are not sent"
            ),
            RepairActor::AgentRunnable,
            format!(
                "start the daemon (`ouro-v2 up --bundle {root}`), then sense-a2a: {}; if a proxy or tunnel answers at this address, set `senses.a2a.listen` to sense-a2a's own `--listen` address",
                start(url)
            ),
        )),
        A2aProbe::Reachable { url, snapshot: s } => {
            if !s.connected {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::A2A_SENSE_DISCONNECTED,
                    format!(
                        "sense-a2a at {url} is running but not connected to the daemon, so messages from other agents cannot reach this one"
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "start the daemon (`ouro-v2 up --bundle {root}`) and run doctor again; if sense-a2a is still not connected, restart it: {}",
                        start(url)
                    ),
                ));
            }
            if s.rejected_requests > 0 {
                out.push(a2a_requests_rejected(bundle_root, url, s));
            }
            if s.consecutive_send_failures > 0 {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::A2A_SEND_FAILING,
                    format!(
                        "sense-a2a at {url} has {} consecutive failed send(s) to other agents ({} agent(s) it can message)",
                        s.consecutive_send_failures, s.registered_peers
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "check that the agent it sends to is in sense-a2a's peers file (`--peers-file`, by default {}) with a `url` this machine reaches, and a current `relaySendCredential` when it is reached through the friends relay; the count clears at the next send that succeeds",
                        bundle_root
                            .join("state")
                            .join("senses")
                            .join(A2A_SENSE_ID)
                            .join("peers.json")
                            .display()
                    ),
                ));
            }
            if !s.ok && s.connected && s.consecutive_send_failures == 0 {
                out.push(Diagnostic::new(
                    Severity::Warning,
                    codes::A2A_SENSE_UNHEALTHY,
                    format!(
                        "sense-a2a at {url} reports it is not ok, and neither its link to the daemon nor its sends say why"
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "restart sense-a2a: {}; if it stays not ok, its stderr has a JSON line for each event that says what failed",
                        start(url)
                    ),
                ));
            }
        }
    }
    out
}

/// The warning for requests sense-a2a refused, with the repair the last refusal's reason points
/// at. sense-a2a names each refusal with a fixed reason code.
fn a2a_requests_rejected(bundle_root: &Path, url: &str, s: &A2aHealthSnapshot) -> Diagnostic {
    let message = match &s.last_rejection {
        Some(rej) => format!(
            "sense-a2a at {url} refused {} request(s) from other agents; the last: HTTP {} on `{}` ({}) at {}ms",
            s.rejected_requests, rej.status, rej.path, rej.reason, rej.at_ms
        ),
        None => format!(
            "sense-a2a at {url} refused {} request(s) from other agents",
            s.rejected_requests
        ),
    };
    let fix = match s.last_rejection.as_ref().map(|rej| rej.reason.as_str()) {
        Some("unseal_failed" | "binding_or_freshness_rejected") => {
            "give the sending agent this agent's current DID (`sense-a2a identity --json` prints it) and check that both machines' clocks are right: the message was sealed or addressed to a key this agent does not hold, or arrived outside its freshness window".to_string()
        }
        Some("unsigned_message" | "invalid_signer_did" | "invalid_signature") => {
            "if an agent this one talks to sent it, check that it runs a current sense-a2a, which signs and seals every message; a request no agent signed, such as a scanner's, needs no fix".to_string()
        }
        Some("replayed_envelope") => {
            "a message arrived again after it was delivered: a peer retrying after a lost answer causes this and needs no fix, while a count that keeps rising points at a caller replaying messages".to_string()
        }
        Some("rate_limited") => {
            "a caller sent more requests than sense-a2a's rate limit allows; if it is an agent this one talks to, ask it to send less often".to_string()
        }
        Some("host_backpressure" | "host_unavailable") => format!(
            "the daemon was busy or not reachable when a message arrived, so sense-a2a refused it: start the daemon (`ouro-v2 up --bundle {}`) and check that sense-a2a is connected to it",
            bundle_root.display()
        ),
        Some("payload_too_large") => {
            "a request was larger than sense-a2a accepts; if an agent this one talks to sent it, ask it to send shorter messages".to_string()
        }
        _ => {
            "check that only agents post A2A `message/send` calls to sense-a2a's `--public-url`; a request from anything else, such as a scanner, needs no fix".to_string()
        }
    };
    Diagnostic::new(
        Severity::Warning,
        codes::A2A_REQUESTS_REJECTED,
        message,
        RepairActor::AgentRunnable,
        format!(
            "{fix}; the count resets only when sense-a2a restarts, so run doctor again to see whether it still rises"
        ),
    )
}

// ---- runtime self-healing counters -------------------------------------------------------------

/// When the runtime counters become `Warning`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfHealingThresholds {
    /// A sense turn still incomplete this long after it arrived counts as stuck.
    pub stuck_turn_after_ms: u64,
    /// An outbound send attempted this long ago with no receipt counts as stuck.
    pub stuck_send_after_ms: u64,
    /// An active habit whose last this-many runs all failed is failing repeatedly.
    pub habit_failure_streak: u32,
    /// A turn whose latest attempt failed within this long counts as a recent failure.
    pub recent_failure_window_ms: u64,
}

impl Default for SelfHealingThresholds {
    fn default() -> Self {
        Self {
            stuck_turn_after_ms: 15 * 60 * 1_000,
            stuck_send_after_ms: 5 * 60 * 1_000,
            habit_failure_streak: 3,
            recent_failure_window_ms: 24 * 60 * 60 * 1_000,
        }
    }
}

/// Whether `state/ouro.db` could be read for the runtime counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StateDb {
    /// No database yet: nothing has run, so every counter is zero.
    #[default]
    Absent,
    Present,
    /// The file exists but could not be read.
    Unreadable,
}

impl StateDb {
    pub fn as_str(self) -> &'static str {
        match self {
            StateDb::Absent => "absent",
            StateDb::Present => "present",
            StateDb::Unreadable => "unreadable",
        }
    }
}

/// Turns in `turn_attempts` that have not completed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnCounters {
    /// Turns not yet settled (`pending` or `running`), from any transport.
    pub incomplete: u64,
    /// Of those, turns that came from a sense: the ones a sense's reconnect replays.
    pub from_senses: u64,
    /// Sense turns incomplete for longer than the stuck threshold.
    pub stuck: u64,
    /// Turns given up on at the attempt bound.
    pub abandoned: u64,
    /// When the oldest incomplete turn arrived, in milliseconds since 1970 (UTC).
    pub oldest_received_ms: Option<u64>,
    /// When the oldest incomplete sense turn arrived.
    pub oldest_sense_received_ms: Option<u64>,
}

/// A turn whose latest attempt failed, as `turn_attempts` keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnFailure {
    pub inbound_key: String,
    /// `completed` once the person was told it failed, `pending` while it waits for another
    /// attempt, `abandoned` once given up on.
    pub status: String,
    pub attempts: u64,
    /// When the failed attempt started.
    pub started_ms: Option<u64>,
    /// Why it failed, scrubbed of secrets and bounded.
    pub error: String,
}

/// Turns whose latest attempt failed within the recent-failure window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailedTurns {
    pub count: u64,
    /// The latest few, newest first.
    pub latest: Vec<TurnFailure>,
}

/// Outbound sends in `side_effect_journal` that have no receipt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendCounters {
    /// Sends journaled `attempted` that never got a receipt.
    pub unresolved: u64,
    /// Of those, sends attempted longer ago than the stuck threshold.
    pub stuck: u64,
    /// When the oldest unresolved send was attempted.
    pub oldest_attempted_ms: Option<u64>,
    /// Sends recovery parked as `unknown`: nobody can tell whether they arrived.
    pub unconfirmed: u64,
}

/// An active habit whose latest runs all failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HabitStreak {
    pub habit: String,
    pub consecutive_failures: u64,
    pub last_failure_ms: u64,
    /// The latest run's outcome, one of the failed-run outcomes.
    pub last_outcome: &'static str,
}

/// What `state/ouro.db` says about work that did not finish.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeCounters {
    pub state_db: StateDb,
    pub turns: TurnCounters,
    pub failed_turns: FailedTurns,
    pub sends: SendCounters,
    /// Active habits at or past the failure-streak threshold, longest streak first.
    pub failing_habits: Vec<HabitStreak>,
    /// Why the database could not be read, when `state_db` is `Unreadable`.
    pub error: Option<String>,
}

/// Reads the runtime counters from `db_path` through a read-only connection. A missing database
/// reads as all zeros; a table this engine has not created yet counts as empty.
pub fn read_runtime_counters(
    db_path: &Path,
    now_ms: u64,
    thresholds: &SelfHealingThresholds,
) -> RuntimeCounters {
    if !db_path.is_file() {
        return RuntimeCounters::default();
    }
    read_counters(db_path, now_ms, thresholds).unwrap_or_else(|e| RuntimeCounters {
        state_db: StateDb::Unreadable,
        error: Some(e.to_string()),
        ..RuntimeCounters::default()
    })
}

fn read_counters(
    db: &Path,
    now_ms: u64,
    thresholds: &SelfHealingThresholds,
) -> ouro_arc::Result<RuntimeCounters> {
    let tables = run_query(
        db,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN \
         ('turn_attempts', 'inbound_journal', 'side_effect_journal', 'habits', 'habit_receipts')",
    )?;
    let has = |table: &str| {
        tables
            .iter()
            .any(|row| row.get("name").and_then(Value::as_str) == Some(table))
    };
    let mut out = RuntimeCounters {
        state_db: StateDb::Present,
        ..RuntimeCounters::default()
    };

    if has("turn_attempts") && has("inbound_journal") {
        let cutoff = now_ms.saturating_sub(thresholds.stuck_turn_after_ms);
        if let Some(row) = run_query(db, &turn_counts_sql(cutoff))?.first() {
            out.turns = TurnCounters {
                incomplete: count(row, "incomplete"),
                from_senses: count(row, "from_senses"),
                stuck: count(row, "stuck"),
                abandoned: count(row, "abandoned"),
                oldest_received_ms: millis(row, "oldest_ms"),
                oldest_sense_received_ms: millis(row, "oldest_sense_ms"),
            };
        }
    }

    if has("turn_attempts") {
        out.failed_turns = read_failed_turns(
            db,
            now_ms.saturating_sub(thresholds.recent_failure_window_ms),
        )?;
    }

    if has("side_effect_journal") {
        let cutoff = now_ms.saturating_sub(thresholds.stuck_send_after_ms);
        if let Some(row) = run_query(db, &send_counts_sql(cutoff))?.first() {
            out.sends = SendCounters {
                unresolved: count(row, "unresolved"),
                stuck: count(row, "stuck"),
                oldest_attempted_ms: millis(row, "oldest_ms"),
                unconfirmed: count(row, "unconfirmed"),
            };
        }
    }

    if has("habits") && has("habit_receipts") {
        out.failing_habits = run_query(db, &habit_streaks_sql(thresholds.habit_failure_streak))?
            .iter()
            .filter_map(|row| {
                let habit = row.get("habit").and_then(Value::as_str)?.to_string();
                let outcome = row
                    .get("last_outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Some(HabitStreak {
                    habit,
                    consecutive_failures: count(row, "streak"),
                    last_failure_ms: millis(row, "last_failure_ms").unwrap_or(0),
                    last_outcome: FAILED_RUN_OUTCOMES
                        .iter()
                        .copied()
                        .find(|o| *o == outcome)
                        .unwrap_or("failed"),
                })
            })
            .collect();
    }
    Ok(out)
}

fn run_query(db: &Path, sql: &str) -> ouro_arc::Result<Vec<Value>> {
    let opts = QueryOptions {
        max_rows: 200,
        max_bytes: 128 * 1024,
    };
    query_readonly_sql(db, sql, opts).map(|result| result.rows)
}

fn count(row: &Value, key: &str) -> u64 {
    millis(row, key).unwrap_or(0)
}

fn millis(row: &Value, key: &str) -> Option<u64> {
    row.get(key)
        .and_then(Value::as_i64)
        .and_then(|v| u64::try_from(v).ok())
}

/// Counts of turns that have not completed. A turn's age runs from when it arrived; only turns
/// that came from a sense (their payload names a `sense_id`) can be stuck, because those are the
/// ones a sense's reconnect replays.
fn turn_counts_sql(stuck_cutoff_ms: u64) -> String {
    format!(
        "WITH unsettled AS ( \
           SELECT t.status AS status, \
                  COALESCE(i.received_at_ms, t.last_started_ms) AS since_ms, \
                  json_extract(i.payload, '$.sense_id') IS NOT NULL AS from_sense \
           FROM turn_attempts t \
           LEFT JOIN inbound_journal i ON i.idempotency_key = t.inbound_key \
           WHERE t.status IN ('pending', 'running', 'abandoned') \
         ) \
         SELECT \
           COALESCE(SUM(CASE WHEN status <> 'abandoned' THEN 1 ELSE 0 END), 0) AS incomplete, \
           COALESCE(SUM(CASE WHEN status = 'abandoned' THEN 1 ELSE 0 END), 0) AS abandoned, \
           MIN(CASE WHEN status <> 'abandoned' THEN since_ms END) AS oldest_ms, \
           COALESCE(SUM(CASE WHEN status <> 'abandoned' AND from_sense THEN 1 ELSE 0 END), 0) \
             AS from_senses, \
           COALESCE(SUM(CASE WHEN status <> 'abandoned' AND from_sense \
             AND since_ms <= {stuck_cutoff_ms} THEN 1 ELSE 0 END), 0) AS stuck, \
           MIN(CASE WHEN status <> 'abandoned' AND from_sense THEN since_ms END) \
             AS oldest_sense_ms \
         FROM unsettled"
    )
}

fn read_failed_turns(db: &Path, cutoff_ms: u64) -> ouro_arc::Result<FailedTurns> {
    let rows = run_query(db, &failed_turns_sql(cutoff_ms))?;
    let text = |row: &Value, key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Ok(FailedTurns {
        count: rows.first().map_or(0, |row| count(row, "total")),
        latest: rows
            .iter()
            .map(|row| TurnFailure {
                inbound_key: text(row, "inbound_key"),
                status: text(row, "status"),
                attempts: count(row, "attempts"),
                started_ms: millis(row, "last_started_ms"),
                error: text(row, "last_error"),
            })
            .collect(),
    })
}

/// The turns that failed within the recent-failure window, newest first with their errors
/// scrubbed: what `GET /v1/status` shows as `recent_turn_failures`. Empty when `db` has none.
pub fn recent_turn_failures(db: &Path, now_ms: u64, redactor: &SecretRedactor) -> Value {
    let window_ms = SelfHealingThresholds::default().recent_failure_window_ms;
    let failed = if db.is_file() {
        read_failed_turns(db, now_ms.saturating_sub(window_ms)).unwrap_or_default()
    } else {
        FailedTurns::default()
    };
    let latest: Vec<TurnFailure> = failed
        .latest
        .into_iter()
        .map(|f| TurnFailure {
            error: sanitize_diagnostic(&f.error, redactor, "no reason recorded"),
            ..f
        })
        .collect();
    json!({"count": failed.count, "window_ms": window_ms, "latest": latest})
}

/// The latest turns whose latest attempt failed since `cutoff_ms`, each row carrying how many
/// there are in all.
fn failed_turns_sql(cutoff_ms: u64) -> String {
    format!(
        "SELECT inbound_key, status, attempts, last_started_ms, last_error, \
           COUNT(*) OVER () AS total \
         FROM turn_attempts \
         WHERE last_error IS NOT NULL AND last_started_ms >= {cutoff_ms} \
         ORDER BY last_started_ms DESC, inbound_key ASC LIMIT {MAX_NAMED_FAILED_TURNS}"
    )
}

/// Counts of outbound sends with no receipt: `attempted` ones, and `unknown` ones recovery parked.
fn send_counts_sql(stuck_cutoff_ms: u64) -> String {
    format!(
        "SELECT \
           COALESCE(SUM(CASE WHEN status = 'attempted' AND receipt IS NULL THEN 1 ELSE 0 END), 0) \
             AS unresolved, \
           COALESCE(SUM(CASE WHEN status = 'attempted' AND receipt IS NULL \
             AND attempted_at_ms <= {stuck_cutoff_ms} THEN 1 ELSE 0 END), 0) AS stuck, \
           MIN(CASE WHEN status = 'attempted' AND receipt IS NULL THEN attempted_at_ms END) \
             AS oldest_ms, \
           COALESCE(SUM(CASE WHEN status = 'unknown' THEN 1 ELSE 0 END), 0) AS unconfirmed \
         FROM side_effect_journal WHERE status IN ('attempted', 'unknown')"
    )
}

/// Active habits (status `active`, or none, as the scheduler reads it) whose runs since their
/// last run that did not fail number at least `threshold`. Reminder receipts
/// (`kind = 'scheduled_task'`) are not habits and are left out.
fn habit_streaks_sql(threshold: u32) -> String {
    let failed = FAILED_RUN_OUTCOMES
        .iter()
        .map(|o| format!("'{o}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "WITH active AS ( \
           SELECT id FROM habits \
           WHERE lower(trim(COALESCE(json_extract(body, '$.status'), \
             json_extract(body, '$.frontmatter.status'), ''))) IN ('', 'active') \
         ), runs AS ( \
           SELECT json_extract(body, '$.habit_id') AS habit, \
                  json_extract(body, '$.ran_at_ms') AS ran_at_ms, \
                  lower(COALESCE(json_extract(body, '$.outcome'), '')) AS outcome \
           FROM habit_receipts \
           WHERE COALESCE(json_extract(body, '$.kind'), 'habit') = 'habit' \
             AND json_extract(body, '$.habit_id') IN (SELECT id FROM active) \
         ), last_ok AS ( \
           SELECT habit, MAX(ran_at_ms) AS ok_ms FROM runs \
           WHERE outcome NOT IN ({failed}) GROUP BY habit \
         ), streaks AS ( \
           SELECT r.habit AS habit, COUNT(*) AS streak, MAX(r.ran_at_ms) AS last_failure_ms \
           FROM runs r LEFT JOIN last_ok o ON o.habit = r.habit \
           WHERE r.outcome IN ({failed}) AND (o.ok_ms IS NULL OR r.ran_at_ms > o.ok_ms) \
           GROUP BY r.habit \
         ) \
         SELECT s.habit AS habit, s.streak AS streak, s.last_failure_ms AS last_failure_ms, \
           (SELECT r.outcome FROM runs r WHERE r.habit = s.habit \
            ORDER BY r.ran_at_ms DESC LIMIT 1) AS last_outcome \
         FROM streaks s WHERE s.streak >= {threshold} \
         ORDER BY s.streak DESC, s.habit ASC"
    )
}

/// A duration in its largest whole unit: `45 s`, `12 min`, `3 h`, `2 d`.
fn age_text(ms: u64) -> String {
    let secs = ms / 1_000;
    match secs {
        0..=119 => format!("{secs} s"),
        120..=7_199 => format!("{} min", secs / 60),
        7_200..=172_799 => format!("{} h", secs / 3_600),
        _ => format!("{} d", secs / 86_400),
    }
}

/// The runtime counters' `Warning`s, one per counter past its threshold. Repairs name this
/// bundle's commands.
pub fn runtime_diagnostics(
    counters: &RuntimeCounters,
    bundle_root: &Path,
    now_ms: u64,
    thresholds: &SelfHealingThresholds,
    redactor: &SecretRedactor,
) -> Vec<Diagnostic> {
    let root = bundle_root.display();
    let mut out = Vec::new();
    if counters.state_db == StateDb::Unreadable {
        let detail = sanitize_diagnostic(
            counters.error.as_deref().unwrap_or(""),
            redactor,
            "no reason given",
        );
        out.push(Diagnostic::new(
            Severity::Warning,
            codes::RUNTIME_STATE_UNREADABLE,
            format!("could not read state/ouro.db for the runtime counters: {detail}"),
            RepairActor::AgentRunnable,
            format!(
                "check whether another process holds state/ouro.db, the disk is full, or the file is damaged; `ouro-v2 status --bundle {root}` reports the store's own error"
            ),
        ));
        return out;
    }

    let restart = format!("`ouro-v2 down --bundle {root}`, then `ouro-v2 up --bundle {root}`");
    let oldest = |since: Option<u64>| {
        since
            .map(|ms| format!(" (the oldest for {})", age_text(now_ms.saturating_sub(ms))))
            .unwrap_or_default()
    };
    let turns = &counters.turns;
    if turns.stuck > 0 {
        out.push(Diagnostic::new(
            Severity::Warning,
            codes::TURN_STUCK,
            format!(
                "{} turn(s) from senses have been incomplete for more than {}{}",
                turns.stuck,
                age_text(thresholds.stuck_turn_after_ms),
                oldest(turns.oldest_sense_received_ms)
            ),
            RepairActor::AgentRunnable,
            format!(
                "restart the daemon ({restart}); each sense reconnects on its own, and on reconnect the host replays that sense's incomplete turns (up to 3 attempts) and abandons the rest"
            ),
        ));
    }
    if let Some(latest) = counters.failed_turns.latest.first() {
        out.push(Diagnostic::new(
            Severity::Warning,
            codes::TURN_FAILED_RECENTLY,
            format!(
                "{} turn(s) failed in the last {}; the latest{} ({}, {} attempt(s)): {}",
                counters.failed_turns.count,
                age_text(thresholds.recent_failure_window_ms),
                latest
                    .started_ms
                    .map(|ms| format!(" {} ago", age_text(now_ms.saturating_sub(ms))))
                    .unwrap_or_default(),
                latest.status,
                latest.attempts,
                sanitize_diagnostic(&latest.error, redactor, "no reason recorded")
            ),
            RepairActor::AgentRunnable,
            format!(
                "fix what the error names (for a model the provider does not offer, `ouro-v2 doctor --bundle {root}` lists the ones it does and `ouro use` picks one), restart the daemon ({restart}), then ask the person to send the message again"
            ),
        ));
    }
    let sends = &counters.sends;
    if sends.stuck > 0 {
        out.push(Diagnostic::new(
            Severity::Warning,
            codes::OUTBOUND_SEND_UNRESOLVED,
            format!(
                "{} outbound send(s) were attempted more than {} ago and never got a receipt{}",
                sends.stuck,
                age_text(thresholds.stuck_send_after_ms),
                oldest(sends.oldest_attempted_ms)
            ),
            RepairActor::AgentRunnable,
            format!(
                "restart the daemon ({restart}) so each sense reconnects; on reconnect the host resends the sends that are safe to repeat and marks the rest unconfirmed instead of risking a duplicate"
            ),
        ));
    }
    let habits = &counters.failing_habits;
    if !habits.is_empty() {
        let named: Vec<String> = habits
            .iter()
            .take(MAX_NAMED_HABITS)
            .map(|h| {
                format!(
                    "`{}` ({} in a row, latest {} {} ago)",
                    sanitize_diagnostic(&h.habit, redactor, "habit"),
                    h.consecutive_failures,
                    h.last_outcome,
                    age_text(now_ms.saturating_sub(h.last_failure_ms))
                )
            })
            .collect();
        let more = habits.len().saturating_sub(MAX_NAMED_HABITS);
        let tail = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        out.push(Diagnostic::new(
            Severity::Warning,
            codes::HABIT_FAILING_REPEATEDLY,
            format!(
                "{} active habit(s) failed their last {} or more runs: {}{tail}",
                habits.len(),
                thresholds.habit_failure_streak,
                named.join(", ")
            ),
            RepairActor::AgentRunnable,
            "read the failed runs with `list_scheduled_tasks` (or `arc_query` on `habit_receipts`), fix `habits/<id>.md` or the lane's provider, then check it with `run_habit_now`; set `status: paused` in the habit's frontmatter to stop it until it is fixed",
        ));
    }
    out
}

// ---- the scorecard -----------------------------------------------------------------------------

/// What a live sense check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenseCheck<T> {
    /// The sense is not enabled, so it was not checked.
    Off,
    /// The sense is enabled, but nothing names an address to check.
    NotProbed,
    /// Nothing answered at its address.
    Unreachable,
    /// It answered with these counts.
    Live(T),
}

impl<T> SenseCheck<T> {
    fn to_json(&self, live: impl Fn(&T) -> Value) -> Value {
        match self {
            SenseCheck::Off => Value::Null,
            SenseCheck::NotProbed => json!({"probed": false}),
            SenseCheck::Unreachable => json!({"probed": true, "reachable": false}),
            SenseCheck::Live(counts) => {
                let mut out = Map::new();
                out.insert("probed".into(), json!(true));
                out.insert("reachable".into(), json!(true));
                if let Value::Object(extra) = live(counts) {
                    out.extend(extra);
                }
                Value::Object(out)
            }
        }
    }

    fn live(&self) -> Option<&T> {
        match self {
            SenseCheck::Live(counts) => Some(counts),
            _ => None,
        }
    }
}

/// The counts sense-imessage's `/health` reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IMessageLive {
    pub ok: bool,
    pub rejected_webhooks: u64,
    pub consecutive_send_failures: u32,
}

impl IMessageLive {
    pub fn of(snapshot: &IMessageHealthSnapshot) -> Self {
        Self {
            ok: snapshot.ok,
            rejected_webhooks: snapshot.rejected_webhooks,
            consecutive_send_failures: snapshot.consecutive_send_failures,
        }
    }
}

/// The counts sense-ahp's `/health` reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AhpLive {
    pub ok: bool,
    pub host_connected: bool,
    pub clients: u64,
    pub active_sessions: u64,
    pub failed_frames: u64,
}

impl SenseCheck<AhpLive> {
    /// The check a sense-ahp report amounts to: `Off` when there is no report.
    pub fn of_ahp(report: Option<&AhpHealthReport>) -> Self {
        match report.map(|r| &r.probe) {
            None => SenseCheck::Off,
            Some(AhpProbe::Unconfigured) => SenseCheck::NotProbed,
            Some(AhpProbe::Unreachable { .. }) => SenseCheck::Unreachable,
            Some(AhpProbe::Reachable { snapshot: s, .. }) => SenseCheck::Live(AhpLive {
                ok: s.ok,
                host_connected: s.host_connected,
                clients: s.clients,
                active_sessions: s.active_sessions,
                failed_frames: s.failed_frames,
            }),
        }
    }
}

/// The counts sense-teams' `/health` reported. `connected` and `persisted_routes` are `None`
/// from a sense-teams too old to report them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TeamsLive {
    pub ok: bool,
    pub connected: Option<bool>,
    pub persisted_routes: Option<u64>,
    pub rejected_webhooks: u64,
    pub consecutive_send_failures: u32,
}

impl SenseCheck<TeamsLive> {
    /// The check a sense-teams report amounts to: `Off` when there is no report.
    pub fn of_teams(report: Option<&TeamsHealthReport>) -> Self {
        match report.map(|r| &r.probe) {
            None => SenseCheck::Off,
            Some(TeamsProbe::Unconfigured) => SenseCheck::NotProbed,
            Some(TeamsProbe::Unreachable { .. }) => SenseCheck::Unreachable,
            Some(TeamsProbe::Reachable { snapshot: s, .. }) => SenseCheck::Live(TeamsLive {
                ok: s.ok,
                connected: s.connected,
                persisted_routes: s.persisted_routes,
                rejected_webhooks: s.rejected_webhooks,
                consecutive_send_failures: s.consecutive_send_failures,
            }),
        }
    }
}

/// The counts sense-mail's `/health` reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailLive {
    pub ok: bool,
    pub connected: bool,
    pub consecutive_send_failures: u32,
    pub consecutive_poll_failures: u32,
    pub poll_errors: u64,
}

impl SenseCheck<MailLive> {
    /// The check a sense-mail report amounts to: `Off` when there is no report.
    pub fn of_mail(report: Option<&MailHealthReport>) -> Self {
        match report.map(|r| &r.probe) {
            None => SenseCheck::Off,
            Some(MailProbe::Unconfigured) => SenseCheck::NotProbed,
            Some(MailProbe::Unreachable { .. }) => SenseCheck::Unreachable,
            Some(MailProbe::Reachable { snapshot: s, .. }) => SenseCheck::Live(MailLive {
                ok: s.ok,
                connected: s.connected,
                consecutive_send_failures: s.consecutive_send_failures,
                consecutive_poll_failures: s.consecutive_poll_failures,
                poll_errors: s.poll_errors,
            }),
        }
    }
}

/// The counts sense-a2a's `/health` reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct A2aLive {
    pub ok: bool,
    pub connected: bool,
    pub registered_peers: u64,
    pub rejected_requests: u64,
    pub consecutive_send_failures: u32,
}

impl SenseCheck<A2aLive> {
    /// The check a sense-a2a report amounts to: `Off` when there is no report.
    pub fn of_a2a(report: Option<&A2aHealthReport>) -> Self {
        match report.map(|r| &r.probe) {
            None => SenseCheck::Off,
            Some(A2aProbe::Unconfigured) => SenseCheck::NotProbed,
            Some(A2aProbe::Unreachable { .. }) => SenseCheck::Unreachable,
            Some(A2aProbe::Reachable { snapshot: s, .. }) => SenseCheck::Live(A2aLive {
                ok: s.ok,
                connected: s.connected,
                registered_peers: s.registered_peers,
                rejected_requests: s.rejected_requests,
                consecutive_send_failures: s.consecutive_send_failures,
            }),
        }
    }
}

/// A diagnostic code at `Warning` or worse, and who repairs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Breach {
    pub code: String,
    pub actor: RepairActor,
}

/// The runtime self-healing counters and the live senses' counts, with the codes of every
/// counter past its threshold. Its JSON holds numbers only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfHealingScorecard {
    pub checked_at_ms: u64,
    pub thresholds: SelfHealingThresholds,
    pub runtime: RuntimeCounters,
    pub imessage: SenseCheck<IMessageLive>,
    pub ahp: SenseCheck<AhpLive>,
    /// `Off` unless set with [`Self::with_teams`].
    pub teams: SenseCheck<TeamsLive>,
    /// `Off` unless set with [`Self::with_mail`].
    pub mail: SenseCheck<MailLive>,
    /// `Off` unless set with [`Self::with_a2a`].
    pub a2a: SenseCheck<A2aLive>,
    /// One entry per code at `Warning` or worse among the diagnostics, in the order raised.
    pub breaches: Vec<Breach>,
}

impl SelfHealingScorecard {
    /// Builds the scorecard; `diagnostics` are the runtime and live-sense diagnostics behind it,
    /// so a counter breaches exactly when its check raised a `Warning`.
    pub fn new(
        checked_at_ms: u64,
        thresholds: SelfHealingThresholds,
        runtime: RuntimeCounters,
        imessage: SenseCheck<IMessageLive>,
        ahp: SenseCheck<AhpLive>,
        diagnostics: &[Diagnostic],
    ) -> Self {
        let mut breaches: Vec<Breach> = Vec::new();
        for d in diagnostics.iter().filter(|d| is_finding(d)) {
            if !breaches.iter().any(|b| b.code == d.code) {
                breaches.push(Breach {
                    code: d.code.clone(),
                    actor: d.actor,
                });
            }
        }
        Self {
            checked_at_ms,
            thresholds,
            runtime,
            imessage,
            ahp,
            teams: SenseCheck::Off,
            mail: SenseCheck::Off,
            a2a: SenseCheck::Off,
            breaches,
        }
    }

    /// The scorecard with sense-teams' check in it. Its breaches still come from the
    /// diagnostics given to [`Self::new`], so pass sense-teams' diagnostics there.
    #[must_use]
    pub fn with_teams(mut self, teams: SenseCheck<TeamsLive>) -> Self {
        self.teams = teams;
        self
    }

    /// The scorecard with sense-mail's check in it. Its breaches still come from the
    /// diagnostics given to [`Self::new`], so pass sense-mail's diagnostics there.
    #[must_use]
    pub fn with_mail(mut self, mail: SenseCheck<MailLive>) -> Self {
        self.mail = mail;
        self
    }

    /// The scorecard with sense-a2a's check in it. Its breaches still come from the
    /// diagnostics given to [`Self::new`], so pass sense-a2a's diagnostics there.
    #[must_use]
    pub fn with_a2a(mut self, a2a: SenseCheck<A2aLive>) -> Self {
        self.a2a = a2a;
        self
    }

    /// No counter is past its threshold.
    pub fn healthy(&self) -> bool {
        self.breaches.is_empty()
    }

    /// `ok`, or a short phrase per breach: what `ouro-v2 status` prints.
    pub fn summary(&self) -> String {
        if self.healthy() {
            return "ok".into();
        }
        self.breaches
            .iter()
            .map(|b| self.breach_phrase(&b.code))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn breach_phrase(&self, code: &str) -> String {
        let imessage = self.imessage.live();
        let ahp = self.ahp.live();
        let teams = self.teams.live();
        let mail = self.mail.live();
        let a2a = self.a2a.live();
        match code {
            codes::TURN_STUCK => format!("{} stuck sense turn(s)", self.runtime.turns.stuck),
            codes::TURN_FAILED_RECENTLY => format!(
                "{} turn(s) failed recently",
                self.runtime.failed_turns.count
            ),
            codes::OUTBOUND_SEND_UNRESOLVED => {
                format!("{} send(s) without a receipt", self.runtime.sends.stuck)
            }
            codes::HABIT_FAILING_REPEATEDLY => format!(
                "{} habit(s) failing repeatedly",
                self.runtime.failing_habits.len()
            ),
            codes::RUNTIME_STATE_UNREADABLE => "state/ouro.db unreadable".into(),
            codes::IMESSAGE_WEBHOOK_REJECTED => format!(
                "{} rejected iMessage webhook(s)",
                imessage.map_or(0, |c| c.rejected_webhooks)
            ),
            codes::IMESSAGE_SEND_FAILING => format!(
                "{} failed iMessage send(s) in a row",
                imessage.map_or(0, |c| c.consecutive_send_failures)
            ),
            codes::AHP_SENSE_UNREACHABLE => "sense-ahp unreachable".into(),
            codes::AHP_SENSE_DISCONNECTED => "sense-ahp not connected to the daemon".into(),
            codes::AHP_SENSE_UNHEALTHY => "sense-ahp unhealthy".into(),
            codes::AHP_FRAMES_FAILING => format!(
                "{} refused sense-ahp frame(s)",
                ahp.map_or(0, |c| c.failed_frames)
            ),
            codes::TEAMS_SENSE_UNREACHABLE => "sense-teams unreachable".into(),
            codes::TEAMS_SENSE_DISCONNECTED => "sense-teams not connected to the daemon".into(),
            codes::TEAMS_SENSE_UNHEALTHY => "sense-teams unhealthy".into(),
            codes::TEAMS_WEBHOOK_REJECTED => format!(
                "{} rejected Teams webhook(s)",
                teams.map_or(0, |c| c.rejected_webhooks)
            ),
            codes::TEAMS_SEND_FAILING => format!(
                "{} failed Teams send(s) in a row",
                teams.map_or(0, |c| c.consecutive_send_failures)
            ),
            codes::MAIL_SENSE_UNREACHABLE => "sense-mail unreachable".into(),
            codes::MAIL_SENSE_DISCONNECTED => "sense-mail not connected to the daemon".into(),
            codes::MAIL_SENSE_UNHEALTHY => "sense-mail unhealthy".into(),
            codes::MAIL_POLL_FAILING => format!(
                "{} failed mailbox read(s) in a row",
                mail.map_or(0, |c| c.consecutive_poll_failures)
            ),
            codes::MAIL_SEND_FAILING => format!(
                "{} failed mail send(s) in a row",
                mail.map_or(0, |c| c.consecutive_send_failures)
            ),
            codes::A2A_SENSE_UNREACHABLE => "sense-a2a unreachable".into(),
            codes::A2A_SENSE_DISCONNECTED => "sense-a2a not connected to the daemon".into(),
            codes::A2A_SENSE_UNHEALTHY => "sense-a2a unhealthy".into(),
            codes::A2A_REQUESTS_REJECTED => format!(
                "{} rejected A2A request(s)",
                a2a.map_or(0, |c| c.rejected_requests)
            ),
            codes::A2A_SEND_FAILING => format!(
                "{} failed A2A send(s) in a row",
                a2a.map_or(0, |c| c.consecutive_send_failures)
            ),
            other => other.replace('_', " "),
        }
    }

    /// The scorecard as `ouro.self_healing.v1` JSON. `senses.imessage` and `senses.ahp` are
    /// always there (`null` when off); `senses.teams`, `senses.mail` and `senses.a2a` are there
    /// only when their sense is enabled.
    pub fn to_json(&self) -> Value {
        let age = |since: Option<u64>| since.map(|ms| self.checked_at_ms.saturating_sub(ms));
        let runtime = &self.runtime;
        let imessage = self.imessage.live();
        let mut senses = Map::new();
        senses.insert(
            "imessage".into(),
            self.imessage.to_json(|c| json!({"ok": c.ok})),
        );
        senses.insert(
            "ahp".into(),
            self.ahp.to_json(|c| {
                json!({
                    "ok": c.ok,
                    "host_connected": c.host_connected,
                    "clients": c.clients,
                    "active_sessions": c.active_sessions,
                    "failed_frames": c.failed_frames,
                })
            }),
        );
        if !matches!(self.teams, SenseCheck::Off) {
            senses.insert(
                "teams".into(),
                self.teams.to_json(|c| {
                    json!({
                        "ok": c.ok,
                        "connected": c.connected,
                        "persisted_routes": c.persisted_routes,
                        "rejected_webhooks": c.rejected_webhooks,
                        "consecutive_send_failures": c.consecutive_send_failures,
                    })
                }),
            );
        }
        if !matches!(self.mail, SenseCheck::Off) {
            senses.insert(
                "mail".into(),
                self.mail.to_json(|c| {
                    json!({
                        "ok": c.ok,
                        "connected": c.connected,
                        "consecutive_send_failures": c.consecutive_send_failures,
                        "consecutive_poll_failures": c.consecutive_poll_failures,
                        "poll_errors": c.poll_errors,
                    })
                }),
            );
        }
        if !matches!(self.a2a, SenseCheck::Off) {
            senses.insert(
                "a2a".into(),
                self.a2a.to_json(|c| {
                    json!({
                        "ok": c.ok,
                        "connected": c.connected,
                        "registered_peers": c.registered_peers,
                        "rejected_requests": c.rejected_requests,
                        "consecutive_send_failures": c.consecutive_send_failures,
                    })
                }),
            );
        }
        json!({
            "schema": SELF_HEALING_SCHEMA,
            "healthy": self.healthy(),
            "checked_at_ms": self.checked_at_ms,
            "state_db": runtime.state_db.as_str(),
            "incomplete_turns": {
                "count": runtime.turns.incomplete,
                "from_senses": runtime.turns.from_senses,
                "stuck": runtime.turns.stuck,
                "abandoned": runtime.turns.abandoned,
                "oldest_age_ms": age(runtime.turns.oldest_received_ms),
                "stuck_after_ms": self.thresholds.stuck_turn_after_ms,
            },
            "failed_turns": {
                "count": runtime.failed_turns.count,
                "window_ms": self.thresholds.recent_failure_window_ms,
            },
            "unresolved_outbound_sends": {
                "count": runtime.sends.unresolved,
                "stuck": runtime.sends.stuck,
                "unconfirmed": runtime.sends.unconfirmed,
                "oldest_age_ms": age(runtime.sends.oldest_attempted_ms),
                "stuck_after_ms": self.thresholds.stuck_send_after_ms,
            },
            "repeated_habit_failures": {
                "count": runtime.failing_habits.len(),
                "longest_streak": runtime
                    .failing_habits
                    .iter()
                    .map(|h| h.consecutive_failures)
                    .max()
                    .unwrap_or(0),
                "streak_threshold": self.thresholds.habit_failure_streak,
            },
            "rejected_webhooks": imessage.map(|c| c.rejected_webhooks),
            "consecutive_send_failures": imessage.map(|c| c.consecutive_send_failures),
            "senses": senses,
            "breaches": self.breaches.iter().map(|b| b.code.as_str()).collect::<Vec<_>>(),
        })
    }
}

fn is_finding(d: &Diagnostic) -> bool {
    matches!(d.severity, Severity::Warning | Severity::Error)
}

// ---- doctor and status -------------------------------------------------------------------------

/// One pass of the self-healing checks over a daemon's bundle.
struct SelfHealingRun {
    scorecard: SelfHealingScorecard,
    ahp: Option<AhpHealthReport>,
    teams: Option<TeamsHealthReport>,
    mail: Option<MailHealthReport>,
    a2a: Option<A2aHealthReport>,
    runtime_diagnostics: Vec<Diagnostic>,
}

fn run_self_healing(
    daemon: &Daemon,
    imessage: SenseCheck<IMessageLive>,
    imessage_diagnostics: Vec<Diagnostic>,
) -> SelfHealingRun {
    let bundle = daemon.bundle();
    let redactor = daemon.redactor();
    let now_ms = daemon.clock().now_ms();
    let thresholds = SelfHealingThresholds::default();
    let ahp = check_bundle_ahp_health(bundle, &redactor);
    let teams = check_bundle_teams_health(bundle, &redactor);
    let mail = check_bundle_mail_health(bundle, &redactor);
    let a2a = check_bundle_a2a_health(bundle, &redactor);
    let runtime = read_runtime_counters(&bundle_db_path(bundle.root()), now_ms, &thresholds);
    let runtime_diagnostics =
        runtime_diagnostics(&runtime, bundle.root(), now_ms, &thresholds, &redactor);
    let mut diagnostics = imessage_diagnostics;
    diagnostics.extend(ahp.iter().flat_map(|r| r.diagnostics.iter().cloned()));
    diagnostics.extend(teams.iter().flat_map(|r| r.diagnostics.iter().cloned()));
    diagnostics.extend(mail.iter().flat_map(|r| r.diagnostics.iter().cloned()));
    diagnostics.extend(a2a.iter().flat_map(|r| r.diagnostics.iter().cloned()));
    diagnostics.extend(runtime_diagnostics.iter().cloned());
    let scorecard = SelfHealingScorecard::new(
        now_ms,
        thresholds,
        runtime,
        imessage,
        SenseCheck::of_ahp(ahp.as_ref()),
        &diagnostics,
    )
    .with_teams(SenseCheck::of_teams(teams.as_ref()))
    .with_mail(SenseCheck::of_mail(mail.as_ref()))
    .with_a2a(SenseCheck::of_a2a(a2a.as_ref()));
    SelfHealingRun {
        scorecard,
        ahp,
        teams,
        mail,
        a2a,
        runtime_diagnostics,
    }
}

/// Adds the sense-ahp, sense-teams, sense-mail and sense-a2a `/health` checks and the runtime
/// self-healing scorecard to a report from [`Daemon::doctor`], then recomputes its `ok` and
/// `summary`. The iMessage counts are read back from the report's own `imessage_health`, so
/// `sense-imessage` is probed once.
pub fn extend_doctor(daemon: &Daemon, doctor: &mut Value) {
    let reported = doctor
        .get("imessage_health")
        .cloned()
        .and_then(|v| serde_json::from_value::<IMessageHealthSnapshot>(v).ok());
    let (imessage, imessage_diagnostics) = match reported {
        Some(snapshot) => (
            SenseCheck::Live(IMessageLive::of(&snapshot)),
            diagnostics_from_imessage_health(&snapshot),
        ),
        None if resolve_imessage_health_url(daemon.bundle(), daemon.sense_host().as_ref())
            .is_some() =>
        {
            (SenseCheck::Unreachable, Vec::new())
        }
        None => (SenseCheck::Off, Vec::new()),
    };
    let run = run_self_healing(daemon, imessage, imessage_diagnostics);
    merge_into_doctor(doctor, &run);
}

/// The self-healing scorecard with the live senses probed now: what `ouro-v2 status` shows.
pub fn self_healing_scorecard(daemon: &Daemon) -> SelfHealingScorecard {
    let mut imessage_diagnostics = Vec::new();
    let imessage = match resolve_imessage_health_url(daemon.bundle(), daemon.sense_host().as_ref())
    {
        None => SenseCheck::Off,
        Some(url) => match probe_imessage_health(&url, DEFAULT_PROBE_TIMEOUT) {
            None => SenseCheck::Unreachable,
            Some(raw) => {
                let report = build_report(url, raw, &daemon.redactor());
                imessage_diagnostics = report.diagnostics;
                SenseCheck::Live(IMessageLive::of(&report.snapshot))
            }
        },
    };
    run_self_healing(daemon, imessage, imessage_diagnostics).scorecard
}

fn merge_into_doctor(doctor: &mut Value, run: &SelfHealingRun) {
    let Some(obj) = doctor.as_object_mut() else {
        return;
    };
    let mut checks = Vec::new();
    let mut diagnostics = Vec::new();
    if let Some(report) = &run.ahp {
        if report.probed() {
            checks.push(json!({"check": "ahp_sense_health", "ok": report.healthy()}));
        }
        diagnostics.extend(report.diagnostics.iter().map(|d| json!(d)));
        obj.insert("ahp_health".into(), report.to_json());
    }
    if let Some(report) = &run.teams {
        if report.probed() {
            checks.push(json!({"check": "teams_sense_health", "ok": report.healthy()}));
        }
        diagnostics.extend(report.diagnostics.iter().map(|d| json!(d)));
        obj.insert("teams_health".into(), report.to_json());
    }
    if let Some(report) = &run.mail {
        if report.probed() {
            checks.push(json!({"check": "mail_sense_health", "ok": report.healthy()}));
        }
        diagnostics.extend(report.diagnostics.iter().map(|d| json!(d)));
        obj.insert("mail_health".into(), report.to_json());
    }
    if let Some(report) = &run.a2a {
        if report.probed() {
            checks.push(json!({"check": "a2a_sense_health", "ok": report.healthy()}));
        }
        diagnostics.extend(report.diagnostics.iter().map(|d| json!(d)));
        obj.insert("a2a_health".into(), report.to_json());
    }
    checks.push(json!({
        "check": "runtime_self_healing",
        "ok": !run.runtime_diagnostics.iter().any(is_finding),
    }));
    diagnostics.extend(run.runtime_diagnostics.iter().map(|d| json!(d)));
    obj.insert("self_healing".into(), run.scorecard.to_json());

    append(obj, "checks", checks);
    append(obj, "diagnostics", diagnostics);
    let ok = obj
        .get("checks")
        .and_then(Value::as_array)
        .is_some_and(|all| all.iter().all(|c| c["ok"] == json!(true)));
    obj.insert("ok".into(), json!(ok));
    let summary = severity_counts(obj.get("diagnostics"));
    obj.insert("summary".into(), summary);
}

fn append(obj: &mut Map<String, Value>, key: &str, items: Vec<Value>) {
    match obj.get_mut(key).and_then(Value::as_array_mut) {
        Some(list) => list.extend(items),
        None => {
            obj.insert(key.into(), Value::Array(items));
        }
    }
}

fn severity_counts(diagnostics: Option<&Value>) -> Value {
    let list = diagnostics
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let n = |severity: &str| {
        list.iter()
            .filter(|d| d["severity"].as_str() == Some(severity))
            .count()
    };
    json!({"error": n("error"), "warning": n("warning"), "info": n("info")})
}

/// A refused webhook request with its path's query dropped and its path and reason redacted.
fn redact_rejection(rej: &WebhookRejection, redactor: &SecretRedactor) -> WebhookRejection {
    WebhookRejection {
        status: rej.status,
        path: sanitize_path(&rej.path, redactor),
        reason: sanitize_diagnostic(&rej.reason, redactor, "webhook rejected"),
        at_ms: rej.at_ms,
    }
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

    // ---- sense-ahp /health ----------------------------------------------------------------

    const ROOT: &str = "/b/me.ouro";

    fn ahp_body(
        ok: bool,
        host_connected: bool,
        failed_frames: u64,
        problem: Option<&str>,
    ) -> String {
        json!({
            "ok": ok,
            "connected": true,
            "clients": 1,
            "host_connected": host_connected,
            "active_sessions": 0,
            "last_turn_ms": 1_765_584_000_000_u64,
            "failed_frames": failed_frames,
            "paused": false,
            "problem": problem,
        })
        .to_string()
    }

    fn ahp_report_for(url: &str) -> AhpHealthReport {
        let probe = match probe_ahp_health(url, Duration::from_secs(2)) {
            Ok(snapshot) => AhpProbe::Reachable {
                url: url.to_string(),
                snapshot,
            },
            Err(reason) => AhpProbe::Unreachable {
                url: url.to_string(),
                reason,
            },
        };
        build_ahp_report(Path::new(ROOT), probe, &SecretRedactor::new())
    }

    fn closed_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    #[test]
    fn healthy_ahp_health_is_reachable_with_no_diagnostics() {
        let (url, handle) = spawn_mock_health_server(200, "OK", ahp_body(true, true, 0, None));
        let report = ahp_report_for(&url);
        handle.join().unwrap();

        assert!(report.probed());
        assert!(report.healthy());
        assert!(report.diagnostics.is_empty());
        let v = report.to_json();
        assert_eq!(v["reachable"], true);
        assert_eq!(v["host_connected"], true);
        assert_eq!(v["clients"], 1);
        assert_eq!(v["failed_frames"], 0);
        assert_eq!(
            SenseCheck::of_ahp(Some(&report)),
            SenseCheck::Live(AhpLive {
                ok: true,
                host_connected: true,
                clients: 1,
                active_sessions: 0,
                failed_frames: 0,
            })
        );
    }

    #[test]
    fn ahp_failed_frames_warn_with_a_client_side_repair() {
        let (url, handle) = spawn_mock_health_server(200, "OK", ahp_body(true, true, 4, None));
        let report = ahp_report_for(&url);
        handle.join().unwrap();

        assert!(!report.healthy());
        assert_eq!(report.diagnostics.len(), 1);
        let d = &report.diagnostics[0];
        assert_eq!(d.code, codes::AHP_FRAMES_FAILING);
        assert_eq!(d.severity, Severity::Warning);
        assert_eq!(d.actor, RepairActor::AgentRunnable);
        assert!(d.message.contains("refused 4 message(s)"), "{}", d.message);
        assert!(d.repair.contains("AHP 1.0"), "{}", d.repair);
    }

    #[test]
    fn ahp_disconnected_from_the_daemon_names_the_start_commands() {
        let body = ahp_body(false, false, 2, Some("not connected to the Ouroboros host"));
        let (url, handle) = spawn_mock_health_server(503, "Service Unavailable", body);
        let report = ahp_report_for(&url);
        handle.join().unwrap();

        let found: Vec<&str> = report.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(
            found,
            [codes::AHP_SENSE_DISCONNECTED, codes::AHP_FRAMES_FAILING],
            "a disconnected sense is not also reported as unhealthy"
        );
        let d = &report.diagnostics[0];
        assert_eq!(d.actor, RepairActor::AgentRunnable);
        assert!(
            d.repair.contains("ouro-v2 up --bundle /b/me.ouro"),
            "{}",
            d.repair
        );
        // Built with `join` so the expected paths carry the platform's separator.
        let root = Path::new(ROOT);
        let socket = root.join("state").join("sense.sock");
        let token = root.join("state").join("sense-tokens").join("ahp.token");
        assert!(
            d.repair
                .contains(&format!("--sense-socket {}", socket.display())),
            "{}",
            d.repair
        );
        assert!(
            d.repair
                .contains(&format!("--token-file {}", token.display())),
            "{}",
            d.repair
        );
        assert!(
            d.repair
                .contains(&format!("--listen {}", url_authority(&url))),
            "{}",
            d.repair
        );
    }

    #[test]
    fn ahp_problem_text_is_redacted_in_the_unhealthy_warning() {
        let body = ahp_body(
            false,
            true,
            0,
            Some("could not save state: token=state-secret-77 denied"),
        );
        let (url, handle) = spawn_mock_health_server(503, "Service Unavailable", body);
        let report = ahp_report_for(&url);
        handle.join().unwrap();

        assert_eq!(report.diagnostics.len(), 1);
        let d = &report.diagnostics[0];
        assert_eq!(d.code, codes::AHP_SENSE_UNHEALTHY);
        assert!(d.message.contains("could not save state"), "{}", d.message);
        assert!(!d.message.contains("state-secret-77"), "{}", d.message);
        assert!(d.repair.contains("writable"), "{}", d.repair);
        assert!(!report.to_json().to_string().contains("state-secret-77"));
    }

    #[test]
    fn ahp_unreachable_says_why_and_how_to_start_it() {
        let port = closed_port();
        let url = format!("http://127.0.0.1:{port}/health");
        let report = ahp_report_for(&url);

        assert!(
            matches!(&report.probe, AhpProbe::Unreachable { reason, .. } if reason == "could not connect"),
            "{:?}",
            report.probe
        );
        assert_eq!(report.diagnostics.len(), 1);
        let d = &report.diagnostics[0];
        assert_eq!(d.code, codes::AHP_SENSE_UNREACHABLE);
        assert_eq!(d.severity, Severity::Warning);
        assert!(d.message.contains(&url), "{}", d.message);
        assert!(
            d.repair.contains(&format!("--listen 127.0.0.1:{port}")),
            "{}",
            d.repair
        );
        let state_file = Path::new(ROOT)
            .join("state")
            .join("senses")
            .join("ahp")
            .join("state.json");
        assert!(
            d.repair
                .contains(&format!("--state-file {}", state_file.display())),
            "{}",
            d.repair
        );
        let v = report.to_json();
        assert_eq!(v["probed"], true);
        assert_eq!(v["reachable"], false);
        assert_eq!(v["reason"], "could not connect");
        assert_eq!(SenseCheck::of_ahp(Some(&report)), SenseCheck::Unreachable);
    }

    #[test]
    fn unconfigured_ahp_is_an_info_that_says_how_to_pin_the_port() {
        let report = build_ahp_report(
            Path::new(ROOT),
            AhpProbe::Unconfigured,
            &SecretRedactor::new(),
        );
        assert!(!report.probed());
        assert!(report.healthy(), "an Info is not a finding");
        assert_eq!(report.diagnostics.len(), 1);
        let d = &report.diagnostics[0];
        assert_eq!(d.code, codes::AHP_HEALTH_UNCONFIGURED);
        assert_eq!(d.severity, Severity::Info);
        assert!(d.repair.contains("senses.ahp.listen"), "{}", d.repair);
        assert_eq!(report.to_json(), json!({"probed": false}));
        assert_eq!(SenseCheck::of_ahp(Some(&report)), SenseCheck::NotProbed);
        assert_eq!(SenseCheck::of_ahp(None), SenseCheck::Off);
    }

    #[test]
    fn ahp_probe_refuses_answers_that_are_not_its_health_report() {
        let imessage_like = json!({"ok": true, "consecutive_send_failures": 0}).to_string();
        let (url, handle) = spawn_mock_health_server(200, "OK", imessage_like);
        let err = probe_ahp_health(&url, Duration::from_secs(2)).unwrap_err();
        handle.join().unwrap();
        assert!(err.contains("not with sense-ahp's health report"), "{err}");

        let (url, handle) = spawn_mock_health_server(200, "OK", "<html></html>".to_string());
        let err = probe_ahp_health(&url, Duration::from_secs(2)).unwrap_err();
        handle.join().unwrap();
        assert_eq!(err, "the answer was not JSON");

        // Bound but never accepted: the connection opens and no answer comes.
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/health", silent.local_addr().unwrap());
        let err = probe_ahp_health(&url, Duration::from_millis(150)).unwrap_err();
        assert!(err.starts_with("no complete answer within 150 ms"), "{err}");

        let err =
            probe_ahp_health("http://10.0.0.5:7000/health", Duration::from_millis(50)).unwrap_err();
        assert_eq!(err, "not a loopback http:// address");
    }

    fn sense(settings: Value) -> SenseConfig {
        SenseConfig {
            enabled: true,
            settings: settings.as_object().cloned().unwrap(),
        }
    }

    #[test]
    fn health_urls_come_from_listen_addresses_ws_urls_and_ports() {
        let url = |settings: Value| configured_health_url(&sense(settings));
        assert_eq!(
            url(json!({"listen": "ws://127.0.0.1:7810"})),
            Some(Some("http://127.0.0.1:7810/health".into()))
        );
        assert_eq!(
            url(json!({"listen": "127.0.0.1:7810"})),
            Some(Some("http://127.0.0.1:7810/health".into()))
        );
        assert_eq!(
            url(json!({"health_url": "http://localhost:7810/health"})),
            Some(Some("http://localhost:7810/health".into()))
        );
        assert_eq!(
            url(json!({"port": 7810})),
            Some(Some("http://127.0.0.1:7810/health".into()))
        );
        assert_eq!(
            url(json!({"listen": "127.0.0.1:0"})),
            Some(None),
            "port 0 picks a free port, so it names nothing to probe"
        );
        assert_eq!(url(json!({"listen": "10.0.0.5:7810"})), Some(None));
        assert_eq!(url(json!({"enabled_by": "nothing"})), None);
        assert_eq!(
            url_from_sense_settings(&sense(json!({}))),
            Some(DEFAULT_IMESSAGE_HEALTH_URL.to_string()),
            "iMessage keeps its default port"
        );
    }

    fn write_bundle(dir: &Path, senses: Value) -> Bundle {
        std::fs::write(
            dir.join("agent.json"),
            json!({
                "name": "probe",
                "outward": {"provider": "synthetic", "model": "m1"},
                "inner": {"provider": "synthetic", "model": "m1"},
                "senses": senses,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("psyche")).unwrap();
        std::fs::write(dir.join("psyche").join("SOUL.md"), "I keep promises.").unwrap();
        Bundle::load(dir).unwrap()
    }

    #[test]
    fn ahp_is_checked_only_when_enabled_and_has_no_default_port() {
        let dir = tempfile::tempdir().unwrap();
        let redactor = SecretRedactor::new();

        let off = write_bundle(
            dir.path(),
            json!({"ahp": {"enabled": false, "listen": "127.0.0.1:7810"}}),
        );
        assert!(check_bundle_ahp_health(&off, &redactor).is_none());

        let bare = write_bundle(dir.path(), json!({"ahp": {"enabled": true}}));
        assert_eq!(resolve_ahp_health_url(&bare), None);
        let report = check_bundle_ahp_health(&bare, &redactor).unwrap();
        assert_eq!(report.probe, AhpProbe::Unconfigured);

        let port = closed_port();
        let pinned = write_bundle(
            dir.path(),
            json!({"ahp": {"enabled": true, "listen": format!("127.0.0.1:{port}")}}),
        );
        let report = check_bundle_ahp_health(&pinned, &redactor).unwrap();
        assert!(
            matches!(report.probe, AhpProbe::Unreachable { .. }),
            "{:?}",
            report.probe
        );
        assert_eq!(report.diagnostics[0].code, codes::AHP_SENSE_UNREACHABLE);
    }

    // ---- runtime counters --------------------------------------------------------------------

    const NOW: u64 = 10_000_000_000;
    const MIN: u64 = 60_000;
    const PLANTED: &str = "PLANTED-PRIVATE-TEXT";
    const TURN_ERROR: &str = "HTTP 400: The requested model is not supported.";

    fn sense_turn(arc: &ouro_arc::ArcStore, key: &str, received_ms: u64) {
        let payload = json!({"sense_id": "imessage", "key": key, "params": {"text": PLANTED}});
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: key,
                payload: &payload,
            },
            received_ms,
        )
        .unwrap();
    }

    fn send(arc: &ouro_arc::ArcStore, key: &str, idempotent: bool, attempted_ms: u64) {
        arc.begin_side_effect(
            &ouro_arc::SideEffectAttempt {
                idempotency_key: key,
                action: "sense.outbound",
                digest: "digest",
                supports_idempotency: idempotent,
                can_reconcile: false,
            },
            attempted_ms,
        )
        .unwrap();
    }

    fn habit(arc: &ouro_arc::ArcStore, id: &str, body: Value) {
        arc.put_record(ouro_arc::KIND_HABITS, id, &body).unwrap();
    }

    fn run(arc: &ouro_arc::ArcStore, habit_id: &str, kind: &str, minutes_ago: u64, outcome: &str) {
        let ran_at = NOW - minutes_ago * MIN;
        arc.record_habit_receipt(&ouro_arc::HabitReceipt::new(
            format!("rcpt-{habit_id}-{ran_at}"),
            habit_id,
            kind,
            ran_at,
            outcome,
            0,
            format!("{PLANTED} summary"),
            false,
        ))
        .unwrap();
    }

    /// A store with every case the counters must tell apart.
    fn seeded_store(root: &Path) -> std::path::PathBuf {
        let db = bundle_db_path(root);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let arc = ouro_arc::ArcStore::open(&db).unwrap();

        // Turns: a stuck sense turn, a fresh one, a running one past the bound, a CLI ghost,
        // an abandoned turn and a completed one.
        sense_turn(&arc, "imessage:imessage:stuck", NOW - 60 * MIN);
        sense_turn(&arc, "imessage:imessage:fresh", NOW - MIN);
        sense_turn(&arc, "imessage:imessage:running", NOW - 20 * MIN);
        arc.begin_turn("imessage:imessage:running", 3, NOW - 20 * MIN)
            .unwrap();
        let cli = json!({"session": "cli", "message": PLANTED});
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "cli",
                idempotency_key: "cli:ghost",
                payload: &cli,
            },
            NOW - 24 * 60 * MIN,
        )
        .unwrap();
        sense_turn(&arc, "imessage:imessage:abandoned", NOW - 90 * MIN);
        for _ in 0..3 {
            arc.begin_turn("imessage:imessage:abandoned", 3, NOW - 90 * MIN)
                .unwrap();
            arc.fail_turn(
                "imessage:imessage:abandoned",
                &format!("{TURN_ERROR} Bearer {PLANTED}"),
                3,
            )
            .unwrap();
        }
        sense_turn(&arc, "imessage:imessage:done", NOW - 120 * MIN);
        arc.begin_turn("imessage:imessage:done", 3, NOW - 120 * MIN)
            .unwrap();
        arc.complete_turn("imessage:imessage:done").unwrap();

        // Sends: one parked unconfirmed by recovery, then a stuck one, a fresh one, and one
        // that got its receipt.
        send(&arc, "out:parked:1", false, NOW - 30 * MIN);
        arc.recover_side_effects(NOW - 25 * MIN).unwrap();
        send(&arc, "out:stuck:1", true, NOW - 10 * MIN);
        send(&arc, "out:fresh:1", true, NOW - MIN);
        send(&arc, "out:landed:1", true, NOW - 40 * MIN);
        arc.record_receipt("out:landed:1", &json!({"id": PLANTED}), NOW - 39 * MIN)
            .unwrap();

        // Habits: a 3-run failure streak after a success, a 2-run streak, a paused habit that
        // keeps failing, one that recovered, and reminder receipts that are not habits.
        habit(
            &arc,
            "morning-check",
            json!({"title": "Morning", "status": "active"}),
        );
        run(&arc, "morning-check", "habit", 400, "completed");
        run(&arc, "morning-check", "habit", 300, "failed");
        run(&arc, "morning-check", "habit", 200, "timed_out");
        run(&arc, "morning-check", "habit", 100, "budget_exceeded");
        habit(
            &arc,
            "evening",
            json!({"frontmatter": {"status": "Active"}}),
        );
        run(&arc, "evening", "habit", 200, "failed");
        run(&arc, "evening", "habit", 100, "failed");
        habit(&arc, "paused-one", json!({"status": "paused"}));
        for m in [500, 400, 300, 200] {
            run(&arc, "paused-one", "habit", m, "failed");
        }
        habit(&arc, "recovered", json!({}));
        for m in [500, 400, 300] {
            run(&arc, "recovered", "habit", m, "failed");
        }
        run(&arc, "recovered", "habit", 50, "completed");
        for m in [500, 400, 300] {
            run(&arc, "evening", "scheduled_task", m, "undelivered");
        }
        db
    }

    #[test]
    fn a_missing_store_reads_as_zero() {
        let dir = tempfile::tempdir().unwrap();
        let counters = read_runtime_counters(
            &bundle_db_path(dir.path()),
            NOW,
            &SelfHealingThresholds::default(),
        );
        assert_eq!(counters, RuntimeCounters::default());
        assert_eq!(counters.state_db, StateDb::Absent);
        assert!(
            runtime_diagnostics(
                &counters,
                dir.path(),
                NOW,
                &SelfHealingThresholds::default(),
                &SecretRedactor::new()
            )
            .is_empty()
        );
    }

    #[test]
    fn runtime_counters_count_stuck_turns_unresolved_sends_and_failing_habits() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_store(dir.path());
        let thresholds = SelfHealingThresholds::default();
        let counters = read_runtime_counters(&db, NOW, &thresholds);

        assert_eq!(counters.state_db, StateDb::Present);
        assert_eq!(
            counters.turns,
            TurnCounters {
                incomplete: 4,
                from_senses: 3,
                stuck: 2,
                abandoned: 1,
                oldest_received_ms: Some(NOW - 24 * 60 * MIN),
                oldest_sense_received_ms: Some(NOW - 60 * MIN),
            }
        );
        assert_eq!(
            counters.sends,
            SendCounters {
                unresolved: 2,
                stuck: 1,
                oldest_attempted_ms: Some(NOW - 10 * MIN),
                unconfirmed: 1,
            }
        );
        assert_eq!(
            counters.failing_habits,
            [HabitStreak {
                habit: "morning-check".into(),
                consecutive_failures: 3,
                last_failure_ms: NOW - 100 * MIN,
                last_outcome: "budget_exceeded",
            }]
        );

        let diagnostics = runtime_diagnostics(
            &counters,
            dir.path(),
            NOW,
            &thresholds,
            &SecretRedactor::new(),
        );
        let found: Vec<&str> = diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(
            found,
            [
                codes::TURN_STUCK,
                codes::TURN_FAILED_RECENTLY,
                codes::OUTBOUND_SEND_UNRESOLVED,
                codes::HABIT_FAILING_REPEATEDLY
            ]
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.severity == Severity::Warning && d.actor == RepairActor::AgentRunnable)
        );
        // Why the abandoned turn failed is kept and shown, its secret scrubbed.
        assert_eq!(
            counters.failed_turns,
            FailedTurns {
                count: 1,
                latest: vec![TurnFailure {
                    inbound_key: "imessage:imessage:abandoned".into(),
                    status: "abandoned".into(),
                    attempts: 3,
                    started_ms: Some(NOW - 90 * MIN),
                    error: format!("{TURN_ERROR} Bearer {PLANTED}"),
                }],
            }
        );
        assert_eq!(
            diagnostics[1].message,
            format!(
                "1 turn(s) failed in the last 24 h; the latest 90 min ago (abandoned, 3 attempt(s)): {TURN_ERROR} Bearer [REDACTED]"
            )
        );
        assert!(
            diagnostics[1].repair.contains("ouro-v2 doctor --bundle"),
            "{}",
            diagnostics[1].repair
        );
        assert!(
            diagnostics[0]
                .message
                .contains("2 turn(s) from senses have been incomplete for more than 15 min (the oldest for 60 min)"),
            "{}",
            diagnostics[0].message
        );
        assert!(
            diagnostics[0].repair.contains("ouro-v2 down --bundle"),
            "{}",
            diagnostics[0].repair
        );
        assert!(
            diagnostics[2]
                .message
                .contains("1 outbound send(s) were attempted more than 5 min ago"),
            "{}",
            diagnostics[2].message
        );
        assert!(
            diagnostics[3]
                .message
                .contains("`morning-check` (3 in a row, latest budget_exceeded 100 min ago)"),
            "{}",
            diagnostics[3].message
        );
        assert!(
            diagnostics[3].repair.contains("run_habit_now"),
            "{}",
            diagnostics[3].repair
        );
        for d in &diagnostics {
            assert!(!d.message.contains(PLANTED), "{}", d.message);
        }
    }

    #[test]
    fn the_scorecard_is_counts_only_and_breaches_follow_the_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let db = seeded_store(dir.path());
        let thresholds = SelfHealingThresholds::default();
        let counters = read_runtime_counters(&db, NOW, &thresholds);
        let mut diagnostics = runtime_diagnostics(
            &counters,
            dir.path(),
            NOW,
            &thresholds,
            &SecretRedactor::new(),
        );
        let ahp = build_ahp_report(
            dir.path(),
            AhpProbe::Unreachable {
                url: "http://127.0.0.1:7810/health".into(),
                reason: "could not connect".into(),
            },
            &SecretRedactor::new(),
        );
        diagnostics.extend(ahp.diagnostics.clone());
        // The same code twice is one breach.
        diagnostics.push(diagnostics[0].clone());
        let imessage = SenseCheck::Live(IMessageLive {
            ok: true,
            rejected_webhooks: 0,
            consecutive_send_failures: 0,
        });
        let scorecard = SelfHealingScorecard::new(
            NOW,
            thresholds,
            counters,
            imessage,
            SenseCheck::of_ahp(Some(&ahp)),
            &diagnostics,
        );

        assert!(!scorecard.healthy());
        let codes_found: Vec<&str> = scorecard.breaches.iter().map(|b| b.code.as_str()).collect();
        assert_eq!(
            codes_found,
            [
                codes::TURN_STUCK,
                codes::TURN_FAILED_RECENTLY,
                codes::OUTBOUND_SEND_UNRESOLVED,
                codes::HABIT_FAILING_REPEATEDLY,
                codes::AHP_SENSE_UNREACHABLE
            ]
        );
        assert_eq!(
            scorecard.summary(),
            "2 stuck sense turn(s), 1 turn(s) failed recently, 1 send(s) without a receipt, 1 habit(s) failing repeatedly, sense-ahp unreachable"
        );

        let v = scorecard.to_json();
        assert_eq!(v["schema"], SELF_HEALING_SCHEMA);
        assert_eq!(v["healthy"], false);
        assert_eq!(v["state_db"], "present");
        assert_eq!(v["incomplete_turns"]["count"], 4);
        assert_eq!(v["incomplete_turns"]["stuck"], 2);
        assert_eq!(v["incomplete_turns"]["oldest_age_ms"], 24 * 60 * MIN);
        assert_eq!(v["failed_turns"]["count"], 1);
        assert_eq!(v["failed_turns"]["window_ms"], 24 * 60 * MIN);
        assert_eq!(v["unresolved_outbound_sends"]["count"], 2);
        assert_eq!(v["unresolved_outbound_sends"]["stuck"], 1);
        assert_eq!(v["unresolved_outbound_sends"]["unconfirmed"], 1);
        assert_eq!(v["unresolved_outbound_sends"]["stuck_after_ms"], 5 * MIN);
        assert_eq!(v["repeated_habit_failures"]["count"], 1);
        assert_eq!(v["repeated_habit_failures"]["longest_streak"], 3);
        assert_eq!(v["rejected_webhooks"], 0);
        assert_eq!(v["consecutive_send_failures"], 0);
        assert_eq!(
            v["senses"]["imessage"],
            json!({"probed": true, "reachable": true, "ok": true})
        );
        assert_eq!(
            v["senses"]["ahp"],
            json!({"probed": true, "reachable": false})
        );
        assert_eq!(v["breaches"][4], codes::AHP_SENSE_UNREACHABLE);

        let text = v.to_string();
        for private in [
            PLANTED,
            "morning-check",
            "127.0.0.1",
            "could not connect",
            "digest",
        ] {
            assert!(
                !text.contains(private),
                "scorecard leaked `{private}`: {text}"
            );
        }
    }

    #[test]
    fn an_unreadable_store_is_a_warning_not_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let db = bundle_db_path(dir.path());
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::write(
            &db,
            "this is not a sqlite database, it is plain text padding ".repeat(64),
        )
        .unwrap();
        let thresholds = SelfHealingThresholds::default();
        let counters = read_runtime_counters(&db, NOW, &thresholds);
        assert_eq!(counters.state_db, StateDb::Unreadable);
        assert!(counters.error.is_some());

        let diagnostics = runtime_diagnostics(
            &counters,
            dir.path(),
            NOW,
            &thresholds,
            &SecretRedactor::new(),
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, codes::RUNTIME_STATE_UNREADABLE);
        let scorecard = SelfHealingScorecard::new(
            NOW,
            thresholds,
            counters,
            SenseCheck::Off,
            SenseCheck::Off,
            &diagnostics,
        );
        assert_eq!(scorecard.summary(), "state/ouro.db unreadable");
        assert_eq!(scorecard.to_json()["state_db"], "unreadable");
        assert_eq!(scorecard.to_json()["senses"]["imessage"], Value::Null);
        assert_eq!(scorecard.to_json()["rejected_webhooks"], Value::Null);
    }

    #[test]
    fn a_store_without_the_journal_tables_counts_them_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.db");
        // An empty database file: valid SQLite, no tables yet.
        std::fs::write(&db, b"").unwrap();
        let counters = read_runtime_counters(&db, NOW, &SelfHealingThresholds::default());
        assert_eq!(counters.state_db, StateDb::Present);
        assert_eq!(counters.turns, TurnCounters::default());
        assert!(counters.failing_habits.is_empty());
    }

    #[test]
    fn habit_warnings_name_five_habits_then_count_the_rest() {
        let counters = RuntimeCounters {
            state_db: StateDb::Present,
            failing_habits: (0..7)
                .map(|i| HabitStreak {
                    habit: format!("habit-{i}"),
                    consecutive_failures: 3,
                    last_failure_ms: NOW - 3 * 60 * 60 * 1_000,
                    last_outcome: "failed",
                })
                .collect(),
            ..RuntimeCounters::default()
        };
        let diagnostics = runtime_diagnostics(
            &counters,
            Path::new(ROOT),
            NOW,
            &SelfHealingThresholds::default(),
            &SecretRedactor::new(),
        );
        let message = &diagnostics[0].message;
        assert!(
            message.starts_with("7 active habit(s) failed their last 3 or more runs"),
            "{message}"
        );
        assert!(
            message.contains("`habit-4` (3 in a row, latest failed 3 h ago)"),
            "{message}"
        );
        assert!(!message.contains("habit-5"), "{message}");
        assert!(message.ends_with(" and 2 more"), "{message}");
    }

    #[test]
    fn ages_read_in_their_largest_whole_unit() {
        assert_eq!(age_text(45_000), "45 s");
        assert_eq!(age_text(15 * MIN), "15 min");
        assert_eq!(age_text(3 * 60 * MIN), "3 h");
        assert_eq!(age_text(50 * 60 * MIN), "2 d");
    }

    // ---- doctor ------------------------------------------------------------------------------

    fn doctor_report() -> Value {
        json!({
            "ok": true,
            "checks": [{"check": "bundle_loads", "ok": true}],
            "diagnostics": [{
                "severity": "info",
                "code": "already_here",
                "message": "m",
                "actor": "agent-runnable",
                "repair": "r"
            }],
            "summary": {"error": 0, "warning": 0, "info": 1},
        })
    }

    fn run_with(
        runtime_diagnostics: Vec<Diagnostic>,
        ahp: Option<AhpHealthReport>,
    ) -> SelfHealingRun {
        run_with_teams(runtime_diagnostics, ahp, None)
    }

    fn run_with_teams(
        runtime_diagnostics: Vec<Diagnostic>,
        ahp: Option<AhpHealthReport>,
        teams: Option<TeamsHealthReport>,
    ) -> SelfHealingRun {
        run_with_senses(runtime_diagnostics, ahp, teams, None, None)
    }

    fn run_with_senses(
        runtime_diagnostics: Vec<Diagnostic>,
        ahp: Option<AhpHealthReport>,
        teams: Option<TeamsHealthReport>,
        mail: Option<MailHealthReport>,
        a2a: Option<A2aHealthReport>,
    ) -> SelfHealingRun {
        let mut all = runtime_diagnostics.clone();
        all.extend(ahp.iter().flat_map(|r| r.diagnostics.iter().cloned()));
        all.extend(teams.iter().flat_map(|r| r.diagnostics.iter().cloned()));
        all.extend(mail.iter().flat_map(|r| r.diagnostics.iter().cloned()));
        all.extend(a2a.iter().flat_map(|r| r.diagnostics.iter().cloned()));
        let scorecard = SelfHealingScorecard::new(
            NOW,
            SelfHealingThresholds::default(),
            RuntimeCounters::default(),
            SenseCheck::Off,
            SenseCheck::of_ahp(ahp.as_ref()),
            &all,
        )
        .with_teams(SenseCheck::of_teams(teams.as_ref()))
        .with_mail(SenseCheck::of_mail(mail.as_ref()))
        .with_a2a(SenseCheck::of_a2a(a2a.as_ref()));
        SelfHealingRun {
            scorecard,
            ahp,
            teams,
            mail,
            a2a,
            runtime_diagnostics,
        }
    }

    #[test]
    fn a_clean_run_adds_passing_checks_and_keeps_doctor_ok() {
        let mut doctor = doctor_report();
        merge_into_doctor(&mut doctor, &run_with(Vec::new(), None));

        assert_eq!(doctor["ok"], true);
        assert_eq!(
            doctor["checks"][1],
            json!({"check": "runtime_self_healing", "ok": true})
        );
        assert_eq!(
            doctor["summary"],
            json!({"error": 0, "warning": 0, "info": 1})
        );
        assert_eq!(doctor["self_healing"]["healthy"], true);
        assert!(doctor.get("ahp_health").is_none());
    }

    #[test]
    fn runtime_and_ahp_findings_fail_doctor_and_recount_the_summary() {
        let mut doctor = doctor_report();
        let stuck = Diagnostic::new(
            Severity::Warning,
            codes::TURN_STUCK,
            "stuck",
            RepairActor::AgentRunnable,
            "restart",
        );
        let ahp = build_ahp_report(
            Path::new(ROOT),
            AhpProbe::Unreachable {
                url: "http://127.0.0.1:7810/health".into(),
                reason: "could not connect".into(),
            },
            &SecretRedactor::new(),
        );
        merge_into_doctor(&mut doctor, &run_with(vec![stuck], Some(ahp)));

        assert_eq!(doctor["ok"], false);
        let checks: Vec<(String, bool)> = doctor["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["check"].as_str().unwrap().to_string(), c["ok"] == true))
            .collect();
        assert_eq!(
            checks,
            [
                ("bundle_loads".to_string(), true),
                ("ahp_sense_health".to_string(), false),
                ("runtime_self_healing".to_string(), false)
            ]
        );
        assert_eq!(
            doctor["summary"],
            json!({"error": 0, "warning": 2, "info": 1})
        );
        assert_eq!(
            doctor["diagnostics"][1]["code"],
            codes::AHP_SENSE_UNREACHABLE
        );
        assert_eq!(doctor["diagnostics"][1]["actor"], "agent-runnable");
        assert_eq!(doctor["diagnostics"][2]["code"], codes::TURN_STUCK);
        assert_eq!(doctor["ahp_health"]["reachable"], false);
        assert_eq!(
            doctor["self_healing"]["breaches"],
            json!([codes::TURN_STUCK, codes::AHP_SENSE_UNREACHABLE])
        );
    }

    #[test]
    fn an_unconfigured_ahp_adds_an_info_but_no_check() {
        let mut doctor = doctor_report();
        let ahp = build_ahp_report(
            Path::new(ROOT),
            AhpProbe::Unconfigured,
            &SecretRedactor::new(),
        );
        merge_into_doctor(&mut doctor, &run_with(Vec::new(), Some(ahp)));

        assert_eq!(doctor["ok"], true);
        assert!(
            !doctor["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["check"] == "ahp_sense_health")
        );
        assert_eq!(doctor["summary"]["info"], 2);
        assert_eq!(doctor["ahp_health"], json!({"probed": false}));
    }

    #[test]
    fn teams_findings_land_between_ahp_and_the_runtime_check() {
        let mut doctor = doctor_report();
        let ahp = build_ahp_report(
            Path::new(ROOT),
            AhpProbe::Unconfigured,
            &SecretRedactor::new(),
        );
        let teams = build_teams_report(
            Path::new(ROOT),
            None,
            TeamsProbe::Unreachable {
                url: "http://127.0.0.1:3978/health".into(),
                reason: "could not connect".into(),
            },
            &SecretRedactor::new(),
        );
        merge_into_doctor(
            &mut doctor,
            &run_with_teams(Vec::new(), Some(ahp), Some(teams)),
        );

        assert_eq!(doctor["ok"], false);
        let checks: Vec<&str> = doctor["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["check"].as_str().unwrap())
            .collect();
        assert_eq!(
            checks,
            ["bundle_loads", "teams_sense_health", "runtime_self_healing"]
        );
        let found: Vec<&str> = doctor["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["code"].as_str().unwrap())
            .collect();
        assert_eq!(
            found[1..],
            [
                codes::AHP_HEALTH_UNCONFIGURED,
                codes::TEAMS_SENSE_UNREACHABLE
            ]
        );
        assert_eq!(doctor["teams_health"]["reachable"], false);
        assert_eq!(
            doctor["self_healing"]["senses"]["teams"],
            json!({"probed": true, "reachable": false})
        );
        assert_eq!(
            doctor["summary"],
            json!({"error": 0, "warning": 1, "info": 2})
        );
    }

    #[test]
    fn a_live_ahp_check_shows_its_counts_and_an_off_teams_check_shows_nothing() {
        let card = SelfHealingScorecard::new(
            NOW,
            SelfHealingThresholds::default(),
            RuntimeCounters::default(),
            SenseCheck::Off,
            SenseCheck::Live(AhpLive {
                ok: true,
                host_connected: true,
                clients: 2,
                active_sessions: 1,
                failed_frames: 0,
            }),
            &[],
        );
        assert_eq!(
            card.to_json()["senses"],
            json!({
                "imessage": null,
                "ahp": {
                    "probed": true,
                    "reachable": true,
                    "ok": true,
                    "host_connected": true,
                    "clients": 2,
                    "active_sessions": 1,
                    "failed_frames": 0,
                },
            })
        );
    }

    #[test]
    fn a_repair_names_a_placeholder_token_for_an_id_with_no_token_path() {
        assert_eq!(
            token_file_text(Path::new(ROOT), "teams"),
            Path::new(ROOT)
                .join("state")
                .join("sense-tokens")
                .join("teams.token")
                .display()
                .to_string()
        );
        assert_eq!(
            token_file_text(Path::new(ROOT), ""),
            "<bundle>/state/sense-tokens/.token"
        );
    }

    #[test]
    fn the_listen_a_repair_echoes_is_the_configured_addr_port() {
        let listen = |settings: Value| {
            let sc = sense(settings);
            configured_listen(&sc).map(str::to_string)
        };
        assert_eq!(
            listen(json!({"listen": " 0.0.0.0:3978 "})).as_deref(),
            Some("0.0.0.0:3978")
        );
        assert_eq!(
            listen(json!({"listenAddr": "127.0.0.1:3978"})).as_deref(),
            Some("127.0.0.1:3978")
        );
        assert_eq!(listen(json!({"listen": "http://127.0.0.1:3978"})), None);
        assert_eq!(listen(json!({"listen": "  "})), None);
        assert_eq!(listen(json!({"port": 3978})), None);
    }

    #[test]
    fn extend_doctor_and_status_read_a_daemons_bundle_with_its_clock() {
        let dir = tempfile::tempdir().unwrap();
        write_bundle(dir.path(), json!({"cli": {"enabled": true}}));
        seeded_store(dir.path());
        let daemon = Daemon::open(dir.path())
            .unwrap()
            .with_clock(std::sync::Arc::new(ouro_core::ManualClock::new(NOW)));

        let mut doctor = daemon.doctor();
        extend_doctor(&daemon, &mut doctor);
        assert_eq!(doctor["ok"], false);
        assert_eq!(doctor["self_healing"]["checked_at_ms"], NOW);
        assert_eq!(doctor["self_healing"]["senses"]["imessage"], Value::Null);
        assert_eq!(doctor["self_healing"]["senses"]["ahp"], Value::Null);
        assert_eq!(
            doctor["self_healing"]["breaches"],
            json!([
                codes::TURN_STUCK,
                codes::TURN_FAILED_RECENTLY,
                codes::OUTBOUND_SEND_UNRESOLVED,
                codes::HABIT_FAILING_REPEATEDLY
            ])
        );

        let scorecard = self_healing_scorecard(&daemon);
        assert_eq!(scorecard.to_json(), doctor["self_healing"]);

        // `/v1/status` lists the failed turn with why, its secret scrubbed.
        let failures = &daemon.status().unwrap()["recent_turn_failures"];
        assert_eq!(failures["count"], 1);
        assert_eq!(failures["window_ms"], 24 * 60 * MIN);
        assert_eq!(
            failures["latest"],
            json!([{
                "inbound_key": "imessage:imessage:abandoned",
                "status": "abandoned",
                "attempts": 3,
                "started_ms": NOW - 90 * MIN,
                "error": format!("{TURN_ERROR} Bearer [REDACTED]"),
            }])
        );
        let none =
            recent_turn_failures(&dir.path().join("missing.db"), NOW, &SecretRedactor::new());
        assert_eq!(
            none,
            json!({"count": 0, "window_ms": 24 * 60 * MIN, "latest": []})
        );
    }

    #[test]
    fn extend_doctor_reads_imessage_counts_back_without_probing_again() {
        let body = json!({
            "ok": false,
            "consecutive_send_failures": 2,
            "rejected_webhooks": 1
        })
        .to_string();
        // The mock answers once: the doctor's own probe. A second probe would find nothing.
        let (url, handle) = spawn_mock_health_server(503, "Service Unavailable", body);
        let dir = tempfile::tempdir().unwrap();
        write_bundle(
            dir.path(),
            json!({"imessage": {"enabled": true, "health_url": url}}),
        );
        let daemon = Daemon::open(dir.path()).unwrap();

        let mut doctor = daemon.doctor();
        handle.join().unwrap();
        extend_doctor(&daemon, &mut doctor);

        let sh = &doctor["self_healing"];
        assert_eq!(sh["rejected_webhooks"], 1);
        assert_eq!(sh["consecutive_send_failures"], 2);
        assert_eq!(sh["senses"]["imessage"]["reachable"], true);
        assert_eq!(
            sh["breaches"],
            json!([
                codes::IMESSAGE_WEBHOOK_REJECTED,
                codes::IMESSAGE_SEND_FAILING
            ])
        );
        assert_eq!(
            doctor["summary"]["warning"], 2,
            "iMessage warnings are not added twice"
        );
        assert_eq!(doctor["ok"], false);

        // Status probes live; the mock is gone, so the sense reads as unreachable.
        let scorecard = self_healing_scorecard(&daemon);
        assert_eq!(scorecard.imessage, SenseCheck::Unreachable);
        assert!(scorecard.healthy());
        assert_eq!(scorecard.summary(), "ok");
    }

    // ---- sense-mail and sense-a2a ------------------------------------------------------------

    const MAIL_URL: &str = "http://127.0.0.1:18795/health";
    const A2A_URL: &str = "http://127.0.0.1:8796/health";

    fn mail_snapshot(ok: bool, connected: bool, sends: u32, reads: u32) -> MailHealthSnapshot {
        MailHealthSnapshot {
            ok,
            connected,
            consecutive_send_failures: sends,
            last_success_ms: None,
            last_failure_ms: None,
            last_poll_ms: Some(NOW),
            last_inbound_ms: None,
            poll_errors: u64::from(reads),
            consecutive_poll_failures: reads,
        }
    }

    fn a2a_snapshot(ok: bool, connected: bool, sends: u32, refused: u64) -> A2aHealthSnapshot {
        A2aHealthSnapshot {
            ok,
            connected,
            registered_peers: 2,
            consecutive_send_failures: sends,
            last_success_ms: None,
            last_failure_ms: None,
            last_inbound_ms: None,
            rejected_requests: refused,
            last_rejection: None,
        }
    }

    fn mail_report(snapshot: MailHealthSnapshot) -> MailHealthReport {
        let url = MAIL_URL.to_string();
        let probe = MailProbe::Reachable { url, snapshot };
        build_mail_report(Path::new(ROOT), probe, &SecretRedactor::new())
    }

    fn a2a_report(snapshot: A2aHealthSnapshot) -> A2aHealthReport {
        let url = A2A_URL.to_string();
        let probe = A2aProbe::Reachable { url, snapshot };
        build_a2a_report(Path::new(ROOT), None, probe, &SecretRedactor::new())
    }

    fn found(diagnostics: &[Diagnostic]) -> Vec<&str> {
        diagnostics.iter().map(|d| d.code.as_str()).collect()
    }

    fn a2a_state(name: &str) -> String {
        Path::new(ROOT)
            .join("state")
            .join("senses")
            .join("a2a")
            .join(name)
            .display()
            .to_string()
    }

    #[test]
    fn mail_health_urls_come_only_from_its_health_settings() {
        let dir = tempfile::tempdir().unwrap();
        let url =
            |mail: Value| resolve_mail_health_url(&write_bundle(dir.path(), json!({"mail": mail})));
        assert_eq!(
            url(json!({"enabled": true, "health_listen": "127.0.0.1:18795"})).as_deref(),
            Some(MAIL_URL)
        );
        assert_eq!(
            url(json!({"enabled": true, "healthListen": "localhost:18795"})).as_deref(),
            Some("http://localhost:18795/health")
        );
        assert_eq!(
            url(json!({"enabled": true, "health_url": "http://[::1]:18795/health"})).as_deref(),
            Some("http://[::1]:18795/health")
        );
        assert_eq!(
            url(json!({"enabled": true, "health_listen": "0.0.0.0:18795"})).as_deref(),
            Some(MAIL_URL)
        );
        assert_eq!(
            url(json!({"enabled": true, "health_listen": "127.0.0.1:0"})),
            None
        );
        assert_eq!(
            url(json!({"enabled": true, "health_listen": "10.0.0.5:18795"})),
            None
        );
        assert_eq!(
            url(json!({"enabled": true, "listen": "127.0.0.1:18795", "port": 18795})),
            None,
            "sense-mail has no --listen, and /health has no default port"
        );
        let no_mail = write_bundle(dir.path(), json!({"cli": {"enabled": true}}));
        assert_eq!(resolve_mail_health_url(&no_mail), None);
    }

    #[test]
    fn mail_findings_say_which_of_its_link_reads_and_sends_failed() {
        assert!(
            mail_report(mail_snapshot(true, true, 0, 0))
                .diagnostics
                .is_empty()
        );

        let all = mail_report(mail_snapshot(false, false, 2, 3));
        assert_eq!(
            found(&all.diagnostics),
            [
                codes::MAIL_SENSE_DISCONNECTED,
                codes::MAIL_POLL_FAILING,
                codes::MAIL_SEND_FAILING
            ]
        );
        assert!(!all.healthy());
        for d in &all.diagnostics {
            assert_eq!(d.severity, Severity::Warning);
            assert_eq!(d.actor, RepairActor::AgentRunnable);
        }
        assert!(
            all.diagnostics[1]
                .message
                .contains("failed its last 3 mailbox read(s) in a row (3 since it started)"),
            "{}",
            all.diagnostics[1].message
        );
        assert!(
            all.diagnostics[2]
                .message
                .contains("2 consecutive outbound send failure(s)"),
            "{}",
            all.diagnostics[2].message
        );

        let unexplained = mail_report(mail_snapshot(false, true, 0, 0));
        assert_eq!(
            found(&unexplained.diagnostics),
            [codes::MAIL_SENSE_UNHEALTHY]
        );
        let repair = &unexplained.diagnostics[0].repair;
        assert!(
            repair.contains("--health-listen 127.0.0.1:18795`"),
            "{repair}"
        );
        assert!(
            repair.contains("--autonomy-policy-file <autonomy-policy.json>"),
            "a restart keeps the autonomy gate: {repair}"
        );
    }

    #[test]
    fn a2a_findings_say_which_of_its_link_refusals_and_sends_failed() {
        assert!(
            a2a_report(a2a_snapshot(true, true, 0, 0))
                .diagnostics
                .is_empty()
        );

        let all = a2a_report(a2a_snapshot(false, false, 2, 4));
        assert_eq!(
            found(&all.diagnostics),
            [
                codes::A2A_SENSE_DISCONNECTED,
                codes::A2A_REQUESTS_REJECTED,
                codes::A2A_SEND_FAILING
            ]
        );
        for d in &all.diagnostics {
            assert_eq!(d.severity, Severity::Warning);
            assert_eq!(d.actor, RepairActor::AgentRunnable);
        }
        assert!(
            all.diagnostics[1]
                .message
                .ends_with("refused 4 request(s) from other agents"),
            "{}",
            all.diagnostics[1].message
        );
        let sends = &all.diagnostics[2];
        assert!(
            sends.message.contains(
                "2 consecutive failed send(s) to other agents (2 agent(s) it can message)"
            ),
            "{}",
            sends.message
        );
        assert!(
            sends.repair.contains(&a2a_state("peers.json")),
            "{}",
            sends.repair
        );

        let unexplained = a2a_report(a2a_snapshot(false, true, 0, 0));
        assert_eq!(
            found(&unexplained.diagnostics),
            [codes::A2A_SENSE_UNHEALTHY]
        );
        let repair = &unexplained.diagnostics[0].repair;
        assert!(repair.contains("--listen 127.0.0.1:8796 "), "{repair}");
        assert!(
            repair.contains(&format!("--seen-dir {}`", a2a_state("seen"))),
            "{repair}"
        );
    }

    #[test]
    fn an_a2a_refusals_repair_follows_its_reason() {
        for (reason, status, expected) in [
            ("unseal_failed", 401, "`sense-a2a identity --json`"),
            ("binding_or_freshness_rejected", 401, "clocks"),
            ("unsigned_message", 401, "signs and seals every message"),
            ("invalid_signer_did", 401, "such as a scanner's"),
            ("invalid_signature", 401, "such as a scanner's"),
            ("replayed_envelope", 409, "retrying after a lost answer"),
            ("rate_limited", 429, "rate limit"),
            ("host_backpressure", 429, "`ouro-v2 up --bundle"),
            ("host_unavailable", 503, "`ouro-v2 up --bundle"),
            ("payload_too_large", 413, "shorter messages"),
            ("invalid_json", 400, "`message/send`"),
        ] {
            let mut snapshot = a2a_snapshot(true, true, 0, 1);
            snapshot.last_rejection = Some(WebhookRejection {
                status,
                path: "/a2a".into(),
                reason: reason.into(),
                at_ms: NOW,
            });
            let report = a2a_report(snapshot);
            assert_eq!(found(&report.diagnostics), [codes::A2A_REQUESTS_REJECTED]);
            let d = &report.diagnostics[0];
            assert!(
                d.message.ends_with(&format!(
                    "the last: HTTP {status} on `/a2a` ({reason}) at {NOW}ms"
                )),
                "{}",
                d.message
            );
            assert!(d.repair.contains(expected), "{reason}: {}", d.repair);
            assert!(
                d.repair
                    .ends_with("the count resets only when sense-a2a restarts, so run doctor again to see whether it still rises"),
                "{}",
                d.repair
            );
        }
    }

    #[test]
    fn a2a_refusals_and_why_nothing_answered_are_redacted() {
        let redactor = SecretRedactor::new();
        redactor.add_vault_value(PLANTED);
        let mut snapshot = a2a_snapshot(true, true, 0, 1);
        snapshot.last_rejection = Some(WebhookRejection {
            status: 401,
            path: format!("/a2a/{PLANTED}?token=QUERY-SECRET"),
            reason: format!("unseal_failed {PLANTED}"),
            at_ms: NOW,
        });
        let url = A2A_URL.to_string();
        let live = A2aProbe::Reachable { url, snapshot };
        let report = build_a2a_report(Path::new(ROOT), None, live, &redactor);
        let text = format!("{report:?} {}", report.to_json());
        assert!(!text.contains(PLANTED), "{text}");
        assert!(!text.contains("QUERY-SECRET"), "{text}");
        assert_eq!(
            report.to_json()["last_rejection"]["path"],
            "/a2a/[REDACTED:vault]"
        );

        let gone = A2aProbe::Unreachable {
            url: A2A_URL.into(),
            reason: format!("something answered (it said: {PLANTED})"),
        };
        let report = build_a2a_report(Path::new(ROOT), None, gone, &redactor);
        assert_eq!(
            report.to_json()["reason"],
            "something answered (it said: [REDACTED:vault])"
        );
        let gone = MailProbe::Unreachable {
            url: MAIL_URL.into(),
            reason: format!("Bearer {PLANTED}"),
        };
        let report = build_mail_report(Path::new(ROOT), gone, &redactor);
        assert_eq!(report.to_json()["reason"], "Bearer [REDACTED]");
    }

    #[test]
    fn mail_and_a2a_land_after_teams_and_before_the_runtime_check() {
        let mut doctor = doctor_report();
        let teams = build_teams_report(
            Path::new(ROOT),
            None,
            TeamsProbe::Unconfigured,
            &SecretRedactor::new(),
        );
        let mail = mail_report(mail_snapshot(false, true, 0, 2));
        let a2a = build_a2a_report(
            Path::new(ROOT),
            None,
            A2aProbe::Unreachable {
                url: A2A_URL.into(),
                reason: "could not connect".into(),
            },
            &SecretRedactor::new(),
        );
        merge_into_doctor(
            &mut doctor,
            &run_with_senses(Vec::new(), None, Some(teams), Some(mail), Some(a2a)),
        );

        assert_eq!(doctor["ok"], false);
        let checks: Vec<&str> = doctor["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["check"].as_str().unwrap())
            .collect();
        assert_eq!(
            checks,
            [
                "bundle_loads",
                "mail_sense_health",
                "a2a_sense_health",
                "runtime_self_healing"
            ]
        );
        let raised: Vec<&str> = doctor["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["code"].as_str().unwrap())
            .collect();
        assert_eq!(
            raised[1..],
            [
                codes::TEAMS_HEALTH_UNCONFIGURED,
                codes::MAIL_POLL_FAILING,
                codes::A2A_SENSE_UNREACHABLE
            ]
        );
        assert_eq!(doctor["mail_health"]["consecutive_poll_failures"], 2);
        assert_eq!(doctor["a2a_health"]["reachable"], false);
        assert_eq!(
            doctor["self_healing"]["senses"]["mail"],
            json!({
                "probed": true,
                "reachable": true,
                "ok": false,
                "connected": true,
                "consecutive_send_failures": 0,
                "consecutive_poll_failures": 2,
                "poll_errors": 2,
            })
        );
        assert_eq!(
            doctor["self_healing"]["senses"]["a2a"],
            json!({"probed": true, "reachable": false})
        );
        assert_eq!(
            doctor["self_healing"]["breaches"],
            json!([codes::MAIL_POLL_FAILING, codes::A2A_SENSE_UNREACHABLE])
        );
        assert_eq!(
            doctor["summary"],
            json!({"error": 0, "warning": 2, "info": 2})
        );
    }

    #[test]
    fn unconfigured_mail_and_a2a_add_an_info_each_and_no_check() {
        let mut doctor = doctor_report();
        let mail = build_mail_report(
            Path::new(ROOT),
            MailProbe::Unconfigured,
            &SecretRedactor::new(),
        );
        let a2a = build_a2a_report(
            Path::new(ROOT),
            None,
            A2aProbe::Unconfigured,
            &SecretRedactor::new(),
        );
        assert!(mail.healthy() && a2a.healthy());
        merge_into_doctor(
            &mut doctor,
            &run_with_senses(Vec::new(), None, None, Some(mail), Some(a2a)),
        );

        assert_eq!(doctor["ok"], true);
        assert_eq!(doctor["checks"].as_array().unwrap().len(), 2);
        assert_eq!(doctor["summary"]["info"], 3);
        assert_eq!(doctor["mail_health"], json!({"probed": false}));
        assert_eq!(doctor["a2a_health"], json!({"probed": false}));
        assert_eq!(
            doctor["self_healing"]["senses"],
            json!({
                "imessage": null,
                "ahp": null,
                "mail": {"probed": false},
                "a2a": {"probed": false},
            })
        );
    }

    #[test]
    fn mail_and_a2a_breaches_read_as_counts_in_status() {
        let mut diagnostics = mail_report(mail_snapshot(false, false, 2, 3)).diagnostics;
        diagnostics.extend(mail_report(mail_snapshot(false, true, 0, 0)).diagnostics);
        diagnostics.extend(a2a_report(a2a_snapshot(false, false, 4, 5)).diagnostics);
        diagnostics.extend(a2a_report(a2a_snapshot(false, true, 0, 0)).diagnostics);
        diagnostics.extend(
            build_mail_report(
                Path::new(ROOT),
                MailProbe::Unreachable {
                    url: MAIL_URL.into(),
                    reason: "could not connect".into(),
                },
                &SecretRedactor::new(),
            )
            .diagnostics,
        );
        diagnostics.extend(
            build_a2a_report(
                Path::new(ROOT),
                None,
                A2aProbe::Unreachable {
                    url: A2A_URL.into(),
                    reason: "could not connect".into(),
                },
                &SecretRedactor::new(),
            )
            .diagnostics,
        );
        let card = SelfHealingScorecard::new(
            NOW,
            SelfHealingThresholds::default(),
            RuntimeCounters::default(),
            SenseCheck::Off,
            SenseCheck::Off,
            &diagnostics,
        )
        .with_mail(SenseCheck::Live(MailLive {
            ok: false,
            connected: false,
            consecutive_send_failures: 2,
            consecutive_poll_failures: 3,
            poll_errors: 3,
        }))
        .with_a2a(SenseCheck::Live(A2aLive {
            ok: false,
            connected: false,
            registered_peers: 2,
            rejected_requests: 5,
            consecutive_send_failures: 4,
        }));
        assert_eq!(
            card.summary(),
            "sense-mail not connected to the daemon, 3 failed mailbox read(s) in a row, \
             2 failed mail send(s) in a row, sense-mail unhealthy, \
             sense-a2a not connected to the daemon, 5 rejected A2A request(s), \
             4 failed A2A send(s) in a row, sense-a2a unhealthy, \
             sense-mail unreachable, sense-a2a unreachable"
        );
        assert_eq!(card.to_json()["senses"]["a2a"]["registered_peers"], 2);
        assert_eq!(card.to_json()["senses"]["mail"]["connected"], false);

        let off = SelfHealingScorecard::new(
            NOW,
            SelfHealingThresholds::default(),
            RuntimeCounters::default(),
            SenseCheck::Off,
            SenseCheck::Off,
            &diagnostics,
        );
        assert_eq!(
            off.summary(),
            "sense-mail not connected to the daemon, 0 failed mailbox read(s) in a row, \
             0 failed mail send(s) in a row, sense-mail unhealthy, \
             sense-a2a not connected to the daemon, 0 rejected A2A request(s), \
             0 failed A2A send(s) in a row, sense-a2a unhealthy, \
             sense-mail unreachable, sense-a2a unreachable"
        );
    }
}
