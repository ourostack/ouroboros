use crate::common::{bundle, store_in};
use ouro_arc::{
    ArcError, ArcStore, KIND_OBLIGATIONS_INNER, KIND_SCHEDULED_TASKS, Lane, Place, QueryOptions,
    Source, TYPED_KINDS, TableLookupFilter, bundle_db_path, sync_bundle_habits_dir,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Item {
    title: String,
}

fn item(t: &str) -> Item {
    Item { title: t.into() }
}

#[test]
fn older_call_rows_stay_unknown_and_turn_activity_survives_call_updates() {
    use ouro_arc::{InboundEvent, ModelCallRow, query_readonly_sql};

    let b = bundle();
    let store = store_in(b.path());
    let path = store.path().to_path_buf();
    drop(store);
    let old = Connection::open(&path).unwrap();
    old.execute_batch(
        "ALTER TABLE model_calls DROP COLUMN turn_id;
         ALTER TABLE model_calls DROP COLUMN requested_model;
         ALTER TABLE model_calls DROP COLUMN actual_model;
         ALTER TABLE model_calls DROP COLUMN total_input_tokens;
         ALTER TABLE turn_attempts DROP COLUMN outcome;
         ALTER TABLE turn_attempts DROP COLUMN activity_tracked;
         INSERT INTO model_calls (id, started_ms, job, session, model)
         VALUES ('old', 100, 'scheduled:monitor', 'scheduled:monitor', 'old-model');",
    )
    .unwrap();
    drop(old);
    let store = store_in(b.path());
    store
        .record_inbound(
            &InboundEvent {
                transport: "scheduler",
                idempotency_key: "wake",
                payload: &json!({"session":"scheduled:monitor"}),
            },
            101,
        )
        .unwrap();
    let mut call = ModelCallRow {
        id: "call".into(),
        started_ms: 102,
        turn_id: Some("wake".into()),
        requested_model: Some("requested".into()),
        model: "tried".into(),
        actual_model: Some("answered".into()),
        job: "scheduled:monitor".into(),
        session: "scheduled:monitor".into(),
        ..ModelCallRow::default()
    };
    store.record_model_call(&call).unwrap();
    assert!(
        store
            .spent_since(0)
            .unwrap()
            .iter()
            .any(|spent| spent.model == "answered")
    );
    store.note_turn_activity("wake", true).unwrap();
    call.ended_ms = Some(103);
    store.record_model_call(&call).unwrap();
    store.note_turn_activity("wake", false).unwrap();
    drop(store);
    let store = store_in(b.path());
    let rows = query_readonly_sql(
        store.path(),
        "SELECT c.id, c.turn_id, c.requested_model, c.actual_model, c.total_input_tokens, t.outcome \
         FROM model_calls c LEFT JOIN turn_attempts t ON t.inbound_key = c.turn_id ORDER BY c.id",
        QueryOptions::default(),
    )
    .unwrap()
    .rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["outcome"], "acted");
    assert!(
        [
            "turn_id",
            "requested_model",
            "actual_model",
            "total_input_tokens",
            "outcome"
        ]
        .iter()
        .all(|field| rows[1][field].is_null()),
        "{rows:?}"
    );
}

#[test]
fn usage_without_cache_counts_is_totalled_and_usage_without_output_is_not() {
    use ouro_arc::{ModelCallRow, query_readonly_sql};
    use ouro_core::exec::{ReportedUsage, Usage};

    let b = bundle();
    let store = store_in(b.path());
    for (id, tokens) in [
        ("unknown", None),
        (
            "no-output",
            Some(ReportedUsage {
                total_input_tokens: Some(50),
                ..ReportedUsage::default()
            }),
        ),
        (
            "partial",
            Some(ReportedUsage {
                output_tokens: Some(3),
                total_input_tokens: Some(9),
                ..ReportedUsage::default()
            }),
        ),
        (
            "complete",
            Some(
                Usage {
                    input_tokens: 6,
                    cache_read_tokens: 3,
                    output_tokens: 2,
                    ..Usage::default()
                }
                .into(),
            ),
        ),
    ] {
        store
            .record_model_call(&ModelCallRow {
                id: id.into(),
                started_ms: 100,
                job: "scheduled:fictional-monitor".into(),
                model: "fictional".into(),
                tokens,
                ..ModelCallRow::default()
            })
            .unwrap();
    }
    let spent = store.spent_since(0).unwrap().remove(0);
    assert_eq!((spent.calls, spent.counted), (4, 2));
    assert_eq!(
        (spent.tokens.input, spent.tokens.cached, spent.tokens.output),
        (15, 3, 5)
    );
    let hours = store.job_hours_since(0).unwrap().remove(0);
    assert_eq!((hours.calls, hours.counted, hours.tokens), (4, 2, 23));
    drop(store);
    let store = store_in(b.path());
    let rows = query_readonly_sql(
        store.path(),
        "SELECT input_tokens,cached_tokens,output_tokens,total_input_tokens \
         FROM model_calls WHERE id='partial'",
        QueryOptions::default(),
    )
    .unwrap()
    .rows;
    assert!(rows[0]["input_tokens"].is_null() && rows[0]["cached_tokens"].is_null());
    assert_eq!(rows[0]["output_tokens"], 3);
    assert_eq!(rows[0]["total_input_tokens"], 9);
}

#[test]
fn completing_a_legacy_turn_does_not_invent_its_earlier_activity() {
    use ouro_arc::{InboundEvent, query_readonly_sql};

    let b = bundle();
    let store = store_in(b.path());
    for key in ["legacy", "legacy-acted"] {
        store
            .record_inbound(
                &InboundEvent {
                    transport: "scheduler",
                    idempotency_key: key,
                    payload: &json!({"session": "scheduled:fictional-monitor"}),
                },
                100,
            )
            .unwrap();
        store.begin_turn(key, 1, 101).unwrap();
    }
    let path = store.path().to_path_buf();
    drop(store);
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "ALTER TABLE turn_attempts DROP COLUMN outcome;
             ALTER TABLE turn_attempts DROP COLUMN activity_tracked;",
        )
        .unwrap();
    let store = store_in(b.path());
    store.note_turn_activity("legacy", false).unwrap();
    store.complete_turn("legacy").unwrap();
    store.note_turn_activity("legacy-acted", true).unwrap();
    store.complete_turn("legacy-acted").unwrap();
    let rows = query_readonly_sql(
        store.path(),
        "SELECT inbound_key,outcome FROM turn_attempts ORDER BY inbound_key",
        QueryOptions::default(),
    )
    .unwrap()
    .rows;
    assert!(rows[0]["outcome"].is_null(), "{rows:?}");
    assert_eq!(rows[1]["outcome"], "acted");
}

/// `body` read back as a record from before sources, whatever it hints at.
fn unknown_place(store: &ArcStore, kind: &str, id: &str, body: &Value) {
    store.put_record(kind, id, body).unwrap();
    let source = store.record_source(kind, id).unwrap();
    assert_eq!(source, Source::default(), "{body}");
    assert_eq!(source.place, Place::Unknown);
    assert_eq!(&store.get_record(kind, id).unwrap().unwrap().body, body);
}

#[test]
fn a_record_from_before_has_an_unknown_place_whatever_its_body_hints_at() {
    let b = bundle();
    let store = store_in(b.path());
    for (id, body) in [
        (
            "v1",
            json!({"origin": {"channel": "teams", "key": "room", "friendId": "pat"}}),
        ),
        (
            "tool",
            json!({"sourceProvenance": {"source": "track_promise", "ref": "teams:two"}}),
        ),
        ("none", json!({"owedTo": {"friendId": "pat"}})),
    ] {
        unknown_place(&store, "obligations", id, &body);
    }
    let mut task = store.wake_task("old".into(), "job".into(), "pack".into(), "friend", 7);
    task.created_by_session = Some("teams:room".into());
    task.target_sense = Some("teams".into());
    task.target_conversation_id = Some("not-the-author".into());
    unknown_place(&store, KIND_SCHEDULED_TASKS, "old", &json!(task));
    for run in ["scheduled:old", "scheduled:gone"] {
        let source = store.source_for_session(run, Some(9)).unwrap();
        assert_eq!(source, Source::default(), "{run}");
    }
}

#[test]
fn what_a_session_saves_belongs_to_it_and_a_run_to_its_tasks_place() {
    let b = bundle();
    let store = store_in(b.path());
    store.set_machine("mini").unwrap();
    let place = |session: &str| {
        let source = store.source_for_session(session, Some(9)).unwrap();
        assert_eq!(source.machine.as_deref(), Some("mini"));
        source.place
    };
    // What is said in a terminal is said to somebody, on one machine.
    for chat in ["teams:room#thread", "mcp:tool", "cli", "film-look"] {
        assert_eq!(place(chat), Place::Chat(chat.into()));
    }
    assert_eq!(place("habit:asked-for-somewhere"), Place::Unknown);
    assert_eq!(place(""), Place::Unknown);
    let from = store.source_for_session("teams:room", Some(9)).unwrap();
    let mut session = "teams:room".to_string();
    for id in ["first", "second"] {
        let mut task = store.wake_task(id.into(), "job".into(), "pack".into(), "friend", 7);
        task.created_by_session = Some(session);
        let source = task.created_by_session.as_deref().unwrap();
        let source = store.source_for_session(source, Some(9)).unwrap();
        store.create_scheduled_task_from(&task, &source).unwrap();
        session = format!("scheduled:{id}");
        assert_eq!(store.source_for_session(&session, Some(10)).unwrap(), from);
    }
}

#[test]
fn a_habits_run_saves_from_the_chat_it_was_asked_for_in() {
    let b = bundle();
    let store = store_in(b.path());
    store.set_machine("mini").unwrap();
    std::fs::create_dir_all(b.path().join("habits")).unwrap();
    let saved_by = |origin: &str| {
        let text = format!("---\ncadence: 1h\n{origin}---\nAsked for in teams:elsewhere.\n");
        std::fs::write(b.path().join("habits/tide.md"), text).unwrap();
        sync_bundle_habits_dir(b.path(), &store).unwrap();
        store.source_for_session("habit:tide", Some(9)).unwrap()
    };
    let asked = |chat: &str| {
        let by = "Nora (friend_id: nora)";
        let origin = json!({"kind": "requested", "by": by, "chat": chat, "at_ms": 3});
        format!("habit_origin: {origin}\n")
    };
    // Who asked and on which machine aren't claimed: the file is text anybody can edit, and it
    // may have been made on another machine.
    for chat in ["teams:room", "cli"] {
        assert_eq!(saved_by(&asked(chat)), Source::session(chat, Some(3)));
    }
    for origin in [
        "",
        "habit_origin: {\"kind\":\"self\"}\n",
        "habit_origin: teams:room\n",
        &asked(" "),
        &asked("scheduled:one"),
    ] {
        assert_eq!(saved_by(origin).place, Place::Unknown, "{origin}");
    }
}

#[test]
fn an_older_copy_can_learn_the_first_place_but_cannot_replace_it() {
    let b = bundle();
    let store = store_in(b.path());
    let task = store.wake_task("one".into(), "task".into(), "pack".into(), "friend", 1);
    store.create_scheduled_task(&task).unwrap();
    let original = Source::session("teams:first", Some(1));
    let later = Source::session("teams:later", Some(2));
    for source in [&original, &later] {
        store.learn_task_source(&task, &json!(source)).unwrap();
    }
    let kept = || store.source_for_session("scheduled:one", None).unwrap();
    assert_eq!(kept(), original);
    let known = store.get_scheduled_task("one").unwrap().unwrap();
    assert_eq!(known.generation, 1);
    // An older build writes back only what it knows, and that isn't where the source is.
    store
        .cas_update(KIND_SCHEDULED_TASKS, "one", 1, &json!(task))
        .unwrap();
    assert_eq!(kept(), original);
    store.delete_record(KIND_SCHEDULED_TASKS, "one", 2).unwrap();
    assert_eq!(kept(), Source::default());
    store.create_scheduled_task_from(&task, &later).unwrap();
    assert_eq!(kept(), later);
    // One an older build deleted leaves its source, which the next task of that id doesn't get.
    Connection::open(bundle_db_path(b.path()))
        .unwrap()
        .execute("DELETE FROM scheduled_tasks WHERE id = 'one'", [])
        .unwrap();
    store.create_scheduled_task_from(&task, &original).unwrap();
    assert_eq!(kept(), original);
}

#[test]
fn another_task_under_a_reused_id_does_not_get_the_old_ones_place() {
    let b = bundle();
    let store = store_in(b.path());
    let task = store.wake_task("one".into(), "task".into(), "pack".into(), "friend", 1);
    store.create_scheduled_task(&task).unwrap();
    let mut other = task.clone();
    other.created_at_ms = Some(2);
    let source = json!(Source::session("teams:other", Some(2)));
    store.learn_task_source(&other, &source).unwrap();
    other.created_at_ms = task.created_at_ms;
    other.created_by_session = Some("teams:other".into());
    store.learn_task_source(&other, &source).unwrap();
    let kept = store.record_source(KIND_SCHEDULED_TASKS, "one").unwrap();
    assert_eq!(kept, Source::default());
}

#[test]
fn no_query_or_count_shows_where_a_record_came_from() {
    let b = bundle();
    let store = store_in(b.path());
    store
        .put_record("subagents", "s1", &json!({"id": "s1"}))
        .unwrap();
    let asked = |sql: &str| store.query_readonly(sql, QueryOptions::default());
    let looked = || {
        store
            .query_table_readonly(
                "records",
                &TableLookupFilter::default(),
                QueryOptions::default(),
            )
            .unwrap()
    };
    let queries = [
        "SELECT * FROM arc_records",
        "SELECT * FROM records",
        "SELECT kind, count(*) FROM main.arc_records GROUP BY kind",
        "WITH r AS (SELECT * FROM Main.Arc_Records) SELECT rowid, id FROM arc_records",
        "SELECT id, state FROM arc_records WHERE body->>'id' = 's1'",
        "PRAGMA table_info(arc_records)",
    ];
    let before = queries.map(|sql| format!("{:?}", asked(sql)));
    let (rows, counts) = (looked(), store.db_stats().unwrap().tables);
    let task = store.wake_task("one".into(), "task".into(), "pack".into(), "friend", 1);
    let source = Source::session("teams:secret-room", Some(1));
    store.create_scheduled_task_from(&task, &source).unwrap();
    for (sql, before) in queries.iter().zip(before) {
        assert_eq!(format!("{:?}", asked(sql)), before, "{sql}");
    }
    assert_eq!(looked().rows, rows.rows);
    let after = store.db_stats().unwrap().tables;
    assert_eq!(after["arc_records"], counts["arc_records"]);
    for name in ["rowid", "oid"] {
        let row = asked(&format!("SELECT {name}, id FROM arc_records")).unwrap();
        assert_eq!(row.rows, [json!({name: 1, "id": "s1"})]);
    }
    // Nor does the help for a mistaken query.
    let help = asked("SELECT nonsense FROM arc_records").unwrap_err();
    assert!(!help.to_string().contains("said_by"), "{help}");
}

#[test]
fn what_a_later_build_wrote_is_unknown_here_and_handed_on_whole() {
    let b = bundle();
    let store = store_in(b.path());
    let written = [
        json!({"place": {"hologram": "x"}, "at_ms": 5, "only": true}),
        json!("unreadable"),
    ];
    for (n, source) in written.iter().enumerate() {
        let id = format!("task-{n}");
        let task = store.wake_task(id.clone(), "task".into(), "pack".into(), "friend", 1);
        store.create_scheduled_task(&task).unwrap();
        store.learn_task_source(&task, source).unwrap();
        let read = store.record_source(KIND_SCHEDULED_TASKS, &id).unwrap();
        let at_ms = source["at_ms"].as_u64();
        assert_eq!(
            read,
            Source {
                at_ms,
                ..Source::default()
            }
        );
        assert_eq!(&store.task_sources(&[task]).unwrap()[&id], source);
    }
}

#[test]
fn a_place_that_cannot_be_read_holds_up_no_other_task() {
    let b = bundle();
    let store = store_in(b.path());
    let source = json!({"place": {"chat": "cli:test"}});
    let tasks = ["broken", "whole"].map(|id| {
        let task = store.wake_task(id.into(), "task".into(), "pack".into(), "friend", 1);
        store.create_scheduled_task(&task).unwrap();
        store.learn_task_source(&task, &source).unwrap();
        task
    });
    let raw = Connection::open(bundle_db_path(b.path())).unwrap();
    raw.execute_batch("PRAGMA ignore_check_constraints = ON")
        .unwrap();
    let broken = raw.execute(
        "UPDATE arc_records SET body = '{' WHERE kind = 'record_sources' AND id LIKE '%broken'",
        [],
    );
    assert_eq!(broken.unwrap(), 1);
    let read = store.task_sources(&tasks).unwrap();
    assert_eq!(read, [("whole".to_owned(), source)].into());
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
#[ignore = "requires the isolated SQLite no-sync test build run by rust-v2"]
fn concurrent_open_on_fresh_database_never_fails_with_database_is_locked() {
    use std::sync::{Arc, Barrier};
    use std::time::Instant;

    const THREADS: usize = 8;
    const ROUNDS: usize = 8;

    verify_open_during_migration_handoff();

    for round in 0..ROUNDS {
        let b = bundle();
        let db = bundle_db_path(b.path());
        let barrier = Arc::new(Barrier::new(THREADS));
        let epoch = Instant::now();
        let mut handles = Vec::with_capacity(THREADS);
        for idx in 0..THREADS {
            let db = db.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let open_start = epoch.elapsed().as_micros();
                let (store, context) = ArcStore::open_with_setup_report(&db);
                let open_end = epoch.elapsed().as_micros();
                let mut failed_at = open_end;
                let mut phase = "open";
                let mut schema_end = None;
                let mut write_start = None;
                let mut acquired = None;
                let mut body_end = None;
                let mut body_ok = false;
                let mut write_end = None;
                let result = (|| -> ouro_arc::Result<()> {
                    let store = store?;
                    phase = "schema_version";
                    let version = store.schema_version();
                    failed_at = epoch.elapsed().as_micros();
                    schema_end = Some(failed_at);
                    let version = version?;
                    if version != ouro_arc::SCHEMA_VERSION {
                        return Err(ArcError::Invalid {
                            what: "schema version",
                            detail: format!("expected {}, got {version}", ouro_arc::SCHEMA_VERSION),
                        });
                    }
                    let id = format!("care-{idx}");
                    let body = json!({"idx": idx});
                    write_start = Some(epoch.elapsed().as_micros());
                    // Same transaction and record operation as put_record; only timestamps
                    // are taken while the write lock is held.
                    let write = store.transaction(|tx| {
                        acquired = Some(epoch.elapsed().as_micros());
                        let result = tx.put_record("cares", &id, &body);
                        body_end = Some(epoch.elapsed().as_micros());
                        body_ok = result.is_ok();
                        result
                    });
                    failed_at = epoch.elapsed().as_micros();
                    write_end = Some(failed_at);
                    phase = first_write_phase(acquired.is_some(), body_ok);
                    write?;
                    Ok(())
                })();
                let failure = result.err().map(|err| {
                    let code = match &err {
                        ArcError::Sqlite(err) => err.sqlite_error().map(|code| code.extended_code),
                        _ => None,
                    };
                    (
                        failed_at,
                        format!("phase={phase}, error={err}, sqlite_code={code:?}"),
                    )
                });
                let first_write_us = write_start.zip(write_end).map(|(start, end)| end - start);
                OpenRoundReport {
                    worker: idx,
                    failure,
                    context: format!(
                        "round {round} thread {idx}: open_us=[{open_start},{open_end}], \
                         schema_end_us={schema_end:?}, first_write_start_us={write_start:?}, \
                         begin_return_us={acquired:?}, body_end_us={body_end:?}, \
                         first_write_end_us={write_end:?}, first_write_us={first_write_us:?}, {context}"
                    ),
                }
            }));
        }
        // A waiter can fail before the writer commits. Join everyone before
        // failing the round so the writer's timings make it into the CI log.
        let mut reports = Vec::new();
        let mut failure = None;
        for handle in handles {
            match handle.join() {
                Ok(report) => reports.push(report),
                Err(err) if failure.is_none() => failure = Some(err),
                Err(_) => {}
            }
        }
        let lines = reports
            .iter()
            .map(OpenRoundReport::line)
            .collect::<Vec<_>>();
        if let Some(failure) = failure {
            eprintln!(
                "unexpected panic occurrence order is unknown\n{}",
                lines.join("\n")
            );
            eprintln!("preserved disposable database: {}", b.keep().display());
            std::panic::resume_unwind(failure);
        }
        if let Some(failure) = open_round_failure(&reports) {
            eprintln!("{failure}");
            eprintln!("preserved disposable database: {}", b.keep().display());
            eprintln!(
                "rerun: cargo --config 'env.LIBSQLITE3_FLAGS=\"-DSQLITE_NO_SYNC\"' \
                 test --locked -p ouro-arc --target-dir target/arc-opening-no-sync \
                 --test ouro-arc store::concurrent_open_on_fresh_database_never_fails_with_database_is_locked \
                 -- --ignored --exact"
            );
            panic!("fresh database round {round} failed");
        }
        if let Err(failure) = std::panic::catch_unwind(|| verify_open_round(&db, THREADS, &lines)) {
            eprintln!("preserved disposable database: {}", b.keep().display());
            std::panic::resume_unwind(failure);
        }
    }
}

struct OpenRoundReport {
    worker: usize,
    failure: Option<(u128, String)>,
    context: String,
}

impl OpenRoundReport {
    fn line(&self) -> String {
        match &self.failure {
            Some((at, failure)) => format!("{}; returned_error_us={at}, {failure}", self.context),
            None => format!("{}; outcome=ok", self.context),
        }
    }
}

fn earliest_open_failure(reports: &[OpenRoundReport]) -> Option<&OpenRoundReport> {
    reports
        .iter()
        .filter_map(|report| {
            report
                .failure
                .as_ref()
                .map(|(at, _)| ((*at, report.worker), report))
        })
        .min_by_key(|(order, _)| *order)
        .map(|(_, report)| report)
}

fn open_round_failure(reports: &[OpenRoundReport]) -> Option<String> {
    earliest_open_failure(reports).map(|first| {
        format!(
            "earliest observed operation-return error: {}\n\
             Common-epoch intervals show operation overlap, not the lock holder or cause. \
             Migration lock timestamps are unavailable; setup durations are not a timeline. \
             Write endpoints include transaction-wrapper overhead, not an SQLite-internal trace.\n{}",
            first.line(),
            reports.iter().map(OpenRoundReport::line).collect::<Vec<_>>().join("\n")
        )
    })
}

fn first_write_phase(acquired: bool, body_ok: bool) -> &'static str {
    if !acquired {
        "first_write_begin"
    } else if !body_ok {
        "first_write_body_or_rollback"
    } else {
        "first_write_commit"
    }
}

#[test]
fn fresh_open_failure_order_is_not_worker_join_order() {
    let reports = [
        OpenRoundReport {
            worker: 0,
            failure: Some((30, "late".into())),
            context: "worker 0: open_us=[0,20]".into(),
        },
        OpenRoundReport {
            worker: 2,
            failure: Some((10, "early".into())),
            context: "worker 2: open_us=[0,10]".into(),
        },
        OpenRoundReport {
            worker: 1,
            failure: Some((10, "tie".into())),
            context: "worker 1: open_us=[0,10]".into(),
        },
        OpenRoundReport {
            worker: 3,
            failure: None,
            context: "worker 3: open_us=[0,40]".into(),
        },
    ];
    assert_eq!(earliest_open_failure(&reports).unwrap().worker, 1);
    assert!(earliest_open_failure(&reports[3..]).is_none());
    let failure = open_round_failure(&reports).unwrap();
    assert!(
        failure.starts_with(
            "earliest observed operation-return error: worker 1: open_us=[0,10]; returned_error_us=10"
        ),
        "{failure}"
    );
    for report in &reports {
        assert!(failure.contains(&report.line()), "{failure}");
    }
    assert!(open_round_failure(&reports[3..]).is_none());
    assert_eq!(first_write_phase(false, false), "first_write_begin");
    assert_eq!(
        first_write_phase(true, false),
        "first_write_body_or_rollback"
    );
    assert_eq!(first_write_phase(true, true), "first_write_commit");
}

fn verify_open_during_migration_handoff() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let b = bundle();
    let db = bundle_db_path(b.path());
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let holder = Connection::open(&db).unwrap();
    holder
        .execute_batch("PRAGMA journal_mode = WAL; BEGIN IMMEDIATE")
        .unwrap();
    let (waiting, observed) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    let path = db.clone();
    let started = Instant::now();
    let opener = std::thread::spawn(move || {
        let mut signalled = false;
        ArcStore::open_with_setup_report_before_migration_lock(&path, || {
            if !signalled {
                waiting.send(()).unwrap();
                resumed.recv().unwrap();
                signalled = true;
            }
        })
    });
    if observed.recv().is_err() {
        let (opened, context) = opener.join().unwrap();
        panic!("opener did not observe the old migration version: {opened:?} ({context})");
    }
    let unpublished: u32 = holder
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(unpublished, 0);
    holder.execute_batch("COMMIT").unwrap();
    drop(ArcStore::open(&db).unwrap());
    holder
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO counters VALUES ('pending', 1)")
        .unwrap();
    let published: u32 = holder
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(published, ouro_arc::SCHEMA_VERSION);
    // 5 s: #2756 acceptance, 2026-12-29; publication must precede the original open deadline.
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "fixture published the migration after the original opening budget"
    );
    resume.send(()).unwrap();
    let (opened, context) = opener.join().unwrap();
    assert!(!holder.is_autocommit());
    let store = opened
        .unwrap_or_else(|e| panic!("failed to open during migration handoff: {e} ({context})"));
    assert_eq!(store.schema_version().unwrap(), ouro_arc::SCHEMA_VERSION);
    holder.execute_batch("ROLLBACK").unwrap();
}

fn verify_open_round(db: &std::path::Path, threads: usize, reports: &[String]) {
    let verify = || -> ouro_arc::Result<()> {
        let store = ArcStore::open(db)?;
        let count = store.list("cares")?.len();
        assert_eq!(count, threads, "{}", reports.join("\n"));
        let raw = Connection::open(db)?;
        let mode: String = raw.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        assert_eq!(mode.to_ascii_lowercase(), "wal", "{}", reports.join("\n"));
        Ok(())
    };
    if let Err(err) = verify() {
        panic!("failed to verify fresh db: {err}\n{}", reports.join("\n"));
    }
}

#[test]
#[should_panic(expected = "migration_write_locks=1")]
fn a_missing_record_keeps_the_opener_timing_in_the_failure() {
    let b = bundle();
    let db = bundle_db_path(b.path());
    let (store, report) = ArcStore::open_with_setup_report(&db);
    drop(store.unwrap());
    verify_open_round(&db, 1, &[report]);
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

/// With either, connections share a lock, for one page cache or for a count of the memory in use,
/// and turns that read at once queue for it. `engine/.cargo/config.toml` takes both out.
#[test]
fn connections_do_not_share_one_page_cache_or_memory_count() {
    let db = Connection::open_in_memory().unwrap();
    let mut options = db.prepare("PRAGMA compile_options").unwrap();
    let options: Vec<String> = (options.query_map([], |row| row.get(0)).unwrap())
        .map(Result::unwrap)
        .collect();
    assert!(options.iter().any(|o| o.starts_with("THREADSAFE")));
    assert!(!options.contains(&"ENABLE_MEMORY_MANAGEMENT".to_string()));
    assert!(options.contains(&"DEFAULT_MEMSTATUS=0".to_string()));
}

#[test]
fn two_machines_that_write_the_same_line_never_write_the_same_file() {
    let (a, b) = (bundle(), bundle());
    let (mini, studio) = (store_in(a.path()), store_in(b.path()));
    let room = ouro_arc::Source::session("teams:room", Some(1));
    let other = ouro_arc::Source::session("teams:other", Some(2));
    let from = |s: &ArcStore, lines: &str| s.line_source(" Done. ", lines.lines()).unwrap();
    // A machine that isn't named yet might be either, so it keeps nothing.
    mini.keep_line_sources("Done.", &room).unwrap();
    assert_eq!(from(&mini, "Done."), ouro_arc::Source::default());
    mini.set_machine("mini").unwrap();
    studio.set_machine("studio").unwrap();
    mini.keep_line_sources("Done.\n\n  Done.\n", &room).unwrap();
    studio.keep_line_sources("Done.", &other).unwrap();
    let files = |s: &ArcStore, dir: &std::path::Path| {
        ouro_arc::export_snapshots(s, dir).unwrap();
        let lines = std::fs::read_dir(dir.join("arc/record_sources/lines")).unwrap();
        lines
            .map(|f| f.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let (ours, theirs) = (files(&mini, a.path()), files(&studio, b.path()));
    assert_eq!((ours.len(), theirs.len()), (1, 1));
    assert!(ours.is_disjoint(&theirs));

    assert_eq!(from(&mini, "Hello.\n  Done."), room);
    assert_eq!(from(&studio, "Done."), other);
    // With both diaries merged, neither line can be told from the other.
    assert_eq!(from(&mini, "Done.\nDone."), ouro_arc::Source::default());
    assert_eq!(from(&mini, "gone"), ouro_arc::Source::default());
    // From two chats on one machine it is from neither, even with one of them deleted since.
    mini.keep_line_sources("Done.", &other).unwrap();
    assert_eq!(from(&mini, "Done."), ouro_arc::Source::default());
    mini.keep_line_sources("Done.", &room).unwrap();
    assert_eq!(from(&mini, "Done."), ouro_arc::Source::default());
}
