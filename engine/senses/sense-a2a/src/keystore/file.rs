//! Plaintext key files: v1's CLI identity file, the `--plaintext-key-dir` fallback, and moving a
//! file's key into a store.
//!
//! A key file is JSON, `{"version": 1, "did": "did:key:...", "seed": "<base64url>"}`, the
//! format v1's `loadOrMintA2AIdentityFile` writes. A file whose key was moved keeps its name
//! but holds only `did`, `movedTo` and a note. v1 follows `movedTo` to the
//! key and never quietly makes a new one, and anyone who opens the file reads where the key went.
//!
//! A key file must be a regular file that only its owner can read (mode 0600, as v1 required).
//! It is opened without following symbolic links, so a link can never point a read, a write or
//! the emptying of a moved file at another file.

use super::{
    A2AKeyStore, KeyCustody, KeyStoreError, decode_seed_b64, did_of, encode_seed_b64, same_seed,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// Where v1's `ouro a2a` commands kept this machine's client key, under `home`.
pub fn v1_client_identity_file(home: &Path) -> PathBuf {
    home.join(".ouro-cli")
        .join("a2a")
        .join("client-identity.json")
}

/// What a key file holds.
pub(crate) enum KeyFileContent {
    Key {
        seed: Zeroizing<[u8; 32]>,
        did: String,
    },
    /// A file whose key was moved: it names where the key went and holds no key.
    Moved { moved_to: String },
}

#[derive(Deserialize)]
struct KeyFileFields {
    did: Option<String>,
    seed: Option<String>,
    #[serde(rename = "movedTo")]
    moved_to: Option<String>,
}

#[derive(Serialize)]
struct KeyFileOut<'a> {
    version: u32,
    did: &'a str,
    seed: &'a str,
}

#[derive(Serialize)]
struct MovedFileOut<'a> {
    version: u32,
    did: &'a str,
    #[serde(rename = "movedTo")]
    moved_to: &'a str,
    note: &'a str,
}

const MOVED_NOTE: &str = "This file no longer holds a key. sense-a2a moved it to the store named in movedTo; `sense-a2a identity` shows where it is.";

/// Reads a key file. `Ok(None)` when there is no file.
pub(crate) fn read_key_file(path: &Path) -> Result<Option<KeyFileContent>, KeyStoreError> {
    let Some(bytes) = private::read(path)? else {
        return Ok(None);
    };
    parse_key_file(path, &bytes).map(Some)
}

fn parse_key_file(path: &Path, bytes: &[u8]) -> Result<KeyFileContent, KeyStoreError> {
    let KeyFileFields {
        did,
        seed,
        moved_to,
    } = serde_json::from_slice(bytes).map_err(|_| {
        KeyStoreError::key_file(
            path,
            "is not an A2A identity file (expected JSON with a seed)",
        )
    })?;
    let seed = seed.map(Zeroizing::new);
    match (seed, moved_to) {
        (Some(text), _) => {
            let seed = decode_seed_b64(&text).map_err(|_| {
                KeyStoreError::key_file(path, "holds a seed that is not a 32-byte Ed25519 seed")
            })?;
            let made = did_of(&seed);
            if did.as_deref().is_some_and(|claimed| claimed != made) {
                return Err(KeyStoreError::key_file(
                    path,
                    "names a DID its seed does not make, so it may be damaged; nothing was changed",
                ));
            }
            Ok(KeyFileContent::Key { seed, did: made })
        }
        (None, Some(moved_to)) => Ok(KeyFileContent::Moved { moved_to }),
        (None, None) => Err(KeyStoreError::key_file(path, "holds no seed")),
    }
}

/// The seed in a key file's text, when it makes `did`.
pub(crate) fn seed_for_did(text: &[u8], did: &str) -> Option<Zeroizing<[u8; 32]>> {
    match parse_key_file(Path::new("the vault's copy"), text) {
        Ok(KeyFileContent::Key { seed, did: made }) if made == did => Some(seed),
        _ => None,
    }
}

/// The outcome of [`move_key_file`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyMove {
    /// The file's key is now in the store, and the file only says where it went.
    Moved { did: String },
    /// The store already held this same key; the file now only says where it is.
    AlreadyStored { did: String },
}

/// Moves the key in the file at `path` into `store` as `identity_id`'s key, once.
///
/// The store keeps the key and is read back before the file changes. Only then is the file
/// emptied: its key bytes are overwritten in place and it is rewritten to hold only the DID and
/// where the key went. If the store already holds a different key, nothing changes and the
/// error names both DIDs. Overwriting in place does not erase the old bytes on a copy-on-write
/// file system such as APFS, so a key file that was ever exposed still calls for a new key.
pub fn move_key_file(
    path: &Path,
    store: &dyn A2AKeyStore,
    identity_id: &str,
) -> Result<KeyMove, KeyStoreError> {
    if let Some(own) = store.key_file(identity_id)
        && same_file(path, &own)
    {
        return Err(KeyStoreError::key_file(
            path,
            "is where this identity's key is already kept, so there is nothing to move",
        ));
    }
    let (seed, did) = match read_key_file(path)? {
        None => return Err(KeyStoreError::key_file(path, "does not exist")),
        Some(KeyFileContent::Moved { moved_to }) => {
            return Err(KeyStoreError::key_file(
                path,
                format!("holds no key: it was already moved to {moved_to}"),
            ));
        }
        Some(KeyFileContent::Key { seed, did }) => (seed, did),
    };
    let conflict = |stored: &[u8; 32]| KeyStoreError::KeyConflict {
        path: path.display().to_string(),
        identity_id: identity_id.into(),
        store: store.custody(identity_id).describe(),
        file_did: did.clone(),
        stored_did: did_of(stored),
    };
    let outcome = match store.load_seed(identity_id)? {
        Some(stored) if same_seed(&stored, &seed) => KeyMove::AlreadyStored { did: did.clone() },
        Some(stored) => return Err(conflict(&stored)),
        None => {
            match store.store_seed(identity_id, &seed) {
                Ok(()) | Err(KeyStoreError::AlreadyStored { .. }) => {}
                Err(e) => return Err(e),
            }
            match store.load_seed(identity_id)? {
                Some(kept) if same_seed(&kept, &seed) => KeyMove::Moved { did: did.clone() },
                Some(kept) => return Err(conflict(&kept)),
                None => {
                    return Err(KeyStoreError::Backend(format!(
                        "{} did not keep the key from {}, so the file was left as it is",
                        store.backend_name(),
                        path.display()
                    )));
                }
            }
        }
    };
    // Asked after the store was opened: opening a sealed store can change where the key is.
    let custody = store.custody(identity_id);
    let moved = MovedFileOut {
        version: 1,
        did: &did,
        moved_to: &custody.describe(),
        note: MOVED_NOTE,
    };
    let mut body = serde_json::to_vec_pretty(&moved)
        .map_err(|e| KeyStoreError::Backend(format!("cannot write the moved-key note: {e}")))?;
    body.push(b'\n');
    private::empty_and_write(path, &body).map_err(|e| {
        KeyStoreError::key_file(
            path,
            format!(
                "could not be emptied ({e}); its key is now in {} too, so delete the file by hand",
                custody.describe()
            ),
        )
    })?;
    Ok(outcome)
}

/// A key file's text for `seed`, in a buffer sized so it never reallocates and leaves a copy.
/// What a key file holding `seed` says.
pub(crate) fn key_file_text(seed: &[u8; 32]) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
    let mut body = Zeroizing::new(Vec::with_capacity(512));
    serde_json::to_writer_pretty(
        &mut *body,
        &KeyFileOut {
            version: 1,
            did: &did_of(seed),
            seed: &encode_seed_b64(seed),
        },
    )
    .map_err(|e| KeyStoreError::Backend(format!("cannot write a key file: {e}")))?;
    body.push(b'\n');
    Ok(body)
}

/// Writes `identity_id`'s key to a new private file at `path`, for a vault or for moving the
/// identity to another machine. Never makes a key and never replaces a file. Returns the DID.
pub fn copy_key_file(
    store: &dyn A2AKeyStore,
    identity_id: &str,
    path: &Path,
) -> Result<String, KeyStoreError> {
    let seed = store.load_seed(identity_id)?.ok_or_else(|| {
        KeyStoreError::Backend(format!(
            "{} has no key for `{identity_id}`, so there is nothing to copy",
            store.backend_name()
        ))
    })?;
    let body = key_file_text(&seed)?;
    private::write_here(path, &body)
        .map_err(|e| KeyStoreError::key_file(path, format!("could not be written ({e})")))?;
    Ok(did_of(&seed))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Where `identity_id`'s key file sits in `dir`. The id becomes a file name, so it must be
/// letters, digits, `-`, `_` or `.`, and must not start with `.`.
pub(crate) fn key_path(dir: &Path, identity_id: &str) -> Result<PathBuf, KeyStoreError> {
    let ok = !identity_id.is_empty()
        && identity_id.len() <= 128
        && !identity_id.starts_with('.')
        && identity_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        return Err(KeyStoreError::Backend(format!(
            "identity id `{identity_id}` cannot name a key file: use letters, digits, '-', '_' or '.', not starting with '.'"
        )));
    }
    Ok(dir.join(format!("{identity_id}.json")))
}

/// The `--plaintext-key-dir` fallback: one key file per identity, `<dir>/<identity>.json`,
/// mode 0600. Only [`super::choose_store`] picks it, and only on a machine with no OS keychain.
pub struct FileKeyStore {
    dir: PathBuf,
    why: String,
}

impl FileKeyStore {
    /// `why` is reported in this store's [`KeyCustody`]: why the keys are plaintext files.
    pub fn new(dir: impl Into<PathBuf>, why: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            why: why.into(),
        }
    }
}

impl A2AKeyStore for FileKeyStore {
    fn load_seed(&self, identity_id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        let path = key_path(&self.dir, identity_id)?;
        match read_key_file(&path)? {
            None => Ok(None),
            Some(KeyFileContent::Key { seed, .. }) => Ok(Some(seed)),
            Some(KeyFileContent::Moved { moved_to }) => Err(KeyStoreError::key_file(
                &path,
                format!("holds no key: it was moved to {moved_to}. Drop --plaintext-key-dir"),
            )),
        }
    }

    fn store_seed(&self, identity_id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        let path = key_path(&self.dir, identity_id)?;
        let body = key_file_text(seed)?;
        private::create_new(&self.dir, &path, &body).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => KeyStoreError::AlreadyStored {
                identity_id: identity_id.into(),
            },
            _ => KeyStoreError::key_file(&path, format!("could not be written ({e})")),
        })
    }

    fn delete_seed(&self, identity_id: &str) -> Result<(), KeyStoreError> {
        let path = key_path(&self.dir, identity_id)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(KeyStoreError::key_file(
                &path,
                format!("could not be removed ({})", e.kind()),
            )),
        }
    }

    fn backend_name(&self) -> &'static str {
        "plaintext-file"
    }

    fn custody(&self, identity_id: &str) -> KeyCustody {
        let location = key_path(&self.dir, identity_id)
            .unwrap_or_else(|_| self.dir.clone())
            .display()
            .to_string();
        KeyCustody {
            store: self.backend_name(),
            location,
            plaintext: true,
            readable_by: "any process running as this OS user (the file is mode 0600), and root",
            why: Some(self.why.clone()),
        }
    }

    fn key_file(&self, identity_id: &str) -> Option<PathBuf> {
        key_path(&self.dir, identity_id).ok()
    }
}

/// File operations that keep a key file private to its owner.
#[cfg(unix)]
pub(super) mod private {
    use super::KeyStoreError;
    use std::fs::{DirBuilder, File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;
    use zeroize::Zeroizing;

    /// An identity file is a few hundred bytes; anything far larger is not one.
    const MAX_KEY_FILE_BYTES: u64 = 4096;

    /// No symbolic links, and no blocking on a FIFO someone left at the path.
    const FLAGS: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;

    fn open_existing(path: &Path, write: bool) -> std::io::Result<File> {
        OpenOptions::new()
            .read(!write)
            .write(write)
            .custom_flags(FLAGS)
            .open(path)
    }

    /// The bytes of the private key file at `path`, or `None` when there is none.
    pub(in crate::keystore) fn read(
        path: &Path,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyStoreError> {
        let mut file = match open_existing(path, false) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Err(KeyStoreError::key_file(
                    path,
                    "is a symbolic link; name the file itself",
                ));
            }
            Err(e) => {
                return Err(KeyStoreError::key_file(
                    path,
                    format!("cannot be opened ({})", e.kind()),
                ));
            }
        };
        let meta = file.metadata().map_err(|e| {
            KeyStoreError::key_file(path, format!("cannot be inspected ({})", e.kind()))
        })?;
        if !meta.is_file() {
            return Err(KeyStoreError::key_file(path, "is not a regular file"));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(KeyStoreError::key_file(
                path,
                format!(
                    "can be read by other OS users (mode {mode:o}), so its key may already be exposed. Run chmod 600 on it to use it"
                ),
            ));
        }
        if meta.len() > MAX_KEY_FILE_BYTES {
            return Err(KeyStoreError::key_file(
                path,
                "is too large to be an A2A identity file",
            ));
        }
        // Sized up front so the buffer never reallocates and leaves a copy of the key behind.
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_KEY_FILE_BYTES as usize + 1));
        (&mut file)
            .take(MAX_KEY_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| KeyStoreError::key_file(path, format!("cannot be read ({})", e.kind())))?;
        if bytes.len() as u64 > MAX_KEY_FILE_BYTES {
            return Err(KeyStoreError::key_file(
                path,
                "is too large to be an A2A identity file",
            ));
        }
        Ok(Some(bytes))
    }

    /// Overwrites the file's bytes with zeros in place, then makes it hold only `body`.
    pub(in crate::keystore) fn empty_and_write(path: &Path, body: &[u8]) -> std::io::Result<()> {
        let mut file = open_existing(path, true)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("not a regular file"));
        }
        let len = file.metadata()?.len();
        let zeros = vec![0u8; usize::try_from(len).unwrap_or(0)];
        file.write_all(&zeros)?;
        file.sync_all()?;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(body)?;
        file.sync_all()
    }

    fn write_new(tmp: &Path, body: &[u8]) -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(tmp)?;
        file.write_all(body)?;
        file.sync_all()
    }

    /// Writes `body` as a new mode-0600 file at `path` in `dir` (made mode 0700 if missing).
    /// The file appears whole or not at all, and an existing one is never replaced
    /// (`AlreadyExists`).
    pub(in crate::keystore) fn create_new(
        dir: &Path,
        path: &Path,
        body: &[u8],
    ) -> std::io::Result<()> {
        // Linking fails if `path` exists, so a key file is never replaced.
        write_then(dir, path, body, |tmp| std::fs::hard_link(tmp, path))
    }

    /// Like [`create_new`], but takes the place of a file already at `path`, all at once.
    pub(in crate::keystore) fn replace(
        dir: &Path,
        path: &Path,
        body: &[u8],
    ) -> std::io::Result<()> {
        write_then(dir, path, body, |tmp| {
            // A file made by another user, such as root under sudo, would lock the owner out.
            if std::fs::metadata(tmp)?.uid() != std::fs::metadata(dir)?.uid() {
                return Err(std::io::Error::other(
                    "this process runs as a different OS user from the one who owns the folder",
                ));
            }
            std::fs::rename(tmp, path)?;
            // Reported, unlike elsewhere: the caller destroys the old copy once this returns.
            File::open(dir)?.sync_all()
        })
    }

    /// Writes `body` as a new mode-0600 file wherever `path` is, such as a linked folder or a
    /// drive without hard links. Never replaces a file, and leaves none half written.
    pub(in crate::keystore) fn write_here(path: &Path, body: &[u8]) -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        file.write_all(body)
            .and_then(|()| file.sync_all())
            .inspect_err(|_| {
                let _ = std::fs::remove_file(path);
            })
    }

    /// Makes `dir` private to this user. `Ok(true)` when it was not there before.
    pub(in crate::keystore) fn make_dir(dir: &Path) -> std::io::Result<bool> {
        if std::fs::symlink_metadata(dir).is_ok() {
            return Ok(false);
        }
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        Ok(true)
    }

    /// Removes the file's name first, so nobody opens it half wiped, then zeroes its bytes. A
    /// file another process has already removed is not an error.
    pub(in crate::keystore) fn wipe_and_remove(path: &Path) -> std::io::Result<()> {
        let mut file = match open_existing(path, true) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let len = usize::try_from(file.metadata()?.len()).unwrap_or(0);
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        // The key is safe in its new home and this file is gone, so a failed wipe is no failure.
        let _ = file
            .write_all(&vec![0u8; len])
            .and_then(|()| file.sync_all());
        Ok(())
    }

    fn write_then(
        dir: &Path,
        path: &Path,
        body: &[u8],
        place: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        match std::fs::symlink_metadata(dir) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err(std::io::Error::other(
                    "the key directory is not a directory (or is a symbolic link)",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            }
            Err(e) => return Err(e),
        }
        let tmp = dir.join(format!(
            ".{}.{}.tmp",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ouro_sense_sdk::random_token_hex(8)
        ));
        let written = write_new(&tmp, body).and_then(|()| place(&tmp));
        // Any temporary name left is a second link to the same file: unlink it, never empty it.
        let _ = std::fs::remove_file(&tmp);
        written?;
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

#[cfg(not(unix))]
pub(super) mod private {
    use super::KeyStoreError;
    use std::path::Path;
    use zeroize::Zeroizing;

    const NO_MODES: &str =
        "plaintext key files need Unix file permissions, which this platform does not have";

    pub(in crate::keystore) fn read(
        path: &Path,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyStoreError> {
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(KeyStoreError::key_file(path, NO_MODES)),
        }
    }

    pub(in crate::keystore) fn empty_and_write(_path: &Path, _body: &[u8]) -> std::io::Result<()> {
        Err(std::io::Error::other(NO_MODES))
    }

    pub(in crate::keystore) fn create_new(
        _dir: &Path,
        _path: &Path,
        _body: &[u8],
    ) -> std::io::Result<()> {
        Err(std::io::Error::other(NO_MODES))
    }

    pub(in crate::keystore) fn replace(
        _dir: &Path,
        _path: &Path,
        _body: &[u8],
    ) -> std::io::Result<()> {
        Err(std::io::Error::other(NO_MODES))
    }

    pub(in crate::keystore) fn write_here(_path: &Path, _body: &[u8]) -> std::io::Result<()> {
        Err(std::io::Error::other(NO_MODES))
    }

    pub(in crate::keystore) fn make_dir(_dir: &Path) -> std::io::Result<bool> {
        Err(std::io::Error::other(NO_MODES))
    }

    pub(in crate::keystore) fn wipe_and_remove(_path: &Path) -> std::io::Result<()> {
        Err(std::io::Error::other(NO_MODES))
    }
}
