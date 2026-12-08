//! Bot OAuth tokens for calls to the Bot Framework connector.

use crate::connector::json_of;
use serde_json::Value;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Token endpoint of the Bot Framework's own tenant.
pub const BOT_FRAMEWORK_TOKEN_URL: &str =
    "https://login.microsoftonline.com/botframework.com/oauth2/v2.0/token";
pub const BOT_FRAMEWORK_SCOPE: &str = "https://api.botframework.com/.default";

/// Supplies bearer tokens for outbound calls. Injected so tests and other identity setups
/// control where tokens come from.
pub trait TokenProvider: Send + Sync {
    fn token(&self) -> Result<String, String>;

    /// Called after the connector rejected a token, so the next call fetches a fresh one.
    fn invalidate(&self) {}
}

/// A fixed token (tests).
pub struct StaticToken(pub String);

impl TokenProvider for StaticToken {
    fn token(&self) -> Result<String, String> {
        Ok(self.0.clone())
    }
}

/// OAuth client-credentials flow with the bot's app id and secret, cached until shortly
/// before expiry.
pub struct ClientCredentials {
    app_id: String,
    secret: String,
    token_url: String,
    scope: String,
    agent: ureq::Agent,
    cached: Mutex<Option<(String, Instant)>>,
}

impl ClientCredentials {
    pub fn new(app_id: &str, secret: &str) -> Self {
        Self::with_endpoint(app_id, secret, BOT_FRAMEWORK_TOKEN_URL, BOT_FRAMEWORK_SCOPE)
    }

    /// For single-tenant bots (a tenant-specific token URL) and for tests.
    pub fn with_endpoint(app_id: &str, secret: &str, token_url: &str, scope: &str) -> Self {
        Self {
            app_id: app_id.into(),
            secret: secret.into(),
            token_url: token_url.into(),
            scope: scope.into(),
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(15))
                .build(),
            cached: Mutex::new(None),
        }
    }
}

impl TokenProvider for ClientCredentials {
    fn token(&self) -> Result<String, String> {
        let mut cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((tok, until)) = cached.as_ref()
            && Instant::now() < *until
        {
            return Ok(tok.clone());
        }
        let resp = self
            .agent
            .post(&self.token_url)
            .send_form(&[
                ("grant_type", "client_credentials"),
                ("client_id", &self.app_id),
                ("client_secret", &self.secret),
                ("scope", &self.scope),
            ])
            .map_err(|e| match e {
                ureq::Error::Status(code, _) => format!("token endpoint answered {code}"),
                ureq::Error::Transport(t) => format!("token endpoint unreachable: {}", t.kind()),
            })?;
        let resp = json_of(resp).map_err(|e| format!("token endpoint sent bad JSON: {e}"))?;
        let token = resp
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or("token endpoint sent no access_token")?
            .to_string();
        let ttl = resp
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(300);
        let keep = Duration::from_secs(ttl.saturating_sub(60).max(30));
        *cached = Some((token.clone(), Instant::now() + keep));
        Ok(token)
    }

    fn invalidate(&self) {
        *self.cached.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}
