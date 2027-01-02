use ouro_arc::{ArcStore, QueryOptions, TableLookupFilter};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink, Turn};
use ouro_daemon::nerves::surface_usage::{
    DroppedUsage, LedgerSink, StepTimes, Surface, UsageLedger, dropped_usage, ledger_since,
    step_times, usage_from_counters, usage_report,
};
use serde_json::json;
use std::sync::Arc;

const DAY: u64 = 86_400_000;
// 2026-12-20T00:00:00Z
const T0: u64 = 1_797_724_800_000;

#[test]
fn step_times_keep_the_longest_and_tell_a_sub_agents_apart() {
    let (dir, store) = store();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    let step = |at: u64, model: u64, calls: Option<u64>, subagent: bool| {
        sink.emit(
            TelemetryEvent::new("engine", "step_timed", Level::Debug, at)
                .attr("session_id", "private session")
                .attr("model_ms", model)
                .attr("calls_ms", calls.unwrap_or(0))
                .attr("calls", u64::from(calls.is_some()))
                .attr("subagent", subagent),
        );
    };
    step(T0, 1_000, Some(599_000), false);
    step(T0 + DAY, 3_000, None, false);
    step(T0 + DAY, 2_000, Some(3_598_000), true);
    drop(sink);
    drop(store);
    let reopened = ArcStore::open_bundle(dir.path()).unwrap();
    let times =
        |who: &str, part: &str, count, mean_ms, longest_ms, over_10_min, over_1_h| StepTimes {
            who: who.into(),
            part: part.into(),
            count,
            mean_ms,
            longest_ms,
            over_10_min,
            over_1_h,
        };
    assert_eq!(
        step_times(&reopened, T0 + DAY, 2).unwrap(),
        [
            times("sub-agent", "calls", 1, 3_598_000, 3_598_000, 1, 0),
            times("sub-agent", "model", 1, 2_000, 2_000, 0, 0),
            times("sub-agent", "step", 1, 3_600_000, 3_600_000, 1, 1),
            times("turn", "calls", 1, 599_000, 599_000, 0, 0),
            times("turn", "model", 2, 2_000, 3_000, 0, 0),
            times("turn", "step", 2, 301_500, 600_000, 1, 0),
        ]
    );
    // Only the days asked for, and nothing once they are too old.
    assert_eq!(step_times(&reopened, T0 + DAY, 1).unwrap().len(), 5);
    let saved = reopened.counters().unwrap();
    assert!(!saved.iter().any(|(name, _)| name.contains("private")));
    let ledger = UsageLedger::new(Arc::new(reopened));
    ledger.record(T0 + 92 * DAY, &surface("tool", "later"), "s", true);
    let reopened = ArcStore::open_bundle(dir.path()).unwrap();
    assert!(
        reopened
            .counters_with_prefix("step-time:")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn discarded_model_usage_is_durable_even_after_the_winning_turn_ends() {
    let (dir, store) = store();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    sink.emit(TelemetryEvent::new("engine", "turn_end", Level::Info, T0));
    for complete in [true, false] {
        sink.emit(
            TelemetryEvent::new(
                "providers",
                "silent_chat_discarded_usage",
                Level::Warn,
                T0 + 1,
            )
            .attr("model", "synthetic")
            .attr("session_id", "private session")
            .attr("attempt", 1)
            .attr("input_tokens", 11u64)
            .attr("output_tokens", 7u64)
            .attr("cache_read_tokens", 3u64)
            .attr("cache_write_tokens", 2u64)
            .attr("usage_complete", complete)
            .attr("text", "private words"),
        );
    }
    drop(sink);
    drop(store);
    let reopened = ArcStore::open_bundle(dir.path()).unwrap();
    let counters = reopened.counters_with_prefix("model-use:").unwrap();
    let count = |metric: &str| {
        counters
            .iter()
            .find(|(key, _)| key.ends_with(metric))
            .unwrap()
            .1
    };
    assert_eq!(count(":discarded_input_tokens"), 22);
    assert_eq!(count(":discarded_output_tokens"), 14);
    assert_eq!(count(":discarded_cache_read_tokens"), 6);
    assert_eq!(count(":discarded_cache_write_tokens"), 4);
    assert_eq!(count(":incomplete_discarded_usage"), 1);
    let told = DroppedUsage {
        model: "synthetic".into(),
        input_tokens: 22,
        output_tokens: 14,
        cache_read_tokens: 6,
        cache_write_tokens: 4,
        requests_not_fully_counted: 1,
    };
    assert_eq!(dropped_usage(&reopened, T0, 1).unwrap(), [told]);
    assert!(dropped_usage(&reopened, T0 + DAY, 1).unwrap().is_empty());
    let ledger = UsageLedger::new(Arc::new(reopened));
    ledger.record(T0 + 91 * DAY, &surface("tool", "later"), "s", true);
    let reopened = ArcStore::open_bundle(dir.path()).unwrap();
    assert!(
        reopened
            .counters_with_prefix("model-use:")
            .unwrap()
            .is_empty()
    );
    let events = reopened
        .query_table_readonly(
            "daemon_events",
            &TableLookupFilter::default(),
            QueryOptions::default(),
        )
        .unwrap();
    let saved = serde_json::to_string(&events).unwrap();
    assert!(saved.contains("discarded_usage"));
    assert!(!saved.contains("private"));
}

fn store() -> (tempfile::TempDir, Arc<ArcStore>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".gitignore"), "state/\n").unwrap();
    let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
    (dir, store)
}

fn turn_42() -> Turn {
    Turn {
        id: 42,
        session: "cli:robin".into(),
        began_ms: T0,
    }
}

fn surface(kind: &str, name: &str) -> Surface {
    Surface {
        kind: kind.into(),
        name: name.into(),
    }
}

#[test]
fn counts_calls_errors_retries_abandonments_and_time_to_success() {
    let (_dir, store) = store();
    let ledger = UsageLedger::new(Arc::clone(&store));
    // Session a: fails twice, then succeeds 3 s after the first failure.
    ledger.record(T0, &surface("tool", "shell"), "a", false);
    ledger.record(T0 + 1_000, &surface("tool", "shell"), "a", false);
    ledger.record(T0 + 3_000, &surface("tool", "shell"), "a", true);
    // Session b: fails and never comes back.
    ledger.record(T0 + 5_000, &surface("tool", "shell"), "b", false);
    // Session c: just works.
    ledger.record(T0 + 6_000, &surface("tool", "shell"), "c", true);

    let declared = [surface("tool", "shell"), surface("tool", "never_used")];
    let report = usage_report(&store, T0 + 7_000, 30, &declared).unwrap();
    let shell = report.iter().find(|u| u.name == "shell").unwrap();
    assert_eq!(shell.calls, 5);
    assert_eq!(shell.errors, 3);
    assert_eq!(shell.retries, 2);
    assert_eq!(shell.recovered, 1);
    assert_eq!(shell.abandoned, 1);
    assert_eq!(shell.mean_ms_to_success, Some(3_000));
    assert_eq!(shell.last_used.as_deref(), Some("2026-12-20"));

    let unused = report.iter().find(|u| u.name == "never_used").unwrap();
    assert_eq!(unused.calls, 0);
    assert_eq!(unused.last_used, None);
    // Unused surfaces sort first: they are what a review looks at first.
    assert_eq!(report[0].name, "never_used");
}

#[test]
fn report_window_drops_old_days_and_old_days_are_pruned() {
    let (_dir, store) = store();
    let ledger = UsageLedger::new(Arc::clone(&store));
    ledger.record(T0, &surface("cli", "status"), "s", true);
    ledger.record(T0 + 40 * DAY, &surface("cli", "status"), "s", true);
    let report = usage_report(&store, T0 + 40 * DAY, 30, &[]).unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].calls, 1);
    // Rows older than the retention window are deleted as new days arrive.
    ledger.record(T0 + 200 * DAY, &surface("cli", "status"), "s", true);
    let all = usage_report(&store, T0 + 200 * DAY, 365, &[]).unwrap();
    assert_eq!(all[0].calls, 1);
}

#[test]
fn names_outside_the_counter_alphabet_are_kept_readable() {
    let (_dir, store) = store();
    let ledger = UsageLedger::new(Arc::clone(&store));
    ledger.record(T0, &surface("mcp", "my server/tool"), "s", true);
    let report = usage_report(&store, T0, 30, &[]).unwrap();
    assert_eq!(report[0].name, "my-server-tool");
    assert_eq!(report[0].kind, "mcp");
}

#[test]
fn sink_records_tool_calls_and_surface_uses_and_keeps_recent_events() {
    let (_dir, store) = store();
    let sink = LedgerSink::default();
    // Events before the store is attached still reach memory, and are not lost silently.
    sink.emit(TelemetryEvent::new("engine", "turn_start", Level::Info, T0));
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    sink.emit(
        TelemetryEvent::new("engine", "tool_call", Level::Debug, T0)
            .attr("session_id", "s1")
            .attr("tool", "read_file")
            .attr("is_error", true),
    );
    sink.emit(
        TelemetryEvent::new("mcp", "surface_use", Level::Debug, T0 + 10)
            .attr("session_id", "s1")
            .attr("kind", "mcp")
            .attr("surface", "send_message")
            .attr("ok", true),
    );
    assert_eq!(sink.events().len(), 3);
    let report = usage_report(&store, T0 + 10, 30, &[]).unwrap();
    let read = report.iter().find(|u| u.name == "read_file").unwrap();
    assert_eq!(
        (read.kind.as_str(), read.calls, read.errors),
        ("tool", 1, 1)
    );
    let send = report.iter().find(|u| u.name == "send_message").unwrap();
    assert_eq!((send.kind.as_str(), send.calls, send.errors), ("mcp", 1, 0));
}

#[test]
fn preparation_persists_only_fixed_numeric_phases_and_flags() {
    let (dir, store) = store();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    sink.emit(
        TelemetryEvent::new("daemon", "turn_preparation", Level::Info, T0)
            .attr("turn_id", 17_i64)
            .attr("elapsed_ms", 250_u64)
            .attr("finished", true)
            .attr("session_id", "private-session")
            .attr("message", "private-message")
            .attr(
                "phases_ms",
                json!({"desk": 5, "board": 10, "session_start_hooks": 235,
                    "turn_start_hooks": "private-content", "private-phase": 99}),
            )
            .attr(
                "notes_read",
                json!({"git_ms": 1, "fetch_ms": 2, "take_in_ms": 3, "chat_ms": 4,
                    "ended": "gave_up", "private-part": "private-content"}),
            )
            .attr(
                "evidence_parts",
                json!({"sender_ms": 1, "owed_ms": 2, "roster_ms": 3, "picture_ms": 4,
                    "sends_ms": 5, "limits_ms": 6, "private-part": "private-content"}),
            )
            .attr(
                "before_ready",
                json!({"held_ms": 7, "quiet_ms": 8, "late": "question",
                    "private-part": "private-content"}),
            ),
    );
    let events = sink.events();
    let safe = &events[0];
    assert_eq!(safe.attrs.len(), 7);
    assert_eq!(
        safe.attrs["before_ready"],
        json!({"held_ms": 7, "quiet_ms": 8, "late": "question"})
    );
    assert_eq!(
        safe.attrs["notes_read"],
        json!({"git_ms": 1, "fetch_ms": 2, "take_in_ms": 3, "chat_ms": 4, "ended": "gave_up"})
    );
    assert_eq!(
        safe.attrs["evidence_parts"],
        json!({"sender_ms": 1, "owed_ms": 2, "roster_ms": 3, "picture_ms": 4,
            "sends_ms": 5, "limits_ms": 6})
    );
    assert_eq!(safe.attrs["turn_id"], 17);
    assert_eq!(
        safe.attrs["phases_ms"],
        json!({"desk": 5, "board": 10, "session_start_hooks": 235})
    );
    drop((sink, store));
    let reopened = ArcStore::open_bundle(dir.path()).unwrap();
    let rows = reopened
        .query_table_readonly(
            "daemon_events",
            &TableLookupFilter::default(),
            QueryOptions::default(),
        )
        .unwrap();
    let stored = serde_json::to_string(&rows.rows).unwrap();
    assert!(stored.contains("session_start_hooks"), "{stored}");
    assert!(!stored.contains("private"), "{stored}");
}

/// The ring of events is gone within hours, and a block has to be countable weeks later.
#[test]
fn each_block_is_kept_after_the_ring_forgets_it_and_without_what_was_said() {
    let (_dir, store) = store();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    let asked = |model: &str, outcome: &str| ouro_core::TriedModel {
        model: model.into(),
        outcome: outcome.into(),
        said: Some(ouro_core::Said::Model("private words of the model".into())),
    };
    let blocked = |at, tried: &[_], by| {
        sink.emit(
            TelemetryEvent::model_blocked("engine", at, "outward", tried, by)
                .attr("session_id", "private chat")
                .attr("message", "private words"),
        );
    };
    let first = asked("claude-opus-5.6", "cyber");
    blocked(T0, std::slice::from_ref(&first), Some("claude-opus-4.8"));
    blocked(T0, &[first, asked("grok-4.7", "private reason")], None);
    for at in 0..600 {
        sink.emit(TelemetryEvent::new("daemon", "other", Level::Warn, T0 + at));
    }
    let ring = store
        .query_readonly(
            "SELECT kind FROM daemon_events WHERE kind = 'model_blocked'",
            QueryOptions::default(),
        )
        .unwrap();
    assert!(ring.rows.is_empty(), "the ring kept them: {ring:?}");
    let kept: Vec<_> = (store.list(ouro_arc::KIND_MODEL_BLOCKS).unwrap().into_iter())
        .map(|record| record.body)
        .collect();
    assert_eq!(
        kept,
        [
            json!({
                "at_ms": T0, "lane": "outward", "category": "cyber",
                "tried": [{"model": "claude-opus-5.6", "outcome": "cyber"}],
                "answered_by": "claude-opus-4.8",
                "turn_id": null, "session_id": null, "turn_ms": null,
            }),
            json!({
                "at_ms": T0, "lane": "outward", "category": "cyber",
                "tried": [
                    {"model": "claude-opus-5.6", "outcome": "cyber"},
                    {"model": "grok-4.7", "outcome": "unlisted_category"},
                ],
                "answered_by": null,
                "turn_id": null, "session_id": null, "turn_ms": null,
            }),
        ]
    );
}

/// An agent's database from before the timings gains their column, keeps its rows, and still takes
/// those an older build writes.
#[test]
fn a_database_from_before_the_timings_keeps_its_rows_and_takes_new_ones() {
    let (dir, store) = store();
    let db = rusqlite::Connection::open(store.path()).unwrap();
    db.execute_batch(
        "ALTER TABLE daemon_events DROP COLUMN preparation; \
         ALTER TABLE daemon_events DROP COLUMN session_id; \
         ALTER TABLE daemon_events DROP COLUMN turn_ms; \
         ALTER TABLE daemon_events DROP COLUMN request",
    )
    .unwrap();
    let before = "INSERT OR REPLACE INTO daemon_events (ts_ms, level, component, kind, turn_id) \
                  VALUES (1, 'warn', 'daemon', 'older', NULL)";
    db.execute_batch(before).unwrap();
    drop((db, store));
    let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    sink.emit(
        TelemetryEvent::new("daemon", "turn_preparation", Level::Info, T0)
            .attr("turn_id", 17_i64)
            .attr("phases_ms", json!({"desk": 5})),
    );
    let db = rusqlite::Connection::open(store.path()).unwrap();
    db.execute_batch(before).unwrap();
    let mut rows = db
        .prepare("SELECT kind, preparation IS NOT NULL FROM daemon_events ORDER BY seq")
        .unwrap();
    let rows: Vec<(String, bool)> = rows
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let had = |kind: &str, ready| (kind.to_string(), ready);
    let expected = [
        had("older", false),
        had("turn_preparation", true),
        had("older", false),
    ];
    assert_eq!(rows, expected);
}

#[test]
fn startup_warnings_and_turns_are_searchable_without_payloads_after_reopen() {
    let (dir, store) = store();
    let sink = LedgerSink::default();
    sink.emit(
        TelemetryEvent::new("daemon", "bundle_unreadable", Level::Warn, T0)
            .attr("error", "private diagnostic")
            .attr("turn_id", 777),
    );
    for i in 1..=1_000 {
        sink.emit(TelemetryEvent::new("engine", "step", Level::Debug, T0 + i));
    }
    let recent = sink.events();
    assert_eq!(recent.len(), 256);
    assert_eq!(recent[0].ts_ms, T0 + 745);
    assert_eq!(recent[255].ts_ms, T0 + 1_000);
    sink.attach(UsageLedger::new(store));
    let turn = Turn::enter(Some(turn_42()));
    for name in ["turn_start", "turn_end"] {
        sink.emit(
            TelemetryEvent::new("engine", name, Level::Info, T0 + 1_001)
                .attr("session_id", "private session")
                .attr("text", "private text"),
        );
    }
    drop(turn);
    sink.emit(TelemetryEvent::new("other", "turn_start", Level::Info, T0));
    sink.emit(
        TelemetryEvent::new("private\ncomponent", &"a".repeat(1_000), Level::Error, T0)
            .attr("args", json!({"nested": "private argument"})),
    );
    let recent = sink.events();
    assert!(
        recent
            .iter()
            .all(|e| e.attrs.is_empty() || e.attrs.keys().eq(["session_id", "turn_id", "turn_ms"]))
    );
    assert!(!format!("{recent:?}").contains("private"));
    drop(sink);
    let reopened = ArcStore::open_bundle(dir.path()).unwrap();
    let found = reopened
        .query_table_readonly(
            "daemon_events",
            &TableLookupFilter::default(),
            QueryOptions::default(),
        )
        .unwrap();
    assert_eq!(
        found.rows,
        [
            json!({"seq":4, "ts_ms":T0, "level":"error", "component":"unknown", "kind":"unknown", "turn_id":null, "preparation":null, "session_id":null, "turn_ms":null, "request":null}),
            json!({"seq":3, "ts_ms":T0+1_001, "level":"info", "component":"engine", "kind":"turn_end", "turn_id":42, "preparation":null, "session_id":"cli:robin", "turn_ms":1_001, "request":null}),
            json!({"seq":2, "ts_ms":T0+1_001, "level":"info", "component":"engine", "kind":"turn_start", "turn_id":42, "preparation":null, "session_id":"cli:robin", "turn_ms":1_001, "request":null}),
            json!({"seq":1, "ts_ms":T0, "level":"warn", "component":"daemon", "kind":"bundle_unreadable", "turn_id":null, "preparation":null, "session_id":null, "turn_ms":null, "request":null}),
        ]
    );
}

#[test]
fn disk_ring_wraps_by_insertion_order_across_restarts_and_an_existing_schema() {
    let (dir, store) = store();
    // Simulate the previous version, which already has all the other unversioned additions.
    let db = rusqlite::Connection::open(store.path()).unwrap();
    db.execute_batch("DROP TABLE daemon_events").unwrap();
    drop((db, store));
    for batch in 0..2 {
        let sink = LedgerSink::default();
        sink.attach(UsageLedger::new(Arc::new(
            ArcStore::open_bundle(dir.path()).unwrap(),
        )));
        for i in 0..600 {
            sink.emit(TelemetryEvent::new(
                "engine",
                "loop_broken",
                Level::Warn,
                T0 - batch * 600 - i,
            ));
        }
    }
    let reopened = ArcStore::open_bundle(dir.path()).unwrap();
    let found = reopened
        .query_readonly(
            "SELECT count(*) AS n, min(seq) AS first, max(seq) AS last, min(ts_ms) AS newest \
             FROM daemon_events WHERE level = 'warn' AND kind = 'loop_broken'",
            QueryOptions::default(),
        )
        .unwrap();
    assert_eq!(
        found.rows,
        [json!({"n":512, "first":689, "last":1200, "newest":T0-1199})]
    );
}

#[test]
fn a_failed_diagnostic_write_does_not_disable_recording_or_usage_counts() {
    let (_dir, store) = store();
    rusqlite::Connection::open(store.path())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_one BEFORE INSERT ON daemon_events WHEN NEW.ts_ms = 1
             BEGIN SELECT RAISE(FAIL, 'synthetic write failure'); END;",
        )
        .unwrap();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    sink.emit(
        TelemetryEvent::new("engine", "tool_call", Level::Warn, 1)
            .attr("tool", "read_file")
            .attr("is_error", true),
    );
    sink.emit(TelemetryEvent::new("engine", "loop_broken", Level::Warn, 2));
    assert_eq!(sink.names(), ["tool_call", "loop_broken"]);
    assert_eq!(usage_report(&store, 2, 1, &[]).unwrap()[0].errors, 1);
    let saved = store
        .query_readonly("SELECT kind FROM daemon_events", QueryOptions::default())
        .unwrap();
    assert_eq!(saved.rows, [json!({"kind":"loop_broken"})]);
}

#[test]
fn a_warning_from_inside_a_transaction_waits_for_the_next_event_and_never_hangs() {
    let (_dir, store) = store();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    store
        .transaction(|_| {
            sink.emit(TelemetryEvent::new(
                "daemon",
                "turn_waits_for_process",
                Level::Warn,
                1,
            ));
            Ok(())
        })
        .unwrap();
    // Nor does another process that is writing hold it up, or lose what waits.
    let other = rusqlite::Connection::open(store.path()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let asked = std::time::Instant::now();
    sink.emit(TelemetryEvent::new("engine", "turn_start", Level::Info, 2));
    assert!(asked.elapsed() < std::time::Duration::from_secs(4));
    other.execute_batch("COMMIT").unwrap();
    sink.emit(TelemetryEvent::new("engine", "turn_end", Level::Info, 3));
    let saved = store
        .query_readonly(
            "SELECT kind FROM daemon_events ORDER BY seq",
            QueryOptions::default(),
        )
        .unwrap();
    assert_eq!(
        saved.rows,
        ["turn_waits_for_process", "turn_start", "turn_end"].map(|kind| json!({"kind": kind}))
    );
}

#[test]
fn only_a_successful_use_marked_by_the_turn_counts_after_search() {
    let (_dir, store) = store();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    let call = |session: &str, tool: &str| {
        TelemetryEvent::new("engine", "tool_call", Level::Debug, T0)
            .attr("session_id", session)
            .attr("tool", tool)
            .attr("is_error", false)
    };
    sink.emit(call("a", "find_tools"));
    sink.emit(call("b", "queue"));
    sink.emit(call("a", "other"));
    sink.emit(call("a", "queue").attr("after_search", true));
    sink.emit(call("a", "queue"));
    sink.emit(call("a", "find_tools"));
    sink.emit(
        call("a", "search")
            .attr("after_search", true)
            .attr("is_error", true),
    );
    let report = usage_report(&store, T0, 1, &[]).unwrap();
    let counted = |name: &str| report.iter().find(|u| u.name == name).unwrap();
    assert_eq!(counted("find_tools").calls, 2);
    assert_eq!(
        (counted("queue").calls, counted("queue").after_search),
        (3, 1)
    );
    assert_eq!(counted("other").after_search, 0);
    assert_eq!(counted("search").after_search, 0);
}

fn synthetic_bundle(dir: &std::path::Path) -> std::path::PathBuf {
    let root = dir.join("synthetic.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(
        root.join("agent.json"),
        r#"{"name":"synthetic","humanFacing":{"provider":"synthetic","model":"synthetic-1"},"agentFacing":{"provider":"synthetic","model":"synthetic-1"}}"#,
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
    root
}

#[test]
fn a_restarted_daemon_can_find_a_warning_and_pair_a_real_turn_with_arc_query() {
    use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap().with_machine("synthetic");
    daemon.redactor().add_vault_value("fixture_value");
    daemon.telemetry_sink().emit(
        TelemetryEvent::new("fixture_value", "startup_warning", Level::Warn, T0)
            .attr("error", "private diagnostic"),
    );
    daemon
        .run_turn(&TurnRequest::new("first", "hello"), &SyntheticModel)
        .unwrap();
    assert!(!format!("{:?}", daemon.telemetry()).contains("fixture_value"));
    drop(daemon);

    let reopened = Daemon::open(&root).unwrap().with_machine("synthetic");
    let sql = "SELECT w.kind, s.kind AS started, e.kind AS ended FROM daemon_events w \
               JOIN daemon_events s ON w.seq < s.seq \
               JOIN daemon_events e ON s.turn_id = e.turn_id AND s.seq < e.seq \
               WHERE w.component = 'unknown' AND w.level = 'warn' AND w.kind = 'startup_warning' \
               AND s.kind = 'turn_start' AND e.kind = 'turn_end'";
    let mut request =
        TurnRequest::new("second", &format!("/tool arc_query {}", json!({"sql":sql})));
    request.trust = ouro_core::Trust::Own;
    reopened.run_turn(&request, &SyntheticModel).unwrap();
    let (text, is_error) = crate::capabilities::last_tool_result_from_sessions(&root);
    assert!(!is_error, "{text}");
    let found: serde_json::Value =
        serde_json::from_str(ouro_core::outside::unmarked(&text)).unwrap();
    assert_eq!(
        found["rows"],
        json!([{"kind":"startup_warning","started":"turn_start","ended":"turn_end"}])
    );
}

/// Two chats' turns run at once and a provider stops the model of one. Which one, and when in it,
/// is in the records themselves, also once the ring has forgotten the turn's start.
#[test]
fn a_block_says_which_turn_and_chat_it_was_in_and_when() {
    use ouro_core::{ModelError, ModelExecutor, ModelFallback, ModelRequest, TriedModel};
    use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};

    /// Blocks the turn about the gate once both turns are asking, and lets another model answer it.
    struct Gate(std::sync::Barrier);
    impl ModelExecutor for Gate {
        fn complete(
            &self,
            request: &ModelRequest,
            cancel: &ouro_core::CancelToken,
        ) -> Result<ouro_core::ModelStream, ModelError> {
            if request.fallback.is_some() {
                std::thread::sleep(std::time::Duration::from_millis(20));
                return SyntheticModel.complete(request, cancel);
            }
            self.0.wait();
            if !format!("{:?}", request.messages).contains("gate") {
                return SyntheticModel.complete(request, cancel);
            }
            Err(ModelError::RefusedForNow {
                category: "cyber".into(),
                fallback: Box::new(ModelFallback {
                    from: "model-a".into(),
                    to: "model-b".into(),
                    tried: vec![TriedModel {
                        model: "model-a".into(),
                        outcome: "cyber".into(),
                        said: None,
                    }],
                    ..ModelFallback::default()
                }),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap().with_machine("synthetic");
    let model = Gate(std::sync::Barrier::new(2));
    std::thread::scope(|scope| {
        for (chat, text) in [("cli:robin", "Open the gate"), ("habit:water-plants", "Go")] {
            let (daemon, model) = (&daemon, &model);
            scope.spawn(move || {
                daemon
                    .run_turn(&TurnRequest::new(chat, text), model)
                    .unwrap()
            });
        }
    });
    let store = daemon.arc_store().unwrap();
    let rows = |sql: &str| (store.query_readonly(sql, QueryOptions::default()).unwrap()).rows;
    let took = rows(
        "SELECT f.turn_id, f.session_id, f.turn_ms FROM daemon_events f \
         JOIN daemon_events s USING (turn_id, session_id) \
         WHERE f.kind = 'refusal_fallback' AND s.kind = 'turn_start'",
    );
    assert_eq!(took.len(), 1, "{took:?}");
    assert_eq!(took[0]["session_id"], "cli:robin");
    assert!(took[0]["turn_ms"].as_u64().is_some(), "{took:?}");
    let each = rows(
        "SELECT session_id, count(DISTINCT turn_id) AS turns, count(*) > 2 AS rows \
         FROM daemon_events WHERE turn_id IS NOT NULL GROUP BY session_id ORDER BY session_id",
    );
    assert_eq!(
        each,
        ["cli:robin", "habit:water-plants"]
            .map(|chat| json!({"session_id": chat, "turns": 1, "rows": 1}))
    );

    for at in 0..600 {
        let other = TelemetryEvent::new("daemon", "other", Level::Warn, T0 + at);
        daemon.telemetry_sink().emit(other);
    }
    // When it was blocked, not when the turn ended.
    let kept =
        rows("SELECT turn_id, session_id, turn_ms FROM arc_records WHERE kind = 'model_blocks'");
    assert_eq!(kept, took);
}

/// A word that was asked for can be looked up afterwards, by the turn it was for.
#[test]
fn how_a_first_word_ended_is_kept_with_its_turn_and_nothing_else() {
    let (_dir, store) = store();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    let kept = [
        ("engine", "first_word_due", Level::Info),
        ("providers", "silent_chat_discarded_usage", Level::Warn),
        ("engine", "word_request", Level::Info),
        ("engine", "first_word_from_word_step", Level::Info),
        ("engine", "first_request_asked", Level::Info),
        ("engine", "first_request_stopped", Level::Info),
    ];
    let _turn = Turn::enter(Some(turn_42()));
    for (component, name, level) in kept {
        sink.emit(TelemetryEvent::new(component, name, level, T0));
    }
    let sql = "SELECT kind, turn_id FROM daemon_events ORDER BY seq";
    let found = (store.query_readonly(sql, QueryOptions::default())).unwrap();
    let expected = kept.map(|(_, name, _)| json!({"kind": name, "turn_id": 42}));
    assert_eq!(found.rows, expected);
}

/// Times and counts only: nothing else an event carries is kept.
#[test]
fn what_a_words_request_read_from_the_cache_is_kept_in_numbers() {
    let (_dir, store) = store();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    let _turn = Turn::enter(Some(turn_42()));
    sink.emit(
        TelemetryEvent::new("engine", "word_request", Level::Info, T0)
            .attr("first_byte_ms", 2_700)
            .attr("input_tokens", 7)
            .attr("cache_read_tokens", 400_000)
            .attr("cache_write_tokens", "a private word")
            .attr("said", "a private word"),
    );
    let sql = "SELECT turn_id, request FROM daemon_events";
    let found = (store.query_readonly(sql, QueryOptions::default())).unwrap();
    let request = r#"{"cache_read_tokens":400000,"first_byte_ms":2700,"input_tokens":7}"#;
    assert_eq!(found.rows, [json!({"turn_id": 42, "request": request})]);
}

#[test]
fn a_daemon_records_the_tool_calls_its_turns_report() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = ouro_daemon::Daemon::open(&root).unwrap();
    let store = daemon.arc_store().unwrap();
    daemon.telemetry_sink().emit(
        TelemetryEvent::new("engine", "tool_call", Level::Debug, T0)
            .attr("session_id", "s1")
            .attr("tool", "read_file")
            .attr("is_error", false),
    );
    let report = usage_report(&store, T0, 30, &[]).unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!((report[0].name.as_str(), report[0].calls), ("read_file", 1));
}

#[test]
fn a_use_that_reports_bytes_shows_its_mean_size() {
    let (_dir, store) = store();
    let sink = LedgerSink::default();
    sink.attach(UsageLedger::new(Arc::clone(&store)));
    for bytes in [100u64, 300] {
        sink.emit(
            TelemetryEvent::new("daemon", "surface_use", Level::Debug, T0)
                .attr("session_id", "s1")
                .attr("kind", "prompt")
                .attr("surface", "psyche/SOUL.md")
                .attr("ok", true)
                .attr("bytes", bytes),
        );
    }
    let report = usage_report(&store, T0, 30, &[]).unwrap();
    assert_eq!(report[0].name, "psyche-SOUL.md");
    assert_eq!((report[0].calls, report[0].mean_bytes), (2, Some(200)));
}

#[test]
fn the_ledger_says_the_first_day_it_has() {
    let (_dir, store) = store();
    assert_eq!(ledger_since(&store).unwrap(), None);
    let ledger = UsageLedger::new(Arc::clone(&store));
    ledger.record(T0 + 3 * DAY, &surface("tool", "shell"), "s", true);
    ledger.record(T0 + 5 * DAY, &surface("cli", "status"), "s", true);
    assert_eq!(ledger_since(&store).unwrap().as_deref(), Some("2026-12-23"));
}

#[test]
fn with_no_ledger_every_declared_surface_shows_at_zero() {
    let report = usage_from_counters(Vec::new(), T0, 30, &[surface("skill", "a skill")]);
    assert_eq!(report.len(), 1);
    assert_eq!((report[0].name.as_str(), report[0].calls), ("a-skill", 0));
}
