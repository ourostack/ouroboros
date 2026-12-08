//! Scenario 1: SQLite WAL & snapshot crash recovery.
//!
//! Injects mid-write transaction aborts, abrupt database handle drops without explicit
//! checkpointing, mid-export truncated/corrupt JSON snapshot files, and second-machine
//! git-sync rebuilds — proving zero lost obligations/cares/commitments, strict quarantine
//! of corrupt files, deterministic snapshot exports, and lossless rollback to v1.

use crate::prng::SimRng;
use crate::scenarios::{check, fail_err};
use crate::{Scenario, ScenarioReport, SimFailure};
use ouro_arc::{
    ArcError, ArcStore, KIND_CARES, KIND_COMMITMENTS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER,
    Lane, assert_state_ignored, export_snapshots, rebuild_from_snapshots, rollback_to_v1,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const SCENARIO: Scenario = Scenario::SqliteWalCrashRecovery;

pub fn run(seed: u64) -> Result<ScenarioReport, SimFailure> {
    let mut rng = SimRng::from_seed(SimRng::derive_seed(seed, SCENARIO.as_str()));
    let mut checks = 0u64;
    let mut faults = 0u64;

    let dir = tempfile::tempdir().map_err(|e| fail_err(seed, SCENARIO, "tempdir", e))?;
    let bundle = dir.path().join("agent.ouro");
    std::fs::create_dir_all(&bundle).map_err(|e| fail_err(seed, SCENARIO, "create bundle", e))?;
    std::fs::write(bundle.join(".gitignore"), "state/\n")
        .map_err(|e| fail_err(seed, SCENARIO, "write gitignore", e))?;
    assert_state_ignored(&bundle)
        .map_err(|e| fail_err(seed, SCENARIO, "state/ gitignore guard", e))?;
    checks += 1;

    let store =
        ArcStore::open_bundle(&bundle).map_err(|e| fail_err(seed, SCENARIO, "open ArcStore", e))?;

    let n_outward = rng.gen_range(2, 6);
    let n_inner = rng.gen_range(1, 4);
    let n_cares = rng.gen_range(2, 5);
    let n_commitments = rng.gen_range(2, 5);

    let mut expected_outward = BTreeMap::<String, Value>::new();
    let mut expected_inner = BTreeMap::<String, Value>::new();
    let mut expected_cares = BTreeMap::<String, Value>::new();
    let mut expected_commitments = BTreeMap::<String, Value>::new();

    // Seed initial committed records in one transaction, then apply CAS updates.
    store
        .transaction(|tx| {
            for i in 0..n_outward {
                let id = format!("obl-out-{seed}-{i}");
                let body = json!({
                    "id": id,
                    "title": format!("Follow up on topic {}", rng.next_u64() % 10_000),
                    "status": "pending",
                    "priority": rng.gen_range(1, 4),
                });
                tx.put_record(KIND_OBLIGATIONS, &id, &body)?;
                expected_outward.insert(id, body);
            }
            for i in 0..n_inner {
                let id = format!("obl-in-{seed}-{i}");
                let body = json!({
                    "id": id,
                    "title": format!("Internal reflection {}", rng.next_u64() % 10_000),
                    "status": "pending",
                });
                tx.put_record(KIND_OBLIGATIONS_INNER, &id, &body)?;
                expected_inner.insert(id, body);
            }
            for i in 0..n_cares {
                let id = format!("care-{seed}-{i}");
                let body = json!({
                    "id": id,
                    "title": format!("Care item {i}"),
                    "status": "active",
                });
                tx.put_record(KIND_CARES, &id, &body)?;
                expected_cares.insert(id, body);
            }
            for i in 0..n_commitments {
                let id = format!("commit-{seed}-{i}");
                let body = json!({
                    "id": id,
                    "title": format!("Commitment {i}"),
                    "status": "open",
                });
                tx.put_record(KIND_COMMITMENTS, &id, &body)?;
                expected_commitments.insert(id, body);
            }
            Ok(())
        })
        .map_err(|e| fail_err(seed, SCENARIO, "initial commit", e))?;

    // Perform a CAS update on one obligation, and prove stale-generation writes conflict.
    if let Some((first_id, first_body)) = expected_outward.iter_mut().next() {
        let mut updated = first_body.clone();
        updated["status"] = json!("in_progress");
        let new_gen = store
            .cas_update(KIND_OBLIGATIONS, first_id, 1, &updated)
            .map_err(|e| fail_err(seed, SCENARIO, "cas update", e))?;
        check(
            seed,
            SCENARIO,
            new_gen == 2,
            "cas generation increments",
            || format!("expected generation 2, got {new_gen}"),
            &mut checks,
        )?;
        *first_body = updated;

        let stale = store.cas_update(KIND_OBLIGATIONS, first_id, 1, &json!({"stale": true}));
        faults += 1;
        check(
            seed,
            SCENARIO,
            matches!(
                stale,
                Err(ArcError::Conflict {
                    expected: 1,
                    actual: 2,
                    ..
                })
            ),
            "stale CAS update rejected",
            || format!("expected Conflict(1 vs 2), got {stale:?}"),
            &mut checks,
        )?;
    }

    // Fault 1: abrupt mid-write abort after partial mutations inside one IMMEDIATE transaction.
    let crashed_id = format!("obl-crashed-{seed}");
    let crashed_care = format!("care-crashed-{seed}");
    let tx_abort: Result<(), ArcError> = store.transaction(|tx| {
        tx.put_record(
            KIND_OBLIGATIONS,
            &crashed_id,
            &json!({"id": crashed_id, "status": "pending", "title": "must roll back"}),
        )?;
        tx.put_record(
            KIND_CARES,
            &crashed_care,
            &json!({"id": crashed_care, "status": "active"}),
        )?;
        Err(ArcError::Invalid {
            what: "injected crash",
            detail: "simulated power loss mid-transaction".into(),
        })
    });
    faults += 1;
    check(
        seed,
        SCENARIO,
        tx_abort.is_err(),
        "mid-write fault aborts transaction",
        || "expected transaction error".into(),
        &mut checks,
    )?;

    // Fault 2: drop store abruptly and reopen from WAL on disk.
    drop(store);
    faults += 1;
    let reopened = ArcStore::open_bundle(&bundle)
        .map_err(|e| fail_err(seed, SCENARIO, "reopen after WAL drop", e))?;

    let got_crashed = reopened
        .get_record(KIND_OBLIGATIONS, &crashed_id)
        .map_err(|e| fail_err(seed, SCENARIO, "get crashed obl", e))?;
    let got_crashed_care = reopened
        .get_record(KIND_CARES, &crashed_care)
        .map_err(|e| fail_err(seed, SCENARIO, "get crashed care", e))?;
    check(
        seed,
        SCENARIO,
        got_crashed.is_none() && got_crashed_care.is_none(),
        "mid-write rollback leaves zero partial rows",
        || format!("found partial rows: obl={got_crashed:?}, care={got_crashed_care:?}"),
        &mut checks,
    )?;

    check(
        seed,
        SCENARIO,
        reopened
            .obligations(Lane::Outward)
            .list::<Value>()
            .map_err(|e| fail_err(seed, SCENARIO, "list outward", e))?
            .len()
            == expected_outward.len()
            && reopened
                .obligations(Lane::Inner)
                .list::<Value>()
                .map_err(|e| fail_err(seed, SCENARIO, "list inner", e))?
                .len()
                == expected_inner.len()
            && reopened
                .cares()
                .list::<Value>()
                .map_err(|e| fail_err(seed, SCENARIO, "list cares", e))?
                .len()
                == expected_cares.len()
            && reopened
                .commitments()
                .list::<Value>()
                .map_err(|e| fail_err(seed, SCENARIO, "list commitments", e))?
                .len()
                == expected_commitments.len(),
        "zero lost obligations/cares/commitments after WAL reopen",
        || "record counts diverged after WAL reopen".into(),
        &mut checks,
    )?;

    // Export deterministic git-sync snapshots and verify byte-identical idempotence.
    let export1 = export_snapshots(&reopened, &bundle)
        .map_err(|e| fail_err(seed, SCENARIO, "export snapshots 1", e))?;
    let export2 = export_snapshots(&reopened, &bundle)
        .map_err(|e| fail_err(seed, SCENARIO, "export snapshots 2", e))?;
    check(
        seed,
        SCENARIO,
        !export1.written.is_empty() && export2.written.is_empty(),
        "snapshot export is deterministic and idempotent",
        || {
            format!(
                "export1.written={}, export2.written={}",
                export1.written.len(),
                export2.written.len()
            )
        },
        &mut checks,
    )?;

    // Fault 3: inject a truncated/corrupt snapshot file simulating an interrupted export
    // or bad git merge conflict on a second machine, then rebuild from snapshots.
    let corrupt_dir = match rng.gen_range(0, 3) {
        0 => "obligations",
        1 => "cares",
        _ => "commitments",
    };
    let corrupt_rel = format!("arc/{corrupt_dir}/corrupt-{seed}.json");
    let corrupt_path = bundle.join(&corrupt_rel);
    std::fs::write(&corrupt_path, b"{\"id\": \"truncated\", \"status\": ")
        .map_err(|e| fail_err(seed, SCENARIO, "inject corrupt snapshot", e))?;
    faults += 1;

    drop(reopened);

    // Rebuild into a clean second-machine database using the exported arc/ directory.
    let machine2 = dir.path().join("machine2.ouro");
    copy_dir_recursive(&bundle.join("arc"), &machine2.join("arc"))
        .map_err(|e| fail_err(seed, SCENARIO, "copy arc to machine2", e))?;
    std::fs::write(machine2.join(".gitignore"), "state/\n")
        .map_err(|e| fail_err(seed, SCENARIO, "machine2 gitignore", e))?;

    let store2 = ArcStore::open_bundle(&machine2)
        .map_err(|e| fail_err(seed, SCENARIO, "open machine2 store", e))?;
    let receipt = rebuild_from_snapshots(&machine2, &store2)
        .map_err(|e| fail_err(seed, SCENARIO, "rebuild from snapshots", e))?;

    check(
        seed,
        SCENARIO,
        receipt.quarantined.contains(&corrupt_rel),
        "corrupt snapshot quarantined instead of silently dropped or crashing rebuild",
        || {
            format!(
                "quarantined={:?}, expected {corrupt_rel}",
                receipt.quarantined
            )
        },
        &mut checks,
    )?;
    check(
        seed,
        SCENARIO,
        machine2
            .join("state/quarantine")
            .join(&corrupt_rel)
            .is_file(),
        "quarantined copy exists under state/quarantine",
        || format!("missing quarantine artifact for {corrupt_rel}"),
        &mut checks,
    )?;

    // Every single valid obligation, inner obligation, care, and commitment must survive intact!
    for (kind, expected) in [
        (KIND_OBLIGATIONS, &expected_outward),
        (KIND_OBLIGATIONS_INNER, &expected_inner),
        (KIND_CARES, &expected_cares),
        (KIND_COMMITMENTS, &expected_commitments),
    ] {
        let got = store2
            .list(kind)
            .map_err(|e| fail_err(seed, SCENARIO, "list rebuilt kind", e))?;
        let got_map: BTreeMap<String, Value> = got.into_iter().map(|r| (r.id, r.body)).collect();
        check(
            seed,
            SCENARIO,
            got_map == *expected,
            "rebuilt snapshot matches committed state losslessly",
            || {
                format!(
                    "kind={kind}: expected {} records, got {}",
                    expected.len(),
                    got_map.len()
                )
            },
            &mut checks,
        )?;
    }

    // Re-running rebuild is strictly idempotent (zero newly inserted rows).
    let receipt2 = rebuild_from_snapshots(&machine2, &store2)
        .map_err(|e| fail_err(seed, SCENARIO, "idempotent rebuild", e))?;
    check(
        seed,
        SCENARIO,
        receipt2.inserted.values().all(|n| *n == 0),
        "snapshot rebuild is idempotent",
        || format!("second rebuild inserted={:?}", receipt2.inserted),
        &mut checks,
    )?;

    // Rollback removes state/ouro.db* and restores bundle-meta while keeping arc/ files untouched.
    let sample_id = expected_outward.keys().next().cloned().unwrap_or_default();
    let sample_path = machine2
        .join("arc/obligations")
        .join(format!("{sample_id}.json"));
    let before_bytes = std::fs::read(&sample_path)
        .map_err(|e| fail_err(seed, SCENARIO, "read before rollback", e))?;
    drop(store2);
    let rb =
        rollback_to_v1(&machine2).map_err(|e| fail_err(seed, SCENARIO, "rollback to v1", e))?;
    let after_bytes = std::fs::read(&sample_path)
        .map_err(|e| fail_err(seed, SCENARIO, "read after rollback", e))?;
    check(
        seed,
        SCENARIO,
        !rb.removed.is_empty()
            && !machine2.join("state/ouro.db").exists()
            && before_bytes == after_bytes,
        "rollback removes live WAL db and preserves arc/ snapshots byte-identically",
        || format!("removed={:?}", rb.removed),
        &mut checks,
    )?;

    Ok(ScenarioReport {
        seed,
        scenario: SCENARIO.as_str().into(),
        checks_passed: checks,
        faults_injected: faults,
    })
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
