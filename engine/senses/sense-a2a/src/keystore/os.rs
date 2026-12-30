//! The OS keychain: the macOS Keychain through `/usr/bin/security`, or a freedesktop Secret
//! Service through `secret-tool`. A seed never goes on a command line, where other processes
//! could see it: it is written to the tool's standard input and read from its standard output.
//!
//! Both dialects are compiled on every platform and run through a [`KeychainTool`], so their
//! exit-code handling is tested everywhere with a scripted tool instead of the real keychain.

use super::{A2AKeyStore, KeyCustody, KeyStoreError, decode_seed_b64, encode_seed_b64};
use ouro_core::macos_keychain as mac;
pub use ouro_core::macos_keychain::Reply as ToolOutput;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use zeroize::Zeroizing;

/// The absolute path, so a `security` earlier on `PATH` can never be handed a seed.
pub const SECURITY: &str = "/usr/bin/security";
pub const SECRET_TOOL: &str = "secret-tool";

// `security` exits with the low byte of the Security framework's OSStatus.
const MAC_NOT_FOUND: i32 = 44; // errSecItemNotFound (-25300)
const MAC_DUPLICATE: i32 = 45; // errSecDuplicateItem (-25299)
const MAC_INTERACTION_NOT_ALLOWED: i32 = 36; // errSecInteractionNotAllowed (-25308)
const MAC_NO_SUCH_KEYCHAIN: i32 = 50; // errSecNoSuchKeychain (-25294)
const MAC_AUTH_FAILED: i32 = 51; // errSecAuthFailed (-25293)
const MAC_USER_CANCELED: i32 = 128; // errSecUserCanceled (-128)

/// Which OS keychain this machine has, if any sense-a2a can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainKind {
    MacOs,
    SecretService,
    /// No OS keychain sense-a2a can use here; the reason says why.
    Unsupported(&'static str),
}

impl KeychainKind {
    pub fn native() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::SecretService
        } else if cfg!(windows) {
            Self::Unsupported("sense-a2a does not use Windows Credential Manager yet")
        } else {
            Self::Unsupported("sense-a2a supports no OS keychain on this platform")
        }
    }
}

/// Runs a keychain tool. [`SystemKeychainTool`] spawns the real one; tests script it.
pub trait KeychainTool: Send + Sync {
    fn mac_read(&self, args: &[&str]) -> std::io::Result<ToolOutput> {
        self.run(SECURITY, args, None)
    }

    /// Runs `program` with `args`, writing `stdin` to its standard input when given.
    fn run(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> std::io::Result<ToolOutput>;

    fn mac_save_step(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        _deadline: std::time::Instant,
    ) -> std::io::Result<ToolOutput> {
        self.run(SECURITY, args, stdin)
    }
}

pub struct SystemKeychainTool;

impl KeychainTool for SystemKeychainTool {
    fn mac_read(&self, args: &[&str]) -> std::io::Result<ToolOutput> {
        mac::read_secret(args, std::time::Instant::now() + mac::READ_WAIT)
    }

    fn mac_save_step(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        deadline: std::time::Instant,
    ) -> std::io::Result<ToolOutput> {
        let mut tool = Command::new(SECURITY);
        tool.args(args);
        mac::run(tool, stdin, deadline)
    }

    fn run(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> std::io::Result<ToolOutput> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            // A tool that exits without reading its input still reports why through its status.
            match pipe.write_all(input) {
                Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => return Err(e),
                _ => {}
            }
        }
        let out = child.wait_with_output()?;
        Ok(ToolOutput {
            code: out.status.code(),
            stdout: Zeroizing::new(out.stdout),
            stderr: out.stderr,
        })
    }
}

/// A2A seeds in the OS keychain, one item per identity: service `service`, account the
/// identity id, value the base64url seed.
pub struct OsKeychainKeyStore {
    service: String,
    kind: KeychainKind,
    tool: Arc<dyn KeychainTool>,
}

impl OsKeychainKeyStore {
    /// This machine's keychain, through the real tool.
    pub fn new(service: &str) -> Self {
        Self::with_tool(
            service,
            KeychainKind::native(),
            Arc::new(SystemKeychainTool),
        )
    }

    pub fn with_tool(service: &str, kind: KeychainKind, tool: Arc<dyn KeychainTool>) -> Self {
        Self {
            service: service.into(),
            kind,
            tool,
        }
    }

    pub fn kind(&self) -> KeychainKind {
        self.kind
    }

    fn run(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<ToolOutput, KeyStoreError> {
        self.tool.run(program, args, stdin).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                KeyStoreError::Unavailable {
                    reason: format!("{program} is not installed"),
                }
            } else {
                KeyStoreError::Backend(format!("cannot run {program}: {}", e.kind()))
            }
        })
    }

    // ---- macOS Keychain ------------------------------------------------------------------

    fn mac_load(&self, id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        let out = self
            .tool
            .mac_read(&["find-generic-password", "-s", &self.service, "-a", id, "-w"])
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    KeyStoreError::Unavailable {
                        reason: e.get_ref().map_or_else(
                            || format!("{SECURITY} is not installed"),
                            ToString::to_string,
                        ),
                    }
                } else {
                    KeyStoreError::Backend(format!("cannot run {SECURITY}: {e}"))
                }
            })?;
        match out.code {
            Some(0) => decode_output(&out.stdout).map(Some),
            Some(MAC_NOT_FOUND) => Ok(None),
            code => Err(mac_error("read", code)),
        }
    }

    fn mac_store(&self, id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        let encoded = encode_seed_b64(seed);
        // No `-U`: an item that already exists is never replaced.
        let line = Zeroizing::new(format!(
            "add-generic-password -s {} -a {} -w {}\n",
            quote_security_arg(&self.service)?,
            quote_security_arg(id)?,
            quote_security_arg(&encoded)?
        ));
        let out = mac::save(line.as_bytes(), mac::SAVE_WAIT, |args, input, end| {
            self.tool.mac_save_step(args, input, end)
        })
        .map_err(|error| match error {
            mac::SaveError::Missing(why) => KeyStoreError::Backend(format!(
                "Couldn't save the A2A key: {why}. {}",
                mac::CHOOSE_DEFAULT
            )),
            mac::SaveError::Unconfirmed => KeyStoreError::Backend(mac::UNCONFIRMED.into()),
            mac::SaveError::Probe(reply) => mac_error("default check", reply.code),
            mac::SaveError::ProbeTool(e) | mac::SaveError::Tool(e)
                if e.kind() == std::io::ErrorKind::TimedOut =>
            {
                KeyStoreError::Backend(mac::TIMED_OUT.into())
            }
            mac::SaveError::ProbeTool(e) => {
                KeyStoreError::Backend(format!("{}{}", mac::CHECK_FAILED, e.kind()))
            }
            mac::SaveError::Tool(e) => {
                KeyStoreError::Backend(format!("cannot run {SECURITY}: {}", e.kind()))
            }
        })?;
        match out.code {
            Some(0) => Ok(()),
            Some(MAC_DUPLICATE) => Err(KeyStoreError::AlreadyStored {
                identity_id: id.into(),
            }),
            code => Err(mac_error("write", code)),
        }
    }

    fn mac_delete(&self, id: &str) -> Result<(), KeyStoreError> {
        let out = self.run(
            SECURITY,
            &["delete-generic-password", "-s", &self.service, "-a", id],
            None,
        )?;
        match out.code {
            Some(0) | Some(MAC_NOT_FOUND) => Ok(()),
            code => Err(mac_error("delete", code)),
        }
    }

    // ---- freedesktop Secret Service ------------------------------------------------------

    fn ss_load(&self, id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        let out = self.run(
            SECRET_TOOL,
            &["lookup", "service", &self.service, "account", id],
            None,
        )?;
        match out.code {
            Some(0) => decode_output(&out.stdout).map(Some),
            // `secret-tool lookup` exits 1 and prints nothing when no item matches; a real
            // failure prints why on stderr.
            Some(_) if stderr_line(&out.stderr).is_empty() => Ok(None),
            _ => Err(ss_error("read", &out)),
        }
    }

    fn ss_store(&self, id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        // `secret-tool store` replaces a matching item, so look first: never replace a key.
        if self.ss_load(id)?.is_some() {
            return Err(KeyStoreError::AlreadyStored {
                identity_id: id.into(),
            });
        }
        let encoded = encode_seed_b64(seed);
        let label = format!("Ouroboros A2A identity ({id})");
        let out = self.run(
            SECRET_TOOL,
            &[
                "store",
                "--label",
                &label,
                "service",
                &self.service,
                "account",
                id,
            ],
            Some(encoded.as_bytes()),
        )?;
        match out.code {
            Some(0) => Ok(()),
            _ => Err(ss_error("write", &out)),
        }
    }

    fn ss_delete(&self, id: &str) -> Result<(), KeyStoreError> {
        let out = self.run(
            SECRET_TOOL,
            &["clear", "service", &self.service, "account", id],
            None,
        )?;
        match out.code {
            Some(0) => Ok(()),
            _ => Err(ss_error("delete", &out)),
        }
    }
}

impl A2AKeyStore for OsKeychainKeyStore {
    fn load_seed(&self, identity_id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        match self.kind {
            KeychainKind::MacOs => self.mac_load(identity_id),
            KeychainKind::SecretService => self.ss_load(identity_id),
            KeychainKind::Unsupported(reason) => Err(unsupported(reason)),
        }
    }

    fn store_seed(&self, identity_id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        match self.kind {
            KeychainKind::MacOs => self.mac_store(identity_id, seed),
            KeychainKind::SecretService => self.ss_store(identity_id, seed),
            KeychainKind::Unsupported(reason) => Err(unsupported(reason)),
        }
    }

    fn delete_seed(&self, identity_id: &str) -> Result<(), KeyStoreError> {
        match self.kind {
            KeychainKind::MacOs => self.mac_delete(identity_id),
            KeychainKind::SecretService => self.ss_delete(identity_id),
            KeychainKind::Unsupported(reason) => Err(unsupported(reason)),
        }
    }

    fn backend_name(&self) -> &'static str {
        match self.kind {
            KeychainKind::MacOs => "macos-keychain",
            KeychainKind::SecretService => "secret-service",
            KeychainKind::Unsupported(_) => "os-keychain",
        }
    }

    fn custody(&self, identity_id: &str) -> KeyCustody {
        let readable_by = match self.kind {
            KeychainKind::MacOs => {
                "any process running as this OS user, through /usr/bin/security, without a prompt (the keychain item trusts that tool)"
            }
            KeychainKind::SecretService => {
                "any process running as this OS user while the keyring is unlocked"
            }
            KeychainKind::Unsupported(_) => "nothing: this machine has no OS keychain",
        };
        KeyCustody {
            store: self.backend_name(),
            location: format!("service {}, account {identity_id}", self.service),
            plaintext: false,
            readable_by,
            why: None,
        }
    }
}

fn unsupported(reason: &str) -> KeyStoreError {
    KeyStoreError::Unavailable {
        reason: reason.into(),
    }
}

fn decode_output(stdout: &[u8]) -> Result<Zeroizing<[u8; 32]>, KeyStoreError> {
    let text = std::str::from_utf8(stdout)
        .map_err(|_| KeyStoreError::InvalidSeed("the stored value is not text".into()))?;
    if text.trim().is_empty() {
        return Err(KeyStoreError::InvalidSeed(
            "the stored value is empty".into(),
        ));
    }
    decode_seed_b64(text)
}

fn quote_security_arg(s: &str) -> Result<String, KeyStoreError> {
    if s.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        return Err(KeyStoreError::Backend(
            "a macOS keychain service or account must not contain line breaks".into(),
        ));
    }
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}

fn mac_error(action: &str, code: Option<i32>) -> KeyStoreError {
    let why = match code {
        Some(MAC_INTERACTION_NOT_ALLOWED) => {
            "the keychain is locked and this session cannot ask to unlock it; unlock the login keychain (security unlock-keychain) or run where it is unlocked"
        }
        Some(MAC_AUTH_FAILED) => "the keychain refused access",
        Some(MAC_NO_SUCH_KEYCHAIN) => "the keychain could not be found",
        Some(MAC_USER_CANCELED) => "the keychain prompt was cancelled",
        Some(_) => "the keychain returned an error",
        None => "security was stopped by a signal",
    };
    let status = code.map_or_else(|| "none".to_string(), |c| c.to_string());
    KeyStoreError::Backend(format!(
        "macOS Keychain {action} failed: {why} (security exit {status})"
    ))
}

fn ss_error(action: &str, out: &ToolOutput) -> KeyStoreError {
    let detail = stderr_line(&out.stderr);
    let lower = detail.to_ascii_lowercase();
    if lower.contains("org.freedesktop.secrets")
        || lower.contains("d-bus")
        || lower.contains("dbus")
    {
        return KeyStoreError::Unavailable {
            reason: format!("no Secret Service is running ({detail})"),
        };
    }
    let status = out
        .code
        .map_or_else(|| "none".to_string(), |c| c.to_string());
    let detail = if detail.is_empty() {
        "no detail".to_string()
    } else {
        detail
    };
    KeyStoreError::Backend(format!(
        "Secret Service {action} failed: {detail} (secret-tool exit {status})"
    ))
}

/// The first line of a tool's stderr, printable characters only and at most 200 of them. A
/// read or delete never hands the tool a seed, and a write's stderr names no value, so this
/// carries no key; it is trimmed only to keep messages short and single-line.
fn stderr_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}
