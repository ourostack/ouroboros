use ouro_core::redact::SecretRedactor;
use ouro_core::{
    Effect, ModelExecutor, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::composed_ui::{CANONICAL_VIEWS, validate_composed_tree};
use ouro_daemon::credentials::{
    CredentialLookup, CredentialManager, CredentialSource, MemoryKeychain, MemoryVaultBackend,
};
use ouro_daemon::hands::tools::{DaemonSubagentSpawner, SUBAGENT_ARC_KIND};
use ouro_daemon::{
    ControlConfig, ControlServer, Daemon, DaemonMcpDriver, SyntheticModel, TurnRequest,
    build_mcp_server, build_sense_host, parse_lane_fallbacks, read_descriptor,
};
use ouro_mind::LaneName;
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::identity::BoundSender;
use ouro_sense_host::runner::{TurnReply, TurnRequest as SenseTurnRequest, TurnRunner};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn synthetic_bundle(dir: &Path) -> PathBuf {
    let root = dir.join("companion.ouro");
    write_file(&root, ".gitignore", "state/\n");
    write_file(
        &root,
        "agent.json",
        &json!({
            "name": "companion",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {
                "cli": {"enabled": true},
                "teams": {"enabled": true},
            },
            "providerFallback": {
                "outward": [
                    {"provider": "anthropic", "model": "claude-sonnet-4.5"}
                ]
            }
        })
        .to_string(),
    );
    write_file(&root, "psyche/SOUL.md", "Helpful, truthful, reversible.");
    write_file(
        &root,
        "arc/obligations/obl-1.json",
        &json!({"id": "obl-1", "status": "pending", "title": "Follow up with friend"}).to_string(),
    );
    write_file(
        &root,
        "arc/obligations/inner/obl-i1.json",
        &json!({"id": "obl-i1", "status": "open", "title": "Consolidate diary"}).to_string(),
    );
    root
}

struct ApprovalTool(Arc<AtomicUsize>);

impl ToolExecutor for ApprovalTool {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "send_wire",
                "Consequential action requiring digest-bound approval.",
                json!({"type": "object"}),
            )
            .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, _: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        assert!(ctx.approved);
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOutcome::ok("wire_completed")
    }
}

fn read_ws_text_frame(reader: &mut BufReader<TcpStream>) -> (u8, String) {
    let mut header = [0u8; 2];
    reader.read_exact(&mut header).unwrap();
    let opcode = header[0] & 0x0f;
    let mut len = u64::from(header[1] & 0x7f);
    if len == 126 {
        let mut ext = [0u8; 2];
        reader.read_exact(&mut ext).unwrap();
        len = u64::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        let mut ext = [0u8; 8];
        reader.read_exact(&mut ext).unwrap();
        len = u64::from_be_bytes(ext);
    }
    let mut payload = vec![0u8; len as usize];
    reader.read_exact(&mut payload).unwrap();
    (opcode, String::from_utf8_lossy(&payload).into_owned())
}

fn send_masked_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut out = vec![0x80 | (opcode & 0x0f), 0x80 | (payload.len() as u8)];
    out.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        out.push(b ^ mask[i % 4]);
    }
    stream.write_all(&out).unwrap();
    stream.flush().unwrap();
}

/// A turn of the agent's own work.
fn own(session: &str, message: &str) -> TurnRequest {
    let mut turn = TurnRequest::new(session, message);
    turn.trust = Trust::Own;
    turn
}

#[test]
fn tools_skills_fs_search_and_in_process_subagent_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    daemon.migrate_arc().unwrap();

    // Embedded `skill-management` skill is loaded automatically into inspect().
    let inspect = daemon.inspect();
    let skills = inspect["skills"].as_array().unwrap();
    assert!(
        skills.iter().any(|s| s == "skill-management"),
        "embedded skill-management must be present: {skills:?}"
    );

    // Built-in confined FsTools work directly inside run_turn_arc!
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
    let write_turn = daemon
        .run_turn_arc(
            &own(
                "tools-s1",
                r#"/tool write_file {"path":"notes/hello.txt","content":"ouroboros v2 works"}"#,
            ),
            Arc::clone(&model),
        )
        .unwrap();
    assert_eq!(write_turn.status, "completed");
    assert!(
        write_turn.text.contains("wrote 18 bytes"),
        "{}",
        write_turn.text
    );

    let read_turn = daemon
        .run_turn_arc(
            &own("tools-s2", r#"/tool read_file {"path":"notes/hello.txt"}"#),
            Arc::clone(&model),
        )
        .unwrap();
    assert!(read_turn.text.contains("ouroboros v2 works"));

    // Escape attempt is refused by FsTools containment.
    let escape = daemon
        .run_turn_arc(
            &own("tools-s3", r#"/tool read_file {"path":"../../etc/passwd"}"#),
            Arc::clone(&model),
        )
        .unwrap();
    assert!(
        escape.text.contains("outside the workspace"),
        "{}",
        escape.text
    );

    // Real desk_search searches diary + arc records!
    daemon
        .run_turn_arc(
            &own(
                "tools-s4",
                r#"/tool desk_record_write {"text":"meeting with Ada about Rust v2"}"#,
            ),
            Arc::clone(&model),
        )
        .unwrap();
    let hits = daemon.search("Ada");
    assert_eq!(hits["matches"].as_array().unwrap().len(), 1);
    // Newest first, so the 50-hit cap drops the oldest; a line in an undated note keeps its age.
    let record = root.join("desk/_record");
    std::fs::create_dir_all(record.join("notes")).unwrap();
    std::fs::write(
        record.join("diary/2026-01-20.md"),
        "Gatefold is in review\n".repeat(60),
    )
    .unwrap();
    std::fs::write(
        record.join("diary/2026-01-21.md"),
        "watching Gatefold's review\nGatefold is live\n",
    )
    .unwrap();
    std::fs::write(
        record.join("notes/friend-ada.md"),
        "- 2026-01-22: Ada likes tea\n- asked about Gatefold\n- 2026-01-23: Ada is away\n",
    )
    .unwrap();
    std::fs::write(
        record.join("diary/facts.jsonl"),
        "{\"text\":\"Gatefold began\",\"createdAt\":\"2025-03-01T00:00:00Z\"}\n",
    )
    .unwrap();
    assert_eq!(
        daemon.search("Gatefold began")["matches"][0]["date"],
        "2025-03-01"
    );
    let dated = daemon.search("gatefold");
    let shown: Vec<_> = dated["matches"].as_array().unwrap().iter().collect();
    assert_eq!((shown.len(), &dated["truncated"]), (50, &json!(true)));
    let top: Vec<_> = shown[..4]
        .iter()
        .map(|m| (&m["date"], &m["snippet"]))
        .collect();
    assert_eq!(
        json!(top),
        json!([
            ["2026-01-22", "- asked about Gatefold"],
            ["2026-01-21", "Gatefold is live"],
            ["2026-01-21", "watching Gatefold's review"],
            ["2026-01-20", "Gatefold is in review"]
        ])
    );
    let arc_hits = daemon.search("Follow up");
    assert_eq!(arc_hits["matches"].as_array().unwrap().len(), 1);
    assert!(arc_hits.get("could_not_read").is_none());

    // What can't be read isn't "no matches".
    let diary = record.join("diary");
    std::fs::rename(&diary, record.join("diary-away")).unwrap();
    std::fs::write(&diary, "a file where the folder was").unwrap();
    let partly = daemon.search("Gatefold is live");
    assert_eq!(partly["matches"], json!([]));
    assert_eq!(partly["could_not_read"], json!(["desk/diary"]), "{partly}");
    std::fs::remove_file(&diary).unwrap();
    std::fs::rename(record.join("diary-away"), &diary).unwrap();

    // Real in-process SubagentRuntime spawns, executes, persists to arc, and reconciles!
    let delegated = daemon
        .delegate_subagent(
            "parent-s1",
            "summarize hello",
            LaneName::Outward,
            Trust::Friend,
            Arc::clone(&model),
        )
        .unwrap();
    assert!(delegated["id"].as_str().unwrap().starts_with("sub-"));
    assert_eq!(delegated["result"]["status"], "completed");
    assert!(
        delegated["result"]["summary"]
            .as_str()
            .unwrap()
            .contains("summarize hello")
    );
    let arc = daemon.arc_store().unwrap();
    let saved = arc.list(SUBAGENT_ARC_KIND).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].body["state"], "finished");

    // Simulate an interrupted sub-agent from a prior daemon crash -> reconciled cleanly.
    arc.put_record(
        SUBAGENT_ARC_KIND,
        "sub-orphan",
        &json!({"id": "sub-orphan", "state": "running"}),
    )
    .unwrap();
    let reconciled = DaemonSubagentSpawner::reconcile_interrupted(&arc);
    assert_eq!(reconciled, vec!["sub-orphan"]);
    assert_eq!(
        arc.get_record(SUBAGENT_ARC_KIND, "sub-orphan")
            .unwrap()
            .unwrap()
            .body["state"],
        "interrupted"
    );

    // Subagent spawn inside run_turn rejects escalating sandbox_profile fail-closed.
    let bad_profile = daemon
        .run_turn_arc(
            &own(
                "tools-s5",
                r#"/tool subagent_spawn {"task":"hi","sandbox_profile":"unrestricted"}"#,
            ),
            Arc::clone(&model),
        )
        .unwrap();
    assert!(
        bad_profile.text.contains("capability escalation"),
        "{}",
        bad_profile.text
    );
}

#[test]
fn fetch_url_is_registered_trust_gated_and_ssrf_hardened() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    daemon.migrate_arc().unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);

    for low_trust in [Trust::Stranger, Trust::Acquaintance] {
        let mut req = TurnRequest::new(
            &format!("fetch-denied-{low_trust:?}"),
            r#"/tool fetch_url {"url":"https://example.com/"}"#,
        );
        req.trust = low_trust;
        let turn = daemon.run_turn_arc(&req, Arc::clone(&model)).unwrap();
        assert!(
            turn.text.contains("Friend trust or higher"),
            "expected trust denial for {low_trust:?}, got: {}",
            turn.text
        );
    }

    // Nothing listens on port 1: Family's call goes out and fails, Friend's never leaves.
    for (trust, expected) in [
        (
            Trust::Friend,
            "refused: `127.0.0.1` is at 127.0.0.1, a private",
        ),
        (Trust::Family, "request failed for http://127.0.0.1:1/"),
    ] {
        let mut req = TurnRequest::new(
            &format!("fetch-ssrf-{trust:?}"),
            r#"/tool fetch_url {"url":"http://127.0.0.1:1/"}"#,
        );
        req.trust = trust;
        let turn = daemon.run_turn_arc(&req, Arc::clone(&model)).unwrap();
        assert!(turn.text.contains(expected), "{trust:?}: {}", turn.text);
    }
}

fn assert_ready_or_read_deadline(status: &Value) {
    assert_eq!(status["diagnostics"]["error"], 0, "{status}");
    if status["status"] == "partial" {
        assert_eq!(status["ready"], false, "{status}");
        assert!(
            status["state"]["read_error"]
                .as_str()
                .is_some_and(|why| why.contains("the status read deadline expired")),
            "{status}"
        );
        assert!(
            status["state"]["unread"]
                .as_array()
                .is_some_and(|parts| !parts.is_empty()),
            "{status}"
        );
    } else {
        assert_eq!(status["status"], "ready", "{status}");
        assert_eq!(status["ready"], true, "{status}");
    }
}

#[test]
fn composed_status_does_not_migrate_an_uninitialized_daemon_store() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    store
        .put_record(ouro_arc::KIND_OBLIGATIONS, "synthetic", &json!({}))
        .unwrap();
    drop(store);
    let writer = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    writer
        .execute_batch("DROP INDEX model_calls_at; BEGIN IMMEDIATE;")
        .unwrap();
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let mut server = ControlServer::start(
        daemon,
        Arc::new(SyntheticModel),
        None,
        ControlConfig {
            bind_addr: "127.0.0.1:0".into(),
            write_descriptor: false,
            ..ControlConfig::default()
        },
    )
    .unwrap();
    let start = std::time::Instant::now();
    let reply = server.client().composed_ui("status").unwrap();
    // Origin: implementer, 2027-01-02: reuse the WAL fixture's five-budget HTTP scheduling allowance.
    assert!(
        start.elapsed() < ouro_arc::DAEMON_STATUS_READ_LIMIT * 5,
        "{reply}"
    );
    let data = &reply["structuredContent"]["ouro"]["data"];
    assert_eq!(
        data["state"]["records"][ouro_arc::KIND_OBLIGATIONS],
        1,
        "{reply}"
    );
    assert!(data["state"]["read_error"].is_null(), "{reply}");
    let indexes: u64 = writer
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='model_calls_at'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexes, 0, "observing the store cannot migrate it");
    writer.execute_batch("ROLLBACK").unwrap();
    server.shutdown();
}

fn hide_record_body(writer: &rusqlite::Connection, kind: &str) {
    writer
        .execute_batch(&format!(
            "ALTER TABLE {kind} RENAME TO synthetic_projection_error;"
        ))
        .unwrap();
    let columns = writer
        .prepare("PRAGMA table_info(synthetic_projection_error)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .map(|column| column.unwrap())
        .filter(|column| column != "body")
        .map(|column| format!("\"{}\"", column.replace('\"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    writer
        .execute_batch(&format!(
            "CREATE VIEW {kind} AS SELECT {columns} FROM synthetic_projection_error"
        ))
        .unwrap();
}

#[test]
fn a_genuine_projection_failure_keeps_measured_status_and_its_error() {
    for kind in [
        ouro_arc::KIND_OBLIGATIONS,
        ouro_arc::KIND_HABITS,
        ouro_arc::KIND_SCHEDULED_TASKS,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = synthetic_bundle(dir.path());
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        store.put_record(kind, "synthetic", &json!({})).unwrap();
        drop(store);
        let writer = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
        hide_record_body(&writer, kind);
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let before = daemon.status().unwrap();
        let mcp = build_mcp_server(DaemonMcpDriver::new(
            Arc::clone(&daemon),
            Arc::new(SyntheticModel),
            LaneName::Outward,
            Trust::Own,
        ));
        let conn = ouro_mcp::Connection::new();
        mcp.handle(&conn, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"synthetic-status","version":"1"}
    }}));
        let reply = mcp
            .handle(
                &conn,
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"ouro_status","arguments":{}
                }}),
            )
            .unwrap();
        let mut raw = reply["result"]["structuredContent"].clone();
        let view = raw.as_object_mut().unwrap().remove("ouro").unwrap();
        assert_eq!(raw["status"], "partial", "{reply}");
        assert_eq!(raw["ready"], false, "{reply}");
        assert_eq!(
            raw["state"]["records"], before["state"]["records"],
            "{reply}"
        );
        assert_eq!(raw["diagnostics"], before["diagnostics"], "{reply}");
        assert!(
            raw["error"].as_str().unwrap().contains("no such column"),
            "{reply}"
        );
        assert!(
            !raw["state"]["read_error"]
                .as_str()
                .unwrap()
                .contains("deadline expired"),
            "{reply}"
        );
        assert_eq!(raw, view["data"], "{reply}");
        let text: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(raw, text, "{reply}");
    }
}

fn read_with_pinned_wal(
    writer: &rusqlite::Connection,
    read: impl FnOnce() -> Value + Send,
) -> Value {
    let start = std::time::Instant::now();
    // Origin: implementer, 2027-01-02: five existing read budgets allow HTTP scheduling, not a runtime relaxation.
    let patience = ouro_arc::DAEMON_STATUS_READ_LIMIT * 5;
    let value = std::thread::scope(|scope| {
        let request = scope.spawn(read);
        loop {
            writer
                .execute(
                    "UPDATE synthetic_slow_status SET generation=generation+1",
                    [],
                )
                .unwrap();
            let busy: i64 = writer
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                .unwrap();
            if busy == 1 {
                break;
            }
            assert!(start.elapsed() < patience, "status never pinned WAL");
            // Origin: implementer, 2027-01-02: reuse the CLI WAL fixture's 10 ms observation interval.
            std::thread::sleep(Duration::from_millis(10));
        }
        request.join().unwrap()
    });
    assert!(start.elapsed() < patience, "{value}");
    let busy: i64 = writer
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .unwrap();
    assert_eq!(busy, 0, "the completed call released its reader");
    value
}

#[test]
fn composed_status_keeps_one_read_budget_measured_counts_and_releases_the_wal() {
    for (kind, projection_only, earlier_error) in [
        (ouro_arc::KIND_CARES, false, false),
        (ouro_arc::KIND_OBLIGATIONS, false, false),
        (ouro_arc::KIND_OBLIGATIONS, true, false),
        ("runtime_blobs", true, false),
        (ouro_arc::KIND_HABITS, true, false),
        (ouro_arc::KIND_SCHEDULED_TASKS, true, false),
        (ouro_arc::KIND_SCHEDULED_TASKS, true, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = synthetic_bundle(dir.path());
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        daemon.migrate_arc().unwrap();
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        store
            .put_record(ouro_arc::KIND_OBLIGATIONS, "synthetic-extra", &json!({}))
            .unwrap();
        if kind == "runtime_blobs" {
            store
                .put_session_history_blob_cas("synthetic-history", "[]", 0)
                .unwrap()
                .unwrap();
        }
        if kind == ouro_arc::KIND_HABITS {
            store
                .put_record(ouro_arc::KIND_HABITS, "synthetic-habit", &json!({}))
                .unwrap();
        }
        if kind == ouro_arc::KIND_SCHEDULED_TASKS {
            store
                .put_record(ouro_arc::KIND_SCHEDULED_TASKS, "synthetic-task", &json!({}))
                .unwrap();
        }
        if earlier_error {
            store
                .put_record(ouro_arc::KIND_HABITS, "synthetic-habit", &json!({}))
                .unwrap();
        }
        store
            .put_record(ouro_arc::KIND_CARES, "synthetic", &json!({}))
            .unwrap();
        drop(store);
        let writer = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
        writer.busy_timeout(Duration::ZERO).unwrap();
        if earlier_error {
            hide_record_body(&writer, ouro_arc::KIND_HABITS);
        }
        writer
            .execute_batch(&format!(
                "PRAGMA wal_autocheckpoint=0; ALTER TABLE {kind} RENAME TO synthetic_slow_status;"
            ))
            .unwrap();
        let sql = if projection_only {
            let columns = writer.prepare("PRAGMA table_info(synthetic_slow_status)").unwrap()
                .query_map([], |row| row.get::<_, String>(1)).unwrap()
                .map(|column| {
                    let column = column.unwrap();
                    if column == "body" {
                        "(WITH RECURSIVE slow(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM slow WHERE n<100000000)
                          SELECT original.body FROM slow WHERE n=100000000) AS body".into()
                    } else {
                        format!("original.\"{}\"", column.replace('\"', "\"\""))
                    }
                }).collect::<Vec<_>>().join(", ");
            format!("CREATE VIEW {kind} AS SELECT {columns} FROM synthetic_slow_status original")
        } else {
            format!(
                "CREATE VIEW {kind} AS
             WITH RECURSIVE slow(n) AS (
               SELECT 1 UNION ALL SELECT n+1 FROM slow WHERE n<100000000
             ) SELECT original.* FROM synthetic_slow_status original, slow WHERE n=100000000;"
            )
        };
        writer.execute_batch(&sql).unwrap();
        let mut server = ControlServer::start(
            Arc::clone(&daemon),
            Arc::new(SyntheticModel),
            None,
            ControlConfig {
                bind_addr: "127.0.0.1:0".into(),
                write_descriptor: false,
                ..ControlConfig::default()
            },
        )
        .unwrap();
        let client = server.client();
        let start = std::time::Instant::now();
        let view = read_with_pinned_wal(&writer, || client.composed_ui("status").unwrap());
        let ouro = &view["structuredContent"]["ouro"];
        let status = &ouro["data"];
        assert_eq!(status["status"], "partial", "{view}");
        assert_ready_or_read_deadline(status);
        let part = if kind == "runtime_blobs" {
            "composed_ui.conversations".to_string()
        } else if kind == ouro_arc::KIND_HABITS || kind == ouro_arc::KIND_SCHEDULED_TASKS {
            "composed_ui.doctor".to_string()
        } else if projection_only {
            "composed_ui.obligations".to_string()
        } else {
            format!("records.{kind}")
        };
        assert!(
            status["state"]["unread"]
                .as_array()
                .unwrap()
                .contains(&json!(part)),
            "{view}"
        );
        if kind == ouro_arc::KIND_CARES {
            assert_eq!(
                status["state"]["records"][ouro_arc::KIND_OBLIGATIONS],
                2,
                "{view}"
            );
            assert_eq!(
                status["state"]["records"][ouro_arc::KIND_OBLIGATIONS_INNER],
                1,
                "{view}"
            );
        }
        if projection_only {
            assert_eq!(
                status["state"]["records"][ouro_arc::KIND_OBLIGATIONS],
                2,
                "{view}"
            );
            assert_eq!(
                status["state"]["records"][ouro_arc::KIND_CARES],
                1,
                "{view}"
            );
        } else {
            assert!(status["state"]["records"][kind].is_null(), "{view}");
        }
        assert_eq!(view["text"], status["message"]);
        let problems = validate_composed_tree(&ouro["tree"], &view["catalog"]);
        assert!(problems.is_empty(), "{problems:?}");
        let busy: i64 = writer
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            busy, 0,
            "composed status released its reader while the server stayed alive"
        );
        assert_eq!(client.health().unwrap()["ok"], true);
        if projection_only {
            let action =
                read_with_pinned_wal(&writer, || client.action("get_status", &json!({})).unwrap());
            assert_eq!(action["ok"], false, "{action}");
            assert_eq!(action["data"]["status"], "partial", "{action}");
            assert_eq!(action["outcome"]["state"], "uncertain", "{action}");
            assert_eq!(
                action["outcome"]["postcondition"]["holds"], false,
                "{action}"
            );
            assert_eq!(
                action["data"], action["structuredContent"]["ouro"]["data"],
                "{action}"
            );
            assert!(
                action["data"]["state"]["unread"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(part)),
                "{action}"
            );
            let mcp = build_mcp_server(DaemonMcpDriver::new(
                Arc::clone(&daemon),
                Arc::new(SyntheticModel),
                LaneName::Outward,
                Trust::Own,
            ));
            let conn = ouro_mcp::Connection::new();
            mcp.handle(&conn, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"synthetic-status","version":"1"}
            }}));
            let reply = read_with_pinned_wal(&writer, || {
                mcp.handle(&conn, json!({
                "jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ouro_status","arguments":{}}
            })).unwrap()
            });
            let mut raw = reply["result"]["structuredContent"].clone();
            let composed = raw.as_object_mut().unwrap().remove("ouro").unwrap();
            let text: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(raw["status"], "partial", "{reply}");
            assert_eq!(raw, text, "{reply}");
            assert_eq!(raw, composed["data"], "{reply}");
            assert!(
                raw["state"]["unread"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(part)),
                "{reply}"
            );
            if earlier_error {
                for data in [status, &action["data"], &raw] {
                    let error = data["state"]["read_error"].as_str().unwrap();
                    assert!(error.contains("no such column"), "{data}");
                    assert!(error.contains("the status read deadline expired"), "{data}");
                    assert_eq!(data["state"]["records"][ouro_arc::KIND_HABITS], 1, "{data}");
                    assert_eq!(
                        data["state"]["records"][ouro_arc::KIND_SCHEDULED_TASKS],
                        1,
                        "{data}"
                    );
                }
            }
            assert_eq!(client.health().unwrap()["ok"], true);
        }
        eprintln!(
            "synthetic composed status: kind={kind}; projection_only={projection_only}; elapsed={:?}; WAL1->0; partial tree/raw agreement; server still answering",
            start.elapsed()
        );
        server.shutdown();
    }
}

#[test]
fn control_api_enforces_auth_serves_all_routes_composed_ui_and_live_websocket() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let ran = Arc::new(AtomicUsize::new(0));
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_extra_tools(Arc::new(ApprovalTool(Arc::clone(&ran)))),
    );
    daemon.migrate_arc().unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
    let sense_host = build_sense_host(
        Arc::clone(&daemon),
        Arc::clone(&model),
        LaneName::Outward,
        vec![SenseBinding::new(
            "teams",
            "sense-tok",
            vec![TransportBinding {
                transport: "teams".into(),
                trust_ceiling: Trust::Friend,
            }],
            true,
        )],
    )
    .unwrap();

    // Refuses non-loopback bind.
    assert!(
        ControlServer::start(
            Arc::clone(&daemon),
            Arc::clone(&model),
            None,
            ControlConfig {
                bind_addr: "0.0.0.0:0".into(),
                write_descriptor: false,
                ..ControlConfig::default()
            }
        )
        .is_err()
    );

    let mut server = ControlServer::start(
        Arc::clone(&daemon),
        Arc::clone(&model),
        Some(sense_host),
        ControlConfig {
            bind_addr: "127.0.0.1:0".into(),
            bearer_token: None,
            write_descriptor: true,
            default_lane: LaneName::Outward,
            sense_socket: None,
            sense_socket_id: None,
        },
    )
    .unwrap();

    // Runtime descriptor written and matches live server.
    let desc = read_descriptor(&root).unwrap();
    assert_eq!(desc.addr, server.local_addr().to_string());
    assert_eq!(desc.token, server.bearer_token());

    // Unauthenticated and wrong-token requests get 401.
    let bad_client = ouro_daemon::ControlClient::new(server.base_url(), "wrong-token");
    assert_eq!(bad_client.get("/v1/health").unwrap().0, 401);
    assert_eq!(bad_client.get("/v1/status").unwrap().0, 401);
    let no_auth_resp = ureq::get(&format!("{}/v1/health", server.base_url())).call();
    assert!(matches!(no_auth_resp, Err(ureq::Error::Status(401, _))));

    // Non-loopback Origin and userinfo/IPv6 spoofing Origins are blocked with 403.
    for bad_origin_val in [
        "https://evil.example",
        "http://127.0.0.1:80@evil.example",
        "http://localhost:80@evil.example",
        "http://[::1]@evil.example",
        "http://[::1]evil.example",
    ] {
        let bad_origin = ureq::get(&format!("{}/v1/health", server.base_url()))
            .set(
                "Authorization",
                &format!("Bearer {}", server.bearer_token()),
            )
            .set("Origin", bad_origin_val)
            .call();
        assert!(
            matches!(bad_origin, Err(ureq::Error::Status(403, _))),
            "expected 403 for Origin `{bad_origin_val}`"
        );
    }

    // Query-string bearer token on WS /v1/events is rejected (no token leakage in URLs).
    {
        let mut ws_q = TcpStream::connect(server.local_addr()).unwrap();
        ws_q.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let req_q = format!(
            "GET /v1/events?token={} HTTP/1.1\r\n\
             Host: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            server.bearer_token(),
            server.local_addr()
        );
        ws_q.write_all(req_q.as_bytes()).unwrap();
        let mut q_reader = BufReader::new(ws_q);
        let mut q_status = String::new();
        q_reader.read_line(&mut q_status).unwrap();
        assert!(
            q_status.contains("401 Unauthorized"),
            "WS query token must be rejected: {q_status}"
        );
    }

    let client = server.client();

    // Connect a real RFC 6455 WebSocket client to WS /v1/events with Authorization: Bearer header.
    let mut ws = TcpStream::connect(server.local_addr()).unwrap();
    ws.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let ws_req = format!(
        "GET /v1/events HTTP/1.1\r\n\
         Host: {}\r\n\
         Authorization: Bearer {}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
        server.local_addr(),
        server.bearer_token()
    );
    ws.write_all(ws_req.as_bytes()).unwrap();
    let mut ws_reader = BufReader::new(ws.try_clone().unwrap());
    let mut status_line = String::new();
    ws_reader.read_line(&mut status_line).unwrap();
    assert!(
        status_line.contains("101 Switching Protocols"),
        "{status_line}"
    );
    let mut accept_header = None;
    loop {
        let mut line = String::new();
        ws_reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some(val) = line.strip_prefix("Sec-WebSocket-Accept:") {
            accept_header = Some(val.trim().to_string());
        }
    }
    assert_eq!(
        accept_header.as_deref(),
        Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        "RFC 6455 test vector Sec-WebSocket-Accept"
    );
    let (op, hello_raw) = read_ws_text_frame(&mut ws_reader);
    assert_eq!(op, 0x1);
    let hello: Value = serde_json::from_str(&hello_raw).unwrap();
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["data"]["agent"], "companion");

    // GET /v1/health & /v1/status & /v1/obligations & /v1/senses
    assert_eq!(client.health().unwrap()["ok"], true);
    let status = client.status().unwrap();
    assert_eq!(status["agent"], "companion");
    assert_ready_or_read_deadline(&status);

    let obligations = client.obligations().unwrap();
    assert_eq!(obligations["total"], 2);
    assert_eq!(obligations["outward"].as_array().unwrap().len(), 1);
    assert_eq!(obligations["inner"].as_array().unwrap().len(), 1);

    // What the agent cares about is its own page, read fresh each time.
    let cares = || client.obligations().unwrap()["cares_page"].clone();
    assert_eq!(cares(), json!({"text": ""}), "no page yet");
    write_file(
        &root,
        "cares.md",
        "---\nown_beat_every: 2\n---\n\n# Bikes\n\n- The blue one's brakes\n",
    );
    assert_eq!(
        cares(),
        json!({"text": "# Bikes\n\n- The blue one's brakes"})
    );
    write_file(&root, "cares.md", "The garden\n---\nand the bees\n");
    assert_eq!(cares(), json!({"text": "The garden\n---\nand the bees"}));
    std::fs::write(root.join("cares.md"), [0xff, 0xfe]).unwrap();
    assert!(cares()["text"].is_null() && cares()["error"].is_string());

    let senses = client.senses().unwrap();
    assert_eq!(senses["paused"], false);

    // POST /v1/conversations/:id/messages -> GET /v1/conversations & GET /v1/conversations/:id
    let reply = client
        .post_message("conv-1", &json!({"message": "hello companion"}))
        .unwrap();
    assert_eq!(reply["status"], "completed");
    assert_eq!(reply["text"], "synthetic reply: hello companion");

    // Verify WS received turn_started & turn_completed frames!
    let (_, ev1) = read_ws_text_frame(&mut ws_reader);
    let (_, ev2) = read_ws_text_frame(&mut ws_reader);
    let types = [
        serde_json::from_str::<Value>(&ev1).unwrap()["type"]
            .as_str()
            .unwrap()
            .to_string(),
        serde_json::from_str::<Value>(&ev2).unwrap()["type"]
            .as_str()
            .unwrap()
            .to_string(),
    ];
    assert_eq!(types, ["turn_started", "turn_completed"]);

    let convs = client.conversations().unwrap();
    assert_eq!(convs["conversations"].as_array().unwrap().len(), 1);
    let conv_detail = client.conversation("conv-1").unwrap();
    assert_eq!(conv_detail["message_count"], 2);

    // Consequential tool -> GET /v1/approvals -> POST /v1/approvals/:id/decide
    let pending = client
        .post_message(
            "conv-appr",
            &json!({"message": r#"/tool send_wire {"amount":42}"#}),
        )
        .unwrap();
    assert_eq!(pending["status"], "awaiting_approval");
    let _ = read_ws_text_frame(&mut ws_reader); // turn_started
    let (_, ev_appr) = read_ws_text_frame(&mut ws_reader);
    assert_eq!(
        serde_json::from_str::<Value>(&ev_appr).unwrap()["type"],
        "approval_required"
    );

    let approvals = client.approvals().unwrap();
    let list = approvals["approvals"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    let cp_id = list[0]["checkpoint_id"].as_str().unwrap();
    let digest = list[0]["digest"].as_str().unwrap();

    // Tampered digest is rejected with 409 and tool does not run.
    let (bad_code, _) = client
        .post(
            &format!("/v1/approvals/{cp_id}/decide"),
            &json!({"digest": "0".repeat(64), "approved": true, "trust": "family"}),
        )
        .unwrap();
    assert_eq!(bad_code, 409);
    assert_eq!(ran.load(Ordering::SeqCst), 0);

    // Valid digest approves and completes the turn!
    let decided = client
        .decide_approval(
            cp_id,
            &json!({"digest": digest, "approved": true, "trust": "family"}),
        )
        .unwrap();
    assert_eq!(decided["status"], "completed");
    assert_eq!(decided["call_ran"], true);
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    let (_, ev_decided) = read_ws_text_frame(&mut ws_reader);
    assert_eq!(
        serde_json::from_str::<Value>(&ev_decided).unwrap()["type"],
        "approval_decided"
    );

    // POST /v1/actions/pause & resume (non-LLM switch!)
    let paused = client.action("pause", &json!({})).unwrap();
    assert_eq!(paused["outcome"]["ax"], "outcome/1");
    assert_eq!(paused["outcome"]["state"], "done");
    assert_eq!(client.senses().unwrap()["paused"], true);
    let resumed = client.action("resume", &json!({})).unwrap();
    assert_eq!(resumed["outcome"]["state"], "done");
    assert_eq!(client.senses().unwrap()["paused"], false);

    // GET /v1/composed-ui/:view for ALL canonical views + overview alias -> all validate!
    for view in CANONICAL_VIEWS.iter().copied().chain(["overview"]) {
        let resp = client.composed_ui(view).unwrap();
        let ouro = &resp["structuredContent"]["ouro"];
        assert_eq!(ouro["version"], "1", "{view}");
        assert!(
            resp["resourceUri"]
                .as_str()
                .unwrap()
                .starts_with("ui://ouro/")
        );
        let problems = validate_composed_tree(&ouro["tree"], &resp["catalog"]);
        assert!(problems.is_empty(), "view `{view}` invalid: {problems:?}");
    }
    assert_eq!(client.get("/v1/composed-ui/bogus").unwrap().0, 404);

    // WebSocket Ping -> Pong and clean Close!
    send_masked_ws_frame(&mut ws, 0x9, b"hi");
    // Drain action events until we see the Pong frame.
    let mut got_pong = false;
    for _ in 0..10 {
        let (opcode, body) = read_ws_text_frame(&mut ws_reader);
        if opcode == 0xA && body == "hi" {
            got_pong = true;
            break;
        }
    }
    assert!(got_pong, "expected WebSocket Pong response");
    send_masked_ws_frame(&mut ws, 0x8, &[]);

    // Clean shutdown flushes snapshots and removes daemon.json descriptor.
    server.shutdown();
    assert!(read_descriptor(&root).is_none());
    assert!(root.join("arc/SUMMARY.md").exists());
}

#[test]
fn credential_chain_resolves_all_tiers_and_redacts_secrets() {
    let redactor = Arc::new(SecretRedactor::new());
    let vault = Arc::new(MemoryVaultBackend::new());
    let keychain = Arc::new(MemoryKeychain::new());
    let creds = CredentialManager::new("test-agent", Arc::clone(&redactor))
        .with_vault(Arc::clone(&vault) as Arc<dyn ouro_daemon::VaultSecretBackend>)
        .with_keychain(Arc::clone(&keychain) as Arc<dyn ouro_daemon::KeychainBackend>);

    // 1. Headless env fallback when explicitly enabled.
    let mut env = HashMap::new();
    env.insert(
        "ANTHROPIC_API_KEY".into(),
        "sk-ant-headless-secret-12345".into(),
    );
    let res = creds
        .resolve(
            "anthropic",
            &CredentialLookup {
                inline: None,
                allow_env_fallback: true,
                env_override: Some(env),
            },
        )
        .unwrap();
    assert_eq!(res.source, CredentialSource::Env);
    assert!(
        !redactor
            .redact("leaked sk-ant-headless-secret-12345")
            .contains("headless-secret")
    );

    // 2. Cached in memory on subsequent lookup (no vault/env hit needed).
    let cached = creds
        .resolve("anthropic", &CredentialLookup::default())
        .unwrap();
    assert_eq!(cached.source, CredentialSource::Memory);

    // 3. Store into vault and reload after cache clear.
    let stored_in = creds.store("openai", "custom-vault-secret-999").unwrap();
    assert_eq!(stored_in, CredentialSource::Vault);
    creds.forget("openai");
    let from_vault = creds
        .resolve("openai", &CredentialLookup::default())
        .unwrap();
    assert_eq!(from_vault.source, CredentialSource::Vault);
    assert!(
        !redactor
            .redact("custom-vault-secret-999")
            .contains("custom-vault-secret-999")
    );

    // 4. Keychain fallback when no vault backend is attached.
    let kc_only = CredentialManager::new("test-agent", Arc::clone(&redactor))
        .with_keychain(Arc::clone(&keychain) as Arc<dyn ouro_daemon::KeychainBackend>);
    assert_eq!(
        kc_only
            .store("github-copilot", "gho_keychain_secret_abc")
            .unwrap(),
        CredentialSource::Keychain
    );
    kc_only.forget("github-copilot");
    let from_kc = kc_only
        .resolve("github-copilot", &CredentialLookup::default())
        .unwrap();
    assert_eq!(from_kc.source, CredentialSource::Keychain);
    assert!(kc_only.status("github-copilot", false).configured);
    kc_only.delete("github-copilot").unwrap();
    assert!(!kc_only.status("github-copilot", false).configured);
}

#[test]
fn sense_runner_runs_unified_turn_without_double_journaling_and_mcp_driver_searches_real_memory() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    daemon.migrate_arc().unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);

    // Parse single-lane providerFallback cleanly (inner has none, never crosses lanes).
    assert_eq!(
        parse_lane_fallbacks(&daemon.bundle().agent, LaneName::Outward).len(),
        1
    );
    assert!(parse_lane_fallbacks(&daemon.bundle().agent, LaneName::Inner).is_empty());

    // Sense runner calls run_turn_unjournaled so sense-host owns journaling exclusively.
    let runner = ouro_daemon::DaemonTurnRunner::new(
        Arc::clone(&daemon),
        Arc::clone(&model),
        LaneName::Outward,
    );
    let reply = runner.run(
        &SenseTurnRequest {
            session_id: "teams:thread-1".into(),
            text: "ping from sense".into(),
            sender: BoundSender {
                transport: "teams".into(),
                external_id: "user-1".into(),
                friend_id: Some("f-1".into()),
                display_name: Some("Ada".into()),
                friend_trust: Trust::Friend,
                ceiling: Trust::Friend,
                effective: Trust::Friend,
            },
            attempt: 1,
            cancel: ouro_core::CancelToken::new(),
            media: Vec::new(),
            group: None,
            reply_to: None,
            clean_context: false,
            answers: Vec::new(),
            askers: Vec::new(),
            inbound_key: None,
        },
        &mut |_| {},
    );
    assert_eq!(
        reply,
        TurnReply::Text("synthetic reply: ping from sense".into())
    );

    // MCP bridge driver exposes real search, real sub-agent delegation, and Composed UI views.
    let driver = DaemonMcpDriver::new(
        Arc::clone(&daemon),
        Arc::clone(&model),
        LaneName::Outward,
        Trust::Friend,
    );
    let server = build_mcp_server(driver);
    let conn = ouro_mcp::Connection::new();
    let _ = server.handle(
        &conn,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}
        }}),
    );
    let search_resp = server
        .handle(
            &conn,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "ouro_search", "arguments": {"query": "Consolidate"}
            }}),
        )
        .unwrap();
    let matches = search_resp["result"]["structuredContent"]["matches"]
        .as_array()
        .unwrap();
    assert_eq!(matches.len(), 1);

    let status_resp = server
        .handle(
            &conn,
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "ouro_status", "arguments": {}
            }}),
        )
        .unwrap();
    assert_eq!(
        status_resp["result"]["structuredContent"]["ouro"]["version"],
        "1"
    );
}

#[test]
fn companion_wire_contract_actions_and_responses_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let ran = Arc::new(AtomicUsize::new(0));
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_extra_tools(Arc::new(ApprovalTool(Arc::clone(&ran)))),
    );
    daemon.migrate_arc().unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
    let mut server = ControlServer::start(
        Arc::clone(&daemon),
        Arc::clone(&model),
        None,
        ControlConfig {
            bind_addr: "127.0.0.1:0".into(),
            bearer_token: None,
            write_descriptor: false,
            default_lane: LaneName::Outward,
            sense_socket: None,
            sense_socket_id: None,
        },
    )
    .unwrap();
    let client = server.client();

    // Companion reads health.status & status.status.
    assert_eq!(client.health().unwrap()["status"], "ok");
    assert_ready_or_read_deadline(&client.status().unwrap());

    // Companion posts {"text": ...} to /v1/conversations/:id/messages and decodes id/role/text.
    let msg = client
        .post_message("chat/one", &json!({"text": "hello from companion"}))
        .unwrap();
    assert!(msg["id"].is_string());
    assert_eq!(msg["role"], "assistant");
    assert!(
        msg["text"]
            .as_str()
            .unwrap()
            .contains("hello from companion")
    );

    // Companion decodes conversations, obligations, senses, approvals envelopes with expected fields.
    let convs = client.conversations().unwrap();
    let c0 = &convs["conversations"][0];
    assert!(c0["title"].is_string() && c0["unread"].is_boolean());

    let obls = client.obligations().unwrap();
    assert!(obls["outward"][0]["title"].is_string());

    // Made up: it opens nothing. The companion a person reads gets the working link; what an agent
    // reads of its promises hides the key and says how to read it.
    let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    let secret = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    let mut owed = store.list("obligations").unwrap().remove(0);
    owed.body["title"] = json!(format!("Update {link}"));
    owed.body["steps"] = json!([{"step": format!("read {link}"), "done": null}]);
    owed.body["note"] = json!(format!("it is at {link}, key {secret}"));
    store
        .cas_update("obligations", &owed.id, owed.generation, &owed.body)
        .unwrap();
    let whole = client.obligations().unwrap();
    assert!(!whole.to_string().contains(&secret), "{whole}");
    assert_eq!(whole["outward"][0]["title"], format!("Update {link}"));
    let acted = client.action("inspect_obligations", &json!({})).unwrap();
    for shown in [&acted["data"], &daemon.obligations_snapshot().unwrap()] {
        let text = shown.to_string();
        assert!(!text.contains("q7Zt0VbX3nLr"), "{text}");
        assert_eq!(text.matches("/s/[REDACTED:link-key]").count(), 4, "{text}");
        let how = shown["hidden"].as_str().unwrap();
        assert!(how.contains("ouro-v2 obligations --show"), "{how}");
        assert_eq!(shown["outward"][0]["id"], owed.id.as_str());
    }
    assert!(!acted.to_string().contains("q7Zt0VbX3nLr"), "{acted}");

    let senses = client.senses().unwrap();
    assert!(senses["senses"][0]["name"].is_string() && senses["senses"][0]["paused"].is_boolean());

    // Companion invokes all 6 canonical ouro-v2.actions.mts snake_case actions!
    let status = client.action("get_status", &json!({})).unwrap();
    assert_eq!(status["status"], status["data"]["status"], "{status}");
    assert_ready_or_read_deadline(&status["data"]);
    assert_eq!(
        client.action("inspect_obligations", &json!({})).unwrap()["count"],
        2
    );
    assert_eq!(
        client
            .action(
                "set_sense_paused",
                &json!({"senseId": "teams", "paused": true})
            )
            .unwrap()["paused"],
        true
    );
    let updated_senses = client.senses().unwrap();
    assert!(
        updated_senses["senses"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "teams" && s["paused"] == true)
    );
    let sent = client
        .action(
            "send_message",
            &json!({"conversationId": "chat-2", "text": r#"/tool send_wire {"amount":99}"#}),
        )
        .unwrap();
    assert!(sent["messageId"].is_string());

    // Companion decides approval via {"decision": "approve", "digest": ...} (no trust field needed).
    let approvals = client.approvals().unwrap();
    let a0 = &approvals["approvals"][0];
    let id = a0["id"].as_str().unwrap();
    let digest = a0["digest"].as_str().unwrap();
    assert!(a0["title"].is_string());
    let decided = client
        .decide_approval(id, &json!({"decision": "approve", "digest": digest}))
        .unwrap();
    assert_eq!(decided["status"], "completed");
    assert_eq!(ran.load(Ordering::SeqCst), 1);

    // migrate_bundle rejects blank destination and succeeds on non-empty destination.
    let (bad_code, _) = client
        .post("/v1/actions/migrate_bundle", &json!({"destination": "  "}))
        .unwrap();
    assert_eq!(bad_code, 400);
    let migrated = client
        .action("migrate_bundle", &json!({"destination": "/tmp/dest"}))
        .unwrap();
    assert!(migrated["result"].is_string());

    server.shutdown();
}

#[test]
fn v1_bundle_with_legacy_plain_markdown_skills_boots_cleanly_and_passes_doctor() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    write_file(
        &root,
        "skills/research-notes/SKILL.md",
        "# Research Notes\nPlain v1 markdown skill without YAML frontmatter.\n",
    );
    write_file(
        &root,
        "skills/release-checklist.md",
        "# Release Checklist\nFlat v1 skill.\n",
    );
    let daemon = Daemon::open(&root).unwrap();
    assert_eq!(daemon.status().unwrap()["ready"], true);
    let doctor = daemon.doctor();
    assert_eq!(doctor["ok"], true, "{doctor}");
    let inspect = daemon.inspect();
    let skills = inspect["skills"].as_array().unwrap();
    assert!(skills.iter().any(|s| s == "skill-management"));
    assert!(skills.iter().any(|s| s == "research-notes"));
}

#[test]
fn auto_minted_sense_tokens_and_explicit_token_sha256_are_honored() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("tok-agent.ouro");
    let explicit_sha = ouro_sense_host::config::token_digest("explicit-secret-token");
    write_file(&root, ".gitignore", "state/\n");
    write_file(
        &root,
        "agent.json",
        &json!({
            "name": "tok-agent",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {
                "teams": {"enabled": true},
                "a2a": {"enabled": true, "token_sha256": explicit_sha},
                "mail": {"enabled": false}
            }
        })
        .to_string(),
    );
    write_file(&root, "psyche/SOUL.md", "Keep tokens safe.");
    let daemon = Daemon::open(&root).unwrap();

    let cfg1 = ouro_daemon::host_config_from_daemon(&daemon, vec![]);
    let teams_binding = cfg1.binding("teams").expect("teams auto-minted");
    let token_path = ouro_daemon::sense_token_path(&root, "teams").unwrap();
    assert!(token_path.is_file());
    let token_text = std::fs::read_to_string(&token_path).unwrap();
    let token_trimmed = token_text.trim();
    assert_eq!(token_trimmed.len(), 64, "32-byte random hex token");
    assert_eq!(
        teams_binding.token_sha256,
        ouro_sense_host::config::token_digest(token_trimmed)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
        let dir_mode = std::fs::metadata(token_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    // Subsequent calls reuse the same auto-minted token instead of rotating it.
    let cfg2 = ouro_daemon::host_config_from_daemon(&daemon, vec![]);
    assert_eq!(
        cfg2.binding("teams").unwrap().token_sha256,
        teams_binding.token_sha256
    );

    // Explicit token_sha256 is honored without creating a token file.
    assert_eq!(cfg1.binding("a2a").unwrap().token_sha256, explicit_sha);
    assert!(
        !ouro_daemon::sense_token_path(&root, "a2a")
            .unwrap()
            .exists()
    );

    // Disabled senses are not bound.
    assert!(cfg1.binding("mail").is_none());
}

#[test]
fn the_voice_sense_is_bound_to_the_transport_its_calls_arrive_on() {
    use ouro_core::Trust;
    use ouro_sense_host::friends::BundleFriends;
    use ouro_sense_host::identity::bind;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("caller.ouro");
    write_file(&root, ".gitignore", "state/\n");
    write_file(
        &root,
        "agent.json",
        &json!({
            "name": "caller",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"voice": {"enabled": true}}
        })
        .to_string(),
    );
    write_file(&root, "psyche/SOUL.md", "Pick up the phone.");
    let daemon = Daemon::open(&root).unwrap();
    let cfg = ouro_daemon::host_config_from_daemon(&daemon, vec![]);
    let voice = cfg.binding("voice").unwrap();
    let friends = BundleFriends::new(&root);
    // sense-voice reports every call as `voice_pstn`; caller ID never rises past Acquaintance.
    let caller = bind(voice, &friends, "voice_pstn", "+15550142").unwrap();
    assert_eq!(caller.ceiling, Trust::Acquaintance);
    assert!(bind(voice, &friends, "voice", "+15550142").is_err());
}

#[test]
fn a_listed_a2a_peer_runs_at_its_friend_trust_unless_the_bundle_caps_it() {
    use ouro_core::Trust;
    use ouro_sense_host::friends::BundleFriends;
    use ouro_sense_host::identity::{bind, cap_unlisted_peer};

    let peer = "did:key:z6MkFamilyPeer";
    let trust_for = |a2a: Value, meta: Value| {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("peer.ouro");
        write_file(&root, ".gitignore", "state/\n");
        write_file(
            &root,
            "agent.json",
            &json!({
                "name": "peer",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
                "senses": {"a2a": a2a}
            })
            .to_string(),
        );
        write_file(&root, "psyche/SOUL.md", "Know your peers.");
        write_file(
            &root,
            "friends/butler.json",
            &json!({"id": "butler", "name": "Butler", "trustLevel": "family",
                "externalIds": [{"provider": "a2a-agent", "externalId": peer}]})
            .to_string(),
        );
        let daemon = Daemon::open(&root).unwrap();
        let cfg = ouro_daemon::host_config_from_daemon(&daemon, vec![]);
        let friends = BundleFriends::new(&root);
        let mut sender = bind(cfg.binding("a2a").unwrap(), &friends, "a2a", peer).unwrap();
        cap_unlisted_peer("a2a", &mut sender, &meta);
        sender.effective
    };
    let listed = json!({"peer": true});
    let default = json!({"enabled": true});
    let capped_at = |max: &str| json!({"enabled": true, "maxPeerTrust": max});

    assert_eq!(trust_for(default.clone(), listed.clone()), Trust::Family);
    assert_eq!(
        trust_for(capped_at("family"), listed.clone()),
        Trust::Family
    );
    assert_eq!(
        trust_for(capped_at("friend"), listed.clone()),
        Trust::Friend,
        "maxPeerTrust still caps a listed peer"
    );
    assert_eq!(
        trust_for(capped_at("freind"), listed),
        Trust::Friend,
        "an unreadable maxPeerTrust never raises a peer"
    );
    for a2a in [default, capped_at("family")] {
        assert_eq!(
            trust_for(a2a, json!({})),
            Trust::Friend,
            "a signer missing from the peers file stays at Friend"
        );
    }
}

#[test]
fn an_image_a_sense_staged_in_its_state_folder_reaches_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("shots.ouro");
    write_file(&root, ".gitignore", "state/\n");
    write_file(
        &root,
        "agent.json",
        &json!({
            "name": "shots",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"imessage": {"enabled": true}}
        })
        .to_string(),
    );
    write_file(&root, "psyche/SOUL.md", "See what is sent.");
    let daemon = Daemon::open(&root).unwrap();
    let media_dir = root.join("state").join("media");
    let _ = std::fs::remove_dir_all(&media_dir);

    let cfg = ouro_daemon::host_config_from_daemon(&daemon, vec![]);
    assert!(media_dir.is_dir(), "the media root is created up front");
    std::fs::remove_dir_all(&media_dir).unwrap();
    let staging = root.join("state").join("senses").join("imessage-staging");
    std::fs::create_dir_all(&staging).unwrap();
    let shot = staging.join("shot.jpg");
    std::fs::write(&shot, [0xFF, 0xD8, 0xFF, 0xE0, 0, 0]).unwrap();
    let staged = ouro_sense_host::media::validate(
        &cfg.media,
        "imessage",
        &ouro_sense_sdk::AttachmentRef {
            handle: "attachment:imessage:shot-1".into(),
            mime: "image/jpeg".into(),
            bytes: 6,
            name: Some("shot.jpg".into()),
            path: Some(shot.to_string_lossy().into_owned()),
        },
    )
    .expect("a screenshot staged by the iMessage sense is accepted");
    assert!(staged.vlm_safe);
}

/// How a sense reaches the daemon's sense socket on this OS: a Unix socket, or on Windows the
/// SDK's pipe connector given the socket file's path.
#[cfg(unix)]
fn sense_socket_connector(path: &Path) -> impl ouro_sense_sdk::transport::Connector + use<> {
    ouro_sense_sdk::transport::unix_connector(path.to_path_buf())
}

#[cfg(windows)]
fn sense_socket_connector(path: &Path) -> impl ouro_sense_sdk::transport::Connector + use<> {
    ouro_sense_sdk::transport::pipe_connector(path.to_string_lossy().into_owned())
}

/// Leaves a socket file at `path` with nothing listening, as a crashed daemon does.
#[cfg(unix)]
fn leave_stale_socket(path: &Path) {
    drop(std::os::unix::net::UnixListener::bind(path).unwrap());
    // A process another test is just starting holds a copy of the listener until it runs its own
    // program, and the socket answers until then.
    crate::patience::until("the dropped listener stopped answering", || {
        std::os::unix::net::UnixStream::connect(path).is_err()
    });
}

#[cfg(windows)]
fn leave_stale_socket(path: &Path) {
    drop(uds_windows::UnixListener::bind(path).unwrap());
}

#[cfg(any(unix, windows))]
#[test]
fn sense_socket_proactive_send_message_tool_and_control_api_work_end_to_end() {
    use ouro_sense_sdk::telemetry::NullSink;
    use ouro_sense_sdk::{
        Capabilities, ClientConfig, DeliveryReceipt, OutboundParams, RpcError, SenseClient,
        SenseHandler,
    };
    use std::sync::Mutex;

    struct CaptureHandler {
        received: Mutex<Vec<OutboundParams>>,
    }

    impl SenseHandler for CaptureHandler {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            let mut guard = self
                .received
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.push(p);
            let idx = guard.len();
            Ok(DeliveryReceipt {
                external_message_id: format!("ext-msg-{idx}"),
                delivered_at: 1000,
                other_message_ids: vec![],
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    daemon.migrate_arc().unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);

    let host = Arc::new(
        build_sense_host(
            Arc::clone(&daemon),
            Arc::clone(&model),
            LaneName::Outward,
            vec![],
        )
        .unwrap(),
    );
    let sock_path = ouro_daemon::default_sense_socket_path(&root);

    // Refuses to overwrite a non-socket file at the socket path, and leaves it as it was.
    std::fs::create_dir_all(sock_path.parent().unwrap()).unwrap();
    std::fs::write(&sock_path, "not a socket").unwrap();
    assert!(ouro_daemon::SenseSocketServer::bind(&sock_path, Arc::clone(&host)).is_err());
    assert_eq!(std::fs::read_to_string(&sock_path).unwrap(), "not a socket");
    std::fs::remove_file(&sock_path).unwrap();

    // A socket file nothing answers on. Unix takes it over. Windows can't show it is a socket
    // without its reparse tag, so it refuses it and leaves it for the owner to remove.
    leave_stale_socket(&sock_path);
    assert!(std::fs::symlink_metadata(&sock_path).is_ok());
    #[cfg(windows)]
    {
        assert!(ouro_daemon::SenseSocketServer::bind(&sock_path, Arc::clone(&host)).is_err());
        assert!(std::fs::symlink_metadata(&sock_path).is_ok());
        std::fs::remove_file(&sock_path).unwrap();
    }

    let mut sock_server =
        ouro_daemon::SenseSocketServer::bind(&sock_path, Arc::clone(&host)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let mut server = ControlServer::start(
        Arc::clone(&daemon),
        Arc::clone(&model),
        Some((*host).clone()),
        ControlConfig {
            bind_addr: "127.0.0.1:0".into(),
            bearer_token: None,
            write_descriptor: true,
            default_lane: LaneName::Outward,
            sense_socket: Some(sock_path.to_string_lossy().into_owned()),
            sense_socket_id: sock_server.socket_id(),
        },
    )
    .unwrap();

    // daemon.json and GET /v1/status both advertise sense_socket.
    let desc = read_descriptor(&root).unwrap();
    assert_eq!(
        desc.sense_socket.as_deref(),
        Some(sock_path.to_string_lossy().as_ref())
    );
    let client = server.client();
    let st = client.status().unwrap();
    assert_eq!(
        st["sense_socket"].as_str(),
        Some(sock_path.to_string_lossy().as_ref())
    );

    // Connect a real out-of-process-style SenseClient over the Unix socket with auto-minted token.
    let token_path = ouro_daemon::sense_token_path(&root, "teams").unwrap();
    let token = std::fs::read_to_string(&token_path).unwrap();
    let handler = Arc::new(CaptureHandler {
        received: Mutex::new(Vec::new()),
    });
    let sense_client = SenseClient::start(
        ClientConfig::new("teams", token.trim(), Capabilities::default()),
        Arc::new(sense_socket_connector(&sock_path)),
        Arc::clone(&handler) as Arc<dyn SenseHandler>,
        Arc::new(NullSink),
    );
    assert!(sense_client.wait_connected(Duration::from_secs(60)));

    // POST /v1/senses/teams/send delivers proactively and returns structured receipt.
    let api_send = client
        .send_sense_message(
            "teams",
            &json!({
                "conversation_id": "19:conv-live@thread.v2",
                "text": "hello via control api",
                "idempotency_key": "api-k1"
            }),
        )
        .unwrap();
    assert_eq!(api_send["delivered"], true);
    assert_eq!(api_send["sense"], "teams");
    assert_eq!(api_send["conversation_id"], "19:conv-live@thread.v2");
    assert_eq!(api_send["message_id"], "ext-msg-1");

    // Built-in `send_message` tool works for Friend and Family trust and returns JSON receipt.
    let mut friend_req = TurnRequest::new(
        "proactive-s1",
        r#"/tool send_message {"sense":"teams","conversation_id":"19:conv-live@thread.v2","text":"hello from tool"}"#,
    );
    friend_req.trust = Trust::Friend;
    let tool_turn = daemon
        .run_turn_arc(&friend_req, Arc::clone(&model))
        .unwrap();
    assert_eq!(tool_turn.status, "completed");
    assert!(
        tool_turn.text.contains(r#""delivered":true"#) && tool_turn.text.contains("ext-msg-2"),
        "{}",
        tool_turn.text
    );

    // Trust-gated: Stranger and Acquaintance are denied by policy.
    for low_trust in [Trust::Stranger, Trust::Acquaintance] {
        let mut denied_req = TurnRequest::new(
            &format!("denied-{low_trust:?}"),
            r#"/tool send_message {"sense":"teams","conversation_id":"19:conv-live@thread.v2","text":"blocked"}"#,
        );
        denied_req.trust = low_trust;
        let turn = daemon
            .run_turn_arc(&denied_req, Arc::clone(&model))
            .unwrap();
        assert!(
            turn.text.contains("Friend trust or higher"),
            "expected trust denial for {low_trust:?}, got: {}",
            turn.text
        );
    }

    // Durable pause switch blocks both POST /v1/senses/:id/send (409) and tool send_message.
    client.action("pause", &json!({})).unwrap();
    let (paused_code, paused_body) = client
        .post(
            "/v1/senses/teams/send",
            &json!({"conversation_id": "19:conv-live@thread.v2", "text": "while paused"}),
        )
        .unwrap();
    assert_eq!(paused_code, 409, "{paused_body}");
    client.action("resume", &json!({})).unwrap();

    // Disconnected sense returns 503 cleanly.
    let (disc_code, _) = client
        .post(
            "/v1/senses/imessage/send",
            &json!({"conversation_id": "iMessage;-;+15550100001", "text": "offline"}),
        )
        .unwrap();
    assert_eq!(disc_code, 503);

    // `doctor --probe` and `--fix`: a sense with no round trip or repair, or one not
    // connected, says nothing.
    assert_eq!(
        client.ask_sense("teams", "probe").unwrap(),
        json!({"ok": true, "says": null, "has_none": true})
    );
    assert_eq!(
        client.ask_sense("teams", "repair").unwrap(),
        json!({"ok": true, "says": null})
    );
    assert_eq!(
        client.ask_sense("imessage", "probe").unwrap(),
        json!({"ok": true, "says": null})
    );

    // POST /v1/actions/delegate runs subagent inside the live daemon.
    let del = client
        .action("delegate", &json!({"task": "check live delegate"}))
        .unwrap();
    assert_eq!(del["data"]["result"]["status"], "completed");

    assert_eq!(handler.received.lock().unwrap().len(), 2);

    sense_client.shutdown();
    server.shutdown();
    sock_server.stop();
    assert!(std::fs::symlink_metadata(&sock_path).is_err());
}

fn spawn_delayed_http_server(
    delay: Duration,
    expected_requests: usize,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let mut workers = Vec::with_capacity(expected_requests);
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            workers.push(std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }
                std::thread::sleep(delay);
                let body = json!({"ok": true, "path": path}).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }));
        }
        for worker in workers {
            let _ = worker.join();
        }
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn control_client_uses_distinct_snappy_read_and_generous_turn_timeouts() {
    use ouro_daemon::ControlClient;

    let defaults = ControlClient::new("http://127.0.0.1:1", "tok");
    assert_eq!(defaults.read_timeout(), ControlClient::DEFAULT_READ_TIMEOUT);
    assert_eq!(defaults.turn_timeout(), ControlClient::DEFAULT_TURN_TIMEOUT);
    assert_eq!(ControlClient::DEFAULT_READ_TIMEOUT, Duration::from_secs(30));
    assert_eq!(
        ControlClient::DEFAULT_TURN_TIMEOUT,
        Duration::from_secs(300)
    );
    assert!(defaults.turn_timeout() > defaults.read_timeout());

    let (base_url, server_handle) = spawn_delayed_http_server(Duration::from_millis(350), 6);
    let client = ControlClient::new(&base_url, "tok")
        .with_read_timeout(Duration::from_millis(120))
        // #5119, 2026-12-29: only the negative read/turn cases use the short limit.
        .with_turn_timeout(Duration::from_secs(10));
    assert_eq!(client.read_timeout(), Duration::from_millis(120));
    assert_eq!(client.turn_timeout(), Duration::from_secs(10));

    // Snappy control/read endpoints respect the short read timeout.
    let health_err = client.health().unwrap_err();
    assert!(
        health_err.contains("timed out"),
        "expected read timeout for health(), got: {health_err}"
    );
    let status_err = client.status().unwrap_err();
    assert!(
        status_err.contains("timed out"),
        "expected read timeout for status(), got: {status_err}"
    );

    // Long-running turn/action/approval endpoints use the generous turn timeout.
    let msg = client
        .post_message("s1", &json!({"message": "multi-tool turn"}))
        .unwrap();
    assert_eq!(msg["ok"], true);
    assert_eq!(msg["path"], "/v1/conversations/s1/messages");

    let del = client
        .action("delegate", &json!({"task": "delegated turn"}))
        .unwrap();
    assert_eq!(del["ok"], true);
    assert_eq!(del["path"], "/v1/actions/delegate");

    let dec = client
        .decide_approval("cp-1", &json!({"decision": "approve", "digest": "abc"}))
        .unwrap();
    assert_eq!(dec["ok"], true);
    assert_eq!(dec["path"], "/v1/approvals/cp-1/decide");

    // Turn timeout is enforced (not infinite) when exceeded.
    let tight_turn = client.with_turn_timeout(Duration::from_millis(120));
    let turn_err = tight_turn
        .post_message("s1", &json!({"message": "exceeds turn timeout"}))
        .unwrap_err();
    assert!(
        turn_err.contains("timed out"),
        "expected turn timeout for post_message(), got: {turn_err}"
    );

    server_handle.join().unwrap();
}

// Windows can discard a reply that has arrived once the peer resets the connection, so there
// even a plain socket loses this race.
#[cfg(not(windows))]
#[test]
fn control_client_keeps_replies_when_peer_closes_with_request_unread() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        // The timings and repetitions come from the macOS reproduction in issue #3507:
        // a single immediate close often misses the race.
        for unread in [false, true] {
            for delay in [0, 5, 10, 20, 40, 80, 160] {
                for _ in 0..500 {
                    let (mut peer, _) = listener.accept().unwrap();
                    peer.set_read_timeout(Some(Duration::from_secs(60)))
                        .unwrap();
                    let mut head = Vec::new();
                    let mut byte = [0];
                    while !head.ends_with(b"\r\n\r\n") {
                        peer.read_exact(&mut byte).unwrap();
                        head.push(byte[0]);
                    }
                    assert!(head.starts_with(b"POST /v1/turns/desk/cancel "));
                    if unread {
                        // A signal can interrupt `peek`, which `read_exact` would try again.
                        let waiting = loop {
                            match peer.peek(&mut byte) {
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                                other => break other.unwrap(),
                            }
                        };
                        assert_eq!(waiting, 1);
                    } else {
                        let mut body = [0; 2];
                        peer.read_exact(&mut body).unwrap();
                        assert_eq!(&body, b"{}");
                    }
                    peer.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{\"error\":\"not here\"}")
                        .unwrap();
                    let start = std::time::Instant::now();
                    while start.elapsed() < Duration::from_micros(delay) {
                        std::hint::spin_loop();
                    }
                }
            }
        }
        listener.set_nonblocking(true).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    });

    let client = ouro_daemon::ControlClient::new(format!("http://{address}"), "test");
    for _ in 0..2 * 7 * 500 {
        let reply = client.post("/v1/turns/desk/cancel", &json!({})).unwrap();
        assert_eq!(reply, (404, json!({"error": "not here"})));
    }
    server.join().unwrap();
}

#[test]
fn control_client_does_not_follow_a_redirect_after_a_command() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let mut reader = BufReader::new(peer.try_clone().unwrap());
        let mut head = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        assert!(head.starts_with("POST /v1/turns/desk/cancel "));
        let mut body = [0; 2];
        reader.read_exact(&mut body).unwrap();
        peer.write_all(b"HTTP/1.1 302 Found\r\nLocation: /again\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
        drop(peer);
        drop(reader);
        listener.set_nonblocking(true).unwrap();
        let until = std::time::Instant::now() + Duration::from_millis(300);
        while std::time::Instant::now() < until {
            match listener.accept() {
                Ok((mut second, _)) => {
                    second
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        )
                        .unwrap();
                    return true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
        false
    });

    let client = ouro_daemon::ControlClient::new(format!("http://{address}"), "test");
    let result = client.post("/v1/turns/desk/cancel", &json!({}));
    let repeated = server.join().unwrap();
    assert!(!repeated, "the command was followed by another request");
    assert_eq!(result.unwrap(), (302, json!({})));
}

/// A daemon must stop even when its sense socket file is already gone (a test's temp folder
/// deleted, a newer daemon taking the path). Waking the accept loop through the file hung
/// `stop()` forever, leaving `ouro-v2 up --foreground` processes running after `down`.
#[cfg(any(unix, windows))]
#[test]
fn the_sense_socket_stops_after_its_file_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    daemon.migrate_arc().unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
    let host = Arc::new(build_sense_host(daemon, model, LaneName::Outward, vec![]).unwrap());
    let sock_path = ouro_daemon::default_sense_socket_path(&root);
    let mut server = ouro_daemon::SenseSocketServer::bind(&sock_path, host).unwrap();

    // Still accepting sense connections before it stops.
    {
        use ouro_sense_sdk::transport::Connector;
        sense_socket_connector(&sock_path).connect().unwrap();
    }

    // Another file takes the path, as a newer daemon's socket would.
    std::fs::remove_file(&sock_path).unwrap();
    std::fs::write(&sock_path, "a newer daemon's").unwrap();
    let (done, stopped) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        server.stop();
        let _ = done.send(());
    });
    assert!(
        stopped.recv_timeout(Duration::from_secs(60)).is_ok(),
        "stop() hung after the socket file was removed"
    );
    assert_eq!(
        std::fs::read_to_string(&sock_path).unwrap(),
        "a newer daemon's",
        "stop() removed a file it did not make"
    );
}

/// Re-entered by `a_crashed_daemons_sense_socket`: starts the sense socket and the control API
/// (which records the daemon in `state/daemon.json`) for the bundle named on stdin, as `up` does,
/// then ends without stopping either, as a crashed daemon does.
#[cfg(any(unix, windows))]
#[test]
#[ignore = "child-process helper; run by a_crashed_daemons_sense_socket"]
fn sense_socket_left_by_a_crash() {
    let mut root = String::new();
    std::io::stdin().read_line(&mut root).unwrap();
    let root = PathBuf::from(root.trim());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
    let host = Arc::new(
        build_sense_host(
            Arc::clone(&daemon),
            Arc::clone(&model),
            LaneName::Outward,
            vec![],
        )
        .unwrap(),
    );
    let sock_path = ouro_daemon::default_sense_socket_path(&root);
    let server = ouro_daemon::SenseSocketServer::bind(&sock_path, Arc::clone(&host)).unwrap();
    let control = ControlServer::start(
        daemon,
        model,
        Some((*host).clone()),
        ControlConfig {
            bind_addr: "127.0.0.1:0".into(),
            bearer_token: None,
            write_descriptor: true,
            default_lane: LaneName::Outward,
            sense_socket: Some(sock_path.to_string_lossy().into_owned()),
            sense_socket_id: server.socket_id(),
        },
    )
    .unwrap();
    std::mem::forget(server);
    std::mem::forget(control);
    std::process::exit(0);
}

/// A daemon that dies without stopping leaves its socket file. Unix's `bind` takes it over; on
/// Windows `clear_dead_sense_socket` removes it, having matched it to the dead daemon's record.
#[cfg(any(unix, windows))]
#[test]
fn a_crashed_daemons_sense_socket() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    Daemon::open(&root).unwrap().migrate_arc().unwrap();
    let sock_path = ouro_daemon::default_sense_socket_path(&root);

    let mut crashed = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "control_api::sense_socket_left_by_a_crash",
            "--nocapture",
            "--test-threads=1",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let told = writeln!(crashed.stdin.take().unwrap(), "{}", root.display());
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = crashed.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = crashed.kill();
            let _ = crashed.wait();
            panic!("the crashing daemon did not exit within 60 s");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    told.unwrap();
    assert!(status.success());
    assert!(
        std::fs::symlink_metadata(&sock_path).is_ok(),
        "the crashed daemon left its socket file"
    );

    let daemon = Arc::new(Daemon::open(&root).unwrap());
    assert_eq!(
        ouro_daemon::clear_dead_sense_socket(&daemon, &sock_path),
        cfg!(windows)
    );
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
    let host = Arc::new(build_sense_host(daemon, model, LaneName::Outward, vec![]).unwrap());
    let mut server = ouro_daemon::SenseSocketServer::bind(&sock_path, host).unwrap();
    {
        use ouro_sense_sdk::transport::Connector;
        sense_socket_connector(&sock_path).connect().unwrap();
    }
    server.stop();
    assert!(std::fs::symlink_metadata(&sock_path).is_err());
}

/// A daemon whose socket file was taken over by a newer daemon's stops without removing the
/// newer one, which keeps answering.
#[cfg(any(unix, windows))]
#[test]
fn a_stopping_daemon_leaves_a_newer_daemons_sense_socket() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    daemon.migrate_arc().unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
    let host = || {
        let (daemon, model) = (Arc::clone(&daemon), Arc::clone(&model));
        Arc::new(build_sense_host(daemon, model, LaneName::Outward, vec![]).unwrap())
    };
    let sock_path = ouro_daemon::default_sense_socket_path(&root);
    let mut older = ouro_daemon::SenseSocketServer::bind(&sock_path, host()).unwrap();
    std::fs::remove_file(&sock_path).unwrap();
    let mut newer = ouro_daemon::SenseSocketServer::bind(&sock_path, host()).unwrap();

    older.stop();
    assert!(std::fs::symlink_metadata(&sock_path).is_ok());
    {
        use ouro_sense_sdk::transport::Connector;
        sense_socket_connector(&sock_path).connect().unwrap();
    }
    newer.stop();
    assert!(std::fs::symlink_metadata(&sock_path).is_err());
}

/// A program that has stopped accepting still owns its socket. Trying it again and again would fill
/// its queue of 128, and a Mac then refuses the next try as it does for a dead one.
#[cfg(unix)]
#[test]
fn waiting_for_a_sense_socket_never_takes_it_from_a_live_program() {
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    daemon.migrate_arc().unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
    let host = Arc::new(build_sense_host(daemon, model, LaneName::Outward, vec![]).unwrap());
    let sock_path = ouro_daemon::default_sense_socket_path(&root);
    std::fs::create_dir_all(sock_path.parent().unwrap()).unwrap();
    let frozen = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    let file = || std::fs::symlink_metadata(&sock_path).unwrap().ino();
    let before = file();
    let bind =
        |within| ouro_daemon::SenseSocketServer::bind_within(&sock_path, Arc::clone(&host), within);
    let start = Instant::now();
    let refused = bind(Duration::from_secs(6)).err().unwrap();
    assert_eq!(refused.kind(), std::io::ErrorKind::AddrInUse, "{refused}");
    assert!(start.elapsed() < Duration::from_secs(20));
    assert_eq!(file(), before);

    // It dies during the next wait and leaves its file behind, which is free to take.
    let dies = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(frozen);
    });
    let start = Instant::now();
    bind(Duration::from_secs(60)).unwrap().stop();
    assert!(start.elapsed() < Duration::from_secs(30));
    dies.join().unwrap();
}

/// A symlink at the socket path is someone's link, never a stale socket: binding refuses it and
/// leaves it and its target alone.
#[cfg(any(unix, windows))]
#[test]
fn the_sense_socket_leaves_a_symlink_at_its_path_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    daemon.migrate_arc().unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
    let host = Arc::new(build_sense_host(daemon, model, LaneName::Outward, vec![]).unwrap());
    let sock_path = ouro_daemon::default_sense_socket_path(&root);
    std::fs::create_dir_all(sock_path.parent().unwrap()).unwrap();
    let target = dir.path().join("kept.txt");
    std::fs::write(&target, "kept").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &sock_path).unwrap();
    #[cfg(windows)]
    if let Err(e) = std::os::windows::fs::symlink_file(&target, &sock_path) {
        // Creating a symlink needs Developer Mode or an administrator; CI runners have both.
        eprintln!("skipped: this account cannot create symlinks ({e})");
        return;
    }

    assert!(ouro_daemon::SenseSocketServer::bind(&sock_path, host).is_err());
    assert!(
        std::fs::symlink_metadata(&sock_path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
}

/// On Windows a socket file at the sense socket path is removed only when it is provably the one
/// this bundle's dead daemon left; every other case keeps the file.
#[cfg(windows)]
#[test]
fn a_windows_daemon_removes_only_its_own_dead_sense_socket() {
    use ouro_daemon::{DaemonDescriptor, write_descriptor};
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    daemon.migrate_arc().unwrap();
    let sock_path = ouro_daemon::default_sense_socket_path(&root);
    std::fs::create_dir_all(sock_path.parent().unwrap()).unwrap();
    let path = sock_path.to_string_lossy().into_owned();
    let mut finished = std::process::Command::new("cmd")
        .args(["/C", "exit 0"])
        .spawn()
        .unwrap();
    let dead = finished.id();
    finished.wait().unwrap();
    let record_as = |agent: &str, pid: u32, path: &str, id: &str| {
        write_descriptor(
            &root,
            &DaemonDescriptor {
                pid,
                addr: "127.0.0.1:1".into(),
                token: "t".into(),
                agent: agent.into(),
                started_at_ms: 1,
                windows_process: None,
                sense_socket: Some(path.into()),
                sense_socket_id: Some(id.into()),
            },
        )
        .unwrap();
    };
    let record = |pid: u32, path: &str, id: &str| record_as("companion", pid, path, id);
    let kept = |why: &str| {
        assert!(
            !ouro_daemon::clear_dead_sense_socket(&daemon, &sock_path),
            "removed: {why}"
        );
        assert!(std::fs::symlink_metadata(&sock_path).is_ok(), "{why}");
    };

    // A regular file, even one recorded with its own id.
    std::fs::write(&sock_path, "someone's").unwrap();
    let file = ouro_sandbox::windows_file(&sock_path).unwrap();
    record(dead, &path, &file.id_text());
    kept("a regular file");
    std::fs::remove_file(&sock_path).unwrap();

    // A socket nothing answers on, but not this bundle's dead daemon's.
    leave_stale_socket(&sock_path);
    let stale = ouro_sandbox::windows_file(&sock_path).unwrap();
    assert!(stale.af_unix_socket);
    let descriptor = ouro_daemon::DaemonDescriptor::path_for(&root);
    let _ = std::fs::remove_file(&descriptor);
    kept("no record");
    std::fs::write(&descriptor, "{not json").unwrap();
    kept("an unreadable record");
    record_as("someone-else", dead, &path, &stale.id_text());
    kept("another agent's record");
    record(std::process::id(), &path, &stale.id_text());
    kept("a live process with an old timestamp and no recorded process identity");
    record(7, &path, &stale.id_text());
    kept("a pid no process can have");
    record(
        dead,
        &path,
        "0000000000000000:00000000000000000000000000000000",
    );
    kept("another file's id");
    record(dead, &format!("{path}.old"), &stale.id_text());
    kept("another path");

    // Exactly the dead daemon's socket.
    record(dead, &path, &stale.id_text());
    assert!(ouro_daemon::clear_dead_sense_socket(&daemon, &sock_path));
    assert!(std::fs::symlink_metadata(&sock_path).is_err());

    // A socket something answers on, even with the dead daemon's record.
    let live = uds_windows::UnixListener::bind(&sock_path).unwrap();
    let answering = ouro_sandbox::windows_file(&sock_path).unwrap();
    record(dead, &path, &answering.id_text());
    kept("a socket that answers");
    drop(live);
}

fn control_server(dir: &Path) -> ControlServer {
    let daemon = Arc::new(Daemon::open(synthetic_bundle(dir)).unwrap());
    let config = ControlConfig {
        bind_addr: "127.0.0.1:0".into(),
        write_descriptor: false,
        ..ControlConfig::default()
    };
    ControlServer::start(daemon, Arc::new(SyntheticModel), None, config).unwrap()
}

/// Sends a request with a body over the limit, all of it, then reads to the end of the reply.
fn send_too_much(addr: std::net::SocketAddr) -> std::io::Result<String> {
    let mut caller = TcpStream::connect(addr)?;
    caller.set_read_timeout(Some(crate::patience::PATIENCE))?;
    let body = vec![b'x'; 8 * 1024 * 1024];
    let length = body.len();
    write!(
        caller,
        "POST /v1/turns HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {length}\r\n\r\n"
    )?;
    caller.write_all(&body)?;
    let mut reply = String::new();
    caller.read_to_string(&mut reply)?;
    Ok(reply)
}

#[test]
fn a_caller_that_sends_too_much_reads_the_refusal_and_then_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let server = control_server(dir.path());
    let reply = send_too_much(server.local_addr()).unwrap();
    assert!(reply.starts_with("HTTP/1.1 413 "), "{reply}");
    assert!(
        reply.ends_with(r#"request body exceeded 1 MiB cap"},"ok":false}"#),
        "{reply}"
    );
}

#[test]
fn a_caller_past_the_connection_limit_reads_the_refusal_and_then_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let server = control_server(dir.path());
    let addr = server.local_addr();
    let _served: Vec<_> = (0..64).map(|_| TcpStream::connect(addr).unwrap()).collect();
    let reply = send_too_much(addr).unwrap();
    assert!(reply.starts_with("HTTP/1.1 503 "), "{reply}");
    assert!(
        reply.ends_with(r#""too many concurrent control connections"}}"#),
        "{reply}"
    );
}
