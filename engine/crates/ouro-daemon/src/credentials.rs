//! Credential custody for `ouro-daemon`: in-memory cache backed by the agent vault and OS
//! keychain, with explicit opt-in headless env/stdin fallback for tests and non-interactive runs.
//!
//! Raw provider credentials are never written to disk as plaintext files. Every resolved secret
//! is held in zeroized process memory and registered with [`SecretRedactor`] so it cannot leak
//! into logs, telemetry, errors, or HTTP responses.

use ouro_core::NotYet;
pub use ouro_core::ouro_cli::{no_node, output_by};
#[cfg(unix)]
use ouro_core::ouro_cli::{output_fed_until, refusal, said_code, vault_cli};
use ouro_core::redact::SecretRedactor;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
#[cfg(unix)]
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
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

/// Runs `cmd` with `input` on its stdin, stopping it at `deadline` (`TimedOut`). It refuses more
/// than `cap` bytes of output, and wipes the input and any refused output.
#[cfg(windows)]
fn output_before(
    cmd: &mut Command,
    deadline: Instant,
    cap: u64,
    input: Zeroizing<Vec<u8>>,
) -> std::io::Result<std::process::Output> {
    use std::io::{ErrorKind, Read, Write};
    use std::process::{Output, Stdio};
    use std::sync::mpsc::channel;
    use std::time::Duration;

    if Instant::now() >= deadline {
        return Err(ErrorKind::TimedOut.into());
    }
    ouro_core::hooks::own_process_group(cmd);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let (input_tx, input_done) = channel();
    if let Some(mut pipe) = child.stdin.take() {
        std::thread::spawn(move || {
            let result = pipe.write_all(&input);
            drop(pipe);
            let _ = input_tx.send(result);
        });
    }
    let (tx, rx) = channel();
    if let Some(pipe) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut bytes = Zeroizing::new(Vec::new());
            let result = pipe.take(cap + 1).read_to_end(&mut bytes).and_then(|_| {
                if bytes.len() as u64 > cap {
                    Err(ErrorKind::InvalidData.into())
                } else {
                    Ok(bytes)
                }
            });
            let _ = tx.send(result);
        });
    }
    let left = || deadline.saturating_duration_since(Instant::now());
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = rx.recv_timeout(left()).map_err(|_| ErrorKind::TimedOut)?;
                input_done
                    .recv_timeout(left())
                    .map_err(|_| ErrorKind::TimedOut)??;
                return Ok(Output {
                    status,
                    stdout: std::mem::take(&mut *stdout?),
                    stderr: Vec::new(),
                });
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            result => {
                // This protocol only launches leaf processes, never a shell with user code.
                let _ = child.kill();
                child.wait()?;
                return Err(result.err().unwrap_or_else(|| ErrorKind::TimedOut.into()));
            }
        }
    }
}

/// Reads the Copilot credential in the vault of the agent in `bundle` through `ouro vault
/// provider-credential`, which opens the vault with this machine's saved unlock (the keychain,
/// or the sealed file that outlives it). It is how a Mac or Linux copy whose keychain lost v2's
/// copy gets it back. `None` for an agent without a vault.
#[cfg(unix)]
pub(crate) fn unix_provider_vault(bundle: &Path) -> Option<Arc<ProviderVaultReader>> {
    let (ouro, agent) = vault_cli(bundle)?;
    Some(Arc::new(move || {
        let mut cmd = Command::new(&ouro);
        cmd.args(["vault", "provider-credential", "--agent", &agent]);
        // 30 s, as the Windows reader: a first vault sync takes seconds (Ari's agents, 2026-12-23).
        read_with_ouro(
            &mut cmd,
            Instant::now() + std::time::Duration::from_secs(30),
        )
    }))
}

/// Saves a Copilot credential in the vault of the agent in `bundle` through `ouro vault
/// provider-credential --save-from /dev/stdin`, which writes it with this machine's saved unlock.
/// `None` for an agent without a vault.
#[cfg(unix)]
pub(crate) fn unix_provider_vault_save(bundle: &Path) -> Option<Arc<ProviderVaultSaver>> {
    let (ouro, agent) = vault_cli(bundle)?;
    Some(Arc::new(move |secret: &str| {
        let mut cmd = Command::new(&ouro);
        cmd.args([
            "vault",
            "provider-credential",
            "--agent",
            &agent,
            "--save-from",
            "/dev/stdin",
        ]);
        // 30 s, as the read: a first vault sync takes seconds (Ari's agents, 2026-12-23).
        save_with_ouro(
            &mut cmd,
            secret,
            Instant::now() + std::time::Duration::from_secs(30),
        )
    }))
}

/// Runs `ouro vault provider-credential --save-from` with `secret` on its stdin. Only its `code:`
/// line and the vault's answer are kept from what it says on stderr.
#[cfg(unix)]
fn save_with_ouro(cmd: &mut Command, secret: &str, deadline: Instant) -> Result<(), String> {
    let input = Zeroizing::new(secret.as_bytes().to_vec());
    let out = output_fed_until(cmd, Some(input), &|| Instant::now() >= deadline).map_err(|e| {
        format!(
            "`ouro vault provider-credential --save-from` did not complete ({})",
            e.kind()
        )
    })?;
    if out.status.success() {
        return Ok(());
    }
    Err(refusal(
        &out.stderr,
        "`ouro vault provider-credential --save-from`",
        "save v2's credential to the vault",
    ))
}

/// Runs `ouro vault provider-credential` and reads the Copilot credential it prints to the pipe.
/// Only its `code:` line and the vault's answer are kept from what it says on stderr.
#[cfg(unix)]
fn read_with_ouro(cmd: &mut Command, deadline: Instant) -> ProviderVaultRead {
    let out = output_by(cmd, Some(deadline)).map_err(|e| {
        format!(
            "`ouro vault provider-credential` did not complete ({})",
            e.kind()
        )
    })?;
    let bytes = Zeroizing::new(out.stdout);
    if out.status.success() && bytes.first() == Some(&b'{') {
        let raw = std::str::from_utf8(&bytes)
            .map_err(|_| "`ouro vault provider-credential` returned invalid data")?
            .trim();
        ouro_providers::CopilotConfig::from_credential_str(raw)
            .map_err(|_| "the vault holds an invalid Copilot credential")?;
        return Ok(Some(Zeroizing::new(raw.into())));
    }
    if said_code(&out.stderr).as_deref() == Some("provider-item-missing") {
        return Ok(None);
    }
    Err(refusal(
        &out.stderr,
        "`ouro vault provider-credential`",
        "read this agent's vault",
    ))
}

#[cfg(all(test, unix))]
#[test]
#[allow(clippy::unwrap_used)]
fn ouro_saves_what_it_is_fed_or_says_why_it_could_not() {
    let dir = tempfile::tempdir().unwrap();
    let got = dir.path().join("got");
    let save = |script: &str| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "ouro", got.to_str().unwrap()]);
        save_with_ouro(
            &mut cmd,
            r#"{"token":"gho_synthetic_saved"}"#,
            Instant::now() + std::time::Duration::from_secs(10),
        )
    };
    save(r#"cat > "$1""#).unwrap();
    assert_eq!(
        std::fs::read_to_string(&got).unwrap(),
        r#"{"token":"gho_synthetic_saved"}"#
    );
    let refused =
        save("echo 'gho_leaked' >&2; echo 'code: vault-write-failed' >&2; exit 1").unwrap_err();
    assert!(refused.contains("(vault-write-failed)"));
    assert!(!refused.contains("gho_leaked"), "only the code is kept");
    assert!(
        save("echo 'code: unknown-door' >&2; exit 1")
            .unwrap_err()
            .contains("ouro self-update")
    );
    assert!(save("exit 1").unwrap_err().contains("could not save"));
}

#[cfg(all(test, unix))]
#[test]
#[allow(clippy::unwrap_used)]
fn ouro_hands_on_the_vaults_copilot_credential_or_why_it_could_not() {
    let read = |script: &str| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        read_with_ouro(
            &mut cmd,
            Instant::now() + std::time::Duration::from_secs(10),
        )
    };
    let found = read(r#"printf '{"githubToken":"gho_synthetic"}'"#).unwrap();
    assert_eq!(
        found.as_deref().map(String::as_str),
        Some(r#"{"githubToken":"gho_synthetic"}"#)
    );
    assert_eq!(
        read("echo 'no credentials stored' >&2; echo 'code: provider-item-missing' >&2; exit 1")
            .unwrap(),
        None
    );
    let refused =
        read("echo 'gho_leaked in a message' >&2; echo 'code: vault-read-failed' >&2; exit 1")
            .unwrap_err();
    assert!(refused.contains("(vault-read-failed)"));
    assert!(!refused.contains("gho_leaked"), "only the code is kept");
    for (line, answer) in [
        (
            "vault login for a@b.c failed: HTTP 429 Too many login requests",
            "HTTP 429 (too many requests)",
        ),
        (
            "vault login for a@b.c failed: HTTP 502 you sent password=hunter2",
            "HTTP 502",
        ),
        (
            "vault login for a@b.c failed: username or password is incorrect (the saved one)",
            "username or password is incorrect (the saved one)",
        ),
        (
            "Ouro credential vault is locked on this machine for a.",
            "the vault is locked on this machine",
        ),
    ] {
        let refused = read(&format!(
            "echo '{line}' >&2; echo 'code: vault-read-failed' >&2; exit 1"
        ))
        .unwrap_err();
        assert!(
            refused.ends_with(&format!("(vault-read-failed): {answer}")),
            "{refused}"
        );
    }
    // The second is what 0.1.0-alpha.2601 says.
    for old in [
        "code: unknown-door",
        "Usage: ouro vault create|replace|recover|unlock|status [--agent <name>]\ncode: usage",
    ] {
        let said = read(&format!("echo '{old}' >&2; exit 1")).unwrap_err();
        assert!(said.contains("update it with `ouro self-update`"), "{said}");
    }
    // Its launcher's words on a machine with no Node.
    assert_eq!(
        read("echo 'ouro needs Node 22 or newer, but found: no node on PATH.' >&2; exit 1")
            .unwrap_err(),
        "`ouro` can't start: it needs Node 22 or newer, and none was found"
    );
    assert!(read("exit 1").unwrap_err().contains("could not read"));
    assert!(
        read(r#"printf '{"other":1}'"#)
            .unwrap_err()
            .contains("invalid Copilot credential")
    );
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
    provider_vault: Option<ReadOnlyProviderVault>,
    provider_vault_save: Option<Arc<ProviderVaultSaver>>,
    keychain: Arc<dyn KeychainBackend>,
    redactor: Arc<SecretRedactor>,
    /// The turns waiting to read each provider's credential.
    waits: Mutex<BTreeMap<String, Waiting>>,
    /// How often [`Self::forget`] ran for each provider, so whoever keeps something read before
    /// then knows it may be out of date.
    forgotten: Mutex<HashMap<String, u64>>,
}

struct Waiting {
    since_ms: u64,
    turns: usize,
    why: String,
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

type ProviderVaultReader = dyn Fn() -> Result<Option<Zeroizing<String>>, String> + Send + Sync;
type ProviderVaultSaver = dyn Fn(&str) -> Result<(), String> + Send + Sync;
type ProviderVaultRead = Result<Option<Zeroizing<String>>, String>;

struct ReadOnlyProviderVault {
    read: Arc<ProviderVaultReader>,
    /// The latest answer, with the `as_of` it was read for.
    last: Mutex<Option<(Instant, u64, ProviderVaultRead)>>,
}

impl ReadOnlyProviderVault {
    /// The vault's copy, from a recent read if that was for the same `as_of`: the credential's
    /// [`CredentialManager::times_forgotten`].
    fn get(&self, as_of: u64) -> ProviderVaultRead {
        let mut last = self
            .last
            .lock()
            .map_err(|_| "provider vault reader is unavailable")?;
        // A single doctor probe reads both lanes and checks custody; share the vault response.
        if let Some((at, read_for, result)) = &*last
            && *read_for == as_of
            && at.elapsed() < std::time::Duration::from_secs(30)
        {
            return result.clone();
        }
        let result = (self.read)();
        *last = Some((Instant::now(), as_of, result.clone()));
        result
    }
}

#[cfg(windows)]
const VAULT_ORIGIN: &str = "https://vault.ouro.bot";

#[cfg(windows)]
fn dpapi_unlock(
    email: &str,
    system: &std::path::Path,
    deadline: Instant,
) -> Result<Zeroizing<Vec<u8>>, String> {
    use sha2::{Digest, Sha256};
    use std::io::{ErrorKind, Read};

    // Same CurrentUser slot written by `ouro vault unlock --store windows-dpapi`.
    let digest = format!("{:x}", Sha256::digest(format!("{VAULT_ORIGIN}:{email}")));
    let file = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("Windows user profile is not loaded")?
        .join("Ouro/vault-unlock")
        .join(format!("{}.dpapi", &digest[..24]));
    let mut ciphertext = Zeroizing::new(Vec::new());
    std::fs::File::open(file)
        .and_then(|file| file.take(64 * 1024 + 1).read_to_end(&mut ciphertext))
        .map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                "provision the agent's Windows vault unlock under the account running this copy"
            } else {
                "the Windows vault unlock file cannot be read"
            }
        })?;
    if ciphertext.is_empty() || ciphertext.len() > 64 * 1024 {
        return Err("invalid Windows vault unlock file".into());
    }
    dpapi_unprotect(system, ciphertext, deadline)
}

#[cfg(windows)]
fn dpapi_unprotect(
    system: &std::path::Path,
    ciphertext: Zeroizing<Vec<u8>>,
    deadline: Instant,
) -> Result<Zeroizing<Vec<u8>>, String> {
    use base64::Engine;
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Security
$blob = [Convert]::FromBase64String([Console]::In.ReadToEnd())
$secret = [Security.Cryptography.ProtectedData]::Unprotect($blob, $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)
try { [Console]::Out.Write([Convert]::ToBase64String($secret)) }
finally { [Array]::Clear($secret, 0, $secret.Length) }
"#;
    // PowerShell keeps the daemon's environment: with it cleared, Windows CI saw it never finish.
    let mut cmd = Command::new(system.join("System32/WindowsPowerShell/v1.0/powershell.exe"));
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .current_dir(system);
    let output = output_before(&mut cmd, deadline, 64 * 1024, ciphertext).map_err(|e| {
        format!(
            "Windows DPAPI could not read the vault unlock ({})",
            e.kind()
        )
    })?;
    let bytes = Zeroizing::new(output.stdout);
    if !output.status.success() {
        return Err("Windows DPAPI could not open the vault unlock for this user".into());
    }
    let mut decoded = Zeroizing::new(Vec::new());
    base64::engine::general_purpose::STANDARD
        .decode_vec(&*bytes, &mut decoded)
        .map_err(|_| "Windows DPAPI returned an invalid unlock")?;
    if decoded.is_empty() {
        return Err("Windows DPAPI returned an empty unlock".into());
    }
    Ok(decoded)
}

#[cfg(windows)]
pub(crate) fn windows_provider_vault(
    bundle: &ouro_mind::Bundle,
) -> Option<Arc<ProviderVaultReader>> {
    let email = bundle.agent.vault.email.clone()?;
    let home = ouro_mind::user_home_dir()?;
    let agent = bundle
        .root()
        .file_name()?
        .to_str()?
        .strip_suffix(".ouro")?
        .to_owned();
    if !agent.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        || !agent.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
        || agent.ends_with('-')
        || email != format!("{agent}@ouro.bot")
        || bundle
            .agent
            .vault
            .server_url
            .as_deref()
            .is_some_and(|url| url.trim_end_matches('/') != VAULT_ORIGIN)
        || home
            .join("AgentBundles")
            .join(format!("{agent}.ouro"))
            .canonicalize()
            .ok()?
            != bundle.root().canonicalize().ok()?
    {
        return None;
    }

    Some(Arc::new(move || {
        let system = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or("Windows SystemRoot is unavailable")?;
        let program_files = std::env::var_os("ProgramFiles")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or("Windows Program Files is unavailable")?
            .canonicalize()
            .map_err(|_| "Windows Program Files is unavailable")?;
        let installed = program_files
            .join("Ouro")
            .canonicalize()
            .and_then(|path| {
                if path.starts_with(&program_files) {
                    Ok(path)
                } else {
                    Err(std::io::ErrorKind::PermissionDenied.into())
                }
            })
            .map_err(|_| "install the Ouro provider vault reader in Program Files")?;
        // Never start a bundle's program, or resolve one by the child's working directory or PATH.
        let file = |path: std::path::PathBuf, under: &std::path::Path| {
            path.canonicalize()
                .ok()
                .filter(|p| p.starts_with(under) && p.is_file())
                .ok_or("installed Windows provider reader or Node.js could not be located")
        };
        let node = file(program_files.join("nodejs/node.exe"), &program_files)?;
        let helper = file(
            installed.join("node_modules/@ouro.bot/cli/dist/repertoire/v2-provider-vault.js"),
            &installed,
        )?;
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let unlock = dpapi_unlock(&email, &system, deadline)?;
        read_with_node(&node, &helper, &agent, &installed, &home, unlock, deadline)
    }))
}

/// Starts the installed Node reader for `agent` with the vault unlock on stdin, and reads back
/// the Copilot credential it prints. It keeps the daemon's environment, like the DPAPI
/// PowerShell, without the variables that make Node load code before the reader runs.
#[cfg(windows)]
fn read_with_node(
    node: &std::path::Path,
    helper: &std::path::Path,
    agent: &str,
    installed: &std::path::Path,
    home: &std::path::Path,
    unlock: Zeroizing<Vec<u8>>,
    deadline: Instant,
) -> ProviderVaultRead {
    let mut cmd = Command::new(node);
    cmd.arg("--no-global-search-paths")
        .arg(helper)
        .arg(agent)
        .current_dir(installed)
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .env("USERPROFILE", home);
    let result = output_before(&mut cmd, deadline, 64 * 1024, unlock).map_err(|e| {
        format!(
            "Windows provider vault reader did not complete ({})",
            e.kind()
        )
    })?;
    let bytes = Zeroizing::new(result.stdout);
    match result.status.code() {
        Some(0) if bytes.first() == Some(&b'{') => {
            let raw =
                std::str::from_utf8(&bytes).map_err(|_| "vault reader returned invalid data")?;
            ouro_providers::CopilotConfig::from_credential_str(raw)
                .map_err(|_| "vault holds an invalid Copilot credential")?;
            Ok(Some(Zeroizing::new(raw.into())))
        }
        Some(3) if bytes.is_empty() => Ok(None),
        Some(4) if bytes.is_empty() => Err("the saved Windows vault unlock was rejected".into()),
        Some(5) if bytes.is_empty() => {
            Err("this vault login is not supported by the Windows reader".into())
        }
        _ => {
            Err("Windows provider vault reader refused or could not read this agent's vault".into())
        }
    }
}

/// The daemon's whole Windows read, with a stand-in for the packaged reader: DPAPI opens the
/// unlock, and the runner's own Node, at the same Program Files path, gets it over the pipes.
/// A child that can't start or finish with the daemon's environment fails here, not on a box.
#[cfg(all(test, windows))]
#[test]
#[allow(clippy::unwrap_used)]
fn node_reads_the_dpapi_unlock_through_pipes_with_the_daemons_environment() {
    let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    let mut protect = Command::new(system.join("System32/WindowsPowerShell/v1.0/powershell.exe"));
    protect.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Security
$payload = [Text.Encoding]::UTF8.GetBytes([Console]::In.ReadToEnd())
$blob = [Security.Cryptography.ProtectedData]::Protect($payload, $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)
[Console]::Out.Write([Convert]::ToBase64String($blob))
"#,
    ]);
    let fixture = b"synthetic vault unlock";
    let sealed = output_before(
        &mut protect,
        // Not what is tested: on a busy runner PowerShell once took over 30 seconds to start. Lane
        // new-mac-installs-its-own-tools chose five minutes on 2026-12-24, only to end a hang.
        Instant::now() + std::time::Duration::from_secs(300),
        64 * 1024,
        Zeroizing::new(fixture.to_vec()),
    )
    .unwrap();
    assert!(sealed.status.success());

    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("v2-provider-vault.js");
    std::fs::write(
        &helper,
        r#"const parts = []
process.stdin.on("data", d => parts.push(d)).on("end", () => {
  if (Buffer.concat(parts).toString() !== "synthetic vault unlock" || process.argv[2] !== "fresh-copy") {
    process.exitCode = 3
    return
  }
  process.stdout.write(JSON.stringify({ githubToken: "gho_synthetic", baseUrl: "https://copilot-api.example.test" }))
})
"#,
    )
    .unwrap();
    let program_files = std::path::PathBuf::from(std::env::var_os("ProgramFiles").unwrap());
    let node = program_files.join("nodejs/node.exe");
    assert!(
        node.is_file(),
        "the runner has no Node at {}",
        node.display()
    );

    // The daemon gives one read 30 seconds for DPAPI and Node together.
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    let unlock = dpapi_unprotect(&system, Zeroizing::new(sealed.stdout), deadline).unwrap();
    let home = std::path::PathBuf::from(std::env::var_os("USERPROFILE").unwrap());
    let read = read_with_node(
        &node,
        &helper,
        "fresh-copy",
        dir.path(),
        &home,
        unlock,
        deadline,
    )
    .unwrap()
    .unwrap();
    assert!(read.contains("gho_synthetic"));
}

impl CredentialManager {
    pub fn new(agent_name: impl Into<String>, redactor: Arc<SecretRedactor>) -> Self {
        Self {
            agent_name: agent_name.into(),
            memory: RwLock::new(HashMap::new()),
            vault: None,
            provider_vault: None,
            provider_vault_save: None,
            keychain: Arc::new(OsKeychain),
            redactor,
            waits: Mutex::default(),
            forgotten: Mutex::default(),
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
        let mut waits = self.waits();
        let waiting = waits.entry(unread.provider.clone()).or_insert(Waiting {
            since_ms: now_ms,
            turns: 0,
            why: String::new(),
        });
        waiting.turns += turns;
        waiting.why = self.redactor.redact(&unread.why);
        CredentialWait {
            creds: Arc::clone(self),
            provider: unread.provider,
            turns,
        }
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
                })
            })
            .collect()
    }

    pub fn with_vault(mut self, vault: Arc<dyn VaultSecretBackend>) -> Self {
        self.vault = Some(vault);
        self
    }

    /// How [`Self::save_to_provider_vault`] puts a Copilot credential in the agent's vault.
    pub fn with_provider_vault_save(mut self, save: Arc<ProviderVaultSaver>) -> Self {
        self.provider_vault_save = Some(save);
        self
    }

    pub fn with_provider_vault(mut self, read: Arc<ProviderVaultReader>) -> Self {
        self.provider_vault = Some(ReadOnlyProviderVault {
            read,
            last: Mutex::new(None),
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

    /// Hides `secret` from what is written out, and remembers it for the next lookup. One read
    /// `as_of` a [`Self::times_forgotten`] that has passed is out of date and isn't remembered.
    fn cache_secret(&self, provider: &str, secret: &str, as_of: Option<u64>) -> Zeroizing<String> {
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
        if let Some(val) = self.provider_vault_secret(provider)? {
            return Ok(ResolvedCredential {
                secret: self.cache_secret(provider, &val, Some(as_of)),
                source: CredentialSource::Vault,
            });
        }
        let item = Self::item_path(provider);
        let keychain_error = match self.keychain.get(&self.service_name(), &item) {
            Ok(Some(val)) if !val.trim().is_empty() => {
                return Ok(ResolvedCredential {
                    secret: self.cache_secret(provider, &val, Some(as_of)),
                    source: CredentialSource::Keychain,
                });
            }
            Ok(_) => None,
            Err(detail) => Some(CredentialError::Backend {
                backend: self.keychain.backend_name(),
                detail,
            }),
        };
        if let Some(val) = self.read_provider_vault(provider)? {
            // Put the vault's copy back where this machine keeps v2's, so the next start doesn't
            // need the vault. A keychain that can't take it costs only that. The vault can take many
            // seconds, and one stored here meanwhile is newer than what it answered.
            if keychain_error.is_none() {
                if let Ok(Some(newer)) = self.keychain.get(&self.service_name(), &item)
                    && !newer.trim().is_empty()
                {
                    return Ok(ResolvedCredential {
                        secret: self.cache_secret(provider, &newer, Some(as_of)),
                        source: CredentialSource::Keychain,
                    });
                }
                let _ = self.keychain.set(&self.service_name(), &item, &val);
            }
            return Ok(ResolvedCredential {
                secret: self.cache_secret(provider, &val, Some(as_of)),
                source: CredentialSource::Vault,
            });
        }
        if lookup.allow_env_fallback {
            for key in provider_env_keys(provider) {
                let found = match &lookup.env_override {
                    Some(map) => map.get(&key).cloned(),
                    None => std::env::var(&key).ok(),
                };
                if let Some(val) = found
                    && !val.trim().is_empty()
                {
                    let secret = self.cache_secret(provider, &val, Some(as_of));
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

    pub fn vault_reads_provider(&self, provider: &str) -> bool {
        self.vault_connected() || (provider == "github-copilot" && self.provider_vault.is_some())
    }

    fn read_provider_vault(
        &self,
        provider: &str,
    ) -> Result<Option<Zeroizing<String>>, CredentialError> {
        match (&self.provider_vault, provider) {
            (Some(vault), "github-copilot") => {
                vault.get(self.times_forgotten(provider)).map_err(|detail| {
                    CredentialError::Backend {
                        backend: "vaultwarden",
                        detail,
                    }
                })
            }
            _ => Ok(None),
        }
    }

    /// Proof of a vault copy, not merely a working credential in memory or the OS keychain.
    pub fn provider_has_vault_copy(&self, provider: &str) -> Result<bool, CredentialError> {
        Ok(self.provider_vault_secret(provider)?.is_some()
            || self.read_provider_vault(provider)?.is_some())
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
        if self.vault.is_some() || !matches!(provider, "github-copilot" | "copilot") {
            return None;
        }
        let saved = save(secret.trim());
        if saved.is_ok()
            && let Some(vault) = &self.provider_vault
            && let Ok(mut last) = vault.last.lock()
        {
            // The next custody check reads the vault again instead of an answer from before.
            *last = None;
        }
        Some(saved)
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
            vault_configured: self.vault_reads_provider(provider),
            keychain_backend: self.keychain.backend_name(),
        }
    }

    /// Replaces this machine's copy of `provider`'s credential with the one the agent's vault holds
    /// now. The vault keeps its own record as it is.
    pub fn store_from_provider_vault(
        &self,
        provider: &str,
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
        if cfg!(windows) {
            // A Windows copy reads the vault itself and keeps nothing in the keychain.
            self.cache_secret(provider, &secret, None);
            return Ok(CredentialSource::Vault);
        }
        let secret = self.with_kept_integration(provider, secret);
        self.store(provider, &secret).or_else(|refused| {
            // Lookups go on to the vault when the keychain is known to hold nothing. An older
            // credential there would win, and one that can't be read now may be readable later.
            let item = Self::item_path(provider);
            let nothing_older = matches!(
                self.keychain.get(&self.service_name(), &item),
                Ok(old) if old.as_deref().is_none_or(|old| old.trim().is_empty())
            );
            if nothing_older && matches!(refused, CredentialError::Backend { .. }) {
                self.cache_secret(provider, &secret, None);
                return Ok(CredentialSource::Vault);
            }
            Err(refused)
        })
    }

    /// The vault's Copilot record has no place for an integration id, so the one this machine keeps
    /// goes on with the new token.
    fn with_kept_integration(
        &self,
        provider: &str,
        secret: Zeroizing<String>,
    ) -> Zeroizing<String> {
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
        // Under the lock, so nothing read before this is remembered after it.
        *self.counts().entry(provider.into()).or_default() += 1;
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
