//! Durable restart-safe A2A replay seen-ledger (`mid:<senderDid>:<id>`).
//!
//! Persists each seen key as its own SHA-256-named JSON file under a private `0700` directory
//! and reloads all entries on startup so restarting the sense NEVER reopens a replay window.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

pub const SEEN_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000 + 2 * 60 * 1000;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub trait SeenLedger: Send + Sync {
    fn is_seen(&self, key: &str) -> bool;
    fn mark_seen(&self, key: &str, now_ms: u64);
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Default)]
pub struct MemorySeenLedger {
    keys: Mutex<HashSet<String>>,
}

impl SeenLedger for MemorySeenLedger {
    fn is_seen(&self, key: &str) -> bool {
        !key.is_empty() && lock(&self.keys).contains(key)
    }

    fn mark_seen(&self, key: &str, _now_ms: u64) {
        if !key.is_empty() {
            lock(&self.keys).insert(key.into());
        }
    }

    fn len(&self) -> usize {
        lock(&self.keys).len()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeenRecord {
    nonce: String,
    marked_at_ms: u64,
}

fn key_filename(key: &str) -> String {
    let hex: String = Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{hex}.json")
}

/// Append-only per-nonce file ledger that survives restarts and rejects insecure Unix modes.
pub struct FileSeenLedger {
    dir: PathBuf,
    cache: Mutex<HashMap<String, (u64, PathBuf)>>,
}

impl FileSeenLedger {
    pub fn open(dir: &Path, now_ms: u64) -> io::Result<Self> {
        ensure_private_dir(dir)?;
        let ledger = Self {
            dir: dir.to_path_buf(),
            cache: Mutex::new(HashMap::new()),
        };
        ledger.load_existing()?;
        ledger.prune_expired(now_ms);
        Ok(ledger)
    }

    fn load_existing(&self) -> io::Result<()> {
        let mut cache = lock(&self.cache);
        for entry in std::fs::read_dir(&self.dir)?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(rec) = serde_json::from_str::<SeenRecord>(&text) else {
                continue;
            };
            if !rec.nonce.is_empty() {
                cache.insert(rec.nonce, (rec.marked_at_ms, path));
            }
        }
        Ok(())
    }

    pub fn prune_expired(&self, now_ms: u64) -> usize {
        let mut cache = lock(&self.cache);
        let mut pruned = 0usize;
        let expired: Vec<(String, PathBuf)> = cache
            .iter()
            .filter(|(_, (marked_at, _))| now_ms.saturating_sub(*marked_at) > SEEN_RETENTION_MS)
            .map(|(k, (_, p))| (k.clone(), p.clone()))
            .collect();
        for (k, path) in expired {
            let _ = std::fs::remove_file(&path);
            cache.remove(&k);
            pruned += 1;
        }
        pruned
    }
}

impl SeenLedger for FileSeenLedger {
    fn is_seen(&self, key: &str) -> bool {
        !key.is_empty() && lock(&self.cache).contains_key(key)
    }

    fn mark_seen(&self, key: &str, now_ms: u64) {
        if key.is_empty() {
            return;
        }
        let mut cache = lock(&self.cache);
        if cache.contains_key(key) {
            return;
        }
        let path = self.dir.join(key_filename(key));
        let rec = SeenRecord {
            nonce: key.into(),
            marked_at_ms: now_ms,
        };
        if let Ok(body) = serde_json::to_string(&rec) {
            let _ = std::fs::write(&path, format!("{body}\n"));
        }
        cache.insert(key.into(), (now_ms, path));
    }

    fn len(&self) -> usize {
        lock(&self.cache).len()
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let meta = std::fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "seen ledger path must be a real directory, not a symlink",
            ));
        }
        if (meta.mode() & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "seen ledger directory must not be accessible to group or others (mode 0700 required)",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}
