//! Single-use HMAC-SHA256 call admission tokens and bounded server-side call registry.
//!
//! Webhooks record call identity server-side and mint a short-lived token; Media Stream `start`
//! and OpenAI SIP webhooks must present that token, which is consumed once.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};
use subtle::ConstantTimeEq;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Validates friend IDs, call IDs, and route segments: `[A-Za-z0-9._-]`, 1..=128 chars,
/// never `.` or `..`.
pub fn is_safe_voice_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 128 || id == "." || id == ".." {
        return false;
    }
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// RFC 2104 HMAC-SHA256.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_LEN: usize = 64;
    let mut k = [0u8; BLOCK_LEN];
    if key.len() > BLOCK_LEN {
        let digest = Sha256::digest(key);
        k[..32].copy_from_slice(&digest);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK_LEN];
    let mut opad = [0x5cu8; BLOCK_LEN];
    for i in 0..BLOCK_LEN {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Constant-time equality for equal-length byte slices.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallTokenPurpose {
    Stream,
    Sip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallDirection {
    Inbound,
    Outbound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallTokenClaims {
    pub purpose: CallTokenPurpose,
    pub agent_id: String,
    pub call_id: String,
    pub direction: CallDirection,
    pub expires_at_ms: u64,
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallAuthError {
    #[error("call auth secret is empty")]
    MissingSecret,
    #[error("malformed call token")]
    MalformedToken,
    #[error("call token signature invalid")]
    InvalidSignature,
    #[error("call token expired")]
    Expired,
    #[error("call token purpose, agent, or call id mismatch")]
    ClaimMismatch,
    #[error("call token already consumed or unknown")]
    UnknownOrReplayed,
    #[error("unsafe call or friend identifier")]
    UnsafeId,
}

/// Mints a compact `<base64url(json)>.<base64url(hmac)>` call admission token.
pub fn mint_call_token(secret: &[u8], claims: &CallTokenClaims) -> Result<String, CallAuthError> {
    if secret.is_empty() {
        return Err(CallAuthError::MissingSecret);
    }
    if !is_safe_voice_id(&claims.call_id) || !is_safe_voice_id(&claims.agent_id) {
        return Err(CallAuthError::UnsafeId);
    }
    let payload = serde_json::to_vec(claims).map_err(|_| CallAuthError::MalformedToken)?;
    let encoded = URL_SAFE_NO_PAD.encode(payload);
    let mac = hmac_sha256(secret, encoded.as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(mac);
    Ok(format!("{encoded}.{sig}"))
}

/// Verifies signature, expiry, purpose, agent, and call id in constant time.
pub fn verify_call_token(
    secret: &[u8],
    token: &str,
    expected_purpose: CallTokenPurpose,
    expected_agent: &str,
    expected_call_id: &str,
    now_ms: u64,
) -> Result<CallTokenClaims, CallAuthError> {
    if secret.is_empty() {
        return Err(CallAuthError::MissingSecret);
    }
    let (encoded, sig_b64) = token.split_once('.').ok_or(CallAuthError::MalformedToken)?;
    if sig_b64.contains('.') {
        return Err(CallAuthError::MalformedToken);
    }
    let got_sig = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| CallAuthError::MalformedToken)?;
    let expected_mac = hmac_sha256(secret, encoded.as_bytes());
    if !ct_eq(&got_sig, &expected_mac) {
        return Err(CallAuthError::InvalidSignature);
    }
    let raw = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| CallAuthError::MalformedToken)?;
    let claims: CallTokenClaims =
        serde_json::from_slice(&raw).map_err(|_| CallAuthError::MalformedToken)?;
    if claims.expires_at_ms <= now_ms {
        return Err(CallAuthError::Expired);
    }
    if claims.purpose != expected_purpose
        || claims.agent_id != expected_agent
        || claims.call_id != expected_call_id
    {
        return Err(CallAuthError::ClaimMismatch);
    }
    Ok(claims)
}

/// Server-side call metadata captured from the authenticated webhook before media connects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCallRecord {
    pub call_id: String,
    pub agent_id: String,
    pub caller_external_id: String,
    pub dialed_line: String,
    pub direction: CallDirection,
    pub nonce: String,
    pub expires_at_ms: u64,
}

/// Bounded single-use registry of admitted calls; consuming a record deletes it so tokens
/// cannot be replayed or reused by a second concurrent stream.
pub struct PendingCallRegistry {
    capacity: usize,
    inner: Mutex<RegistryInner>,
}

struct RegistryInner {
    order: VecDeque<String>,
    items: HashMap<String, PendingCallRecord>,
}

impl PendingCallRegistry {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(RegistryInner {
                order: VecDeque::new(),
                items: HashMap::new(),
            }),
        }
    }

    pub fn record(&self, entry: PendingCallRecord) -> Result<(), CallAuthError> {
        if !is_safe_voice_id(&entry.call_id) {
            return Err(CallAuthError::UnsafeId);
        }
        let mut g = lock(&self.inner);
        let key = entry.call_id.clone();
        if g.items.insert(key.clone(), entry).is_none() {
            g.order.push_back(key);
            while g.order.len() > self.capacity {
                if let Some(old) = g.order.pop_front() {
                    g.items.remove(&old);
                }
            }
        }
        Ok(())
    }

    /// Consumes the pending call record matching `(call_id, nonce)` if not expired.
    pub fn consume(
        &self,
        call_id: &str,
        nonce: &str,
        now_ms: u64,
    ) -> Result<PendingCallRecord, CallAuthError> {
        let mut g = lock(&self.inner);
        let Some(rec) = g.items.get(call_id) else {
            return Err(CallAuthError::UnknownOrReplayed);
        };
        if rec.expires_at_ms <= now_ms {
            g.items.remove(call_id);
            g.order.retain(|k| k != call_id);
            return Err(CallAuthError::Expired);
        }
        if !ct_eq(rec.nonce.as_bytes(), nonce.as_bytes()) {
            return Err(CallAuthError::UnknownOrReplayed);
        }
        g.order.retain(|k| k != call_id);
        g.items
            .remove(call_id)
            .ok_or(CallAuthError::UnknownOrReplayed)
    }

    pub fn prune_expired(&self, now_ms: u64) -> usize {
        let mut g = lock(&self.inner);
        let before = g.items.len();
        g.items.retain(|_, v| v.expires_at_ms > now_ms);
        let keep = g
            .items
            .keys()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        g.order.retain(|k| keep.contains(k));
        before.saturating_sub(g.items.len())
    }

    pub fn len(&self) -> usize {
        lock(&self.inner).items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
