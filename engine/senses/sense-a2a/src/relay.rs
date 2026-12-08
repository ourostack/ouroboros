//! Offline `friends-relay` inbox poller & outbox enqueue client.
//!
//! The relay sees only ciphertext (`SealedEnvelope`). Every message pulled from the relay
//! passes the exact same unseal, Ed25519 signature, binding, freshness, and replay checks as a
//! direct HTTP `message/send`.

use crate::crypto::SealedEnvelope;
use ouro_sense_sdk::{RpcError, code};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use url::Url;

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub base_url: String,
    pub handle: String,
    pub inbox_token: String,
    pub allow_loopback_http: bool,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayMessage {
    pub id: String,
    pub recipient_did: String,
    pub sealed: SealedEnvelope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayPullOutcome {
    Messages(Vec<RelayMessage>),
    /// Relay returned 401 or 404 — registration is gone and should be retired cleanly.
    RegistrationForgotten,
}

pub struct RelayClient {
    base: Url,
    handle: String,
    inbox_token: String,
    agent: ureq::Agent,
}

impl RelayClient {
    pub fn new(cfg: RelayConfig) -> Result<Self, String> {
        let mut base =
            Url::parse(cfg.base_url.trim()).map_err(|e| format!("bad relay url: {e}"))?;
        if cfg.handle.trim().is_empty() || cfg.inbox_token.trim().is_empty() {
            return Err("relay handle and inbox_token are required".into());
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
            handle: cfg.handle,
            inbox_token: cfg.inbox_token,
            agent,
        })
    }

    pub fn pull_inbox(&self) -> Result<RelayPullOutcome, RpcError> {
        let url = self
            .base
            .join(&format!("inbox/{}", self.handle))
            .map_err(|e| RpcError::new(code::TERMINAL, e.to_string()))?;
        let resp = self
            .agent
            .get(url.as_str())
            .set("Authorization", &format!("Bearer {}", self.inbox_token))
            .call();
        match resp {
            Ok(r) => {
                let val: Value = serde_json::from_str(&r.into_string().unwrap_or_default())
                    .map_err(|_| RpcError::new(code::RETRYABLE, "invalid relay json"))?;
                let list = val.get("messages").cloned().unwrap_or(val);
                let msgs: Vec<RelayMessage> = serde_json::from_value(list)
                    .map_err(|e| RpcError::new(code::TERMINAL, format!("bad relay schema: {e}")))?;
                Ok(RelayPullOutcome::Messages(msgs))
            }
            Err(ureq::Error::Status(401 | 404, _)) => Ok(RelayPullOutcome::RegistrationForgotten),
            Err(ureq::Error::Status(s, _)) if s == 429 || s >= 500 => {
                Err(RpcError::new(code::RETRYABLE, format!("relay HTTP {s}")))
            }
            Err(ureq::Error::Status(s, _)) => {
                Err(RpcError::new(code::TERMINAL, format!("relay HTTP {s}")))
            }
            Err(_) => Err(RpcError::new(code::RETRYABLE, "relay unreachable")),
        }
    }

    pub fn ack_message(&self, message_id: &str) -> Result<(), RpcError> {
        let url = self
            .base
            .join(&format!("inbox/{}/ack", self.handle))
            .map_err(|e| RpcError::new(code::TERMINAL, e.to_string()))?;
        let resp = self
            .agent
            .post(url.as_str())
            .set("Authorization", &format!("Bearer {}", self.inbox_token))
            .set("Content-Type", "application/json")
            .send_string(&json!({"id": message_id}).to_string());
        match resp {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(s, _)) if s == 429 || s >= 500 => Err(RpcError::new(
                code::RETRYABLE,
                format!("relay ack HTTP {s}"),
            )),
            Err(ureq::Error::Status(s, _)) => {
                Err(RpcError::new(code::TERMINAL, format!("relay ack HTTP {s}")))
            }
            Err(_) => Err(RpcError::new(code::RETRYABLE, "relay ack failed")),
        }
    }

    /// Enqueues a sealed envelope onto a peer's relay inbox when direct delivery fails.
    pub fn enqueue_for_peer(
        &self,
        peer_handle: &str,
        send_credential: &str,
        recipient_did: &str,
        sealed: &SealedEnvelope,
    ) -> Result<(), RpcError> {
        let url = self
            .base
            .join(&format!("a2a/{peer_handle}"))
            .map_err(|e| RpcError::new(code::TERMINAL, e.to_string()))?;
        let body = json!({
            "recipientDid": recipient_did,
            "sealed": sealed,
        });
        let resp = self
            .agent
            .post(url.as_str())
            .set("Authorization", &format!("Bearer {send_credential}"))
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        match resp {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(s, _)) if s == 429 || s >= 500 => Err(RpcError::new(
                code::RETRYABLE,
                format!("relay send HTTP {s}"),
            )),
            Err(ureq::Error::Status(s, _)) => Err(RpcError::new(
                code::TERMINAL,
                format!("relay send HTTP {s}"),
            )),
            Err(_) => Err(RpcError::new(code::RETRYABLE, "relay send failed")),
        }
    }
}
