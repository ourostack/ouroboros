//! Non-destructive live self-checks surfaced by `ouro-v2 doctor` and `ouro-v2 status`.
//!
//! - **sense-imessage `/health`.** When `senses.imessage.enabled` (or `senses.bluebubbles.enabled`)
//!   is true, or an `imessage` sense is attached to the daemon's `ouro-sense-host`, `doctor`
//!   probes `sense-imessage`'s loopback `GET /health` endpoint with a tight timeout and converts
//!   inbound webhook rejections (`rejected_webhooks > 0`) or outbound send failures
//!   (`consecutive_send_failures > 0`) into secret-redacted `Warning` diagnostics with concrete
//!   repair instructions.
//! - **Every other enabled sense** is judged once, in [`crate::nerves::sense_checks`], from what the
//!   running daemon knows (connected, the health the sense reports with each heartbeat) and from
//!   `state/ouro.db` (its last message in, its last delivered reply, sends with no receipt). No
//!   sense needs an address in `agent.json` for doctor to see it.
//! - **Runtime self-healing scorecard.** Counts read from `state/ouro.db` through a read-only
//!   SQLite connection: sense turns still incomplete, outbound sends with no receipt, and active
//!   habits whose last runs all failed, beside the live senses' rejected webhooks and send
//!   failures. A counter past its [`SelfHealingThresholds`] becomes a `Warning` an agent can
//!   repair. The scorecard's JSON holds numbers only: no message text, error text or payload.

use crate::Daemon;
use crate::heart::copies::KIND_SHOWN_ELSEWHERE;
use crate::nerves::sense_checks::{SenseVerdict, check_senses, codes as sense_codes};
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

    /// Sense turns stayed incomplete past the stuck-turn threshold.
    pub const TURN_STUCK: &str = "turn_stuck";
    /// Outbound sends stayed without a receipt past the stuck-send threshold.
    pub const OUTBOUND_SEND_UNRESOLVED: &str = "outbound_send_unresolved";
    /// Active habits failed their last runs, as many in a row as the streak threshold or more.
    pub const HABIT_FAILING_REPEATEDLY: &str = "habit_failing_repeatedly";
    /// Turns failed within the recent-failure window; the latest one's error says why.
    pub const TURN_FAILED_RECENTLY: &str = "turn_failed_recently";
    pub const TURN_REFUSED: &str = "turn_refused";
    /// iMessages reached the agent long after they were sent.
    pub const IMESSAGE_ARRIVED_LATE: &str = "imessage_arrived_late";
    pub const IMESSAGE_PUSH_RETRYING: &str = "imessage_push_retrying";
    /// `state/ouro.db` exists but could not be read.
    pub const RUNTIME_STATE_UNREADABLE: &str = "runtime_state_unreadable";
}

pub const DEFAULT_IMESSAGE_HEALTH_URL: &str = "http://127.0.0.1:18790/health";
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// A throwaway key that takes longer than this suggests a Mac too full for its key helper. 5 s: chosen by
/// an agent for #4684 on 2026-12-29. Of 90 made at loads of 460 to 690 on one Mac, one took 5.2 s and
/// the middle one about 0.2 s; a text that was stuck there waited 182 s. Not very
/// sure: no key has been timed yet while a text was stuck.
const KEY_DUE: Duration = Duration::from_secs(5);
/// The `schema` of [`SelfHealingScorecard::to_json`].
pub const SELF_HEALING_SCHEMA: &str = "ouro.self_healing.v1";

const MAX_HEALTH_BODY_BYTES: usize = 64 * 1024;
const MAX_DIAGNOSTIC_CHARS: usize = 256;
/// The rolling week requested in #3791 on 2026-12-26, separate from the daily failure window.
const WEEK_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
/// Habits the repeated-failure warning names one by one before it counts the rest.
const MAX_NAMED_HABITS: usize = 5;
/// How many recently failed turns `doctor` and `status` show.
const MAX_NAMED_FAILED_TURNS: usize = 5;
/// Why a turn someone stopped has no answer. They chose that, so it is not a failure.
pub(crate) const STOPPED_ON_REQUEST: &str = "stopped on request before it finished";
/// How the reason starts when a turn was stopped for making no progress.
pub(crate) const STOOD_STILL: &str = "stood still: ";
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

/// Only the result crosses the sense boundary. Neither endpoints nor process ids belong here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplePush {
    Receiving,
    Quiet,
    Connecting,
    Retrying,
    #[serde(other)]
    Unavailable,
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
    /// Sends that got no answer in time, so nobody knows yet whether they arrived.
    #[serde(default)]
    pub unanswered_sends: u32,
    #[serde(default)]
    pub last_success_ms: Option<u64>,
    #[serde(default)]
    pub last_inbound_ms: Option<u64>,
    /// Set while nothing since then (a failure or the sense's start) shows iMessage works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unproven_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apple_push: Option<ApplePush>,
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
            "unanswered_sends": self.snapshot.unanswered_sends,
            "last_success_ms": self.snapshot.last_success_ms,
            "last_inbound_ms": self.snapshot.last_inbound_ms,
            "unproven_since_ms": self.snapshot.unproven_since_ms,
            "apple_push": self.snapshot.apple_push,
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
        unanswered_sends: snap.unanswered_sends,
        last_success_ms: snap.last_success_ms,
        last_inbound_ms: snap.last_inbound_ms,
        unproven_since_ms: snap.unproven_since_ms,
        apple_push: snap.apple_push,
        rejected_webhooks: snap.rejected_webhooks,
        last_webhook_rejection,
    }
}

fn diagnostics_from_imessage_health(snap: &IMessageHealthSnapshot) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if snap.apple_push == Some(ApplePush::Retrying) {
        diagnostics.push(Diagnostic::new(
            Severity::Warning,
            codes::IMESSAGE_PUSH_RETRYING,
            "This Mac keeps retrying an Apple push connection without receiving data. Texts may be waiting",
            RepairActor::AgentRunnable,
            "Ouro cannot reconnect Apple's push service. Check this Mac's connection to Apple and run `ouro-v2 doctor` again",
        ));
    }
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
    } else if !snap.ok && snap.unanswered_sends > 0 {
        diagnostics.push(Diagnostic::new(
            Severity::Warning,
            codes::IMESSAGE_SEND_FAILING,
            format!(
                "BlueBubbles gave no answer in time to {} iMessage send(s), and Messages doesn't show that they arrived",
                snap.unanswered_sends
            ),
            RepairActor::AgentRunnable,
            "look in the chat for whether they arrived before sending anything again; if they didn't, check that Messages and BlueBubbles respond on the Mac that sends",
        ));
    }
    diagnostics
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
    /// An iMessage that reached the agent this long after it was sent came in late. Slugger asked
    /// on 2026-12-25 that none wait minutes and a dead connection show within about a minute.
    pub late_text_after_ms: u64,
}

impl Default for SelfHealingThresholds {
    fn default() -> Self {
        Self {
            stuck_turn_after_ms: 15 * 60 * 1_000,
            stuck_send_after_ms: 5 * 60 * 1_000,
            habit_failure_streak: 3,
            recent_failure_window_ms: 24 * 60 * 60 * 1_000,
            late_text_after_ms: 60 * 1_000,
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
    /// Sends that became `unknown` within the recent-failure window: nobody can tell whether they arrived.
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

/// How long the iMessages of the recent-failure window took to reach the agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArrivedTexts {
    pub total: u64,
    pub late: u64,
    pub longest_wait_ms: Option<u64>,
    /// When the latest late one came in.
    pub last_late_ms: Option<u64>,
    /// Those another of the agent's Macs handed over because they hadn't come. Not in `total`.
    pub handed_over: u64,
    /// How the late ones did on another of the agent's Macs.
    pub elsewhere: Option<ShownElsewhere>,
    /// macOS is slow to make a key right now ([`keys_are_slow`]), and texts wait for the same
    /// helper. Only `doctor` looks, and only when some came in late or were handed over.
    pub keys_slow: bool,
}

/// The late texts another machine timed too, and the slowest of them here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownElsewhere {
    pub count: u64,
    pub wait_here_ms: u64,
    pub wait_there_ms: u64,
    pub machine: String,
}

impl ArrivedTexts {
    /// Says how many came in late and by how much, and how many another Mac handed over; `None`
    /// when none did either.
    pub fn late_text(&self, now_ms: u64, thresholds: &SelfHealingThresholds) -> Option<String> {
        let handed = (self.handed_over > 0).then(|| {
            format!(
                "Another Mac handed over {} in the last {} that hadn't come here",
                match self.handed_over {
                    1 => "1 iMessage".into(),
                    n => format!("{n} iMessages"),
                },
                age_text(thresholds.recent_failure_window_ms)
            )
        });
        let late = self.came_late(now_ms, thresholds);
        let said: Vec<_> = late.into_iter().chain(handed).collect();
        (!said.is_empty()).then(|| said.join(". "))
    }

    fn came_late(&self, now_ms: u64, thresholds: &SelfHealingThresholds) -> Option<String> {
        let (longest, last) = (self.longest_wait_ms?, self.last_late_ms?);
        let elsewhere = self.elsewhere.as_ref().map(|e| {
            format!(
                ". Another Mac timed {} of those {} too: the slowest took {} to get here and {} to show up on {}",
                e.count,
                self.late,
                age_text(e.wait_here_ms),
                age_text(e.wait_there_ms),
                e.machine
            )
        });
        Some(format!(
            "{} of {} iMessages in the last {} came in more than {} after they were sent: the longest took {}, and the latest late one came in {} ago. Only texts that have arrived are counted, so one still stuck on its way doesn't show{}",
            self.late,
            self.total,
            age_text(thresholds.recent_failure_window_ms),
            age_text(thresholds.late_text_after_ms),
            age_text(longest),
            age_text(now_ms.saturating_sub(last)),
            elsewhere.unwrap_or_default()
        ))
    }
}

/// What `state/ouro.db` says about work that did not finish.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeCounters {
    pub state_db: StateDb,
    pub turns: TurnCounters,
    /// The daemon runs but didn't say what its turns are doing, so one in `turns.stuck` may still
    /// be working.
    pub turns_unasked: bool,
    pub failed_turns: FailedTurns,
    pub refused_turns: u64,
    pub sends: SendCounters,
    pub texts: ArrivedTexts,
    pub imessage_week: Option<TextWeek>,
    /// Active habits at or past the failure-streak threshold, longest streak first.
    pub failing_habits: Vec<HabitStreak>,
    /// Why the database could not be read, when `state_db` is `Unreadable`.
    pub error: Option<String>,
    /// Sections not measured before a query failed; earlier sections remain usable.
    pub unread: Vec<&'static str>,
}

const RUNTIME_PARTS: &[&str] = &[
    "incomplete_turns",
    "failed_turns",
    "refused_turns",
    "late_imessages",
    "imessage_week",
    "late_imessages.shown_elsewhere",
    "unresolved_outbound_sends",
    "repeated_habit_failures",
];

impl RuntimeCounters {
    fn mark_read(&mut self, part: &str) {
        self.unread.retain(|name| *name != part);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextWeek {
    pub total: u64,
    pub late: u64,
    pub handed_over: u64,
}

/// Reads the runtime counters from `db_path` through a read-only connection. A missing database
/// reads as all zeros; a table this engine has not created yet counts as empty. `live` is the
/// daemon's status, which says what each chat's turn is doing now.
pub fn read_runtime_counters(
    db_path: &Path,
    live: Option<&Value>,
    now_ms: u64,
    thresholds: &SelfHealingThresholds,
) -> RuntimeCounters {
    if !db_path.is_file() {
        return RuntimeCounters::default();
    }
    let mut out = RuntimeCounters {
        state_db: StateDb::Present,
        turns_unasked: live.is_some_and(|live| !live["active_turns"].is_array()),
        unread: RUNTIME_PARTS.to_vec(),
        ..RuntimeCounters::default()
    };
    if let Err(error) = read_counters(db_path, live, now_ms, thresholds, &mut out) {
        out.state_db = StateDb::Unreadable;
        out.error = Some(error.to_string());
    }
    out
}

fn read_counters(
    db: &Path,
    live: Option<&Value>,
    now_ms: u64,
    thresholds: &SelfHealingThresholds,
    out: &mut RuntimeCounters,
) -> ouro_arc::Result<()> {
    let tables = run_query(
        db,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN \
         ('turn_attempts', 'inbound_journal', 'side_effect_journal', 'habits', 'habit_receipts', 'arc_records')",
    )?;
    let has = |table: &str| {
        tables
            .iter()
            .any(|row| row.get("name").and_then(Value::as_str) == Some(table))
    };
    if has("turn_attempts") && has("inbound_journal") {
        let cutoff = now_ms.saturating_sub(thresholds.stuck_turn_after_ms);
        if let Some(row) = run_query(
            db,
            &turn_counts_sql(cutoff, &moving_chats(live, thresholds)),
        )?
        .first()
        {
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
    out.mark_read("incomplete_turns");

    if has("turn_attempts") {
        let since = now_ms.saturating_sub(thresholds.recent_failure_window_ms);
        out.failed_turns = read_failed_turns(db, since)?;
        out.mark_read("failed_turns");
        let rows = run_query(
            db,
            &format!(
                "SELECT count(*) AS total FROM turn_attempts t JOIN control_flags f \
             ON f.name = 'turn-refused:' || t.inbound_key AND f.value = 1 \
             WHERE f.changed_at_ms >= {since} AND t.inbound_key NOT LIKE 'scheduled:refusal-%' \
             AND NOT EXISTS (SELECT 1 FROM control_flags member WHERE member.name = 'refusal-member:' || t.inbound_key)"
            ),
        )?;
        out.refused_turns = rows.first().map_or(0, |r| count(r, "total"));
    }
    out.mark_read("failed_turns");
    out.mark_read("refused_turns");

    if has("inbound_journal") {
        let since = now_ms.saturating_sub(thresholds.recent_failure_window_ms);
        let sql = arrived_texts_sql(since, now_ms, thresholds.late_text_after_ms);
        if let Some(row) = run_query(db, &sql)?.first() {
            out.texts = ArrivedTexts {
                total: count(row, "total"),
                late: count(row, "late"),
                longest_wait_ms: millis(row, "longest_wait_ms"),
                last_late_ms: millis(row, "last_late_ms"),
                handed_over: count(row, "handed_over"),
                ..ArrivedTexts::default()
            };
            out.imessage_week = Some(TextWeek {
                total: count(row, "week_total"),
                late: count(row, "week_late"),
                handed_over: count(row, "week_handed_over"),
            });
        }
        out.mark_read("late_imessages");
        out.mark_read("imessage_week");
        if out.texts.late > 0 && has("arc_records") {
            let sql = shown_elsewhere_sql(since, now_ms, thresholds.late_text_after_ms);
            out.texts.elsewhere = run_query(db, &sql)?.first().and_then(|row| {
                Some(ShownElsewhere {
                    count: count(row, "timed"),
                    wait_here_ms: millis(row, "wait_here_ms")?,
                    wait_there_ms: millis(row, "wait_there_ms")?,
                    machine: row.get("machine")?.as_str()?.to_string(),
                })
            });
        }
    }
    out.mark_read("late_imessages");
    out.mark_read("imessage_week");
    out.mark_read("late_imessages.shown_elsewhere");

    if has("side_effect_journal") {
        let cutoff = now_ms.saturating_sub(thresholds.stuck_send_after_ms);
        if let Some(row) = run_query(
            db,
            &send_counts_sql(
                cutoff,
                now_ms.saturating_sub(thresholds.recent_failure_window_ms),
            ),
        )?
        .first()
        {
            out.sends = SendCounters {
                unresolved: count(row, "unresolved"),
                stuck: count(row, "stuck"),
                oldest_attempted_ms: millis(row, "oldest_ms"),
                unconfirmed: count(row, "unconfirmed"),
            };
        }
    }

    out.mark_read("unresolved_outbound_sends");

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
    out.mark_read("repeated_habit_failures");
    Ok(())
}

/// The chats, each `[transport, conversation_id]`, whose running turn has made progress within the
/// stuck-turn threshold.
fn moving_chats(live: Option<&Value>, thresholds: &SelfHealingThresholds) -> Value {
    live.and_then(|live| live["active_turns"].as_array())
        .into_iter()
        .flatten()
        .filter(|turn| {
            (turn["still_ms"].as_u64()).is_some_and(|still| still < thresholds.stuck_turn_after_ms)
        })
        .map(|turn| json!([turn["transport"], turn["conversation_id"]]))
        .collect()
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
/// ones a sense's reconnect replays. Those in a chat whose turn is `moving` are not stuck: that
/// turn has them, or takes them next.
fn turn_counts_sql(stuck_cutoff_ms: u64, moving: &Value) -> String {
    let moving = moving.to_string().replace('\'', "''");
    format!(
        "WITH unsettled AS ( \
           SELECT t.status AS status, \
                  COALESCE(i.received_at_ms, t.last_started_ms) AS since_ms, \
                  json_extract(i.payload, '$.sense_id') IS NOT NULL AS from_sense, \
                  EXISTS (SELECT 1 FROM json_each('{moving}') m \
                    WHERE json_extract(m.value, '$[0]') = json_extract(i.payload, '$.params.transport') \
                    AND json_extract(m.value, '$[1]') = json_extract(i.payload, '$.params.conversation_id')) \
                    AS moving \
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
           COALESCE(SUM(CASE WHEN status <> 'abandoned' AND from_sense AND NOT moving \
             AND since_ms <= {stuck_cutoff_ms} THEN 1 ELSE 0 END), 0) AS stuck, \
           MIN(CASE WHEN status <> 'abandoned' AND from_sense AND NOT moving THEN since_ms END) \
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
        match read_failed_turns(db, now_ms.saturating_sub(window_ms)) {
            Ok(failed) => failed,
            Err(error) => return json!({"error": error.to_string(), "window_ms": window_ms}),
        }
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

/// The latest turns whose latest attempt failed since `cutoff_ms` and that nothing answered, each
/// row carrying how many there are in all.
fn failed_turns_sql(cutoff_ms: u64) -> String {
    let answered = ouro_arc::answered_sql("inbound_key");
    format!(
        "SELECT inbound_key, status, attempts, last_started_ms, last_error, \
           COUNT(*) OVER () AS total \
         FROM turn_attempts \
         WHERE last_error IS NOT NULL AND last_error <> '{STOPPED_ON_REQUEST}' \
           AND NOT EXISTS (SELECT 1 FROM control_flags WHERE name = 'turn-refused:' || inbound_key AND value = 1) \
           AND last_started_ms >= {cutoff_ms} AND NOT {answered} \
         ORDER BY last_started_ms DESC, inbound_key ASC LIMIT {MAX_NAMED_FAILED_TURNS}"
    )
}

/// Only original arrivals. A late file keeps the message's sent time but gets
/// a new key in params, which the host prefixes again for the journal.
const A_TEXT: &str = "transport = 'imessage' \
    AND idempotency_key NOT GLOB 'owed:*' \
    AND COALESCE(json_extract(payload, '$.params.idempotency_key'), '') NOT GLOB 'late-file:*' \
    AND json_type(payload, '$.side_turn') IS NULL \
    AND json_type(payload, '$.params.transport_meta.relay') IS NULL \
    AND json_extract(payload, '$.params.transport_meta.late_transcript') IS NULL \
    AND json_extract(payload, '$.params.transport_meta.edited') IS NOT 1 \
    AND json_extract(payload, '$.params.transport_meta.reaction') IS NULL";

/// How late iMessages received since `since_ms` came in, and how many of them another machine
/// handed over, which say nothing of how late the text itself is.
fn arrived_texts_sql(since_ms: u64, now_ms: u64, late_after_ms: u64) -> String {
    let week = now_ms.saturating_sub(WEEK_MS);
    let start = since_ms.min(week);
    format!(
        "SELECT COUNT(*) FILTER (WHERE received_at_ms >= {since_ms} AND brought_by IS NULL) AS total, \
           COUNT(brought_by) FILTER (WHERE received_at_ms >= {since_ms}) AS handed_over, \
           COUNT(late_ms) FILTER (WHERE received_at_ms >= {since_ms}) AS late, \
           MAX(late_ms) FILTER (WHERE received_at_ms >= {since_ms}) AS longest_wait_ms, \
           MAX(received_at_ms) FILTER (WHERE received_at_ms >= {since_ms} AND late_ms IS NOT NULL) AS last_late_ms, \
           COUNT(*) FILTER (WHERE received_at_ms >= {week} AND brought_by IS NULL) AS week_total, \
           COUNT(brought_by) FILTER (WHERE received_at_ms >= {week}) AS week_handed_over, \
           COUNT(late_ms) FILTER (WHERE received_at_ms >= {week}) AS week_late \
         FROM (SELECT received_at_ms, brought_by, \
             CASE WHEN received_at_ms - sent_at > {late_after_ms} AND brought_by IS NULL \
             THEN received_at_ms - sent_at END AS late_ms \
           FROM (SELECT received_at_ms, json_extract(payload, '$.params.sent_at') AS sent_at, \
               json_extract(payload, '$.params.transport_meta.brought_by') AS brought_by \
             FROM inbound_journal WHERE received_at_ms BETWEEN {start} AND {now_ms} AND {A_TEXT}) \
           WHERE typeof(sent_at) = 'integer' AND sent_at > 0)"
    )
}

/// Of the late iMessages, how many another machine timed too, and the slowest of them here.
fn shown_elsewhere_sql(since_ms: u64, now_ms: u64, late_after_ms: u64) -> String {
    format!(
        "SELECT COUNT(*) OVER () AS timed, received_at_ms - sent_at AS wait_here_ms, \
           MAX(json_extract(s.body, '$.shown_ms') - json_extract(s.body, '$.sent_ms'), 0) \
             AS wait_there_ms, json_extract(s.body, '$.on') AS machine \
         FROM (SELECT received_at_ms, json_extract(payload, '$.params.sent_at') AS sent_at, \
             json_extract(payload, '$.params.transport_meta.message_id') AS message_id \
           FROM inbound_journal WHERE received_at_ms BETWEEN {since_ms} AND {now_ms} AND {A_TEXT} \
             AND json_extract(payload, '$.params.transport_meta.brought_by') IS NULL) \
         JOIN arc_records s ON s.kind = '{KIND_SHOWN_ELSEWHERE}' AND s.id = message_id \
         WHERE typeof(sent_at) = 'integer' AND sent_at > 0 AND received_at_ms - sent_at > {late_after_ms} \
         ORDER BY wait_here_ms DESC LIMIT 1"
    )
}

/// Counts of outbound sends with no receipt: `attempted` ones, and those `unknown` since `day_ago`.
fn send_counts_sql(stuck_cutoff_ms: u64, day_ago: u64) -> String {
    format!(
        "SELECT \
           COALESCE(SUM(CASE WHEN status = 'attempted' AND receipt IS NULL THEN 1 ELSE 0 END), 0) \
             AS unresolved, \
           COALESCE(SUM(CASE WHEN status = 'attempted' AND receipt IS NULL \
             AND attempted_at_ms <= {stuck_cutoff_ms} THEN 1 ELSE 0 END), 0) AS stuck, \
           MIN(CASE WHEN status = 'attempted' AND receipt IS NULL THEN attempted_at_ms END) \
             AS oldest_ms, \
           COALESCE(SUM(CASE WHEN status = 'unknown' AND resolved_at_ms >= {day_ago} THEN 1 ELSE 0 END), 0) AS unconfirmed \
         FROM side_effect_journal j WHERE status IN ('attempted', 'unknown') \
         AND NOT EXISTS (SELECT 1 FROM arc_records WHERE kind = 'busy_peer_sends' AND id = j.digest) \
         AND NOT EXISTS (SELECT 1 FROM control_flags WHERE name = 'refused:' || j.idempotency_key AND value = 1)"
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
pub fn age_text(ms: u64) -> String {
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
    let root = ouro_core::ouro_cli::path_word(bundle_root);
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
    }

    let restart = crate::heart::launchd::restart_command(bundle_root);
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
            if counters.turns_unasked {
                format!(
                    "run `ouro-v2 doctor` again in a few minutes: the daemon didn't say whether these are still working, and a restart now would cut off one that is. Only if it says the same then and the machine isn't busy, run {restart}"
                )
            } else {
                format!(
                    "run {restart}; each sense reconnects on its own, and on reconnect the host replays that sense's incomplete turns (up to 3 attempts) and abandons the rest"
                )
            },
        ));
    }
    if counters.refused_turns > 0 {
        out.push(Diagnostic::new(
            Severity::Info,
            codes::TURN_REFUSED,
            format!(
                "The model refused {} {} in the last {}.",
                counters.refused_turns,
                if counters.refused_turns == 1 {
                    "turn"
                } else {
                    "turns"
                },
                age_text(thresholds.recent_failure_window_ms)
            ),
            RepairActor::AgentRunnable,
            "Check what is still owed to the sender, and see to that a properly different way if there is one. Don't send the same request again, or reword it until a model says yes.",
        ));
    }
    if let Some(latest) = counters.failed_turns.latest.first() {
        let cause = latest
            .error
            .strip_prefix("turn failed: ")
            .unwrap_or(&latest.error);
        let fix = if latest.error.starts_with(STOOD_STILL) {
            "find out why that step hung (the session's history ends with it) and fix that; the agent was told where the turn had got to, so it can finish what still matters. The daemon needs nothing".into()
        } else if cause.starts_with("provider unavailable: malformed stream event")
            || cause.starts_with("provider unavailable: stream ended")
            || cause.starts_with("provider unavailable: stream read failed")
            || cause.starts_with("invalid request or response: malformed stream event")
        {
            "The provider's reply was interrupted. No local change is needed. Check what is still owed and resume unfinished work when the provider recovers. Don't repeat actions that already ran.".into()
        } else {
            format!(
                "fix what the error names (for a model the provider does not offer, `ouro-v2 doctor --bundle {root}` lists the ones it does and `ouro use` picks one). The daemon needs no restart: it reads the change at its next turn. A chat's message stays owed, and the next turn in that chat answers it with its own; don't ask the person to send it again"
            )
        };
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
            fix,
        ));
    }
    if let Some(late) = counters.texts.late_text(now_ms, thresholds) {
        let connection = "its connection to Apple had probably gone dead until something was sent on it. They are here now, so nothing needs repair.";
        out.push(Diagnostic::new(
            Severity::Info,
            codes::IMESSAGE_ARRIVED_LATE,
            late,
            RepairActor::AgentRunnable,
            if counters.texts.keys_slow {
                format!(
                    "This Mac is slow to unlock and send texts right now: macOS hadn't made a throwaway key after {}, and it needs the same helper for every iMessage. That happens when the Mac is very full, and eases when less runs here; ask before you close anything of a person's. If it wasn't this full when these came, {connection}",
                    age_text(KEY_DUE.as_millis() as u64)
                )
            } else {
                format!("Unless this Mac or its agent was off then, or it was too full to unlock them, {connection}")
            },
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
                "run {restart} so each sense reconnects; on reconnect the host resends the sends that are safe to repeat and marks the rest unconfirmed instead of risking a duplicate"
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
            "read a habit's last run with `list_scheduled_tasks` and its `id` (or `arc_query` on `habit_receipts`), fix `habits/<id>.md` or the lane's provider, then check it with `run_habit_now`; set `status: paused` in the habit's frontmatter to stop it until it is fixed",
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
    /// Nothing answered at its address.
    Unreachable,
    /// It answered with these counts.
    Live(T),
}

impl<T> SenseCheck<T> {
    fn to_json(&self, live: impl Fn(&T) -> Value) -> Value {
        match self {
            SenseCheck::Off => Value::Null,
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
    pub unanswered_sends: u32,
    pub unproven_since_ms: Option<u64>,
    pub apple_push: Option<ApplePush>,
}

impl IMessageLive {
    pub fn of(snapshot: &IMessageHealthSnapshot) -> Self {
        Self {
            ok: snapshot.ok,
            rejected_webhooks: snapshot.rejected_webhooks,
            consecutive_send_failures: snapshot.consecutive_send_failures,
            unanswered_sends: snapshot.unanswered_sends,
            unproven_since_ms: snapshot.unproven_since_ms,
            apple_push: snapshot.apple_push,
        }
    }
}

/// A diagnostic code at `Warning` or worse, and who repairs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Breach {
    pub code: String,
    pub actor: RepairActor,
}

/// The runtime self-healing counters, iMessage's live counts and each enabled sense's verdict,
/// with the codes of every finding at `Warning` or worse. Its JSON holds numbers, codes and
/// sense ids only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfHealingScorecard {
    pub checked_at_ms: u64,
    pub thresholds: SelfHealingThresholds,
    pub runtime: RuntimeCounters,
    pub imessage: SenseCheck<IMessageLive>,
    /// Each enabled sense's verdict ([`crate::nerves::sense_checks`]).
    pub senses: Vec<SenseVerdict>,
    /// One entry per code at `Warning` or worse among the diagnostics, in the order raised.
    pub breaches: Vec<Breach>,
}

impl SelfHealingScorecard {
    /// Builds the scorecard; `diagnostics` are the runtime, iMessage and sense findings behind
    /// it, so a counter breaches exactly when its check raised a `Warning`.
    pub fn new(
        checked_at_ms: u64,
        thresholds: SelfHealingThresholds,
        runtime: RuntimeCounters,
        imessage: SenseCheck<IMessageLive>,
        senses: Vec<SenseVerdict>,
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
            senses,
            breaches,
        }
    }

    /// No counter is past its threshold and every sense is answering.
    pub fn healthy(&self) -> bool {
        self.breaches.is_empty() && !self.senses.iter().any(SenseVerdict::unread)
    }

    /// How late iMessages came in, when any did: `ouro-v2 status` prints it.
    pub fn late_texts(&self) -> Option<String> {
        self.runtime
            .texts
            .late_text(self.checked_at_ms, &self.thresholds)
    }

    /// `ok`, or a short phrase per breach: what `ouro-v2 status` prints.
    pub fn summary(&self) -> String {
        if self.healthy() {
            return "ok".into();
        }
        if self.breaches.is_empty() {
            return "sense checks partly read".into();
        }
        self.breaches
            .iter()
            .map(|b| self.breach_phrase(&b.code))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn breach_phrase(&self, code: &str) -> String {
        let imessage = self.imessage.live();
        let senses = || {
            self.senses
                .iter()
                .filter(|v| v.problem.as_ref().is_some_and(|p| p.code == code))
                .map(|v| v.sense.as_str())
                .collect::<Vec<_>>()
                .join(" and ")
        };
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
            codes::RUNTIME_STATE_UNREADABLE => self.runtime.error.as_ref().map_or_else(
                || "state/ouro.db unreadable".into(),
                |why| format!("state/ouro.db unreadable: {why}"),
            ),
            codes::IMESSAGE_WEBHOOK_REJECTED => format!(
                "{} rejected iMessage webhook(s)",
                imessage.map_or(0, |c| c.rejected_webhooks)
            ),
            codes::IMESSAGE_SEND_FAILING => match imessage {
                Some(c) if c.consecutive_send_failures == 0 && c.unanswered_sends > 0 => {
                    format!("{} iMessage send(s) without an answer", c.unanswered_sends)
                }
                _ => format!(
                    "{} failed iMessage send(s) in a row",
                    imessage.map_or(0, |c| c.consecutive_send_failures)
                ),
            },
            codes::IMESSAGE_PUSH_RETRYING => {
                "Apple push connection retrying without incoming data".into()
            }
            sense_codes::DAEMON_NOT_RUNNING => "daemon not running".into(),
            sense_codes::DAEMON_NOT_ANSWERING => "daemon not answering".into(),
            sense_codes::SENSE_PAUSED => format!("{} paused", senses()),
            sense_codes::SENSE_DISCONNECTED => format!("{} not connected", senses()),
            sense_codes::DAEMON_HAS_NO_SENSE_SOCKET => {
                "the daemon has no socket for its senses".into()
            }
            sense_codes::SENSE_REPORTS_ERROR => format!("{} reporting a problem", senses()),
            sense_codes::SENSE_MODEL_REJECTED => {
                format!("{}: the model provider refuses the sign-in", senses())
            }
            sense_codes::SENSE_SENDS_UNCONFIRMED => {
                format!("{} replies without a receipt", senses())
            }
            sense_codes::SENSE_MESSAGE_UNANSWERED => format!("{} message unanswered", senses()),
            sense_codes::SENSE_ANSWERS_SLOW => format!("{} answers slow", senses()),
            other => other.replace('_', " "),
        }
    }

    /// The scorecard as `ouro.self_healing.v1` JSON: every enabled sense under `senses` with its
    /// `ok` and finding `code` (`ok` null and why in `activity_error` when nothing was found but its
    /// messages couldn't be read, and null too when nobody could read whether it is paused), and
    /// sense-imessage's `/health` under `imessage_probe` (`null` when off).
    pub fn to_json(&self) -> Value {
        let age = |since: Option<u64>| since.map(|ms| self.checked_at_ms.saturating_sub(ms));
        let runtime = &self.runtime;
        let imessage = self.imessage.live();
        let mut senses = Map::new();
        for v in &self.senses {
            let mut entry = json!({"ok": v.known_ok(), "code": v.problem.as_ref().map(|p| p.code)});
            if let Some(why) = v.activity.read_error() {
                entry["activity_error"] = json!(why);
            }
            senses.insert(v.sense.clone(), entry);
        }
        let mut result = json!({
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
                "latest_started_ms": runtime.failed_turns.latest.first().and_then(|f| f.started_ms),
                "window_ms": self.thresholds.recent_failure_window_ms,
            },
            "late_imessages": {
                "count": runtime.texts.late,
                "of": runtime.texts.total,
                "longest_wait_ms": runtime.texts.longest_wait_ms,
                "last_age_ms": age(runtime.texts.last_late_ms),
                "handed_over": runtime.texts.handed_over,
                "late_after_ms": self.thresholds.late_text_after_ms,
                "window_ms": self.thresholds.recent_failure_window_ms,
                "shown_elsewhere": runtime.texts.elsewhere.as_ref().map(|e| json!({
                    "count": e.count,
                    "wait_here_ms": e.wait_here_ms,
                    "wait_there_ms": e.wait_there_ms,
                })),
            },
            "imessage_week": runtime.imessage_week.as_ref().map(|week| json!({
                "count": week.late, "of": week.total, "handed_over": week.handed_over,
                "window_ms": WEEK_MS, "late_after_ms": self.thresholds.late_text_after_ms,
            })),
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
            "imessage_probe": self.imessage.to_json(|c| {
                let mut probe = json!({"ok": c.ok, "unanswered_sends": c.unanswered_sends, "unproven_for_ms": age(c.unproven_since_ms)});
                if let Some(push) = c.apple_push {
                    probe["apple_push"] = json!(push);
                }
                probe
            }),
            "breaches": self.breaches.iter().map(|b| b.code.as_str()).collect::<Vec<_>>(),
        });
        if runtime.state_db == StateDb::Unreadable {
            result["error"] = json!(runtime.error);
            let unread = if runtime.unread.is_empty() {
                RUNTIME_PARTS
            } else {
                &runtime.unread
            };
            result["unread"] = json!(unread);
            for name in unread {
                if let Some((parent, field)) = name.split_once('.') {
                    if result[parent].is_object() {
                        result[parent][field] = Value::Null;
                    }
                } else if result.get(*name).is_some() {
                    result[*name] = Value::Null;
                }
            }
        }
        result
    }
}

fn is_finding(d: &Diagnostic) -> bool {
    matches!(d.severity, Severity::Warning | Severity::Error)
}

// ---- doctor and status -------------------------------------------------------------------------

/// One pass of the self-healing checks over a daemon's bundle.
struct SelfHealingRun {
    scorecard: SelfHealingScorecard,
    sense_diagnostics: Vec<Diagnostic>,
    runtime_diagnostics: Vec<Diagnostic>,
}

fn run_self_healing(
    daemon: &Daemon,
    live: Option<&Value>,
    mut imessage: SenseCheck<IMessageLive>,
    mut imessage_diagnostics: Vec<Diagnostic>,
    keys_slow: impl FnOnce() -> bool,
) -> SelfHealingRun {
    let bundle = daemon.bundle();
    let now_ms = daemon.clock().now_ms();
    let thresholds = SelfHealingThresholds::default();
    let senses = check_senses(daemon, live);
    // Its `/health` is on the other machine, so no answer here says nothing.
    let moved = |s: &SenseVerdict| s.sense == "imessage" && s.ok() && s.runs_on.is_some();
    if senses.iter().any(moved) {
        (imessage, imessage_diagnostics) = (SenseCheck::Off, Vec::new());
    }
    let sense_diagnostics: Vec<Diagnostic> =
        senses.iter().filter_map(SenseVerdict::diagnostic).collect();
    let mut runtime =
        read_runtime_counters(&bundle_db_path(bundle.root()), live, now_ms, &thresholds);
    let texts = &mut runtime.texts;
    texts.keys_slow = (texts.late > 0 || texts.handed_over > 0) && keys_slow();
    let runtime_diagnostics = runtime_diagnostics(
        &runtime,
        bundle.root(),
        now_ms,
        &thresholds,
        &daemon.redactor(),
    );
    let mut diagnostics = imessage_diagnostics;
    diagnostics.extend(sense_diagnostics.iter().cloned());
    diagnostics.extend(runtime_diagnostics.iter().cloned());
    let scorecard =
        SelfHealingScorecard::new(now_ms, thresholds, runtime, imessage, senses, &diagnostics);
    SelfHealingRun {
        scorecard,
        sense_diagnostics,
        runtime_diagnostics,
    }
}

/// Adds each enabled sense's verdict (`live` is the running daemon's `GET /v1/status`, `None`
/// when none runs) and the runtime self-healing scorecard to a report from
/// [`Daemon::doctor`], then recomputes its `ok` and `summary`. The iMessage counts are read back
/// from the report's own `imessage_health`, so `sense-imessage` is probed once.
pub fn extend_doctor(daemon: &Daemon, live: Option<&Value>, doctor: &mut Value) {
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
    let run = run_self_healing(daemon, live, imessage, imessage_diagnostics, keys_are_slow);
    merge_into_doctor(doctor, &run);
}

/// The self-healing scorecard with the senses checked now: what `ouro-v2 status` shows.
pub fn self_healing_scorecard(daemon: &Daemon, live: Option<&Value>) -> SelfHealingScorecard {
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
    run_self_healing(daemon, live, imessage, imessage_diagnostics, || false).scorecard
}

/// Whether macOS is slow to make and use a key in the Secure Enclave, which is kept nowhere. Every
/// iMessage waits for the same helper, `ctkd`, to be unlocked and to leave, and macOS runs it at its
/// lowest priority whatever is asked of it. A Mac that can't make one at all says nothing.
#[cfg(target_os = "macos")]
fn keys_are_slow() -> bool {
    outlasts(KEY_DUE, || drop(use_a_throwaway_key()))
}

#[cfg(not(target_os = "macos"))]
fn keys_are_slow() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn use_a_throwaway_key() -> Result<Vec<u8>, core_foundation::error::CFError> {
    use security_framework::key::{Algorithm, GenerateKeyOptions, KeyType, SecKey, Token};
    let mut kind = GenerateKeyOptions::default();
    kind.set_key_type(KeyType::ec_sec_prime_random())
        .set_size_in_bits(256)
        .set_token(Token::SecureEnclave);
    SecKey::new(&kind)?.create_signature(Algorithm::ECDSASignatureMessageX962SHA256, b"ouro")
}

/// Whether `work` is still going after `limit`. It is left to finish by itself then.
#[cfg(any(test, target_os = "macos"))]
fn outlasts(limit: Duration, work: impl FnOnce() + Send + 'static) -> bool {
    use std::sync::mpsc::{RecvTimeoutError, channel};
    let (done, wait) = channel();
    let started = std::thread::Builder::new().spawn(move || {
        work();
        let _ = done.send(());
    });
    started.is_ok() && wait.recv_timeout(limit) == Err(RecvTimeoutError::Timeout)
}

fn merge_into_doctor(doctor: &mut Value, run: &SelfHealingRun) {
    let Some(obj) = doctor.as_object_mut() else {
        return;
    };
    let senses = &run.scorecard.senses;
    let mut checks = vec![json!({
        "check": "senses_answering",
        "ok": senses.iter().all(|sense| sense.known_ok() == Some(true)),
    })];
    obj.insert(
        "senses".into(),
        Value::Array(senses.iter().map(SenseVerdict::to_json).collect()),
    );
    checks.push(json!({
        "check": "runtime_self_healing",
        "ok": !run.runtime_diagnostics.iter().any(is_finding),
    }));
    let diagnostics = run
        .sense_diagnostics
        .iter()
        .chain(&run.runtime_diagnostics)
        .map(|d| json!(d))
        .collect();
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
    fn a_responsive_bluebubbles_does_not_hide_a_retrying_push_connection() {
        for state in [
            "quiet",
            "connecting",
            "unavailable",
            "retrying",
            "receiving",
        ] {
            let body = json!({
                "ok": true, "consecutive_send_failures": 0, "rejected_webhooks": 0,
                "last_inbound_ms": 2_000, "apple_push": state
            });
            let (url, handle) = spawn_mock_health_server(200, "OK", body.to_string());
            let snap = probe_imessage_health(&url, Duration::from_secs(2)).unwrap();
            handle.join().unwrap();
            let report = build_report(url, snap, &SecretRedactor::new());
            if state == "retrying" {
                assert_eq!(report.diagnostics.len(), 1);
                assert_eq!(report.diagnostics[0].code, "imessage_push_retrying");
                assert_eq!(report.diagnostics[0].severity, Severity::Warning);
            } else {
                assert!(report.diagnostics.is_empty(), "{state}");
            }
            assert_eq!(report.to_json()["apple_push"], state);
        }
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
    fn unanswered_sends_ask_for_a_look_in_the_chat_and_one_alone_warns_of_nothing() {
        let snapshot = |ok: bool, unanswered: u32| -> IMessageHealthSnapshot {
            serde_json::from_value(json!({"ok": ok, "unanswered_sends": unanswered})).unwrap()
        };
        assert!(diagnostics_from_imessage_health(&snapshot(true, 1)).is_empty());
        let found = diagnostics_from_imessage_health(&snapshot(false, 2));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].code, codes::IMESSAGE_SEND_FAILING);
        let said = format!("{:?}", found[0]);
        assert!(said.contains("look in the chat"), "{said}");
        assert!(
            !said.contains("password") && !said.contains("webhook"),
            "{said}"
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

    const NOW: u64 = 10_000_000_000;
    const MIN: u64 = 60_000;
    const PLANTED: &str = "PLANTED-PRIVATE-TEXT";
    const TURN_ERROR: &str = "HTTP 400: The requested model is not supported.";

    #[test]
    fn doctor_points_to_the_provider_for_interrupted_streams_including_old_failures() {
        for error in [
            "turn failed: invalid request or response: malformed stream event: expected value at line 1 column 2",
            "turn failed: provider unavailable: malformed stream event (text, 15 bytes); gave up after 2 tries over 1 s",
            "provider unavailable: stream ended before message_stop",
            "provider unavailable: stream ended mid-event",
            "turn failed: provider unavailable: stream read failed: connection reset",
        ] {
            let counters = RuntimeCounters {
                failed_turns: FailedTurns {
                    count: 1,
                    latest: vec![TurnFailure {
                        inbound_key: "test".into(),
                        status: "abandoned".into(),
                        attempts: 1,
                        started_ms: Some(NOW),
                        error: error.into(),
                    }],
                },
                ..RuntimeCounters::default()
            };
            let diagnostics = runtime_diagnostics(
                &counters,
                Path::new("test.ouro"),
                NOW,
                &SelfHealingThresholds::default(),
                &SecretRedactor::new(),
            );
            let repair = &diagnostics[0].repair;
            assert!(
                repair.contains("provider") && repair.contains("owed"),
                "{repair}"
            );
            assert!(!repair.contains("fix what") && !repair.contains("ouro use"));
        }
    }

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
        // Two that failed and were answered all the same: by a recovery turn, and by a reply of
        // their own that landed.
        for key in ["a2a:a2a:recovered", "a2a:a2a:landed"] {
            sense_turn(&arc, key, NOW - 30 * MIN);
            arc.begin_turn(key, 3, NOW - 30 * MIN).unwrap();
            arc.note_turn_error(key, TURN_ERROR).unwrap();
            arc.complete_turn(key).unwrap();
        }
        arc.settle_owed("a2a:a2a:recovered", NOW - 20 * MIN)
            .unwrap();
        send(&arc, "out:a2a:a2a:landed:1", true, NOW - 20 * MIN);
        arc.record_receipt("out:a2a:a2a:landed:1", &json!({"id": "m"}), NOW - 19 * MIN)
            .unwrap();
        sense_turn(&arc, "imessage:imessage:done", NOW - 120 * MIN);
        arc.begin_turn("imessage:imessage:done", 3, NOW - 120 * MIN)
            .unwrap();
        arc.complete_turn("imessage:imessage:done").unwrap();

        // Sends: one left unconfirmed days ago, one parked by recovery just now, then a stuck one, a fresh one, and one
        // that got its receipt.
        send(&arc, "out:old:1", false, NOW - 3000 * MIN);
        arc.recover_side_effects(NOW - 2999 * MIN).unwrap();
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
    fn messages_a_moving_turn_has_taken_in_are_not_stuck_and_those_behind_a_still_one_are() {
        let dir = tempfile::tempdir().unwrap();
        let db = bundle_db_path(dir.path());
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let arc = ouro_arc::ArcStore::open(&db).unwrap();
        // One turn running for 22 minutes, and two messages that joined it: they stay pending
        // with no attempt until it ends.
        for (key, chat, ago) in [
            ("imessage:imessage:a1", "any;-;o'neil", 22),
            ("imessage:imessage:a2", "any;-;o'neil", 20),
            ("imessage:imessage:a3", "any;-;o'neil", 18),
            ("imessage:imessage:b1", "any;-;other", 16),
        ] {
            let payload = json!({"sense_id": "imessage",
                "params": {"transport": "imessage", "conversation_id": chat}});
            arc.record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "imessage",
                    idempotency_key: key,
                    payload: &payload,
                },
                NOW - ago * MIN,
            )
            .unwrap();
        }
        arc.begin_turn("imessage:imessage:a1", 3, NOW - 22 * MIN)
            .unwrap();
        let thresholds = SelfHealingThresholds::default();
        let read = |still_ms: Value| {
            let live = json!({"active_turns": [{"transport": "imessage",
                "conversation_id": "any;-;o'neil", "still_ms": still_ms}]});
            let turns = read_runtime_counters(&db, Some(&live), NOW, &thresholds).turns;
            (turns.stuck, turns.oldest_sense_received_ms)
        };
        // Only the other chat's message, which no turn has, is stuck.
        assert_eq!(read(json!(5_000)), (1, Some(NOW - 16 * MIN)));
        // A turn that has stood still that long is stuck, and what it took in with it.
        assert_eq!(read(json!(15 * MIN)), (4, Some(NOW - 22 * MIN)));
        // So is everything when the daemon can't say.
        assert_eq!(read(Value::Null).0, 4);
        let fix = |live: Option<&Value>| {
            let counters = read_runtime_counters(&db, live, NOW, &thresholds);
            assert_eq!(counters.turns.stuck, 4);
            let redactor = SecretRedactor::new();
            runtime_diagnostics(&counters, dir.path(), NOW, &thresholds, &redactor)
                .remove(0)
                .repair
        };
        let restart = crate::heart::launchd::restart_command(dir.path());
        assert!(fix(None).starts_with(&format!("run {restart}")));
        // One that runs but was too slow to say may still be working on them.
        for slow in [
            json!({"senses": {"daemon_silent": true}}),
            json!({"engine": {}, "senses": {"senses": []}}),
        ] {
            let fix = fix(Some(&slow));
            let (look, then) = fix.split_once("Only if").expect("a second step");
            assert!(look.contains("again in a few minutes"), "{fix}");
            assert!(!look.contains(&restart) && then.contains(&restart), "{fix}");
        }
    }

    #[test]
    fn work_that_outlasts_its_limit_is_not_waited_for() {
        let (finish, told) = std::sync::mpsc::channel::<()>();
        // Were it waited for, this would never return: only the line after it lets the work end.
        assert!(outlasts(Duration::from_millis(50), move || {
            let _ = told.recv();
        }));
        drop(finish);
        assert!(!outlasts(Duration::from_secs(120), || ()));
    }

    /// A hosted Mac may have no Secure Enclave to make it in, so only a malformed request fails.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_throwaway_key_is_one_macos_understands() {
        match use_a_throwaway_key() {
            Ok(signature) => assert!(!signature.is_empty()),
            // errSecParam
            Err(why) => assert_ne!(why.code(), -50, "{why}"),
        }
    }

    #[test]
    fn late_imessages_are_counted_with_how_late_they_came() {
        let dir = tempfile::tempdir().unwrap();
        write_bundle(dir.path(), json!({"cli": {"enabled": true}}));
        let daemon = Daemon::open(dir.path())
            .unwrap()
            .with_clock(std::sync::Arc::new(ouro_core::ManualClock::new(NOW)));
        let arc = daemon.arc_store().unwrap();
        let text = |key: &str, transport: &str, ago: u64, waited: u64, edited: bool| {
            let mut params =
                json!({"sent_at": NOW - ago - waited, "transport_meta": {"message_id": key}});
            if edited {
                params["transport_meta"]["edited"] = json!(true);
            }
            arc.record_inbound(
                &ouro_arc::InboundEvent {
                    transport,
                    idempotency_key: key,
                    payload: &json!({"params": params}),
                },
                NOW - ago,
            )
            .unwrap();
        };
        text("prompt", "imessage", 5 * MIN, 2_000, false);
        text("a minute", "imessage", 5 * MIN, MIN, false);
        let on_time = self_healing_scorecard(&daemon, None);
        assert_eq!(on_time.runtime.texts.total, 2);
        assert_eq!(on_time.late_texts(), None);
        run_self_healing(&daemon, None, SenseCheck::Off, Vec::new(), || {
            panic!("nothing came in late, so there is nothing to explain")
        });

        text("late", "imessage", 3 * 60 * MIN, 11 * MIN, false);
        text("later", "imessage", 20 * MIN, 3 * MIN, false);
        text("an edit", "imessage", MIN, 90 * MIN, true);
        text("two days ago", "imessage", 48 * 60 * MIN, 30 * MIN, false);
        text("mail", "mail", MIN, 45 * MIN, false);
        let mut doctor = daemon.doctor();
        extend_doctor(&daemon, None, &mut doctor);
        assert_eq!(
            doctor["self_healing"]["late_imessages"],
            json!({"count": 2, "of": 4, "longest_wait_ms": 11 * MIN, "last_age_ms": 20 * MIN,
                "handed_over": 0, "late_after_ms": MIN, "window_ms": 24 * 60 * MIN, "shown_elsewhere": null})
        );
        let found = doctor["diagnostics"].as_array().unwrap().iter();
        let found: Vec<&Value> = found
            .filter(|d| d["code"] == codes::IMESSAGE_ARRIVED_LATE)
            .collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["severity"], "info", "it wakes no one");
        let says = "2 of 4 iMessages in the last 24 h came in more than 60 s after they were sent: the longest took 11 min, and the latest late one came in 20 min ago. Only texts that have arrived are counted, so one still stuck on its way doesn't show";
        assert_eq!(found[0]["message"], says);
        let scorecard = self_healing_scorecard(&daemon, None);
        assert_eq!(scorecard.late_texts().as_deref(), Some(says));
        assert!(scorecard.healthy());

        let blames = |full: bool| {
            let run = run_self_healing(&daemon, None, SenseCheck::Off, Vec::new(), || full);
            let mut found = run.runtime_diagnostics.into_iter();
            let found = found.find(|d| d.code == codes::IMESSAGE_ARRIVED_LATE);
            let found = found.unwrap();
            assert_eq!(found.message, says);
            found.repair
        };
        assert!(blames(true).starts_with("This Mac is slow to unlock and send texts right now"));
        assert!(blames(false).contains("or it was too full to unlock them, its connection"));

        // A tapback, as the iMessage sense records it, changes none of it, here or below.
        let reaction = json!({"name": "love", "target": {"message_id": "prompt"}});
        let params = json!({"sent_at": NOW - 24 * MIN, "transport_meta":
            {"message_id": "a tapback", "reaction": reaction}});
        let event = ouro_arc::InboundEvent {
            transport: "imessage",
            idempotency_key: "bb:reaction:a tapback",
            payload: &json!({"params": params}),
        };
        arc.record_inbound(&event, NOW - MIN).unwrap();
        assert_eq!(
            self_healing_scorecard(&daemon, None)
                .late_texts()
                .as_deref(),
            Some(says)
        );

        // Another Mac timed some of them too: the prompt one there is no news.
        for (id, sent, waited) in [
            ("prompt", 5 * MIN + 2_000, 1_000),
            ("late", 191 * MIN, 2_000),
            ("later", 23 * MIN, 3 * MIN),
            ("a tapback", 24 * MIN, 1_000),
        ] {
            let sent_ms = NOW - sent;
            let body = json!({"sent_ms": sent_ms, "shown_ms": sent_ms + waited, "on": "studio"});
            arc.put_record(KIND_SHOWN_ELSEWHERE, id, &body).unwrap();
        }
        let scorecard = self_healing_scorecard(&daemon, None);
        assert_eq!(
            scorecard.late_texts(),
            Some(format!(
                "{says}. Another Mac timed 2 of those 2 too: the slowest took 11 min to get here and 2 s to show up on studio"
            ))
        );
        assert_eq!(
            scorecard.to_json()["late_imessages"]["shown_elsewhere"],
            json!({"count": 2, "wait_here_ms": 11 * MIN, "wait_there_ms": 2_000})
        );
    }

    #[test]
    fn a_week_counts_local_arrivals_once_even_when_today_had_no_delays() {
        let dir = tempfile::tempdir().unwrap();
        write_bundle(dir.path(), json!({"cli": {"enabled": true}}));
        let daemon = Daemon::open(dir.path())
            .unwrap()
            .with_clock(std::sync::Arc::new(ouro_core::ManualClock::new(NOW)));
        let week = 7 * 24 * 60 * MIN;
        let arc = daemon.arc_store().unwrap();
        for (key, at, wait, meta) in [
            ("outside", NOW - week - 1, 2 * MIN, json!({})),
            ("caught up", NOW - week, MIN + 1, json!({})),
            ("at limit", NOW, MIN, json!({})),
            ("future arrival", NOW + 1, 2 * MIN, json!({})),
            (
                "handover",
                NOW - MIN,
                2 * MIN,
                json!({"brought_by":"studio"}),
            ),
            ("edit", NOW, 2 * MIN, json!({"edited":true})),
            ("tapback", NOW, 2 * MIN, json!({"reaction":{"name":"love"}})),
            ("relay", NOW, 2 * MIN, json!({"relay":{"from":"cli"}})),
            ("heard:audio", NOW, 2 * MIN, json!({"late_transcript":true})),
        ] {
            let event = ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: key,
                payload: &json!({"params":{"sent_at":at-wait, "transport_meta":meta}}),
            };
            arc.record_inbound(&event, at).unwrap();
            arc.record_inbound(&event, at).unwrap();
            if key == "caught up" {
                let mut file = event.payload.clone();
                file["params"]["idempotency_key"] = json!("late-file:caught up:photo");
                arc.record_inbound(
                    &ouro_arc::InboundEvent {
                        transport: "imessage",
                        idempotency_key: "imessage:imessage:late-file:caught up:photo",
                        payload: &file,
                    },
                    NOW,
                )
                .unwrap();
                let mut payload = event.payload.clone();
                for replay in ["owed:build:caught up", "back:caught up"] {
                    if replay.starts_with("back:") {
                        payload["side_turn"] = json!("side:original");
                    }
                    arc.record_inbound(
                        &ouro_arc::InboundEvent {
                            transport: "imessage",
                            idempotency_key: replay,
                            payload: &payload,
                        },
                        NOW,
                    )
                    .unwrap();
                }
            }
        }
        let mut doctor = daemon.doctor();
        extend_doctor(&daemon, None, &mut doctor);
        let expected =
            json!({"count":1, "of":2, "handed_over":1, "window_ms":week, "late_after_ms":MIN});
        assert_eq!(doctor["self_healing"]["imessage_week"], expected);
        let status = self_healing_scorecard(&daemon, None).to_json();
        assert_eq!(status["imessage_week"], expected);
        assert_eq!(status["late_imessages"]["count"], 0);
        assert_eq!(status["late_imessages"]["of"], 1);
    }

    #[test]
    fn imessages_another_mac_handed_over_are_counted_apart_from_the_late_ones() {
        let dir = tempfile::tempdir().unwrap();
        write_bundle(dir.path(), json!({"cli": {"enabled": true}}));
        let daemon = Daemon::open(dir.path())
            .unwrap()
            .with_clock(std::sync::Arc::new(ouro_core::ManualClock::new(NOW)));
        let arc = daemon.arc_store().unwrap();
        let text = |key: &str, waited: u64, meta: Value| {
            let params = json!({"sent_at": NOW - waited, "transport_meta": meta});
            let event = ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: key,
                payload: &json!({"params": params}),
            };
            arc.record_inbound(&event, NOW).unwrap();
        };
        text("came", 1_000, json!({}));
        text("one", 2 * MIN, json!({"brought_by": "studio"}));
        let card = self_healing_scorecard(&daemon, None);
        let texts = &card.runtime.texts;
        assert_eq!((texts.total, texts.late, texts.handed_over), (1, 0, 1));
        let run = run_self_healing(&daemon, None, SenseCheck::Off, Vec::new(), || true);
        assert!(
            run.scorecard.runtime.texts.keys_slow,
            "the keys are timed for these too"
        );
        let says = "Another Mac handed over 1 iMessage in the last 24 h that hadn't come here";
        assert_eq!(card.late_texts().as_deref(), Some(says));

        text("two", 20_000, json!({"brought_by": "studio"}));
        text("late", 3 * MIN, json!({}));
        let reaction = json!({"name": "love", "target": {"message_id": "came"}});
        let brought = json!({"brought_by": "studio", "reaction": reaction});
        text("a tapback", 9 * MIN, brought);
        let says = self_healing_scorecard(&daemon, None).late_texts().unwrap();
        assert!(
            says.starts_with("1 of 2 iMessages in the last 24 h"),
            "{says}"
        );
        assert!(
            says.contains(". Another Mac handed over 2 iMessages"),
            "{says}"
        );
    }

    #[test]
    fn a_missing_store_reads_as_zero() {
        let dir = tempfile::tempdir().unwrap();
        let counters = read_runtime_counters(
            &bundle_db_path(dir.path()),
            None,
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
        let counters = read_runtime_counters(&db, None, NOW, &thresholds);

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
            diagnostics[1].repair.contains("ouro-v2 doctor --bundle")
                && !diagnostics[1].repair.contains("ouro-v2 restart"),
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
            diagnostics[0].repair.contains("ouro-v2 restart --agent"),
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
        let counters = read_runtime_counters(&db, None, NOW, &thresholds);
        let mut diagnostics = runtime_diagnostics(
            &counters,
            dir.path(),
            NOW,
            &thresholds,
            &SecretRedactor::new(),
        );
        let teams = SenseVerdict {
            sense: "teams".into(),
            says: "could not connect to 127.0.0.1".into(),
            problem: Some(crate::nerves::sense_checks::Problem {
                code: sense_codes::SENSE_DISCONNECTED,
                fix: "start it".into(),
                actor: RepairActor::AgentRunnable,
            }),
            activity: Default::default(),
            runs_on: None,
            may_run_elsewhere: false,
            unknown: false,
            pause_unread: false,
        };
        diagnostics.extend(teams.diagnostic());
        // The same code twice is one breach.
        diagnostics.push(diagnostics[0].clone());
        let imessage = SenseCheck::Live(IMessageLive {
            ok: true,
            rejected_webhooks: 0,
            consecutive_send_failures: 0,
            unanswered_sends: 0,
            unproven_since_ms: Some(NOW - 5 * MIN),
            apple_push: None,
        });
        let scorecard = SelfHealingScorecard::new(
            NOW,
            thresholds,
            counters,
            imessage,
            vec![teams],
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
                sense_codes::SENSE_DISCONNECTED
            ]
        );
        assert_eq!(
            scorecard.summary(),
            "2 stuck sense turn(s), 1 turn(s) failed recently, 1 send(s) without a receipt, 1 habit(s) failing repeatedly, teams not connected"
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
            v["imessage_probe"],
            json!({"probed": true, "reachable": true, "ok": true, "unanswered_sends": 0, "unproven_for_ms": 5 * MIN})
        );
        assert_eq!(
            v["senses"]["teams"],
            json!({"ok": false, "code": sense_codes::SENSE_DISCONNECTED})
        );
        assert_eq!(v["breaches"][4], sense_codes::SENSE_DISCONNECTED);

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
    fn a_later_runtime_query_failure_keeps_measured_turns_and_their_finding() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
        let thresholds = SelfHealingThresholds::default();
        for key in ["synthetic-one", "synthetic-two", "synthetic-three"] {
            sense_turn(&arc, key, NOW - thresholds.stuck_turn_after_ms - 1);
        }
        let writer = rusqlite::Connection::open(bundle_db_path(dir.path())).unwrap();
        writer.execute_batch("DROP TABLE side_effect_journal; CREATE TABLE side_effect_journal(incompatible INTEGER);").unwrap();
        let counters = read_runtime_counters(&bundle_db_path(dir.path()), None, NOW, &thresholds);
        assert_eq!(counters.state_db, StateDb::Unreadable);
        assert_eq!(counters.turns.incomplete, 3);
        assert_eq!(counters.turns.stuck, 3);
        assert!(counters.unread.contains(&"failed_turns"));
        let diagnostics = runtime_diagnostics(
            &counters,
            dir.path(),
            NOW,
            &thresholds,
            &SecretRedactor::new(),
        );
        assert!(diagnostics.iter().any(|d| d.code == codes::TURN_STUCK));
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == codes::RUNTIME_STATE_UNREADABLE)
        );
        let scorecard = SelfHealingScorecard::new(
            NOW,
            thresholds,
            counters,
            SenseCheck::Off,
            Vec::new(),
            &diagnostics,
        );
        let data = scorecard.to_json();
        assert_eq!(data["incomplete_turns"]["count"], 3);
        assert!(data["failed_turns"].is_null());
        assert!(
            data["unread"]
                .as_array()
                .unwrap()
                .contains(&json!("failed_turns"))
        );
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
        let counters = read_runtime_counters(&db, None, NOW, &thresholds);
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
            Vec::new(),
            &diagnostics,
        );
        assert_eq!(
            scorecard.summary(),
            "state/ouro.db unreadable: sqlite: file is not a database"
        );
        assert_eq!(scorecard.to_json()["state_db"], "unreadable");
        assert_eq!(
            scorecard.to_json()["error"],
            "sqlite: file is not a database"
        );
        assert_eq!(scorecard.to_json()["incomplete_turns"], Value::Null);
        assert_eq!(scorecard.to_json()["senses"]["imessage"], Value::Null);
        assert_eq!(scorecard.to_json()["rejected_webhooks"], Value::Null);
    }

    #[test]
    fn a_store_without_the_journal_tables_counts_them_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.db");
        // An empty database file: valid SQLite, no tables yet.
        std::fs::write(&db, b"").unwrap();
        let counters = read_runtime_counters(&db, None, NOW, &SelfHealingThresholds::default());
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

    #[test]
    fn a_refusal_is_informational_even_after_the_sender_got_a_receipt() {
        let dir = tempfile::tempdir().unwrap();
        write_bundle(dir.path(), json!({"cli":{"enabled":true}}));
        let daemon = Daemon::open(dir.path())
            .unwrap()
            .with_clock(std::sync::Arc::new(ouro_core::ManualClock::new(NOW)));
        let arc = daemon.arc_store().unwrap();
        let key = "test-refused";
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "mcp",
                idempotency_key: key,
                payload: &json!({}),
            },
            NOW,
        )
        .unwrap();
        arc.begin_turn(key, 3, NOW).unwrap();
        let decision = "approval-reply";
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "chat",
                idempotency_key: decision,
                payload: &json!({}),
            },
            NOW,
        )
        .unwrap();
        arc.begin_turn(decision, 3, NOW).unwrap();
        arc.refuse_turn(
            key,
            "safety",
            None,
            &[decision.into()],
            &Default::default(),
            NOW,
        )
        .unwrap();
        arc.settle_owed(key, NOW).unwrap();
        let mut doctor = daemon.doctor();
        extend_doctor(&daemon, None, &mut doctor);
        let diagnostics = doctor["diagnostics"].as_array().unwrap();
        let found = diagnostics
            .iter()
            .find(|d| d["code"] == "turn_refused")
            .unwrap();
        assert_eq!(found["severity"], "info");
        assert!(found["message"].as_str().unwrap().contains("1 turn in"));
        assert!(found["repair"].as_str().unwrap().contains("different way"));
        assert!(!found.to_string().contains("safety"));
        assert!(
            !diagnostics
                .iter()
                .any(|d| d["code"] == "turn_failed_recently")
        );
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
        extend_doctor(&daemon, None, &mut doctor);
        assert_eq!(doctor["ok"], false);
        assert_eq!(doctor["self_healing"]["checked_at_ms"], NOW);
        assert_eq!(doctor["self_healing"]["imessage_probe"], Value::Null);
        assert_eq!(doctor["self_healing"]["senses"], json!({}));
        assert_eq!(
            doctor["self_healing"]["breaches"],
            json!([
                codes::TURN_STUCK,
                codes::TURN_FAILED_RECENTLY,
                codes::OUTBOUND_SEND_UNRESOLVED,
                codes::HABIT_FAILING_REPEATEDLY
            ])
        );

        let scorecard = self_healing_scorecard(&daemon, None);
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
    fn a_sense_whose_messages_were_not_read_is_never_plainly_ok() {
        let dir = tempfile::tempdir().unwrap();
        write_bundle(dir.path(), json!({"mail": {"enabled": true}}));
        let daemon = Daemon::open(dir.path()).unwrap();
        daemon.arc_store().unwrap();
        let live = json!({"active_turns": [], "senses": {"paused": false,
            "senses": [{"id": "mail", "connected": true}]}});
        let read = || self_healing_scorecard(&daemon, Some(&live)).to_json()["senses"].clone();
        {
            let _budget = ouro_arc::ReadBudget::enter(Duration::ZERO, || false);
            let mail = &read()["mail"];
            assert!(mail["ok"].is_null(), "{mail}");
            let why = mail["activity_error"].as_str().unwrap();
            assert!(why.contains("deadline"), "{mail}");
        }
        assert_eq!(read()["mail"], json!({"ok": true, "code": null}));

        let mut unread = live.clone();
        unread["senses"]["paused"] = Value::Null;
        let card = self_healing_scorecard(&daemon, Some(&unread)).to_json();
        assert!(card["senses"]["mail"]["ok"].is_null(), "{card}");
        assert_eq!(card["healthy"], false, "{card}");
        assert_eq!(
            self_healing_scorecard(&daemon, Some(&unread)).summary(),
            "sense checks partly read"
        );
        let mut doctor = json!({"checks": [{"check": "synthetic", "ok": true}],
            "diagnostics": []});
        extend_doctor(&daemon, Some(&unread), &mut doctor);
        let answering = doctor["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["check"] == "senses_answering")
            .unwrap();
        assert_eq!(answering["ok"], false, "{doctor}");
        assert_eq!(doctor["ok"], false, "{doctor}");
        assert!(doctor["senses"][0]["ok"].is_null(), "{doctor}");
        assert!(doctor["senses"][0]["incoming"].is_null(), "{doctor}");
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
        let live = json!({"senses": {"paused": false,
            "senses": [{"id": "imessage", "connected": true}]}});
        extend_doctor(&daemon, Some(&live), &mut doctor);

        let sh = &doctor["self_healing"];
        assert_eq!(sh["rejected_webhooks"], 1);
        assert_eq!(sh["consecutive_send_failures"], 2);
        assert_eq!(sh["imessage_probe"]["reachable"], true);
        assert_eq!(sh["senses"]["imessage"], json!({"ok": true, "code": null}));
        assert_eq!(
            doctor["senses"][0]["says"],
            "connected; nothing in or out yet; too little history to tell how often messages arrive"
        );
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
        let scorecard = self_healing_scorecard(&daemon, Some(&live));
        assert_eq!(scorecard.imessage, SenseCheck::Unreachable);
        assert!(scorecard.healthy());
        assert_eq!(scorecard.summary(), "ok");
    }
}
