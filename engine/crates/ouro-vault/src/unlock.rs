//! What opens an agent's vault on this machine: where the vault is, the unlock a person saved here,
//! and the login this machine's processes share so each doesn't spend one of its own.

use crate::client::Client;
use crate::crypto::sha256_hex;
use crate::error::{VaultError, VaultErrorKind};
use crate::local::{
    LocalStore, Secret, Slot, StoreKind, can_seal, secret_service_answers, write_private,
};
use std::path::{Path, PathBuf};

const DEFAULT_SERVER: &str = "https://vault.ouro.bot";
/// Names the default server had before; an old unlock may be saved under one.
const OLD_SERVERS: [&str; 2] = [
    "https://vault.ouroboros.bot",
    "https://ouro-vault.gentleflower-74452a1e.eastus2.azurecontainerapps.io",
];

/// Where one agent's vault is, and whose it is.
#[derive(Debug, Clone)]
pub struct Address {
    pub agent: String,
    pub server: String,
    pub email: String,
    /// Every way `server` may have been written when the unlock was saved, today's first.
    names: Vec<String>,
}

impl Address {
    /// Where an agent's vault is when nobody chose another place.
    pub fn usual(agent: &str) -> Self {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c);
        let name = agent.to_lowercase();
        let words: Vec<_> = name
            .split(|c| !plain(c))
            .filter(|word| !word.is_empty())
            .collect();
        let name = words.join("-");
        let name = match name.trim_matches('-') {
            "" => "agent",
            name => name,
        };
        Self::new(agent, None, &format!("{name}@ouro.bot"))
    }

    pub fn new(agent: &str, server: Option<&str>, email: &str) -> Self {
        let raw = server.unwrap_or(DEFAULT_SERVER).trim();
        let bare = raw.trim_end_matches('/');
        let server = if bare.is_empty() || OLD_SERVERS.contains(&bare) {
            DEFAULT_SERVER
        } else {
            bare
        };
        let mut names = vec![server.to_owned()];
        let old = OLD_SERVERS.iter().filter(|_| server == DEFAULT_SERVER);
        for name in [bare, raw].iter().chain(old) {
            if !name.is_empty() && !names.iter().any(|n| n == name) {
                names.push((*name).to_owned());
            }
        }
        Self {
            agent: agent.into(),
            server: server.into(),
            email: email.into(),
            names,
        }
    }

    /// `ouro`'s folder for this vault under `~/.ouro-cli/bitwarden`.
    fn folder(&self, home: &Path) -> PathBuf {
        let digest = sha256_hex(&format!("{}:{}:{}", self.agent, self.server, self.email));
        home.join(".ouro-cli/bitwarden").join(&digest[..24])
    }

    fn slot(&self, server: &str) -> Slot {
        let account = format!("{server}:{}", self.email);
        Slot {
            service: "ouro.vault".into(),
            id: account.clone(),
            account,
            noun: "vault unlock secret",
            label: format!("Ouro credential vault {} at {server}", self.email),
            reseal: "save the unlock secret again here with `ouro vault unlock`",
        }
    }
}

/// The shared login of one account; `how` is `password` or `api-key`.
pub fn login_slot(server: &str, email: &str, how: &str) -> Slot {
    let account = format!("{server}:{email}:{how}");
    Slot {
        service: "ouro.vault.login".into(),
        id: format!("ouro.vault.login:{account}"),
        account,
        noun: "vault login",
        label: format!("Ouro vault login {email} at {server}"),
        reseal: "the next login replaces it",
    }
}

/// How this machine keeps unlocks: a person's choice, or what fits the machine.
#[derive(Debug, Clone)]
pub struct Unlocks {
    pub home: PathBuf,
    /// `None` picks for the machine, and also reads the files a person may have chosen before.
    pub kind: Option<StoreKind>,
    /// What `OURO_VAULT_UNLOCK_STORE` says when it names no store.
    unknown: Option<String>,
}

struct Saved {
    secret: Secret,
    store: LocalStore,
    /// The server name it was saved under.
    under: String,
}

impl Unlocks {
    /// As `ouro` keeps them here: `OURO_VAULT_UNLOCK_STORE`, or what fits the machine.
    pub fn of_this_machine(home: PathBuf) -> Self {
        let mut unknown = None;
        let chosen = std::env::var("OURO_VAULT_UNLOCK_STORE").unwrap_or_default();
        let chosen = chosen.trim();
        let kind = StoreKind::named(chosen);
        if kind.is_none() && !matches!(chosen, "" | "auto") {
            unknown = Some(chosen.into());
        }
        Self {
            home,
            kind,
            unknown,
        }
    }

    /// Unlocks kept in one store under `home`.
    pub fn in_one_store(home: PathBuf, kind: StoreKind) -> Self {
        Self {
            home,
            kind: Some(kind),
            unknown: None,
        }
    }

    /// The same home, with the store a person names for one command, or the machine's own choice.
    pub(crate) fn choosing(self, kind: Option<StoreKind>) -> Self {
        Self {
            kind,
            unknown: None,
            ..self
        }
    }

    /// The store that holds the vault's unlock.
    pub(crate) fn saved_in(&self, at: &Address) -> Result<StoreKind, VaultError> {
        self.saved(at).map(|saved| saved.store.kind)
    }

    /// The store a new unlock goes in, as `ouro` picks it.
    pub(crate) fn place(&self, at: &Address) -> Result<StoreKind, VaultError> {
        self.known()?;
        if let Some(kind) = self.kind {
            return kind.here();
        }
        if cfg!(target_os = "macos") {
            return Ok(StoreKind::MacosKeychain);
        }
        if cfg!(windows) {
            return Ok(StoreKind::WindowsDpapi);
        }
        if secret_service_answers(&at.slot(&at.server)) {
            return Ok(StoreKind::LinuxSecretService);
        }
        if can_seal() {
            return Ok(StoreKind::SealedFile);
        }
        Err(VaultError::failed(
            "this machine has nowhere safe to keep an unlock: no Secret Service answers, and it has no readable /etc/machine-id to seal a file to. On a machine you trust, `--store plaintext-file` keeps it in a file only this user can read",
        ))
    }

    fn known(&self) -> Result<(), VaultError> {
        match &self.unknown {
            Some(name) => Err(VaultError::failed(format!(
                "OURO_VAULT_UNLOCK_STORE names no store ouro-v2 knows: {name}"
            ))),
            None => Ok(()),
        }
    }

    /// Saves the vault's unlock on this machine, where `ouro` would.
    #[cfg(feature = "stand-in")]
    pub fn save(&self, at: &Address, secret: &str) -> Result<(), VaultError> {
        self.store(self.kind.unwrap_or(StoreKind::PlaintextFile))
            .write(&at.slot(&at.server), secret)
    }

    /// Where to leave logins for this machine's other processes: beside the unlock.
    pub(crate) fn for_logins(&self, at: &Address) -> Option<LocalStore> {
        self.saved(at).ok().map(|saved| saved.store)
    }

    /// Where a second copy of an unlock in `store` goes: macOS can set a login keychain aside at a
    /// restart, and everything else the agent lost with it is in the vault. A store a person chose
    /// stays the only one.
    fn beside(&self, store: &LocalStore) -> Option<LocalStore> {
        let keychain = store.kind == StoreKind::MacosKeychain;
        (self.kind.is_none() && keychain).then(|| self.store(StoreKind::SealedFile))
    }

    fn store(&self, kind: StoreKind) -> LocalStore {
        LocalStore {
            kind,
            home: self.home.clone(),
        }
    }

    fn in_store(&self, kind: StoreKind, at: &Address) -> Result<Option<Saved>, VaultError> {
        let store = self.store(kind);
        for under in &at.names {
            if let Some(secret) = store.read(&at.slot(under))? {
                let under = under.clone();
                return Ok(Some(Saved {
                    secret,
                    store,
                    under,
                }));
            }
        }
        Ok(None)
    }

    fn saved(&self, at: &Address) -> Result<Saved, VaultError> {
        self.known()?;
        // On Linux a sealed copy is there only until another store takes the unlock, so it is the
        // newest. macOS keeps one beside its keychain for good.
        if self.kind.is_none()
            && !cfg!(any(target_os = "macos", windows))
            && let Some(saved) = self.in_store(StoreKind::SealedFile, at)?
        {
            return Ok(saved);
        }
        let machines = if cfg!(target_os = "macos") {
            StoreKind::MacosKeychain
        } else if cfg!(windows) {
            StoreKind::WindowsDpapi
        } else {
            StoreKind::LinuxSecretService
        };
        let first = self.in_store(self.kind.unwrap_or(machines), at);
        if let Ok(Some(saved)) = first {
            return Ok(saved);
        }
        let others: &[_] = match self.kind {
            Some(_) => &[],
            None if cfg!(windows) => &[StoreKind::PlaintextFile],
            None => &[StoreKind::SealedFile, StoreKind::PlaintextFile],
        };
        for kind in others {
            if let Some(saved) = self.in_store(*kind, at)? {
                return Ok(saved);
            }
        }
        first?;
        Err(VaultError::new(
            VaultErrorKind::Locked,
            format!(
                "the vault is locked on this machine; a person opens it with `ouro vault unlock --agent {}`",
                ouro_core::ouro_cli::shell_word(&at.agent)
            ),
        ))
    }
}

/// The agent's own vault, opened with what this machine saved. The server is asked only when
/// something is read.
pub(crate) fn open(unlocks: &Unlocks, at: &Address) -> Result<Opened, VaultError> {
    let rejected = at.folder(&unlocks.home).join(".ouro-unlock-rejected");
    let record = std::fs::read_to_string(&rejected).ok();
    if record.is_some_and(|r| serde_json::from_str::<serde_json::Value>(&r).is_ok()) {
        return Err(refused(at));
    }
    let saved = unlocks.saved(at)?;
    let client = Client::shared(at, &saved.secret, Some(saved.store.clone()));
    Ok(Opened {
        client,
        rejected,
        copy: unlocks.beside(&saved.store),
        saved,
        at: at.clone(),
    })
}

/// Said when the server refused the saved unlock, now or before.
fn refused(at: &Address) -> VaultError {
    VaultError::new(
        VaultErrorKind::WrongSecret,
        format!(
            "the vault server refused the unlock secret saved on this machine; a person saves the right one with `ouro vault unlock --agent {}`",
            ouro_core::ouro_cli::shell_word(&at.agent)
        ),
    )
}

pub(crate) struct Opened {
    pub client: std::sync::Arc<std::sync::Mutex<Client>>,
    rejected: PathBuf,
    saved: Saved,
    copy: Option<LocalStore>,
    at: Address,
}

impl Opened {
    /// Keeps what a use of the vault showed about the saved unlock: one the server refused is not
    /// sent again by any process here, and one that worked is saved under the vault's own name, with
    /// a copy that outlives the keychain.
    pub fn settle<T>(&self, result: Result<T, VaultError>) -> Result<T, VaultError> {
        match result {
            Err(e) if e.kind == VaultErrorKind::WrongSecret => {
                let record = serde_json::json!({
                    "reason": e.to_string(),
                    "rejectedAt": jiff::Timestamp::now().to_string(),
                });
                let _ = write_private(&self.rejected, &format!("{record}\n"));
                Err(refused(&self.at))
            }
            Err(e) => Err(e),
            Ok(value) => {
                let _ = std::fs::remove_file(&self.rejected);
                let slot = self.at.slot(&self.at.server);
                let secret = &self.saved.secret;
                if self.saved.under != self.at.server {
                    let _ = self.saved.store.write(&slot, secret);
                }
                // One that can't be written shows in `ouro-v2 doctor`, which looks for the file.
                if let Some(copy) = &self.copy
                    && !matches!(copy.read(&slot), Ok(Some(kept)) if kept == *secret)
                {
                    let _ = copy.write(&slot, secret);
                }
                Ok(value)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn an_old_server_name_still_finds_the_vault_and_its_unlock() {
        let at = Address::new("ada", Some("https://vault.ouroboros.bot/"), "a@b.c");
        assert_eq!(at.server, DEFAULT_SERVER);
        assert_eq!(at.names[0], DEFAULT_SERVER);
        for name in OLD_SERVERS.iter().chain([&"https://vault.ouroboros.bot/"]) {
            assert!(at.names.iter().any(|n| n == name), "{name}");
        }
        let own = Address::new("ada", Some("https://v.example/"), "a@b.c");
        assert_eq!(own.names, ["https://v.example", "https://v.example/"]);
        assert_eq!(Address::new("ada", None, "a@b.c").server, DEFAULT_SERVER);
    }

    #[test]
    fn an_agents_usual_address_is_the_one_ouro_gives() {
        for (agent, email) in [
            ("ada", "ada@ouro.bot"),
            ("Ada Lovelace!", "ada-lovelace@ouro.bot"),
            ("-_x", "_x@ouro.bot"),
            ("\u{1f40d}", "agent@ouro.bot"),
        ] {
            let at = Address::usual(agent);
            assert_eq!((&*at.email, &*at.server), (email, DEFAULT_SERVER));
        }
    }

    /// Runs itself again with a made-up `secret-tool` on PATH, which only a new process can have.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_sealed_unlock_is_read_before_an_older_one_in_the_keyring() {
        let at = Address::new("ada", None, "a@b.c");
        let read = |home: PathBuf| {
            let unlocks = Unlocks {
                home,
                kind: None,
                unknown: None,
            };
            unlocks
                .saved(&at)
                .ok()
                .map(|saved| saved.secret.to_string())
        };
        if let Some(home) = std::env::var_os("OURO_TEST_KEYRING_HOME") {
            let home = PathBuf::from(home);
            assert_eq!(read(home.clone()).as_deref(), Some("newer"));
            let sealed = Unlocks::in_one_store(home.clone(), StoreKind::SealedFile);
            let sealed = sealed.store(StoreKind::SealedFile);
            sealed.remove_file(&at.slot(&at.server)).unwrap();
            assert_eq!(read(home).as_deref(), Some("older"));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("secret-tool");
        // Written by a child, so no other test's child can hold it open for writing.
        let made = std::process::Command::new("sh")
            .args([
                "-c",
                r#"printf '#!/bin/sh\necho older\n' > "$0" && chmod 755 "$0""#,
            ])
            .arg(&tool)
            .status()
            .unwrap();
        assert!(made.success());
        let store = LocalStore {
            kind: StoreKind::SealedFile,
            home: dir.path().into(),
        };
        store.write(&at.slot(&at.server), "newer").unwrap();
        let again = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "unlock::tests::a_sealed_unlock_is_read_before_an_older_one_in_the_keyring",
            ])
            .env("OURO_TEST_KEYRING_HOME", dir.path())
            .env("PATH", dir.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&again.stdout);
        assert!(
            again.status.success() && said.contains("1 passed"),
            "{said}"
        );
    }
}
