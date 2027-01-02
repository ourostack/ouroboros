//! Where A2A signing keys are kept.
//!
//! A 32-byte Ed25519 seed is only ever kept by an [`A2AKeyStore`]: the OS keychain
//! ([`OsKeychainKeyStore`]), process memory ([`MemoryKeyStore`]), a file encrypted to this machine
//! ([`SealedKeyStore`]) or a private plaintext file ([`FileKeyStore`]), the last two only when the
//! operator selects them.
//!
//! - [`choose_store`] applies that rule. It never falls back from a keychain that exists but
//!   fails, because a fresh store would make a new key and change the identity's DID.
//! - [`open_identity`] loads the identity's key, or makes one only when its store has none and
//!   no old key still sits in a plaintext file. It says where the key is ([`KeyCustody`]).
//! - [`move_key_file`] moves a plaintext key file, such as v1's
//!   `~/.ouro-cli/a2a/client-identity.json`, into the store once, checks the store kept it,
//!   and leaves the file holding no key, only a note of where the key went.
//!
//! What this does not do (`#1692`): a macOS Keychain item written through `/usr/bin/security`
//! trusts that tool, so any process running as the same OS user can read it back without a
//! prompt. Keeping a same-user shell away from the key needs a signer under another OS user or
//! a signed helper. [`KeyCustody::readable_by`] says so rather than claim otherwise.

mod file;
mod os;
mod sealed;

pub use file::{
    FileKeyStore, KeyMove, copy_key_file, key_file_did, move_key_file, v1_client_identity_file,
};
pub use os::{KeychainKind, KeychainTool, OsKeychainKeyStore, SystemKeychainTool, ToolOutput};
pub use sealed::{MachineIdReader, SealedKeyStore};

use crate::crypto::A2AIdentity;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

/// The identity `sense-a2a send` and `sense-a2a identity` use when given no name: this
/// machine's client identity, the one v1's CLI kept in `~/.ouro-cli/a2a/client-identity.json`.
pub const DEFAULT_IDENTITY_ID: &str = "default";

/// The keychain service A2A seeds are kept under unless `--keychain-service` names another.
pub const DEFAULT_KEYCHAIN_SERVICE: &str = "bot.ouro.a2a";

/// What to do where there is no OS keychain sense-a2a can use. Plaintext key files rely on Unix
/// file modes, so they are offered only where those exist.
const NO_KEYCHAIN_NEXT_STEP: &str = if cfg!(unix) {
    "Install and start one (on Linux, a Secret Service such as gnome-keyring, and secret-tool from libsecret-tools), or, where there is none, pass --plaintext-key-dir <dir> to keep keys in files only this OS user can read"
} else {
    "sense-a2a cannot keep A2A keys on this platform yet"
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a person types to work on the key `identity_id`. An agent's key can have
/// another name than the agent, which isn't known here; the default key is no agent's.
fn identity_command(identity_id: &str) -> String {
    if identity_id == DEFAULT_IDENTITY_ID {
        format!("sense-a2a identity --identity-id {identity_id}")
    } else {
        format!("ouro a2a identity --agent <agent> --identity-id {identity_id}")
    }
}

/// Every failure to find, keep or move a key. No variant ever carries key material: the
/// messages name stores, paths, exit codes and DIDs (which are public keys), never a seed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyStoreError {
    #[error(
        "sense-a2a does not take a signing key from a file you name (`{0}`, #1692). To move a key file into this machine's key store, run: sense-a2a identity --move-key-file <path>"
    )]
    PlaintextKeyFileForbidden(String),
    #[error("invalid A2A identity seed: {0}")]
    InvalidSeed(String),
    #[error("key storage backend error: {0}")]
    Backend(String),
    #[error("no OS keychain here: {reason}. {}", NO_KEYCHAIN_NEXT_STEP)]
    Unavailable { reason: String },
    #[error("a key for `{identity_id}` is already stored, so it was left as it is")]
    AlreadyStored { identity_id: String },
    #[error("{path} {problem}")]
    KeyFile { path: String, problem: String },
    /// A key this store is known to have kept is gone or won't open here, so a copy of it is the
    /// repair ([`A2AKeyStore::put_back`]).
    #[error("{path} {problem}")]
    KeptKeyLost { path: String, problem: String },
    #[error(
        "{path} holds a different key ({file_did}) from the one {store} already keeps for `{identity_id}` ({stored_did}). Nothing was moved. Keep the key your peers know: to keep the stored one, delete the file; to keep the file's, delete the stored key and move the file again"
    )]
    KeyConflict {
        path: String,
        identity_id: String,
        store: String,
        file_did: String,
        stored_did: String,
    },
    #[error(
        "the key for `{identity_id}` ({did}) is still in a plaintext file, {path}, and {store} has none, so no new key was made (it would change this identity's DID). Move the file's key in first, with the same key-store flags as this command: {} --move-key-file {path}",
        identity_command(.identity_id)
    )]
    UnmovedKeyFile {
        path: String,
        identity_id: String,
        store: String,
        did: String,
    },
    #[error(
        "the key for {did} is missing: {store} has none for `{identity_id}`. No new key was made, because every peer that knows {did} would refuse it. Put the key back with: {0} --move-key-file <a copy of the key, from the agent's vault or from another machine that runs this agent>. If the agent's vault doesn't open here either, give the agent a new key: {0} --replace-lost-key{1}. Its peers follow it to the new DID once the vault opens",
        identity_command(.identity_id),
        if .identity_id == DEFAULT_IDENTITY_ID { " <the agent's bundle>" } else { "" }
    )]
    KnownKeyMissing {
        did: String,
        identity_id: String,
        store: String,
    },
    #[error("{lost}. The agent's vault was asked for it first: {why}")]
    NotInVault {
        lost: Box<KeyStoreError>,
        why: String,
    },
    #[error(
        "this machine has a working OS keychain ({store}), so its keys are kept there and --plaintext-key-dir is refused: drop the flag.{hint}"
    )]
    KeychainPresent { store: String, hint: String },
}

impl KeyStoreError {
    fn key_file(path: &Path, problem: impl Into<String>) -> Self {
        Self::KeyFile {
            path: path.display().to_string(),
            problem: problem.into(),
        }
    }

    fn kept_key_lost(path: &Path, problem: impl Into<String>) -> Self {
        Self::KeptKeyLost {
            path: path.display().to_string(),
            problem: problem.into(),
        }
    }
}

/// Refuses a flag that names a signing key file to read the key from (`#1692`): keys come
/// from a key store, and a key file is only ever moved into one with
/// `sense-a2a identity --move-key-file`.
pub fn reject_plaintext_key_path(path: &Path) -> Result<(), KeyStoreError> {
    Err(KeyStoreError::PlaintextKeyFileForbidden(
        path.to_string_lossy().into_owned(),
    ))
}

/// Where a store keeps one identity's key and who can read it back. Safe to print and log:
/// it never holds the key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyCustody {
    /// `macos-keychain`, `secret-service`, `sealed-file`, `plaintext-file` or `memory`.
    pub store: &'static str,
    /// Where in that store: a keychain service and account, or a file path.
    pub location: String,
    /// True for the `--plaintext-key-dir` fallback, and for a key kept off the keychain that
    /// could not be encrypted.
    pub plaintext: bool,
    /// Who can read the key back, plainly.
    pub readable_by: &'static str,
    /// Why the key is in a plaintext file; set only when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

impl KeyCustody {
    /// `macos-keychain (service bot.ouro.a2a, account default)`.
    pub fn describe(&self) -> String {
        format!("{} ({})", self.store, self.location)
    }
}

/// Custody for 32-byte Ed25519 A2A seeds.
pub trait A2AKeyStore: Send + Sync {
    /// The stored seed, or `None` only when the store affirmatively holds none for
    /// `identity_id`. A failure to look is an error, never `None`: a caller that took a
    /// failure for "none" would make a new key and change the identity's DID.
    fn load_seed(&self, identity_id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError>;
    /// Keeps a seed for an identity that has none. Never replaces a seed: when one is already
    /// stored it returns [`KeyStoreError::AlreadyStored`] and leaves it as it is.
    fn store_seed(&self, identity_id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError>;
    /// Puts back a copy of a key this store lost. Like [`A2AKeyStore::store_seed`] it never
    /// replaces a key that still opens, or one known to be a different key.
    fn put_back(&self, identity_id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        self.store_seed(identity_id, seed)
    }
    /// Removes the identity's seed; removing one that is not there is not an error.
    fn delete_seed(&self, identity_id: &str) -> Result<(), KeyStoreError>;
    fn backend_name(&self) -> &'static str;
    /// Where this store keeps `identity_id`'s key and who can read it back.
    fn custody(&self, identity_id: &str) -> KeyCustody;
    /// The file holding `identity_id`'s key, for a store that keeps keys in files.
    fn key_file(&self, _identity_id: &str) -> Option<PathBuf> {
        None
    }
}

pub(crate) fn decode_seed_b64(encoded: &str) -> Result<Zeroizing<[u8; 32]>, KeyStoreError> {
    let raw = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(encoded.trim())
            .map_err(|_| KeyStoreError::InvalidSeed("not valid base64url".into()))?,
    );
    if raw.len() != 32 {
        return Err(KeyStoreError::InvalidSeed(
            "expected exactly 32-byte Ed25519 seed".into(),
        ));
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    seed.copy_from_slice(&raw);
    Ok(seed)
}

pub(crate) fn encode_seed_b64(seed: &[u8; 32]) -> Zeroizing<String> {
    Zeroizing::new(URL_SAFE_NO_PAD.encode(seed))
}

/// The `did:key` a seed makes. A DID is a public key, so it is safe to print.
pub(crate) fn did_of(seed: &[u8; 32]) -> String {
    A2AIdentity::from_seed(Zeroizing::new(*seed)).did
}

pub(crate) fn same_seed(a: &[u8; 32], b: &[u8; 32]) -> bool {
    bool::from(a[..].ct_eq(&b[..]))
}

/// Loads an existing seed from `store` or mints, keeps and returns a fresh one. A malformed
/// stored seed, or any failure to look, fails fast: it never re-mints, which would change the
/// DID.
pub fn load_or_mint_seed(
    store: &dyn A2AKeyStore,
    identity_id: &str,
) -> Result<Zeroizing<[u8; 32]>, KeyStoreError> {
    match store.load_seed(identity_id)? {
        Some(existing) => Ok(existing),
        None => mint_and_keep(store, identity_id).map(|(seed, _)| seed),
    }
}

/// Mints a seed, has `store` keep it, and returns what the store then holds, with whether it
/// is the one minted here. The store is the source of truth: a seed it did not keep is never
/// used, and when another process stored one first, that one is used.
fn mint_and_keep(
    store: &dyn A2AKeyStore,
    identity_id: &str,
) -> Result<(Zeroizing<[u8; 32]>, bool), KeyStoreError> {
    let mut fresh = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *fresh)
        .map_err(|e| KeyStoreError::Backend(format!("os rng failed: {e}")))?;
    let stored_here = match store.store_seed(identity_id, &fresh) {
        Ok(()) => true,
        Err(KeyStoreError::AlreadyStored { .. }) => false,
        Err(e) => return Err(e),
    };
    let kept = store
        .load_seed(identity_id)?
        .ok_or_else(|| lost_write(store, identity_id))?;
    let created = stored_here && same_seed(&kept, &fresh);
    Ok((kept, created))
}

fn lost_write(store: &dyn A2AKeyStore, identity_id: &str) -> KeyStoreError {
    KeyStoreError::Backend(format!(
        "{} did not keep the new key for `{identity_id}`, so it was not used",
        store.backend_name()
    ))
}

/// Picks the store for `identity_id`: the OS keychain, or the plaintext key directory the
/// operator named, which is allowed only where this machine has no OS keychain.
///
/// - With no `plaintext_key_dir`, the keychain. Its errors surface when it is used.
/// - With one, the keychain is asked first. If it answers, the flag is refused
///   ([`KeyStoreError::KeychainPresent`]), naming the key the directory holds, if any, and how
///   to move it. If it reports that there is no keychain, the directory is used and its
///   [`KeyCustody`] says the key is plaintext and why. Any other keychain failure is returned:
///   a keychain that exists but fails is never swapped for a file, which would make a new key.
pub fn choose_store(
    keychain: OsKeychainKeyStore,
    plaintext_key_dir: Option<&Path>,
    identity_id: &str,
) -> Result<Box<dyn A2AKeyStore>, KeyStoreError> {
    let Some(dir) = plaintext_key_dir else {
        return Ok(Box::new(keychain));
    };
    match keychain.load_seed(identity_id) {
        Ok(_) => {
            let hint = match file::key_path(dir, identity_id) {
                Ok(path) if std::fs::symlink_metadata(&path).is_ok() => format!(
                    " The directory has a key file for `{identity_id}`: move it into the keychain first with: {} --move-key-file {}",
                    identity_command(identity_id),
                    path.display()
                ),
                _ => String::new(),
            };
            Err(KeyStoreError::KeychainPresent {
                store: keychain.backend_name().into(),
                hint,
            })
        }
        Err(KeyStoreError::Unavailable { reason }) => Ok(Box::new(FileKeyStore::new(
            dir,
            format!(
                "this machine has no OS keychain ({reason}) and the operator passed --plaintext-key-dir"
            ),
        ))),
        Err(other) => Err(other),
    }
}

/// A separate directory records the custody decision even if the key file is lost.
fn canonical_dir(home: &Path, id: &str) -> Result<PathBuf, KeyStoreError> {
    let root = home.join(".ouro-cli/a2a/identities");
    let mut path = file::key_path(&root, id)?;
    path.set_extension("identity");
    Ok(path)
}

/// An adopted v2 identity never consults the login keychain again.
pub fn canonical_store(home: &Path, id: &str) -> Result<Option<SealedKeyStore>, KeyStoreError> {
    let dir = canonical_dir(home, id)?;
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o077 != 0 {
                    return Err(KeyStoreError::key_file(
                        &dir,
                        "is accessible to other OS users; run chmod 700 on this directory",
                    ));
                }
            }
            Ok(Some(SealedKeyStore::new(dir)))
        }
        Ok(_) => Err(KeyStoreError::key_file(
            &dir,
            "is not a private key directory",
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(KeyStoreError::key_file(
            &dir,
            format!("cannot be inspected ({})", e.kind()),
        )),
    }
}

/// Adopts only the explicitly expected identity. Never mints a key, replaces a file or
/// modifies the source store. Repeating the operation does not need the keychain.
pub fn keep_off_keychain(
    home: &Path,
    source: &dyn A2AKeyStore,
    id: &str,
    expected_did: &str,
) -> Result<SealedKeyStore, KeyStoreError> {
    let files = SealedKeyStore::new(canonical_dir(home, id)?);
    let verify = |seed: &[u8; 32]| {
        let actual = did_of(seed);
        if actual == expected_did {
            Ok(())
        } else {
            Err(KeyStoreError::Backend(format!(
                "expected A2A DID {expected_did}, found {actual}; no key was changed"
            )))
        }
    };
    if let Some(store) = canonical_store(home, id)? {
        // Loading takes a waiting key file in and empties it.
        if let Some(found) = waiting_did(&store, id)?.filter(|did| did != expected_did) {
            return Err(KeyStoreError::Backend(format!(
                "expected A2A DID {expected_did}, found {found} in a key file waiting to be taken in; no key was changed"
            )));
        }
        let seed = store.load_seed(id)?.ok_or_else(|| lost_write(&store, id))?;
        verify(&seed)?;
        return Ok(store);
    }
    let seed = source.load_seed(id)?.ok_or_else(|| {
        KeyStoreError::Backend(format!(
            "{} has no key for `{id}`; nothing was changed",
            source.backend_name()
        ))
    })?;
    verify(&seed)?;
    match files.store_seed(id, &seed) {
        Ok(()) | Err(KeyStoreError::AlreadyStored { .. }) => {}
        Err(error) => return Err(error),
    }
    let kept = files.load_seed(id)?.ok_or_else(|| lost_write(&files, id))?;
    verify(&kept)?;
    Ok(files)
}

/// The DID of the key in a plaintext file that `store` uses or would take in, without taking it in.
pub fn waiting_did(store: &dyn A2AKeyStore, id: &str) -> Result<Option<String>, KeyStoreError> {
    match store.key_file(id) {
        Some(path) if path.extension().is_some_and(|e| e == "json") => key_file_did(&path),
        _ => Ok(None),
    }
}

/// An identity loaded from (or newly kept in) its store, with where its key is.
#[derive(Debug)]
pub struct OpenedIdentity {
    pub identity: A2AIdentity,
    pub custody: KeyCustody,
    /// True when no key existed and this call made and stored one.
    pub created: bool,
    /// Things the operator should know, such as an old plaintext copy of the key still on disk.
    pub notices: Vec<String>,
}

/// Loads `identity_id`'s key from `store`, or makes one when the store has none.
///
/// `legacy_key_file` names a plaintext key file that may still hold this identity's key (v1's
/// CLI identity file, for the default identity). While it holds a key the store lacks, no key
/// is made: that would split the identity in two. The error says how to move the file's key.
/// Nor is one made when the file says its key was moved to this very store, which now has
/// none: the store may be locked or out of this session's sight. When the store already has a
/// key, a plaintext copy left behind becomes a notice.
pub fn open_identity(
    store: &dyn A2AKeyStore,
    identity_id: &str,
    legacy_key_file: Option<&Path>,
) -> Result<OpenedIdentity, KeyStoreError> {
    open_known_identity(store, identity_id, legacy_key_file, None)
}

/// [`open_identity`] for an agent whose bundle may already name its DID (`published_did`). With
/// one, a store that has no key has lost it, so none is made.
pub fn open_known_identity(
    store: &dyn A2AKeyStore,
    identity_id: &str,
    legacy_key_file: Option<&Path>,
    published_did: Option<&str>,
) -> Result<OpenedIdentity, KeyStoreError> {
    let custody = store.custody(identity_id);
    let legacy = legacy_key_file.map(|path| (path, file::read_key_file(path)));
    let mut notices = Vec::new();
    let (seed, created) = match store.load_seed(identity_id)? {
        Some(seed) => {
            if let Some((path, found)) = legacy
                && let Some(notice) = leftover_notice(identity_id, &seed, path, found)
            {
                notices.push(notice);
            }
            (seed, false)
        }
        None => {
            match legacy {
                Some((path, Ok(Some(file::KeyFileContent::Key { did, .. })))) => {
                    return Err(KeyStoreError::UnmovedKeyFile {
                        path: path.display().to_string(),
                        identity_id: identity_id.into(),
                        store: custody.describe(),
                        did,
                    });
                }
                Some((path, Ok(Some(file::KeyFileContent::Moved { moved_to })))) => {
                    return Err(KeyStoreError::key_file(
                        path,
                        format!(
                            "says this identity's key was moved to {moved_to}, and {} has none, so no new key was made (it would change this identity's DID). Use the store that has it; if that is this one and it is locked or out of this session's sight (as over SSH), unlock it or run where it is; if a keychain was lost, `ouro a2a identity` puts the key back from its sealed copy; if the key is gone for good, delete this file to start a new identity",
                            custody.describe()
                        ),
                    ));
                }
                // A key file that cannot be read may still hold this identity's key.
                Some((_, Err(problem))) => return Err(problem),
                _ => {}
            }
            if let Some(did) = published_did {
                return Err(KeyStoreError::KnownKeyMissing {
                    did: did.into(),
                    identity_id: identity_id.into(),
                    store: custody.describe(),
                });
            }
            mint_and_keep(store, identity_id)?
        }
    };
    Ok(OpenedIdentity {
        identity: A2AIdentity::from_seed(seed),
        // Asked again: opening a sealed store can turn a plaintext file into an encrypted one.
        custody: store.custody(identity_id),
        created,
        notices,
    })
}

/// What to tell the operator about an old key file left beside a stored key, if anything.
fn leftover_notice(
    identity_id: &str,
    seed: &[u8; 32],
    path: &Path,
    found: Result<Option<file::KeyFileContent>, KeyStoreError>,
) -> Option<String> {
    let path = path.display();
    match found {
        Ok(Some(file::KeyFileContent::Key { seed: old, did })) if same_seed(&old, seed) => {
            Some(format!(
                "a plaintext copy of this key ({did}) is still in {path}; empty it with: {} --move-key-file {path}",
                identity_command(identity_id)
            ))
        }
        Ok(Some(file::KeyFileContent::Key { did, .. })) => Some(format!(
            "{path} still holds an older, different key ({did}) in plaintext; this identity is {}. Delete the file once nothing uses that key",
            did_of(seed)
        )),
        Ok(_) => None,
        Err(problem) => Some(format!("could not check an old key file: {problem}")),
    }
}

// ---- In-memory zeroized store (tests & ephemeral sessions) ------------------------------

#[derive(Default)]
pub struct MemoryKeyStore {
    seeds: Mutex<HashMap<String, Zeroizing<[u8; 32]>>>,
}

impl MemoryKeyStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl A2AKeyStore for MemoryKeyStore {
    fn load_seed(&self, identity_id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        Ok(lock(&self.seeds).get(identity_id).cloned())
    }

    fn store_seed(&self, identity_id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        let mut seeds = lock(&self.seeds);
        if seeds.contains_key(identity_id) {
            return Err(KeyStoreError::AlreadyStored {
                identity_id: identity_id.into(),
            });
        }
        seeds.insert(identity_id.into(), Zeroizing::new(*seed));
        Ok(())
    }

    fn delete_seed(&self, identity_id: &str) -> Result<(), KeyStoreError> {
        lock(&self.seeds).remove(identity_id);
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "memory"
    }

    fn custody(&self, identity_id: &str) -> KeyCustody {
        KeyCustody {
            store: self.backend_name(),
            location: format!("this process, identity {identity_id}"),
            plaintext: false,
            readable_by: "this process only; the key is gone when it exits",
            why: None,
        }
    }
}
