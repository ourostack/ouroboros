use crate::common::{bundle, store_in};
use ouro_arc::{ArcError, ArcStore, KIND_OBLIGATIONS_INNER, Lane, TYPED_KINDS, bundle_db_path};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Item {
    title: String,
}

fn item(t: &str) -> Item {
    Item { title: t.into() }
}

#[test]
fn open_sets_wal_and_schema_version_and_reopen_is_idempotent() {
    let b = bundle();
    let store = store_in(b.path());
    assert_eq!(store.schema_version().unwrap(), ouro_arc::SCHEMA_VERSION);
    store
        .put_record("cares", "care-1", &json!({"a": 1}))
        .unwrap();
    drop(store);
    let raw = Connection::open(bundle_db_path(b.path())).unwrap();
    let mode: String = raw
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    drop(raw);
    let again = store_in(b.path());
    assert_eq!(again.schema_version().unwrap(), ouro_arc::SCHEMA_VERSION);
    assert_eq!(again.list("cares").unwrap().len(), 1);
}

#[test]
fn an_existing_store_gains_model_calls_without_blocking_rollback() {
    let b = bundle();
    let store = store_in(b.path());
    let version = store.schema_version().unwrap();
    store.put_record("cares", "keep", &json!({"a":1})).unwrap();
    drop(store);
    let raw = Connection::open(bundle_db_path(b.path())).unwrap();
    raw.execute_batch("DROP VIEW monitor_usage; DROP TABLE model_call_wakes; DROP TABLE model_turn_actions; DROP TABLE model_calls").unwrap();
    drop(raw);
    let upgraded = store_in(b.path());
    assert_eq!(upgraded.schema_version().unwrap(), version);
    assert_eq!(upgraded.list("cares").unwrap().len(), 1);
    assert_eq!(
        upgraded
            .query_table_readonly("model_calls", &Default::default(), Default::default())
            .unwrap()
            .row_count,
        0
    );
}

#[test]
fn a_replayed_call_refines_cache_counts_and_keeps_an_earlier_approved_write() {
    let b = bundle();
    let store = store_in(b.path());
    store.note_model_call_outcome("turn", true).unwrap();
    let mut call = ouro_core::ModelCall {
        started_ms: 1,
        requested_model: None,
        model: "tried".into(),
        account: Some("provider".into()),
        id: "first".into(),
        response_id: None,
        actual_model: None,
        usage: None,
    };
    let record = |store: &ArcStore, call: &ouro_core::ModelCall, end| {
        store
            .record_model_call("turn", "scheduled:watch", "requested", call, end, &[])
            .unwrap();
    };
    record(&store, &call, None);
    call.response_id = Some("answer".into());
    call.usage = Some(ouro_core::Usage {
        input_tokens: 100,
        ..Default::default()
    });
    record(&store, &call, None);
    drop(store);
    let store = store_in(b.path());
    let partial = store
        .query_readonly(
            "SELECT input_tokens, ended_ms FROM model_calls",
            Default::default(),
        )
        .unwrap();
    assert_eq!(partial.rows, [json!({"input_tokens":100,"ended_ms":null})]);
    call.id = "retry".into();
    call.usage = Some(ouro_core::Usage {
        input_tokens: 20,
        cache_read_tokens: 80,
        output_tokens: 5,
        ..Default::default()
    });
    record(&store, &call, Some(3));
    store.note_model_call_outcome("turn", false).unwrap();
    let rows = store.query_readonly("SELECT input_tokens, cached_input_tokens, output_tokens, outcome, ended_ms FROM model_calls",Default::default()).unwrap();
    assert_eq!(
        rows.rows,
        [
            json!({"input_tokens":20,"cached_input_tokens":80,"output_tokens":5,"outcome":"acted","ended_ms":3})
        ]
    );
}

#[test]
fn a_turns_earlier_delivery_and_its_childs_later_wake_have_separate_outcomes() {
    let b = bundle();
    let store = store_in(b.path());
    let call = ouro_core::ModelCall {
        id: "late".into(),
        started_ms: 9,
        model: "m".into(),
        requested_model: None,
        response_id: None,
        actual_model: None,
        account: None,
        usage: None,
    };
    let wake = ouro_arc::ModelWake {
        habit_id: "watch".into(),
        wake_number: 1,
        wake_ms: 8,
    };
    store
        .record_model_call("parent", "chat/sub-1", "m", &call, Some(10), &[wake])
        .unwrap();
    store.note_model_call_outcome("parent", true).unwrap();
    store
        .note_inline_outcome("parent", "chat", true, None)
        .unwrap();
    store
        .note_inline_outcome("parent", "chat/sub-1", false, None)
        .unwrap();
    let read = |sql| store.query_readonly(sql, Default::default()).unwrap().rows;
    assert_eq!(
        read("SELECT outcome FROM model_calls"),
        [json!({"outcome":"acted"})]
    );
    assert_eq!(
        read("SELECT outcome FROM monitor_usage"),
        [json!({"outcome":"rested"})]
    );
}

#[test]
fn newer_schema_is_refused() {
    let b = bundle();
    drop(store_in(b.path()));
    let raw = Connection::open(bundle_db_path(b.path())).unwrap();
    raw.execute_batch("PRAGMA user_version = 99").unwrap();
    drop(raw);
    let err = ArcStore::open_bundle(b.path()).unwrap_err();
    assert!(
        matches!(err, ArcError::SchemaTooNew { found: 99, .. }),
        "{err}"
    );
}

#[test]
fn failed_transaction_leaves_nothing() {
    let b = bundle();
    let store = store_in(b.path());
    let err = store
        .transaction(|tx| {
            tx.put_record("cares", "c1", &json!({}))?;
            tx.put_record("obligations", "o1", &json!({}))?;
            Err::<(), _>(ArcError::Invalid {
                what: "test",
                detail: "abort".into(),
            })
        })
        .unwrap_err();
    assert!(matches!(err, ArcError::Invalid { .. }));
    assert!(store.list("cares").unwrap().is_empty());
    assert!(store.list("obligations").unwrap().is_empty());

    store.put_record("cares", "dup", &json!({})).unwrap();
    let err = store
        .transaction(|tx| {
            tx.put_record("cares", "fresh", &json!({}))?;
            tx.put_record("cares", "dup", &json!({}))
        })
        .unwrap_err();
    assert!(matches!(err, ArcError::AlreadyExists { .. }));
    assert!(store.get_record("cares", "fresh").unwrap().is_none());
}

#[test]
fn committed_data_survives_an_unclean_close() {
    let b = bundle();
    let store = store_in(b.path());
    store.put_record("cares", "c1", &json!({"k": "v"})).unwrap();
    store
        .cas_update("cares", "c1", 1, &json!({"k": "v2"}))
        .unwrap();
    store.append_trace_line("case-1", &json!({"n": 1})).unwrap();
    // No Drop, no checkpoint: the connection and its WAL are abandoned like a crash.
    std::mem::forget(store);
    let reopened = store_in(b.path());
    let rec = reopened.get_record("cares", "c1").unwrap().unwrap();
    assert_eq!((rec.generation, rec.body), (2, json!({"k": "v2"})));
    assert_eq!(
        reopened.trace_lines("case-1").unwrap(),
        vec![json!({"n": 1})]
    );
}

#[test]
fn cas_conflict_is_typed_and_loses_nothing() {
    let b = bundle();
    let store = store_in(b.path());
    assert_eq!(
        store.put_record("cares", "i1", &json!({"v": 0})).unwrap(),
        1
    );
    assert_eq!(
        store
            .cas_update("cares", "i1", 1, &json!({"v": 1}))
            .unwrap(),
        2
    );
    match store
        .cas_update("cares", "i1", 1, &json!({"v": "stale"}))
        .unwrap_err()
    {
        ArcError::Conflict {
            expected: 1,
            actual: 2,
            ..
        } => {}
        other => panic!("{other}"),
    }
    assert_eq!(
        store.get_record("cares", "i1").unwrap().unwrap().body,
        json!({"v": 1})
    );
    assert!(matches!(
        store
            .cas_update("cares", "nope", 1, &json!({}))
            .unwrap_err(),
        ArcError::NotFound { .. }
    ));
}

#[test]
fn typed_layers_round_trip_each_kind() {
    let b = bundle();
    let s = store_in(b.path());
    s.obligations(Lane::Outward).put("x", &item("out")).unwrap();
    s.obligations(Lane::Inner).put("x", &item("in")).unwrap();
    assert_eq!(
        s.obligations(Lane::Outward)
            .get::<Item>("x")
            .unwrap()
            .unwrap()
            .body,
        item("out")
    );
    assert_eq!(
        s.obligations(Lane::Inner)
            .get::<Item>("x")
            .unwrap()
            .unwrap()
            .body,
        item("in")
    );
    assert_eq!(s.obligations(Lane::Inner).list::<Item>().unwrap().len(), 1);
    let lane: String = Connection::open(bundle_db_path(b.path()))
        .unwrap()
        .query_row(
            "SELECT group_concat(lane) FROM (SELECT lane FROM obligations ORDER BY lane)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(lane, "inner,outward");

    let handles = [s.cares(), s.habits(), s.scheduled_tasks()];
    for h in &handles {
        assert_eq!(h.put("a", &item("one")).unwrap(), 1);
        assert_eq!(h.update("a", 1, &item("two")).unwrap(), 2);
        assert!(matches!(
            h.update("a", 1, &item("x")).unwrap_err(),
            ArcError::Conflict { .. }
        ));
        assert!(matches!(
            h.put("a", &item("dup")).unwrap_err(),
            ArcError::AlreadyExists { .. }
        ));
        let rec = h.get::<Item>("a").unwrap().unwrap();
        assert_eq!((rec.generation, rec.body), (2, item("two")));
        assert_eq!(h.list::<Item>().unwrap().len(), 1);
    }
    // Same id across kinds stays separate.
    assert_eq!(s.list("cares").unwrap().len(), 1);
    for kind in TYPED_KINDS {
        let read = s.list(kind).unwrap().len() as u64;
        assert_eq!(s.count(kind).unwrap(), read, "{kind}");
    }
    assert_eq!(s.list("habits").unwrap().len(), 1);
    assert!(TYPED_KINDS.contains(&"obligations/inner"));
}

#[test]
fn generic_kinds_use_arc_records() {
    let b = bundle();
    let s = store_in(b.path());
    s.put_record("claims", "c-1", &json!({"x": 1})).unwrap();
    s.put_record("friends/state", "c-1", &json!({"x": 2}))
        .unwrap();
    assert_eq!(
        s.get_record("claims", "c-1").unwrap().unwrap().body,
        json!({"x": 1})
    );
    assert_eq!(s.list("friends/state").unwrap().len(), 1);
    assert!(s.put_record("claims", "../escape", &json!({})).is_err());
    assert!(
        s.put_record("obligations", "inner/sneaky", &json!({}))
            .is_err()
    );
}

#[test]
fn corrupt_rows_fail_loud() {
    let b = bundle();
    let s = store_in(b.path());
    s.put_record("cares", "good", &json!({"title": "ok"}))
        .unwrap();
    let raw = Connection::open(bundle_db_path(b.path())).unwrap();
    raw.execute_batch("PRAGMA ignore_check_constraints = ON")
        .unwrap();
    raw.execute(
        "INSERT INTO cares (id, body, generation) VALUES ('bad', '{not json', 1)",
        [],
    )
    .unwrap();
    raw.execute(
        "INSERT INTO cares (id, body, generation) VALUES ('shape', '{\"title\": 5}', 1)",
        [],
    )
    .unwrap();
    assert!(matches!(
        s.get_record("cares", "bad").unwrap_err(),
        ArcError::CorruptRow { .. }
    ));
    assert!(matches!(
        s.list("cares").unwrap_err(),
        ArcError::CorruptRow { .. }
    ));
    // Valid JSON of the wrong shape fails the typed layer, not silently defaulting.
    assert!(matches!(
        s.cares().get::<Item>("shape").unwrap_err(),
        ArcError::CorruptRow { .. }
    ));
    assert!(s.cares().get::<Item>("good").unwrap().is_some());
}

#[test]
fn flight_events_and_traces_append_in_order() {
    let b = bundle();
    let s = store_in(b.path());
    assert_eq!(
        s.append_flight_event("2026-01-02", &json!({"n": 1}))
            .unwrap(),
        1
    );
    assert_eq!(
        s.append_flight_event("2026-01-02", &json!({"n": 2}))
            .unwrap(),
        2
    );
    assert!(s.append_flight_event("yesterday", &json!({})).is_err());
    assert_eq!(
        s.flight_events("2026-01-02").unwrap(),
        vec![json!({"n": 1}), json!({"n": 2})]
    );
}

#[test]
fn counters_are_counts_only() {
    let b = bundle();
    let s = store_in(b.path());
    assert_eq!(s.incr_counter("turns.completed", 1).unwrap(), 1);
    assert_eq!(s.incr_counter("turns.completed", 4).unwrap(), 5);
    assert_eq!(s.counter("turns.completed").unwrap(), 5);
    assert_eq!(s.counter("never").unwrap(), 0);
    assert!(s.incr_counter("has spaces and content", 1).is_err());
    assert_eq!(
        s.counters().unwrap(),
        vec![("turns.completed".to_string(), 5)]
    );
}

#[test]
fn counters_read_and_prune_by_prefix() {
    let b = bundle();
    let s = store_in(b.path());
    s.incr_counter("use:2026-01-01:tool:a:calls", 2).unwrap();
    s.incr_counter("use:2026-02-01:tool:a:calls", 3).unwrap();
    s.incr_counter("turns.completed", 1).unwrap();
    assert_eq!(
        s.counters_with_prefix("use:").unwrap(),
        vec![
            ("use:2026-01-01:tool:a:calls".to_string(), 2),
            ("use:2026-02-01:tool:a:calls".to_string(), 3),
        ]
    );
    assert_eq!(s.prune_counters("use:", "use:2026-02-01").unwrap(), 1);
    assert_eq!(
        s.counters().unwrap(),
        vec![
            ("turns.completed".to_string(), 1),
            ("use:2026-02-01:tool:a:calls".to_string(), 3),
        ]
    );
}

#[test]
fn day_from_ms_is_utc_calendar() {
    assert_eq!(ouro_arc::day_from_ms(0), "1970-01-01");
    assert_eq!(ouro_arc::day_from_ms(1_709_164_800_000), "2024-02-29");
    assert_eq!(ouro_arc::day_from_ms(1_709_251_199_999), "2024-02-29");
    assert_eq!(ouro_arc::day_from_ms(1_709_251_200_000), "2024-03-01");
}

#[test]
fn concurrent_open_on_fresh_database_never_fails_with_database_is_locked() {
    use std::sync::{Arc, Barrier};

    const THREADS: usize = 8;
    const ROUNDS: usize = 8;

    for round in 0..ROUNDS {
        let b = bundle();
        let db = bundle_db_path(b.path());
        let barrier = Arc::new(Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for idx in 0..THREADS {
            let db = db.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut context = String::new();
                barrier.wait();
                let store = ArcStore::open_with_busy_report(&db, |report| {
                    context = format!(" ({report})");
                })
                .unwrap_or_else(|e| {
                    panic!("round {round} thread {idx} failed to open fresh db: {e}{context}")
                });
                assert_eq!(store.schema_version().unwrap(), ouro_arc::SCHEMA_VERSION);
                store
                    .put_record("cares", &format!("care-{idx}"), &json!({"idx": idx}))
                    .unwrap_or_else(|e| {
                        panic!("round {round} thread {idx} failed to write after open: {e}")
                    });
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let verify = ArcStore::open(&db).unwrap();
        assert_eq!(verify.list("cares").unwrap().len(), THREADS);
        let raw = Connection::open(&db).unwrap();
        let mode: String = raw
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }
}

#[test]
fn open_and_write_wait_for_active_writer_and_rollback_to_wal_transition() {
    use rusqlite::TransactionBehavior;
    use std::time::Duration;

    // Part A: Existing WAL database with an active writer holding BEGIN IMMEDIATE.
    let wal_bundle = bundle();
    let wal_db = bundle_db_path(wal_bundle.path());
    drop(ArcStore::open(&wal_db).unwrap());

    let mut holder = Connection::open(&wal_db).unwrap();
    holder.busy_timeout(Duration::from_secs(5)).unwrap();
    let tx = holder
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let db_for_worker = wal_db.clone();
    let worker = std::thread::spawn(move || {
        let store = ArcStore::open(&db_for_worker).unwrap();
        store
            .put_record("cares", "after-lock", &json!({"ok": true}))
            .unwrap();
    });
    std::thread::sleep(Duration::from_millis(150));
    tx.commit().unwrap();
    drop(holder);
    worker.join().unwrap();

    let verify_wal = ArcStore::open(&wal_db).unwrap();
    assert!(
        verify_wal
            .get_record("cares", "after-lock")
            .unwrap()
            .is_some()
    );

    // Part B: Rollback-mode (DELETE) database with an EXCLUSIVE lock held while `ArcStore::open`
    // transitions it to WAL mode.
    let del_bundle = bundle();
    let del_db = bundle_db_path(del_bundle.path());
    std::fs::create_dir_all(del_db.parent().unwrap()).unwrap();
    {
        let setup = Connection::open(&del_db).unwrap();
        setup
            .execute_batch(
                "PRAGMA journal_mode = DELETE; CREATE TABLE seed (id INTEGER PRIMARY KEY);",
            )
            .unwrap();
    }
    let mut exclusive_holder = Connection::open(&del_db).unwrap();
    exclusive_holder
        .busy_timeout(Duration::from_secs(5))
        .unwrap();
    let exclusive_tx = exclusive_holder
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .unwrap();
    let db_for_opener = del_db.clone();
    let opener = std::thread::spawn(move || ArcStore::open(&db_for_opener).unwrap());
    std::thread::sleep(Duration::from_millis(150));
    exclusive_tx.commit().unwrap();
    drop(exclusive_holder);

    let store = opener.join().unwrap();
    assert_eq!(store.schema_version().unwrap(), ouro_arc::SCHEMA_VERSION);
    let raw = Connection::open(&del_db).unwrap();
    let mode: String = raw
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
}

#[test]
fn an_intention_is_stored_as_a_promise_and_one_that_lapsed_is_open_again() {
    let b = bundle();
    let s = store_in(b.path());
    let refused = s.put_record("intentions", "i", &json!({})).unwrap_err();
    assert!(
        refused.to_string().contains("obligations/inner"),
        "{refused}"
    );
    let db = Connection::open(bundle_db_path(b.path())).unwrap();
    for (table, id, status) in [
        ("intentions", "int-a", "lapsed"),
        ("intentions", "int-b", "done"),
        ("commitments", "com-c", "active"),
    ] {
        db.execute(
            &format!("INSERT INTO {table} (id, body, generation) VALUES (?1, ?2, 1)"),
            [id, &json!({"content": id, "status": status}).to_string()],
        )
        .unwrap();
    }
    assert_eq!(s.fold_old_promises().unwrap(), 3);
    assert_eq!(s.fold_old_promises().unwrap(), 0);
    let open = |id| {
        let record = s.get_record(KIND_OBLIGATIONS_INNER, id).unwrap().unwrap();
        ouro_arc::lifecycle_open(KIND_OBLIGATIONS_INNER, &record.body)
    };
    assert_eq!(
        ["int-a", "int-b", "com-c"].map(open),
        [Some(true), Some(false), Some(true)]
    );
}

#[test]
fn a_rebuild_reads_an_old_intention_file_as_a_promise_unless_the_promise_is_there_too() {
    let b = bundle();
    let write = |rel: &str, status: &str| {
        let path = b.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, json!({"status": status}).to_string()).unwrap();
    };
    write("arc/intentions/only.json", "lapsed");
    write("arc/intentions/both.json", "open");
    write("arc/obligations/inner/both.json", "moot");
    let s = store_in(b.path());
    ouro_arc::rebuild_from_snapshots(b.path(), &s).unwrap();
    let status = |id| {
        let record = s.get_record(KIND_OBLIGATIONS_INNER, id).unwrap().unwrap();
        record.body["status"].clone()
    };
    assert_eq!(
        (status("only"), status("both")),
        (json!("lapsed"), json!("moot"))
    );
}
