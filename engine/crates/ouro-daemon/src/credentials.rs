//! Credential custody for `ouro-daemon`: in-memory cache backed by the agent vault and OS
//! keychain, with explicit opt-in headless env/stdin fallback for tests and non-interactive runs.
//!
//! Raw provider credentials are never written to disk as plaintext files. Every resolved secret
//! is held in zeroized process memory and registered with [`SecretRedactor`] so it cannot leak
//! into logs, telemetry, errors, or HTTP responses.

use ouro_core::redact::SecretRedactor;
use serde::Serialize;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    Memory,
    Vault,
    Keychain,
    File,
    Stdin,
    Env,
    Synthetic,
}

impl CredentialSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Vault => "vault",
            Self::Keychain => "keychain",
            Self::File => "file",
            Self::Stdin => "stdin",
            Self::Env => "env",
            Self::Synthetic => "synthetic",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    #[error("no credential found for provider `{provider}`")]
    Missing { provider: String },
    #[error("credential store `{backend}` error: {detail}")]
    Backend {
        backend: &'static str,
        detail: String,
    },
    #[error("invalid credential for `{provider}`: {detail}")]
    Invalid { provider: String, detail: String },
}

pub struct ResolvedCredential {
    pub secret: Zeroizing<String>,
    pub source: CredentialSource,
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredential")
            .field("source", &self.source)
            .field("secret", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CredentialStatus {
    pub provider: String,
    pub configured: bool,
    pub source: Option<CredentialSource>,
    pub vault_configured: bool,
    pub keychain_backend: &'static str,
}

/// Abstract agent vault backend (Bitwarden/Vaultwarden in-memory unlocked client or test fake).
pub trait VaultSecretBackend: Send + Sync {
    fn get_secret(&self, item_path: &str, field: &str) -> Result<Option<String>, String>;
    fn set_secret(&self, item_path: &str, field: &str, value: &str) -> Result<(), String>;
    fn delete_secret(&self, item_path: &str, field: &str) -> Result<(), String>;
    fn backend_name(&self) -> &'static str;
}

/// In-memory vault backend for headless tests and embedded unlocked caches.
#[derive(Default)]
pub struct MemoryVaultBackend {
    items: Mutex<HashMap<(String, String), Zeroizing<String>>>,
}

impl MemoryVaultBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VaultSecretBackend for MemoryVaultBackend {
    fn get_secret(&self, item_path: &str, field: &str) -> Result<Option<String>, String> {
        let guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard
            .get(&(item_path.into(), field.into()))
            .map(|v| v.as_str().to_string()))
    }

    fn set_secret(&self, item_path: &str, field: &str, value: &str) -> Result<(), String> {
        let mut guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            (item_path.into(), field.into()),
            Zeroizing::new(value.to_string()),
        );
        Ok(())
    }

    fn delete_secret(&self, item_path: &str, field: &str) -> Result<(), String> {
        let mut guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(item_path.into(), field.into()));
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "memory-vault"
    }
}

/// OS native keychain / credential manager abstraction.
pub trait KeychainBackend: Send + Sync {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String>;
    fn get_before(
        &self,
        service: &str,
        account: &str,
        _deadline: Instant,
    ) -> Result<Option<String>, String> {
        self.get(service, account)
    }
    fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String>;
    fn delete(&self, service: &str, account: &str) -> Result<(), String>;
    fn backend_name(&self) -> &'static str;
}

/// In-memory keychain backend for deterministic headless tests.
#[derive(Default)]
pub struct MemoryKeychain {
    entries: Mutex<HashMap<(String, String), Zeroizing<String>>>,
}

impl MemoryKeychain {
    pub fn new() -> Self {
        Self::default()
    }
}

impl KeychainBackend for MemoryKeychain {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard
            .get(&(service.into(), account.into()))
            .map(|v| v.as_str().to_string()))
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            (service.into(), account.into()),
            Zeroizing::new(secret.to_string()),
        );
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(service.into(), account.into()));
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "memory-keychain"
    }
}

/// Native OS keychain adapter:
/// - macOS: `security` Keychain
/// - Linux: `secret-tool` (freedesktop Secret Service)
/// - Windows: PowerShell DPAPI / Credential Manager helper (or clean unavailable error if absent)
#[derive(Debug, Default, Clone, Copy)]
pub struct OsKeychain;

/// Runs `cmd`, stopping it and all it started at `deadline` (`TimedOut`). With a deadline its
/// stdin and stderr are null, so only what it prints to stdout comes back.
pub fn output_by(
    cmd: &mut Command,
    deadline: Option<Instant>,
) -> std::io::Result<std::process::Output> {
    output_until(cmd, &|| deadline.is_some_and(|end| Instant::now() >= end))
}

/// Runs `cmd`, stopping it and all it started once `stop` says so (`TimedOut`).
pub(crate) fn output_until(
    cmd: &mut Command,
    stop: &dyn Fn() -> bool,
) -> std::io::Result<std::process::Output> {
    use std::io::ErrorKind;
    use std::process::Stdio;
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

    if stop() {
        return Err(ErrorKind::TimedOut.into());
    }
    ouro_core::hooks::own_process_group(cmd);
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    loop {
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(out) => return out,
            Err(RecvTimeoutError::Timeout) if !stop() => {}
            Err(_) => {
                ouro_core::hooks::kill_group(pid);
                // The thread reaps it, at once unless something it started left the group.
                let _ = rx.recv_timeout(Duration::from_secs(1));
                return Err(ErrorKind::TimedOut.into());
            }
        }
    }
}

/// The `ouro` that reads the vault of the agent in `bundle`, and the name it knows the agent by.
/// `None` for an agent without a vault.
pub(crate) fn vault_cli(bundle: &Path) -> Option<(PathBuf, String)> {
    let agent = std::fs::read_to_string(bundle.join("agent.json")).ok()?;
    let agent: serde_json::Value = serde_json::from_str(&agent).ok()?;
    agent["vault"]["email"].as_str()?;
    // `ouro` knows an agent by its folder there, so for any other bundle it would open the wrong
    // agent's vault.
    let home = ouro_mind::user_home_dir()?;
    let name = bundle.file_name()?.to_str()?.strip_suffix(".ouro")?;
    let theirs = home.join("AgentBundles").join(format!("{name}.ouro"));
    if theirs.canonicalize().ok()? != bundle.canonicalize().ok()? {
        return None;
    }
    let ouro = Some(home.join(".ouro-cli/bin/ouro")).filter(|p| p.exists());
    Some((ouro.unwrap_or_else(|| "ouro".into()), name.into()))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[test]
#[allow(clippy::unwrap_used)]
fn stalled_lookup_stops_and_reaps_the_helper() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new("sh");
    cmd.current_dir(dir.path())
        .args(["-c", "echo $$ > pid; exec sleep 10"]);
    let error = output_by(&mut cmd, Some(Instant::now() + Duration::from_secs(1))).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    let pid = std::fs::read_to_string(dir.path().join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(ouro_sandbox::inspect_process(pid).is_none());
}

impl OsKeychain {
    fn lookup(
        &self,
        service: &str,
        account: &str,
        deadline: Option<Instant>,
    ) -> Result<Option<String>, String> {
        #[cfg(target_os = "macos")]
        let out = match output_by(
            Command::new("security").args([
                "find-generic-password",
                "-s",
                service,
                "-a",
                account,
                "-w",
            ]),
            deadline,
        ) {
            Ok(o) => o,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("macOS keychain unavailable: {e}")),
        };
        #[cfg(target_os = "linux")]
        let out = match output_by(
            Command::new("secret-tool").args(["lookup", "service", service, "account", account]),
            deadline,
        ) {
            Ok(o) => o,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("linux secret-tool unavailable: {e}")),
        };
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            if !out.status.success() {
                #[cfg(target_os = "macos")]
                if out.status.code() != Some(44) {
                    // errSecItemNotFound (-25300) is the security tool's exit 44.
                    return Err(format!("macOS keychain lookup failed ({})", out.status));
                }
                return Ok(None);
            }
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok((!text.is_empty()).then_some(text))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (service, account, deadline, Command::new("cmd"));
            Ok(None)
        }
    }
}

impl KeychainBackend for OsKeychain {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        self.lookup(service, account, None)
    }

    fn get_before(
        &self,
        service: &str,
        account: &str,
        deadline: Instant,
    ) -> Result<Option<String>, String> {
        self.lookup(service, account, Some(deadline))
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            use std::io::Write;
            use std::process::Stdio;
            fn quote_security_arg(s: &str) -> Result<String, String> {
                if s.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
                    return Err("macOS keychain value must not contain control newlines".into());
                }
                let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
                Ok(format!("\"{escaped}\""))
            }
            let cmd = Zeroizing::new(format!(
                "add-generic-password -U -s {} -a {} -w {}\n",
                quote_security_arg(service)?,
                quote_security_arg(account)?,
                quote_security_arg(secret)?
            ));
            let mut child = Command::new("security")
                .arg("-i")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("macOS keychain write failed: {e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(cmd.as_bytes())
                    .map_err(|e| format!("failed piping secret to macOS security: {e}"))?;
            }
            let status = child
                .wait()
                .map_err(|e| format!("macOS keychain wait failed: {e}"))?;
            if status.success() {
                Ok(())
            } else {
                Err("macOS keychain refused credential write".into())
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
                    "Ouroboros Provider Credential",
                    "service",
                    service,
                    "account",
                    account,
                ])
                .stdin(Stdio::piped())
                .spawn()
                .map_err(|e| format!("linux secret-tool write failed: {e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(secret.as_bytes())
                    .map_err(|e| format!("failed piping secret to secret-tool: {e}"))?;
            }
            let status = child
                .wait()
                .map_err(|e| format!("secret-tool wait failed: {e}"))?;
            if status.success() {
                Ok(())
            } else {
                Err("linux secret-tool refused credential write".into())
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (service, account, secret, Command::new("cmd"));
            Err(
                "OS keychain write requires a configured vault backend or unlocked desktop keychain on this platform"
                    .into(),
            )
        }
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("security")
                .args(["delete-generic-password", "-s", service, "-a", account])
                .status();
            Ok(())
        }
        #[cfg(target_os = "linux")]
        {
            let _ = Command::new("secret-tool")
                .args(["clear", "service", service, "account", account])
                .status();
            Ok(())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (service, account);
            Ok(())
        }
    }

    fn backend_name(&self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            "macos-keychain"
        }
        #[cfg(target_os = "linux")]
        {
            "linux-secret-service"
        }
        #[cfg(target_os = "windows")]
        {
            "windows-credential-manager"
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            "os-keychain"
        }
    }
}

/// Options controlling one credential lookup.
#[derive(Clone, Default)]
pub struct CredentialLookup {
    /// Explicit inline secret supplied via `--credential-stdin` or `--credential-file`.
    pub inline: Option<(String, CredentialSource)>,
    /// Allow fallback to standard provider environment variables (for headless CI/test harnesses).
    pub allow_env_fallback: bool,
    /// Optional hermetic env map used instead of `std::env::var` when testing env fallback.
    pub env_override: Option<HashMap<String, String>>,
}

impl fmt::Debug for CredentialLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialLookup")
            .field(
                "inline",
                &self.inline.as_ref().map(|(_, s)| ("<redacted>", *s)),
            )
            .field("allow_env_fallback", &self.allow_env_fallback)
            .field("has_env_override", &self.env_override.is_some())
            .finish()
    }
}

pub fn provider_env_keys(provider: &str) -> Vec<String> {
    let norm = provider
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    let mut keys = vec![format!("OURO_CREDENTIAL_{norm}")];
    match provider {
        "anthropic" => keys.push("ANTHROPIC_API_KEY".into()),
        "openai" | "openai-compat" | "openai-codex" => keys.push("OPENAI_API_KEY".into()),
        "github-copilot" | "copilot" => {
            keys.push("COPILOT_GITHUB_TOKEN".into());
            keys.push("GITHUB_TOKEN".into());
        }
        "minimax" => keys.push("MINIMAX_API_KEY".into()),
        "azure" => keys.push("AZURE_OPENAI_API_KEY".into()),
        "tavily" => keys.push("TAVILY_API_KEY".into()),
        "brave-search" => keys.push("BRAVE_SEARCH_API_KEY".into()),
        _ => {}
    }
    keys
}

pub struct CredentialManager {
    agent_name: String,
    memory: RwLock<HashMap<String, Zeroizing<String>>>,
    vault: Option<Arc<dyn VaultSecretBackend>>,
    keychain: Arc<dyn KeychainBackend>,
    redactor: Arc<SecretRedactor>,
}

impl CredentialManager {
    pub fn new(agent_name: impl Into<String>, redactor: Arc<SecretRedactor>) -> Self {
        Self {
            agent_name: agent_name.into(),
            memory: RwLock::new(HashMap::new()),
            vault: None,
            keychain: Arc::new(OsKeychain),
            redactor,
        }
    }

    pub fn with_vault(mut self, vault: Arc<dyn VaultSecretBackend>) -> Self {
        self.vault = Some(vault);
        self
    }

    pub fn with_keychain(mut self, keychain: Arc<dyn KeychainBackend>) -> Self {
        self.keychain = keychain;
        self
    }

    fn service_name(&self) -> String {
        format!("ouroboros-v2.{}", self.agent_name)
    }

    fn item_path(provider: &str) -> String {
        format!("providers/{provider}")
    }

    /// Registers an additional secret value (such as an inner token extracted from a structured
    /// JSON credential payload) with the daemon's [`SecretRedactor`].
    pub fn register_redaction(&self, secret: &str) {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            self.redactor.add_vault_value(trimmed);
        }
    }

    /// Resolves a `vault:<item>/<field>` or `vault?:<item>/<field>` secret reference through the
    /// configured agent vault (falling back to OS keychain entries for this agent) and registers
    /// any resolved secret with [`SecretRedactor`] so it cannot leak into outputs or logs.
    pub fn resolve_vault_ref(
        &self,
        item_path: &str,
        field: &str,
    ) -> Result<Option<Zeroizing<String>>, CredentialError> {
        self.resolve_vault_ref_before(item_path, field, None)
    }

    pub(crate) fn resolve_vault_ref_before(
        &self,
        item_path: &str,
        field: &str,
        deadline: Option<Instant>,
    ) -> Result<Option<Zeroizing<String>>, CredentialError> {
        let item = item_path.trim();
        let field = field.trim();
        if item.is_empty() || field.is_empty() {
            return Err(CredentialError::Invalid {
                provider: item_path.into(),
                detail: "vault reference must specify non-empty `<item>/<field>`".into(),
            });
        }
        if let Some(vault) = &self.vault {
            match vault.get_secret(item, field) {
                Ok(Some(val)) if !val.trim().is_empty() => {
                    let trimmed = val.trim();
                    self.register_redaction(trimmed);
                    return Ok(Some(Zeroizing::new(trimmed.to_string())));
                }
                Ok(_) => {}
                Err(detail) => {
                    return Err(CredentialError::Backend {
                        backend: vault.backend_name(),
                        detail,
                    });
                }
            }
        }
        let lookup = |account: &str| match deadline {
            Some(end) if Instant::now() >= end => Ok(None),
            Some(end) => self.keychain.get_before(&self.service_name(), account, end),
            None => self.keychain.get(&self.service_name(), account),
        };
        let compound = format!("{item}/{field}");
        if let Ok(Some(val)) = lookup(&compound)
            && !val.trim().is_empty()
        {
            let trimmed = val.trim();
            self.register_redaction(trimmed);
            return Ok(Some(Zeroizing::new(trimmed.to_string())));
        }
        if let Ok(Some(val)) = lookup(item) {
            let trimmed = val.trim();
            if trimmed.starts_with('{')
                && let Ok(serde_json::Value::Object(map)) =
                    serde_json::from_str::<serde_json::Value>(trimmed)
                && let Some(inner) = map.get(field).and_then(serde_json::Value::as_str)
            {
                let inner = inner.trim();
                if !inner.is_empty() {
                    self.register_redaction(inner);
                    return Ok(Some(Zeroizing::new(inner.to_string())));
                }
            }
        }
        Ok(None)
    }

    fn cache_secret(&self, provider: &str, secret: &str) -> Zeroizing<String> {
        let trimmed = secret.trim();
        self.redactor.add_vault_value(trimmed);
        if trimmed.starts_with('{')
            && let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(trimmed)
        {
            for key in [
                "token",
                "githubToken",
                "apiKey",
                "api_key",
                "secret",
                "access_token",
                "accessToken",
            ] {
                if let Some(inner) = map.get(key).and_then(serde_json::Value::as_str) {
                    let inner = inner.trim();
                    if !inner.is_empty() {
                        self.redactor.add_vault_value(inner);
                    }
                }
            }
        }
        let z = Zeroizing::new(trimmed.to_string());
        if let Ok(mut guard) = self.memory.write() {
            guard.insert(provider.to_string(), z.clone());
        }
        z
    }

    /// Loads one provider credential from: inline (stdin/file) -> in-memory cache -> agent vault
    /// -> OS keychain -> optional headless env fallback.
    pub fn resolve(
        &self,
        provider: &str,
        lookup: &CredentialLookup,
    ) -> Result<ResolvedCredential, CredentialError> {
        if let Some((raw, source)) = &lookup.inline {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let secret = self.cache_secret(provider, trimmed);
                return Ok(ResolvedCredential {
                    secret,
                    source: *source,
                });
            }
        }
        if let Ok(guard) = self.memory.read()
            && let Some(cached) = guard.get(provider)
            && !cached.is_empty()
        {
            return Ok(ResolvedCredential {
                secret: cached.clone(),
                source: CredentialSource::Memory,
            });
        }
        if let Some(val) = self.provider_vault_secret(provider)? {
            return Ok(ResolvedCredential {
                secret: self.cache_secret(provider, &val),
                source: CredentialSource::Vault,
            });
        }
        let item = Self::item_path(provider);
        let keychain_error = match self.keychain.get(&self.service_name(), &item) {
            Ok(Some(val)) if !val.trim().is_empty() => {
                return Ok(ResolvedCredential {
                    secret: self.cache_secret(provider, &val),
                    source: CredentialSource::Keychain,
                });
            }
            Ok(_) => None,
            Err(detail) => Some(CredentialError::Backend {
                backend: self.keychain.backend_name(),
                detail,
            }),
        };
        if lookup.allow_env_fallback {
            for key in provider_env_keys(provider) {
                let found = match &lookup.env_override {
                    Some(map) => map.get(&key).cloned(),
                    None => std::env::var(&key).ok(),
                };
                if let Some(val) = found
                    && !val.trim().is_empty()
                {
                    let secret = self.cache_secret(provider, &val);
                    return Ok(ResolvedCredential {
                        secret,
                        source: CredentialSource::Env,
                    });
                }
            }
        }
        Err(keychain_error.unwrap_or_else(|| CredentialError::Missing {
            provider: provider.into(),
        }))
    }

    fn provider_vault_secret(
        &self,
        provider: &str,
    ) -> Result<Option<Zeroizing<String>>, CredentialError> {
        let Some(vault) = &self.vault else {
            return Ok(None);
        };
        let item = Self::item_path(provider);
        for field in ["apiKey", "token", "secret"] {
            let val = vault
                .get_secret(&item, field)
                .map_err(|detail| CredentialError::Backend {
                    backend: vault.backend_name(),
                    detail,
                })?
                .map(Zeroizing::new);
            if val.as_ref().is_some_and(|v| !v.trim().is_empty()) {
                return Ok(val);
            }
        }
        Ok(None)
    }

    /// The providers whose credential this process holds in memory, by name only.
    pub fn held_providers(&self) -> Vec<String> {
        let mut held: Vec<String> = self
            .memory
            .read()
            .map(|guard| guard.keys().cloned().collect())
            .unwrap_or_default();
        held.sort();
        held
    }

    /// Whether this process has an agent vault to read at all. Without one, `false` from
    /// [`Self::provider_has_vault_copy`] proves nothing about the vault.
    pub fn vault_connected(&self) -> bool {
        self.vault.is_some()
    }

    /// Proof of a vault copy, not merely a working credential in memory or the OS keychain.
    pub fn provider_has_vault_copy(&self, provider: &str) -> Result<bool, CredentialError> {
        Ok(self.provider_vault_secret(provider)?.is_some())
    }

    /// Stores a provider credential in the agent vault (if configured) or OS keychain, and primes
    /// the in-memory cache + secret redactor. Never writes plaintext secret files to disk.
    pub fn store(&self, provider: &str, secret: &str) -> Result<CredentialSource, CredentialError> {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            return Err(CredentialError::Invalid {
                provider: provider.into(),
                detail: "credential must not be empty".into(),
            });
        }
        if matches!(provider, "github-copilot" | "copilot") {
            ouro_providers::CopilotConfig::from_credential_str(trimmed).map_err(|e| {
                CredentialError::Invalid {
                    provider: provider.into(),
                    detail: e.to_string(),
                }
            })?;
        }
        let item = Self::item_path(provider);
        let source = if let Some(vault) = &self.vault {
            vault
                .set_secret(&item, "apiKey", trimmed)
                .map_err(|detail| CredentialError::Backend {
                    backend: vault.backend_name(),
                    detail,
                })?;
            CredentialSource::Vault
        } else {
            self.keychain
                .set(&self.service_name(), &item, trimmed)
                .map_err(|detail| CredentialError::Backend {
                    backend: self.keychain.backend_name(),
                    detail,
                })?;
            CredentialSource::Keychain
        };
        let _ = self.cache_secret(provider, trimmed);
        Ok(source)
    }

    /// Removes a provider credential from memory, vault, and keychain.
    pub fn delete(&self, provider: &str) -> Result<(), CredentialError> {
        if let Ok(mut guard) = self.memory.write() {
            guard.remove(provider);
        }
        let item = Self::item_path(provider);
        if let Some(vault) = &self.vault {
            for field in ["apiKey", "token", "secret"] {
                let _ = vault.delete_secret(&item, field);
            }
        }
        let _ = self.keychain.delete(&self.service_name(), &item);
        Ok(())
    }

    /// Checks whether a provider credential is available without exposing its value.
    pub fn status(&self, provider: &str, allow_env: bool) -> CredentialStatus {
        let lookup = CredentialLookup {
            allow_env_fallback: allow_env,
            ..CredentialLookup::default()
        };
        let resolved = self.resolve(provider, &lookup).ok();
        CredentialStatus {
            provider: provider.into(),
            configured: resolved.is_some(),
            source: resolved.map(|r| r.source),
            vault_configured: self.vault.is_some(),
            keychain_backend: self.keychain.backend_name(),
        }
    }

    /// Clears the in-memory cache so the next resolve reloads from vault/keychain (`provider refresh`).
    pub fn clear_cache(&self) -> usize {
        if let Ok(mut guard) = self.memory.write() {
            let n = guard.len();
            guard.clear();
            n
        } else {
            0
        }
    }
}
