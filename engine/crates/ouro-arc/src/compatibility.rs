//! The databases an installation has opened, including bundles outside the default folder.
//! Register before migration, under the same lock held while replacing an engine.

use crate::SCHEMA_VERSION;
use crate::error::{ArcError, Result, io_err};
use crate::store::{OpenPhase, OpenWait, SQLITE_BUSY_TIMEOUT};
use ouro_core::private_files;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

// #5030, 2026-12-31: every release before tracking uses schema 7.
// This is the upper bound for unregistered legacy databases, not a release schema.
const LEGACY_SCHEMA: u32 = 7;
/// #5030, Ouroboros, 2026-12-31: three times what an opening may take, so putting a failed build
/// back outwaits daemons that open their databases meanwhile. A judgment, not a measurement.
const REPLACE_WAIT: Duration = Duration::from_secs(3 * SQLITE_BUSY_TIMEOUT.as_secs());
const PREFIX: &[u8] = b"\x1eouro-v2-schema:";
static INSTALLATION: OnceLock<Installation> = OnceLock::new();

const fn schema_stamp() -> [u8; 27] {
    let mut stamp = *b"\x1eouro-v2-schema:0000000000\x1e";
    let mut version = SCHEMA_VERSION;
    let mut at = stamp.len() - 2;
    let mut digits = 0;
    while digits < 10 {
        stamp[at] = b'0' + (version % 10) as u8;
        version /= 10;
        at -= 1;
        digits += 1;
    }
    stamp
}

static STAMP: [u8; 27] = schema_stamp();

/// Separate from the build record so older releases can still read that record.
pub fn stamp() -> &'static [u8] {
    std::hint::black_box(&STAMP)
}

/// Reads the engine as data; a downloaded replacement is never executed.
pub fn supported_schema(program: &Path) -> Result<Option<u32>> {
    let file = File::open(program).map_err(|e| io_err(program, e))?;
    let mut reader = BufReader::new(file);
    let mut record = vec![0x1e];
    let mut found = None;
    while reader
        .read_until(0x1e, &mut record)
        .map_err(|e| io_err(program, e))?
        > 0
    {
        if record.len() == STAMP.len()
            && let Some(body) = record
                .strip_prefix(PREFIX)
                .and_then(|s| s.strip_suffix(b"\x1e"))
        {
            let version = std::str::from_utf8(body)
                .ok()
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or_else(|| invalid("the engine's database compatibility record is invalid"))?;
            if found.replace(version).is_some() {
                return Err(invalid(
                    "the engine has more than one database compatibility record",
                ));
            }
        }
        // unseen: reset the binary scanner's scratch buffer; no output or schema result is shortened.
        record.truncate(1);
    }
    Ok(found)
}

fn invalid(detail: impl Into<String>) -> ArcError {
    ArcError::Invalid {
        what: "database compatibility",
        detail: detail.into(),
    }
}

/// Machine-scoped bookkeeping for one launch path; it contains paths, never database contents.
#[derive(Clone)]
pub struct Installation {
    program: PathBuf,
    registry: PathBuf,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    program: PathBuf,
    untracked_schema: u32,
    databases: BTreeSet<PathBuf>,
    #[serde(default)]
    prepared_schema: Option<u32>,
}

/// Held across either migration or the entire binary swap.
pub struct Guard {
    _lock: File,
    prepared: Option<(Installation, Registry)>,
}

impl Guard {
    /// Only after every binary and kept file is in place, while migrations remain excluded.
    pub fn commit(&mut self) -> Result<()> {
        if let Some((installation, registry)) = &self.prepared {
            installation.save(registry)?;
        }
        self.prepared = None;
        Ok(())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // A forked child can retain a duplicate after this scope closes its own handle.
        if let Err(error) = self._lock.unlock() {
            eprintln!(
                "Could not explicitly release the database compatibility lock: {error}. Closing its handle; retry if another operation reports contention."
            );
        }
    }
}

impl Installation {
    pub fn new(program: &Path, state: &Path) -> Result<Self> {
        let parent = program
            .parent()
            .ok_or_else(|| invalid("the engine has no parent folder"))?;
        let parent = std::fs::canonicalize(parent).map_err(|e| io_err(parent, e))?;
        let program = parent.join(
            program
                .file_name()
                .ok_or_else(|| invalid("the engine has no name"))?,
        );
        let program = match std::fs::canonicalize(&program) {
            Ok(path) => path,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => program,
            Err(e) => return Err(io_err(&program, e)),
        };
        // The installer replaces ASCII engine names with their lowercase spelling.
        #[cfg(windows)]
        let program = program.with_file_name(
            program
                .file_name()
                .ok_or_else(|| invalid("the engine has no name"))?
                .to_ascii_lowercase(),
        );
        let key = format!(
            "{:x}",
            Sha256::digest(program.as_os_str().as_encoded_bytes())
        );
        Ok(Self {
            program,
            registry: state.join(format!("{key}.json")),
        })
    }

    fn lock(&self) -> Result<Guard> {
        let parent = self
            .registry
            .parent()
            .ok_or_else(|| invalid("the registry has no folder"))?;
        private_files::create_dir(parent).map_err(|e| io_err(parent, e))?;
        let path = self.registry.with_extension("lock");
        let file = private_files::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| io_err(&path, e))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(ArcError::CompatibilityBusy),
            Err(std::fs::TryLockError::Error(error)) => return Err(io_err(&path, error)),
        }
        Ok(Guard {
            _lock: file,
            prepared: None,
        })
    }

    fn read(&self, baseline: u32) -> Result<Registry> {
        let file = match File::open(&self.registry) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Registry {
                    program: self.program.clone(),
                    untracked_schema: baseline,
                    databases: BTreeSet::new(),
                    prepared_schema: None,
                });
            }
            Err(e) => return Err(io_err(&self.registry, e)),
        };
        let registry: Registry = serde_json::from_reader(file)?;
        if registry.program != self.program {
            return Err(invalid(
                "the database registry belongs to a different engine path",
            ));
        }
        Ok(registry)
    }

    fn save(&self, registry: &Registry) -> Result<()> {
        let parent = self
            .registry
            .parent()
            .ok_or_else(|| invalid("the registry has no folder"))?;
        let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(|e| io_err(parent, e))?;
        serde_json::to_writer(&mut staged, registry)?;
        staged.flush().map_err(|e| io_err(staged.path(), e))?;
        staged
            .as_file()
            .sync_all()
            .map_err(|e| io_err(staged.path(), e))?;
        staged
            .persist(&self.registry)
            .map_err(|e| io_err(&self.registry, e.error))?;
        Ok(())
    }

    /// Before opening, even for an agent started with an arbitrary `--bundle`.
    pub fn opening(&self, database: &Path) -> Result<Guard> {
        self.opening_schema(database, SCHEMA_VERSION)
    }

    pub(crate) fn opening_with_wait(&self, database: &Path, wait: &mut OpenWait) -> Result<Guard> {
        wait.retry(|phase| {
            *phase = OpenPhase::CompatibilityLock;
            self.opening(database)
        })
    }

    fn opening_schema(&self, database: &Path, schema: u32) -> Result<Guard> {
        let guard = self.lock()?;
        // The installer lets in an engine without a stamp only as a release of the legacy schema.
        let supported = supported_schema(&self.program)?.unwrap_or(LEGACY_SCHEMA);
        if supported < schema {
            return Err(invalid(format!(
                "this running engine would migrate to schema {schema}, but its replacement supports only {supported}; restart onto the installed engine before opening the database"
            )));
        }
        // A missing census cannot establish that this engine never migrated another bundle.
        let mut registry = self.read(supported)?;
        let database = std::path::absolute(database).map_err(|e| io_err(database, e))?;
        if registry.databases.insert(database.clone()) {
            self.save(&registry)?;
        }
        if schema > LEGACY_SCHEMA
            && registry.prepared_schema.is_none_or(|s| s < schema)
            && database.try_exists().map_err(|e| io_err(&database, e))?
        {
            let conn = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::ZERO)?;
            let found: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if found < schema {
                return Err(invalid(format!(
                    "the updater has not prepared schema {schema}; the existing database remains at schema {found}. Run `ouro update --version <this-release-tag>` with this guarded engine before retrying. No database was opened for writing or migrated"
                )));
            }
        }
        Ok(guard)
    }

    /// Before any installed or kept binary changes. Missing databases were removed by their
    /// owner; unreadable ones are not treated as missing or compatible.
    pub fn replacing(&self, supported: u32) -> Result<Guard> {
        self.replacing_within(supported, REPLACE_WAIT)
    }

    fn replacing_within(&self, supported: u32, budget: Duration) -> Result<Guard> {
        // Each try lets go of the lock, so a database that stays busy keeps no agent from opening.
        OpenWait::new(budget).retry(|phase| {
            *phase = OpenPhase::CompatibilityLock;
            self.replacing_now(supported)
        })
    }

    fn replacing_now(&self, supported: u32) -> Result<Guard> {
        let mut guard = self.lock()?;
        let installed = self
            .program
            .try_exists()
            .map_err(|e| io_err(&self.program, e))?;
        if installed
            && !self
                .registry
                .try_exists()
                .map_err(|e| io_err(&self.registry, e))?
            && supported_schema(&self.program)?.is_some_and(|s| s > LEGACY_SCHEMA)
        {
            return Err(invalid(
                "tracking state is missing for a post-legacy engine; nothing was replaced. Open the original agent with this engine to register its database without downgrading, then retry; report any migration-preparation refusal",
            ));
        }
        let mut registry = self.read(if installed {
            LEGACY_SCHEMA
        } else {
            LEGACY_SCHEMA.min(supported)
        })?;
        let refuse = |required: u32, database: &str| {
            invalid(format!(
                "{database} needs schema {required}, but the selected engine supports only {supported}; the installed and kept builds and all data were left in place. Install a fixed release supporting schema {required} or later with `ouro update --version <compatible-tag>`; if none is published, report this failure and wait for one, rather than retrying this downgrade"
            ))
        };
        if supported < registry.untracked_schema {
            return Err(refuse(
                registry.untracked_schema,
                "the untracked database allowance",
            ));
        }
        for path in &registry.databases {
            if !path.try_exists().map_err(|e| io_err(path, e))? {
                continue;
            }
            let read = || -> Result<i64> {
                let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                conn.busy_timeout(Duration::ZERO)?;
                Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
            };
            let version = read().map_err(|e| {
                if e.is_busy() {
                    // As while its last user closes it.
                    return ArcError::CompatibilityBusy;
                }
                invalid(format!("cannot check {}: {e}; retry after database access is restored; nothing was replaced", path.display()))
            })?;
            let version = u32::try_from(version).map_err(|_| invalid(format!(
                "{} has an invalid schema version; nothing was replaced; report this database error without downgrading or repairing its data",
                path.display()
            )))?;
            if version > supported {
                return Err(refuse(version, &format!("database {}", path.display())));
            }
        }
        registry.prepared_schema = Some(supported);
        guard.prepared = Some((self.clone(), registry));
        Ok(guard)
    }
}

/// The executable configures tracking once; library consumers that do not replace engines
/// keep their existing store behavior.
pub fn track_installation(installation: Installation) -> Result<()> {
    let _ = stamp();
    INSTALLATION
        .set(installation)
        .map_err(|_| invalid("this process already tracks an installation"))
}

pub(crate) fn opening(database: &Path, wait: &mut OpenWait) -> Result<Option<Guard>> {
    INSTALLATION
        .get()
        .map(|installation| installation.opening_with_wait(database, wait))
        .transpose()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::ArcStore;
    use serde_json::json;

    fn setup() -> (tempfile::TempDir, Installation) {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("engine");
        std::fs::write(&program, stamp()).unwrap();
        let installation = Installation::new(&program, &dir.path().join("registry")).unwrap();
        (dir, installation)
    }

    fn sentinel(path: &Path) {
        let store = ArcStore::open(path).unwrap();
        assert_eq!(
            store
                .get_record("cares", "synthetic")
                .unwrap()
                .unwrap()
                .body,
            json!({"text": "keep this work"})
        );
    }

    #[test]
    fn compatibility_stamp_comes_from_the_store_schema_and_duplicates_are_not_accepted() {
        let (dir, installation) = setup();
        assert_eq!(
            supported_schema(&installation.program).unwrap(),
            Some(SCHEMA_VERSION)
        );
        let duplicate = dir.path().join("duplicate");
        std::fs::write(&duplicate, [stamp(), stamp()].concat()).unwrap();
        assert!(supported_schema(&duplicate).is_err());
        std::fs::write(&duplicate, &stamp()[..stamp().len() - 1]).unwrap();
        assert_eq!(supported_schema(&duplicate).unwrap(), None);
    }

    #[test]
    fn compatibility_reads_the_committed_wal_and_keeps_real_data_readable() {
        let (dir, installation) = setup();
        let path = dir.path().join("outside-default-bundles").join("ouro.db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        for migration in crate::schema::migrations()
            .iter()
            .take((SCHEMA_VERSION - 1) as usize)
        {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", SCHEMA_VERSION - 1)
            .unwrap();
        {
            let _guard = installation.lock().unwrap();
            installation
                .save(&Registry {
                    program: installation.program.clone(),
                    untracked_schema: SCHEMA_VERSION - 1,
                    databases: [path.clone()].into(),
                    prepared_schema: Some(SCHEMA_VERSION),
                })
                .unwrap();
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        {
            let _guard = installation.opening(&path).unwrap();
            let store = ArcStore::open(&path).unwrap();
            store
                .put_record("cares", "synthetic", &json!({"text": "keep this work"}))
                .unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let why = installation
            .replacing(SCHEMA_VERSION - 1)
            .err()
            .unwrap()
            .to_string();
        assert!(
            why.contains(&format!("needs schema {SCHEMA_VERSION}")),
            "{why}"
        );
        assert!(why.contains("compatible-tag"), "{why}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let body: String = conn
            .query_row("SELECT body FROM cares WHERE id='synthetic'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            json!({"text": "keep this work"})
        );
        sentinel(&path);
        drop(installation.replacing(SCHEMA_VERSION).unwrap());
        sentinel(&path);
    }

    #[test]
    fn compatibility_serializes_migration_and_replacement_and_checks_the_replaced_image() {
        let (dir, installation) = setup();
        let path = dir.path().join("ouro.db");
        let guard = installation.opening(&path).unwrap();
        assert!(matches!(
            installation.replacing_within(SCHEMA_VERSION, Duration::ZERO),
            Err(ArcError::CompatibilityBusy)
        ));
        std::thread::scope(|scope| {
            let replacing = scope.spawn(|| installation.replacing(SCHEMA_VERSION).map(drop));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!replacing.is_finished(), "it waits for the opening to end");
            drop(guard);
            replacing.join().unwrap().unwrap();
        });
        let guard = installation.replacing(SCHEMA_VERSION).unwrap();
        assert!(installation.opening(&path).is_err());
        drop(guard);
        let older = format!("\x1eouro-v2-schema:{:010}\x1e", SCHEMA_VERSION - 1);
        std::fs::write(&installation.program, older).unwrap();
        let why = installation.opening(&path).err().unwrap().to_string();
        assert!(why.contains("restart onto the installed engine"), "{why}");
        assert!(!path.exists());
    }

    #[test]
    fn a_replacement_waits_for_a_database_that_is_locked_and_never_calls_it_incompatible() {
        let (dir, installation) = setup();
        let path = dir.path().join("ouro.db");
        drop(installation.opening(&path).unwrap());
        let user = Connection::open(&path).unwrap();
        user.pragma_update(None, "user_version", SCHEMA_VERSION)
            .unwrap();
        user.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(matches!(
            installation.replacing_within(SCHEMA_VERSION, Duration::ZERO),
            Err(ArcError::CompatibilityBusy)
        ));
        std::thread::scope(|scope| {
            let replacing = scope.spawn(|| installation.replacing(SCHEMA_VERSION).map(drop));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!replacing.is_finished(), "it waits for the database");
            user.execute_batch("COMMIT").unwrap();
            replacing.join().unwrap().unwrap();
        });
    }

    #[test]
    fn an_installed_release_without_a_stamp_opens_only_the_legacy_schema() {
        let (dir, installation) = setup();
        let path = dir.path().join("ouro.db");
        std::fs::write(&installation.program, "a release from before the stamp").unwrap();
        drop(installation.opening_schema(&path, LEGACY_SCHEMA).unwrap());
        let newer = installation.opening_schema(&path, LEGACY_SCHEMA + 1);
        let why = newer.err().unwrap().to_string();
        assert!(why.contains("supports only 7"), "{why}");
    }

    #[cfg(unix)]
    #[test]
    fn compatibility_scope_releases_the_lock_even_with_a_duplicated_handle() {
        let (_dir, installation) = setup();
        let guard = installation.lock().unwrap();
        let inherited = guard._lock.try_clone().unwrap();
        drop(guard);
        drop(installation.lock().unwrap());
        drop(inherited);
    }

    #[test]
    fn compatibility_opening_waits_for_contention_without_creating_data_after_its_budget() {
        use std::sync::mpsc::{RecvTimeoutError, channel};

        let (dir, installation) = setup();
        let db = dir.path().join("ouro.db");
        let guard = installation.lock().unwrap();
        let mut no_wait = OpenWait::new(Duration::ZERO);
        assert!(matches!(
            installation.opening_with_wait(&db, &mut no_wait),
            Err(ArcError::CompatibilityBusy)
        ));
        assert!(!db.exists());
        let (started, ready) = channel();
        let (finished, result) = channel();
        let worker = {
            let installation = installation.clone();
            let db = db.clone();
            std::thread::spawn(move || {
                let mut wait = OpenWait::new(SQLITE_BUSY_TIMEOUT);
                started.send(()).unwrap();
                let result = installation
                    .opening_with_wait(&db, &mut wait)
                    .map(|_guard| {
                        let store = ArcStore::open(&db).unwrap();
                        store
                            .put_record("cares", "synthetic", &json!({"text": "keep this work"}))
                            .unwrap();
                    });
                finished.send(result).unwrap();
            })
        };
        ready.recv().unwrap();
        // #5030, 2026-12-29: a 50 ms observation window distinguishes queuing from an immediate
        // refusal; the operation itself retains the existing store opening budget.
        assert!(matches!(
            result.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Timeout)
        ));
        drop(guard);
        result.recv_timeout(SQLITE_BUSY_TIMEOUT).unwrap().unwrap();
        worker.join().unwrap();
        sentinel(&db);
    }

    #[test]
    fn compatibility_does_not_confuse_removed_databases_with_unreadable_or_corrupt_state() {
        let (dir, installation) = setup();
        let path = dir.path().join("ouro.db");
        drop(installation.opening(&path).unwrap());
        drop(installation.replacing(SCHEMA_VERSION).unwrap());
        std::fs::write(&path, "not a database").unwrap();
        let why = installation
            .replacing(SCHEMA_VERSION)
            .err()
            .unwrap()
            .to_string();
        assert!(why.contains("cannot check"), "{why}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a database");
        std::fs::write(&installation.registry, "not json").unwrap();
        assert!(installation.replacing(SCHEMA_VERSION).is_err());
        assert_eq!(
            std::fs::read_to_string(&installation.registry).unwrap(),
            "not json"
        );
    }

    #[test]
    fn compatibility_prepares_before_existing_data_can_migrate_even_with_legacy_backup_layouts() {
        let (dir, installation) = setup();
        let db = dir.path().join("ouro.db");
        let store = ArcStore::open(&db).unwrap();
        store
            .put_record("cares", "synthetic", &json!({"text": "keep this work"}))
            .unwrap();
        drop(store);
        std::fs::create_dir(dir.path().join("auto-update-previous")).unwrap();
        let next = SCHEMA_VERSION + 1;
        std::fs::write(
            &installation.program,
            format!("\x1eouro-v2-schema:{next:010}\x1e"),
        )
        .unwrap();
        let before = std::fs::read(&db).unwrap();
        let why = installation
            .opening_schema(&db, next)
            .err()
            .unwrap()
            .to_string();
        assert!(why.contains("has not prepared"), "{why}");
        assert_eq!(std::fs::read(&db).unwrap(), before);
        sentinel(&db);
        let mut prepared = installation.replacing(next).unwrap();
        prepared.commit().unwrap();
        drop(prepared);
        drop(installation.opening_schema(&db, next).unwrap());
        assert_eq!(std::fs::read(&db).unwrap(), before);
        sentinel(&db);
    }

    #[test]
    fn compatibility_allows_a_fresh_unpacked_engine_to_create_its_first_database() {
        let (dir, installation) = setup();
        let next = SCHEMA_VERSION + 1;
        std::fs::write(
            &installation.program,
            format!("\x1eouro-v2-schema:{next:010}\x1e"),
        )
        .unwrap();
        let db = dir.path().join("first.db");
        drop(installation.opening_schema(&db, next).unwrap());
        assert!(
            !db.exists(),
            "tracking must not create or migrate database data"
        );
        let registry = installation.read(LEGACY_SCHEMA).unwrap();
        assert!(registry.databases.contains(&db));
        assert!(registry.prepared_schema.is_none());
    }

    #[test]
    fn compatibility_missing_tracking_never_proves_a_post_legacy_downgrade_safe() {
        let (dir, installation) = setup();
        let db = dir.path().join("ouro.db");
        let store = ArcStore::open(&db).unwrap();
        store
            .put_record("cares", "synthetic", &json!({"text": "keep this work"}))
            .unwrap();
        drop(store);
        let next = SCHEMA_VERSION + 1;
        std::fs::write(
            &installation.program,
            format!("\x1eouro-v2-schema:{next:010}\x1e"),
        )
        .unwrap();
        let conn = Connection::open(&db).unwrap();
        conn.pragma_update(None, "user_version", next).unwrap();
        drop(conn);
        drop(installation.opening_schema(&db, next).unwrap());
        std::fs::remove_file(&installation.registry).unwrap();
        let before = std::fs::read(&db).unwrap();
        let why = installation
            .replacing(SCHEMA_VERSION)
            .err()
            .unwrap()
            .to_string();
        assert!(why.contains("tracking state is missing"), "{why}");
        assert_eq!(std::fs::read(&db).unwrap(), before);
        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let body: String = conn
            .query_row("SELECT body FROM cares WHERE id='synthetic'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(body.contains("keep this work"), "{body}");
    }

    #[test]
    fn compatibility_partial_registry_reconstruction_cannot_forget_a_migrated_bundle() {
        let (dir, installation) = setup();
        let next = SCHEMA_VERSION + 1;
        std::fs::write(
            &installation.program,
            format!("\x1eouro-v2-schema:{next:010}\x1e"),
        )
        .unwrap();
        let a = dir.path().join("custom-a.db");
        let b = dir.path().join("custom-b.db");
        for db in [&a, &b] {
            let store = ArcStore::open(db).unwrap();
            store
                .put_record("cares", "synthetic", &json!({"text": "keep this work"}))
                .unwrap();
        }
        let conn = Connection::open(&a).unwrap();
        conn.pragma_update(None, "user_version", next).unwrap();
        drop(conn);
        drop(installation.opening_schema(&a, next).unwrap());
        std::fs::remove_file(&installation.registry).unwrap();
        let before = [std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()];
        assert!(
            installation
                .opening_schema(&b, next)
                .err()
                .unwrap()
                .to_string()
                .contains("has not prepared")
        );
        let why = installation
            .replacing(SCHEMA_VERSION)
            .err()
            .unwrap()
            .to_string();
        assert!(why.contains(&format!("needs schema {next}")), "{why}");
        assert_eq!(
            [std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()],
            before
        );
        for (db, version) in [(&a, next), (&b, SCHEMA_VERSION)] {
            let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let found: u32 = conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(found, version);
            let body: String = conn
                .query_row("SELECT body FROM cares WHERE id='synthetic'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert!(body.contains("keep this work"), "{body}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn compatibility_program_casing_does_not_create_a_different_installation_census() {
        let (dir, installation) = setup();
        let alias = installation.program.with_file_name("ENGINE");
        std::fs::rename(&installation.program, &alias).unwrap();
        let same = Installation::new(&alias, installation.registry.parent().unwrap()).unwrap();
        assert_eq!(same.program, installation.program);
        assert_eq!(same.registry, installation.registry);
        let db = dir.path().join("ouro.db");
        let store = ArcStore::open(&db).unwrap();
        store
            .put_record("cares", "synthetic", &json!({"text": "keep this work"}))
            .unwrap();
        drop(store);
        drop(same.opening(&db).unwrap());
        let next = SCHEMA_VERSION + 1;
        let mut prepared = same.replacing(next).unwrap();
        std::fs::rename(&alias, dir.path().join("kept-engine")).unwrap();
        std::fs::write(
            &installation.program,
            format!("\x1eouro-v2-schema:{next:010}\x1e"),
        )
        .unwrap();
        prepared.commit().unwrap();
        drop(prepared);
        let replacement = Installation::new(
            &installation.program,
            installation.registry.parent().unwrap(),
        )
        .unwrap();
        assert_eq!(replacement.registry, installation.registry);
        drop(replacement.opening_schema(&db, next).unwrap());
        drop(replacement.replacing(SCHEMA_VERSION).unwrap());
        assert_eq!(supported_schema(&replacement.program).unwrap(), Some(next));
        sentinel(&db);
    }
}
