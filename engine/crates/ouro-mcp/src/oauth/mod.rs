//! OAuth 2.1 for MCP: PKCE, discovery (RFC 9728 / 8414), registration (RFC 7591), the
//! authorization-code and refresh flows, and an expiry-aware bearer-token provider.
//!
//! Tokens live in a [`TokenStore`]; this crate ships only the in-memory one and never writes
//! tokens to disk. The credential-vault-backed store belongs to higher layers.

mod flow;
mod pkce;

pub use flow::*;
pub use pkce::{Pkce, challenge_s256};

use crate::error::Result;
use crate::util::lock;
use ouro_core::Clock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

/// What the HTTP transport needs to authenticate requests.
pub trait BearerSource: Send + Sync {
    /// The current access token, refreshing first when it is about to expire.
    fn token(&self) -> Result<Option<String>>;
    /// Called after a 401: force a refresh and return the new token, if one can be had.
    fn refresh(&self) -> Result<Option<String>>;
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    pub token_type: String,
    pub refresh_token: Option<String>,
    pub expires_at_ms: Option<u64>,
    pub scope: Option<String>,
}

impl fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenSet")
            .field("token_type", &self.token_type)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TokenKey {
    pub server: String,
    pub issuer: String,
}

impl TokenKey {
    pub fn new(server: &str, issuer: &str) -> Self {
        Self {
            server: server.into(),
            issuer: issuer.into(),
        }
    }
}

pub trait TokenStore: Send + Sync {
    fn get(&self, key: &TokenKey) -> Option<TokenSet>;
    fn put(&self, key: &TokenKey, tokens: TokenSet);
    fn delete(&self, key: &TokenKey);
}

#[derive(Default)]
pub struct MemoryTokenStore(Mutex<HashMap<TokenKey, TokenSet>>);

impl MemoryTokenStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl TokenStore for MemoryTokenStore {
    fn get(&self, key: &TokenKey) -> Option<TokenSet> {
        lock(&self.0).get(key).cloned()
    }

    fn put(&self, key: &TokenKey, tokens: TokenSet) {
        lock(&self.0).insert(key.clone(), tokens);
    }

    fn delete(&self, key: &TokenKey) {
        lock(&self.0).remove(key);
    }
}

/// Refresh this long before the access token actually expires.
const EXPIRY_SKEW_MS: u64 = 30_000;

pub struct TokenProvider {
    key: TokenKey,
    store: Arc<dyn TokenStore>,
    endpoint: TokenEndpoint,
    clock: Arc<dyn Clock>,
    refreshing: Mutex<()>,
}

impl TokenProvider {
    pub fn new(
        key: TokenKey,
        store: Arc<dyn TokenStore>,
        endpoint: TokenEndpoint,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            key,
            store,
            endpoint,
            clock,
            refreshing: Mutex::new(()),
        }
    }

    fn do_refresh(&self, stale: &TokenSet) -> Result<Option<String>> {
        let _guard = lock(&self.refreshing);
        // Another thread may have refreshed while we waited for the lock.
        if let Some(current) = self.store.get(&self.key)
            && current.access_token != stale.access_token
        {
            return Ok(Some(current.access_token));
        }
        let Some(refresh) = stale.refresh_token.as_deref() else {
            return Ok(None);
        };
        match refresh_access_token(&self.endpoint, refresh, self.clock.as_ref()) {
            Ok(fresh) => {
                let token = fresh.access_token.clone();
                self.store.put(&self.key, fresh);
                Ok(Some(token))
            }
            Err(e) => {
                self.store.delete(&self.key);
                Err(e)
            }
        }
    }
}

impl BearerSource for TokenProvider {
    fn token(&self) -> Result<Option<String>> {
        let Some(tokens) = self.store.get(&self.key) else {
            return Ok(None);
        };
        let expiring = tokens
            .expires_at_ms
            .is_some_and(|at| at <= self.clock.now_ms() + EXPIRY_SKEW_MS);
        if !expiring {
            return Ok(Some(tokens.access_token));
        }
        self.do_refresh(&tokens)
    }

    fn refresh(&self) -> Result<Option<String>> {
        match self.store.get(&self.key) {
            Some(tokens) => self.do_refresh(&tokens),
            None => Ok(None),
        }
    }
}
