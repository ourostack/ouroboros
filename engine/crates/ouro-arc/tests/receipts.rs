use ouro_arc::{ArcStore, SideEffectAttempt, SideEffectStatus};
use rusqlite::Connection;
use serde_json::json;

fn attempted(store: &ArcStore, key: &str) {
    store
        .begin_side_effect(
            &SideEffectAttempt {
                idempotency_key: key,
                action: "sense.outbound",
                digest: "original-digest",
                supports_idempotency: true,
                can_reconcile: false,
            },
            1,
        )
        .unwrap();
}

fn block(db: &Connection) {
    db.execute_batch(
        "CREATE TRIGGER fail_receipt BEFORE UPDATE ON side_effect_journal
         WHEN NEW.status = 'receipt' BEGIN SELECT RAISE(ABORT, 'receipt store unavailable'); END;",
    )
    .unwrap();
}

#[test]
fn returned_receipts_survive_store_failure_and_reopen_without_retrying_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let db = Connection::open(store.path()).unwrap();
    let key = "../unsafe/key:one";
    attempted(&store, key);
    attempted(&store, "actually-unknown");
    block(&db);
    let receipt = json!({
        "external_message_id": "first",
        "other_message_ids": ["second", "third"],
        "delivered_at": 42
    });
    assert!(store.record_receipt(key, &receipt, 42).is_err());
    assert!(store.has_saved_receipt(key).unwrap());
    assert!(store.retry_with_same_key(key, 100).is_err());
    assert!(!store.expire_attempt(key, 1, 100).unwrap());
    let recovery = store.recover_side_effects(100).unwrap();
    assert_eq!(recovery.len(), 1);
    assert_eq!(recovery[0].idempotency_key, "actually-unknown");
    assert!(store.retry_saved_receipts().is_err());
    assert_eq!(
        store.get_side_effect(key).unwrap().unwrap().status,
        SideEffectStatus::Attempted
    );
    drop(store);

    let reopened = ArcStore::open_bundle(dir.path()).unwrap();
    let pending = reopened.get_side_effect(key).unwrap().unwrap();
    assert_eq!(
        reopened.returned_receipt(&pending).unwrap().as_ref(),
        Some(&receipt)
    );
    assert!(reopened.has_saved_receipt(key).unwrap());
    assert!(reopened.retry_saved_receipts().is_err());
    assert!(reopened.retry_planned_attempt(key, 1, 101).is_err());
    db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    assert_eq!(reopened.retry_saved_receipts().unwrap(), 1);
    let saved = reopened.get_side_effect(key).unwrap().unwrap();
    assert_eq!(saved.status, SideEffectStatus::Receipt);
    assert_eq!(saved.attempts, 1);
    assert_eq!(saved.receipt, Some(receipt));
    assert_eq!(reopened.returned_receipt(&pending).unwrap(), saved.receipt);
    assert_eq!(saved.resolved_at_ms, Some(42));
    assert!(!reopened.has_saved_receipt(key).unwrap());
    assert_eq!(reopened.retry_saved_receipts().unwrap(), 0);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn stale_delivery_evidence_cannot_settle_a_new_attempt_or_recreate_a_row() {
    for mutation in [
        "UPDATE side_effect_journal SET attempts = 2",
        "UPDATE side_effect_journal SET digest = 'replacement'",
        "UPDATE side_effect_journal SET status = 'cleared'",
        "DELETE FROM side_effect_journal",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let db = Connection::open(store.path()).unwrap();
        attempted(&store, "delivered");
        block(&db);
        assert!(
            store
                .record_receipt("delivered", &json!({"id": "actual"}), 2)
                .is_err()
        );
        let original = store.get_side_effect("delivered").unwrap().unwrap();
        db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
        assert!(store.clear_attempt("delivered", 1, 3).is_err());
        db.execute_batch(mutation).unwrap();
        assert!(store.returned_receipt(&original).is_err(), "{mutation}");
        if let Some(newer) = store.get_side_effect("delivered").unwrap() {
            assert!(store.returned_receipt(&newer).is_err(), "{mutation}");
        }
        assert!(store.retry_saved_receipts().is_err(), "{mutation}");
        assert!(store.has_saved_receipt("delivered").unwrap());
        assert!(!store.send_never_left("delivered").unwrap(), "{mutation}");
        assert!(
            store
                .get_side_effect("delivered")
                .unwrap()
                .is_none_or(|r| r.receipt.is_none()),
            "{mutation}"
        );
    }
}

#[test]
fn corrupt_evidence_does_not_block_another_receipt_or_hide_an_unknown_send() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let db = Connection::open(store.path()).unwrap();
    block(&db);
    for key in ["damaged", "intact"] {
        attempted(&store, key);
        assert!(store.record_receipt(key, &json!({"id": key}), 2).is_err());
    }
    let evidence_dir = store.path().with_extension("receipts");
    for entry in std::fs::read_dir(&evidence_dir).unwrap() {
        let path = entry.unwrap().path();
        let body: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        if body["key"] == "damaged" {
            std::fs::write(&path, b"{").unwrap();
        }
    }
    attempted(&store, "unknown");
    db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    assert!(store.retry_saved_receipts().is_err());
    assert_eq!(
        store.get_side_effect("intact").unwrap().unwrap().receipt,
        Some(json!({"id": "intact"}))
    );
    let recovery = store.recover_side_effects(100).unwrap();
    assert_eq!(recovery.len(), 1);
    assert_eq!(recovery[0].idempotency_key, "unknown");
    assert!(store.has_saved_receipt("damaged").unwrap());
}

#[test]
fn ordinary_receipts_keep_the_first_result_without_creating_fallback_files() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    attempted(&store, "normal");
    store
        .record_receipt("normal", &json!({"id": "first"}), 2)
        .unwrap();
    store
        .record_receipt("normal", &json!({"id": "later"}), 3)
        .unwrap();
    assert_eq!(
        store.get_side_effect("normal").unwrap().unwrap().receipt,
        Some(json!({"id": "first"}))
    );
    assert!(!store.path().with_extension("receipts").exists());
}

#[test]
fn a_later_receipt_cannot_replace_the_first_returned_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let db = Connection::open(store.path()).unwrap();
    attempted(&store, "delivered");
    block(&db);
    let first = json!({"external_message_id": "first", "other_message_ids": ["part-two"]});
    assert!(store.record_receipt("delivered", &first, 2).is_err());
    db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    store
        .record_receipt("delivered", &json!({"id": "later"}), 3)
        .unwrap();
    let row = store.get_side_effect("delivered").unwrap().unwrap();
    assert_eq!(row.receipt, Some(first));
    assert_eq!(row.resolved_at_ms, Some(2));
    assert!(!store.has_saved_receipt("delivered").unwrap());
}

#[test]
fn live_evidence_survives_failure_of_both_database_and_fallback_storage() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let other = ArcStore::open_bundle(dir.path()).unwrap();
    let db = Connection::open(store.path()).unwrap();
    attempted(&store, "delivered");
    block(&db);
    let obstruction = store.path().with_extension("receipts");
    std::fs::write(&obstruction, b"synthetic obstruction").unwrap();
    let receipt = json!({"id": "actual"});
    assert!(store.record_receipt("delivered", &receipt, 2).is_err());
    assert!(other.has_saved_receipt("delivered").unwrap());
    assert!(other.retry_with_same_key("delivered", 3).is_err());
    assert!(!other.expire_attempt("delivered", 1, 3).unwrap());
    assert!(other.recover_side_effects(3).unwrap().is_empty());
    db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    assert_eq!(other.retry_saved_receipts().unwrap(), 1);
    assert_eq!(
        store.get_side_effect("delivered").unwrap().unwrap().receipt,
        Some(receipt)
    );
    std::fs::remove_file(obstruction).unwrap();
}

#[test]
fn returned_receipt_is_durable_even_when_the_journal_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let db = Connection::open(store.path()).unwrap();
    attempted(&store, "unreadable");
    db.execute_batch("ALTER TABLE side_effect_journal RENAME TO hidden_journal")
        .unwrap();
    let receipt = json!({"external_message_id": "already-arrived"});
    assert!(store.record_receipt("unreadable", &receipt, 2).is_err());
    assert!(store.has_saved_receipt("unreadable").unwrap());
    drop(store);
    db.execute_batch("ALTER TABLE hidden_journal RENAME TO side_effect_journal")
        .unwrap();
    let reopened = ArcStore::open_bundle(dir.path()).unwrap();
    assert_eq!(reopened.retry_saved_receipts().unwrap(), 1);
    let row = reopened.get_side_effect("unreadable").unwrap().unwrap();
    assert_eq!(row.receipt, Some(receipt));
    assert_eq!(row.resolved_at_ms, Some(2));
    assert_eq!(row.attempts, 1);
}

#[test]
fn a_late_lookup_keeps_its_binding_when_the_reopened_journal_becomes_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    attempted(&store, "late");
    store.quarantine_side_effect("late", 2).unwrap();
    drop(store);
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let record = store.get_side_effect("late").unwrap().unwrap();
    let db = Connection::open(store.path()).unwrap();
    db.execute_batch("ALTER TABLE side_effect_journal RENAME TO hidden_journal")
        .unwrap();
    let receipt = json!({"external_message_id": "late-arrival"});
    assert!(store.record_receipt_for(&record, &receipt, 3).is_err());
    drop(store);
    db.execute_batch("ALTER TABLE hidden_journal RENAME TO side_effect_journal")
        .unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    assert_eq!(store.retry_saved_receipts().unwrap(), 1);
    let recovered = store.get_side_effect("late").unwrap().unwrap();
    assert_eq!(recovered.receipt, Some(receipt));
    assert_eq!(recovered.attempts, 1);
}

#[test]
fn an_unreadable_journal_cannot_rebind_an_old_receipt_to_a_new_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let db = Connection::open(store.path()).unwrap();
    attempted(&store, "still-uncertain");
    assert_eq!(store.retry_with_same_key("still-uncertain", 2).unwrap(), 2);
    db.execute_batch("ALTER TABLE side_effect_journal RENAME TO hidden_journal")
        .unwrap();
    assert!(
        store
            .record_attempt_receipt("still-uncertain", 1, &json!({"id": "old"}), 3)
            .is_err()
    );
    assert!(!store.has_saved_receipt("still-uncertain").unwrap());
    drop(store);
    db.execute_batch("ALTER TABLE hidden_journal RENAME TO side_effect_journal")
        .unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    assert_eq!(store.retry_saved_receipts().unwrap(), 0);
    let row = store.get_side_effect("still-uncertain").unwrap().unwrap();
    assert_eq!(row.status, SideEffectStatus::Attempted);
    assert_eq!(row.attempts, 2);
    assert_eq!(row.receipt, None);
}

#[test]
fn an_unverified_strict_receipt_does_not_block_a_reopened_newer_attempt() {
    for expected in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        attempted(&store, "reopened");
        store.retry_with_same_key("reopened", 2).unwrap();
        drop(store);
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let db = Connection::open(store.path()).unwrap();
        db.execute_batch("ALTER TABLE side_effect_journal RENAME TO hidden_journal")
            .unwrap();
        let receipt = json!({"id": "returned"});
        assert!(
            store
                .record_attempt_receipt("reopened", expected, &receipt, 3)
                .is_err()
        );
        db.execute_batch("ALTER TABLE hidden_journal RENAME TO side_effect_journal")
            .unwrap();
        if expected == 1 {
            assert!(!store.has_saved_receipt("reopened").unwrap());
            assert_eq!(store.retry_saved_receipts().unwrap(), 0);
            assert_eq!(store.retry_planned_attempt("reopened", 2, 4).unwrap(), 3);
            assert!(
                store
                    .get_side_effect("reopened")
                    .unwrap()
                    .unwrap()
                    .receipt
                    .is_none()
            );
        } else {
            assert_eq!(store.retry_saved_receipts().unwrap(), 1);
            assert_eq!(
                store.get_side_effect("reopened").unwrap().unwrap().receipt,
                Some(receipt)
            );
        }
    }
}

#[test]
fn unknown_recovery_keeps_uncertainty_and_returned_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let db = Connection::open(store.path()).unwrap();
    for key in ["late-receipt", "actually-unknown"] {
        attempted(&store, key);
        store.quarantine_side_effect(key, 2).unwrap();
    }
    block(&db);
    assert!(
        store
            .record_receipt("late-receipt", &json!({"id": "late"}), 3)
            .is_err()
    );
    assert_eq!(store.restore_given_up().unwrap(), 0);
    assert_eq!(
        store
            .get_side_effect("actually-unknown")
            .unwrap()
            .unwrap()
            .status,
        SideEffectStatus::Unknown
    );
    assert_eq!(
        store
            .get_side_effect("late-receipt")
            .unwrap()
            .unwrap()
            .status,
        SideEffectStatus::Unknown
    );
    assert!(store.clear_side_effect("late-receipt", 1_002).is_err());
    db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    assert_eq!(store.retry_saved_receipts().unwrap(), 1);
    let row = store.get_side_effect("late-receipt").unwrap().unwrap();
    assert_eq!(row.receipt, Some(json!({"id": "late"})));
    assert_eq!(row.attempts, 1);
}

#[test]
fn returned_delivery_cannot_be_refused_or_withdrawn() {
    for operation in [
        "refuse",
        "attempt-refuse",
        "withdraw",
        "late-refuse",
        "failed-send",
    ] {
        for delivered in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = ArcStore::open_bundle(dir.path()).unwrap();
            let db = Connection::open(store.path()).unwrap();
            attempted(&store, "guarded");
            let before = if operation == "late-refuse" {
                store.quarantine_side_effect("guarded", 2).unwrap();
                SideEffectStatus::Unknown
            } else {
                SideEffectStatus::Attempted
            };
            if delivered {
                block(&db);
                assert!(
                    store
                        .record_receipt("guarded", &json!({"id":"actual"}), 3)
                        .is_err()
                );
            }

            let result = match operation {
                "refuse" => store.record_refusal("guarded", None, 4),
                "attempt-refuse" => store.record_attempt_refusal("guarded", 1, 4),
                "withdraw" => store.withdraw_side_effect("guarded", 4),
                "late-refuse" => store.refuse_unconfirmed("guarded", 4),
                "failed-send" => store
                    .record_failed_send("guarded", Some(1), "offline", 4)
                    .map(|saved| assert!(saved)),
                _ => unreachable!(),
            };
            if delivered {
                assert!(result.is_err(), "{operation}");
                assert_eq!(
                    store.get_side_effect("guarded").unwrap().unwrap().status,
                    before
                );
                db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
                assert_eq!(store.retry_saved_receipts().unwrap(), 1);
                assert_eq!(
                    store.get_side_effect("guarded").unwrap().unwrap().receipt,
                    Some(json!({"id":"actual"}))
                );
            } else {
                result.unwrap();
                assert!(
                    store
                        .get_side_effect("guarded")
                        .unwrap()
                        .is_none_or(|row| row.status == SideEffectStatus::Cleared)
                );
            }
        }
    }
}

#[test]
fn receipt_recovery_reports_the_previous_state_once_without_holding_its_gate() {
    for committed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ArcStore::open_bundle(dir.path()).unwrap();
        attempted(&store, "late");
        store.quarantine_side_effect("late", 2).unwrap();
        let original = store.get_side_effect("late").unwrap().unwrap();
        let db = Connection::open(store.path()).unwrap();
        block(&db);
        let receipt = json!({"id":"actual"});
        assert!(store.record_receipt_for(&original, &receipt, 3).is_err());
        let mut calls = 0;
        assert!(store.retry_saved_receipts_with(|_, _| calls += 1).is_err());
        assert_eq!(calls, 0);
        db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
        if committed {
            db.execute("UPDATE side_effect_journal SET status = 'receipt', receipt = ?1 WHERE idempotency_key = 'late'",
                [receipt.to_string()]).unwrap();
            drop(store);
            store = ArcStore::open_bundle(dir.path()).unwrap();
        }
        let mut saved = |before: &ouro_arc::SideEffectRecord, was_unknown: bool| {
            assert_eq!(
                before.status,
                if committed {
                    SideEffectStatus::Receipt
                } else {
                    SideEffectStatus::Unknown
                }
            );
            assert!(was_unknown);
            assert_eq!(before.idempotency_key, "late");
            assert!(!store.has_saved_receipt("late").unwrap());
            assert_eq!(
                store.get_side_effect("late").unwrap().unwrap().receipt,
                Some(receipt.clone())
            );
            calls += 1;
        };
        assert_eq!(store.retry_saved_receipts_with(&mut saved).unwrap(), 1);
        assert_eq!(store.retry_saved_receipts_with(&mut saved).unwrap(), 0);
        assert_eq!(calls, 1);
        assert!(!store.record_receipt_for(&original, &receipt, 4).unwrap());
    }
}
