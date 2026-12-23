//! The copy of an agent's A2A key in its own vault, so a machine that lost the key gets it back
//! without anyone and the agent keeps the DID its peers know.
//!
//! The vault is opened by the installed `ouro` (`ouro vault a2a-key`), with this machine's saved
//! unlock. It keeps one item per DID, so saving a key never replaces another, and a key read back
//! is used only when it makes the DID that was asked for.

use crate::keystore::{
    A2AKeyStore, KeyStoreError, OpenedIdentity, key_file_text, open_known_identity, seed_for_did,
};
use ouro_core::ouro_cli::{output_by, output_fed_until, refusal, said_code, vault_cli};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// 30 s, as the daemon's vault reads: a first vault sync takes seconds (Ari's agents, 2026-12-23).
const WAIT: Duration = Duration::from_secs(30);
const ASKED: &str = "`ouro vault a2a-key`";

/// An agent's vault, reached through `ouro`.
#[derive(Debug, Clone)]
pub struct KeyVault {
    ouro: PathBuf,
    agent: String,
}

impl KeyVault {
    /// The vault of the agent in `bundle`, or `None` for an agent without one. Not on Windows yet:
    /// the key is saved through `/dev/stdin`, which Windows lacks.
    pub fn of(bundle: &Path) -> Option<Self> {
        if cfg!(windows) {
            return None;
        }
        let (ouro, agent) = vault_cli(bundle)?;
        Some(Self { ouro, agent })
    }

    /// [`KeyVault::of`] with the `ouro` to run, for tests.
    pub fn through(ouro: impl Into<PathBuf>, agent: impl Into<String>) -> Self {
        Self {
            ouro: ouro.into(),
            agent: agent.into(),
        }
    }

    fn command(&self, rest: [&str; 2]) -> Command {
        let mut cmd = Command::new(&self.ouro);
        cmd.args(["vault", "a2a-key", "--agent", &self.agent])
            .args(rest);
        cmd
    }

    /// The key that makes `did`, or `None` when the vault has none.
    pub fn read(&self, did: &str) -> Result<Option<Zeroizing<[u8; 32]>>, String> {
        let out = output_by(
            &mut self.command(["--did", did]),
            Some(Instant::now() + WAIT),
        )
        .map_err(|e| format!("{ASKED} did not complete ({})", e.kind()))?;
        let bytes = Zeroizing::new(out.stdout);
        if out.status.success() {
            return seed_for_did(&bytes, did).map(Some).ok_or_else(|| {
                format!("the vault's copy is not the key for {did}, so it was not used")
            });
        }
        if said_code(&out.stderr).as_deref() == Some("a2a-key-missing") {
            return Ok(None);
        }
        Err(refusal(&out.stderr, ASKED, "read this agent's vault"))
    }

    /// Puts `identity_id`'s key in the vault, unless the vault already has it.
    pub fn save(&self, store: &dyn A2AKeyStore, identity_id: &str) -> Result<(), String> {
        let seed = store
            .load_seed(identity_id)
            .map_err(|e| e.to_string())?
            .ok_or("the key is no longer in its store")?;
        let text = key_file_text(&seed).map_err(|e| e.to_string())?;
        let until = Instant::now() + WAIT;
        let out = output_fed_until(
            &mut self.command(["--save-from", "/dev/stdin"]),
            Some(text),
            &|| Instant::now() >= until,
        )
        .map_err(|e| format!("{ASKED} did not complete ({})", e.kind()))?;
        if out.status.success() {
            return Ok(());
        }
        Err(refusal(&out.stderr, ASKED, "save the key to the vault"))
    }
}

/// [`open_known_identity`], getting a lost key back from the agent's vault first. When the vault
/// can't give it, the error says so after naming the key, and nothing was changed.
pub fn open_or_restore(
    store: &dyn A2AKeyStore,
    identity_id: &str,
    legacy_key_file: Option<&Path>,
    published_did: Option<&str>,
    vault: Option<&KeyVault>,
) -> Result<OpenedIdentity, KeyStoreError> {
    let open = || open_known_identity(store, identity_id, legacy_key_file, published_did);
    let lost = match open() {
        Err(lost @ (KeyStoreError::KnownKeyMissing { .. } | KeyStoreError::KeptKeyLost { .. })) => {
            lost
        }
        opened => return opened,
    };
    let (Some(vault), Some(did)) = (vault, published_did) else {
        return Err(lost);
    };
    let why = match vault.read(did) {
        Ok(Some(seed)) => {
            match store.put_back(identity_id, &seed) {
                // Another process may have put it back first.
                Ok(()) | Err(KeyStoreError::AlreadyStored { .. }) => {}
                Err(e) => return Err(e),
            }
            let mut opened = open()?;
            opened.notices.push(format!(
                "the key for {did} was missing here and came back from the agent's vault"
            ));
            return Ok(opened);
        }
        Ok(None) => "the vault has no copy of it".to_owned(),
        Err(why) => why,
    };
    Err(KeyStoreError::NotInVault {
        lost: Box::new(lost),
        why,
    })
}
