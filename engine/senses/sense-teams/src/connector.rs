//! Outbound Bot Framework connector calls: send, update and typing, with HTTP results mapped
//! to the host's retryable, terminal and unconfirmed outcomes.

use crate::activity::{Account, encode_segment, url_allowed};
use crate::health::SendHealth;
use crate::token::TokenProvider;
use ouro_sense_sdk::{RpcError, code, now_ms};
use serde_json::{Value, json};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

const MAX_ERROR_BODY_BYTES: u64 = 4_096;

enum Effect {
    Create,
    Update,
    NoMessage,
}

pub(crate) fn unconfirmed() -> RpcError {
    RpcError::new(
        code::UNCONFIRMED,
        "the Teams message may have arrived; check the chat before sending it again",
    )
}

/// Everything needed to talk into a conversation, learned from a verified inbound activity.
#[derive(Debug, Clone)]
pub struct ConversationRef {
    pub service_url: String,
    pub bot: Account,
    pub user: Account,
}

/// 4 pages of 500, the most Teams gives at once: for #6566. The host waits only seconds for the
/// whole list; a guess, not measured.
const MEMBER_PAGES: usize = 4;

pub struct BotApi {
    agent: ureq::Agent,
    tokens: Arc<dyn TokenProvider>,
    allow_loopback_http: bool,
    send_health: Arc<SendHealth>,
}

impl BotApi {
    /// Fetches a fresh bot token, skipping the cache: proves the app id and secret still work.
    pub fn refresh_credential(&self) -> Result<(), String> {
        self.tokens.invalidate();
        self.tokens.token().map(drop)
    }

    pub fn new(tokens: Arc<dyn TokenProvider>, allow_loopback_http: bool) -> Self {
        Self::with_send_health(tokens, allow_loopback_http, Arc::new(SendHealth::new()))
    }

    pub fn with_send_health(
        tokens: Arc<dyn TokenProvider>,
        allow_loopback_http: bool,
        send_health: Arc<SendHealth>,
    ) -> Self {
        Self {
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(20))
                .redirects(0)
                // One connection per call. The Bot Framework resets a keep-alive socket after
                // about a minute idle, and ureq never resends a request with a body, so the
                // first call after a quiet minute (a typing pulse, a final edit after a long
                // tool run) failed as "Network Error".
                .max_idle_connections(0)
                .build(),
            tokens,
            allow_loopback_http,
            send_health,
        }
    }

    /// Whether a bot token may go to `service_url`.
    pub fn reaches(&self, service_url: &str) -> bool {
        url_allowed(service_url, self.allow_loopback_http)
    }

    pub fn send_health(&self) -> Arc<SendHealth> {
        Arc::clone(&self.send_health)
    }

    fn base_activity(kind: &str, conv_id: &str, r: &ConversationRef) -> Value {
        let mut activity = json!({
            "type": kind,
            "from": {"id": r.bot.id, "name": r.bot.name},
            "conversation": {"id": conv_id},
        });
        if !r.user.id.is_empty() || r.user.name.is_some() {
            activity["recipient"] = json!({"id": r.user.id, "name": r.user.name});
        }
        activity
    }

    /// A markdown message activity, optionally carrying card attachments.
    pub fn message_activity(
        conv_id: &str,
        r: &ConversationRef,
        text: &str,
        reply_to: Option<&str>,
        attachments: Vec<Value>,
    ) -> Value {
        let mut a = Self::base_activity("message", conv_id, r);
        a["text"] = Value::from(text);
        a["textFormat"] = Value::from("markdown");
        if let Some(id) = reply_to {
            a["replyToId"] = Value::from(id);
        }
        if !attachments.is_empty() {
            a["attachments"] = Value::Array(attachments);
        }
        a
    }

    /// Posts a message activity; returns the id the service assigned.
    pub fn send(
        &self,
        conv_id: &str,
        r: &ConversationRef,
        reply_to: Option<&str>,
        activity: &Value,
    ) -> Result<String, RpcError> {
        // Even the close of a stream is a POST, but it names the existing activity.
        let effect = if activity_id(activity).is_some() {
            Effect::Update
        } else {
            Effect::Create
        };
        self.post_activity(conv_id, r, reply_to, activity, effect)
    }

    fn post_activity(
        &self,
        conv_id: &str,
        r: &ConversationRef,
        reply_to: Option<&str>,
        activity: &Value,
        effect: Effect,
    ) -> Result<String, RpcError> {
        let mut url = format!(
            "{}/v3/conversations/{}/activities",
            r.service_url.trim_end_matches('/'),
            encode_segment(conv_id)
        );
        if let Some(id) = reply_to {
            url.push('/');
            url.push_str(&encode_segment(id));
        }
        let resp = self.call("POST", &url, activity, &r.service_url, effect)?;
        Ok(activity_id(&resp).unwrap_or_default().to_string())
    }

    /// Replaces the text of a message the bot sent earlier.
    pub fn update_text(
        &self,
        conv_id: &str,
        r: &ConversationRef,
        activity_id: &str,
        text: &str,
    ) -> Result<(), RpcError> {
        let activity = Self::message_activity(conv_id, r, text, None, vec![]);
        self.update_activity(conv_id, r, activity_id, activity)
    }

    /// Replaces a message the bot sent earlier with `activity`, a [`Self::message_activity`]
    /// that may carry an Adaptive Card.
    pub fn update_activity(
        &self,
        conv_id: &str,
        r: &ConversationRef,
        activity_id: &str,
        mut activity: Value,
    ) -> Result<(), RpcError> {
        let url = format!(
            "{}/v3/conversations/{}/activities/{}",
            r.service_url.trim_end_matches('/'),
            encode_segment(conv_id),
            encode_segment(activity_id)
        );
        activity["id"] = Value::from(activity_id);
        self.call("PUT", &url, &activity, &r.service_url, Effect::Update)
            .map(|_| ())
    }

    /// Sends a best-effort typing indicator activity. Token failures still surface to
    /// `SendHealth`, while successful typing pulses do not clear message-delivery failures.
    pub fn typing(&self, conv_id: &str, r: &ConversationRef) -> Result<(), RpcError> {
        let a = Self::base_activity("typing", conv_id, r);
        self.post_activity(conv_id, r, None, &a, Effect::NoMessage)
            .map(|_| ())
    }

    /// The conversation's record of one member, by the id Teams sent them under.
    pub fn member(&self, conv_id: &str, r: &ConversationRef, id: &str) -> Result<Value, RpcError> {
        // A channel post's conversation id names its thread after a `;`; the channel has the members.
        let conv = conv_id.split(';').next().unwrap_or(conv_id);
        let url = format!(
            "{}/v3/conversations/{}/members/{}",
            r.service_url.trim_end_matches('/'),
            encode_segment(conv),
            encode_segment(id)
        );
        self.call("GET", &url, &Value::Null, &r.service_url, Effect::NoMessage)
    }

    /// Everybody in a chat now, a page at a time. An error when Teams doesn't list them all in
    /// [`MEMBER_PAGES`].
    pub fn members(&self, conv_id: &str, r: &ConversationRef) -> Result<Vec<Value>, RpcError> {
        let first = format!(
            "{}/v3/conversations/{}/pagedmembers?pageSize=500",
            r.service_url.trim_end_matches('/'),
            encode_segment(conv_id)
        );
        let (mut url, mut members) = (first.clone(), Vec::new());
        for _ in 0..MEMBER_PAGES {
            let page = self.call("GET", &url, &Value::Null, &r.service_url, Effect::NoMessage)?;
            let Some(listed) = page["members"].as_array() else {
                break;
            };
            members.extend(listed.iter().cloned());
            match page["continuationToken"].as_str().filter(|t| !t.is_empty()) {
                Some(next) => {
                    url = format!("{first}&continuationToken={}", encode_segment(next));
                }
                None => return Ok(members),
            }
        }
        Err(RpcError::new(code::TERMINAL, "Teams didn't list everyone"))
    }

    fn call(
        &self,
        method: &str,
        url: &str,
        body: &Value,
        service_url: &str,
        effect: Effect,
    ) -> Result<Value, RpcError> {
        let track_health = !matches!(effect, Effect::NoMessage);
        let creates = matches!(effect, Effect::Create);
        if !url_allowed(service_url, self.allow_loopback_http) {
            let err = RpcError::new(code::TERMINAL, "service url is not allowed");
            if track_health {
                self.send_health.record_failure(now_ms(), &err.message);
            }
            return Err(err);
        }
        let mut refreshed = false;
        loop {
            let token = match self.tokens.token() {
                Ok(t) => t,
                Err(e) => {
                    let msg = self.send_health.sanitize(&format!("no bot token: {e}"));
                    self.send_health.record_failure(now_ms(), &msg);
                    return Err(RpcError::new(code::RETRYABLE, msg));
                }
            };
            let request = self
                .agent
                .request(method, url)
                .set("Authorization", &format!("Bearer {token}"));
            let outcome = if body.is_null() {
                request.call()
            } else {
                request
                    .set("Content-Type", "application/json")
                    .send_string(&body.to_string())
            };
            let (err, uncertain) = match outcome {
                Ok(resp) => {
                    let ok = (200..300).contains(&resp.status());
                    let reply = json_of(resp).unwrap_or(Value::Null);
                    if creates && (!ok || activity_id(&reply).is_none()) {
                        let err = unconfirmed();
                        self.send_health.record_failure(now_ms(), &err.message);
                        return Err(err);
                    }
                    if track_health {
                        self.send_health.record_ok(now_ms());
                    }
                    return Ok(reply);
                }
                Err(ureq::Error::Status(401, _)) if !refreshed => {
                    refreshed = true;
                    self.tokens.invalidate();
                    continue;
                }
                Err(ureq::Error::Status(status, resp)) => {
                    let retry_after = resp.header("Retry-After").and_then(parse_retry_after_secs);
                    let detail = extract_error_detail(resp, &self.send_health);
                    let err = map_status_with_detail(status, retry_after, detail.as_deref());
                    (err, status >= 500)
                }
                Err(ureq::Error::Transport(t)) => {
                    let err = RpcError::new(
                        code::RETRYABLE,
                        format!("connector unreachable: {}", t.kind()),
                    );
                    (err, !never_sent(t.kind()))
                }
            };
            if track_health {
                self.send_health.record_failure(now_ms(), &err.message);
            }
            return Err(if creates && uncertain {
                RpcError {
                    data: err.data,
                    ..unconfirmed()
                }
            } else {
                err
            });
        }
    }
}

fn activity_id(reply: &Value) -> Option<&str> {
    reply.get("id")?.as_str().filter(|id| !id.trim().is_empty())
}

// ureq 2.12 reports DNS and TCP/TLS setup separately. Io covers both writing the
// request and waiting for the response, so even a timeout there proves nothing.
fn never_sent(kind: ureq::ErrorKind) -> bool {
    use ureq::ErrorKind as K;
    matches!(
        kind,
        K::InvalidUrl
            | K::UnknownScheme
            | K::Dns
            | K::InsecureRequestHttpsOnly
            | K::ConnectionFailed
            | K::InvalidProxyUrl
            | K::ProxyConnect
            | K::ProxyUnauthorized
    )
}

/// Extracts `retry_after_ms` from a connector `RpcError`, when present.
pub fn retry_after_ms(err: &RpcError) -> Option<u64> {
    err.data
        .as_ref()
        .and_then(|d| d.get("retry_after_ms"))
        .and_then(Value::as_u64)
}

/// Whether another request might succeed, before accounting for the risk of a second post.
pub fn map_status(status: u16, retry_after_secs: Option<u64>) -> RpcError {
    map_status_with_detail(status, retry_after_secs, None)
}

fn map_status_with_detail(
    status: u16,
    retry_after_secs: Option<u64>,
    detail: Option<&str>,
) -> RpcError {
    let retryable = matches!(status, 408 | 425 | 429) || status >= 500;
    let message = match detail {
        Some(d) if !d.is_empty() => format!("connector answered HTTP {status}: {d}"),
        _ => format!("connector answered HTTP {status}"),
    };
    let mut err = RpcError::new(
        if retryable {
            code::RETRYABLE
        } else {
            code::TERMINAL
        },
        message,
    );
    let mut data = json!({"http_status": status});
    if let Some(s) = retry_after_secs {
        data["retry_after_ms"] = Value::from(s.saturating_mul(1000));
    }
    err.data = Some(data);
    err
}

fn parse_retry_after_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs);
    }
    if let Ok(f) = trimmed.parse::<f64>()
        && f.is_finite()
        && f >= 0.0
    {
        return Some(f.ceil() as u64);
    }
    None
}

fn extract_error_detail(resp: ureq::Response, send_health: &SendHealth) -> Option<String> {
    let mut buf = Vec::new();
    if resp
        .into_reader()
        .take(MAX_ERROR_BODY_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return None;
    }
    let parsed = serde_json::from_slice::<Value>(&buf).ok()?;
    let raw = parsed
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .or_else(|| parsed.get("error").and_then(Value::as_str))
        .or_else(|| parsed.get("message").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let clean = send_health.sanitize(raw);
    (!clean.is_empty()).then_some(clean)
}

/// Parses a response body as JSON (the sense avoids ureq's optional `json` feature).
pub fn json_of(resp: ureq::Response) -> Result<Value, String> {
    let text = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

#[test]
fn a_failed_lookup_is_safe_to_retry_but_a_lost_or_unreadable_receipt_is_not() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let conv = ConversationRef {
        service_url: format!("http://{}", server.server_addr()),
        bot: Account::default(),
        user: Account::default(),
    };
    let mut api = BotApi::new(Arc::new(crate::StaticToken("test".into())), true);
    let message = BotApi::message_activity("chat", &conv, "hello", None, vec![]);
    let failure = |api: &BotApi| api.send("chat", &conv, None, &message).unwrap_err().code;
    api.agent = ureq::AgentBuilder::new()
        .resolver(|_: &str| Ok(vec![]))
        .build();
    assert_eq!(failure(&api), code::RETRYABLE);

    api.agent = ureq::AgentBuilder::new()
        .timeout_read(Duration::from_millis(100))
        .build();
    assert_eq!(failure(&api), code::UNCONFIRMED);
    let wait = Duration::from_secs(5);
    let received = server.recv_timeout(wait).unwrap().unwrap();
    assert_eq!(received.method(), &tiny_http::Method::Post);

    api.agent = ureq::AgentBuilder::new().timeout(wait).build();
    let malformed = ["{", "{}", r#"{"id":" "}"#];
    let responder = std::thread::spawn(move || {
        for body in malformed {
            let request = server.recv_timeout(wait).unwrap().unwrap();
            request
                .respond(tiny_http::Response::from_string(body))
                .unwrap();
        }
    });
    for _ in malformed {
        assert_eq!(failure(&api), code::UNCONFIRMED);
    }
    responder.join().unwrap();
}
