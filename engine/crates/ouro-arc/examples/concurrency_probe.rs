//! Disposable reproduction for #2756, not a product change or a proposed fix.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{ArcError, ArcStore, SCHEMA_VERSION};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::Instant;

// Match the existing regression's eight simultaneous workers and eight fresh databases.
const WORKERS: usize = 8;
const ROUNDS: usize = 8;

fn worker(db: PathBuf, round: usize, idx: usize, barrier: Arc<Barrier>, epoch: Instant) -> Value {
    barrier.wait();
    let mut report = json!({"round": round, "worker": idx});
    report["open_start_us"] = json!(epoch.elapsed().as_micros());
    let (store, setup) = ArcStore::open_with_setup_report(&db);
    report["open_end_us"] = json!(epoch.elapsed().as_micros());
    report["setup"] = json!(setup);
    let mut phase = "open";
    let result = (|| -> ouro_arc::Result<()> {
        let store = store.inspect_err(|_| {
            report["failed_at_us"] = report["open_end_us"].clone();
        })?;
        phase = "schema_version";
        let version = store.schema_version().inspect_err(|_| {
            report["failed_at_us"] = json!(epoch.elapsed().as_micros());
        })?;
        if version != SCHEMA_VERSION {
            report["failed_at_us"] = json!(epoch.elapsed().as_micros());
            return Err(ArcError::Invalid {
                what: "schema version",
                detail: format!("expected {SCHEMA_VERSION}, got {version}"),
            });
        }
        phase = "first_write_begin";
        let id = format!("care-{idx}");
        let body = json!({"idx": idx});
        let started = Instant::now();
        report["write_start_us"] = json!(epoch.elapsed().as_micros());
        let mut acquired = None;
        let mut body_done = None;
        // Same transaction and put_record as ArcStore::put_record. The callback runs only
        // after BEGIN IMMEDIATE succeeds; no logging or deliberate delay holds the lock.
        let write = store.transaction(|tx| {
            let now = Instant::now();
            acquired = Some(now);
            phase = "first_write_body";
            let result = tx.put_record("cares", &id, &body);
            body_done = Some(Instant::now());
            if result.is_ok() {
                phase = "first_write_commit";
            }
            result
        });
        let finished = Instant::now();
        if write.is_err() {
            report["failed_at_us"] = json!(finished.duration_since(epoch).as_micros());
        }
        report["write_end_us"] = json!(finished.duration_since(epoch).as_micros());
        report["first_write_us"] = json!(finished.duration_since(started).as_micros());
        if let Some(acquired) = acquired {
            report["begin_return_us"] = json!(acquired.duration_since(epoch).as_micros());
            report["begin_wait_us"] = json!(acquired.duration_since(started).as_micros());
            // Observed post-BEGIN through COMMIT/rollback return, not the acquisition wait.
            // Includes wrapper overhead at the endpoints, not an SQLite-internal lock trace.
            report["post_begin_us"] = json!(finished.duration_since(acquired).as_micros());
            if let Some(body_done) = body_done {
                report["body_us"] = json!(body_done.duration_since(acquired).as_micros());
                report["commit_or_rollback_us"] =
                    json!(finished.duration_since(body_done).as_micros());
            }
        }
        write?;
        Ok(())
    })();
    match result {
        Ok(()) => report["outcome"] = json!("ok"),
        Err(err) => {
            report["outcome"] = json!("error");
            report["phase"] = json!(phase);
            report["error"] = json!(err.to_string());
            if let ArcError::Sqlite(ref err) = err {
                report["sqlite_code"] = json!(err.sqlite_error().map(|code| code.extended_code));
            }
        }
    }
    report
}

fn main() {
    // Investigation bound: 16 copies of the original eight-round test, chosen for this
    // probe on 2026-12-29; not a runtime limit, timeout change or confidence guarantee.
    const REPEATS: usize = 16;
    let epoch = Instant::now();
    for round in 0..REPEATS * ROUNDS {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ouro.db");
        let barrier = Arc::new(Barrier::new(WORKERS));
        let handles = (0..WORKERS)
            .map(|idx| {
                let db = db.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || worker(db, round, idx, barrier, epoch))
            })
            .collect::<Vec<_>>();
        let reports = handles
            .into_iter()
            .enumerate()
            .map(|(idx, handle)| {
                handle.join().unwrap_or_else(|_| {
                    json!({
                        "round": round, "worker": idx, "outcome": "panic",
                        "phase": "unknown", "failure_observed_at_join_us": epoch.elapsed().as_micros()
                    })
                })
            })
            .collect::<Vec<_>>();
        for report in &reports {
            println!("{report}");
        }
        let failed = reports.iter().any(|report| report["outcome"] != "ok");
        let earliest_observed_error = reports
            .iter()
            .filter_map(|report| report["failed_at_us"].as_u64().map(|at| (at, report)))
            .min_by_key(|(at, _)| *at);
        if failed {
            if let Some((_, earliest)) = earliest_observed_error {
                eprintln!("earliest_observed_error={earliest}");
            }
            if reports.iter().any(|report| report["outcome"] == "panic") {
                eprintln!("panic occurrence order is unknown; join time is not failure time");
            }
            // All workers have closed their connections. Keep synthetic bytes beside the log.
            for suffix in ["", "-wal", "-shm"] {
                let source = dir.path().join(format!("ouro.db{suffix}"));
                if source.try_exists().unwrap() {
                    std::fs::copy(source, format!("concurrency-failure.db{suffix}")).unwrap();
                }
            }
            panic!("concurrency probe failed at round {round}; all workers joined");
        }
        let store = ArcStore::open(&db).unwrap();
        assert_eq!(store.list("cares").unwrap().len(), WORKERS);
        let raw = Connection::open(&db).unwrap();
        let mode: String = raw
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        let integrity: String = raw
            .query_row("PRAGMA quick_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        println!("{}", json!({"round": round, "verified": true}));
    }
    println!(
        "{}",
        json!({"rounds": REPEATS * ROUNDS, "workers_per_round": WORKERS, "result": "not_reproduced"})
    );
}
