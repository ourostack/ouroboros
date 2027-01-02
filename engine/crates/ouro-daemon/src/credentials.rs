//! Credential custody for `ouro-daemon`: in-memory cache backed by the agent vault and OS
//! keychain, with explicit opt-in headless env/stdin fallback for tests and non-interactive runs.
//!
//! Raw provider credentials are never written to disk as plaintext files. Every resolved secret
//! is held in zeroized process memory and registered with [`SecretRedactor`] so it cannot leak
//! into logs, telemetry, errors, or HTTP responses.

#[cfg(target_os = "linux")]
use crate::linux_keyring::LinuxKeyring;
#[cfg(target_os = "macos")]
use ouro_core::exec::OutputOnceEnded;
use ouro_core::macos_keychain as mac;
pub(crate) use ouro_core::ouro_cli::output_by;
use ouro_core::redact::SecretRedactor;
use ouro_core::{ModelError, NotYet};
use ouro_vault::AgentVault;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
#[cfg(any(
    target_os = "macos",
    all(target_os = "linux", any(test, feature = "stand-in"))
))]
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    Memory,
    Vault,
    Keychain,
    /// A file sealed to this machine and user, where no Linux keyring answers.
    #[serde(rename = "sealed-file")]
    SealedFile,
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
            Self::SealedFile => "sealed-file",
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
    #[error(
        "this machine holds a different `{provider}` API key from the one in the agent's vault"
    )]
    Differs { provider: String },
}

/// How [`CredentialError::Backend`] names the agent's own vault.
const AGENT_VAULT: &str = "vaultwarden";

impl CredentialError {
    fn is_unread_vault(&self) -> bool {
        matches!(self, Self::Backend { backend, .. } if *backend == AGENT_VAULT)
    }

    /// The backend trait carries string errors. Only the Mac save adapter's own diagnostics
    /// need a more specific repair than the existing credential-store guidance.
    pub fn macos_save_repair(&self) -> Option<(&str, &'static str)> {
        let Self::Backend {
            backend: "macos-keychain",
            detail,
        } = self
        else {
            return None;
        };
        match detail.as_str() {
            mac::NO_DEFAULT | mac::MISSING_FILE => Some((detail, mac::CHOOSE_DEFAULT)),
            why if why.starts_with(mac::CHECK_FAILED) => Some((
                why,
                "Check access to the default keychain in Keychain Access, then retry the save",
            )),
            mac::UNCONFIRMED => Some((
                mac::UNCONFIRMED,
                "Check the default keychain in Keychain Access, then retry the save",
            )),
            mac::TIMED_OUT => Some((
                mac::TIMED_OUT,
                "Check whether the credential was saved before trying again",
            )),
            _ => None,
        }
    }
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
    /// Why a credential that may be here couldn't be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// Set when it is the vault's because this machine's own couldn't be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vault_instead: Option<VaultInstead>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupStatus {
    Present,
    Verified,
    Refused,
    Inconclusive,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct VaultCopy {
    pub status: BackupStatus,
    /// Compared with the credential already loaded for this sign-in, if any.
    pub token_differs: Option<bool>,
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

/// Why a store that showed no item may still hold one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unseen {
    /// It lists the item but won't show it.
    Locked,
    /// It didn't answer in time.
    Slow,
    /// It can't be asked, as on a host whose keyring has no D-Bus.
    NoAnswer(String),
    /// Reading it failed.
    Failed(String),
}

impl std::fmt::Display for Unseen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locked => write!(f, "the keyring is locked and holds one"),
            Self::Slow => write!(f, "the keyring didn't answer in time"),
            Self::NoAnswer(why) if why.is_empty() => write!(f, "the keyring can't be asked"),
            Self::NoAnswer(why) => write!(f, "the keyring can't be asked: {why}"),
            Self::Failed(why) => write!(f, "{why}"),
        }
    }
}

/// That a credential in use is the vault's because this machine's own couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct VaultInstead {
    pub provider: String,
    pub why: String,
    /// Whether nothing shows that this machine holds one at all. A host whose keyring never works
    /// is always like this.
    pub only_maybe: bool,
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
    /// Puts back a copy of a secret the agent's vault holds, on a machine that holds none.
    fn set_copy(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        self.set(service, account, secret)
    }
    /// Takes the vault's copy in place of the one here.
    fn replace_with_copy(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        self.set(service, account, secret)
    }
    /// Whether this item is known to be absent, rather than out of reach for now.
    fn surely_holds_none(&self, service: &str, account: &str) -> bool {
        matches!(
            self.get(service, account),
            Ok(held) if held.as_deref().is_none_or(|held| held.trim().is_empty())
        )
    }
    /// Why this item may be held although [`Self::get`] showed none.
    fn unseen(&self, _service: &str, _account: &str, _deadline: Instant) -> Option<Unseen> {
        None
    }
    fn delete(&self, service: &str, account: &str) -> Result<(), String>;
    /// Whether this item is in a file sealed to the machine because no keyring took it.
    fn is_sealed(&self, _service: &str, _account: &str) -> bool {
        false
    }
    fn backend_name(&self) -> &'static str;
}

/// Proves that `keychain` keeps a secret, with a made-up one it removes again.
pub fn can_keep(keychain: &dyn KeychainBackend) -> Result<CredentialSource, String> {
    let (service, account) = ("ouroboros-v2", format!("can-keep-{}", std::process::id()));
    keychain.set(service, &account, "made-up")?;
    let sealed = keychain.is_sealed(service, &account);
    let read = keychain.get(service, &account);
    let deleted = keychain.delete(service, &account);
    // A keyring that wouldn't take it can't be asked to remove it either, and holds nothing.
    if !sealed || keychain.is_sealed(service, &account) {
        deleted?;
    }
    match read?.as_deref() {
        Some("made-up") if sealed => Ok(CredentialSource::SealedFile),
        Some("made-up") => Ok(CredentialSource::Keychain),
        _ => Err("it took a test secret but didn't give it back".into()),
    }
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
/// - Windows: a DPAPI file only this Windows account can open
#[derive(Debug, Default, Clone, Copy)]
pub struct OsKeychain;

/// The name an agent's second Copilot sign-in is stored under, beside `github-copilot`. It is used
/// while GitHub refuses the first.
pub const SECOND_COPILOT: &str = "github-copilot-second";

/// Whether `provider` is a name a lane gives GitHub Copilot.
pub(crate) fn is_copilot(provider: &str) -> bool {
    matches!(provider, "github-copilot" | "copilot")
}

/// The vault item for a v2 model provider. Other credentials, including tool keys, stay local.
pub fn vault_provider(provider: &str) -> Option<&str> {
    match provider {
        "github-copilot" | "copilot" => Some("github-copilot"),
        SECOND_COPILOT => Some(SECOND_COPILOT),
        _ if ouro_vault::takes_api_key(provider) => Some(provider),
        _ => None,
    }
}

// 30 s: a first vault sync takes seconds (Ari's agents, 2026-12-23).
const VAULT_WAIT: Duration = Duration::from_secs(30);

/// Provider credentials in an agent's own vault, using this machine's saved unlock.
fn provider_vault(vault: AgentVault) -> (Arc<ProviderVaultReader>, Arc<ProviderVaultSaver>) {
    let keep = vault.clone();
    let read = move |name: &str| {
        if ouro_vault::takes_api_key(name) {
            let provider = name.to_owned();
            return Ok(vault.within(VAULT_WAIT, move |v| v.provider_api_key(&provider))?);
        }
        let item = CredentialManager::item_path(name);
        let Some(text) = vault.within(VAULT_WAIT, move |v| v.copilot_credential(&item))? else {
            return Ok(None);
        };
        ouro_providers::CopilotConfig::from_credential_str(&text)
            .map_err(|_| "the vault holds an invalid Copilot credential")?;
        Ok(Some(text))
    };
    let save = move |name: &str, secret: Option<&str>| {
        let name = name.to_owned();
        let secret = secret.map(|secret| Zeroizing::new(secret.to_owned()));
        Ok(keep.within(VAULT_WAIT, move |v| match &secret {
            Some(secret) if ouro_vault::takes_api_key(&name) => {
                v.save_provider_api_key(&name, secret)
            }
            Some(secret) => v.save_copilot_credential(&CredentialManager::item_path(&name), secret),
            None => v.remove(&CredentialManager::item_path(&name)),
        })?)
    };
    (Arc::new(read), Arc::new(save))
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn a_retry_reads_the_supported_vault_afresh_without_writing_back_a_stale_answer() {
    let keychain = Arc::new(MemoryKeychain::new());
    let stored = Arc::new(Mutex::new("old-spare"));
    let vault = Arc::clone(&stored);
    let credentials = CredentialManager::new("test", Arc::new(SecretRedactor::new()))
        .with_keychain(keychain.clone())
        .with_provider_vault(Arc::new(move |name| {
            assert_eq!(name, SECOND_COPILOT);
            Ok(Some(vault.lock().unwrap().to_string().into()))
        }));
    let credentials = Arc::new(credentials);
    let minute = Duration::from_secs(60);
    let look = |as_of, now_ms| {
        let look = credentials.look_in_vault(SECOND_COPILOT, as_of, minute, now_ms)?;
        while look.answer().is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
        look.answer().unwrap().clone().unwrap()
    };
    assert!(credentials.provider_has_vault_copy(SECOND_COPILOT).unwrap());
    *stored.lock().unwrap() = "new-spare";
    let before = credentials.times_forgotten(SECOND_COPILOT);
    let found = look(before, 0).unwrap();
    assert_eq!(found.as_str(), "new-spare");
    *stored.lock().unwrap() = "newer-spare";
    assert_eq!(look(before, 59_999).unwrap().as_str(), "new-spare");
    assert_eq!(look(before, 60_000).unwrap().as_str(), "newer-spare");
    let found = credentials
        .for_retry(SECOND_COPILOT, &found, CredentialSource::Vault)
        .unwrap();
    assert!(
        keychain
            .get("ouroboros-v2.test", "providers/github-copilot-second")
            .unwrap()
            .is_none()
    );
    credentials.delete(SECOND_COPILOT).unwrap();
    assert!(!credentials.take_repair(SECOND_COPILOT, before, found, false));
    assert!(credentials.held_providers().is_empty());
    assert!(look(before, 60_000).is_none(), "it was replaced since");
    let other = credentials.look_in_vault("unsupported", 0, minute, 0);
    assert!(other.is_none());
    let news = |now_ms| credentials.unread_is_news(SECOND_COPILOT, minute, now_ms);
    assert_eq!([news(0), news(59_999), news(60_000)], [true, false, true]);
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn a_retry_never_takes_a_keychain_that_cannot_be_read_for_an_empty_one() {
    struct Locks(MemoryKeychain, std::sync::atomic::AtomicBool);
    impl KeychainBackend for Locks {
        fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("locked".into());
            }
            self.0.get(service, account)
        }
        fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
            self.0.set(service, account, secret)
        }
        fn delete(&self, service: &str, account: &str) -> Result<(), String> {
            self.0.delete(service, account)
        }
        fn backend_name(&self) -> &'static str {
            "locks"
        }
    }
    let keychain = Arc::new(Locks(MemoryKeychain::new(), true.into()));
    let item = "providers/github-copilot";
    keychain.set("ouroboros-v2.test", item, "repaired").unwrap();
    let credentials = CredentialManager::new("test", Arc::new(SecretRedactor::new()))
        .with_keychain(keychain.clone());
    let retry = || credentials.read_kept("github-copilot", crate::providers::LOOK_AGAIN);
    assert!(matches!(retry(), Err(CredentialError::Backend { .. })));
    keychain.1.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(retry().unwrap().unwrap().secret.as_str(), "repaired");

    // One that already used the vault's looks there again.
    keychain.1.store(true, std::sync::atomic::Ordering::SeqCst);
    let credentials = credentials.with_provider_vault(Arc::new(|_: &str| {
        Ok(Some(Zeroizing::new("from-vault".to_string())))
    }));
    let used = credentials.resolve("github-copilot", &CredentialLookup::default());
    assert_eq!(used.unwrap().secret.as_str(), "from-vault");
    let retry = || credentials.read_kept("github-copilot", crate::providers::LOOK_AGAIN);
    assert!(retry().unwrap().is_none());
    assert_eq!(credentials.vault_instead()[0].why, "locked");
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn a_retry_reads_an_api_key_from_the_vault_and_writes_nothing() {
    let keychain = Arc::new(MemoryKeychain::new());
    let credentials = Arc::new(
        CredentialManager::new("test", Arc::new(SecretRedactor::new()))
            .with_keychain(keychain.clone())
            .with_provider_vault(Arc::new(|name| {
                assert_eq!(name, "anthropic");
                Ok(Some("sk-synthetic".to_string().into()))
            })),
    );
    assert!(
        credentials
            .read_kept("anthropic", crate::providers::LOOK_AGAIN)
            .unwrap()
            .is_none()
    );
    let as_of = credentials.times_forgotten("anthropic");
    let look = credentials
        .look_in_vault("anthropic", as_of, Duration::from_secs(60), 0)
        .unwrap();
    while look.answer().is_none() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let found = look.answer().unwrap().clone().unwrap().unwrap();
    assert_eq!(found.as_str(), "sk-synthetic");
    let kept = keychain.get("ouroboros-v2.test", "providers/anthropic");
    assert!(kept.unwrap().is_none());
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn a_working_sign_in_beside_the_refused_one_is_kept() {
    let keychain = Arc::new(MemoryKeychain::new());
    let name = "github-copilot";
    keychain
        .set("ouroboros-v2.test", "providers/github-copilot", "stored")
        .unwrap();
    let credentials =
        CredentialManager::new("test", Arc::new(SecretRedactor::new())).with_keychain(keychain);
    // As `up --credential-stdin` gives it.
    credentials.cache_secret(name, "handed", None);
    let standing = credentials.standing(name);
    let repair = |keep_working| {
        let as_of = credentials.times_forgotten(name);
        let found = credentials
            .read_kept(name, crate::providers::LOOK_AGAIN)
            .unwrap()
            .unwrap();
        credentials.take_repair(name, as_of, found, keep_working)
    };
    let held = || credentials.memory.read().unwrap()[name].to_string();
    standing.answered(1);
    assert!(!repair(true));
    assert_eq!(held(), "handed");
    let refused = ModelError::SignInRefused {
        provider: None,
        why: "401".into(),
    };
    standing.refused(&refused, 2, false);
    assert!(repair(true));
    assert_eq!(held(), "stored");
    // Another turn's answer can clear the refusal of the sign-in this turn waits for.
    credentials.cache_secret(name, "handed", None);
    credentials.standing(name).answered(3);
    assert!(repair(false));
    assert_eq!(held(), "stored");
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn a_copilot_credential_goes_to_the_agents_vault_and_comes_back() {
    let home = tempfile::tempdir().unwrap();
    let server = ouro_vault::stand_in::StandIn::start("ada@ouro.bot", "open sesame");
    let (read, save) = provider_vault(server.vault(home.path(), "ada"));
    let first = "github-copilot";
    assert_eq!(read(first), Ok(None));
    let secret = r#"{"githubToken":"synthetic","baseUrl":"https://copilot.invalid"}"#;
    save(first, Some(secret)).unwrap();
    let kept = read(first).unwrap().unwrap();
    let kept = ouro_providers::CopilotConfig::from_credential_str(&kept).unwrap();
    assert_eq!(kept.base_url, "https://copilot.invalid");
    assert!(
        save(first, Some("{}"))
            .unwrap_err()
            .contains("has no token")
    );

    save(SECOND_COPILOT, Some("gho_other")).unwrap();
    assert!(read(SECOND_COPILOT).unwrap().unwrap().contains("gho_other"));
    save(SECOND_COPILOT, None).unwrap();
    save(SECOND_COPILOT, None).unwrap();
    assert_eq!(read(SECOND_COPILOT), Ok(None));
    assert!(read(first).unwrap().unwrap().contains("synthetic"));

    let locked = ouro_vault::AgentVault::at(
        ouro_vault::Unlocks::in_one_store(home.path().into(), ouro_vault::StoreKind::PlaintextFile),
        ouro_vault::Address::new("bob", Some(&server.url), "bob@ouro.bot"),
    );
    let (read, save) = provider_vault(locked);
    assert!(
        read(first)
            .unwrap_err()
            .contains("ouro vault unlock --agent bob")
    );
    assert!(save(first, Some("synthetic")).is_err());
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
    assert!(ouro_sandbox::inspect_process(pid).unwrap().is_none());
}

#[cfg(all(test, target_os = "linux"))]
#[allow(clippy::unwrap_used)]
mod macos_saves {
    use super::*;
    use ouro_vault::stand_in::security::Security;
    use std::time::Duration;

    #[test]
    fn only_a_confirmed_default_allows_a_save() {
        for mode in [
            "uninstalled",
            "non-executable",
            "missing",
            "missing-file",
            "directory",
            "empty",
            "malformed",
            "refused",
            "mixed",
            "stopped",
            "valid",
            "non-utf8",
        ] {
            Security::case(mode, |fake| {
                let result = fake.set("fixture", "test", "synthetic");
                match mode {
                    "uninstalled" | "non-executable" => fake.assert_reaped(&[]),
                    "valid" | "non-utf8" => {
                        fake.assert_reaped(&["probe", "add"]);
                        result.unwrap();
                        return;
                    }
                    _ => fake.assert_reaped(&["probe"]),
                }
                let why = result.unwrap_err();
                if mode == "missing-file" {
                    assert!(why.contains("default keychain file is missing"), "{why}");
                    assert!(!why.contains("login keychain.db"));
                }
                if mode == "directory" {
                    assert_eq!(why, mac::UNCONFIRMED);
                }
                assert_eq!(
                    why.contains("no default keychain"),
                    mode == "missing",
                    "{why}"
                );
                assert!(!why.contains("synthetic"));
            });
        }
    }

    #[test]
    fn a_refused_or_cancelled_save_is_not_reported_as_saved() {
        for mode in ["write-refused", "cancelled"] {
            Security::case(mode, |fake| {
                let result = fake.set("fixture", "test", "synthetic");
                fake.assert_reaped(&["probe", "add"]);
                let why = result.unwrap_err();
                assert!(!why.contains("no default keychain"), "{why}");
                assert!(!why.contains("synthetic"));
            });
        }
    }

    #[test]
    fn an_early_success_cannot_hide_broken_input() {
        Security::case("broken-pipe", |fake| {
            // More than a pipe can hold, so closing stdin cannot look like a successful write.
            let result = fake.set("fixture", "test", &"x".repeat(1 << 20));
            fake.assert_reaped(&["probe", "add"]);
            assert!(result.is_err());
        });
    }

    fn stalled(mode: &str, expected: &[&str]) {
        Security::case(mode, |fake| {
            let input = "x".repeat(1 << 20);
            let start = Instant::now();
            let result = fake.set("fixture", "test", &input);
            let elapsed = start.elapsed();
            // The stalled lookup fixture's one-second deadline, plus one second to reap.
            assert!(
                elapsed < Duration::from_secs(2),
                "keychain save exceeded deadline: {mode}"
            );
            fake.assert_reaped(expected);
            let why = result.unwrap_err();
            assert!(
                why.contains("didn't respond") || why.contains("timed out"),
                "{why}"
            );
        });
    }

    #[test]
    fn a_stalled_probe_is_stopped_without_an_add() {
        stalled("slow-probe", &["probe"]);
    }

    #[test]
    fn a_save_that_never_reads_stdin_is_stopped_and_reaped() {
        stalled("blocked-input", &["probe", "add"]);
    }

    #[test]
    fn a_save_that_never_exits_is_stopped_and_reaped() {
        stalled("slow-save", &["probe", "add"]);
    }

    #[test]
    fn an_exited_writer_cannot_leave_a_child_holding_its_pipes() {
        stalled("pipe-holder", &["probe", "add"]);
    }
}

#[cfg(windows)]
fn windows_credentials() -> Result<ouro_vault::WindowsCredentials, String> {
    ouro_vault::WindowsCredentials::of_this_account().ok_or_else(|| {
        "this Windows account has no folder of its own to keep credentials in".into()
    })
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
        {
            LinuxKeyring::of_this_machine().get(service, account, deadline)
        }
        #[cfg(target_os = "macos")]
        {
            if !out.status.success() {
                if out.status.code() != Some(44) {
                    // errSecItemNotFound (-25300) is the security tool's exit 44.
                    return Err(format!("macOS keychain lookup failed ({})", out.status));
                }
                return Ok(None);
            }
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok((!text.is_empty()).then_some(text))
        }
        #[cfg(windows)]
        {
            let kept = windows_credentials()?.get(service, account, deadline)?;
            Ok(kept.map(|secret| secret.to_string()))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            let _ = (service, account, deadline);
            Ok(None)
        }
    }
}

#[cfg(any(
    target_os = "macos",
    all(target_os = "linux", any(test, feature = "stand-in"))
))]
fn set_macos(
    security: impl Fn() -> Command,
    wait: std::time::Duration,
    service: &str,
    account: &str,
    secret: &str,
) -> Result<(), String> {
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
    match mac::save_with_command(security, cmd.as_bytes(), wait) {
        Ok(out) if out.code == Some(0) => Ok(()),
        Ok(_) => Err("macOS keychain refused credential write".into()),
        Err(mac::SaveError::Missing(why)) => Err(why.into()),
        Err(mac::SaveError::Unconfirmed) => Err(mac::UNCONFIRMED.into()),
        Err(mac::SaveError::Probe(out)) => Err(match out.code {
            Some(code) => format!("{}exit {code}", mac::CHECK_FAILED),
            None => format!("{}the tool was stopped", mac::CHECK_FAILED),
        }),
        Err(mac::SaveError::ProbeTool(e) | mac::SaveError::Tool(e))
            if e.kind() == std::io::ErrorKind::TimedOut =>
        {
            Err(mac::TIMED_OUT.into())
        }
        Err(mac::SaveError::ProbeTool(e)) => Err(format!("{}{e}", mac::CHECK_FAILED)),
        Err(mac::SaveError::Tool(e)) => Err(format!("macOS keychain write failed: {e}")),
    }
}

#[cfg(all(target_os = "linux", any(test, feature = "stand-in")))]
impl KeychainBackend for ouro_vault::stand_in::security::Security {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        // Use the stalled lookup test's one-second budget, below the fake's own alarm.
        set_macos(
            || self.command(),
            std::time::Duration::from_secs(1),
            service,
            account,
            secret,
        )
    }

    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Err("the stand-in does not delete items".into())
    }

    fn backend_name(&self) -> &'static str {
        "macos-keychain"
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
            set_macos(
                || Command::new("security"),
                mac::SAVE_WAIT,
                service,
                account,
                secret,
            )
        }
        #[cfg(target_os = "linux")]
        {
            LinuxKeyring::of_this_machine().set(service, account, secret)
        }
        #[cfg(windows)]
        {
            Ok(windows_credentials()?.set(service, account, secret)?)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            let _ = (service, account, secret);
            Err(
                "OS keychain write requires a configured vault backend or unlocked desktop keychain on this platform"
                    .into(),
            )
        }
    }

    #[cfg(target_os = "linux")]
    fn set_copy(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        LinuxKeyring::of_this_machine().set_copy(service, account, secret)
    }

    #[cfg(target_os = "linux")]
    fn replace_with_copy(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        LinuxKeyring::of_this_machine().replace_with_copy(service, account, secret)
    }

    #[cfg(target_os = "linux")]
    fn surely_holds_none(&self, service: &str, account: &str) -> bool {
        LinuxKeyring::of_this_machine().surely_holds_none(service, account)
    }

    #[cfg(target_os = "linux")]
    fn unseen(&self, service: &str, account: &str, deadline: Instant) -> Option<Unseen> {
        LinuxKeyring::of_this_machine().unseen(service, account, deadline)
    }

    #[cfg(target_os = "linux")]
    fn is_sealed(&self, service: &str, account: &str) -> bool {
        LinuxKeyring::of_this_machine().is_sealed(service, account)
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let mut remove = Command::new("security");
            remove.args(["delete-generic-password", "-s", service, "-a", account]);
            // `security` prints the removed item's record, which would land in our own `--json`.
            let out = match remove.output_once_ended() {
                Ok(out) => out,
                Err(e) => return Err(format!("the keychain's tool didn't start: {e}")),
            };
            if out.status.success() || out.status.code() == Some(44) {
                return Ok(());
            }
            let said = String::from_utf8_lossy(&out.stderr);
            Err(match said.trim() {
                "" => "the keychain didn't remove it, and may be locked".into(),
                said => said.into(),
            })
        }
        #[cfg(target_os = "linux")]
        {
            LinuxKeyring::of_this_machine().delete(service, account)
        }
        #[cfg(windows)]
        {
            Ok(windows_credentials()?.delete(service, account)?)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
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
            "windows-dpapi"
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
    provider_vault: Option<ReadOnlyProviderVault>,
    provider_vault_save: Option<Arc<ProviderVaultSaver>>,
    agent_vault: Option<AgentVault>,
    keychain: Arc<dyn KeychainBackend>,
    redactor: Arc<SecretRedactor>,
    /// The turns waiting to read each provider's credential.
    waits: Mutex<BTreeMap<String, Waiting>>,
    /// How the provider took each credential, until it is replaced or forgotten.
    standings: Mutex<BTreeMap<String, Arc<Standing>>>,
    /// The generation of each credential, so a reader knows when its copy is out of date.
    forgotten: Mutex<HashMap<String, u64>>,
    /// The latest look in the vault for each refused credential, shared by the turns that wait.
    looks: Mutex<HashMap<String, Arc<VaultLook>>>,
    /// When each credential was last said to be unreadable.
    said_unread: Mutex<HashMap<String, At>>,
    /// What the latest look here for each credential couldn't see.
    unseen: Mutex<HashMap<String, Unseen>>,
    /// The credentials in `memory` that came from the vault.
    from_vault: Mutex<BTreeSet<String>>,
}

/// A moment by both clocks: a Mac that slept has waited too, and an [`Instant`] can stand still
/// meanwhile.
struct At(Instant, u64);

impl At {
    fn within(&self, time: Duration, now_ms: u64) -> bool {
        self.0.elapsed() < time && u128::from(now_ms.saturating_sub(self.1)) < time.as_millis()
    }
}

/// One read of the vault for turns whose provider refuses a credential.
pub(crate) struct VaultLook {
    began: At,
    as_of: u64,
    answer: OnceLock<ProviderVaultRead>,
}

impl VaultLook {
    /// What the vault said, once it has.
    pub(crate) fn answer(&self) -> Option<&ProviderVaultRead> {
        self.answer.get()
    }
}

struct Waiting {
    since_ms: u64,
    turns: usize,
    why: String,
    /// The provider refused the credential, which could be read.
    refused: bool,
}

/// How a provider took one credential since this process first used it. A credential that replaces
/// it gets its own, so a late refusal of the old one says nothing about the new one.
#[derive(Default)]
pub(crate) struct Standing(Mutex<Taken>);

#[derive(Default)]
struct Taken {
    /// An executor remembers that this sign-in was absent, even if another reader later
    /// fills the memory cache.
    missing: bool,
    refused: Option<Refusal>,
    /// When a model last answered with it.
    answered_ms: Option<u64>,
    /// When the provider last listed its models for it.
    listed_ms: Option<u64>,
}

struct Refusal {
    why: String,
    since_ms: u64,
    last_ms: u64,
    /// Only listings were refused, so one that works ends it. A model's refusal ends when a model
    /// answers.
    of_listings: bool,
}

impl Standing {
    fn taken(&self) -> MutexGuard<'_, Taken> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn missing(&self) {
        self.taken().missing = true;
    }

    /// Notes a refusal, and says whether it is news.
    pub(crate) fn refused(&self, error: &ModelError, now_ms: u64, listing: bool) -> bool {
        let mut taken = self.taken();
        let before = taken.refused.as_ref();
        let since = before.map(|refusal| refusal.since_ms);
        let of_listings = listing && before.is_none_or(|refusal| refusal.of_listings);
        taken.refused = Some(Refusal {
            why: error.to_string(),
            since_ms: since.unwrap_or(now_ms),
            last_ms: now_ms,
            of_listings,
        });
        since.is_none()
    }

    pub(crate) fn answered(&self, now_ms: u64) {
        let mut taken = self.taken();
        taken.refused = None;
        taken.answered_ms = Some(now_ms);
    }

    pub(crate) fn listed(&self, now_ms: u64) {
        let mut taken = self.taken();
        taken.refused.take_if(|refusal| refusal.of_listings);
        taken.listed_ms = Some(now_ms);
    }

    pub(crate) fn refused_ms_ago(&self, now_ms: u64) -> Option<u64> {
        let taken = self.taken();
        Some(now_ms.saturating_sub(taken.refused.as_ref()?.last_ms))
    }
}

/// Turns' wait for a credential, over when dropped.
pub(crate) struct CredentialWait {
    creds: Arc<CredentialManager>,
    provider: String,
    turns: usize,
}

impl Drop for CredentialWait {
    fn drop(&mut self) {
        let mut waits = self.creds.waits();
        if let Some(waiting) = waits.get_mut(&self.provider) {
            waiting.turns -= self.turns;
            if waiting.turns == 0 {
                waits.remove(&self.provider);
            }
        }
    }
}

/// Reads the credential of that name.
type ProviderVaultReader = dyn Fn(&str) -> ProviderVaultRead + Send + Sync;
/// Saves the credential of that name, or removes it.
type ProviderVaultSaver = dyn Fn(&str, Option<&str>) -> Result<(), String> + Send + Sync;
type ProviderVaultRead = Result<Option<Zeroizing<String>>, String>;

pub(crate) fn vault_unread(detail: String) -> CredentialError {
    CredentialError::Backend {
        backend: AGENT_VAULT,
        detail,
    }
}

struct ReadOnlyProviderVault {
    read: Arc<ProviderVaultReader>,
    last: Mutex<HashMap<String, VaultAnswer>>,
}

/// The vault's latest answer for a credential.
struct VaultAnswer {
    at: Instant,
    as_of: u64,
    stands_for: Duration,
    result: ProviderVaultRead,
}

impl ReadOnlyProviderVault {
    /// The vault's copy, from a recent read if that was for the same `as_of`: the credential's
    /// [`CredentialManager::times_forgotten`].
    fn get(&self, name: &str, as_of: u64) -> ProviderVaultRead {
        let mut last = self.last()?;
        // Doctor shares one answer across probes.
        if let Some(kept) = last.get(name)
            && kept.as_of == as_of
            && kept.at.elapsed() < kept.stands_for
        {
            return kept.result.clone();
        }
        let shared_for = Duration::from_secs(30);
        self.read(&mut last, name, as_of, shared_for)
    }

    /// Reads the vault now, for a retry. The answer stands until the next one is due, so a turn
    /// that asks again meanwhile doesn't read it once more.
    fn get_afresh(&self, name: &str, as_of: u64, stands_for: Duration) -> ProviderVaultRead {
        self.read(&mut *self.last()?, name, as_of, stands_for)
    }

    fn last(&self) -> Result<MutexGuard<'_, HashMap<String, VaultAnswer>>, String> {
        let last = self.last.lock();
        last.map_err(|_| "provider vault reader is unavailable".into())
    }

    fn read(
        &self,
        last: &mut HashMap<String, VaultAnswer>,
        name: &str,
        as_of: u64,
        stands_for: Duration,
    ) -> ProviderVaultRead {
        let result = (self.read)(name);
        let answer = VaultAnswer {
            at: Instant::now(),
            as_of,
            stands_for,
            result: result.clone(),
        };
        last.insert(name.into(), answer);
        result
    }
}

impl CredentialManager {
    pub fn new(agent_name: impl Into<String>, redactor: Arc<SecretRedactor>) -> Self {
        Self {
            agent_name: agent_name.into(),
            memory: RwLock::new(HashMap::new()),
            vault: None,
            provider_vault: None,
            provider_vault_save: None,
            agent_vault: None,
            keychain: Arc::new(OsKeychain),
            redactor,
            waits: Mutex::default(),
            standings: Mutex::default(),
            forgotten: Mutex::default(),
            looks: Mutex::default(),
            said_unread: Mutex::default(),
            unseen: Mutex::default(),
            from_vault: Mutex::default(),
        }
    }

    fn waits(&self) -> MutexGuard<'_, BTreeMap<String, Waiting>> {
        self.waits.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that `turns` wait for a credential, until the answer drops.
    pub(crate) fn wait_for(
        self: &Arc<Self>,
        unread: NotYet,
        turns: usize,
        now_ms: u64,
    ) -> CredentialWait {
        self.note_wait(unread, turns, false, now_ms)
    }

    /// Notes that a turn waits for another credential, because the provider refuses this one.
    pub(crate) fn wait_for_sign_in(
        self: &Arc<Self>,
        refused: NotYet,
        now_ms: u64,
    ) -> CredentialWait {
        self.note_wait(refused, 1, true, now_ms)
    }

    fn note_wait(
        self: &Arc<Self>,
        unread: NotYet,
        turns: usize,
        refused: bool,
        now_ms: u64,
    ) -> CredentialWait {
        let mut waits = self.waits();
        let waiting = waits.entry(unread.provider.clone()).or_insert(Waiting {
            since_ms: now_ms,
            turns: 0,
            why: String::new(),
            refused,
        });
        waiting.refused = refused;
        waiting.turns += turns;
        waiting.why = self.redactor.redact(&unread.why);
        CredentialWait {
            creds: Arc::clone(self),
            provider: unread.provider,
            turns,
        }
    }

    /// How the provider takes the credential stored as `name` now.
    pub(crate) fn standing(&self, name: &str) -> Arc<Standing> {
        let mut standings = self.standings();
        Arc::clone(standings.entry(name.into()).or_default())
    }

    pub(crate) fn refused(&self, name: &str) -> bool {
        self.standings()
            .get(name)
            .is_some_and(|s| s.taken().refused.is_some())
    }

    fn standings(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Standing>>> {
        self.standings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn redact(&self, text: &str) -> String {
        self.redactor.redact(text)
    }

    /// How GitHub took each Copilot sign-in since this process started, as `GET /v1/status` shows
    /// it. One that wasn't asked with yet isn't there.
    pub fn sign_ins(&self, now_ms: u64) -> Vec<Value> {
        let ago = |at: u64| now_ms.saturating_sub(at);
        self.standings()
            .iter()
            .filter(|(name, _)| is_copilot(name) || *name == SECOND_COPILOT)
            .filter_map(|(name, standing)| {
                let taken = standing.taken();
                let refused = taken.refused.as_ref();
                let known = refused.is_some() || taken.answered_ms.or(taken.listed_ms).is_some();
                known.then(|| {
                    json!({
                        "credential": name,
                        "answered_ms_ago": taken.answered_ms.map(ago),
                        "listed_ms_ago": taken.listed_ms.map(ago),
                        "refused": refused.map(|refusal| json!({
                            "why": self.redact(&refusal.why),
                            "for_ms": ago(refusal.since_ms),
                            "last_ms_ago": ago(refusal.last_ms),
                            "of_listings": refusal.of_listings,
                        })),
                    })
                })
            })
            .collect()
    }

    /// The credentials turns wait for, as `GET /v1/status` shows them.
    pub(crate) fn credential_waits(&self, now_ms: u64) -> Vec<Value> {
        self.waits()
            .iter()
            .map(|(provider, waiting)| {
                json!({
                    "provider": provider,
                    "turns": waiting.turns,
                    "waiting_ms": now_ms.saturating_sub(waiting.since_ms),
                    "why": waiting.why,
                    "refused": waiting.refused,
                })
            })
            .collect()
    }

    pub fn with_vault(mut self, vault: Arc<dyn VaultSecretBackend>) -> Self {
        self.vault = Some(vault);
        self
    }

    pub fn with_agent_vault(self, vault: AgentVault) -> Self {
        let (read, save) = provider_vault(vault.clone());
        let mut creds = self
            .with_provider_vault(read)
            .with_provider_vault_save(save);
        creds.agent_vault = Some(vault);
        creds
    }

    /// How [`Self::save_to_provider_vault`] puts a provider credential in the agent's vault.
    pub fn with_provider_vault_save(mut self, save: Arc<ProviderVaultSaver>) -> Self {
        self.provider_vault_save = Some(save);
        self
    }

    pub fn with_provider_vault(mut self, read: Arc<ProviderVaultReader>) -> Self {
        self.provider_vault = Some(ReadOnlyProviderVault {
            read,
            last: Mutex::default(),
        });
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

    fn protect_secret(&self, secret: &str) -> Zeroizing<String> {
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
        Zeroizing::new(trimmed.to_string())
    }

    /// Hides `secret` from what is written out, and remembers it for the next lookup. One read
    /// `as_of` a [`Self::times_forgotten`] that has passed is out of date and isn't remembered.
    fn cache_secret(&self, provider: &str, secret: &str, as_of: Option<u64>) -> Zeroizing<String> {
        let z = self.protect_secret(secret);
        if let Ok(mut guard) = self.memory.write()
            && as_of.is_none_or(|as_of| self.times_forgotten(provider) == as_of)
        {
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
        loop {
            let as_of = self.times_forgotten(provider);
            let found = self.look_up(provider, lookup, as_of);
            // `forget` ran during this lookup, so it may have read the old credential.
            if lookup.inline.is_none() && self.times_forgotten(provider) != as_of {
                continue;
            }
            return found;
        }
    }

    fn look_up(
        &self,
        provider: &str,
        lookup: &CredentialLookup,
        as_of: u64,
    ) -> Result<ResolvedCredential, CredentialError> {
        if let Some((raw, source)) = &lookup.inline {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let secret = self.cache_secret(provider, trimmed, None);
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
        let stored = match self.provider_vault_secret(provider)? {
            Some(secret) => Ok(ResolvedCredential {
                secret,
                source: CredentialSource::Vault,
            }),
            None => self.read_stored(provider),
        };
        let mut found = match stored {
            Ok(found) => found,
            Err(unread) => {
                let Some(mut found) = Self::from_env(provider, lookup) else {
                    return Err(unread);
                };
                // The vault may hold a newer one, so the next lookup asks it again.
                if unread.is_unread_vault() {
                    found.secret = self.protect_secret(&found.secret);
                    return Ok(found);
                }
                found
            }
        };
        found.secret = self.cache_secret(provider, &found.secret, Some(as_of));
        if found.source == CredentialSource::Vault {
            self.note_from_vault(provider, as_of);
        }
        Ok(found)
    }

    fn from_env(provider: &str, lookup: &CredentialLookup) -> Option<ResolvedCredential> {
        if !lookup.allow_env_fallback {
            return None;
        }
        provider_env_keys(provider).iter().find_map(|key| {
            let found = match &lookup.env_override {
                Some(map) => map.get(key).cloned(),
                None => std::env::var(key).ok(),
            };
            let secret = Zeroizing::new(found?);
            (!secret.trim().is_empty()).then_some(ResolvedCredential {
                secret,
                source: CredentialSource::Env,
            })
        })
    }

    fn read_stored(&self, provider: &str) -> Result<ResolvedCredential, CredentialError> {
        let item = Self::item_path(provider);
        let keychain = || self.keychain.get(&self.service_name(), &item);
        let keychain_error = match keychain() {
            Ok(Some(val)) if !val.trim().is_empty() => {
                return Ok(ResolvedCredential {
                    secret: Zeroizing::new(val),
                    source: self.kept_in(&item),
                });
            }
            Ok(_) => None,
            Err(detail) => {
                self.note_unseen(provider, Some(Unseen::Failed(detail.clone())));
                Some(CredentialError::Backend {
                    backend: self.keychain.backend_name(),
                    detail,
                })
            }
        };
        // A turn's retry shares the read that is under way. Whoever builds a lane doesn't wait for
        // it: another sign-in may work already.
        if self
            .vault_look(provider)
            .is_some_and(|look| look.answer().is_none())
        {
            return Err(vault_unread("the vault hasn't answered yet".into()));
        }
        if let Some(val) = self.read_provider_vault(provider)? {
            // Put the vault's copy back where this machine keeps v2's, so the next start doesn't
            // need the vault. A keychain that can't take it costs only that. The vault can take many
            // seconds, and one stored here meanwhile is newer than what it answered.
            if keychain_error.is_none() {
                if let Ok(Some(newer)) = keychain()
                    && !newer.trim().is_empty()
                {
                    return Ok(ResolvedCredential {
                        secret: Zeroizing::new(newer),
                        source: self.kept_in(&item),
                    });
                }
                let unseen = self.look_unseen(&item);
                if unseen.is_none() {
                    let _ = self.keychain.set_copy(&self.service_name(), &item, &val);
                }
                self.note_unseen(provider, unseen);
            }
            return Ok(ResolvedCredential {
                secret: val,
                source: CredentialSource::Vault,
            });
        }
        Err(keychain_error.unwrap_or_else(|| CredentialError::Missing {
            provider: provider.into(),
        }))
    }

    fn look_unseen(&self, item: &str) -> Option<Unseen> {
        let deadline = Instant::now() + mac::SAVE_WAIT;
        self.keychain.unseen(&self.service_name(), item, deadline)
    }

    /// Keeps what the latest look here for `provider`'s credential couldn't see.
    fn note_unseen(&self, provider: &str, unseen: Option<Unseen>) {
        let mut all = self.unseen.lock().unwrap_or_else(PoisonError::into_inner);
        match unseen {
            Some(why) => all.insert(provider.into(), why),
            None => all.remove(provider),
        };
    }

    /// Notes that the credential in memory is the vault's, unless it was replaced since `as_of`.
    fn note_from_vault(&self, provider: &str, as_of: u64) {
        let _memory = self.memory.read().unwrap_or_else(PoisonError::into_inner);
        if self.times_forgotten(provider) == as_of {
            self.marked_from_vault().insert(provider.into());
        }
    }

    fn marked_from_vault(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.from_vault
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The credentials in use here that are the vault's because this machine's own couldn't be read
    /// when it was last looked for. The one here may be newer.
    pub fn vault_instead(&self) -> Vec<VaultInstead> {
        let from_vault = self.marked_from_vault().clone();
        let unseen = self.unseen.lock().unwrap_or_else(PoisonError::into_inner);
        from_vault
            .into_iter()
            .filter_map(|provider| {
                let why = unseen.get(&provider)?;
                Some(VaultInstead {
                    why: self.redactor.redact(&why.to_string()),
                    only_maybe: matches!(why, Unseen::NoAnswer(_)),
                    provider,
                })
            })
            .collect()
    }

    /// Uses the vault's `secret` without keeping it here.
    fn use_vaults(&self, provider: &str, secret: &str, unseen: Option<Unseen>) -> CredentialSource {
        let as_of = self.times_forgotten(provider);
        self.cache_secret(provider, secret, Some(as_of));
        self.note_unseen(provider, unseen);
        self.note_from_vault(provider, as_of);
        CredentialSource::Vault
    }

    /// The credential this machine keeps, for a turn whose provider refused the one it had. Only
    /// `None`, when it keeps none, lets a retry take the vault's: a busy Mac can be slow to answer,
    /// a locked keyring shows nothing, and the vault's copy may be older than the one it holds. A
    /// keyring that can't be asked at all is one a host never had, and that host has only its vault.
    /// `None` too when the one it had was the vault's because this machine's couldn't be read.
    pub(crate) fn read_kept(
        &self,
        provider: &str,
        budget: Duration,
    ) -> Result<Option<ResolvedCredential>, CredentialError> {
        if let Some(secret) = self.provider_vault_secret(provider)? {
            let found = self.for_retry(provider, &secret, CredentialSource::Vault)?;
            return Ok(Some(found));
        }
        let (service, item) = (self.service_name(), Self::item_path(provider));
        let deadline = Instant::now() + budget;
        let unread = |detail: String| CredentialError::Backend {
            backend: self.keychain.backend_name(),
            detail,
        };
        let read = self.keychain.get_before(&service, &item, deadline);
        let (kept, failed) = match read {
            Ok(kept) => (kept.map(Zeroizing::new), None),
            Err(why) => (None, Some(Unseen::Failed(why))),
        };
        let kept = kept.filter(|secret| !secret.trim().is_empty());
        if kept.is_none() {
            let unseen = failed.or_else(|| self.keychain.unseen(&service, &item, deadline));
            self.note_unseen(provider, unseen.clone());
            // The one refused was the vault's already, so its repair may be there too.
            if self.marked_from_vault().contains(provider) {
                return Ok(None);
            }
            if let Some(why @ (Unseen::Locked | Unseen::Slow | Unseen::Failed(_))) = unseen {
                return Err(unread(why.to_string()));
            }
        }
        kept.map(|secret| self.for_retry(provider, &secret, CredentialSource::Keychain))
            .transpose()
    }

    /// `secret` as a retry can use it. A retry stores it nowhere: a delete or reload may have
    /// overtaken it.
    pub(crate) fn for_retry(
        &self,
        provider: &str,
        secret: &str,
        source: CredentialSource,
    ) -> Result<ResolvedCredential, CredentialError> {
        let secret = self.protect_secret(secret);
        if is_copilot(provider) || provider == SECOND_COPILOT {
            ouro_providers::CopilotConfig::from_credential_str(&secret).map_err(|error| {
                CredentialError::Invalid {
                    provider: provider.into(),
                    detail: error.to_string(),
                }
            })?;
        }
        Ok(ResolvedCredential { secret, source })
    }

    /// A look in the vault for `provider`'s credential, which the turns waiting for it share: a new
    /// one begins only `every` so often. `None` when the vault keeps none for it, or the credential
    /// was replaced since `as_of`.
    pub(crate) fn look_in_vault(
        self: &Arc<Self>,
        provider: &str,
        as_of: u64,
        every: Duration,
        now_ms: u64,
    ) -> Option<Arc<VaultLook>> {
        let name = vault_provider(provider)?.to_owned();
        if self.provider_vault.is_none() || self.times_forgotten(provider) != as_of {
            return None;
        }
        // Looks and the vault's answers are kept under its own name for the credential.
        let as_of = self.times_forgotten(&name);
        let mut looks = self.looks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(look) = looks.get(&name)
            && look.as_of == as_of
            && (look.answer().is_none() || look.began.within(every, now_ms))
        {
            return Some(Arc::clone(look));
        }
        let look = Arc::new(VaultLook {
            began: At(Instant::now(), now_ms),
            as_of,
            answer: OnceLock::new(),
        });
        looks.insert(name.clone(), Arc::clone(&look));
        let (creds, reading) = (Arc::clone(self), Arc::clone(&look));
        std::thread::spawn(move || {
            let read = std::panic::AssertUnwindSafe(|| match &creds.provider_vault {
                Some(vault) => vault.get_afresh(&name, as_of, every),
                None => Ok(None),
            });
            // Turns wait for an answer, so there always is one.
            let answer = std::panic::catch_unwind(read)
                .unwrap_or_else(|_| Err("the read of the vault failed".into()));
            let _ = reading.answer.set(answer);
        });
        Some(look)
    }

    /// The look in the vault that turns took for `provider`'s credential as it is now.
    pub(crate) fn vault_look(&self, provider: &str) -> Option<Arc<VaultLook>> {
        let name = vault_provider(provider)?;
        let looks = self.looks.lock().unwrap_or_else(PoisonError::into_inner);
        let look = looks.get(name)?;
        (look.as_of == self.times_forgotten(name)).then(|| Arc::clone(look))
    }

    /// Whether to say that `provider`'s credential can't be read. The turns waiting for it say so
    /// once `every` so often between them.
    pub(crate) fn unread_is_news(&self, provider: &str, every: Duration, now_ms: u64) -> bool {
        let mut said = self
            .said_unread
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if said
            .get(provider)
            .is_some_and(|at| at.within(every, now_ms))
        {
            return false;
        }
        said.insert(provider.into(), At(Instant::now(), now_ms));
        true
    }

    /// Keep an unchanged sign-in's refusal history. A concurrent reload or another waiter's
    /// repair wins over a slow read. With `keep_working`, one the provider hasn't refused stays.
    pub(crate) fn take_repair(
        &self,
        provider: &str,
        as_of: u64,
        found: ResolvedCredential,
        keep_working: bool,
    ) -> bool {
        let mut memory = self.memory.write().unwrap_or_else(PoisonError::into_inner);
        if self.times_forgotten(provider) != as_of {
            return false;
        }
        if memory.get(provider) == Some(&found.secret) {
            // `store` can have filled memory and discarded the previous standing without
            // the lane having picked up the new credential yet.
            return self
                .standings()
                .get(provider)
                .is_none_or(|s| std::mem::take(&mut s.taken().missing));
        }
        // One given to `up` is stored nowhere else.
        let works = |s: &Arc<Standing>| {
            let taken = s.taken();
            taken.refused.is_none() && !taken.missing
        };
        if keep_working
            && memory.contains_key(provider)
            && self.standings().get(provider).is_some_and(works)
        {
            return false;
        }
        memory.insert(provider.into(), found.secret);
        self.replaced(provider);
        if found.source == CredentialSource::Vault {
            self.marked_from_vault().insert(provider.into());
        }
        true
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

    /// Whether each call to `provider` adds to somebody's bill: an API key does, and GitHub Copilot
    /// and MiniMax's Token Plan come with an allowance. Copilot can charge for use past it, which
    /// can't be seen from here. A plan's key starts with `sk-cp-`; one that isn't in memory counts
    /// as billed.
    pub(crate) fn billed_by_use(&self, provider: &str) -> bool {
        match provider {
            "anthropic" | "openai" | "openai-compat" | "openai-codex" => true,
            "minimax" => {
                let memory = self.memory.read().unwrap_or_else(PoisonError::into_inner);
                let key = memory.get(provider);
                !key.is_some_and(|key| key.trim().starts_with("sk-cp-"))
            }
            _ => false,
        }
    }

    /// What a turn on `provider` is told when its steps add to somebody's bill.
    pub(crate) fn who_pays(&self, provider: &str) -> Option<String> {
        self.billed_by_use(provider)
            .then(|| format!("Your model {}", crate::providers::BILLED_BY_USE))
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

    pub fn vault_reads_provider(&self, provider: &str) -> bool {
        self.vault_connected()
            || (vault_provider(provider).is_some() && self.provider_vault.is_some())
    }

    /// The vault's copy for `provider` as it is stored there.
    pub(crate) fn read_provider_vault(
        &self,
        provider: &str,
    ) -> Result<Option<Zeroizing<String>>, CredentialError> {
        match (&self.provider_vault, vault_provider(provider)) {
            (Some(vault), Some(name)) => vault
                .get(name, self.times_forgotten(name))
                .map_err(vault_unread),
            _ => Ok(None),
        }
    }

    /// The credential the agent's vault holds for `provider`, whatever this machine uses, as
    /// [`Self::store_from_provider_vault`] would take it.
    pub(crate) fn vault_copy(
        &self,
        provider: &str,
    ) -> Result<Option<Zeroizing<String>>, CredentialError> {
        match self.provider_vault_secret(provider)? {
            Some(secret) => Ok(Some(secret)),
            None => {
                let kept = self.read_provider_vault(provider)?;
                Ok(kept.map(|secret| self.with_kept_integration(provider, secret)))
            }
        }
    }

    /// Proof of a vault copy, not merely a working credential in memory or the OS keychain.
    pub fn provider_has_vault_copy(&self, provider: &str) -> Result<bool, CredentialError> {
        Ok(self.vault_copy(provider)?.is_some())
    }

    /// Ask with just the backup. Resolving the lane here could backfill the keychain, use
    /// another sign-in, or record a backup's refusal against the working credential.
    pub fn probe_vault_copy(
        &self,
        provider: &str,
        ctx: &ouro_providers::BuildContext,
    ) -> Result<Option<VaultCopy>, CredentialError> {
        use ouro_providers::{
            CopilotConfig, ProviderSettings, is_sign_in_turned_away, model_catalog,
        };

        let Some(copy) = self.vault_copy(provider)? else {
            return Ok(None);
        };
        let mut result = VaultCopy {
            status: BackupStatus::Present,
            token_differs: None,
        };
        if is_copilot(provider) || provider == SECOND_COPILOT {
            let parse = CopilotConfig::from_credential_str;
            let Ok(config) = parse(&copy) else {
                result.status = BackupStatus::Inconclusive;
                return Ok(Some(result));
            };
            self.register_redaction(config.credential_token());
            result.token_differs = self.memory.read().ok().and_then(|held| {
                let local = parse(held.get(provider)?).ok()?;
                Some(local.credential_token() != config.credential_token())
            });
            // A token exchange alone is neither proof nor refusal of /models access.
            result.status = match model_catalog(ProviderSettings::Copilot(config), ctx) {
                Ok(catalog) => match catalog.lists_models() {
                    Ok(true) => BackupStatus::Verified,
                    Err(e) if is_sign_in_turned_away(&e) => BackupStatus::Refused,
                    _ => BackupStatus::Inconclusive,
                },
                Err(_) => BackupStatus::Inconclusive,
            };
        }
        Ok(Some(result))
    }

    /// Stores a provider credential in the agent vault (if configured) or OS keychain, and primes
    /// the in-memory cache + secret redactor. Never writes plaintext secret files to disk.
    /// Where no Linux keyring answers, the file it goes in is sealed to this machine and user.
    pub fn store(&self, provider: &str, secret: &str) -> Result<CredentialSource, CredentialError> {
        self.store_with(provider, secret, false)
    }

    /// Where the keychain backend holds `item`.
    fn kept_in(&self, item: &str) -> CredentialSource {
        if self.keychain.is_sealed(&self.service_name(), item) {
            CredentialSource::SealedFile
        } else {
            CredentialSource::Keychain
        }
    }

    fn store_with(
        &self,
        provider: &str,
        secret: &str,
        from_vault: bool,
    ) -> Result<CredentialSource, CredentialError> {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            return Err(CredentialError::Invalid {
                provider: provider.into(),
                detail: "credential must not be empty".into(),
            });
        }
        if is_copilot(provider) || provider == SECOND_COPILOT {
            let invalid = |detail: String| CredentialError::Invalid {
                provider: provider.into(),
                detail,
            };
            let read = ouro_providers::CopilotConfig::from_credential_str;
            let given = read(trimmed).map_err(|e| invalid(e.to_string()))?;
            if provider == SECOND_COPILOT
                && let Ok(first) = self.resolve("github-copilot", &CredentialLookup::default())
                && let Ok(first) = read(&first.secret)
                && first.credential_token() == given.credential_token()
            {
                return Err(invalid(
                    "it is the same token as the `github-copilot` one, so both would stop at once"
                        .into(),
                ));
            }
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
            let service = self.service_name();
            let kept = if from_vault {
                self.keychain.replace_with_copy(&service, &item, trimmed)
            } else {
                self.keychain.set(&service, &item, trimmed)
            };
            kept.map_err(|detail| CredentialError::Backend {
                backend: self.keychain.backend_name(),
                detail,
            })?;
            self.kept_in(&item)
        };
        // A lookup running now may have read the one this replaces.
        self.forget(provider);
        let _ = self.cache_secret(provider, trimmed, None);
        Ok(source)
    }

    /// Saves a copy of `secret` in the agent's vault through the provider vault, after
    /// [`Self::store`] kept it on this machine. `None` when there is no such vault for `provider`
    /// (or [`Self::store`] already wrote to a connected vault).
    pub fn save_to_provider_vault(
        &self,
        provider: &str,
        secret: &str,
    ) -> Option<Result<(), String>> {
        let save = self.provider_vault_save.as_ref()?;
        if self.vault.is_some() {
            return None;
        }
        let name = vault_provider(provider)?;
        let saved = save(name, Some(secret.trim()));
        if saved.is_ok() {
            self.vault_answer_is_old(name);
        }
        Some(saved)
    }

    /// Saves `secret` over the vault's copy for the Copilot sign-in `name`, if that still holds the
    /// token `dead`. `false` when it holds another by now.
    pub(crate) fn replace_dead_vault_copy(
        &self,
        name: &str,
        dead: &str,
        secret: &str,
    ) -> Result<bool, String> {
        let vault = self.agent_vault.as_ref().ok_or("no agent vault to write")?;
        let item = Self::item_path(name);
        let dead = Zeroizing::new(dead.to_owned());
        let secret = Zeroizing::new(secret.to_owned());
        let replaced = vault.within(VAULT_WAIT, move |v| {
            v.replace_copilot_credential(&item, &dead, &secret)
        });
        self.vault_answer_is_old(name);
        Ok(replaced?)
    }

    /// Whether [`Self::replace_dead_vault_copy`] has a vault to write.
    pub(crate) fn can_replace_vault_copy(&self) -> bool {
        self.agent_vault.is_some() && self.vault.is_none()
    }

    /// Has the next look at the vault read it again instead of using an answer from before.
    fn vault_answer_is_old(&self, name: &str) {
        if let Some(vault) = &self.provider_vault
            && let Ok(mut last) = vault.last.lock()
        {
            last.remove(name);
        }
    }

    /// Removes a provider credential from memory, vault, and keychain. `ouro` keeps
    /// `github-copilot`'s record in the agent's vault too, so that one stays there. The second
    /// sign-in's is only v2's, and left there it would come back.
    pub fn delete(&self, provider: &str) -> Result<(), CredentialError> {
        if let Some(save) = &self.provider_vault_save
            && provider == SECOND_COPILOT
        {
            save(provider, None).map_err(|detail| CredentialError::Backend {
                backend: AGENT_VAULT,
                detail,
            })?;
            self.vault_answer_is_old(provider);
        }
        let item = Self::item_path(provider);
        if let Some(vault) = &self.vault {
            for field in ["apiKey", "token", "secret"] {
                let _ = vault.delete_secret(&item, field);
            }
        }
        let deleted = self
            .keychain
            .delete(&self.service_name(), &item)
            .map_err(|detail| CredentialError::Backend {
                backend: self.keychain.backend_name(),
                detail,
            });
        self.forget(provider);
        deleted
    }

    /// Checks whether a provider credential is available without exposing its value.
    pub fn status(&self, provider: &str, allow_env: bool) -> CredentialStatus {
        let lookup = CredentialLookup {
            allow_env_fallback: allow_env,
            ..CredentialLookup::default()
        };
        let (resolved, problem) = match self.resolve(provider, &lookup) {
            Ok(found) => (Some(found), None),
            Err(CredentialError::Missing { .. }) => (None, None),
            Err(e) => (None, Some(e.to_string())),
        };
        CredentialStatus {
            provider: provider.into(),
            problem,
            vault_instead: self
                .vault_instead()
                .into_iter()
                .find(|v| v.provider == provider),
            configured: resolved.is_some(),
            source: resolved.map(|r| r.source),
            vault_configured: self.vault_reads_provider(provider),
            keychain_backend: match self.kept_in(&Self::item_path(provider)) {
                CredentialSource::SealedFile => CredentialSource::SealedFile.as_str(),
                _ => self.keychain.backend_name(),
            },
        }
    }

    /// Replaces this machine's copy of `provider`'s credential with the one the agent's vault holds
    /// now. The vault keeps its own record as it is. An API key here that differs may be the newer
    /// one, saved while the vault couldn't be written, and nothing else holds it: only `replace`
    /// lets the vault's take its place.
    pub fn store_from_provider_vault(
        &self,
        provider: &str,
        replace: bool,
    ) -> Result<CredentialSource, CredentialError> {
        self.forget(provider);
        if let Some(secret) = self.provider_vault_secret(provider)? {
            self.cache_secret(provider, &secret, None);
            return Ok(CredentialSource::Vault);
        }
        let Some(secret) = self.read_provider_vault(provider)? else {
            return Err(CredentialError::Missing {
                provider: provider.into(),
            });
        };
        if !replace && ouro_vault::takes_api_key(provider) {
            let (service, item) = (self.service_name(), Self::item_path(provider));
            let unread = |detail: String| CredentialError::Backend {
                backend: self.keychain.backend_name(),
                detail: format!(
                    "the key kept here can't be compared with the vault's (`--replace` takes the vault's without comparing): {detail}"
                ),
            };
            let here = self
                .keychain
                .get(&service, &item)
                .map_err(unread)?
                .map(Zeroizing::new)
                .filter(|here| !here.trim().is_empty());
            match here {
                Some(here) if here.trim() != secret.trim() => {
                    return Err(CredentialError::Differs {
                        provider: provider.into(),
                    });
                }
                // Lookups go on to the vault here. Writing nothing leaves a newer key in place.
                None => match self.look_unseen(&item) {
                    // A locked Linux keyring shows nothing, and may hold a newer key.
                    Some(Unseen::Locked) => return Err(unread(Unseen::Locked.to_string())),
                    Some(away) => return Ok(self.use_vaults(provider, &secret, Some(away))),
                    None => {}
                },
                Some(_) => {}
            }
        }
        let secret = self.with_kept_integration(provider, secret);
        self.store_with(provider, &secret, true).or_else(|refused| {
            if refused.macos_save_repair().is_some() {
                return Err(refused);
            }
            // Lookups go on to the vault when the keychain is known to hold nothing. An older
            // credential there would win, and one that can't be read now may be readable later.
            let item = Self::item_path(provider);
            if !matches!(refused, CredentialError::Backend { .. }) {
                return Err(refused);
            }
            // A keyring that can't be asked is most often one this host never had. Stopping for it
            // would leave a new agent with no key at all.
            let away = self.look_unseen(&item);
            let never_there = matches!(away, Some(Unseen::NoAnswer(_)));
            if never_there || self.keychain.surely_holds_none(&self.service_name(), &item) {
                return Ok(self.use_vaults(provider, &secret, away));
            }
            Err(refused)
        })
    }

    /// The Copilot record `ouro` shares has no place for an integration id, so the one this machine keeps
    /// goes on with the new token.
    fn with_kept_integration(
        &self,
        provider: &str,
        secret: Zeroizing<String>,
    ) -> Zeroizing<String> {
        if !is_copilot(provider) {
            return secret;
        }
        let object = |text: &str| serde_json::from_str::<serde_json::Map<String, Value>>(text).ok();
        let names = ["integration_id", "integrationId"];
        let kept = self
            .keychain
            .get(&self.service_name(), &Self::item_path(provider))
            .ok()
            .flatten()
            .map(Zeroizing::new)
            .and_then(|old| object(&old))
            .and_then(|old| names.iter().find_map(|name| old.get(*name).cloned()));
        match (kept, object(&secret)) {
            (Some(id), Some(mut new)) if !names.iter().any(|name| new.contains_key(*name)) => {
                new.insert(names[0].into(), id);
                Zeroizing::new(Value::Object(new).to_string())
            }
            _ => secret,
        }
    }

    /// Drops what this process remembers of `provider`'s credential, so the next
    /// [`Self::resolve`] reads the stored one. Other providers keep theirs: one given at `up` with
    /// `--credential-stdin` is stored nowhere else.
    pub fn forget(&self, provider: &str) {
        let mut memory = self.memory.write().unwrap_or_else(PoisonError::into_inner);
        memory.remove(provider);
        self.replaced(provider);
    }

    fn replaced(&self, provider: &str) {
        self.standings().remove(provider);
        self.marked_from_vault().remove(provider);
        // Under the lock, so nothing read before this is remembered after it.
        let mut counts = self.counts();
        *counts.entry(provider.into()).or_default() += 1;
        // `copilot` and `github-copilot` share one vault answer, kept under the vault's name.
        if let Some(name) = vault_provider(provider).filter(|name| *name != provider) {
            *counts.entry(name.into()).or_default() += 1;
        }
    }

    pub(crate) fn times_forgotten(&self, provider: &str) -> u64 {
        self.counts().get(provider).copied().unwrap_or_default()
    }

    fn counts(&self) -> std::sync::MutexGuard<'_, HashMap<String, u64>> {
        self.forgotten
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
