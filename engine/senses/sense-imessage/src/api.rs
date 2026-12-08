//! BlueBubbles REST client: sends text, replies, edits, tapbacks, typing state, and downloads
//! attachments. Never leaks the server password in error strings.

use ouro_sense_sdk::{RpcError, code};
use serde_json::{Value, json};
use std::io::Read;
use std::time::Duration;
use url::Url;

/// Returns true when `raw` explicitly uses plain `http://` targeting a loopback host
/// (`127.0.0.1`, `localhost`, or `[::1]`).
pub fn is_loopback_http_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw.trim()) else {
        return false;
    };
    u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

#[derive(Debug, Clone)]
pub struct BlueBubblesConfig {
    pub base_url: String,
    pub password: String,
    pub allow_loopback_http: bool,
    pub timeout: Duration,
}

pub struct BlueBubblesApi {
    base: Url,
    password: String,
    agent: ureq::Agent,
}

impl BlueBubblesApi {
    pub fn new(cfg: BlueBubblesConfig) -> Result<Self, String> {
        let mut base =
            Url::parse(cfg.base_url.trim()).map_err(|e| format!("bad server url: {e}"))?;
        if cfg.password.trim().is_empty() {
            return Err("BlueBubbles password must not be empty".into());
        }
        match base.scheme() {
            "https" => {}
            "http" if cfg.allow_loopback_http => {
                let host = base.host_str().unwrap_or("");
                if host != "127.0.0.1" && host != "localhost" && host != "[::1]" {
                    return Err("plain http is allowed only on loopback".into());
                }
            }
            other => return Err(format!("unsupported scheme `{other}`")),
        }
        if !base.path().ends_with('/') {
            let p = format!("{}/", base.path());
            base.set_path(&p);
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(cfg.timeout)
            .timeout_read(cfg.timeout)
            .timeout(cfg.timeout)
            .redirects(0)
            .build();
        Ok(Self {
            base,
            password: cfg.password,
            agent,
        })
    }

    fn endpoint(&self, path: &str) -> Result<String, RpcError> {
        let mut u = self
            .base
            .join(path.trim_start_matches('/'))
            .map_err(|e| RpcError::new(code::TERMINAL, format!("invalid endpoint: {e}")))?;
        u.query_pairs_mut().append_pair("password", &self.password);
        Ok(u.to_string())
    }

    fn post_json(&self, path: &str, body: &Value) -> Result<Value, RpcError> {
        let url = self.endpoint(path)?;
        let resp = self
            .agent
            .post(&url)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        handle_json_response(path, resp)
    }

    /// Sends a text message (optionally replying to a message guid) and returns the server guid.
    pub fn send_text(
        &self,
        chat_guid: &str,
        text: &str,
        reply_to_guid: Option<&str>,
        temp_guid: &str,
    ) -> Result<String, RpcError> {
        let mut payload = json!({
            "chatGuid": chat_guid,
            "tempGuid": temp_guid,
            "message": text,
            "method": "private-api",
        });
        if let (Some(reply), Some(obj)) = (reply_to_guid, payload.as_object_mut()) {
            obj.insert("selectedMessageGuid".into(), json!(reply));
        }
        let body = self.post_json("api/v1/message/text", &payload)?;
        Ok(extract_guid(&body).unwrap_or_else(|| temp_guid.to_string()))
    }

    /// Edits an already-sent message via the BlueBubbles private API.
    pub fn edit_message(&self, message_guid: &str, edited_text: &str) -> Result<(), RpcError> {
        let path = format!("api/v1/message/{}/edit", encode_segment(message_guid));
        let payload = json!({
            "editedMessage": edited_text,
            "backwardsCompatibilityMessage": format!("Edited to: {edited_text}"),
            "partIndex": 0,
        });
        let _ = self.post_json(&path, &payload)?;
        Ok(())
    }

    /// Sends an iMessage tapback (`love`, `like`, `dislike`, `laugh`, `emphasize`, `question`).
    pub fn react(
        &self,
        chat_guid: &str,
        target_message_guid: &str,
        tapback: &str,
    ) -> Result<String, RpcError> {
        let payload = json!({
            "chatGuid": chat_guid,
            "selectedMessageGuid": target_message_guid,
            "reaction": tapback,
            "partIndex": 0,
        });
        let body = self.post_json("api/v1/message/react", &payload)?;
        Ok(extract_guid(&body).unwrap_or_else(|| format!("react:{target_message_guid}:{tapback}")))
    }

    pub fn set_typing(&self, chat_guid: &str, typing: bool) -> Result<(), RpcError> {
        let path = format!("api/v1/chat/{}/typing", encode_segment(chat_guid));
        let url = self.endpoint(&path)?;
        let resp = if typing {
            self.agent.post(&url).call()
        } else {
            self.agent.delete(&url).call()
        };
        let _ = handle_json_response(&path, resp)?;
        Ok(())
    }

    pub fn download_attachment(&self, guid: &str, max_bytes: u64) -> Result<Vec<u8>, RpcError> {
        let path = format!("api/v1/attachment/{}/download", encode_segment(guid));
        let url = self.endpoint(&path)?;
        let resp = match self.agent.get(&url).call() {
            Ok(r) => r,
            Err(ureq::Error::Status(s, _)) => return Err(classify_status(&path, s)),
            Err(_) => {
                return Err(RpcError::new(
                    code::RETRYABLE,
                    format!("BlueBubbles attachment download failed for {path}"),
                ));
            }
        };
        if let Some(len) = resp
            .header("content-length")
            .and_then(|s| s.parse::<u64>().ok())
            && len > max_bytes
        {
            return Err(RpcError::new(
                code::TERMINAL,
                format!("attachment exceeds {max_bytes} bytes"),
            ));
        }
        let mut out = Vec::new();
        resp.into_reader()
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut out)
            .map_err(|_| RpcError::new(code::RETRYABLE, "attachment read failed"))?;
        if (out.len() as u64) > max_bytes {
            return Err(RpcError::new(
                code::TERMINAL,
                format!("attachment exceeds {max_bytes} bytes"),
            ));
        }
        Ok(out)
    }

    pub fn check_health(&self) -> Result<(), RpcError> {
        let path = "api/v1/server/info";
        let url = self.endpoint(path)?;
        let _ = handle_json_response(path, self.agent.get(&url).call())?;
        Ok(())
    }
}

fn encode_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn handle_json_response(
    path: &str,
    resp: Result<ureq::Response, ureq::Error>,
) -> Result<Value, RpcError> {
    match resp {
        Ok(r) => {
            let text = r.into_string().unwrap_or_default();
            if text.trim().is_empty() {
                Ok(Value::Null)
            } else {
                Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
            }
        }
        Err(ureq::Error::Status(status, _)) => Err(classify_status(path, status)),
        Err(_) => Err(RpcError::new(
            code::RETRYABLE,
            format!("BlueBubbles request failed on {path}"),
        )),
    }
}

fn classify_status(path: &str, status: u16) -> RpcError {
    if status == 429 || status >= 500 {
        RpcError::new(
            code::RETRYABLE,
            format!("BlueBubbles HTTP {status} on {path}"),
        )
    } else {
        RpcError::new(
            code::TERMINAL,
            format!("BlueBubbles HTTP {status} on {path}"),
        )
    }
}

fn extract_guid(body: &Value) -> Option<String> {
    for candidate in [
        body.get("data").and_then(|d| d.get("guid")),
        body.get("data").and_then(|d| d.get("messageGuid")),
        body.get("guid"),
        body.get("messageGuid"),
    ] {
        if let Some(s) = candidate.and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            return Some(s.trim().to_string());
        }
    }
    None
}

/// Maps a canonical reaction name (from `ouro-chat-sense`) to a BlueBubbles iMessage tapback.
pub fn canonical_to_tapback(name: &str) -> Option<&'static str> {
    let normalized = ouro_chat_sense::reaction::from_platform(name).unwrap_or(name);
    match normalized {
        "heart" | "love" => Some("love"),
        "thumbs_up" | "like" => Some("like"),
        "thumbs_down" | "dislike" => Some("dislike"),
        "laugh" => Some("laugh"),
        "emphasize" | "warning" => Some("emphasize"),
        "question" => Some("question"),
        _ => None,
    }
}
