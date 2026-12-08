//! Outbound Bot Framework connector calls: send, update and typing, with HTTP results mapped
//! to the retryable/terminal split the host's retry logic understands.

use crate::activity::{Account, encode_segment, url_allowed};
use crate::token::TokenProvider;
use ouro_sense_sdk::{RpcError, code};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// Everything needed to talk into a conversation, learned from a verified inbound activity.
#[derive(Debug, Clone)]
pub struct ConversationRef {
    pub service_url: String,
    pub bot: Account,
    pub user: Account,
}

pub struct BotApi {
    agent: ureq::Agent,
    tokens: Arc<dyn TokenProvider>,
    allow_loopback_http: bool,
}

impl BotApi {
    pub fn new(tokens: Arc<dyn TokenProvider>, allow_loopback_http: bool) -> Self {
        Self {
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(20))
                .redirects(0)
                .build(),
            tokens,
            allow_loopback_http,
        }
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

    /// Posts an activity; returns the id the service assigned.
    pub fn send(
        &self,
        conv_id: &str,
        r: &ConversationRef,
        reply_to: Option<&str>,
        activity: &Value,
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
        let resp = self.call("POST", &url, activity, &r.service_url)?;
        Ok(resp
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// Replaces the text of a message the bot sent earlier.
    pub fn update_text(
        &self,
        conv_id: &str,
        r: &ConversationRef,
        activity_id: &str,
        text: &str,
    ) -> Result<(), RpcError> {
        let url = format!(
            "{}/v3/conversations/{}/activities/{}",
            r.service_url.trim_end_matches('/'),
            encode_segment(conv_id),
            encode_segment(activity_id)
        );
        let mut a = Self::message_activity(conv_id, r, text, None, vec![]);
        a["id"] = Value::from(activity_id);
        self.call("PUT", &url, &a, &r.service_url).map(|_| ())
    }

    pub fn typing(&self, conv_id: &str, r: &ConversationRef) -> Result<(), RpcError> {
        let a = Self::base_activity("typing", conv_id, r);
        self.send(conv_id, r, None, &a).map(|_| ())
    }

    fn call(
        &self,
        method: &str,
        url: &str,
        body: &Value,
        service_url: &str,
    ) -> Result<Value, RpcError> {
        if !url_allowed(service_url, self.allow_loopback_http) {
            return Err(RpcError::new(code::TERMINAL, "service url is not allowed"));
        }
        let mut refreshed = false;
        loop {
            let token = self
                .tokens
                .token()
                .map_err(|e| RpcError::new(code::RETRYABLE, format!("no bot token: {e}")))?;
            let outcome = self
                .agent
                .request(method, url)
                .set("Authorization", &format!("Bearer {token}"))
                .set("Content-Type", "application/json")
                .send_string(&body.to_string());
            match outcome {
                Ok(resp) => {
                    return Ok(json_of(resp).unwrap_or(Value::Null));
                }
                Err(ureq::Error::Status(401, _)) if !refreshed => {
                    refreshed = true;
                    self.tokens.invalidate();
                }
                Err(ureq::Error::Status(status, resp)) => {
                    let retry_after = resp
                        .header("Retry-After")
                        .and_then(|v| v.trim().parse::<u64>().ok());
                    return Err(map_status(status, retry_after));
                }
                Err(ureq::Error::Transport(t)) => {
                    return Err(RpcError::new(
                        code::RETRYABLE,
                        format!("connector unreachable: {}", t.kind()),
                    ));
                }
            }
        }
    }
}

/// 408/425/429/5xx may succeed later; every other status cannot be fixed by retrying.
pub fn map_status(status: u16, retry_after_secs: Option<u64>) -> RpcError {
    let retryable = matches!(status, 408 | 425 | 429) || status >= 500;
    let mut err = RpcError::new(
        if retryable {
            code::RETRYABLE
        } else {
            code::TERMINAL
        },
        format!("connector answered HTTP {status}"),
    );
    let mut data = json!({"http_status": status});
    if let Some(s) = retry_after_secs {
        data["retry_after_ms"] = Value::from(s.saturating_mul(1000));
    }
    err.data = Some(data);
    err
}

/// Parses a response body as JSON (the sense avoids ureq's optional `json` feature).
pub fn json_of(resp: ureq::Response) -> Result<Value, String> {
    let text = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}
