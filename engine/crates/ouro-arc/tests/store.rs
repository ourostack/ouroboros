#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{bundle, store_in};
use ouro_arc::{ArcError, ArcStore, Lane, TYPED_KINDS, bundle_db_path};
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
        store
            .put_record("intentions", "i1", &json!({"v": 0}))
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .cas_update("intentions", "i1", 1, &json!({"v": 1}))
            .unwrap(),
        2
    );
    match store
        .cas_update("intentions", "i1", 1, &json!({"v": "stale"}))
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
        store.get_record("intentions", "i1").unwrap().unwrap().body,
        json!({"v": 1})
    );
    assert!(matches!(
        store
            .cas_update("intentions", "nope", 1, &json!({}))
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

    let handles = [
        s.cares(),
        s.intentions(),
        s.commitments(),
        s.habits(),
        s.scheduled_tasks(),
    ];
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
    assert_eq!(s.list("habits").unwrap().len(), 1);
    assert!(TYPED_KINDS.contains(&"commitments"));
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
fn day_from_ms_is_utc_calendar() {
    assert_eq!(ouro_arc::day_from_ms(0), "1970-01-01");
    assert_eq!(ouro_arc::day_from_ms(1_709_164_800_000), "2024-02-29");
    assert_eq!(ouro_arc::day_from_ms(1_709_251_199_999), "2024-02-29");
    assert_eq!(ouro_arc::day_from_ms(1_709_251_200_000), "2024-03-01");
}
