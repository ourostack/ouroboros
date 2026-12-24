//! The copy of an agent's A2A key in its own vault, so a machine that lost the key gets it back
//! without anyone and the agent keeps the DID its peers know.
//!
//! The vault is opened with this machine's saved unlock. It keeps one item per DID, so saving a
//! key never replaces another, and a key read back is used only when it makes the DID that was
//! asked for.

use crate::crypto::A2AIdentity;
use crate::keystore::{A2AKeyStore, KeyStoreError, OpenedIdentity, open_known_identity};
use ouro_vault::AgentVault;
use std::path::Path;
use std::time::Duration;
use zeroize::Zeroizing;

/// 30 s, as the daemon's vault reads: a first vault sync takes seconds (Ari's agents, 2026-12-23).
const WAIT: Duration = Duration::from_secs(30);

/// Where the vault keeps an agent's A2A keys.
#[derive(Debug, Clone)]
pub struct KeyVault(AgentVault);

impl From<AgentVault> for KeyVault {
    fn from(vault: AgentVault) -> Self {
        Self(vault)
    }
}

impl KeyVault {
    /// The vault of the agent in `bundle`, or `None` for an agent without one.
    pub fn of(bundle: &Path) -> Option<Self> {
        AgentVault::of(bundle).map(Self)
    }

    /// The key that makes `did`, or `None` when the vault has none.
    pub fn read(&self, did: &str) -> Result<Option<Zeroizing<[u8; 32]>>, String> {
        let asked = did.to_owned();
        let Some(kept) = self.0.within(WAIT, move |v| v.a2a_seed(&asked))? else {
            return Ok(None);
        };
        let mut seed = Zeroizing::new([0; 32]);
        if kept.len() == seed.len() {
            seed.copy_from_slice(&kept);
            if A2AIdentity::from_seed(seed.clone()).did == did {
                return Ok(Some(seed));
            }
        }
        Err(format!(
            "the vault's copy is not the key for {did}, so it was not used"
        ))
    }

    /// Puts `identity_id`'s key in the vault, unless the vault already has it.
    pub fn save(&self, store: &dyn A2AKeyStore, identity_id: &str) -> Result<(), String> {
        let seed = store
            .load_seed(identity_id)
            .map_err(|e| e.to_string())?
            .ok_or("the key is no longer in its store")?;
        let did = A2AIdentity::from_seed(seed.clone()).did;
        Ok(self.0.within(WAIT, move |v| v.save_a2a_seed(&did, &seed))?)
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
