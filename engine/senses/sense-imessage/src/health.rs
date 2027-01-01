//! Outbound send health and inbound webhook observability tracker for `sense-imessage`.
//!
//! Tracks consecutive BlueBubbles `send_text` / reply / edit failures so `GET /health` stops
//! claiming `200 OK` when outbound delivery is persistently broken (for example when macOS
//! revokes Apple Events TCC permission with `-1743` or BlueBubbles times out repeatedly),
//! alongside inbound webhook delivery timestamps and secret-redacted webhook rejection
//! diagnostics.
//!
//! The last failure is kept on disk, because the daemon restarts this sense with itself: a new
//! process has proved nothing. BlueBubbles accepting a send proves nothing either: Messages can
//! fail it afterwards. Only a delivery receipt or a message received after the failure clears it.
//!
//! A send that got no answer in time may still have gone out, so it isn't a failure: it is
//! unproven until Messages shows what became of that very text.

use crate::outbound::lock;
use crate::sent_row::{Content, Sought};
use ouro_sense_sdk::{OffsetFile, chat_names::one_chat, now_ms};
use serde::{Deserialize, Serialize};
use std::ops::RangeInclusive;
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
    /// Sends that got no answer in time and that Messages hasn't shown the end of.
    pub unanswered_sends: u32,
    pub last_success_ms: Option<u64>,
    pub last_inbound_ms: Option<u64>,
    /// The last failure, send without an answer or start of this process, while no delivery receipt
    /// or received message since then shows that iMessage works.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unproven_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apple_push: Option<String>,
    /// BlueBubbles' own webhooks refused since the last one accepted.
    pub rejected_webhooks: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_webhook_rejection: Option<WebhookRejection>,
}

#[derive(Debug, Default)]
struct SendHealthState {
    consecutive_send_failures: u32,
    last_error: Option<String>,
    last_failure_ms: Option<u64>,
    unanswered: Vec<Unanswered>,
    last_success_ms: Option<u64>,
    last_inbound_ms: Option<u64>,
    started_ms: u64,
    proven_ms: Option<u64>,
    #[cfg(unix)]
    apple_push: Option<(u64, &'static str)>,
    rejected_webhooks: u64,
    last_webhook_rejection: Option<WebhookRejection>,
    redacted_secrets: Vec<String>,
}

impl SendHealthState {
    /// A send without an answer counts once Messages has been asked about it and shows nothing.
    fn is_healthy(&self) -> bool {
        let missing = self.unanswered.iter().filter(|s| s.looks > 0).count();
        let missing = u32::try_from(missing).unwrap_or(u32::MAX);
        self.consecutive_send_failures.saturating_add(missing) < UNHEALTHY_CONSECUTIVE_FAILURES
    }
}

/// A send that got no answer in time, with what tells its message from every other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unanswered {
    chat: String,
    reply: Option<String>,
    content: Content,
    temp_guid: String,
    since_ms: u64,
    /// When its answer was given up on.
    ended_ms: u64,
    /// The latest that Messages may have made its message.
    until_ms: u64,
    looks: usize,
    /// A receipt came for a message no send here accounts for, so it may be this one.
    #[serde(skip)]
    look_now: bool,
}

impl Unanswered {
    pub(crate) fn new(
        chat: &str,
        reply: Option<&str>,
        content: Content,
        temp_guid: &str,
        posted_ms: RangeInclusive<u64>,
    ) -> Self {
        Self {
            chat: chat.into(),
            reply: reply.map(Into::into),
            content,
            temp_guid: temp_guid.into(),
            since_ms: *posted_ms.start(),
            ended_ms: *posted_ms.end(),
            until_ms: posted_ms.end().saturating_add(MAY_STILL_APPEAR_MS),
            looks: 0,
            look_now: false,
        }
    }

    pub(crate) fn sought(&self) -> Sought<'_> {
        Sought {
            label: "the send",
            chat: &self.chat,
            reply: self.reply.as_deref(),
            content: &self.content,
            temp: &self.temp_guid,
            since: self.since_ms,
            until: self.until_ms,
        }
    }

    fn is(&self, other: &Self) -> bool {
        self.temp_guid == other.temp_guid && self.since_ms == other.since_ms
    }

    fn look_is_due(&self, now_ms: u64) -> bool {
        look_is_due(self.looks, self.since_ms, now_ms)
    }
}

/// What outlives the process: the failures nothing has disproved yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Failing {
    consecutive_send_failures: u32,
    last_error: Option<String>,
    last_failure_ms: Option<u64>,
    #[serde(default)]
    unanswered: Vec<Unanswered>,
}

/// What Messages says of a text BlueBubbles accepted: when it was delivered, or why it failed.
pub type Verdict = Result<u64, String>;

/// A text BlueBubbles accepted that Messages has said nothing of yet.
#[derive(Debug)]
struct Accepted {
    guid: String,
    at_ms: u64,
    looks: usize,
}

/// Texts without a verdict that are remembered. 256: harness-small-fixes lane 2026-12-23, only
/// so a chat that never gives receipts can't grow the list forever; the oldest goes first.
const ACCEPTED_KEPT: usize = 256;

/// How long after a text was accepted it is looked up again when no verdict came, for a failure
/// BlueBubbles doesn't post. 1 and 10 minutes: harness-small-fixes lane 2026-12-23, a guess, since
/// how long Messages takes to fail a text wasn't measured. Each look is one local request.
const LOOK_AGAIN_MS: [u64; 2] = [60_000, 600_000];

/// How long after a send is given up on Messages may still make its message, since a timeout
/// doesn't stop BlueBubbles. 2 minutes: chosen by the slow-send-not-broken lane on 2026-12-28
/// (ourostack/ouroboros#4686), a guess. Longer only risks taking the same words, sent from
/// another device in that time, for this send.
const MAY_STILL_APPEAR_MS: u64 = 120_000;

fn look_is_due(looks: usize, since_ms: u64, now_ms: u64) -> bool {
    LOOK_AGAIN_MS
        .get(looks)
        .is_some_and(|after| now_ms.saturating_sub(since_ms) >= *after)
}

/// Thread-safe tracker for BlueBubbles outbound `send_text` / reply / edit health.
pub struct SendHealth {
    state: Mutex<SendHealthState>,
    file: Option<OffsetFile<Failing>>,
    accepted: Mutex<Vec<Accepted>>,
}

impl Default for SendHealth {
    fn default() -> Self {
        Self {
            state: Mutex::new(SendHealthState {
                started_ms: now_ms(),
                ..SendHealthState::default()
            }),
            file: None,
            accepted: Mutex::default(),
        }
    }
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
                unanswered: failing.unanswered,
                started_ms: now_ms(),
                ..SendHealthState::default()
            }),
            file: Some(file),
            ..Self::default()
        }
    }

    fn keep(&self, s: &SendHealthState) {
        let Some(file) = &self.file else { return };
        let failing = Failing {
            consecutive_send_failures: s.consecutive_send_failures,
            last_error: s.last_error.clone(),
            last_failure_ms: s.last_failure_ms,
            unanswered: s.unanswered.clone(),
        };
        if let Err(e) = file.save(&failing) {
            eprintln!("sense-imessage: the last send failure can't be kept: {e}");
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

    /// Records a send BlueBubbles accepted. Messages may still fail it, so it clears nothing.
    pub fn record_ok(&self, now_ms: u64) {
        lock(&self.state).last_success_ms = Some(now_ms);
    }

    /// Records a new text BlueBubbles accepted, whose verdict is to come.
    pub fn record_accepted(&self, now_ms: u64, guid: &str) {
        self.record_ok(now_ms);
        self.await_verdict(guid, now_ms, 0);
    }

    fn await_verdict(&self, guid: &str, at_ms: u64, looks: usize) {
        let mut accepted = lock(&self.accepted);
        if accepted.len() >= ACCEPTED_KEPT {
            accepted.remove(0);
        }
        accepted.push(Accepted {
            guid: guid.to_string(),
            at_ms,
            looks,
        });
    }

    /// Records a send that got no answer in time.
    pub(crate) fn record_unanswered(&self, send: Unanswered) {
        let mut s = lock(&self.state);
        if s.unanswered.len() >= ACCEPTED_KEPT {
            s.unanswered.remove(0);
        }
        s.unanswered.push(send);
        self.keep(&s);
    }

    /// Whether any send still has no answer.
    pub(crate) fn has_unanswered(&self) -> bool {
        !lock(&self.state).unanswered.is_empty()
    }

    /// Records that the same thing was sent again at `at_ms`: a message made since then is that
    /// send's, not an earlier one's.
    pub(crate) fn sent_again(
        &self,
        chat: &str,
        reply: Option<&str>,
        content: &Content,
        at_ms: u64,
    ) {
        let mut s = lock(&self.state);
        for send in &mut s.unanswered {
            if one_chat(&send.chat, chat)
                && send.reply.as_deref() == reply
                && send.content == *content
            {
                send.until_ms = send.until_ms.min(at_ms.saturating_sub(1));
            }
        }
        self.keep(&s);
    }

    /// The sends without an answer that are due another look in the chat.
    pub(crate) fn unanswered_due_a_look(&self, now_ms: u64) -> Vec<Unanswered> {
        lock(&self.state)
            .unanswered
            .iter_mut()
            .filter_map(|send| {
                let asked = std::mem::take(&mut send.look_now);
                (asked || send.look_is_due(now_ms)).then(|| send.clone())
            })
            .collect()
    }

    /// Records that a look for `send` is over, whatever it found.
    pub(crate) fn looked_for(&self, send: &Unanswered, now_ms: u64) {
        let mut s = lock(&self.state);
        if let Some(kept) = s
            .unanswered
            .iter_mut()
            .find(|kept| kept.is(send) && kept.look_is_due(now_ms))
        {
            kept.looks += 1;
            self.keep(&s);
        }
    }

    /// Records the message a send without an answer became. From here on it counts like any
    /// other text BlueBubbles accepted.
    pub(crate) fn record_found(&self, send: &Unanswered, guid: &str, verdict: Option<&Verdict>) {
        {
            let mut s = lock(&self.state);
            let Some(place) = s.unanswered.iter().position(|kept| kept.is(send)) else {
                return;
            };
            s.unanswered.remove(place);
            self.keep(&s);
        }
        self.await_verdict(guid, send.since_ms, 1);
        if let Some(verdict) = verdict {
            self.record_verdict(guid, verdict);
        }
    }

    /// Records a failed outbound send with a sanitized error message.
    pub fn record_failure(&self, now_ms: u64, err: &str) {
        let mut s = lock(&self.state);
        let sanitized = sanitize_error_message(err, &s.redacted_secrets);
        s.consecutive_send_failures = s.consecutive_send_failures.saturating_add(1);
        s.last_error = Some(sanitized);
        s.last_failure_ms = s.last_failure_ms.max(Some(now_ms));
        self.keep(&s);
    }

    /// Records a person's message that reached the agent. One sent after the last failure shows
    /// iMessage works again; one sent before it, and only delivered now, shows nothing.
    pub fn record_received(&self, sent_at_ms: u64) {
        // By the sender's clock, which may run ahead of this one.
        self.prove(sent_at_ms.min(now_ms()));
    }

    fn prove(&self, at_ms: u64) {
        let mut s = lock(&self.state);
        s.proven_ms = s.proven_ms.max(Some(at_ms));
        let unanswered = s.unanswered.len();
        s.unanswered.retain(|send| send.ended_ms >= at_ms);
        let failed = s.consecutive_send_failures > 0 && Some(at_ms) > s.last_failure_ms;
        if failed {
            s.consecutive_send_failures = 0;
            s.last_error = None;
        }
        if failed || s.unanswered.len() < unanswered {
            self.keep(&s);
        }
    }

    /// Records Messages' verdict on a text this process sent, once. A text sent from another
    /// device, or in an earlier run, says nothing about this one, but it may be a send that got
    /// no answer, so those are looked for again.
    pub fn record_verdict(&self, guid: &str, verdict: &Verdict) {
        let text = {
            let mut accepted = lock(&self.accepted);
            let place = accepted.iter().position(|a| a.guid == guid);
            place.map(|place| accepted.remove(place))
        };
        let Some(text) = text else {
            for send in &mut lock(&self.state).unanswered {
                send.look_now = true;
            }
            return;
        };
        match verdict {
            Ok(delivered_ms) => self.prove(*delivered_ms),
            // Found while its send waited: it failed just now.
            Err(why) if text.looks == 0 => self.record_failure(now_ms(), why),
            // Found later: a newer text that got through has already disproved it.
            Err(_) if lock(&self.state).proven_ms > Some(text.at_ms) => {}
            Err(why) => self.record_failure(text.at_ms, why),
        }
    }

    /// The accepted texts due another look at what became of them.
    pub fn due_a_look(&self, now_ms: u64) -> Vec<String> {
        let mut due = Vec::new();
        for a in lock(&self.accepted).iter_mut() {
            if look_is_due(a.looks, a.at_ms, now_ms) {
                a.looks += 1;
                due.push(a.guid.clone());
            }
        }
        due
    }

    /// Records an authenticated inbound webhook handled cleanly (`200 OK`). BlueBubbles reaches
    /// this sense again, so the ones refused before it no longer count.
    pub fn record_inbound_ok(&self, now_ms: u64) {
        let mut s = lock(&self.state);
        s.last_inbound_ms = Some(now_ms);
        s.rejected_webhooks = 0;
        s.last_webhook_rejection = None;
    }

    /// Describes a refused request (`401` / `404`) with query strings stripped from `path_or_url`
    /// and all secrets scrubbed.
    pub fn webhook_rejection(
        &self,
        now_ms: u64,
        status: u16,
        path_or_url: &str,
        reason: &str,
    ) -> WebhookRejection {
        let stripped_path = path_or_url.split(['?', '#']).next().unwrap_or("");
        WebhookRejection {
            status,
            path: self.redact(stripped_path, "/"),
            reason: self.redact(reason, "webhook rejected"),
            at_ms: now_ms,
        }
    }

    /// Counts one of BlueBubbles' own webhooks as refused.
    pub fn record_webhook_rejection(&self, rejection: WebhookRejection) {
        let mut s = lock(&self.state);
        s.rejected_webhooks = s.rejected_webhooks.saturating_add(1);
        s.last_webhook_rejection = Some(rejection);
    }

    /// `raw` with every secret scrubbed and its length bounded, or `fallback` when it is empty.
    pub fn redact(&self, raw: &str, fallback: &str) -> String {
        sanitize_diagnostic(raw, &lock(&self.state).redacted_secrets, fallback)
    }

    /// Returns whether outbound sending is currently healthy.
    pub fn is_healthy(&self) -> bool {
        lock(&self.state).is_healthy()
    }

    #[cfg(unix)]
    pub(crate) fn record_push(&self, at_ms: u64, state: &'static str) {
        lock(&self.state).apple_push = Some((at_ms, state));
    }

    pub(crate) fn apple_push(&self) -> Option<&'static str> {
        #[cfg(unix)]
        {
            lock(&self.state).apple_push.map(|(at, state)| {
                if crate::push::fresh(at, now_ms()) {
                    state
                } else {
                    "unavailable"
                }
            })
        }
        #[cfg(not(unix))]
        None
    }

    /// Captures a point-in-time health snapshot suitable for JSON serialization on `GET /health`.
    pub fn snapshot(&self) -> SendHealthSnapshot {
        let apple_push = self.apple_push().map(str::to_owned);
        let s = lock(&self.state);
        let unanswered = s.unanswered.iter().map(|send| send.ended_ms).max();
        let since = s
            .started_ms
            .max(s.last_failure_ms.max(unanswered).unwrap_or(0));
        SendHealthSnapshot {
            ok: s.is_healthy(),
            consecutive_send_failures: s.consecutive_send_failures,
            last_error: s.last_error.clone(),
            last_failure_ms: s.last_failure_ms,
            unanswered_sends: u32::try_from(s.unanswered.len()).unwrap_or(u32::MAX),
            last_success_ms: s.last_success_ms,
            last_inbound_ms: s.last_inbound_ms,
            unproven_since_ms: (s.proven_ms <= Some(since)).then_some(since),
            apple_push,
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

    fn unanswered(text: &str, posted_ms: RangeInclusive<u64>) -> Unanswered {
        Unanswered::new("chat", None, Content::text(text), "temp", posted_ms)
    }

    #[test]
    fn a_text_that_came_in_during_a_send_says_nothing_about_it() {
        let health = SendHealth::new();
        let began = now_ms();
        health.record_unanswered(unanswered("hi", began..=began + 10_000));
        health.prove(began + 5_000);
        let during = health.snapshot();
        assert_eq!(during.unanswered_sends, 1);
        assert_eq!(during.unproven_since_ms, Some(began + 10_000));
        health.prove(began + 10_001);
        let after = health.snapshot();
        assert_eq!((after.unanswered_sends, after.unproven_since_ms), (0, None));
    }

    #[test]
    fn the_same_words_sent_again_end_the_search_for_the_first() {
        let health = SendHealth::new();
        health.record_unanswered(unanswered("hi", 1_000..=2_000));
        health.record_unanswered(unanswered("other", 1_000..=2_000));
        health.sent_again("chat", None, &Content::text("hi"), 3_000);
        let until: Vec<_> = lock(&health.state)
            .unanswered
            .iter()
            .map(|send| send.until_ms)
            .collect();
        assert_eq!(until, [2_999, 2_000 + MAY_STILL_APPEAR_MS]);
    }

    #[test]
    fn webhook_rejections_count_until_one_is_accepted_and_keep_no_secrets() {
        let health = SendHealth::new();
        health.register_secret("bb-pass-123");
        health.register_secret("hook-secret-456");

        let rej = health.webhook_rejection(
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

        let rej2 = health.webhook_rejection(
            2_000,
            401,
            "/bluebubbles-webhook/hook-secret-456#frag",
            "invalid webhook secret",
        );
        assert_eq!(rej2.path, "/bluebubbles-webhook/[REDACTED]");

        health.record_webhook_rejection(rej);
        health.record_webhook_rejection(rej2.clone());
        let snap = health.snapshot();
        assert!(snap.ok);
        assert_eq!(snap.rejected_webhooks, 2);
        assert_eq!(snap.last_webhook_rejection, Some(rej2));

        health.record_inbound_ok(3_000);
        let snap = health.snapshot();
        assert_eq!(snap.rejected_webhooks, 0);
        assert_eq!(snap.last_webhook_rejection, None);
        assert_eq!(snap.last_inbound_ms, Some(3_000));
        assert_eq!(snap.last_success_ms, None);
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
