//! Bot Framework inbound authentication: RS256 JWT verification against an injectable JWKS.

use crate::connector::json_of;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::sha2::Sha256;
use rsa::{BoxedUint, PublicKey};
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Public OpenID metadata document of the Bot Framework channel service.
pub const BOT_FRAMEWORK_OPENID_URL: &str =
    "https://login.botframework.com/v1/.well-known/openidconfiguration";
/// Issuer the Bot Framework channel service stamps on tokens it sends to bots.
pub const BOT_FRAMEWORK_ISSUER: &str = "https://api.botframework.com";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AuthError {
    #[error("Authorization header is missing or malformed")]
    Malformed,
    #[error("unsupported token algorithm")]
    Algorithm,
    #[error("unknown signing key")]
    UnknownKey,
    #[error("bad signature")]
    Signature,
    #[error("wrong issuer")]
    Issuer,
    #[error("wrong audience")]
    Audience,
    #[error("token expired")]
    Expired,
    #[error("token not yet valid")]
    NotYetValid,
    #[error("serviceurl claim does not match the activity")]
    ServiceUrl,
    #[error("signing keys unavailable: {0}")]
    KeysUnavailable(String),
}

/// One RSA public key of a JWKS document.
#[derive(Debug, Clone, Deserialize)]
pub struct Jwk {
    #[serde(default)]
    pub kty: String,
    #[serde(default)]
    pub kid: String,
    #[serde(default)]
    pub n: String,
    #[serde(default)]
    pub e: String,
}

impl Jwk {
    fn public_key(&self) -> Option<PublicKey> {
        if self.kty != "RSA" {
            return None;
        }
        // Without leading zero bytes: the number takes as much room as the bytes it is read from, and rsa's size limit
        // counts only the bits that matter.
        let number = |part: &str| {
            let bytes = URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok()?;
            let start = bytes.iter().position(|b| *b != 0)?;
            Some(BoxedUint::from_be_slice_vartime(&bytes[start..]))
        };
        PublicKey::new(number(&self.n)?, number(&self.e)?).ok()
    }
}

#[derive(Debug, Deserialize)]
struct JwkSet {
    #[serde(default)]
    keys: Vec<Jwk>,
}

/// Where signing keys come from. Injected so tests and deployments control trust roots.
pub trait KeySource: Send + Sync {
    /// The key with this `kid`; `Ok(None)` when the source is healthy but does not know it.
    fn key(&self, kid: &str) -> Result<Option<Jwk>, AuthError>;
}

/// A fixed key set (tests, or a pinned deployment).
pub struct StaticKeySet {
    keys: Vec<Jwk>,
}

impl StaticKeySet {
    pub fn new(keys: Vec<Jwk>) -> Self {
        Self { keys }
    }

    /// Parses a `{"keys":[...]}` document.
    pub fn from_json(json: &str) -> Result<Self, AuthError> {
        let set: JwkSet =
            serde_json::from_str(json).map_err(|e| AuthError::KeysUnavailable(e.to_string()))?;
        Ok(Self { keys: set.keys })
    }
}

impl KeySource for StaticKeySet {
    fn key(&self, kid: &str) -> Result<Option<Jwk>, AuthError> {
        Ok(self.keys.iter().find(|k| k.kid == kid).cloned())
    }
}

struct Cache {
    keys: Vec<Jwk>,
    fetched: Option<Instant>,
}

/// Fetches the JWKS named by an OpenID metadata document and caches it. An unknown `kid`
/// triggers one refetch at most every `min_refetch`, so key rotation works without letting
/// forged `kid`s hammer the metadata endpoint.
pub struct HttpKeySource {
    metadata_url: String,
    agent: ureq::Agent,
    ttl: Duration,
    min_refetch: Duration,
    cache: Mutex<Cache>,
}

impl HttpKeySource {
    pub fn new(metadata_url: &str) -> Self {
        Self {
            metadata_url: metadata_url.into(),
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(10))
                .redirects(0)
                .build(),
            ttl: Duration::from_secs(24 * 3600),
            min_refetch: Duration::from_secs(60),
            cache: Mutex::new(Cache {
                keys: Vec::new(),
                fetched: None,
            }),
        }
    }

    pub fn with_min_refetch(mut self, d: Duration) -> Self {
        self.min_refetch = d;
        self
    }

    fn fetch(&self) -> Result<Vec<Jwk>, AuthError> {
        let unavailable = |e: String| AuthError::KeysUnavailable(e);
        let meta = self
            .agent
            .get(&self.metadata_url)
            .call()
            .map_err(|e| unavailable(e.to_string()))?;
        let meta = json_of(meta).map_err(unavailable)?;
        let jwks_uri = meta
            .get("jwks_uri")
            .and_then(Value::as_str)
            .ok_or_else(|| unavailable("metadata has no jwks_uri".into()))?;
        let set = self
            .agent
            .get(jwks_uri)
            .call()
            .map_err(|e| unavailable(e.to_string()))?;
        let set = json_of(set).map_err(unavailable)?;
        let set: JwkSet = serde_json::from_value(set).map_err(|e| unavailable(e.to_string()))?;
        Ok(set.keys)
    }
}

impl KeySource for HttpKeySource {
    fn key(&self, kid: &str) -> Result<Option<Jwk>, AuthError> {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = cache.fetched.is_some_and(|t| t.elapsed() < self.ttl);
        if fresh && let Some(k) = cache.keys.iter().find(|k| k.kid == kid) {
            return Ok(Some(k.clone()));
        }
        let may_refetch = cache
            .fetched
            .is_none_or(|t| t.elapsed() >= self.min_refetch);
        if may_refetch {
            let keys = self.fetch()?;
            cache.keys = keys;
            cache.fetched = Some(Instant::now());
        }
        Ok(cache.keys.iter().find(|k| k.kid == kid).cloned())
    }
}

/// Claims the sense relies on after a token verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claims {
    pub service_url: String,
}

pub struct JwtValidator {
    keys: Arc<dyn KeySource>,
    app_id: String,
    issuers: Vec<String>,
    leeway_secs: u64,
}

impl JwtValidator {
    pub fn new(keys: Arc<dyn KeySource>, app_id: &str) -> Self {
        Self {
            keys,
            app_id: app_id.into(),
            issuers: vec![BOT_FRAMEWORK_ISSUER.into()],
            leeway_secs: 300,
        }
    }

    pub fn with_issuers(mut self, issuers: Vec<String>) -> Self {
        self.issuers = issuers;
        self
    }

    pub fn with_leeway_secs(mut self, secs: u64) -> Self {
        self.leeway_secs = secs;
        self
    }

    /// Verifies an `Authorization` header value against the activity's `serviceUrl`.
    pub fn verify_header(
        &self,
        header: Option<&str>,
        activity_service_url: &str,
        now_secs: u64,
    ) -> Result<Claims, AuthError> {
        let header = header.ok_or(AuthError::Malformed)?;
        let (scheme, token) = header.split_once(' ').ok_or(AuthError::Malformed)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(AuthError::Malformed);
        }
        self.verify(token.trim(), activity_service_url, now_secs)
    }

    pub fn verify(
        &self,
        token: &str,
        activity_service_url: &str,
        now_secs: u64,
    ) -> Result<Claims, AuthError> {
        let mut parts = token.split('.');
        let (Some(h), Some(p), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(AuthError::Malformed);
        };
        let decode = |part: &str| {
            URL_SAFE_NO_PAD
                .decode(part)
                .map_err(|_| AuthError::Malformed)
        };
        let header: Value =
            serde_json::from_slice(&decode(h)?).map_err(|_| AuthError::Malformed)?;
        if header.get("alg").and_then(Value::as_str) != Some("RS256") {
            return Err(AuthError::Algorithm);
        }
        let kid = header
            .get("kid")
            .and_then(Value::as_str)
            .ok_or(AuthError::UnknownKey)?;
        let jwk = self.keys.key(kid)?.ok_or(AuthError::UnknownKey)?;
        let key = jwk.public_key().ok_or(AuthError::UnknownKey)?;
        let signed = format!("{h}.{p}");
        key.pkcs1v15_verify::<Sha256>(signed.as_bytes(), &decode(s)?)
            .map_err(|_| AuthError::Signature)?;

        let claims: Value =
            serde_json::from_slice(&decode(p)?).map_err(|_| AuthError::Malformed)?;
        let iss = claims.get("iss").and_then(Value::as_str).unwrap_or("");
        if !self.issuers.iter().any(|i| i == iss) {
            return Err(AuthError::Issuer);
        }
        let aud_ok = match claims.get("aud") {
            Some(Value::String(a)) => *a == self.app_id,
            Some(Value::Array(list)) => list.iter().any(|a| a.as_str() == Some(&self.app_id)),
            _ => false,
        };
        if !aud_ok {
            return Err(AuthError::Audience);
        }
        let exp = claims
            .get("exp")
            .and_then(Value::as_u64)
            .ok_or(AuthError::Expired)?;
        if now_secs > exp.saturating_add(self.leeway_secs) {
            return Err(AuthError::Expired);
        }
        if let Some(nbf) = claims.get("nbf").and_then(Value::as_u64)
            && nbf > now_secs.saturating_add(self.leeway_secs)
        {
            return Err(AuthError::NotYetValid);
        }
        let claim_url = claims
            .get("serviceurl")
            .and_then(Value::as_str)
            .ok_or(AuthError::ServiceUrl)?;
        if normalize_url(claim_url) != normalize_url(activity_service_url) {
            return Err(AuthError::ServiceUrl);
        }
        Ok(Claims {
            service_url: claim_url.to_string(),
        })
    }
}

fn normalize_url(u: &str) -> String {
    u.trim().trim_end_matches('/').to_ascii_lowercase()
}
