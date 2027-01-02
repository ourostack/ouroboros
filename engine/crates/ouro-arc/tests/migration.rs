use crate::common::{bundle, store_in, synthetic_v1, tree, write, write_json};
use ouro_arc::*;
use serde_json::{Value, json};
use std::fs;

fn read_json(path: std::path::PathBuf) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn imports_the_nested_v1_layout_losslessly() {
    let b = bundle();
    synthetic_v1(b.path());
    let s = store_in(b.path());
    let r = import_v1_arc(b.path(), &s).unwrap();

    assert!(r.quarantined.is_empty(), "{:?}", r.diagnostics);
    assert_eq!(r.unknown_kinds, vec!["mystery".to_string()]);
    let c = &r.counts;
    assert_eq!(c["obligations"], 2);
    // Its own inner promise, and the intention, which is one too.
    assert_eq!(c["obligations/inner"], 2);
    assert!(
        s.get_record("obligations/inner", "int-1")
            .unwrap()
            .is_some()
    );
    assert_eq!(c["cares"], 1);
    assert_eq!(c["evolution_trace_lines"], 3);
    assert_eq!(c["flight_events"], 2);
    assert_eq!(c["arc_records/claims"], 1);
    assert_eq!(c["arc_records/awaiting/habits"], 1);
    assert_eq!(c["arc_records/friends/state"], 1);
    assert_eq!(c["arc_records/mystery"], 1);
    assert_eq!(c["presence"], 1);
    assert!(!c.keys().any(|k| k.contains("latest")));

    // Lane separation keeps the same id apart and bodies intact.
    let outward = s.obligations(Lane::Outward).list::<Value>().unwrap();
    assert_eq!(
        outward.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["obl-1", "obl-2"]
    );
    let inner = s
        .obligations(Lane::Inner)
        .get::<Value>("obl-i1")
        .unwrap()
        .unwrap();
    assert_eq!(
        (inner.generation, inner.body["title"].as_str()),
        (1, Some("Inner return"))
    );
    assert_eq!(
        s.get_record("evolution_cases", "case-1")
            .unwrap()
            .unwrap()
            .body["goal"],
        "improve"
    );
    assert_eq!(
        s.trace_lines("case-1").unwrap(),
        vec![json!({"step": 1}), json!({"step": 2}), json!({"step": 3})]
    );
    assert_eq!(
        s.flight_events("2026-01-02").unwrap(),
        vec![json!({"e": "a"}), json!({"e": "b"})]
    );
    assert_eq!(
        s.get_record("habit_receipts", "run-1")
            .unwrap()
            .unwrap()
            .body["ok"],
        true
    );
    assert!(
        s.get_record("context_loss_sentinel", "s-1")
            .unwrap()
            .is_some()
    );
    assert!(s.get_record("claims", "c-1").unwrap().is_some());
    assert!(s.get_record("friends/state", "f-1").unwrap().is_some());
    assert_eq!(
        s.presence().get::<Value>("self").unwrap().unwrap().body["status"],
        "here"
    );
    assert_eq!(
        s.migration_receipt(RECEIPT_NAME).unwrap().unwrap()["importer_version"],
        IMPORTER_VERSION
    );

    let meta = read_json(b.path().join("bundle-meta.json"));
    assert_eq!(meta["engine"], ENGINE_V2);
    assert_eq!(meta["previousEngine"], "ts-v1");
    assert_eq!(meta["custom"], json!({"keep": true}));
    assert_eq!(
        meta["migrations"]["arcV1Import"]["counts"]["obligations"],
        2
    );
}

#[test]
fn unparseable_and_invalid_files_are_quarantined_never_dropped() {
    let b = bundle();
    synthetic_v1(b.path());
    write(b.path(), "arc/cares/bad.json", "{not json");
    write(
        b.path(),
        "arc/obligations/inner/mismatch.json",
        "{\"id\": \"someone-else\"}",
    );
    write(b.path(), "arc/intentions/array.json", "[1,2]");
    write(b.path(), "arc/episodes/notes.txt", "free text");
    write(
        b.path(),
        "arc/flight-recorder/events/not-a-day.jsonl",
        "{}\n",
    );
    write(b.path(), "arc/evolution/traces/case-1.jsonl.bak", "x");
    write(
        b.path(),
        "arc/evolution/traces/case-2.jsonl",
        "{\"ok\":1}\n{broken\n{\"ok\":3}\n",
    );
    let before = tree(&b.path().join("arc"));
    let s = store_in(b.path());
    let r = import_v1_arc(b.path(), &s).unwrap();

    let expected = [
        "arc/cares/bad.json",
        "arc/episodes/notes.txt",
        "arc/evolution/traces/case-1.jsonl.bak",
        "arc/evolution/traces/case-2.jsonl",
        "arc/flight-recorder/events/not-a-day.jsonl",
        "arc/intentions/array.json",
        "arc/obligations/inner/mismatch.json",
    ];
    assert_eq!(r.quarantined, expected);
    assert!(
        r.diagnostics
            .iter()
            .all(|d| d.code == "quarantined" && !d.detail.is_empty())
    );
    for rel in expected {
        let copy = b
            .path()
            .join("state")
            .join("quarantine")
            .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        assert_eq!(
            std::fs::read(copy).unwrap(),
            std::fs::read(
                b.path()
                    .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
            )
            .unwrap(),
            "{rel}"
        );
    }
    assert!(s.get_record("cares", "bad").unwrap().is_none());
    // Good lines of a partly broken trace are kept at their original line numbers.
    assert_eq!(
        s.trace_lines("case-2").unwrap(),
        vec![json!({"ok": 1}), json!({"ok": 3})]
    );
    assert_eq!(s.cares().list::<Value>().unwrap().len(), 1);
    assert_eq!(
        tree(&b.path().join("arc")),
        before,
        "v1 originals untouched"
    );
}

#[test]
fn rerunning_the_importer_changes_nothing() {
    let b = bundle();
    synthetic_v1(b.path());
    write(b.path(), "arc/cares/bad.json", "{oops");
    let s = store_in(b.path());
    let first = import_v1_arc(b.path(), &s).unwrap();
    assert!(!first.inserted.is_empty());
    let meta = std::fs::read(b.path().join("bundle-meta.json")).unwrap();
    let snapshot = |s: &ArcStore| -> Vec<(String, Vec<Record>)> {
        TYPED_KINDS
            .iter()
            .map(|k| (k.to_string(), s.list(k).unwrap()))
            .collect()
    };
    let state = snapshot(&s);
    let lines = (
        s.trace_lines("case-1").unwrap(),
        s.flight_events("2026-01-02").unwrap(),
    );

    let second = import_v1_arc(b.path(), &s).unwrap();
    assert!(second.inserted.is_empty(), "{:?}", second.inserted);
    assert_eq!(second.counts, first.counts);
    assert_eq!(second.quarantined, first.quarantined);
    assert_eq!(snapshot(&s), state);
    assert!(
        snapshot(&s)
            .iter()
            .flat_map(|(_, v)| v)
            .all(|r| r.generation == 1)
    );
    assert_eq!(
        (
            s.trace_lines("case-1").unwrap(),
            s.flight_events("2026-01-02").unwrap()
        ),
        lines
    );
    assert_eq!(
        std::fs::read(b.path().join("bundle-meta.json")).unwrap(),
        meta
    );
    // A third run after reopening the store is still a no-op.
    drop(s);
    let s = store_in(b.path());
    assert!(import_v1_arc(b.path(), &s).unwrap().inserted.is_empty());
}

#[test]
fn append_only_growth_and_changed_records_are_handled_without_overwrite() {
    let b = bundle();
    synthetic_v1(b.path());
    let s = store_in(b.path());
    import_v1_arc(b.path(), &s).unwrap();
    write(
        b.path(),
        "arc/evolution/traces/case-1.jsonl",
        "{\"step\":1}\n{\"step\":2}\n{\"step\":3}\n{\"step\":4}\n",
    );
    write_json(
        b.path(),
        "arc/cares/care-1.json",
        &json!({"id": "care-1", "title": "edited elsewhere"}),
    );
    let r = import_v1_arc(b.path(), &s).unwrap();
    assert_eq!(r.inserted["evolution_trace_lines"], 1);
    assert_eq!(s.trace_lines("case-1").unwrap().len(), 4);
    assert_eq!(
        s.cares().get::<Value>("care-1").unwrap().unwrap().body["title"],
        "Synthetic care"
    );
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d.code == "conflict" && d.path == "arc/cares/care-1.json")
    );
}

#[test]
fn refuses_while_a_v1_mutation_lock_exists() {
    let b = bundle();
    synthetic_v1(b.path());
    std::fs::create_dir_all(b.path().join("arc/obligations/inner/.mutation")).unwrap();
    let s = store_in(b.path());
    match import_v1_arc(b.path(), &s).unwrap_err() {
        ArcError::V1LockHeld { locks } => assert_eq!(locks.len(), 1),
        other => panic!("{other}"),
    }
    assert!(s.list("obligations").unwrap().is_empty());
    assert!(!b.path().join("state/quarantine").exists());
    assert_eq!(
        read_json(b.path().join("bundle-meta.json"))["engine"],
        "ts-v1"
    );
    assert_eq!(find_v1_locks(b.path()).unwrap().len(), 1);
    std::fs::remove_dir(b.path().join("arc/obligations/inner/.mutation")).unwrap();
    assert!(find_v1_locks(b.path()).unwrap().is_empty());
    assert!(import_v1_arc(b.path(), &s).is_ok());
}

#[test]
fn empty_bundle_imports_to_an_empty_receipt() {
    let b = bundle();
    let s = store_in(b.path());
    let r = import_v1_arc(b.path(), &s).unwrap();
    assert!(r.counts.is_empty() && r.quarantined.is_empty());
    assert_eq!(
        read_json(b.path().join("bundle-meta.json"))["previousEngine"],
        Value::Null
    );
}

#[test]
fn unusable_bundle_meta_is_not_clobbered() {
    let b = bundle();
    write(b.path(), "bundle-meta.json", "{broken");
    let s = store_in(b.path());
    assert!(matches!(
        import_v1_arc(b.path(), &s).unwrap_err(),
        ArcError::BundleMeta { .. }
    ));
    assert_eq!(
        std::fs::read_to_string(b.path().join("bundle-meta.json")).unwrap(),
        "{broken"
    );
}

#[test]
fn rollback_restores_v1_and_leaves_originals_byte_identical() {
    let b = bundle();
    synthetic_v1(b.path());
    write(b.path(), "arc/cares/bad.json", "{oops");
    let arc_before = tree(&b.path().join("arc"));
    let presence_before = std::fs::read(b.path().join("state/presence/self.json")).unwrap();
    let meta_before = read_json(b.path().join("bundle-meta.json"));

    let s = store_in(b.path());
    import_v1_arc(b.path(), &s).unwrap();
    s.cares()
        .put("v2-only", &json!({"title": "made in v2"}))
        .unwrap();
    export_snapshots(&s, b.path()).unwrap();
    drop(s);
    assert!(bundle_db_path(b.path()).exists());

    let receipt = rollback_to_v1(b.path()).unwrap();
    assert_eq!(receipt.restored_engine, Some(json!("ts-v1")));
    assert!(receipt.removed.contains(&"state/ouro.db".to_string()));
    assert!(!bundle_db_path(b.path()).exists());
    assert!(!b.path().join("state/ouro.db-wal").exists());
    assert!(!b.path().join("state/ouro.db-shm").exists());
    assert_eq!(read_json(b.path().join("bundle-meta.json")), meta_before);
    assert_eq!(
        std::fs::read(b.path().join("state/presence/self.json")).unwrap(),
        presence_before
    );

    // Every v1 original is byte-identical; the only additions are v2 snapshot files.
    let arc_after = tree(&b.path().join("arc"));
    for (path, bytes) in &arc_before {
        assert_eq!(arc_after.get(path), Some(bytes), "{path} changed");
    }
    assert!(
        arc_after.contains_key("cares/v2-only.json"),
        "v2-only records stay reviewable"
    );
    // Rolling back twice is harmless.
    assert_eq!(
        rollback_to_v1(b.path()).unwrap().removed,
        Vec::<String>::new()
    );
}

#[test]
fn rollback_without_a_v1_engine_value_removes_the_marker() {
    let b = bundle();
    write_json(b.path(), "bundle-meta.json", &json!({"schema": 3}));
    let s = store_in(b.path());
    import_v1_arc(b.path(), &s).unwrap();
    drop(s);
    rollback_to_v1(b.path()).unwrap();
    assert_eq!(
        read_json(b.path().join("bundle-meta.json")),
        json!({"schema": 3})
    );
}

type Op = Box<dyn Fn(&ArcStore)>;

fn populate(s: &ArcStore, reverse: bool) {
    let mut ops: Vec<Op> = vec![
        Box::new(|s| {
            s.obligations(Lane::Outward)
                .put(
                    "obl-b",
                    &json!({"title": "B", "status": "pending", "z": 1, "a": 2}),
                )
                .unwrap();
        }),
        Box::new(|s| {
            s.obligations(Lane::Outward)
                .put("obl-a", &json!({"title": "A", "status": "fulfilled"}))
                .unwrap();
        }),
        Box::new(|s| {
            s.obligations(Lane::Inner)
                .put("obl-i", &json!({"title": "I\nmultiline"}))
                .unwrap();
        }),
        Box::new(|s| {
            s.cares().put("care-9", &json!({"title": "C"})).unwrap();
        }),
        Box::new(|s| {
            s.habits().put("hab-1", &json!({"cron": "daily"})).unwrap();
        }),
        Box::new(|s| {
            s.scheduled_tasks()
                .put("task-1", &json!({"at": 5}))
                .unwrap();
        }),
        Box::new(|s| {
            s.put_record("claims", "c-9", &json!({"v": 1})).unwrap();
        }),
        Box::new(|s| {
            s.put_record("history", "2026/x", &json!(["nested", "id"]))
                .unwrap();
        }),
        Box::new(|s| {
            s.put_record("habit_receipts", "run-9", &json!({"ok": true}))
                .unwrap();
        }),
    ];
    if reverse {
        ops.reverse();
    }
    for op in &ops {
        op(s);
    }
    // Order-dependent logs are appended identically on both sides.
    s.append_trace_line("case-9", &json!({"s": 1})).unwrap();
    s.append_trace_line("case-9", &json!({"s": 2})).unwrap();
    s.append_flight_event("2026-03-04", &json!({"e": 1}))
        .unwrap();
}

#[test]
fn export_is_byte_identical_for_identical_state() {
    let (b1, b2) = (bundle(), bundle());
    let (s1, s2) = (store_in(b1.path()), store_in(b2.path()));
    populate(&s1, false);
    populate(&s2, true);
    let first = export_snapshots(&s1, b1.path()).unwrap();
    export_snapshots(&s2, b2.path()).unwrap();
    let t1 = tree(&b1.path().join("arc"));
    assert_eq!(t1, tree(&b2.path().join("arc")));
    assert!(t1.contains_key("obligations/obl-a.json"));
    assert!(t1.contains_key("obligations/inner/obl-i.json"));
    assert!(t1.contains_key("scheduled-tasks/task-1.json"));
    assert!(t1.contains_key("history/2026/x.json"));
    assert!(t1.contains_key("evolution/traces/case-9.jsonl"));
    assert!(t1.contains_key("flight-recorder/events/2026-03-04.jsonl"));
    assert!(first.unchanged.is_empty() && first.written.len() == t1.len());

    // Stable key order, pretty printing, trailing newline.
    assert_eq!(
        String::from_utf8(t1["obligations/obl-b.json"].clone()).unwrap(),
        "{\n  \"a\": 2,\n  \"status\": \"pending\",\n  \"title\": \"B\",\n  \"z\": 1\n}\n"
    );
    let summary = String::from_utf8(t1["SUMMARY.md"].clone()).unwrap();
    assert!(summary.contains("- `obl-b` [pending] B\n"));
    assert!(
        !summary.contains("obl-a"),
        "fulfilled obligations are not open"
    );
    assert!(summary.contains("- `obl-i` [open] I multiline\n"));
    assert!(t1.contains_key("cares/care-9.json"));
    assert!(
        !summary.contains("care"),
        "what the agent cares about is its cares.md, not these old records"
    );

    // A second export writes nothing.
    let again = export_snapshots(&s1, b1.path()).unwrap();
    assert!(again.written.is_empty());
    assert_eq!(tree(&b1.path().join("arc")), t1);
}

#[test]
fn export_rebuild_export_round_trips_byte_identically() {
    let (b1, b2, b3) = (bundle(), bundle(), bundle());
    let s1 = store_in(b1.path());
    synthetic_v1(b1.path());
    import_v1_arc(b1.path(), &s1).unwrap();
    populate(&s1, false);
    export_snapshots(&s1, b2.path()).unwrap();

    let s2 = ArcStore::open_bundle(b2.path()).unwrap_or_else(|e| panic!("{e}"));
    let r = rebuild_from_snapshots(b2.path(), &s2).unwrap();
    assert!(r.quarantined.is_empty(), "{:?}", r.diagnostics);
    export_snapshots(&s2, b3.path()).unwrap();
    assert_eq!(tree(&b2.path().join("arc")), tree(&b3.path().join("arc")));
    // Rebuilding changes nothing on the machine that already has the data.
    assert!(
        rebuild_from_snapshots(b2.path(), &s2)
            .unwrap()
            .inserted
            .is_empty()
    );
}

const DAY: &str = "2026-03-04";

fn events_file(root: &std::path::Path, name: &str) -> Option<String> {
    fs::read_to_string(root.join(format!("arc/flight-recorder/events/{name}.jsonl"))).ok()
}

fn prune(s: &ArcStore, root: &std::path::Path) {
    let options = ExportOptions {
        prune_stale: true,
        ..Default::default()
    };
    export_snapshots_with_options(s, root, options).unwrap();
}

/// A day's shared file from before, this machine's own and another's all come back, two equal
/// lines as two, and then nothing is written to any of them.
#[test]
fn a_rebuild_takes_in_every_machines_events_once() {
    let b = bundle();
    for (name, lines) in [
        (
            DAY.to_string(),
            "{\"e\":\"old\"}\n{\"e\":\"twice\"}\n{\"e\":\"twice\"}\n",
        ),
        (
            format!("{DAY}.here"),
            "{\"e\":\"mine\"}\n{\"e\":\"twice\"}\n",
        ),
        (format!("{DAY}.there"), "{\"e\":\"theirs\"}\n"),
    ] {
        let rel = format!("arc/flight-recorder/events/{name}.jsonl");
        write(b.path(), &rel, lines);
    }
    let before = tree(&b.path().join("arc/flight-recorder"));
    let s = store_in(b.path());
    s.set_machine("here").unwrap();
    let r = rebuild_from_snapshots(b.path(), &s).unwrap();
    assert!(r.quarantined.is_empty(), "{:?}", r.diagnostics);
    let kept = ["old", "twice", "twice", "mine", "twice", "theirs"].map(|e| json!({ "e": e }));
    assert_eq!(s.flight_events(DAY).unwrap(), kept);
    let again = rebuild_from_snapshots(b.path(), &s).unwrap();
    assert!(again.inserted.is_empty(), "{:?}", again.inserted);
    prune(&s, b.path());
    assert_eq!(tree(&b.path().join("arc/flight-recorder")), before);

    s.append_flight_event(DAY, &json!({"e": "twice"})).unwrap();
    prune(&s, b.path());
    assert_eq!(
        events_file(b.path(), &format!("{DAY}.here")).unwrap(),
        "{\"e\":\"mine\"}\n{\"e\":\"twice\"}\n{\"e\":\"twice\"}\n"
    );
    assert_eq!(
        events_file(b.path(), DAY).unwrap().into_bytes(),
        before[&format!("events/{DAY}.jsonl")]
    );
}

/// A database copied to another machine still has the first one's events, which the first one's
/// own file holds.
#[test]
fn a_database_moved_to_another_machine_writes_only_what_no_file_has() {
    let b = bundle();
    let s = store_in(b.path());
    s.set_machine("first").unwrap();
    s.append_flight_event(DAY, &json!({"e": "one"})).unwrap();
    prune(&s, b.path());
    s.append_flight_event(DAY, &json!({"e": "never out"}))
        .unwrap();
    s.set_machine("second").unwrap();
    s.append_flight_event(DAY, &json!({"e": "one"})).unwrap();
    prune(&s, b.path());
    assert_eq!(
        events_file(b.path(), &format!("{DAY}.first")).unwrap(),
        "{\"e\":\"one\"}\n"
    );
    assert_eq!(
        events_file(b.path(), &format!("{DAY}.second")).unwrap(),
        "{\"e\":\"never out\"}\n{\"e\":\"one\"}\n"
    );
}

/// A rebuilt database owns the file that it finds under its own name, so it can take it away when
/// the shared file has the lines again.
#[test]
fn a_rebuilt_database_owns_its_machines_events_file() {
    let b = bundle();
    let mine = format!("arc/flight-recorder/events/{DAY}.here.jsonl");
    write(b.path(), &mine, "{\"e\":\"mine\"}\n");
    let s = store_in(b.path());
    s.set_machine("here").unwrap();
    rebuild_from_snapshots(b.path(), &s).unwrap();
    prune(&s, b.path());
    let shared = format!("arc/flight-recorder/events/{DAY}.jsonl");
    write(b.path(), &shared, "{\"e\":\"mine\"}\n");
    prune(&s, b.path());
    assert_eq!(events_file(b.path(), &format!("{DAY}.here")), None);
    assert!(events_file(b.path(), DAY).is_some());
}

/// Git can bring back a day's shared file from a copy that doesn't know of the secret.
#[test]
fn a_secret_in_the_shared_events_file_is_hidden_again() {
    let b = bundle();
    let s = store_in(b.path());
    s.set_machine("here").unwrap();
    s.append_flight_event(DAY, &json!({"e": "mine"})).unwrap();
    let secret = format!("fixture-\"{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
    s.keep_chat_secret("chat-secrets/synthetic", &secret)
        .unwrap();
    let rel = format!("arc/flight-recorder/events/{DAY}.jsonl");
    write(
        b.path(),
        &rel,
        &format!("{}\nnot json\n", json!({"e": secret})),
    );
    prune(&s, b.path());
    let shared = events_file(b.path(), DAY).unwrap();
    assert!(!shared.contains(&secret[9..]), "{shared}");
    assert!(shared.ends_with("\nnot json\n"), "{shared}");
}

#[test]
fn exporting_in_place_over_v1_files_keeps_them_and_stays_reimportable() {
    let b = bundle();
    synthetic_v1(b.path());
    let before = tree(&b.path().join("arc"));
    let s = store_in(b.path());
    import_v1_arc(b.path(), &s).unwrap();
    let r = export_snapshots(&s, b.path()).unwrap();
    assert!(r.unchanged.contains(&"obligations/obl-1.json".to_string()));
    let after = tree(&b.path().join("arc"));
    for (p, bytes) in &before {
        if p != "flight-recorder/latest.json" || after.contains_key(p) {
            assert_eq!(after.get(p), Some(bytes), "{p}");
        }
    }
    // Re-import sees the exported files (and SUMMARY.md) without quarantine or conflict.
    let again = import_v1_arc(b.path(), &s).unwrap();
    assert!(again.inserted.is_empty());
    assert!(again.quarantined.is_empty(), "{:?}", again.diagnostics);

    // A v2 change rewrites just that record and re-imports cleanly.
    s.obligations(Lane::Outward)
        .update("obl-1", 1, &json!({"id": "obl-1", "status": "fulfilled"}))
        .unwrap();
    let r = export_snapshots(&s, b.path()).unwrap();
    assert!(r.written.contains(&"obligations/obl-1.json".to_string()));
    assert!(r.written.contains(&"SUMMARY.md".to_string()));
    let again = import_v1_arc(b.path(), &s).unwrap();
    assert!(again.diagnostics.is_empty(), "{:?}", again.diagnostics);
}

#[cfg(unix)]
#[test]
fn an_export_closes_the_arc_folder_to_other_accounts() {
    use std::os::unix::fs::PermissionsExt;
    let b = bundle();
    let s = store_in(b.path());
    populate(&s, false);
    let arc = b.path().join("arc");
    for _ in ["new", "opened again"] {
        export_snapshots(&s, b.path()).unwrap();
        let mode = std::fs::metadata(&arc).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
        std::fs::set_permissions(&arc, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn live_database_is_never_exported() {
    let b = bundle();
    let s = store_in(b.path());
    populate(&s, false);
    let state_before: Vec<_> = tree(&b.path().join("state")).into_keys().collect();
    export_snapshots(&s, b.path()).unwrap();
    assert!(
        tree(&b.path().join("arc"))
            .keys()
            .all(|k| !k.contains("ouro.db"))
    );
    let state_after: Vec<_> = tree(&b.path().join("state")).into_keys().collect();
    assert_eq!(state_before, state_after);
    assert!(!b.path().join("arc/presence").exists());
}

#[test]
fn state_must_be_git_ignored() {
    let b = tempfile::tempdir().unwrap();
    let err = assert_state_ignored(b.path()).unwrap_err();
    assert!(matches!(err, ArcError::StateNotIgnored { .. }), "{err}");

    let cases: &[(&str, bool)] = &[
        ("state/\n", true),
        ("/state/\n", true),
        ("# c\nstate\n", true),
        ("arc/\nstate/*\n", true),
        ("state/**\r\n", true),
        ("state/\n!state/\n", false),
        ("state/\n!state/ouro.db\n", false),
        ("states/\n", false),
        ("# state/\n", false),
        ("", false),
        ("!state/\nstate/\n", true),
    ];
    for (text, ok) in cases {
        std::fs::write(b.path().join(".gitignore"), text).unwrap();
        assert_eq!(assert_state_ignored(b.path()).is_ok(), *ok, "{text:?}");
    }
}

#[test]
fn habit_exports_never_replace_a_newer_synced_last_run_with_an_older_store_time() {
    let b = bundle();
    let s = store_in(b.path());
    s.habits()
        .put(
            "heartbeat",
            &json!({
                "id": "heartbeat",
                "file": "heartbeat.md",
                "source": "habits/heartbeat.md",
                "title": "Heartbeat",
                "cadence": "30m",
                "lastRun": "2026-01-01T00:00:36Z",
                "status": null,
                "frontmatter": {"cadence": "30m", "title": "Heartbeat", "lastRun": "2026-01-01T00:00:36Z"},
                "body": "Check in."
            }),
        )
        .unwrap();
    fs::create_dir_all(b.path().join("arc/habits")).unwrap();
    fs::write(
        b.path().join("arc/habits/heartbeat.json"),
        serde_json::to_vec_pretty(&json!({
            "id": "heartbeat",
            "file": "heartbeat.md",
            "source": "habits/heartbeat.md",
            "title": "Heartbeat",
            "cadence": "30m",
            "lastRun": "2026-01-01T00:00:37Z",
            "status": null,
            "frontmatter": {"cadence": "30m", "title": "Heartbeat", "lastRun": "2026-01-01T00:00:37Z"},
            "body": "Check in."
        }))
        .unwrap(),
    )
    .unwrap();

    export_snapshots(&s, b.path()).unwrap();
    let exported: Value = read_json(b.path().join("arc/habits/heartbeat.json"));
    assert_eq!(exported["lastRun"], "2026-01-01T00:00:37Z");
    assert_eq!(exported["frontmatter"]["lastRun"], "2026-01-01T00:00:37Z");

    // A newer machine-local store must advance a file that contains an older run time.
    let record = s.habits().get::<Value>("heartbeat").unwrap().unwrap();
    s.habits()
        .update(
            "heartbeat",
            record.generation,
            &json!({
                "id": "heartbeat",
                "file": "heartbeat.md",
                "source": "habits/heartbeat.md",
                "title": "Heartbeat",
                "cadence": "30m",
                "lastRun": "2026-01-01T00:00:38Z",
                "status": null,
                "frontmatter": {"cadence": "30m", "title": "Heartbeat", "lastRun": "2026-01-01T00:00:38Z"},
                "body": "Check in."
            }),
        )
        .unwrap();
    export_snapshots(&s, b.path()).unwrap();
    let exported: Value = read_json(b.path().join("arc/habits/heartbeat.json"));
    assert_eq!(exported["lastRun"], "2026-01-01T00:00:38Z");
    assert_eq!(exported["frontmatter"]["lastRun"], "2026-01-01T00:00:38Z");
}

#[test]
fn an_export_keeps_the_earlier_first_due_time_that_sync_brought() {
    let b = bundle();
    let s = store_in(b.path());
    s.put_record(
        "habit_first_due",
        "heartbeat",
        &json!({"at_ms": 5, "cadence": "30m"}),
    )
    .unwrap();
    let file = b.path().join("arc/habit_first_due/heartbeat.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    for (there, kept) in [
        (json!({"at_ms": 4, "cadence": "30m"}), 4),
        (json!({"at_ms": 6, "cadence": "30m"}), 5),
        (json!({"at_ms": 4, "cadence": "weekly"}), 5),
    ] {
        fs::write(&file, serde_json::to_vec_pretty(&there).unwrap()).unwrap();
        export_snapshots(&s, b.path()).unwrap();
        assert_eq!(
            read_json(file.clone()),
            json!({"at_ms": kept, "cadence": "30m"})
        );
    }
}

#[test]
fn stale_pruning_removes_only_deleted_owned_exports_and_protects_v1_and_edits() {
    let b = bundle();
    synthetic_v1(b.path());
    let s = store_in(b.path());
    import_v1_arc(b.path(), &s).unwrap();

    // Add two v2 records and export them.
    s.cares()
        .put("v2-clean", &json!({"title": "clean delete"}))
        .unwrap();
    s.cares()
        .put("v2-edited", &json!({"title": "will be edited on disk"}))
        .unwrap();
    let first = export_snapshots_with_options(
        &s,
        b.path(),
        ExportOptions {
            prune_stale: true,
            require_state_ignored: false,
        },
    )
    .unwrap();
    assert!(first.written.contains(&"cares/v2-clean.json".to_string()));
    assert!(first.written.contains(&"cares/v2-edited.json".to_string()));

    // Delete v1-imported care-1, v2-clean, and v2-edited from the live store.
    assert!(s.delete_record(KIND_CARES, "v2-clean", 99).is_err());
    s.delete_record(KIND_CARES, "v2-clean", 1).unwrap();
    s.delete_record(KIND_CARES, "v2-edited", 1).unwrap();
    s.delete_record(KIND_CARES, "care-1", 1).unwrap();

    // Externally edit v2-edited on disk so its hash no longer matches what v2 exported.
    write_json(
        b.path(),
        "arc/cares/v2-edited.json",
        &json!({"title": "hand edited by operator"}),
    );

    let pruned = export_snapshots_with_options(
        &s,
        b.path(),
        ExportOptions {
            prune_stale: true,
            require_state_ignored: false,
        },
    )
    .unwrap();
    assert_eq!(pruned.removed, vec!["cares/v2-clean.json".to_string()]);
    assert_eq!(
        pruned.skipped_modified,
        vec!["cares/v2-edited.json".to_string()]
    );
    assert!(!b.path().join("arc/cares/v2-clean.json").exists());
    assert!(
        b.path().join("arc/cares/v2-edited.json").exists(),
        "externally modified file must not be deleted"
    );
    assert!(
        b.path().join("arc/cares/care-1.json").exists(),
        "untouched v1 original must never be deleted by pruning"
    );
}

#[test]
fn debounced_exporter_waits_for_clock_and_flushes_on_shutdown() {
    use ouro_core::ManualClock;
    use std::sync::Arc;

    let b = bundle();
    std::fs::write(b.path().join(".gitignore"), "state/\n").unwrap();
    let s = store_in(b.path());
    let clock = Arc::new(ManualClock::new(10_000));
    let exporter = DebouncedSnapshotExporter::new(
        s.clone(),
        b.path(),
        5_000,
        ExportOptions {
            prune_stale: true,
            require_state_ignored: true,
        },
        clock.clone(),
    );

    s.obligations(Lane::Outward)
        .put("obl-deb", &json!({"title": "debounced", "status": "open"}))
        .unwrap();
    exporter.mark_dirty();
    assert!(exporter.is_dirty());
    assert!(exporter.flush_if_due().unwrap().is_none());

    // Advance partway, mark dirty again (resets debounce window).
    clock.advance(4_000);
    assert!(exporter.flush_if_due().unwrap().is_none());
    exporter.mark_dirty();
    clock.advance(4_000);
    assert!(exporter.flush_if_due().unwrap().is_none());

    // Full debounce window elapses -> export runs.
    clock.advance(1_000);
    let receipt = exporter.flush_if_due().unwrap().unwrap();
    assert!(
        receipt
            .written
            .contains(&"obligations/obl-deb.json".to_string())
    );
    assert!(!exporter.is_dirty());

    // Shutdown flush runs immediately even before debounce elapses.
    s.delete_record(KIND_OBLIGATIONS, "obl-deb", 1).unwrap();
    exporter.mark_dirty();
    let shutdown = exporter.flush_now().unwrap().unwrap();
    assert_eq!(shutdown.removed, vec!["obligations/obl-deb.json"]);
    assert!(!exporter.is_dirty());
}

#[test]
fn what_stands_in_for_declined_turns_is_not_in_the_snapshots() {
    let b = bundle();
    let s = store_in(b.path());
    s.put_record("claims", "c-1", &json!({"v": 1})).unwrap();
    s.put_record(KIND_DECLINED_PARTS, "d-1", &json!({"parts": []}))
        .unwrap();
    export_snapshots(&s, b.path()).unwrap();
    let files = tree(&b.path().join("arc"));
    assert!(files.keys().any(|path| path.contains("c-1")));
    assert!(!files.keys().any(|path| path.contains("d-1")), "{files:?}");
}
