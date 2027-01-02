//! Where this machine keeps what opens a vault. `ouro` writes the same places, so each reads what
//! the other saved: macOS Keychain, Linux Secret Service, a Windows DPAPI file, or a file.

use crate::crypto::sha256_hex;
use crate::error::VaultError;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_core::macos_keychain as mac;
use ring::{aead, hkdf};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub type Secret = Zeroizing<String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    MacosKeychain,
    LinuxSecretService,
    WindowsDpapi,
    /// A file encrypted to this machine and user.
    SealedFile,
    /// A file only this user can read, which a person chose.
    PlaintextFile,
}

impl StoreKind {
    /// What `ouro` and `OURO_VAULT_UNLOCK_STORE` call each store.
    const NAMES: [(Self, &str); 5] = [
        (Self::MacosKeychain, "macos-keychain"),
        (Self::WindowsDpapi, "windows-dpapi"),
        (Self::LinuxSecretService, "linux-secret-service"),
        (Self::PlaintextFile, "plaintext-file"),
        (Self::SealedFile, "sealed-file"),
    ];

    pub fn name(self) -> &'static str {
        let named = Self::NAMES.iter().find(|(kind, _)| *kind == self);
        named.map_or("", |(_, name)| name)
    }

    pub fn named(name: &str) -> Option<Self> {
        let named = Self::NAMES.iter().find(|(_, named)| *named == name);
        named.map(|(kind, _)| *kind)
    }

    /// Why this machine can't have such a store, when it can't.
    fn elsewhere(self) -> Option<&'static str> {
        let (here, only) = match self {
            Self::MacosKeychain => (cfg!(target_os = "macos"), "macOS"),
            Self::WindowsDpapi => (cfg!(windows), "Windows"),
            Self::LinuxSecretService => (cfg!(target_os = "linux"), "Linux"),
            Self::SealedFile => (cfg!(unix), "Linux and macOS"),
            Self::PlaintextFile => (true, ""),
        };
        (!here).then_some(only)
    }

    pub(crate) fn here(self) -> Result<Self, VaultError> {
        match self.elsewhere() {
            None => Ok(self),
            Some(only) => Err(VaultError::failed(format!(
                "the unlock store {} is only on {only}",
                self.name()
            ))),
        }
    }
}

/// One secret's place in every store.
#[derive(Debug, Clone)]
pub struct Slot {
    pub service: String,
    pub account: String,
    /// Names the file in the file-backed stores.
    pub id: String,
    pub noun: &'static str,
    pub label: String,
    /// What to do when a sealed file can't be opened here.
    pub reseal: &'static str,
}

#[derive(Debug, Clone)]
pub struct LocalStore {
    pub kind: StoreKind,
    pub home: PathBuf,
}

/// How long one keychain tool may take. The tools answer in well under a second; this only stops
/// one that waits for a person. 30 s is the time the whole vault read had when `ouro` made it
/// (chosen for the daemon's vault reads by Ari's agents, 2026-12-23).
pub(crate) const TOOL_WAIT: Duration = Duration::from_secs(30);

/// How long PowerShell may take. A busy runner needed minutes to start it (lane
/// new-mac-installs-its-own-tools, 2026-12-24); callers with less time stop waiting on their own.
const POWERSHELL_WAIT: Duration = Duration::from_secs(300);

impl LocalStore {
    pub fn read(&self, slot: &Slot) -> Result<Option<Secret>, VaultError> {
        match self.kind {
            StoreKind::MacosKeychain => {
                let out = mac::read_secret(
                    &[
                        "find-generic-password",
                        "-s",
                        &slot.service,
                        "-a",
                        &slot.account,
                        "-w",
                    ],
                    Instant::now() + TOOL_WAIT,
                )
                .map_err(|e| {
                    VaultError::failed(format!(
                        "failed to read {} from macOS Keychain: {e}",
                        slot.noun
                    ))
                })?;
                let ran = Ran {
                    status: out.code,
                    said: Zeroizing::new(String::from_utf8_lossy(&out.stdout).trim().to_owned()),
                    detail: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                };
                keychain_read_reply(ran, self.kind, slot)
            }
            StoreKind::LinuxSecretService => {
                let mut c = Command::new("secret-tool");
                c.args(["lookup", "service", &slot.service, "account", &slot.account]);
                keychain_read(c, self.kind, slot)
            }
            StoreKind::WindowsDpapi | StoreKind::SealedFile | StoreKind::PlaintextFile => {
                self.read_file(slot)
            }
        }
    }

    pub fn write(&self, slot: &Slot, secret: &str) -> Result<(), VaultError> {
        match self.kind {
            StoreKind::MacosKeychain => write_macos(
                || {
                    let mut tool = Command::new("security");
                    tool.env("PATH", ouro_core::exec::tool_path());
                    ouro_core::exec::find_program(&mut tool);
                    tool
                },
                slot,
                secret,
            ),
            StoreKind::LinuxSecretService => {
                let mut c = Command::new("secret-tool");
                c.args(["store", "--label", &slot.label]);
                c.args(["service", &slot.service, "account", &slot.account]);
                keychain_write(c, secret, self.kind, slot)
            }
            StoreKind::WindowsDpapi => {
                let sealed = dpapi("protect", "secret", secret, POWERSHELL_WAIT)?;
                self.write_file(slot, &format!("{}\n", *sealed))
            }
            StoreKind::SealedFile => self.write_file(slot, &seal(slot, secret)?),
            StoreKind::PlaintextFile => {
                self.write_file(slot, &Zeroizing::new(format!("{secret}\n")))
            }
        }
    }

    /// Whether a file-backed store has a file for `slot`, readable or not.
    pub fn has_file(&self, slot: &Slot) -> bool {
        self.file(slot).symlink_metadata().is_ok()
    }

    /// Removes `slot`'s file from a file-backed store; one that isn't there is fine.
    pub fn remove_file(&self, slot: &Slot) -> Result<(), VaultError> {
        let file = self.file(slot);
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(VaultError::failed(format!(
                "the {} file at {} can't be removed: {e}",
                slot.noun,
                file.display()
            ))),
            _ => Ok(()),
        }
    }

    pub(crate) fn file(&self, slot: &Slot) -> PathBuf {
        let (dir, extension) = match self.kind {
            StoreKind::SealedFile => ("vault-unlock-sealed", "sealed"),
            StoreKind::WindowsDpapi => ("vault-unlock-dpapi/vault-unlock", "dpapi"),
            _ => ("vault-unlock", "secret"),
        };
        let name = format!("{}.{extension}", &sha256_hex(&slot.id)[..24]);
        if cfg!(windows)
            && self.kind == StoreKind::WindowsDpapi
            && let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())
        {
            return Path::new(&local).join("Ouro/vault-unlock").join(name);
        }
        self.home.join(".ouro-cli").join(dir).join(name)
    }

    fn read_file(&self, slot: &Slot) -> Result<Option<Secret>, VaultError> {
        let file = self.file(slot);
        let noun = slot.noun;
        let cannot = |e: std::io::Error| {
            VaultError::failed(format!(
                "the {noun} file at {} can't be read: {e}",
                file.display()
            ))
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match std::fs::metadata(&file) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(cannot(e)),
                Ok(meta) if meta.permissions().mode() & 0o077 != 0 => {
                    return Err(VaultError::failed(format!(
                        "refusing to read the {noun} file at {0}, because other people on this machine can; run `chmod 600 {0}`",
                        file.display()
                    )));
                }
                Ok(_) => {}
            }
        }
        let text = match std::fs::read_to_string(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            text => Zeroizing::new(text.map_err(cannot)?),
        };
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let secret = match self.kind {
            StoreKind::SealedFile => unseal(slot, &file, text)?,
            StoreKind::WindowsDpapi => dpapi("unprotect", "ciphertext", text, POWERSHELL_WAIT)?,
            _ => Zeroizing::new(text.to_owned()),
        };
        Ok(Some(Zeroizing::new(secret.trim().to_owned())).filter(|s| !s.is_empty()))
    }

    fn write_file(&self, slot: &Slot, text: &str) -> Result<(), VaultError> {
        let file = self.file(slot);
        write_private(&file, text).map_err(|e| {
            VaultError::failed(format!(
                "the {} file at {} can't be written: {e}",
                slot.noun,
                file.display()
            ))
        })
    }
}

/// The credentials v2 keeps for one Windows account, each in a file only that account can open.
#[derive(Debug, Clone)]
pub struct WindowsCredentials {
    folder: PathBuf,
}

impl WindowsCredentials {
    /// `None` when this account has no folder of its own to keep them in.
    pub fn of_this_account() -> Option<Self> {
        let local = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty());
        let local = local
            .map(PathBuf::from)
            .or_else(|| Some(std::env::home_dir()?.join("AppData/Local")))?;
        Some(Self {
            folder: local.join("Ouro/credentials"),
        })
    }

    fn file(&self, service: &str, account: &str) -> PathBuf {
        let id = sha256_hex(&format!("{service}\0{account}"));
        self.folder.join(format!("{}.dpapi", &id[..24]))
    }

    /// Stops waiting for Windows at `deadline`. One that isn't there is answered at once.
    pub fn get(
        &self,
        service: &str,
        account: &str,
        deadline: Option<Instant>,
    ) -> Result<Option<Secret>, VaultError> {
        let file = self.file(service, account);
        let sealed = match std::fs::read_to_string(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                let at = file.display();
                return Err(VaultError::failed(format!("{at} can't be read: {e}")));
            }
            Ok(sealed) => sealed,
        };
        let wait = deadline.map_or(POWERSHELL_WAIT, |end| {
            end.saturating_duration_since(Instant::now())
                .min(POWERSHELL_WAIT)
        });
        dpapi("unprotect", "ciphertext", sealed.trim(), wait)
            .map(Some)
            .map_err(|e| {
                VaultError::failed(format!(
                    "{} can't be opened: {e}. Only the Windows account that saved it can open it; if this is that account, save the credential again, or delete the file if nothing needs it",
                    file.display()
                ))
            })
    }

    pub fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), VaultError> {
        let sealed = dpapi("protect", "secret", secret, POWERSHELL_WAIT)?;
        let file = self.file(service, account);
        write_private(&file, &sealed)
            .map_err(|e| VaultError::failed(format!("{} can't be written: {e}", file.display())))
    }

    pub fn delete(&self, service: &str, account: &str) -> Result<(), VaultError> {
        let file = self.file(service, account);
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(VaultError::failed(format!(
                "{} can't be removed: {e}",
                file.display()
            ))),
            _ => Ok(()),
        }
    }
}

/// Writes `text` to `file`, readable by this user alone, in a folder that is too.
pub(crate) fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    // Another process or thread may read or write it meanwhile, so it is put in place whole.
    let part = file.with_extension(format!("{}.part", nonce_hex()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let wrote = options
        .open(&part)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&part, file));
    if wrote.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    wrote
}

fn nonce_hex() -> String {
    let mut nonce = [0u8; 8];
    // Without randomness the name repeats, and `create_new` then refuses instead of overwriting.
    let _ = getrandom::fill(&mut nonce);
    nonce.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) struct Ran {
    pub status: Option<i32>,
    pub said: Secret,
    pub detail: String,
}

pub(crate) fn run(mut cmd: Command, input: Option<&str>, wait: Duration) -> Ran {
    let input = input.map(|text| Zeroizing::new(text.as_bytes().to_vec()));
    let until = Instant::now() + wait;
    let ran = ouro_core::ouro_cli::output_fed_until(&mut cmd, input, &|| Instant::now() >= until);
    match ran {
        Ok(out) => {
            let bytes = Zeroizing::new(out.stdout);
            Ran {
                status: out.status.code(),
                said: Zeroizing::new(String::from_utf8_lossy(&bytes).trim().to_owned()),
                detail: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            }
        }
        Err(e) => Ran {
            status: None,
            said: Secret::default(),
            detail: match e.kind() {
                std::io::ErrorKind::TimedOut => "it did not answer".into(),
                std::io::ErrorKind::NotFound => "its command-line tool is not installed".into(),
                _ => e.to_string(),
            },
        },
    }
}

/// Why the keychain is closed to this process, as against having no such item.
fn closed(detail: &str) -> Option<&'static str> {
    let detail = detail.to_lowercase();
    let sandboxed = [
        "operation not permitted",
        "unable to obtain authorization",
        "seckeychainsearchcreatefromattributes: one or more parameters",
    ];
    if sandboxed.iter().any(|w| detail.contains(w)) {
        return Some(
            "Blocked by the sandbox this command runs in: it closes the keychain. Fix: run it in a terminal, or from the owner's own chat with the agent.",
        );
    }
    detail.contains("user interaction is not allowed").then_some(
        "Blocked by macOS: the login keychain is locked, or this process is outside the person's login session (as over ssh). Fix: run it in a terminal on this Mac while its owner is logged in.",
    )
}

pub(crate) fn keychain_failed(doing: &str, kind: StoreKind, ran: &Ran) -> VaultError {
    let keychain = match kind {
        StoreKind::MacosKeychain => "macOS Keychain",
        _ => "Linux Secret Service",
    };
    let why = match (ran.detail.as_str(), ran.status) {
        ("", Some(code)) => format!("exit {code}"),
        ("", None) => "its tool was stopped".into(),
        (detail, _) => detail.trim_end_matches('.').to_owned(),
    };
    let closed = closed(&ran.detail).map_or(String::new(), |c| format!(". {c}"));
    VaultError::failed(format!("failed to {doing} {keychain}: {why}{closed}"))
}

fn keychain_read(cmd: Command, kind: StoreKind, slot: &Slot) -> Result<Option<Secret>, VaultError> {
    let ran = run(cmd, None, TOOL_WAIT);
    keychain_read_reply(ran, kind, slot)
}

fn keychain_read_reply(
    ran: Ran,
    kind: StoreKind,
    slot: &Slot,
) -> Result<Option<Secret>, VaultError> {
    if ran.status == Some(0) {
        return Ok(Some(ran.said).filter(|s| !s.is_empty()));
    }
    if absent(kind, ran.status, &ran.detail) {
        return Ok(None);
    }
    let doing = format!("read {} from", slot.noun);
    Err(keychain_failed(&doing, kind, &ran))
}

/// Whether the keychain said it has no such item. A sandboxed `security` says so too, after its
/// refusal, and that is a failure.
pub(crate) fn absent(kind: StoreKind, status: Option<i32>, detail: &str) -> bool {
    let said = detail.to_lowercase();
    let none = match kind {
        StoreKind::MacosKeychain => {
            status == Some(44) || said.contains("could not be found in the keychain")
        }
        _ => (status == Some(1) && said.is_empty()) || said.contains("not found"),
    };
    none && closed(detail).is_none()
}

fn write_macos(
    security: impl Fn() -> Command,
    slot: &Slot,
    secret: &str,
) -> Result<(), VaultError> {
    // The secret goes in on standard input: any process can see another's arguments.
    let mut line = Zeroizing::new(String::from("add-generic-password -U"));
    for word in ["-s", &slot.service, "-a", &slot.account, "-w", secret] {
        line.push(' ');
        line.push_str(&quoted(word)?);
    }
    line.push('\n');
    let failure = |why: &str| VaultError::failed(format!("Couldn't save the {}: {why}", slot.noun));
    let result = mac::save_with_command(security, line.as_bytes(), TOOL_WAIT);
    let (action, reply) = match result {
        Ok(out) if out.code == Some(0) => return Ok(()),
        Ok(out) => (format!("store {} in", slot.noun), out),
        Err(mac::SaveError::Probe(out)) => (
            format!("check the default before storing {} in", slot.noun),
            out,
        ),
        Err(mac::SaveError::Missing(why)) => {
            return Err(failure(&format!("{why}. {}", mac::CHOOSE_DEFAULT)));
        }
        Err(mac::SaveError::Unconfirmed) => return Err(failure(mac::UNCONFIRMED)),
        Err(mac::SaveError::ProbeTool(e) | mac::SaveError::Tool(e))
            if e.kind() == std::io::ErrorKind::TimedOut =>
        {
            return Err(failure(mac::TIMED_OUT));
        }
        Err(mac::SaveError::ProbeTool(e)) => {
            return Err(failure(&format!("{}{e}", mac::CHECK_FAILED)));
        }
        Err(mac::SaveError::Tool(e)) => return Err(failure(&format!("macOS Keychain: {e}"))),
    };
    let ran = Ran {
        status: reply.code,
        said: Secret::default(),
        detail: String::from_utf8_lossy(&reply.stderr).trim().to_owned(),
    };
    Err(keychain_failed(&action, StoreKind::MacosKeychain, &ran))
}

fn keychain_write(
    cmd: Command,
    input: &str,
    kind: StoreKind,
    slot: &Slot,
) -> Result<(), VaultError> {
    let ran = run(cmd, Some(input), TOOL_WAIT);
    if ran.status == Some(0) {
        return Ok(());
    }
    let doing = format!("store {} in", slot.noun);
    Err(keychain_failed(&doing, kind, &ran))
}

/// One word for `security -i`, which reads its commands a line at a time.
pub(crate) fn quoted(word: &str) -> Result<Secret, VaultError> {
    if word.contains(['\0', '\r', '\n']) {
        return Err(VaultError::failed(
            "a secret or name with a line break can't be kept in macOS Keychain",
        ));
    }
    let word = Zeroizing::new(word.replace('\\', "\\\\"));
    let word = Zeroizing::new(word.replace('"', "\\\""));
    Ok(Zeroizing::new(format!("\"{}\"", *word)))
}

/// The machine identities a sealed file can be tied to, most lasting first: a machine-id can be
/// made anew at boot on a read-only system.
const IDENTITIES: [(&str, &str); 4] = [
    ("device-tree-serial", "/proc/device-tree/serial-number"),
    ("dmi-product-uuid", "/sys/class/dmi/id/product_uuid"),
    ("machine-id", "/etc/machine-id"),
    ("dbus-machine-id", "/var/lib/dbus/machine-id"),
];
const MAC_IDENTITY: &str = "io-platform-uuid";

fn identity(source: &str) -> Option<String> {
    let text = if source == MAC_IDENTITY {
        let mut c = Command::new("ioreg");
        c.args(["-rd1", "-c", "IOPlatformExpertDevice"]);
        let said = run(c, None, TOOL_WAIT).said;
        let (_, after) = said.split_once("\"IOPlatformUUID\"")?;
        after.split('"').nth(1)?.to_owned()
    } else {
        let (_, file) = IDENTITIES.iter().find(|(name, _)| *name == source)?;
        std::fs::read_to_string(file).ok()?.replace('\0', "")
    };
    Some(text.trim().to_owned()).filter(|t| !t.is_empty())
}

/// Whether a sealed file can be tied to this machine.
pub(crate) fn can_seal() -> bool {
    match cfg!(target_os = "macos") {
        true => identity(MAC_IDENTITY).is_some(),
        false => IDENTITIES.iter().any(|(name, _)| identity(name).is_some()),
    }
}

/// What `secret-tool` says where nothing answers as the Secret Service. A locked keyring answers.
const NO_SECRET_SERVICE: [&str; 8] = [
    "its command-line tool is not installed",
    "dbus",
    "d-bus",
    "message bus",
    "org.freedesktop.secrets",
    "activatable",
    "could not connect",
    "it did not answer",
];

/// Whether a Secret Service answers here, asked by looking `slot` up.
pub(crate) fn secret_service_answers(slot: &Slot) -> bool {
    let mut c = Command::new("secret-tool");
    c.args(["lookup", "service", &slot.service, "account", &slot.account]);
    // In English, whatever language the person reads.
    c.env("LC_ALL", "C");
    let said = run(c, None, TOOL_WAIT).detail.to_lowercase();
    !NO_SECRET_SERVICE.iter().any(|no| said.contains(no))
}

/// This user's number: who owns a file this process makes says it without `unsafe`.
#[cfg(unix)]
fn uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let file = std::env::temp_dir().join(format!("ouro-uid-{}", nonce_hex()));
    let made = std::fs::File::create_new(&file).ok()?;
    let uid = made.metadata().ok().map(|m| m.uid());
    let _ = std::fs::remove_file(&file);
    uid
}

#[cfg(not(unix))]
fn uid() -> Option<u32> {
    Some(0)
}

/// The key of a sealed file: this machine, this user and this slot.
fn sealed_key(slot: &Slot, identity: &str) -> Option<aead::LessSafeKey> {
    let info = format!("{}\0{}", slot.id, uid()?);
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, b"ouro.vault.sealed-file.v1");
    let prk = salt.extract(identity.as_bytes());
    let mut key = Zeroizing::new([0u8; 32]);
    let info = [info.as_bytes()];
    let okm = prk.expand(&info, hkdf::HKDF_SHA256).ok()?;
    okm.fill(&mut *key).ok()?;
    let key = aead::UnboundKey::new(&aead::AES_256_GCM, &*key).ok()?;
    Some(aead::LessSafeKey::new(key))
}

fn seal(slot: &Slot, secret: &str) -> Result<String, VaultError> {
    let sources = if cfg!(target_os = "macos") {
        vec![MAC_IDENTITY]
    } else {
        IDENTITIES.map(|(name, _)| name).to_vec()
    };
    let sealed = sources.into_iter().find_map(|source| {
        let key = sealed_key(slot, &identity(source)?)?;
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).ok()?;
        let mut text = Zeroizing::new(secret.as_bytes().to_vec());
        let unique = aead::Nonce::assume_unique_for_key(nonce);
        let tag = key
            .seal_in_place_separate_tag(unique, aead::Aad::empty(), &mut text)
            .ok()?;
        Some(json!({
            "schemaVersion": 1,
            "source": source,
            "iv": STANDARD.encode(nonce),
            "tag": STANDARD.encode(tag.as_ref()),
            "ciphertext": STANDARD.encode(&*text),
        }))
    });
    sealed.map(|s| format!("{s}\n")).ok_or_else(|| {
        VaultError::failed("a sealed file needs this machine's identity, and none is readable here")
    })
}

fn unseal(slot: &Slot, file: &Path, text: &str) -> Result<Secret, VaultError> {
    let at = format!("the sealed {} file at {}", slot.noun, file.display());
    let sealed: Value = serde_json::from_str(text)
        .map_err(|_| VaultError::failed(format!("{at} is not readable JSON; {}", slot.reseal)))?;
    let part = |name: &str| STANDARD.decode(sealed[name].as_str()?).ok();
    let open = || {
        if sealed["schemaVersion"] != 1 {
            return None;
        }
        let key = sealed_key(slot, &identity(sealed["source"].as_str()?)?)?;
        let nonce = aead::Nonce::try_assume_unique_for_key(&part("iv")?).ok()?;
        let mut text = Zeroizing::new(part("ciphertext")?);
        text.extend(part("tag")?);
        let opened = key
            .open_in_place(nonce, aead::Aad::empty(), &mut text)
            .ok()?;
        std::str::from_utf8(opened)
            .ok()
            .map(|t| Zeroizing::new(t.to_owned()))
    };
    open().ok_or_else(|| {
        VaultError::failed(format!(
            "{at} was sealed on another machine (or this machine's {} changed); {}",
            sealed["source"].as_str().unwrap_or("identity"),
            slot.reseal
        ))
    })
}

/// Everything in and out is plain ASCII, because PowerShell reads and writes in the console's own
/// character set. Earlier releases sent letters outside ASCII as they were, so those got sealed as
/// the console misread them, and came back right only through a console with the same character
/// set. `Mend` undoes that where one of this machine's character sets explains it. It leaves what
/// a UTF-8 console reads alone: an earlier release came back right there with what it had sealed
/// there. A secret sealed as it was given is marked by a line break in its base64, which every
/// release's reader skips, and is never mended.
///
/// `ouro` has the same script in `src/repertoire/local-secret-store.ts`, and a test there compares
/// them.
const DPAPI_SCRIPT: &str = r#"
$ErrorActionPreference = "Stop"
$payload = [Console]::In.ReadToEnd() | ConvertFrom-Json
Add-Type -AssemblyName System.Security
$user = [Security.Cryptography.DataProtectionScope]::CurrentUser
$utf8 = New-Object Text.UTF8Encoding $false, $true
function Mend($bytes) {
  $text = $utf8.GetString($bytes)
  if ($text -notmatch '[^\x00-\x7f]') { return $bytes }
  $pages = @([Console]::OutputEncoding.CodePage, [Console]::InputEncoding.CodePage)
  if ($pages[0] -eq 65001 -and $pages[1] -eq 65001) { return $bytes }
  try {
    $system = Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Nls\CodePage'
    $pages += [int]$system.OEMCP, [int]$system.ACP
  } catch {}
  foreach ($page in $pages) {
    if ($page -eq 65001) { continue }
    try {
      $set = [Text.Encoding]::GetEncoding($page)
      $given = $set.GetBytes($text)
      if (-not [string]::Equals($set.GetString($given), $text)) { continue }
      [void]$utf8.GetString($given)
      return $given
    } catch {}
  }
  return $bytes
}
if ($payload.mode -eq "protect") {
  $secret = [string]$payload.secret
  $sealed = [Convert]::ToBase64String([Security.Cryptography.ProtectedData]::Protect($utf8.GetBytes($secret), $null, $user))
  if ($secret -match '[^\x00-\x7f]') { $sealed = $sealed.Insert(64, "`n") }
  [Console]::Out.Write($sealed)
} else {
  $sealed = ([string]$payload.ciphertext).Trim()
  $bytes = [Security.Cryptography.ProtectedData]::Unprotect([Convert]::FromBase64String($sealed), $null, $user)
  if ($sealed -notmatch '\s') { $bytes = [byte[]](Mend $bytes) }
  [Console]::Out.Write([Convert]::ToBase64String($bytes))
}
"#;

/// Windows' own protection for this user, through PowerShell.
fn dpapi(mode: &str, name: &str, value: &str, wait: Duration) -> Result<Secret, VaultError> {
    let said = dpapi_script(DPAPI_SCRIPT, mode, name, value, wait)?;
    if mode == "protect" {
        return Ok(said);
    }
    let opened = STANDARD
        .decode(said.as_bytes())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(Zeroizing::new)
        .ok_or_else(|| VaultError::failed("Windows DPAPI unprotect gave no readable answer"))?;
    Ok(Zeroizing::new(opened.trim().to_owned()))
}

/// `value` as JSON in ASCII alone.
fn ascii_json(value: &Value) -> Secret {
    use std::fmt::Write;
    let text = Zeroizing::new(value.to_string());
    // With room for every letter escaped, so no part of it is left behind as it grows.
    let mut ascii = Zeroizing::new(String::with_capacity(text.len() * 3));
    for c in text.chars() {
        if c.is_ascii() {
            ascii.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(ascii, "\\u{unit:04x}");
            }
        }
    }
    ascii
}

fn dpapi_script(
    script: &str,
    mode: &str,
    name: &str,
    value: &str,
    wait: Duration,
) -> Result<Secret, VaultError> {
    // By its own path and from its own folder, so nothing in the working folder or on PATH can
    // stand in for it. It keeps this process's environment: without it, it never finished in CI.
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let folder = Path::new(&system).join(r"System32\WindowsPowerShell\v1.0");
    let mut c = Command::new(folder.join("powershell.exe"));
    c.current_dir(&folder);
    c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy"]);
    c.args(["Bypass", "-Command", script]);
    let ask = ascii_json(&json!({"mode": mode, name: value}));
    let ran = run(c, Some(&ask), wait);
    if ran.status == Some(0) && !ran.said.is_empty() {
        return Ok(ran.said);
    }
    let why = match ran.status {
        Some(code) => format!("PowerShell ended with {code}"),
        None => ran.detail,
    };
    Err(VaultError::failed(format!(
        "Windows DPAPI {mode} failed: {why}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn slot() -> Slot {
        Slot {
            service: "ouro.vault".into(),
            account: "https://v.example:a@b.c".into(),
            id: "https://v.example:a@b.c".into(),
            noun: "vault unlock secret",
            label: "label".into(),
            reseal: "save it again",
        }
    }

    #[test]
    fn a_refused_keychain_is_never_an_empty_one() {
        let mac = StoreKind::MacosKeychain;
        let none = "The specified item could not be found in the keychain.";
        assert!(absent(mac, Some(44), none));
        assert!(!absent(mac, Some(1), "User interaction is not allowed."));
        let refused = format!("Operation not permitted\n{none}");
        assert!(!absent(mac, Some(44), &refused));
        assert!(closed(&refused).is_some_and(|c| c.contains("sandbox")));
        let linux = StoreKind::LinuxSecretService;
        assert!(absent(linux, Some(1), ""));
        assert!(!absent(linux, Some(1), "Cannot autolaunch D-Bus"));
        assert!(!absent(linux, None, ""));
    }

    #[test]
    fn security_reads_a_quoted_word_back_whole() {
        assert_eq!(*quoted(r#"a "b\c"#).unwrap(), r#""a \"b\\c""#);
        assert!(quoted("two\nlines").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vault_saves_require_a_confirmed_default_keychain() {
        use crate::stand_in::security::Security;

        for mode in [
            "uninstalled",
            "non-executable",
            "missing",
            "missing-file",
            "refused",
            "empty",
            "malformed",
            "valid",
        ] {
            Security::case(mode, |fake| {
                let result = write_macos(|| fake.command(), &slot(), "synthetic");
                match mode {
                    "uninstalled" | "non-executable" => fake.assert_reaped(&[]),
                    "valid" => {
                        fake.assert_reaped(&["probe", "add"]);
                        result.unwrap();
                        return;
                    }
                    _ => fake.assert_reaped(&["probe"]),
                }
                let why = result.unwrap_err().to_string();
                if mode == "missing-file" {
                    assert!(why.contains("default keychain file is missing"), "{why}");
                    assert!(why.contains("Keychain Access"), "{why}");
                }
                assert_eq!(
                    why.contains("no default keychain"),
                    mode == "missing",
                    "{why}"
                );
                assert!(why.contains("vault unlock secret"), "{why}");
                assert!(!why.contains("synthetic"));
                if mode == "refused" {
                    assert!(why.contains("User interaction is not allowed"), "{why}");
                }
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let store = LocalStore {
            kind: StoreKind::PlaintextFile,
            home: home.path().to_owned(),
        };
        assert_eq!(store.read(&slot()).unwrap(), None);
        store.write(&slot(), "s3cret").unwrap();
        assert_eq!(store.read(&slot()).unwrap().unwrap().as_str(), "s3cret");
        let file = store.file(&slot());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let said = store.read(&slot()).unwrap_err().to_string();
        assert!(said.contains("chmod 600"), "{said}");
        assert!(!said.contains("s3cret"), "{said}");
    }

    /// Uses this machine's real identity; a container may have none.
    #[cfg(unix)]
    #[test]
    fn a_sealed_file_opens_here_and_only_for_its_own_slot() {
        let home = tempfile::tempdir().unwrap();
        let store = LocalStore {
            kind: StoreKind::SealedFile,
            home: home.path().to_owned(),
        };
        if let Err(e) = store.write(&slot(), "s3cret") {
            assert!(e.to_string().contains("identity"), "{e}");
            return;
        }
        assert_eq!(store.read(&slot()).unwrap().unwrap().as_str(), "s3cret");
        let other = Slot {
            id: "https://v.example:other@b.c".into(),
            ..slot()
        };
        std::fs::copy(store.file(&slot()), store.file(&other)).unwrap();
        let said = store.read(&other).unwrap_err().to_string();
        assert!(said.contains("another machine"), "{said}");
    }

    #[test]
    fn a_windows_credential_that_isnt_kept_is_none_and_a_damaged_one_is_said() {
        let home = tempfile::tempdir().unwrap();
        let kept = WindowsCredentials {
            folder: home.path().join("credentials"),
        };
        assert_eq!(kept.get("agent", "providers/x", None).unwrap(), None);
        kept.delete("agent", "providers/x").unwrap();
        write_private(&kept.file("agent", "providers/x"), "bm90IHNlYWxlZA==").unwrap();
        let said = kept.get("agent", "providers/x", None).unwrap_err();
        assert!(said.to_string().contains("save the credential again"));
        assert_eq!(kept.get("agent", "providers/y", None).unwrap(), None);
        assert_eq!(kept.get("other", "providers/x", None).unwrap(), None);
        kept.delete("agent", "providers/x").unwrap();
        assert_eq!(kept.get("agent", "providers/x", None).unwrap(), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_credential_is_kept_sealed_and_comes_back() {
        let home = tempfile::tempdir().unwrap();
        let kept = WindowsCredentials {
            folder: home.path().join("credentials"),
        };
        for secret in ["sk-first", r#"{"githubToken":"sk-é \"two\""}"#] {
            kept.set("agent", "providers/x", secret).unwrap();
            let file = std::fs::read_to_string(kept.file("agent", "providers/x")).unwrap();
            assert!(!file.contains("sk-"));
            let back = kept.get("agent", "providers/x", None).unwrap().unwrap();
            assert_eq!(back.as_str(), secret);
        }
        let now = Some(Instant::now());
        assert!(kept.get("agent", "providers/x", now).is_err());
    }

    #[test]
    fn what_powershell_is_asked_is_ascii() {
        let asked = ascii_json(&json!({"secret": "é£😀 \"two\"\n"}));
        assert_eq!(*asked, r#"{"secret":"\u00e9\u00a3\ud83d\ude00 \"two\"\n"}"#);
        let read: Value = serde_json::from_str(&asked).unwrap();
        assert_eq!(read["secret"], "é£😀 \"two\"\n");
    }

    /// The script of releases before letters outside ASCII were kept, which a machine may be put
    /// back to and whose files stay.
    #[cfg(windows)]
    const EARLIER_SCRIPT: &str = r#"
$payload = [Console]::In.ReadToEnd() | ConvertFrom-Json
Add-Type -AssemblyName System.Security
$user = [Security.Cryptography.DataProtectionScope]::CurrentUser
if ($payload.mode -eq "protect") {
  $bytes = [Text.Encoding]::UTF8.GetBytes([string]$payload.secret)
  [Console]::Out.Write([Convert]::ToBase64String([Security.Cryptography.ProtectedData]::Protect($bytes, $null, $user)))
} else {
  $bytes = [Convert]::FromBase64String([string]$payload.ciphertext)
  [Console]::Out.Write([Text.Encoding]::UTF8.GetString([Security.Cryptography.ProtectedData]::Unprotect($bytes, $null, $user)))
}
"#;

    /// `script` in a console that reads in one character set and writes in another.
    #[cfg(windows)]
    fn in_console(reads: u32, writes: u32, script: &str) -> String {
        format!(
            "[Console]::InputEncoding = [Text.Encoding]::GetEncoding({reads})
[Console]::OutputEncoding = [Text.Encoding]::GetEncoding({writes})
if ([Console]::InputEncoding.CodePage -ne {reads} -or [Console]::OutputEncoding.CodePage -ne {writes}) {{ throw 'the console kept its own' }}
{script}"
        )
    }

    /// What an earlier release sealed `secret` as, in a console that reads in `reads`.
    #[cfg(windows)]
    fn earlier_protect(reads: u32, secret: &str) -> Secret {
        let system = std::env::var_os("SystemRoot").unwrap();
        let folder = Path::new(&system).join(r"System32\WindowsPowerShell\v1.0");
        let mut c = Command::new(folder.join("powershell.exe"));
        c.args(["-NoProfile", "-NonInteractive", "-Command"]);
        c.arg(in_console(reads, 65001, EARLIER_SCRIPT));
        let ask = json!({"mode": "protect", "secret": secret}).to_string();
        let ran = run(c, Some(&ask), POWERSHELL_WAIT);
        assert_eq!(ran.status, Some(0), "{}", ran.detail);
        ran.said
    }

    #[cfg(windows)]
    #[test]
    fn any_letters_come_back_whatever_character_set_the_console_uses() {
        let ask = |script: &str, mode, name, value: &str| {
            dpapi_script(script, mode, name, value, POWERSHELL_WAIT).unwrap()
        };
        let whole = |said: Secret| String::from_utf8(STANDARD.decode(said.as_bytes()).unwrap());
        // The last one is what a misread `é` looks like, saved on purpose.
        for secret in ["sk-é \"two\"", "£ñÁÍ😀", "Ã©"] {
            for (reads, writes) in [(437, 437), (1252, 1252), (65001, 65001), (437, 65001)] {
                let script = in_console(reads, writes, DPAPI_SCRIPT);
                let sealed = ask(&script, "protect", "secret", secret);
                let opened = whole(ask(&script, "unprotect", "ciphertext", &sealed)).unwrap();
                assert_eq!(opened, secret, "{reads} {writes}");
                // An earlier release opens it too, and answers right in a UTF-8 console.
                let earlier = in_console(65001, 65001, EARLIER_SCRIPT);
                assert_eq!(*ask(&earlier, "unprotect", "ciphertext", &sealed), secret);
            }
        }
        let plain = ask(DPAPI_SCRIPT, "protect", "secret", "s3cret");
        assert!(!plain.contains('\n'));
    }

    #[cfg(windows)]
    #[test]
    fn a_secret_an_earlier_release_misread_is_mended() {
        let read = |sealed: &str, reads, writes| {
            let script = in_console(reads, writes, DPAPI_SCRIPT);
            let said = dpapi_script(&script, "unprotect", "ciphertext", sealed, POWERSHELL_WAIT);
            String::from_utf8(STANDARD.decode(said.unwrap().as_bytes()).unwrap()).unwrap()
        };
        for secret in ["sk-é \"two\"", "£ñÁÍ😀"] {
            // The character set it was saved in, and what the console reads and writes in now.
            for (saved, reads, writes) in [
                (437, 437, 437),
                (437, 437, 65001),
                (1252, 1252, 1252),
                (1252, 437, 437),
                (65001, 437, 437),
                (65001, 65001, 65001),
            ] {
                let sealed = earlier_protect(saved, secret);
                let back = read(&sealed, reads, writes);
                assert_eq!(back, secret, "{saved} {reads} {writes}");
            }
        }
        // Saved right, though it also reads as something misread.
        for secret in ["CAFÉ£5", "Ã©"] {
            let sealed = earlier_protect(65001, secret);
            assert_eq!(read(&sealed, 65001, 65001), secret);
        }
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_opens_what_it_protected() {
        let sealed = dpapi("protect", "secret", "s3cret", POWERSHELL_WAIT).unwrap();
        assert!(!sealed.contains("s3cret"));
        let opened = dpapi("unprotect", "ciphertext", &sealed, POWERSHELL_WAIT).unwrap();
        assert_eq!(opened.as_str(), "s3cret");
    }
}
