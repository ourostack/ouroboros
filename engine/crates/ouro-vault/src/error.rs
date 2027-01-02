use std::fmt;

/// Why the vault could not be used. The words are safe to show: they never hold a secret, and
/// never what the server wrote, which could repeat what was sent to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultError {
    pub kind: VaultErrorKind,
    said: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultErrorKind {
    /// This machine has no saved unlock for the vault.
    Locked,
    /// The server refused the saved unlock.
    WrongSecret,
    /// It may work in a moment: the network, or a busy server.
    Passing,
    /// The account uses something this client can't do.
    Unsupported,
    /// The agent's vault doesn't name its Bitwarden account.
    NotSetUp,
    Failed,
}

impl VaultError {
    pub(crate) fn new(kind: VaultErrorKind, said: impl Into<String>) -> Self {
        Self {
            kind,
            said: said.into(),
        }
    }

    /// For a reason of the caller's own, which must hold no secret.
    pub fn failed(said: impl Into<String>) -> Self {
        Self::new(VaultErrorKind::Failed, said)
    }

    pub(crate) fn unsupported(what: impl fmt::Display) -> Self {
        Self::new(
            VaultErrorKind::Unsupported,
            format!("ouro-v2 can't open this vault: it uses {what}"),
        )
    }

    /// `<what> failed: HTTP <status>`; a busy server's is worth another try.
    pub(crate) fn status(what: &str, status: u16) -> Self {
        let kind = match status {
            429 | 502..=504 => VaultErrorKind::Passing,
            _ => VaultErrorKind::Failed,
        };
        Self::new(kind, format!("{what} failed: HTTP {status}"))
    }
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.said)
    }
}

impl std::error::Error for VaultError {}

impl From<VaultError> for String {
    fn from(e: VaultError) -> Self {
        e.said
    }
}
