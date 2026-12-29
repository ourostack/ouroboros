//! `bundle-meta.json` engine marker, rollback to v1, and the `state/` git-ignore guard.

use crate::error::{ArcError, Result, io_err};
use crate::store::bundle_db_path;
use crate::util::{pretty_json, write_atomic};
use serde_json::{Map, Value};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const ENGINE_V2: &str = "rust-v2";
/// Only ever locked, never read. It stays, since a new one would be another lock.
const SAVES_LOCK: &str = "bundle-sync.lock";
pub(crate) const META_FILE: &str = "bundle-meta.json";
pub(crate) const MIGRATIONS_KEY: &str = "migrations";
pub(crate) const ARC_IMPORT_KEY: &str = "arcV1Import";

pub(crate) fn meta_path(bundle_dir: &Path) -> PathBuf {
    bundle_dir.join(META_FILE)
}

pub(crate) fn read_meta(path: &Path) -> Result<Map<String, Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(io_err(path, e)),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(ArcError::BundleMeta {
            path: path.to_path_buf(),
            detail: "top level is not a JSON object".into(),
        }),
        Err(e) => Err(ArcError::BundleMeta {
            path: path.to_path_buf(),
            detail: e.to_string(),
        }),
    }
}

/// Opens the lock that keeps saves out while bundle sync has git replace files. Sync takes it
/// alone, and every save shares it.
pub fn saves_lock(bundle_dir: &Path) -> std::io::Result<File> {
    let state = bundle_dir.join("state");
    std::fs::create_dir_all(&state)?;
    let mut open = File::options();
    open.create(true).write(true).truncate(false);
    open.open(state.join(SAVES_LOCK))
}

/// How long a save that someone asked for waits. A merge replaces files within seconds.
// 30 s: slugger-mini-ouroboros-4113 2026-12-29, so that a git that hangs holds up nobody for long; guess, not measured
const SAVES_WAIT: Duration = Duration::from_secs(30);

/// Waits until bundle sync isn't replacing files, and keeps it from starting until the result is
/// dropped. Take it before you read a file you will write back, or the save undoes what sync put
/// there meanwhile. Git compares a file with what it expects and then replaces it, so a file
/// renamed into place between the two would be gone.
///
/// `Ok(None)` when sync never ran here, and when this system can't lock: then the save goes on.
/// An error says that sync is still at it, and nothing may be saved.
pub fn saving(bundle_dir: &Path) -> std::io::Result<Option<File>> {
    let since = Instant::now();
    loop {
        match saving_now(bundle_dir) {
            Err(_) if since.elapsed() < SAVES_WAIT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            done => return done,
        }
    }
}

/// [`saving`] for one that the daemon can make later: an error at once while sync replaces files.
/// So a merge holds up neither its start nor its stop.
pub fn saving_now(bundle_dir: &Path) -> std::io::Result<Option<File>> {
    let Ok(lock) = File::open(bundle_dir.join("state").join(SAVES_LOCK)) else {
        return Ok(None);
    };
    match lock.try_lock_shared() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Err(std::io::Error::other(
            "bundle sync is replacing the bundle's files, so nothing was saved. Try again in a moment; if it goes on, look for a `git` that hangs in the bundle",
        )),
        Err(TryLockError::Error(_)) => Ok(None),
    }
}

/// Writes only when the bytes would change, so an idempotent re-run touches nothing.
pub(crate) fn write_meta(path: &Path, meta: Map<String, Value>) -> Result<()> {
    let text = pretty_json(&Value::Object(meta))?;
    if std::fs::read_to_string(path).ok().as_deref() == Some(text.as_str()) {
        return Ok(());
    }
    write_atomic(path, text.as_bytes())
}

/// Updates `bundle-meta.json`'s `runtimeVersion` to `version` while preserving every existing
/// field. Returns `Ok(true)` when the file was written and `Ok(false)` when already up to date
/// or while bundle sync replaces files.
pub fn update_bundle_runtime_version(bundle_dir: &Path, version: &str) -> Result<bool> {
    let version = version.trim();
    if version.is_empty() {
        return Ok(false);
    }
    // The next start does it too.
    let Ok(_saving) = saving_now(bundle_dir) else {
        return Ok(false);
    };
    let path = meta_path(bundle_dir);
    let existed = path.is_file();
    let mut meta = read_meta(&path)?;
    if existed && meta.get("runtimeVersion").and_then(Value::as_str) == Some(version) {
        return Ok(false);
    }
    meta.insert("runtimeVersion".into(), Value::String(version.to_string()));
    write_meta(&path, meta)?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq)]
pub struct RollbackReceipt {
    /// The engine marker restored into `bundle-meta.json` (`None`: the key was absent in v1).
    pub restored_engine: Option<Value>,
    /// Bundle-relative names of the database files removed.
    pub removed: Vec<String>,
}

/// RFC rollback contract: switch the `bundle-meta.json` engine marker back to the v1 value and
/// delete `state/ouro.db` with its `-wal`/`-shm`. Original v1 files are never touched; export
/// snapshots first if v2-only records should stay reviewable. Close every [`crate::ArcStore`]
/// on the bundle before calling (Windows cannot delete an open database).
pub fn rollback_to_v1(bundle_dir: &Path) -> Result<RollbackReceipt> {
    let _saving = saving(bundle_dir).map_err(|e| io_err(bundle_dir, e))?;
    let path = meta_path(bundle_dir);
    let mut meta = read_meta(&path)?;
    let mut restored = None;
    if meta.get("engine").and_then(Value::as_str) == Some(ENGINE_V2) {
        match meta.remove("previousEngine") {
            Some(prev) if !prev.is_null() => {
                meta.insert("engine".into(), prev.clone());
                restored = Some(prev);
            }
            _ => {
                meta.remove("engine");
            }
        }
        if let Some(Value::Object(m)) = meta.get_mut(MIGRATIONS_KEY) {
            m.remove(ARC_IMPORT_KEY);
            if m.is_empty() {
                meta.remove(MIGRATIONS_KEY);
            }
        }
        write_meta(&path, meta)?;
    }
    let db = bundle_db_path(bundle_dir);
    let mut removed = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let mut name = db.as_os_str().to_os_string();
        name.push(suffix);
        let file = PathBuf::from(name);
        match std::fs::remove_file(&file) {
            Ok(()) => removed.push(format!(
                "state/{}",
                file.file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default()
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err(&file, e)),
        }
    }
    Ok(RollbackReceipt {
        restored_engine: restored,
        removed,
    })
}

/// Verifies `<bundle>/.gitignore` ignores `state/` (and so `state/ouro.db*`). Bundle sync must
/// not be enabled unless this passes. Understands `state`, `state/`, `/state/`, `state/*`,
/// `state/**` and `**/state`, later rules overriding earlier ones; a rule that re-includes a
/// path under `state/` is refused because it could expose the live WAL database.
pub fn assert_state_ignored(bundle_dir: &Path) -> Result<()> {
    let path = bundle_dir.join(".gitignore");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ArcError::StateNotIgnored {
                detail: "no .gitignore in the bundle".into(),
            });
        }
        Err(e) => return Err(io_err(&path, e)),
    };
    let mut ignored = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (negated, pattern) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let pattern = pattern.trim_start_matches('/').trim_end_matches('/');
        let covers_state = matches!(
            pattern,
            "state" | "state/*" | "state/**" | "**/state" | "**/state/**"
        );
        if covers_state {
            ignored = !negated;
        } else if negated && pattern.starts_with("state/") {
            return Err(ArcError::StateNotIgnored {
                detail: format!("`{line}` re-includes a path under state/"),
            });
        }
    }
    if ignored {
        Ok(())
    } else {
        Err(ArcError::StateNotIgnored {
            detail: ".gitignore has no rule ignoring `state/`".into(),
        })
    }
}
