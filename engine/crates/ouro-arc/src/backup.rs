//! Online backups of the live SQLite WAL database (`state/ouro.db`), taken while the daemon
//! keeps reading and writing it.
//!
//! [`ArcStore::backup_to`] copies the database with SQLite's `VACUUM INTO`, run on a read-only
//! connection of its own. That is one read transaction, so writers carry on (WAL mode) and the
//! copy is one consistent moment, with every row id, the schema version (`user_version`) and
//! the full-text index kept. The copy is a single file with no `-wal` or `-shm` beside it. It
//! is written to a hidden temporary file next to the destination, checked with
//! `PRAGMA integrity_check`, flushed to disk and hashed (SHA-256), and only then renamed into
//! place, so the destination either holds a verified backup or does not exist. Copying
//! `ouro.db` with `cp` while the daemon writes can miss the WAL or catch a page mid-write.
//!
//! [`ArcStore::online_backup`] names each backup by its UTC time in `state/backups/` and keeps
//! the newest `keep` of them.

use crate::error::{ArcError, Result, io_err};
use crate::retention::disown;
use crate::schedule::utc_from_ms;
use crate::store::{ArcStore, SQLITE_BUSY_TIMEOUT};
use ouro_core::{Clock, OsRng, SystemClock, private_files, random_hex};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

/// How many backups [`ArcStore::online_backup`] keeps when the caller does not say.
pub const DEFAULT_BACKUP_KEEP: usize = 7;
/// The most backups [`ArcStore::online_backup`] keeps.
pub const MAX_BACKUP_KEEP: usize = 100;
/// The folder beside `ouro.db` that [`ArcStore::online_backup`] writes to
/// (`<bundle>/state/backups`).
pub const BACKUPS_DIR: &str = "backups";

const NAME_PREFIX: &str = "ouro-";
const NAME_SUFFIX: &str = "Z.db";
/// `YYYYMMDDTHHMMSS.mmm`, between [`NAME_PREFIX`] and [`NAME_SUFFIX`].
const STAMP_LEN: usize = 19;
const TEMP_MARKER: &str = ".tmp-";
/// A backup's temporary file this old was left by a backup that was interrupted.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);
/// Problems `PRAGMA integrity_check` lists before it stops.
const MAX_INTEGRITY_PROBLEMS: usize = 5;
/// The files of one SQLite database: the database itself and its journals.
const SQLITE_FILE_SUFFIXES: &[&str] = &["", "-wal", "-shm", "-journal"];

/// One backup at a time in this process, so two never take the same name or prune each other.
static BACKUP_LOCK: Mutex<()> = Mutex::new(());

/// What [`ArcStore::backup_to`] wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupReceipt {
    /// The backup file, as an absolute path.
    pub path: PathBuf,
    /// Its size in bytes.
    pub bytes: u64,
    /// The SHA-256 of its bytes, in lowercase hex.
    pub sha256: String,
    /// `PRAGMA integrity_check` returned `ok` for the copy before it was renamed into place.
    /// Always `true`: a copy that fails the check is deleted and returned as an error.
    pub integrity_ok: bool,
    /// When the copy was taken, in Unix epoch milliseconds.
    pub created_at_ms: u64,
}

/// What [`ArcStore::online_backup`] wrote and removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OnlineBackupReceipt {
    #[serde(flatten)]
    pub backup: BackupReceipt,
    /// The most backups the folder keeps, the new one included.
    pub keep: usize,
    /// Files removed, oldest first: backups beyond `keep`, and temporary files an interrupted
    /// backup left behind.
    pub pruned: Vec<PathBuf>,
    /// Files that could not be removed, each with the reason. Empty when every removal worked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub prune_errors: Vec<String>,
}

impl ArcStore {
    /// Writes a verified copy of the live database to `dest`, a new file, while every other
    /// connection keeps reading and writing.
    ///
    /// Refuses a `dest` with a `..` component, one that names the live database or one of its
    /// `-wal`, `-shm` or `-journal` files, and any path that already exists: a backup never
    /// replaces a file. Creates `dest`'s folder if needed. A copy that fails
    /// `PRAGMA integrity_check` is deleted and returned as an error.
    pub fn backup_to(&self, dest: &Path) -> Result<BackupReceipt> {
        self.backup_to_at(dest, SystemClock.now_ms())
    }

    /// [`Self::backup_to`], recording `now_ms` as the time the copy was taken.
    pub fn backup_to_at(&self, dest: &Path, now_ms: u64) -> Result<BackupReceipt> {
        let _one_at_a_time = lock_backups();
        self.write_backup(dest, now_ms)
    }

    /// The folder [`Self::online_backup`] writes to: `backups/` beside the database file.
    pub fn backups_dir(&self) -> PathBuf {
        self.path().with_file_name(BACKUPS_DIR)
    }

    /// Backs up the live database to `ouro-<UTC time>.db` in [`Self::backups_dir`] (for a
    /// bundle, `state/backups/`), then removes the oldest backups there so at most `keep`
    /// (1 to [`MAX_BACKUP_KEEP`]) remain, the new one always among them.
    ///
    /// Only files named the way this writes them are removed, together with temporary files an
    /// interrupted backup left more than an hour ago. Nothing is removed when the backup fails.
    pub fn online_backup(&self, keep: usize) -> Result<OnlineBackupReceipt> {
        self.online_backup_at(keep, SystemClock.now_ms())
    }

    /// [`Self::online_backup`] at `now_ms`, which also names the file (a millisecond later for
    /// each name already taken).
    pub fn online_backup_at(&self, keep: usize, now_ms: u64) -> Result<OnlineBackupReceipt> {
        if !(1..=MAX_BACKUP_KEEP).contains(&keep) {
            return Err(ArcError::Invalid {
                what: "backup keep",
                detail: format!(
                    "{keep}: keep 1 to {MAX_BACKUP_KEEP} backups (default {DEFAULT_BACKUP_KEEP})"
                ),
            });
        }
        let _one_at_a_time = lock_backups();
        let dir = self.backups_dir();
        private_files::create_dir(&dir).map_err(|e| io_err(&dir, e))?;
        let dest = unused_backup_path(&dir, now_ms)?;
        let backup = self.write_backup(&dest, now_ms)?;
        let (pruned, prune_errors) = prune(&dir, &backup.path, keep);
        Ok(OnlineBackupReceipt {
            backup,
            keep,
            pruned,
            prune_errors,
        })
    }

    /// Copies, checks, flushes and hashes into a temporary file, then renames it to `dest`.
    /// The caller holds [`BACKUP_LOCK`].
    fn write_backup(&self, dest: &Path, now_ms: u64) -> Result<BackupReceipt> {
        let dest = self.checked_destination(dest)?;
        let (dir, name) = dir_and_name(&dest)?;
        let pending =
            Pending::new(dir.join(format!(".{name}{TEMP_MARKER}{}", random_hex(&OsRng, 8))));
        // Best effort: a frozen writer shouldn't stop the backup.
        let _ = self.take_in_pause();
        copy_live(self.path(), pending.path())?;
        check_integrity(pending.path())?;
        disown(pending.path())?;
        flush(pending.path())?;
        let (bytes, sha256) = digest(pending.path())?;
        pending.persist(&dest)?;
        Ok(BackupReceipt {
            path: dest,
            bytes,
            sha256,
            integrity_ok: true,
            created_at_ms: now_ms,
        })
    }

    /// `dest` as an absolute path whose folder exists, or why it may not hold a backup.
    fn checked_destination(&self, dest: &Path) -> Result<PathBuf> {
        let refuse = |detail: String| ArcError::Invalid {
            what: "backup destination",
            detail,
        };
        let shown = dest.display();
        if dest.components().any(|c| c == Component::ParentDir) {
            return Err(refuse(format!(
                "`{shown}` has a `..` component; name the backup file directly"
            )));
        }
        let absolute = std::path::absolute(dest).map_err(|e| io_err(dest, e))?;
        if absolute.to_str().is_none() {
            return Err(refuse(format!(
                "`{shown}` is not valid UTF-8, which SQLite needs for a file name"
            )));
        }
        let (dir, name) = dir_and_name(&absolute)?;
        let live = self.path();
        // A folder that does not exist yet cannot hold the live database.
        if dir.is_dir() && is_database_file_name(name, live) && same_dir(dir, live)? {
            return Err(refuse(format!(
                "`{shown}` is the live database or one of its journals; write the backup to a \
                 new file, such as one in state/backups/"
            )));
        }
        // Also catches the live database reached through a link or another letter case.
        if fs::symlink_metadata(&absolute).is_ok() {
            return Err(refuse(format!(
                "`{shown}` already exists; a backup never replaces a file"
            )));
        }
        private_files::create_dir(dir).map_err(|e| io_err(dir, e))?;
        Ok(absolute)
    }
}

pub(crate) fn lock_backups() -> MutexGuard<'static, ()> {
    BACKUP_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn dir_and_name(path: &Path) -> Result<(&Path, &str)> {
    match (path.parent(), path.file_name().and_then(|n| n.to_str())) {
        (Some(dir), Some(name)) => Ok((dir, name)),
        _ => Err(ArcError::Invalid {
            what: "backup destination",
            detail: format!("`{}` does not name a file", path.display()),
        }),
    }
}

/// Whether `name` is the file name of `live` or of one of its journals, ignoring case.
fn is_database_file_name(name: &str, live: &Path) -> bool {
    let Some(live_name) = live.file_name().and_then(|n| n.to_str()) else {
        // A name SQLite could not have opened; refuse the whole folder rather than guess.
        return true;
    };
    let name = name.to_lowercase();
    SQLITE_FILE_SUFFIXES
        .iter()
        .any(|suffix| name == format!("{live_name}{suffix}").to_lowercase())
}

/// Whether `dir` is the folder holding `live`, ignoring case (macOS and Windows disks).
fn same_dir(dir: &Path, live: &Path) -> Result<bool> {
    let live_dir = match live.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let dir = fs::canonicalize(dir).map_err(|e| io_err(dir, e))?;
    let live_dir = fs::canonicalize(live_dir).map_err(|e| io_err(live_dir, e))?;
    Ok(dir.to_string_lossy().to_lowercase() == live_dir.to_string_lossy().to_lowercase())
}

/// Copies one consistent moment of `live` into the new file `out` with `VACUUM INTO`, on a
/// read-only connection of its own: a read transaction, so writers carry on in WAL mode.
fn copy_live(live: &Path, out: &Path) -> Result<()> {
    let target = out.to_str().ok_or_else(|| ArcError::Invalid {
        what: "backup destination",
        detail: format!(
            "`{}` is not valid UTF-8, which SQLite needs for a file name",
            out.display()
        ),
    })?;
    let conn = Connection::open_with_flags(
        live,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    // `VACUUM INTO` accepts an empty file, and leaves its mode alone.
    private_files::create_file(out).map_err(|e| io_err(out, e))?;
    conn.execute("VACUUM INTO ?1", [target])?;
    conn.close().map_err(|(_, e)| ArcError::from(e))
}

/// Runs `PRAGMA integrity_check` on the copy, read-only so its bytes stay as written.
fn check_integrity(db: &Path) -> Result<()> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    let found: Vec<String> = {
        let mut stmt =
            conn.prepare(&format!("PRAGMA integrity_check({MAX_INTEGRITY_PROBLEMS})"))?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    conn.close().map_err(|(_, e)| ArcError::from(e))?;
    if found == ["ok"] {
        return Ok(());
    }
    Err(ArcError::Invalid {
        what: "backup copy",
        detail: format!(
            "PRAGMA integrity_check found: {}; the copy was deleted, so the live database may \
             be damaged",
            found.join("; ")
        ),
    })
}

/// Flushes `path` to disk. Opened for writing because Windows flushes only a writable handle.
fn flush(path: &Path) -> Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(|e| io_err(path, e))
}

/// The size and SHA-256 (lowercase hex) of `path`, read in chunks.
fn digest(path: &Path) -> Result<(u64, String)> {
    let mut file = fs::File::open(path).map_err(|e| io_err(path, e))?;
    let mut hasher = Sha256::new();
    let bytes = std::io::copy(&mut file, &mut hasher).map_err(|e| io_err(path, e))?;
    let sha256 = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((bytes, sha256))
}

/// A temporary file, deleted with any journal SQLite left beside it unless it is persisted.
struct Pending {
    path: PathBuf,
    persisted: bool,
}

impl Pending {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            persisted: false,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Renames the file to `dest`, then flushes the folder so the rename survives a crash.
    fn persist(mut self, dest: &Path) -> Result<()> {
        fs::rename(&self.path, dest).map_err(|e| io_err(dest, e))?;
        self.persisted = true;
        sync_parent(dest)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.persisted {
            return;
        }
        for suffix in SQLITE_FILE_SUFFIXES {
            let mut name = self.path.clone().into_os_string();
            name.push(suffix);
            let _ = fs::remove_file(PathBuf::from(name));
        }
    }
}

/// Flushes the folder holding `path`, so a rename into it survives a crash. Unix only: the
/// standard library cannot open a folder for flushing on Windows.
fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        if let Some(dir) = path.parent() {
            fs::File::open(dir)
                .and_then(|handle| handle.sync_all())
                .map_err(|e| io_err(dir, e))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// `ouro-20261214T103000.123Z.db`: the UTC time, sorting as text in time order, with no
/// character any disk refuses.
fn backup_name(ms: u64) -> String {
    let t = utc_from_ms(ms);
    format!(
        "{NAME_PREFIX}{:04}{:02}{:02}T{:02}{:02}{:02}.{:03}{NAME_SUFFIX}",
        t.year,
        t.month,
        t.day,
        t.hour,
        t.minute,
        t.second,
        ms % 1000
    )
}

/// Whether `name` is one [`backup_name`] writes.
fn is_backup_name(name: &str) -> bool {
    name.strip_prefix(NAME_PREFIX)
        .and_then(|rest| rest.strip_suffix(NAME_SUFFIX))
        .is_some_and(|stamp| {
            stamp.len() == STAMP_LEN
                && stamp.bytes().enumerate().all(|(i, b)| match i {
                    8 => b == b'T',
                    15 => b == b'.',
                    _ => b.is_ascii_digit(),
                })
        })
}

/// Whether `name` is a backup's temporary file (`.ouro-<time>Z.db.tmp-<hex>`) or a journal
/// SQLite left beside one.
fn is_backup_temp_name(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|rest| rest.split_once(TEMP_MARKER))
        .is_some_and(|(base, _)| is_backup_name(base))
}

/// The backup name for `now_ms` in `dir`, a millisecond later for each name already taken.
fn unused_backup_path(dir: &Path, now_ms: u64) -> Result<PathBuf> {
    (0..1_000u64)
        .map(|later| dir.join(backup_name(now_ms.saturating_add(later))))
        .find(|path| fs::symlink_metadata(path).is_err())
        .ok_or_else(|| ArcError::Invalid {
            what: "backup destination",
            detail: format!(
                "`{}` already holds a backup for every millisecond of the second from {now_ms}",
                dir.display()
            ),
        })
}

/// Removes the oldest backups in `dir` so at most `keep` remain, never `newest` (the one just
/// written), and temporary files an interrupted backup left there. Returns what was removed,
/// oldest first, and what could not be.
fn prune(dir: &Path, newest: &Path, keep: usize) -> (Vec<PathBuf>, Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            return (
                Vec::new(),
                vec![format!("could not list {}: {e}", dir.display())],
            );
        }
    };
    let now = SystemTime::now();
    let mut older = Vec::new();
    let mut stale = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        // Not followed through links: only regular files are ever removed.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if is_backup_name(name) {
            if newest.file_name() != Some(file_name.as_os_str()) {
                older.push(entry.path());
            }
        } else if is_backup_temp_name(name) && is_stale(&meta, now) {
            stale.push(entry.path());
        }
    }
    // Backup names sort in time order.
    older.sort();
    stale.sort();
    let excess = older.len().saturating_sub(keep.saturating_sub(1));
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    for path in older.into_iter().take(excess).chain(stale) {
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(e) => errors.push(format!("could not remove {}: {e}", path.display())),
        }
    }
    (removed, errors)
}

fn is_stale(meta: &fs::Metadata, now: SystemTime) -> bool {
    meta.modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age >= STALE_TEMP_AGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_names_are_utc_time_and_sort_in_time_order() {
        assert_eq!(backup_name(0), "ouro-19700101T000000.000Z.db");
        assert_eq!(
            backup_name(1_797_244_200_123),
            "ouro-20261214T103000.123Z.db"
        );
        let mut names: Vec<String> = [1_797_244_200_123, 999, 1_797_244_200_124, 86_400_000]
            .into_iter()
            .map(backup_name)
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "ouro-19700101T000000.999Z.db",
                "ouro-19700102T000000.000Z.db",
                "ouro-20261214T103000.123Z.db",
                "ouro-20261214T103000.124Z.db",
            ]
        );
    }

    #[test]
    fn only_names_this_module_writes_count_as_backups_or_their_temporary_files() {
        assert!(is_backup_name("ouro-20261214T103000.123Z.db"));
        for other in [
            "ouro.db",
            "ouro-20261214T103000.123Z.db.bak",
            "ouro-20261214T103000Z.db",
            "ouro-20261214X103000.123Z.db",
            "ouro-2026121aT103000.123Z.db",
            "ouro-20261214T103000,123Z.db",
            "notes-20261214T103000.123Z.db",
            "OURO-20261214T103000.123Z.db",
        ] {
            assert!(!is_backup_name(other), "{other}");
        }
        assert!(is_backup_temp_name(
            ".ouro-20261214T103000.123Z.db.tmp-0123456789abcdef"
        ));
        assert!(is_backup_temp_name(
            ".ouro-20261214T103000.123Z.db.tmp-0123456789abcdef-journal"
        ));
        for other in [
            "ouro-20261214T103000.123Z.db.tmp-01",
            ".ouro-20261214T103000.123Z.db",
            ".notes.db.tmp-01",
            ".tmp-01",
        ] {
            assert!(!is_backup_temp_name(other), "{other}");
        }
    }

    #[test]
    fn database_file_names_include_the_journals_in_any_case() {
        let live = Path::new("state").join("ouro.db");
        for name in [
            "ouro.db",
            "ouro.db-wal",
            "ouro.db-shm",
            "ouro.db-journal",
            "OURO.DB",
        ] {
            assert!(is_database_file_name(name, &live), "{name}");
        }
        for name in ["ouro.db.bak", "ouro-20261214T103000.123Z.db", "other.db"] {
            assert!(!is_database_file_name(name, &live), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn beside_a_live_database_whose_name_is_not_utf8_every_name_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let live = Path::new("state").join(std::ffi::OsStr::from_bytes(b"ouro-\xff.db"));
        assert!(is_database_file_name("backup.db", &live));
    }

    #[test]
    fn a_live_database_named_without_a_folder_is_in_the_working_folder() {
        assert!(same_dir(Path::new("."), Path::new("ouro.db")).unwrap());
        assert!(!same_dir(Path::new("src"), Path::new("ouro.db")).unwrap());
    }
}
