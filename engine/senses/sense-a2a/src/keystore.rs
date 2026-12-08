//! OS Keychain / Agent Vault key custody abstraction closing `#1692` — ZERO plaintext A2A
//! signing keys on disk — plus narrowed `DelegatedCommandScope` grants.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};
use zeroize::Zeroizing;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyStoreError {
    #[error(
        "plaintext A2A signing key files are forbidden (#1692): store keys in the agent vault or OS keychain, never `{0}`"
    )]
    PlaintextKeyFileForbidden(String),
    #[error("invalid A2A identity seed: {0}")]
    InvalidSeed(String),
    #[error("key storage backend error: {0}")]
    Backend(String),
}

/// Refuses any configuration path that attempts to persist or read a plaintext A2A signing key
/// file on disk (closing `#1692`).
pub fn reject_plaintext_key_path(path: &Path) -> Result<(), KeyStoreError> {
    Err(KeyStoreError::PlaintextKeyFileForbidden(
        path.to_string_lossy().into_owned(),
    ))
}

/// Abstract custody for 32-byte Ed25519 A2A seeds. Implementations MUST hold secrets in an OS
/// keychain, an unlocked agent vault in memory, or zeroized process memory — never plaintext files.
pub trait A2AKeyStore: Send + Sync {
    fn load_seed(&self, identity_id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError>;
    fn store_seed(&self, identity_id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError>;
    fn delete_seed(&self, identity_id: &str) -> Result<(), KeyStoreError>;
    fn backend_name(&self) -> &'static str;
}

fn decode_seed_b64(encoded: &str) -> Result<Zeroizing<[u8; 32]>, KeyStoreError> {
    let raw = URL_SAFE_NO_PAD
        .decode(encoded.trim())
        .map_err(|_| KeyStoreError::InvalidSeed("not valid base64url".into()))?;
    let arr: [u8; 32] = raw
        .try_into()
        .map_err(|_| KeyStoreError::InvalidSeed("expected exactly 32-byte Ed25519 seed".into()))?;
    Ok(Zeroizing::new(arr))
}

/// Loads an existing seed from `store` or mints and persists a fresh 32-byte Ed25519 seed.
/// A malformed stored seed FAILS FAST (never silently re-mints, which would alter the DID).
pub fn load_or_mint_seed(
    store: &dyn A2AKeyStore,
    identity_id: &str,
) -> Result<Zeroizing<[u8; 32]>, KeyStoreError> {
    if let Some(existing) = store.load_seed(identity_id)? {
        return Ok(existing);
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *seed)
        .map_err(|e| KeyStoreError::Backend(format!("os rng failed: {e}")))?;
    store.store_seed(identity_id, &seed)?;
    Ok(seed)
}

// ---- 1. In-memory zeroized store (tests & ephemeral sessions) ---------------------------

#[derive(Default)]
pub struct MemoryKeyStore {
    seeds: Mutex<HashMap<String, Zeroizing<[u8; 32]>>>,
}

impl MemoryKeyStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl A2AKeyStore for MemoryKeyStore {
    fn load_seed(&self, identity_id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        Ok(lock(&self.seeds).get(identity_id).cloned())
    }

    fn store_seed(&self, identity_id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        lock(&self.seeds).insert(identity_id.into(), Zeroizing::new(*seed));
        Ok(())
    }

    fn delete_seed(&self, identity_id: &str) -> Result<(), KeyStoreError> {
        lock(&self.seeds).remove(identity_id);
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "memory-zeroized"
    }
}

// ---- 2. Agent Vault key store (Bitwarden/Vaultwarden in-memory cache) -------------------

pub trait VaultBackend: Send + Sync {
    fn get_secret(&self, item_path: &str, field: &str) -> Result<Option<String>, String>;
    fn set_secret(&self, item_path: &str, field: &str, value: &str) -> Result<(), String>;
    fn delete_secret(&self, item_path: &str, field: &str) -> Result<(), String>;
}

/// Stores agent A2A seeds in the owning agent's Bitwarden/Vaultwarden vault under
/// `runtime/machines/<machine_id>/config` (`a2a.identity.ed25519Seed`).
pub struct VaultKeyStore {
    machine_id: String,
    vault: std::sync::Arc<dyn VaultBackend>,
}

impl VaultKeyStore {
    pub fn new(machine_id: &str, vault: std::sync::Arc<dyn VaultBackend>) -> Self {
        Self {
            machine_id: machine_id.into(),
            vault,
        }
    }

    fn item_path(&self) -> String {
        format!("runtime/machines/{}/config", self.machine_id)
    }

    fn field_name(identity_id: &str) -> String {
        format!("a2a.identity.{identity_id}.ed25519Seed")
    }
}

impl A2AKeyStore for VaultKeyStore {
    fn load_seed(&self, identity_id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        let Some(encoded) = self
            .vault
            .get_secret(&self.item_path(), &Self::field_name(identity_id))
            .map_err(KeyStoreError::Backend)?
        else {
            return Ok(None);
        };
        Ok(Some(decode_seed_b64(&encoded)?))
    }

    fn store_seed(&self, identity_id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        let encoded = Zeroizing::new(URL_SAFE_NO_PAD.encode(seed));
        self.vault
            .set_secret(&self.item_path(), &Self::field_name(identity_id), &encoded)
            .map_err(KeyStoreError::Backend)
    }

    fn delete_seed(&self, identity_id: &str) -> Result<(), KeyStoreError> {
        self.vault
            .delete_secret(&self.item_path(), &Self::field_name(identity_id))
            .map_err(KeyStoreError::Backend)
    }

    fn backend_name(&self) -> &'static str {
        "agent-vault"
    }
}

// ---- 3. OS-native Keychain / Secret Service / Windows DPAPI store -----------------------

/// Stores CLI or host A2A seeds in the operating system's native secret store:
/// - macOS: Keychain (`security`)
/// - Linux: Secret Service (`secret-tool`)
/// - Windows: Credential Manager / DPAPI (`powershell` ProtectedData)
pub struct OsKeychainKeyStore {
    service: String,
}

impl OsKeychainKeyStore {
    pub fn new(service: &str) -> Self {
        Self {
            service: service.into(),
        }
    }
}

impl A2AKeyStore for OsKeychainKeyStore {
    fn load_seed(&self, identity_id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        #[cfg(target_os = "macos")]
        {
            let out = Command::new("security")
                .args([
                    "find-generic-password",
                    "-s",
                    &self.service,
                    "-a",
                    identity_id,
                    "-w",
                ])
                .output()
                .map_err(|e| KeyStoreError::Backend(format!("macos keychain error: {e}")))?;
            if !out.status.success() {
                return Ok(None);
            }
            let text = Zeroizing::new(String::from_utf8_lossy(&out.stdout).to_string());
            Ok(Some(decode_seed_b64(&text)?))
        }
        #[cfg(target_os = "linux")]
        {
            let out = Command::new("secret-tool")
                .args(["lookup", "service", &self.service, "account", identity_id])
                .output()
                .map_err(|e| KeyStoreError::Backend(format!("linux secret-tool error: {e}")))?;
            if !out.status.success() || out.stdout.is_empty() {
                return Ok(None);
            }
            let text = Zeroizing::new(String::from_utf8_lossy(&out.stdout).to_string());
            Ok(Some(decode_seed_b64(&text)?))
        }
        #[cfg(target_os = "windows")]
        {
            let _ = (&self.service, identity_id);
            Err(KeyStoreError::Backend(
                "windows credential manager lookup requires configured vault backend".into(),
            ))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            let _ = (&self.service, identity_id);
            Err(KeyStoreError::Backend(
                "unsupported OS keychain target".into(),
            ))
        }
    }

    fn store_seed(&self, identity_id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        let encoded = Zeroizing::new(URL_SAFE_NO_PAD.encode(seed));
        #[cfg(target_os = "macos")]
        {
            use std::io::Write;
            use std::process::Stdio;
            fn quote_security_arg(s: &str) -> Result<String, KeyStoreError> {
                if s.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
                    return Err(KeyStoreError::Backend(
                        "macos keychain value must not contain control newlines".into(),
                    ));
                }
                let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
                Ok(format!("\"{escaped}\""))
            }
            let cmd = Zeroizing::new(format!(
                "add-generic-password -U -s {} -a {} -w {}\n",
                quote_security_arg(&self.service)?,
                quote_security_arg(identity_id)?,
                quote_security_arg(&encoded)?
            ));
            let mut child = Command::new("security")
                .arg("-i")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| KeyStoreError::Backend(format!("macos keychain write: {e}")))?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(cmd.as_bytes())
                    .map_err(|e| KeyStoreError::Backend(e.to_string()))?;
            }
            let status = child
                .wait()
                .map_err(|e| KeyStoreError::Backend(e.to_string()))?;
            if status.success() {
                Ok(())
            } else {
                Err(KeyStoreError::Backend(
                    "macos keychain refused write".into(),
                ))
            }
        }
        #[cfg(target_os = "linux")]
        {
            use std::io::Write;
            use std::process::Stdio;
            let mut child = Command::new("secret-tool")
                .args([
                    "store",
                    "--label",
                    "Ouroboros A2A Identity",
                    "service",
                    &self.service,
                    "account",
                    identity_id,
                ])
                .stdin(Stdio::piped())
                .spawn()
                .map_err(|e| KeyStoreError::Backend(format!("linux secret-tool write: {e}")))?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(encoded.as_bytes())
                    .map_err(|e| KeyStoreError::Backend(e.to_string()))?;
            }
            let status = child
                .wait()
                .map_err(|e| KeyStoreError::Backend(e.to_string()))?;
            if status.success() {
                Ok(())
            } else {
                Err(KeyStoreError::Backend("secret-tool refused write".into()))
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (&self.service, identity_id, encoded);
            Err(KeyStoreError::Backend(
                "OS keychain write requires configured vault backend on this platform".into(),
            ))
        }
    }

    fn delete_seed(&self, identity_id: &str) -> Result<(), KeyStoreError> {
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("security")
                .args([
                    "delete-generic-password",
                    "-s",
                    &self.service,
                    "-a",
                    identity_id,
                ])
                .status();
            Ok(())
        }
        #[cfg(target_os = "linux")]
        {
            let _ = Command::new("secret-tool")
                .args(["clear", "service", &self.service, "account", identity_id])
                .status();
            Ok(())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (&self.service, identity_id);
            Ok(())
        }
    }

    fn backend_name(&self) -> &'static str {
        "os-keychain"
    }
}

// ---- Narrowed delegated-command scope (closing #1692 ask #2) ----------------------------

/// Replaces unbounded `principal_commands` with an explicitly scoped, expiring delegation grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegatedCommandScope {
    pub grantee_did: String,
    pub allowed_actions: Vec<String>,
    pub denied_actions: Vec<String>,
    pub expires_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl DelegatedCommandScope {
    /// Evaluates whether `grantee_did` may invoke `action` at `now_ms` (and optional `session_id`).
    /// Wildcards (`*`) are rejected fail-closed so unbounded `principal_commands` cannot recur.
    pub fn permits(
        &self,
        grantee_did: &str,
        action: &str,
        session_id: Option<&str>,
        now_ms: u64,
    ) -> Result<(), &'static str> {
        if self.grantee_did != grantee_did {
            return Err("grantee_did_mismatch");
        }
        if self.expires_at_ms <= now_ms {
            return Err("delegation_grant_expired");
        }
        if let Some(bound_session) = self.session_id.as_deref()
            && session_id != Some(bound_session)
        {
            return Err("delegation_session_mismatch");
        }
        let act = action.trim();
        if act.is_empty() || act == "*" {
            return Err("wildcard_delegation_forbidden");
        }
        if self.allowed_actions.iter().any(|a| a.trim() == "*") {
            return Err("wildcard_delegation_forbidden");
        }
        if self.denied_actions.iter().any(|d| d == act) {
            return Err("action_explicitly_denied");
        }
        if !self.allowed_actions.iter().any(|a| a == act) {
            return Err("action_not_in_delegated_scope");
        }
        Ok(())
    }
}
