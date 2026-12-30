//! An identity kept out of the login keychain: one private file, encrypted to this machine and
//! OS user, so losing the keychain never loses the key and a copy of the file is no use elsewhere.
//!
//! The encryption key is derived from the machine's own identifier and the user id, so it opens
//! at boot with nobody signed in. It is no defence against a process running as the same user,
//! which can derive it too; [`KeyCustody::readable_by`] says so.
//!
//! Beside `<id>.sealed`, a plaintext `<id>.json` is taken in once: it is encrypted, the result is
//! read back, and only then is the plaintext removed. That is how a key kept here before
//! encryption moves over, and how a copy is brought to another machine. No key is ever made here.

use super::file::{KeyFileContent, key_path, private, read_key_file};
use super::{A2AKeyStore, KeyCustody, KeyStoreError, did_of, lock, same_seed};
use crate::crypto::A2AIdentity;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use zeroize::Zeroizing;

/// Reads one machine identifier by its source name, or `None` when this machine lacks it.
pub type MachineIdReader = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Where a machine identifier can come from, most stable first (the order v1 uses).
const SOURCES: &[(&str, &str)] = if cfg!(target_os = "macos") {
    &[("io-platform-uuid", "")]
} else {
    &[
        ("device-tree-serial", "/proc/device-tree/serial-number"),
        ("dmi-product-uuid", "/sys/class/dmi/id/product_uuid"),
        ("machine-id", "/etc/machine-id"),
        ("dbus-machine-id", "/var/lib/dbus/machine-id"),
    ]
};

fn host_machine_id(source: &str) -> Option<String> {
    if source == "io-platform-uuid" {
        let ask = || {
            let out = std::process::Command::new("/usr/sbin/ioreg")
                .args(["-rd1", "-c", "IOPlatformExpertDevice"])
                .output()
                .ok()?;
            platform_uuid(&String::from_utf8_lossy(&out.stdout))
        };
        // Asked twice: starting a program can fail for a moment on a busy machine.
        return ask().or_else(ask);
    }
    let (_, path) = SOURCES.iter().find(|(name, _)| *name == source)?;
    std::fs::read_to_string(path).ok()
}

/// The value in ioreg's `"IOPlatformUUID" = "<uuid>"` line.
fn platform_uuid(ioreg: &str) -> Option<String> {
    let (_, rest) = ioreg.split_once("\"IOPlatformUUID\"")?;
    rest.split('"').nth(1).map(str::to_owned)
}

#[derive(Serialize, Deserialize)]
struct SealedFile {
    version: u32,
    did: String,
    /// Which machine identifier the key was derived from.
    source: String,
    nonce: String,
    ciphertext: String,
}

/// Why an encrypted key did not open.
enum Closed {
    /// The machine identifier it was encrypted to could not be read, so nothing was tried.
    NoMachineId,
    /// It was tried and is not for this machine and user, or is damaged.
    NotForHere,
}

/// One identity's encrypted key file. See the module text for what it promises.
pub struct SealedKeyStore {
    dir: PathBuf,
    machine_id: MachineIdReader,
    /// Why the key is still plaintext, when it could not be encrypted.
    still_plaintext: Mutex<Option<String>>,
}

struct SealedDirectoryLock(std::fs::File);

impl Drop for SealedDirectoryLock {
    fn drop(&mut self) {
        // A fork can retain a copy after the key-store operation returns.
        let _ = self.0.unlock();
    }
}

impl SealedKeyStore {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self::with_machine_id(dir, Box::new(host_machine_id))
    }

    /// A store in `dir` that reads machine identifiers through `machine_id`.
    pub fn with_machine_id(dir: PathBuf, machine_id: MachineIdReader) -> Self {
        Self {
            dir,
            machine_id,
            still_plaintext: Mutex::new(None),
        }
    }

    fn plain_path(&self, id: &str) -> Result<PathBuf, KeyStoreError> {
        key_path(&self.dir, id)
    }

    fn sealed_path(&self, id: &str) -> Result<PathBuf, KeyStoreError> {
        let mut path = self.plain_path(id)?;
        path.set_extension("sealed");
        Ok(path)
    }

    fn cipher(&self, id: &str, source: &str) -> Option<XChaCha20Poly1305> {
        let machine = Zeroizing::new((self.machine_id)(source)?.replace('\0', ""));
        let machine = machine.trim();
        if machine.is_empty() {
            return None;
        }
        let user = os_user(&self.dir)?;
        let mut hash = Sha256::new();
        // Every field ends in NUL and none contains one, so no two sets of fields hash alike.
        for field in ["ouro.a2a.sealed-key.v1", id, &user, source, machine] {
            hash.update(field.as_bytes());
            hash.update([0]);
        }
        let key = Zeroizing::new(<[u8; 32]>::from(hash.finalize()));
        Some(XChaCha20Poly1305::new((&*key).into()))
    }

    fn seal(&self, id: &str, seed: &[u8; 32]) -> Result<Vec<u8>, KeyStoreError> {
        let (source, cipher) = SOURCES
            .iter()
            .find_map(|(source, _)| Some((*source, self.cipher(id, source)?)))
            .ok_or_else(|| {
                KeyStoreError::Backend(
                    "this machine has no readable identifier to encrypt the key to".into(),
                )
            })?;
        let mut nonce = [0u8; 24];
        getrandom::fill(&mut nonce)
            .map_err(|e| KeyStoreError::Backend(format!("os rng failed: {e}")))?;
        let did = did_of(seed);
        let ciphertext = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: seed,
                    aad: did.as_bytes(),
                },
            )
            .map_err(|_| KeyStoreError::Backend("the key could not be encrypted".into()))?;
        let mut body = serde_json::to_vec_pretty(&SealedFile {
            version: 1,
            did,
            source: source.into(),
            nonce: STANDARD.encode(nonce),
            ciphertext: STANDARD.encode(ciphertext),
        })
        .map_err(|e| KeyStoreError::Backend(format!("cannot write a sealed key file: {e}")))?;
        body.push(b'\n');
        Ok(body)
    }

    /// The encrypted file, still closed; `None` when there is none.
    fn read_sealed(&self, id: &str) -> Result<Option<SealedFile>, KeyStoreError> {
        let path = self.sealed_path(id)?;
        let Some(bytes) = private::read(&path)? else {
            return Ok(None);
        };
        let body = serde_json::from_slice::<serde_json::Value>(&bytes);
        if let Ok(body) = &body
            && body["version"].as_u64().is_some_and(|v| v > 1)
        {
            return Err(KeyStoreError::key_file(
                &path,
                "was written by a newer sense-a2a. Update sense-a2a to use it, and keep this file: it may be the only copy of the key",
            ));
        }
        match body.and_then(serde_json::from_value::<SealedFile>) {
            Ok(file) => Ok(Some(file)),
            // A plaintext key beside it is not taken in: nothing here can say it is the same.
            Err(_) => Err(KeyStoreError::kept_key_lost(
                &path,
                format!(
                    "is damaged, so no key was read and none was made. Restore this file from a backup. Or, if you have a copy of the key, move this file to another folder and {}",
                    self.bring_a_copy(id)?
                ),
            )),
        }
    }

    fn unseal(&self, id: &str, file: &SealedFile) -> Result<Zeroizing<[u8; 32]>, Closed> {
        let cipher = self.cipher(id, &file.source).ok_or(Closed::NoMachineId)?;
        let open = || {
            let nonce = STANDARD
                .decode(&file.nonce)
                .ok()
                .filter(|n| n.len() == 24)?;
            let ciphertext = STANDARD.decode(&file.ciphertext).ok()?;
            let payload = Payload {
                msg: &ciphertext,
                aad: file.did.as_bytes(),
            };
            let opened = cipher.decrypt(XNonce::from_slice(&nonce), payload).ok()?;
            let opened = Zeroizing::new(opened);
            let mut seed = Zeroizing::new([0u8; 32]);
            if opened.len() != seed.len() {
                return None;
            }
            seed.copy_from_slice(&opened);
            (did_of(&seed) == file.did).then_some(seed)
        };
        open().ok_or(Closed::NotForHere)
    }

    /// Held while a key is read and perhaps moved, so two processes starting together never see
    /// it halfway. Where a folder cannot be locked, reading goes on without.
    fn locked(&self) -> Option<SealedDirectoryLock> {
        let dir = std::fs::File::open(&self.dir).ok()?;
        dir.lock().ok()?;
        Some(SealedDirectoryLock(dir))
    }

    /// Replaces the identity's key with a new one. `hand_off` gets the old and new identities
    /// first, to sign and keep what leads peers from one to the other: once the key is replaced
    /// the old one can sign nothing. If anything fails, the old key stays.
    pub fn change_key(
        &self,
        id: &str,
        hand_off: impl FnOnce(&A2AIdentity, &A2AIdentity) -> Result<(), String>,
    ) -> Result<(A2AIdentity, A2AIdentity), KeyStoreError> {
        // Takes in a plaintext key left beside the sealed file, or says why it can't.
        self.load_seed(id)?;
        if let Some(why) = lock(&self.still_plaintext).clone() {
            return Err(KeyStoreError::Backend(format!(
                "the key was not changed, because it could not be encrypted here: {why}"
            )));
        }
        let _held = self.locked();
        // Read again under the lock, so two changes at once follow each other.
        let old = self
            .read_sealed(id)?
            .and_then(|file| self.unseal(id, &file).ok())
            .ok_or_else(|| {
                KeyStoreError::Backend("the key did not open again, so it was not changed".into())
            })?;
        let old = A2AIdentity::from_seed(old);
        let new = A2AIdentity::generate().map_err(KeyStoreError::Backend)?;
        let body = self.seal(id, new.ed25519_seed())?;
        let opens = serde_json::from_slice::<SealedFile>(&body)
            .is_ok_and(|file| self.unseal(id, &file).is_ok());
        if !opens {
            return Err(KeyStoreError::Backend(
                "the new key did not open once encrypted, so the old one was kept".into(),
            ));
        }
        hand_off(&old, &new).map_err(KeyStoreError::Backend)?;
        let path = self.sealed_path(id)?;
        private::replace(&self.dir, &path, &body)
            .map_err(|e| KeyStoreError::key_file(&path, format!("could not be written ({e})")))?;
        Ok((old, new))
    }

    fn bring_a_copy(&self, id: &str) -> Result<String, KeyStoreError> {
        Ok(format!(
            "put a copy of the key at {} with mode 600; it is encrypted to this machine and removed the next time the key is used",
            self.plain_path(id)?.display()
        ))
    }

    /// Encrypts the plaintext key found beside the sealed file and removes the plaintext once the
    /// sealed file is known to open. A key that cannot be encrypted stays where it is and still
    /// works: `Err` says why, and nothing was lost.
    fn take_in(
        &self,
        id: &str,
        seed: &[u8; 32],
        sealed: Option<&SealedFile>,
    ) -> Result<(), String> {
        self.keep(id, seed, sealed)?;
        let plain = self.plain_path(id).map_err(|e| e.to_string())?;
        private::wipe_and_remove(&plain)
            .map_err(|e| format!("{} could not be removed ({e})", plain.display()))
    }

    /// Makes the sealed file hold `seed`, and reads it back to be sure.
    fn keep(&self, id: &str, seed: &[u8; 32], sealed: Option<&SealedFile>) -> Result<(), String> {
        let opens = |file: &SealedFile| {
            self.unseal(id, file)
                .is_ok_and(|kept| same_seed(&kept, seed))
        };
        let path = self.sealed_path(id).map_err(|e| e.to_string())?;
        if !sealed.is_some_and(opens) {
            let body = self.seal(id, seed).map_err(|e| e.to_string())?;
            private::replace(&self.dir, &path, &body)
                .map_err(|e| format!("{} could not be written ({e})", path.display()))?;
        }
        let kept = self.read_sealed(id).map_err(|e| e.to_string())?;
        if !kept.as_ref().is_some_and(opens) {
            return Err(format!("{} did not keep the key", path.display()));
        }
        Ok(())
    }
}

/// The user id that owns the key's folder.
#[cfg(unix)]
fn os_user(dir: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(std::fs::metadata(dir).ok()?.uid().to_string())
}

#[cfg(not(unix))]
fn os_user(_dir: &Path) -> Option<String> {
    None
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

impl A2AKeyStore for SealedKeyStore {
    /// Never `None`: this store exists only for an identity that was kept here, so a missing key
    /// is a loss to repair, not a reason to make a new one.
    fn load_seed(&self, id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        let _held = self.locked();
        *lock(&self.still_plaintext) = None;
        let sealed = self.read_sealed(id)?;
        let sealed_path = self.sealed_path(id)?;
        let plain_path = self.plain_path(id)?;
        match read_key_file(&plain_path)? {
            Some(KeyFileContent::Key { seed, did }) => {
                if let Some(file) = sealed.as_ref().filter(|file| file.did != did) {
                    return Err(KeyStoreError::KeyConflict {
                        path: plain_path.display().to_string(),
                        identity_id: id.into(),
                        store: format!("{} ({})", self.backend_name(), sealed_path.display()),
                        file_did: did,
                        stored_did: file.did.clone(),
                    });
                }
                if let Err(why) = self.take_in(id, &seed, sealed.as_ref()) {
                    *lock(&self.still_plaintext) = Some(why);
                }
                Ok(Some(seed))
            }
            Some(KeyFileContent::Moved { moved_to }) => Err(KeyStoreError::key_file(
                &plain_path,
                format!("holds no key: it was moved to {moved_to}"),
            )),
            None => match sealed {
                Some(file) => self.unseal(id, &file).map(Some).map_err(|closed| {
                    match closed {
                        Closed::NoMachineId => KeyStoreError::key_file(&sealed_path, format!(
                            "could not be opened because this machine's {} could not be read. The file was left as it is; try again",
                            file.source
                        )),
                        Closed::NotForHere => KeyStoreError::kept_key_lost(&sealed_path, format!(
                            "holds the key for {} but does not open here: it was encrypted on another machine or for another OS user, this machine's {} changed, or the file is damaged. No new key was made. To fix it, {}",
                            file.did,
                            file.source,
                            self.bring_a_copy(id).unwrap_or_default()
                        )),
                    }
                }),
                None => Err(KeyStoreError::kept_key_lost(
                    &sealed_path,
                    format!(
                        "is missing: restore the canonical A2A key from a backup; no replacement was made. To restore it, {}",
                        self.bring_a_copy(id)?
                    ),
                )),
            },
        }
    }

    fn store_seed(&self, id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        let path = self.sealed_path(id)?;
        let stored = || KeyStoreError::AlreadyStored {
            identity_id: id.into(),
        };
        if exists(&self.plain_path(id)?) {
            return Err(stored());
        }
        let io = |e: std::io::Error| match e.kind() {
            std::io::ErrorKind::AlreadyExists => stored(),
            _ => KeyStoreError::key_file(&path, format!("could not be written ({e})")),
        };
        // The folder comes first because the key is encrypted to its owner. An empty one would
        // read as a lost key, so it goes again if the key is not kept.
        let made = private::make_dir(&self.dir).map_err(io)?;
        self.seal(id, seed)
            .and_then(|body| private::create_new(&self.dir, &path, &body).map_err(io))
            .inspect_err(|_| {
                if made {
                    let _ = std::fs::remove_dir(&self.dir);
                }
            })
    }

    fn put_back(&self, id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        let _held = self.locked();
        // Read again under the lock: another process may have changed it since it was found lost.
        let sealed = match self.read_sealed(id) {
            Err(KeyStoreError::KeptKeyLost { .. }) => None,
            read => read?,
        };
        let did = did_of(seed);
        if let Some(file) = sealed.as_ref().filter(|file| file.did != did) {
            return Err(KeyStoreError::key_file(
                &self.sealed_path(id)?,
                format!(
                    "holds the key for {}, so the copy of the key for {did} was not put in its place",
                    file.did
                ),
            ));
        }
        self.keep(id, seed, sealed.as_ref())
            .map_err(KeyStoreError::Backend)
    }

    fn delete_seed(&self, id: &str) -> Result<(), KeyStoreError> {
        for path in [self.plain_path(id)?, self.sealed_path(id)?] {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(KeyStoreError::key_file(
                        &path,
                        format!("could not be removed ({})", e.kind()),
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "sealed-file"
    }

    fn custody(&self, id: &str) -> KeyCustody {
        let path = self.key_file(id).unwrap_or_else(|| self.dir.clone());
        let plaintext = path.extension().is_some_and(|ext| ext == "json");
        KeyCustody {
            store: if plaintext {
                "plaintext-file"
            } else {
                self.backend_name()
            },
            location: path.display().to_string(),
            plaintext,
            readable_by: if plaintext {
                "any process running as this OS user (the file is mode 0600), and root"
            } else {
                "any process running as this OS user on this machine, and root; a copy of the file does not open elsewhere"
            },
            why: plaintext.then(|| {
                let why = lock(&self.still_plaintext).clone();
                format!(
                    "it is encrypted to this machine when the key is used{}",
                    why.map(|w| format!(", but that failed: {w}"))
                        .unwrap_or_default()
                )
            }),
        }
    }

    /// The plaintext file while there is one, else the encrypted one.
    fn key_file(&self, id: &str) -> Option<PathBuf> {
        let plain = self.plain_path(id).ok()?;
        if exists(&plain) {
            Some(plain)
        } else {
            self.sealed_path(id).ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn sealed_directory_lock_releases_with_a_copied_file_retained() {
        let dir = tempfile::tempdir().unwrap();
        let store = SealedKeyStore::with_machine_id(
            dir.path().to_path_buf(),
            Box::new(|_| Some("synthetic-machine".into())),
        );
        let owner = store.locked().unwrap();
        let copy = owner.0.try_clone().unwrap();
        let observer = std::fs::File::open(dir.path()).unwrap();
        assert!(matches!(
            observer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        let independent = tempfile::tempdir().unwrap();
        let other_store = SealedKeyStore::with_machine_id(
            independent.path().to_path_buf(),
            Box::new(|_| Some("synthetic-other-machine".into())),
        );
        let other = other_store.locked().unwrap();
        drop(other);
        drop(owner);
        observer.try_lock().unwrap();
        drop(copy);
        let contender = std::fs::File::open(dir.path()).unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        observer.unlock().unwrap();
        // Prove release nonblockingly before asking the store for another blocking lock.
        let successor = store.locked().unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(successor);
        contender.try_lock().unwrap();
        contender.unlock().unwrap();
    }

    #[test]
    fn the_platform_uuid_is_read_from_ioreg_and_nothing_else_passes_for_one() {
        let out = "  {\n    \"IOPlatformSerialNumber\" = \"SYNTH\"\n    \"IOPlatformUUID\" = \"1234-ABCD\"\n  }";
        assert_eq!(platform_uuid(out).as_deref(), Some("1234-ABCD"));
        assert_eq!(platform_uuid("no such line"), None);
    }
}
