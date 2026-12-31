use ouro_arc::{
    ArcStore, HabitInput, KIND_HABITS, KIND_OBLIGATIONS, QueryOptions, TableLookupFilter,
    day_from_ms, inspect_db_stats, is_operational_habit_file, query_readonly_sql,
    query_readonly_table, sync_bundle_habits_dir, update_bundle_runtime_version,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn habits_sync_loads_valid_markdown_skips_operational_files_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "habits/morning-check.md",
        "---\ntitle: Morning Check\ncadence: daily\nstatus: active\nlastRun: 2026-12-01T08:00:00Z\n---\nCheck inbox and obligations.\n",
    );
    write(
        root,
        "habits/weekly-review.md",
        "---\ntitle: Weekly Review\ncadence: weekly\nstatus: active\n---\nReview open commitments.\n",
    );
    // Operational artifacts that live bundles carry in habits/ must be skipped cleanly.
    write(root, "habits/runner.log", "2026-12-01 started\n");
    write(root, "habits/run-habit.sh", "#!/bin/sh\necho hi\n");
    write(
        root,
        "habits/morning-check-ledger.md",
        "---\ntitle: Ledger\n---\n- ran at 08:00\n",
    );
    write(
        root,
        "habits/morning-check-receipts.md",
        "# Receipts\n- ok\n",
    );
    write(root, "habits/README.md", "# Habits directory\n");
    write(
        root,
        "habits/plain-notes.md",
        "# Plain note without frontmatter\nJust scratchpad notes.\n",
    );

    assert!(is_operational_habit_file("runner.log"));
    assert!(is_operational_habit_file("run-habit.sh"));
    assert!(is_operational_habit_file("morning-check-ledger.md"));
    assert!(is_operational_habit_file("morning-check-receipts.md"));
    assert!(is_operational_habit_file("README.md"));
    assert!(!is_operational_habit_file("morning-check.md"));

    let store = ArcStore::open_bundle(root).unwrap();
    let first = sync_bundle_habits_dir(root, &store).unwrap();
    assert_eq!(first.inserted, 2);
    assert_eq!(first.updated, 0);
    assert_eq!(first.unchanged, 0);
    assert!(first.skipped.len() >= 6, "skipped: {:?}", first.skipped);

    let rows = store.list(KIND_HABITS).unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["morning-check", "weekly-review"]);
    assert_eq!(rows[0].generation, 1);
    assert_eq!(rows[0].body["title"], "Morning Check");
    assert_eq!(rows[0].body["cadence"], "daily");

    // Re-running with identical files makes zero writes and keeps generation 1.
    let second = sync_bundle_habits_dir(root, &store).unwrap();
    assert_eq!(second.inserted, 0);
    assert_eq!(second.updated, 0);
    assert_eq!(second.unchanged, 2);
    assert_eq!(
        store
            .get_record(KIND_HABITS, "morning-check")
            .unwrap()
            .unwrap()
            .generation,
        1
    );

    // Modifying one habit updates only that row and bumps its generation.
    let mut fm = BTreeMap::new();
    fm.insert("title".into(), "Morning Check v2".into());
    fm.insert("cadence".into(), "daily".into());
    let updated = store
        .sync_habits(&[HabitInput {
            file: "morning-check.md".into(),
            title: "Morning Check v2".into(),
            cadence: Some("daily".into()),
            last_run: None,
            status: Some("active".into()),
            frontmatter: fm,
            body: "Updated body".into(),
        }])
        .unwrap();
    assert_eq!(updated.updated, 1);
    let rec = store
        .get_record(KIND_HABITS, "morning-check")
        .unwrap()
        .unwrap();
    assert_eq!(rec.generation, 2);
    assert_eq!(rec.body["title"], "Morning Check v2");
}

#[test]
fn a_stale_habit_snapshot_cannot_undo_cancellation() {
    for status in ["Cancelled", "Canceled"] {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let stale = HabitInput {
            file: "pulse.md".into(),
            title: "Pulse".into(),
            cadence: Some("1h".into()),
            last_run: None,
            status: Some("active".into()),
            frontmatter: BTreeMap::from([("status".into(), "active".into())]),
            body: "Work.".into(),
        };
        store.sync_habits(std::slice::from_ref(&stale)).unwrap();
        let mut cancelled = stale.clone();
        cancelled.status = Some(status.into());
        cancelled.frontmatter.insert("status".into(), status.into());
        assert_eq!(
            store
                .sync_habits(std::slice::from_ref(&cancelled))
                .unwrap()
                .updated,
            1
        );
        cancelled.body = "Updated instructions, still cancelled.".into();
        assert_eq!(store.sync_habits(&[cancelled]).unwrap().updated, 1);
        let generation = store
            .get_record(KIND_HABITS, "pulse")
            .unwrap()
            .unwrap()
            .generation;

        let receipt = store.sync_habits(&[stale]).unwrap();
        assert_eq!(receipt.unchanged, 1);
        assert_eq!(receipt.updated, 0);
        let record = store.get_record(KIND_HABITS, "pulse").unwrap().unwrap();
        assert_eq!(record.body["status"], status);
        assert_eq!(record.generation, generation);
    }
}

#[test]
fn compact_flight_events_prunes_by_age_and_max_rows_and_vacuums() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let payload = "x".repeat(4096);

    // Anchor "now" at 2026-12-10T00:00:00Z (ms = 20797 days * 86_400_000).
    let now_day_idx: u64 = 20_797;
    let now_ms = now_day_idx * 86_400_000;
    let old_day_1 = day_from_ms((now_day_idx - 60) * 86_400_000);
    let old_day_2 = day_from_ms((now_day_idx - 35) * 86_400_000);
    let recent_day_1 = day_from_ms((now_day_idx - 5) * 86_400_000);
    let recent_day_2 = day_from_ms(now_ms);

    for i in 0..40 {
        store
            .append_flight_event(&old_day_1, &json!({"i": i, "pad": payload}))
            .unwrap();
        store
            .append_flight_event(&old_day_2, &json!({"i": i, "pad": payload}))
            .unwrap();
    }
    for i in 0..6 {
        store
            .append_flight_event(&recent_day_1, &json!({"day": "r1", "i": i}))
            .unwrap();
    }
    for i in 0..4 {
        store
            .append_flight_event(&recent_day_2, &json!({"day": "r2", "i": i}))
            .unwrap();
    }

    // Retain 30 days + cap at 7 total rows -> deletes all 80 old rows by age, then 3 oldest
    // recent rows by cap, leaving the 3 newest from recent_day_1 + all 4 from recent_day_2.
    let receipt = store.compact_flight_events_at(now_ms, 30, Some(7)).unwrap();
    assert_eq!(receipt.before_rows, 90);
    assert_eq!(receipt.deleted_by_age, 80);
    assert_eq!(receipt.deleted_by_cap, 3);
    assert_eq!(receipt.deleted_total, 83);
    assert_eq!(receipt.after_rows, 7);
    assert!(receipt.vacuumed);
    assert!(
        receipt.after_bytes < receipt.before_bytes,
        "expected VACUUM + WAL truncate to reclaim space: before={} after={}",
        receipt.before_bytes,
        receipt.after_bytes
    );

    assert!(store.flight_events(&old_day_1).unwrap().is_empty());
    assert!(store.flight_events(&old_day_2).unwrap().is_empty());
    let r1 = store.flight_events(&recent_day_1).unwrap();
    assert_eq!(r1.len(), 3);
    assert_eq!(r1[0]["i"], 3);
    assert_eq!(store.flight_events(&recent_day_2).unwrap().len(), 4);
}

#[test]
fn readonly_query_enforces_read_only_bounds_and_structured_lookups() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS,
            "obl-1",
            &json!({"title": "Ship parity", "status": "open"}),
        )
        .unwrap();
    store
        .put_record(
            "obligations/inner",
            "inner-1",
            &json!({"title": "Check logs", "status": "open"}),
        )
        .unwrap();
    store
        .put_record("claims", "claim-1", &json!({"fact": "verified"}))
        .unwrap();

    // SELECT, WITH, EXPLAIN QUERY PLAN, and allowlisted PRAGMA succeed.
    let res = query_readonly_sql(
        store.path(),
        "SELECT id, lane FROM obligations ORDER BY lane, id;",
        QueryOptions::default(),
    )
    .unwrap();
    assert_eq!(res.row_count, 2);
    assert_eq!(res.columns, vec!["id", "lane"]);

    let cte = query_readonly_sql(
        store.path(),
        "WITH o AS (SELECT id FROM obligations) SELECT COUNT(*) AS n FROM o",
        QueryOptions::default(),
    )
    .unwrap();
    assert_eq!(cte.rows[0]["n"], 2);

    let pragma = query_readonly_sql(
        store.path(),
        "PRAGMA table_info(obligations)",
        QueryOptions::default(),
    )
    .unwrap();
    assert!(pragma.row_count >= 5);

    // Semicolon inside a SQL string literal is valid.
    let semi =
        query_readonly_sql(store.path(), "SELECT ';' AS sep", QueryOptions::default()).unwrap();
    assert_eq!(semi.rows[0]["sep"], ";");

    // Every mutating, CTE-smuggled write, stacked, or unsafe PRAGMA query must be rejected fail-closed.
    for forbidden in [
        "DELETE FROM obligations",
        "WITH x AS (SELECT 1) DELETE FROM obligations",
        "UPDATE obligations SET body = '{}'",
        "INSERT INTO habits (id, body, generation) VALUES ('x', '{}', 1)",
        "DROP TABLE obligations",
        "ALTER TABLE obligations ADD COLUMN x TEXT",
        "CREATE TABLE evil (id TEXT)",
        "VACUUM",
        "ATTACH DATABASE ':memory:' AS m",
        "PRAGMA query_only = OFF",
        "PRAGMA writable_schema = ON",
        "SELECT 1; DELETE FROM obligations",
        "/* stealth */ DELETE FROM obligations",
        "-- comment\nDROP TABLE obligations",
    ] {
        let err = query_readonly_sql(store.path(), forbidden, QueryOptions::default());
        assert!(
            err.is_err(),
            "expected refusal for `{forbidden}`, got {err:?}"
        );
    }

    // Confirm nothing was mutated.
    assert_eq!(store.list(KIND_OBLIGATIONS).unwrap().len(), 1);

    // Structured lookup supports `records` alias for `arc_records` and table-specific filters.
    let recs = query_readonly_table(
        store.path(),
        "records",
        &TableLookupFilter {
            kind: Some("claims".into()),
            ..TableLookupFilter::default()
        },
        QueryOptions::default(),
    )
    .unwrap();
    assert_eq!(recs.row_count, 1);
    assert_eq!(recs.rows[0]["id"], "claim-1");
    assert_eq!(recs.rows[0]["body"]["fact"], "verified");

    // Row cap truncation works cleanly.
    let capped = query_readonly_sql(
        store.path(),
        "SELECT id FROM obligations ORDER BY id",
        QueryOptions {
            max_rows: 1,
            max_bytes: 65_536,
            without_blocked: false,
        },
    )
    .unwrap();
    assert_eq!(capped.row_count, 1);
    assert!(capped.truncated);
    assert_eq!(capped.truncation_reason.as_deref(), Some("row_limit"));

    let stats = inspect_db_stats(store.path()).unwrap();
    assert!(stats.exists);
    assert!(stats.size_bytes > 0);
    assert_eq!(stats.tables.get("obligations"), Some(&2));
    assert_eq!(stats.tables.get("arc_records"), Some(&1));
}

/// The agent reads its records with these lookups, so a blocked message would come back through them.
#[test]
fn a_look_at_the_records_leaves_out_blocked_words_and_nobody_elses() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
    let long = format!("SECRET \"ladder\" plans {}", "x".repeat(20_000));
    for (key, words) in [
        ("long", long.as_str()),
        ("short", "yes"),
        ("theirs", "yes"),
        ("quoting", "you wrote SECRET plans, no?"),
        ("told", "SECRET plans"),
        ("status", "completed"),
        ("field", "conversation_id"),
    ] {
        let block = json!({"type": "text", "text": words});
        let payload = json!({"params": {"conversation_id": "a", "content_blocks": [block]}});
        let event = ouro_arc::InboundEvent {
            transport: "chat",
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
        store.begin_turn(key, 3, 1).unwrap();
    }
    for key in ["long", "short", "told", "status", "field"] {
        store
            .refuse_turn(key, "safety", None, &[], &Default::default(), 2)
            .unwrap();
    }
    let look = |sql: &str, without_blocked: bool| {
        let opts = QueryOptions {
            without_blocked,
            ..QueryOptions::default()
        };
        let found = query_readonly_sql(store.path(), sql, opts).unwrap();
        serde_json::to_string(&found.rows).unwrap()
    };
    for sql in [
        "SELECT idempotency_key, text FROM inbound_journal",
        "SELECT payload FROM inbound_journal",
        "SELECT 'he said: ' || text AS said FROM inbound_journal",
    ] {
        assert!(look(sql, false).contains("SECRET"), "{sql}");
        let seen = look(sql, true);
        assert!(
            !seen.contains("SECRET") && seen.contains("words left out"),
            "{sql}: {seen}"
        );
        assert!(seen.contains("you wrote"), "{sql}: {seen}");
    }
    // A piece of one is left out too, cut by the query or by whoever quoted it.
    for sql in [
        "SELECT idempotency_key, substr(text, 1, 60) AS start FROM inbound_journal",
        "SELECT 'so: ' || substr(text, 9, 40) || ' (cut)' AS middle FROM inbound_journal",
        "SELECT substr(payload, 1, 120) AS raw FROM inbound_journal",
    ] {
        assert!(look(sql, false).contains("ladder"), "{sql}");
        let seen = look(sql, true);
        assert!(
            !seen.contains("ladder") && seen.contains("words left out"),
            "{sql}: {seen}"
        );
    }
    // A short one doesn't hide what the records themselves say, nor the name of a field.
    let sql = "SELECT status, count(*) AS n FROM turn_attempts GROUP BY status";
    assert_eq!(look(sql, true), look(sql, false));
    let sql = "SELECT payload FROM inbound_journal WHERE text = 'completed'";
    let seen = look(sql, true);
    assert!(seen.contains("words left out"), "{seen}");
    let sql = "SELECT payload FROM inbound_journal WHERE text = 'conversation_id'";
    let seen = look(sql, true);
    assert!(
        seen.contains("words left out") && seen.contains("conversation_id"),
        "{seen}"
    );
    // Nor what an unrelated record says of itself.
    let theirs = json!({"content": "Paint the gate", "status": "completed"});
    store.put_record(KIND_OBLIGATIONS, "o", &theirs).unwrap();
    let sql = "SELECT id, body FROM obligations";
    assert_eq!(look(sql, true), look(sql, false));
    // A short message is anybody's words, so it is left out of its own record only.
    let sql = "SELECT idempotency_key, text FROM inbound_journal WHERE text = 'yes' ORDER BY 1";
    let seen: serde_json::Value = serde_json::from_str(&look(sql, true)).unwrap();
    assert!(
        seen[0]["text"].as_str().unwrap().contains("words left out"),
        "{seen}"
    );
    assert_eq!(seen[1]["text"], "yes", "{seen}");
}

#[test]
fn what_is_left_of_a_record_is_still_json() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
    for (key, words) in [
        ("lines", "Where is the green ladder\nAnd the paint"),
        ("brief", "red bucket one\nred bucket two\nred three"),
        ("json", r#"{"plan":"dig","where":"shed"}"#),
        (
            "laid out",
            "{\n  \"task\": \"dig under the north wall tonight\",\n  \"at\": \"back gate\"\n}",
        ),
        ("mid", "SECRET plans"),
        ("colon", "[note] He wrote \"SECRET plans\": why?"),
        ("quoting", "You asked \"Where is the green ladder\" today"),
    ] {
        let event = ouro_arc::InboundEvent {
            transport: "mcp",
            idempotency_key: key,
            payload: &json!({"message": words}),
        };
        store.record_inbound(&event, 1).unwrap();
        store.begin_turn(key, 3, 1).unwrap();
        if !matches!(key, "quoting" | "colon") {
            store
                .refuse_turn(key, "safety", None, &[], &Default::default(), 2)
                .unwrap();
        }
    }
    let look = |sql: &str| {
        let opts = QueryOptions {
            without_blocked: true,
            ..QueryOptions::default()
        };
        let found = query_readonly_sql(store.path(), sql, opts).unwrap();
        found.rows[0]["it"].as_str().unwrap().to_string()
    };
    let quoting =
        look("SELECT payload AS it FROM inbound_journal WHERE idempotency_key = 'quoting'");
    let quoting: serde_json::Value = serde_json::from_str(&quoting).expect(&quoting);
    let said = quoting["message"].as_str().unwrap();
    assert!(
        said.starts_with("You asked \"[words left out") && said.ends_with("\" today"),
        "{said}"
    );
    // JSON inside JSON, and a blocked message that was JSON itself.
    let all = look("SELECT json_group_array(payload) AS it FROM inbound_journal");
    for words in ["ladder", "bucket", "shed", "north", "gate", "SECRET"] {
        assert!(!all.contains(words), "{words}: {all}");
    }
    let laid_out =
        look("SELECT text AS it FROM inbound_journal WHERE idempotency_key = 'laid out'");
    assert!(!laid_out.contains("gate"), "{laid_out}");
    // A blocked message as JSON, beside another that is JSON inside JSON.
    let both = look(
        "SELECT json_array(json(j.text), json_array(b.payload)) AS it \
         FROM inbound_journal j, inbound_journal b \
         WHERE j.idempotency_key = 'json' AND b.idempotency_key = 'brief'",
    );
    assert!(!both.contains("shed") && !both.contains("bucket"), "{both}");
}

/// One of each row the lookups below read, with the shapes the daemon writes.
fn store_with_a_message_answered(dir: &std::path::Path) -> ArcStore {
    let store = ArcStore::open(&dir.join("ouro.db")).unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS,
            "obl-1",
            &json!({"content": "Book the table", "status": "pending", "createdAt": "2026-12-24T18:00:00Z"}),
        )
        .unwrap();
    let conn = rusqlite::Connection::open(store.path()).unwrap();
    conn.execute_batch(
        r#"
        INSERT INTO inbound_journal (idempotency_key, transport, payload, received_at_ms) VALUES
          ('imessage:m1', 'imessage', '{"sense_id":"imessage","params":{"conversation_id":"chat-7","sender_external_id":"+1","content_blocks":[{"type":"text","text":"dinner?"},{"type":"text","text":"at 7"}]}}', 1798135200000),
          ('mcp-v1:m2', 'mcp', '{"session":"mcp:desk","message":"status?","friend_id":"ari"}', 1798138800000);
        INSERT INTO turn_attempts (inbound_key, attempts, status, last_started_ms, last_error, generation) VALUES
          ('imessage:m1', 1, 'abandoned', 1798135201000, 'model refused', 1);
        INSERT INTO side_effect_journal (idempotency_key, action, digest, supports_idempotency, can_reconcile, status, attempts, receipt, attempted_at_ms, generation) VALUES
          ('out-1', 'sense.outbound', 'd', 1, 0, 'receipt', 1, '{"external_message_id":"x"}', 1798135260000, 1),
          ('rest-1', 'rest', 'd', 1, 0, 'receipt', 1, '{"session":"cli","reason":"done"}', 1798135265000, 1),
          ('out-2', 'sense.outbound', 'd', 1, 0, 'receipt', 1, '{}', 1798135266000, 1);
        INSERT INTO scheduled_tasks (id, body, generation) VALUES
          ('task-1', '{"title":"Oven","last_run_ms":1798135200000,"next_run_ms":null}', 1);
        INSERT INTO side_effect_payloads (idempotency_key, payload) VALUES
          ('out-1', '{"transport":"imessage","conversation_id":"chat-7","thread_id":"m1","text":"booked"}'),
          ('out-2', '{"transport":"teams","conversation_id":"c","thread_id":"t1","text":"done"}');
        INSERT INTO flight_events (day, seq, body) VALUES
          ('2026-12-23', 1, '{"kind":"habit_run","recordedAt":"2026-12-23T18:00:00.000Z","summary":"old build"}'),
          ('2026-12-24', 1, '{"event":"side_effect.attempted","at_ms":1798135260000,"idempotency_key":"out-1"}'),
          ('2026-12-24', 2, '{"event":"appstore","at_ms":1798135270000,"payload":{"app":"drift"}}');
        INSERT INTO jobs (job_id, pid, start_time_ns, command, sandbox_profile, status, log_path, generation) VALUES
          ('job-1', 1, 1, 'cargo test', 'none', 'exited', '/tmp/log', 1);
        "#,
    )
    .unwrap();
    store
}

#[test]
fn a_lookup_by_the_obvious_name_works_the_first_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with_a_message_answered(dir.path());
    let rows = |sql: &str| {
        let found = query_readonly_sql(store.path(), sql, QueryOptions::default());
        json!(found.unwrap_or_else(|e| panic!("{sql}: {e}")).rows)
    };
    // The shapes that failed in recorded sessions, most common first.
    for (sql, expected) in [
        (
            "SELECT id, status FROM jobs WHERE id LIKE 'job%'",
            json!([{"id": "job-1", "status": "exited"}]),
        ),
        (
            "SELECT ts, kind FROM flight_events WHERE ts > '2026-12-24T00:00' ORDER BY ts DESC LIMIT 1",
            json!([{"ts": "2026-12-24T18:01:10.000Z", "kind": "appstore"}]),
        ),
        (
            "SELECT ts, kind FROM flight_events WHERE body LIKE '%old build%'",
            json!([{"ts": "2026-12-23T18:00:00.000Z", "kind": "habit_run"}]),
        ),
        // The whole event, though a few events have a field called `payload`.
        (
            "SELECT day, seq FROM flight_events WHERE payload LIKE '%out-1%' ORDER BY rowid DESC",
            json!([{"day": "2026-12-24", "seq": 1}]),
        ),
        (
            "SELECT i.sense, i.conversation_id, i.session_id, i.text, max(i.received_at) AS last \
             FROM inbound_journal i WHERE sense = 'imessage' GROUP BY 1, 2",
            json!([{"sense": "imessage", "conversation_id": "chat-7", "session_id": "imessage:chat-7",
                    "text": "dinner?\nat 7", "last": "2026-12-24T18:00:00.000Z"}]),
        ),
        (
            "SELECT session_key, text FROM inbound_journal WHERE body LIKE '%status?%'",
            json!([{"session_key": "mcp:desk", "text": "status?"}]),
        ),
        (
            "SELECT session_id, started_at, error FROM turn_attempts WHERE created_at >= '2026-12-24T18:00:00.000Z'",
            json!([{"session_id": "imessage:chat-7", "started_at": "2026-12-24T18:00:01.000Z", "error": "model refused"}]),
        ),
        (
            "SELECT kind, sense, text, created_at_ms FROM side_effect_journal WHERE payload LIKE '%booked%'",
            json!([{"kind": "sense.outbound", "sense": "imessage", "text": "booked", "created_at_ms": 1_798_135_260_000_i64}]),
        ),
        (
            "SELECT session_id FROM side_effect_journal ORDER BY attempted_at_ms",
            json!([{"session_id": "imessage:chat-7"}, {"session_id": "cli"}, {"session_id": "teams:c#t1"}]),
        ),
        (
            "SELECT id, last_run_at, next_run_at FROM scheduled_tasks",
            json!([{"id": "task-1", "last_run_at": "2026-12-24T18:00:00.000Z", "next_run_at": null}]),
        ),
        (
            "SELECT id, status, content, created_at FROM obligations WHERE status = 'pending'",
            json!([{"id": "obl-1", "status": "pending", "content": "Book the table", "created_at": "2026-12-24T18:00:00Z"}]),
        ),
        ("SELECT count(*) AS n FROM records", json!([{"n": 0}])),
    ] {
        assert_eq!(rows(sql), expected, "{sql}");
    }

    // `SELECT *` stays the table's own row when the name only repeats a column.
    let jobs = query_readonly_sql(
        store.path(),
        "SELECT * FROM jobs WHERE id = 'job-1'",
        QueryOptions::default(),
    )
    .unwrap();
    assert!(!jobs.columns.contains(&"id".to_string()), "{jobs:?}");
    assert!(jobs.rows[0].get("id").is_none(), "{jobs:?}");
    assert_eq!(jobs.rows[0]["job_id"], "job-1");
    // The answer says what the name was read as, and when most rows don't have it.
    assert_eq!(jobs.read_as["jobs.id"], "job_id");
    let friend = query_readonly_sql(
        store.path(),
        "SELECT friend_id FROM inbound_journal",
        QueryOptions::default(),
    )
    .unwrap();
    assert!(
        friend.read_as["inbound_journal.friend_id"].contains("1 of 2 rows have it"),
        "{friend:?}"
    );
    // A query whose names are right says nothing extra.
    let plain = query_readonly_sql(
        store.path(),
        "SELECT job_id FROM jobs",
        QueryOptions::default(),
    )
    .unwrap();
    assert!(plain.read_as.is_empty());
    assert!(!serde_json::to_string(&plain).unwrap().contains("read_as"));

    // Structured lookups take the same names.
    let pending = query_readonly_table(
        store.path(),
        "obligations",
        &TableLookupFilter {
            status: Some("pending".into()),
            ..TableLookupFilter::default()
        },
        QueryOptions::default(),
    )
    .unwrap();
    assert_eq!(pending.rows[0]["id"], "obl-1");
    let message = query_readonly_table(
        store.path(),
        "inbound_journal",
        &TableLookupFilter {
            id: Some("imessage:m1".into()),
            ..TableLookupFilter::default()
        },
        QueryOptions::default(),
    )
    .unwrap();
    assert_eq!(message.row_count, 1);
}

#[test]
fn a_lookup_of_what_is_not_there_says_what_is() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with_a_message_answered(dir.path());
    let error = |sql: &str| {
        query_readonly_sql(store.path(), sql, QueryOptions::default())
            .unwrap_err()
            .to_string()
    };
    // `start_time_ns` is not a time of day, so it is never offered as one.
    let jobs = error("SELECT id, started_at FROM jobs");
    assert!(
        jobs.contains("no such column: started_at. `jobs` has job_id, pid,"),
        "{jobs}"
    );
    let field = error("SELECT o.title FROM obligations o");
    assert!(
        field.contains("`obligations` has id, lane, body; in `body`: content, createdAt, status"),
        "{field}"
    );
    let table = error("SELECT * FROM messages");
    assert!(
        table.contains("no such table: messages. The tables are ")
            && table.contains("inbound_journal (seq, idempotency_key, transport, payload"),
        "{table}"
    );
    let lookup = query_readonly_table(
        store.path(),
        "messages",
        &TableLookupFilter::default(),
        QueryOptions::default(),
    );
    assert!(
        lookup
            .unwrap_err()
            .to_string()
            .contains("jobs (job_id, pid,")
    );
    // A name a subquery left out is not helped by the table under it.
    let hidden = error("SELECT status FROM (SELECT job_id FROM jobs)");
    assert!(hidden.contains("no such column: status"), "{hidden}");
}

#[test]
fn update_bundle_runtime_version_preserves_existing_fields_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let meta_path = dir.path().join("bundle-meta.json");
    std::fs::write(
        &meta_path,
        serde_json::to_string_pretty(&json!({
            "engine": "rust-v2",
            "schemaRevision": 3,
            "runtimeVersion": "0.1.0-alpha.1814",
            "custom": {"keep": true}
        }))
        .unwrap(),
    )
    .unwrap();

    assert!(update_bundle_runtime_version(dir.path(), "2.0.0-alpha.4").unwrap());
    let updated: Value =
        serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(updated["runtimeVersion"], "2.0.0-alpha.4");
    assert_eq!(updated["engine"], "rust-v2");
    assert_eq!(updated["schemaRevision"], 3);
    assert_eq!(updated["custom"]["keep"], true);

    // Second call with the same version is a no-op.
    assert!(!update_bundle_runtime_version(dir.path(), "2.0.0-alpha.4").unwrap());
}
