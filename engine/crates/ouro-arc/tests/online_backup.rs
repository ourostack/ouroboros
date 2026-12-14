#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! `ArcStore::backup_to` and `ArcStore::online_backup`: a verified single-file copy of the live
//! WAL database, taken while writers carry on, with retention under `state/backups/`.

mod common;

use common::{bundle, store_in};
use ouro_arc::{
    ArcError, ArcStore, BACKUPS_DIR, DEFAULT_BACKUP_KEEP, KIND_CARES, KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER, MAX_BACKUP_KEEP, MemorySearchOptions, SCHEMA_VERSION, bundle_db_path,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, SystemTime};

/// 2026-12-14T10:30:00.123Z.
const T0: u64 = 1_797_244_200_123;
const DAY: u64 = 86_400_000;
const LEDGER: &str = "backup-ledger";

fn sha256_hex(path: &Path) -> String {
    Sha256::digest(fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn read_only(path: &Path) -> Connection {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap()
}

fn integrity(path: &Path) -> Vec<String> {
    let conn = read_only(path);
    let mut stmt = conn.prepare("PRAGMA integrity_check").unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn count(conn: &Connection, sql: &str) -> u64 {
    conn.query_row(sql, [], |r| r.get::<_, i64>(0))
        .map(|n| u64::try_from(n).unwrap())
        .unwrap()
}

/// File names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn backup_name(day_offset: u64) -> String {
    format!("ouro-202612{:02}T103000.123Z.db", 14 + day_offset)
}

fn invalid(err: ArcError) -> (&'static str, String) {
    match err {
        ArcError::Invalid { what, detail } => (what, detail),
        other => panic!("expected ArcError::Invalid, got {other:?}"),
    }
}

fn populate(store: &ArcStore) {
    store
        .put_record(
            KIND_CARES,
            "care-1",
            &json!({"title": "Protect morning focus blocks"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS,
            "obl-1",
            &json!({"title": "Send the boarding pass", "status": "open"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS_INNER,
            "inner-1",
            &json!({"title": "Consolidate the diary", "status": "open"}),
        )
        .unwrap();
    store
        .put_record(
            "notes/garden",
            "tomatoes",
            &json!({"title": "Water at dawn"}),
        )
        .unwrap();
    store
        .append_flight_event("2026-12-14", &json!({"event": "turn", "n": 1}))
        .unwrap();
    store.sync_memory_index(None, T0).unwrap();
}

/// Everything `populate` wrote, as the store reads it back, plus a full-text recall.
fn contents(store: &ArcStore) -> Value {
    let recall: Vec<String> = store
        .search_memory(
            "boarding pass",
            &MemorySearchOptions {
                now_ms: T0,
                ..MemorySearchOptions::default()
            },
        )
        .unwrap()
        .into_iter()
        .map(|hit| format!("{}/{}", hit.kind, hit.id))
        .collect();
    let mut kinds = serde_json::Map::new();
    for kind in [
        KIND_CARES,
        KIND_OBLIGATIONS,
        KIND_OBLIGATIONS_INNER,
        "notes/garden",
    ] {
        let records: Vec<Value> = store
            .list(kind)
            .unwrap()
            .into_iter()
            .map(|r| json!({"id": r.id, "generation": r.generation, "body": r.body}))
            .collect();
        kinds.insert(kind.to_string(), Value::Array(records));
    }
    json!({
        "records": kinds,
        "flight": store.flight_events("2026-12-14").unwrap(),
        "recall": recall,
        "schema": store.schema_version().unwrap(),
    })
}

/// A bundle whose `state/ouro.db` is a copy of `backup`, opened as the daemon would.
fn restore(backup: &Path) -> (tempfile::TempDir, ArcStore) {
    let dir = bundle();
    let db = bundle_db_path(dir.path());
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    fs::copy(backup, &db).unwrap();
    let store = store_in(dir.path());
    (dir, store)
}

#[test]
fn backup_of_the_live_wal_database_is_one_verified_self_contained_file() {
    let b = bundle();
    let store = store_in(b.path());
    populate(&store);

    // The writes are still in the WAL: a copy of ouro.db alone, as `cp` would make of that one
    // file, does not have them.
    let db = bundle_db_path(b.path());
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    assert!(fs::metadata(&wal).unwrap().len() > 0);
    let scratch = tempfile::tempdir().unwrap();
    let main_file_only = scratch.path().join("main-file-only.db");
    // Read through Rust's own open, which Windows lets share a file SQLite holds for writing.
    fs::write(&main_file_only, fs::read(&db).unwrap()).unwrap();
    assert_eq!(
        count(
            &Connection::open(&main_file_only).unwrap(),
            "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'cares'"
        ),
        0
    );

    let dest = b.path().join("state").join(BACKUPS_DIR).join("manual.db");
    let before = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let receipt = store.backup_to(&dest).unwrap();
    let after = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    assert_eq!(receipt.path, std::path::absolute(&dest).unwrap());
    assert!(receipt.path.is_absolute());
    assert_eq!(receipt.bytes, fs::metadata(&dest).unwrap().len());
    assert!(receipt.bytes > 0);
    assert_eq!(receipt.sha256, sha256_hex(&dest));
    assert_eq!(receipt.sha256.len(), 64);
    assert!(receipt.integrity_ok);
    assert!((before..=after).contains(&receipt.created_at_ms));

    // One file: no WAL, shared memory, journal or temporary file beside it.
    assert_eq!(names(dest.parent().unwrap()), ["manual.db"]);
    assert_eq!(integrity(&dest), ["ok"]);
    let conn = read_only(&dest);
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    assert_eq!(
        count(&conn, "PRAGMA user_version"),
        u64::from(SCHEMA_VERSION)
    );
    drop(conn);
    // Reading it changed nothing.
    assert_eq!(names(dest.parent().unwrap()), ["manual.db"]);
    assert_eq!(receipt.sha256, sha256_hex(&dest));

    // Restored as a bundle's database, it reads back exactly what the live store holds, and
    // full-text recall finds the same records (the index's row ids survived the copy).
    let live = contents(&store);
    assert_eq!(live["recall"], json!(["obligations/obl-1"]));
    let (_restored_dir, restored) = restore(&dest);
    assert_eq!(contents(&restored), live);

    // The live store carries on.
    store
        .put_record(KIND_CARES, "care-2", &json!({"title": "After the backup"}))
        .unwrap();
    assert_eq!(store.list(KIND_CARES).unwrap().len(), 2);
}

#[test]
fn backup_runs_while_a_write_transaction_is_open_and_keeps_only_committed_rows() {
    let b = bundle();
    let store = store_in(b.path());
    populate(&store);
    let dest = b
        .path()
        .join("state")
        .join(BACKUPS_DIR)
        .join("mid-write.db");

    // The backup runs inside an open write transaction on the store's own connection. It needs
    // neither that connection nor the write lock, and it sees the last committed moment.
    let receipt = store
        .transaction(|tx| {
            tx.put_record(KIND_CARES, "uncommitted", &json!({"title": "Not yet"}))?;
            store.backup_to(&dest)
        })
        .unwrap();

    assert!(
        store
            .get_record(KIND_CARES, "uncommitted")
            .unwrap()
            .is_some()
    );
    assert_eq!(integrity(&receipt.path), ["ok"]);
    let (_restored_dir, restored) = restore(&receipt.path);
    assert!(
        restored
            .get_record(KIND_CARES, "uncommitted")
            .unwrap()
            .is_none()
    );
    assert!(restored.get_record(KIND_CARES, "care-1").unwrap().is_some());
}

#[test]
fn backups_taken_during_concurrent_writes_are_each_one_consistent_moment() {
    let b = bundle();
    let store = store_in(b.path());
    let db = bundle_db_path(b.path());
    let stop = Arc::new(AtomicBool::new(false));
    let (warmed_up, ready) = mpsc::channel();

    // A writer on its own connection, as the daemon would be: each transaction adds care
    // `n` and moves the ledger to `n`, so a consistent copy always has ledger == count.
    let writer = {
        let stop = Arc::clone(&stop);
        let db = db.clone();
        std::thread::spawn(move || {
            let writer = ArcStore::open(&db).unwrap();
            let mut n = 0u64;
            while n < 50 || !stop.load(Ordering::SeqCst) {
                n += 1;
                writer
                    .transaction(|tx| {
                        tx.put_record(
                            KIND_CARES,
                            &format!("care-{n:06}"),
                            &json!({"n": n, "pad": "x".repeat(512)}),
                        )?;
                        match tx.get_record(LEDGER, "count")? {
                            None => tx.put_record(LEDGER, "count", &json!({"n": n})).map(|_| ()),
                            Some(rec) => tx
                                .cas_update(LEDGER, "count", rec.generation, &json!({"n": n}))
                                .map(|_| ()),
                        }
                    })
                    .unwrap();
                if n == 50 {
                    warmed_up.send(()).unwrap();
                }
            }
            n
        })
    };
    ready.recv().unwrap();

    let dir = b.path().join("state").join(BACKUPS_DIR);
    let mut last = 0;
    for i in 0..5 {
        let receipt = store
            .backup_to(&dir.join(format!("during-{i}.db")))
            .unwrap();
        assert_eq!(receipt.sha256, sha256_hex(&receipt.path));
        assert_eq!(integrity(&receipt.path), ["ok"]);
        let conn = read_only(&receipt.path);
        let cares = count(&conn, "SELECT COUNT(*) FROM cares");
        let ledger = count(
            &conn,
            "SELECT json_extract(body, '$.n') FROM arc_records \
             WHERE kind = 'backup-ledger' AND id = 'count'",
        );
        let highest = count(&conn, "SELECT MAX(json_extract(body, '$.n')) FROM cares");
        assert_eq!(cares, ledger, "backup {i} mixes two moments");
        assert_eq!(highest, cares, "backup {i} skipped a committed row");
        assert!(cares >= 50 && cares >= last, "backup {i} went back in time");
        last = cares;
    }
    stop.store(true, Ordering::SeqCst);
    let written = writer.join().unwrap();
    assert!(written >= last);
    assert_eq!(store.list(KIND_CARES).unwrap().len() as u64, written);
}

#[test]
fn backup_never_writes_over_the_live_database_its_journals_or_any_existing_file() {
    let b = bundle();
    let store = store_in(b.path());
    populate(&store);
    let live = contents(&store);
    let state = b.path().join("state");
    let db = bundle_db_path(b.path());

    let refused = |dest: PathBuf, why: &str| {
        let (what, detail) = invalid(store.backup_to(&dest).unwrap_err());
        assert_eq!(what, "backup destination", "{}", dest.display());
        assert!(detail.contains(why), "{}: {detail}", dest.display());
    };
    for name in [
        "ouro.db",
        "ouro.db-wal",
        "ouro.db-shm",
        "ouro.db-journal",
        "OURO.DB",
        "Ouro.db-Journal",
    ] {
        refused(state.join(name), "is the live database");
    }
    refused(state.join(".").join("ouro.db"), "is the live database");
    refused(
        state.join(BACKUPS_DIR).join("..").join("ouro.db"),
        "has a `..` component",
    );
    refused(
        state.join(BACKUPS_DIR).join("..").join("elsewhere.db"),
        "has a `..` component",
    );

    // The live database reached through another name in another folder already exists.
    let elsewhere = b.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    #[cfg(unix)]
    {
        fs::hard_link(&db, elsewhere.join("hard-link.db")).unwrap();
        refused(elsewhere.join("hard-link.db"), "already exists");
        std::os::unix::fs::symlink(&db, elsewhere.join("symlink.db")).unwrap();
        refused(elsewhere.join("symlink.db"), "already exists");
    }

    // A path that names no file, an empty path, and a name SQLite cannot take.
    let (what, detail) = invalid(store.backup_to(Path::new("/")).unwrap_err());
    assert_eq!(what, "backup destination");
    assert!(detail.contains("does not name a file"), "{detail}");
    assert!(matches!(
        store.backup_to(Path::new("")).unwrap_err(),
        ArcError::Io { .. }
    ));
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let odd = elsewhere.join(std::ffi::OsStr::from_bytes(b"backup-\xff.db"));
        refused(odd, "is not valid UTF-8");
    }

    // An ordinary file is never replaced either, and keeps its bytes.
    let keepsake = elsewhere.join("keepsake.db");
    fs::write(&keepsake, b"not a database").unwrap();
    refused(keepsake.clone(), "already exists");
    assert_eq!(fs::read(&keepsake).unwrap(), b"not a database");

    // Nothing was written: no temporary file, no backups folder, and the live store is whole.
    assert!(!state.join(BACKUPS_DIR).exists());
    let leftovers: Vec<String> = names(&state)
        .into_iter()
        .filter(|n| !["ouro.db", "ouro.db-wal", "ouro.db-shm"].contains(&n.as_str()))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert!(
        names(&elsewhere)
            .iter()
            .all(|n| !n.starts_with('.') && !n.contains(".tmp-"))
    );
    assert_eq!(integrity(&db), ["ok"]);
    assert_eq!(contents(&store), live);
}

#[test]
fn two_backups_of_an_unchanged_database_have_the_same_sha256_and_a_write_changes_it() {
    let b = bundle();
    let store = store_in(b.path());
    populate(&store);
    let dir = b.path().join("copies");
    let first = store.backup_to(&dir.join("first.db")).unwrap();
    let second = store.backup_to(&dir.join("second.db")).unwrap();
    assert_eq!(first.sha256, second.sha256);
    assert_eq!(first.bytes, second.bytes);

    store
        .put_record(KIND_CARES, "care-2", &json!({"title": "One more"}))
        .unwrap();
    let third = store.backup_to(&dir.join("third.db")).unwrap();
    assert_ne!(third.sha256, first.sha256);
    assert_eq!(third.sha256, sha256_hex(&third.path));
}

#[test]
fn online_backups_are_named_by_utc_time_and_keep_only_the_newest() {
    let b = bundle();
    let store = store_in(b.path());
    populate(&store);
    let dir = store.backups_dir();
    assert_eq!(dir, b.path().join("state").join(BACKUPS_DIR));

    // Files the backups did not write are never touched.
    fs::create_dir_all(&dir).unwrap();
    let foreign = [
        "notes.txt",
        "ouro-manual.db",
        "ouro-20200101T000000.000Z.db.bak",
        "ouro-20200101T000000Z.db",
    ];
    for name in foreign {
        fs::write(dir.join(name), name).unwrap();
    }
    fs::create_dir_all(dir.join("ouro-20200101T000000.000Z.db")).unwrap();

    for day in 0..9u64 {
        let receipt = store
            .online_backup_at(DEFAULT_BACKUP_KEEP, T0 + day * DAY)
            .unwrap();
        assert_eq!(receipt.backup.path, dir.join(backup_name(day)));
        assert_eq!(receipt.backup.created_at_ms, T0 + day * DAY);
        assert_eq!(receipt.backup.sha256, sha256_hex(&receipt.backup.path));
        assert!(receipt.backup.integrity_ok);
        assert_eq!(receipt.keep, DEFAULT_BACKUP_KEEP);
        assert!(receipt.prune_errors.is_empty());
        let expected: Vec<PathBuf> = match day {
            7 => vec![dir.join(backup_name(0))],
            8 => vec![dir.join(backup_name(1))],
            _ => Vec::new(),
        };
        assert_eq!(receipt.pruned, expected, "day {day}");
    }
    let kept: Vec<String> = (2..9).map(backup_name).collect();
    let mut expected: Vec<String> = kept.clone();
    expected.extend(foreign.iter().map(|n| n.to_string()));
    expected.push("ouro-20200101T000000.000Z.db".into());
    expected.sort();
    assert_eq!(names(&dir), expected);
    for name in foreign {
        assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), name);
    }

    // A smaller `keep` removes the oldest first, and every kept backup still verifies.
    let receipt = store.online_backup_at(3, T0 + 9 * DAY).unwrap();
    let pruned: Vec<PathBuf> = (2..7).map(|day| dir.join(backup_name(day))).collect();
    assert_eq!(receipt.pruned, pruned);
    for day in 7..10 {
        let path = dir.join(backup_name(day));
        assert_eq!(integrity(&path), ["ok"], "{}", path.display());
    }

    // The receipt as JSON: the backup's fields side by side with retention's.
    let as_json = serde_json::to_value(&receipt).unwrap();
    assert_eq!(as_json["path"], json!(dir.join(backup_name(9))));
    assert_eq!(as_json["sha256"], json!(receipt.backup.sha256));
    assert_eq!(as_json["bytes"], json!(receipt.backup.bytes));
    assert_eq!(as_json["integrity_ok"], json!(true));
    assert_eq!(as_json["created_at_ms"], json!(T0 + 9 * DAY));
    assert_eq!(as_json["keep"], json!(3));
    assert_eq!(as_json["pruned"].as_array().unwrap().len(), 5);
    assert!(as_json.get("prune_errors").is_none());
}

#[test]
fn keep_outside_one_to_the_cap_is_refused_before_anything_is_written() {
    let b = bundle();
    let store = store_in(b.path());
    for keep in [0, MAX_BACKUP_KEEP + 1] {
        let (what, detail) = invalid(store.online_backup_at(keep, T0).unwrap_err());
        assert_eq!(what, "backup keep");
        assert!(
            detail.contains(&format!("1 to {MAX_BACKUP_KEEP}")),
            "{detail}"
        );
    }
    assert!(!store.backups_dir().exists());
    let receipt = store.online_backup_at(MAX_BACKUP_KEEP, T0).unwrap();
    assert_eq!(receipt.keep, MAX_BACKUP_KEEP);
}

#[test]
fn backups_in_the_same_millisecond_each_get_their_own_name() {
    let b = bundle();
    let store = store_in(b.path());
    populate(&store);
    let dir = store.backups_dir();

    let first = store.online_backup_at(DEFAULT_BACKUP_KEEP, T0).unwrap();
    let second = store.online_backup_at(DEFAULT_BACKUP_KEEP, T0).unwrap();
    assert_eq!(first.backup.path, dir.join("ouro-20261214T103000.123Z.db"));
    assert_eq!(second.backup.path, dir.join("ouro-20261214T103000.124Z.db"));
    assert_eq!(second.backup.created_at_ms, T0);

    // Four at once from four threads: four names, nothing pruned, all verified.
    let later = T0 + DAY;
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let store = store.clone();
            std::thread::spawn(move || store.online_backup_at(MAX_BACKUP_KEEP, later).unwrap())
        })
        .collect();
    let mut paths: Vec<PathBuf> = threads
        .into_iter()
        .map(|t| {
            let receipt = t.join().unwrap();
            assert!(receipt.pruned.is_empty());
            assert_eq!(receipt.backup.sha256, sha256_hex(&receipt.backup.path));
            receipt.backup.path
        })
        .collect();
    paths.sort();
    let expected: Vec<PathBuf> = (0..4)
        .map(|i| dir.join(format!("ouro-20261215T103000.{}Z.db", 123 + i)))
        .collect();
    assert_eq!(paths, expected);
}

#[test]
fn the_new_backup_is_kept_even_beside_backups_from_a_clock_that_ran_ahead() {
    let b = bundle();
    let store = store_in(b.path());
    let dir = store.backups_dir();
    fs::create_dir_all(&dir).unwrap();
    let ahead = dir.join("ouro-20300101T000000.000Z.db");
    fs::write(&ahead, b"from a clock that ran ahead").unwrap();

    let receipt = store.online_backup_at(2, T0).unwrap();
    assert!(receipt.pruned.is_empty());
    let receipt = store.online_backup_at(1, T0 + DAY).unwrap();
    assert_eq!(receipt.pruned, [dir.join(backup_name(0)), ahead.clone()]);
    assert_eq!(names(&dir), [backup_name(1)]);
}

#[test]
fn temporary_files_an_interrupted_backup_left_are_removed_once_an_hour_old() {
    let b = bundle();
    let store = store_in(b.path());
    let dir = store.backups_dir();
    fs::create_dir_all(&dir).unwrap();
    let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    let backdate = |name: &str| {
        let path = dir.join(name);
        fs::write(&path, b"partial").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();
        path
    };
    let stale = backdate(".ouro-20261213T103000.123Z.db.tmp-0123456789abcdef");
    let stale_journal = backdate(".ouro-20261213T103000.123Z.db.tmp-0123456789abcdef-journal");
    let foreign = backdate(".notes.db.tmp-0123456789abcdef");
    let fresh = dir.join(".ouro-20261214T103000.000Z.db.tmp-fedcba9876543210");
    fs::write(&fresh, b"a backup still being written").unwrap();

    let receipt = store.online_backup_at(DEFAULT_BACKUP_KEEP, T0).unwrap();
    let mut expected = vec![stale, stale_journal];
    expected.sort();
    assert_eq!(receipt.pruned, expected);
    assert!(fresh.exists());
    assert!(foreign.exists());
}

#[test]
fn a_copy_that_fails_its_integrity_check_is_deleted_and_no_backup_is_pruned() {
    let b = bundle();
    let store = store_in(b.path());
    populate(&store);
    let first = store.online_backup_at(1, T0).unwrap();

    // Damage the live database the way a bad disk might: an index whose entries no longer
    // match its table. `VACUUM INTO` copies the index as it is, and the check catches it.
    let db = bundle_db_path(b.path());
    {
        let raw = Connection::open(&db).unwrap();
        raw.execute_batch(
            "CREATE TABLE scratch (a TEXT, b TEXT);
             CREATE INDEX scratch_a ON scratch (a);
             INSERT INTO scratch VALUES ('one', 'uno'), ('two', 'dos');
             PRAGMA writable_schema = ON;
             UPDATE sqlite_schema SET sql = 'CREATE INDEX scratch_a ON scratch (b)'
                 WHERE name = 'scratch_a';
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
    }
    assert_ne!(integrity(&db), ["ok"]);

    let dest = b.path().join("copies").join("damaged.db");
    let (what, detail) = invalid(store.backup_to(&dest).unwrap_err());
    assert_eq!(what, "backup copy");
    assert!(detail.contains("PRAGMA integrity_check found"), "{detail}");
    assert!(detail.contains("scratch_a"), "{detail}");
    assert!(names(dest.parent().unwrap()).is_empty());

    let (what, _) = invalid(store.online_backup_at(1, T0 + DAY).unwrap_err());
    assert_eq!(what, "backup copy");
    assert_eq!(names(&store.backups_dir()), [backup_name(0)]);
    assert_eq!(first.backup.sha256, sha256_hex(&first.backup.path));
}
