//! What a person looking after an agent's own vault can see of it: whether this machine has its
//! unlock, and which items it holds.

use crate::AgentVault;
use crate::client::Items;
use crate::error::{VaultError, VaultErrorKind};
use crate::items::item_in;
use crate::local::{Secret, StoreKind};

/// Whether this machine can open the vault. Nothing is asked of the server.
#[derive(Debug, Clone)]
pub enum UnlockHere {
    /// An unlock is saved in this store.
    Saved(StoreKind),
    /// None is saved; a new one would go in this store.
    Missing(StoreKind),
    /// The stores couldn't be asked, or this machine has none that fits.
    Unknown(VaultError),
}

/// One item of the agent's own vault.
pub struct KeptItem {
    pub name: String,
    pub username: Option<String>,
    pub has_notes: bool,
    /// `None` for an item that isn't a login, or has no password.
    pub password: Option<Secret>,
}

/// Every item of the agent's own vault, as one read found them.
pub struct Contents {
    pub items: Vec<KeptItem>,
    unreadable: usize,
}

impl Contents {
    /// The item called `name`, or `None` when the vault has none.
    pub fn find(&self, name: &str) -> Result<Option<&KeptItem>, VaultError> {
        let found = self.items.iter().find(|item| item.name == name);
        match found {
            None if self.unreadable > 0 => Err(unknown_item(self.unreadable, name)),
            found => Ok(found),
        }
    }

    /// How many items couldn't be decrypted, so a list of the rest isn't the whole vault.
    pub fn unreadable(&self) -> usize {
        self.unreadable
    }
}

/// Said instead of "none", which could make a caller write a second one with a new key in it.
pub(crate) fn unknown_item(unreadable: usize, name: &str) -> VaultError {
    VaultError::failed(format!(
        "{unreadable} items in the vault can't be decrypted, so whether it has {name} is unknown"
    ))
}

impl From<Items> for Contents {
    fn from(items: Items) -> Self {
        let kept = items.all.into_iter().map(|item| {
            let login = item.login.unwrap_or_default();
            KeptItem {
                name: item.name,
                username: login.username,
                has_notes: item.notes.is_some(),
                password: login.password,
            }
        });
        Self {
            items: kept.collect(),
            unreadable: items.unreadable,
        }
    }
}

impl AgentVault {
    pub fn email(&self) -> &str {
        &self.at.email
    }

    pub fn server(&self) -> &str {
        &self.at.server
    }

    /// Looks for the unlock in `kind` alone, or with `None` where this machine would keep it,
    /// whatever `OURO_VAULT_UNLOCK_STORE` says.
    pub fn with_store(mut self, kind: Option<StoreKind>) -> Self {
        self.unlocks = self.unlocks.choosing(kind);
        self
    }

    pub fn unlock_here(&self) -> UnlockHere {
        match self.unlocks.saved_in(&self.at) {
            Ok(kind) => UnlockHere::Saved(kind),
            Err(e) if e.kind == VaultErrorKind::Locked => match self.unlocks.place(&self.at) {
                Ok(kind) => UnlockHere::Missing(kind),
                Err(e) => UnlockHere::Unknown(e),
            },
            Err(e) => UnlockHere::Unknown(e),
        }
    }

    /// Every item the vault has now.
    pub fn contents(&self) -> Result<Contents, VaultError> {
        self.read().map(Contents::from)
    }

    /// Saves the login item `name`, and reads it back. `change` is given the password the item has
    /// now, and gives the one to save in its place; when it errs, nothing is written. The server
    /// refuses the save if the item changed after that look.
    pub fn change_item(
        &self,
        name: &str,
        username: &str,
        notes: &str,
        change: impl FnOnce(Option<&str>) -> Result<Secret, VaultError>,
    ) -> Result<(), VaultError> {
        let password = |items: &Items| {
            let held = item_in(items, name)?;
            change(held.as_ref().map(|item| item.password.as_str()))
        };
        self.write_with(name, username, password, notes, &|_| true)
    }
}
