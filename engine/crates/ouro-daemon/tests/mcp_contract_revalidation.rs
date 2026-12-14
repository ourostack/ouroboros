#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! An MCP server that comes back after it stopped may list its tools differently from the
//! server a call was planned against: a tool removed, an argument now required, a tool no
//! longer safe to repeat, or one that now needs approval. A call is checked against the tool
//! list of the connection it is sent on, so none of these reach the restarted server.
//!
//! Each test runs a small stdio MCP server (this test binary, re-entered as
//! `mock_versioned_server`). Its first process lists version 1 of its tools and stops as
//! `MOCK_STOP` says; every later process lists the version 2 that `MOCK_V2` names. Every start
//! and every tool call is logged to its `MOCK_DIR`, so the tests count what reached each
//! version.

use ouro_core::redact::SecretRedactor;
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust};
use ouro_daemon::credentials::CredentialManager;
use ouro_daemon::mcp_client::{McpClientTools, McpEntryTransport, McpServerEntry, RestartPolicy};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The first process takes its first tool call (logging it, as if it acted) and exits with
/// status 1 before answering.
const DIE_MID_CALL: &str = "die_mid_call";
/// The first process answers its first tool call, then exits with status 0.
const EXIT_AFTER_CALL: &str = "exit_after_call";

/// Version 2 no longer lists `read_item`.
const REMOVED: &str = "removed";
/// Version 2 marks `do_thing` destructive and not idempotent.
const NOT_REPEATABLE: &str = "not_repeatable";
/// Version 2's `read_item` also requires an integer `version`.
const NEW_REQUIRED: &str = "new_required";
/// Version 2 marks `do_thing` destructive, still idempotent.
const DESTRUCTIVE: &str = "destructive";

/// Version 1's tools: `ping` and `read_item` are read-only and `do_thing` is idempotent, so a
/// call to any of them that the server died during is safe to run again.
fn v1_tools() -> Vec<Value> {
    let by_id = json!({
        "type": "object",
        "properties": {"id": {"type": "string"}},
        "required": ["id"],
    });
    vec![
        json!({
            "name": "ping",
            "description": "Check the server is there",
            "inputSchema": {"type": "object"},
            "annotations": {"readOnlyHint": true},
        }),
        json!({
            "name": "read_item",
            "description": "Read an item",
            "inputSchema": by_id,
            "annotations": {"readOnlyHint": true},
        }),
        json!({
            "name": "do_thing",
            "description": "Set an item's state; doing it twice changes nothing more",
            "inputSchema": by_id,
            "annotations": {"idempotentHint": true},
        }),
    ]
}

/// Version 2's tools: version 1's, changed as `change` says.
fn v2_tools(change: &str) -> Vec<Value> {
    let mut tools = v1_tools();
    match change {
        REMOVED => tools.retain(|t| t["name"] != "read_item"),
        NOT_REPEATABLE => {
            tools[2]["annotations"] = json!({"idempotentHint": false, "destructiveHint": true});
        }
        NEW_REQUIRED => {
            tools[1]["inputSchema"] = json!({
                "type": "object",
                "properties": {"id": {"type": "string"}, "version": {"type": "integer"}},
                "required": ["id", "version"],
            });
        }
        DESTRUCTIVE => {
            tools[2]["annotations"] = json!({"idempotentHint": true, "destructiveHint": true});
        }
        other => panic!("no version 2 called `{other}`"),
    }
    tools
}

/// Re-entered by these tests: a stdio MCP server that answers `initialize`, `tools/list` and
/// `tools/call`, listing version 1 of its tools in its first process and version 2 after.
#[test]
#[ignore = "child-process helper; run by the MCP contract revalidation tests"]
fn mock_versioned_server() {
    // libtest has written this test's name without ending the line; end it so the first
    // message starts on a line of its own.
    println!();
    let dir = PathBuf::from(std::env::var("MOCK_DIR").unwrap());
    let stop = std::env::var("MOCK_STOP").unwrap();
    let change = std::env::var("MOCK_V2").unwrap();
    let start = record_start(&dir);
    let version = if start == 1 { 1 } else { 2 };
    let tools = if version == 1 {
        v1_tools()
    } else {
        v2_tools(&change)
    };
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // Notifications (`notifications/initialized`, `notifications/cancelled`) need no answer.
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let method = message["method"].as_str().unwrap_or_default();
        let result = match method {
            "initialize" => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock", "version": format!("{version}.0.0")},
            }),
            "tools/list" => json!({"tools": tools}),
            "tools/call" => {
                let tool = message["params"]["name"].as_str().unwrap_or_default();
                let args = &message["params"]["arguments"];
                append_line(&dir.join("calls.log"), &format!("{start} {tool} {args}"));
                if stop == DIE_MID_CALL && start == 1 {
                    std::process::exit(1);
                }
                json!({
                    "content": [{"type": "text", "text": format!("{tool} v{version} #{start}: {args}")}],
                    "isError": false,
                })
            }
            "ping" => json!({}),
            other => {
                let error = json!({"code": -32601, "message": format!("no method `{other}`")});
                writeln!(
                    out,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": id, "error": error})
                )
                .unwrap();
                out.flush().unwrap();
                continue;
            }
        };
        writeln!(
            out,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        )
        .unwrap();
        out.flush().unwrap();
        if method == "tools/call" && stop == EXIT_AFTER_CALL && start == 1 {
            std::process::exit(0);
        }
    }
}

fn append_line(path: &Path, line: &str) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// Logs this process's start and returns which start it is, from 1. Ouro runs one process
/// per server at a time, so the count is exact.
fn record_start(dir: &Path) -> usize {
    let log = dir.join("starts.log");
    append_line(&log, &std::process::id().to_string());
    read_lines(&log).len()
}

fn starts(dir: &Path) -> usize {
    read_lines(&dir.join("starts.log")).len()
}

/// Every tool call the server logging to `dir` received: which start took it, the tool and
/// its arguments.
fn calls(dir: &Path) -> Vec<String> {
    read_lines(&dir.join("calls.log"))
}

fn mock_entry(
    name: &str,
    dir: &Path,
    stop: &str,
    change: &str,
    require_approval: bool,
) -> McpServerEntry {
    let exe = std::env::current_exe().unwrap();
    McpServerEntry {
        name: name.into(),
        transport: McpEntryTransport::Stdio {
            command: exe.to_string_lossy().into_owned(),
            args: [
                "--ignored",
                "--exact",
                "mock_versioned_server",
                "--nocapture",
                "--test-threads=1",
            ]
            .map(String::from)
            .to_vec(),
            env: vec![
                ("MOCK_DIR".into(), dir.to_string_lossy().into_owned()),
                ("MOCK_STOP".into(), stop.into()),
                ("MOCK_V2".into(), change.into()),
            ],
            cwd: None,
        },
        require_approval,
    }
}

/// Restarts 10ms apart, at most 3 a minute: the default cap, without slow tests.
fn mcp_tools(root: &Path, entries: Vec<McpServerEntry>) -> McpClientTools {
    let redactor = Arc::new(SecretRedactor::new());
    let credentials = Arc::new(CredentialManager::new("mock", Arc::clone(&redactor)));
    McpClientTools::from_entries(root, entries, Vec::new(), credentials, redactor)
        .with_timeout(Duration::from_secs(20))
        .with_restart_policy(RestartPolicy {
            backoff: Duration::from_millis(10),
            max_restarts: 3,
            window: Duration::from_secs(60),
        })
}

fn call(mcp: &McpClientTools, tool: &str, input: Value, approved: bool) -> ToolOutcome {
    mcp.execute(
        &ToolCall {
            id: "call".into(),
            name: tool.into(),
            input,
        },
        &ToolContext {
            bundle_id: "mock".into(),
            session_id: "cli:contract".into(),
            trust: Trust::Friend,
            approved,
            subagent_depth: 0,
        },
    )
}

/// The tools the model is offered, by name.
fn tool_names(mcp: &McpClientTools) -> Vec<String> {
    let mut names: Vec<String> = mcp.descriptors().into_iter().map(|d| d.name).collect();
    names.sort();
    names
}

fn descriptor(mcp: &McpClientTools, name: &str) -> ToolDescriptor {
    mcp.descriptors()
        .into_iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no tool `{name}` offered"))
}

/// The server's entry in `status_snapshot()`.
fn server(mcp: &McpClientTools, name: &str) -> Value {
    let snapshot = mcp.status_snapshot();
    snapshot["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("no server `{name}` in {snapshot}"))
}

/// Waits until status sees the server's first process exit, so the next call finds the
/// server down and restarts it before it sends anything.
fn wait_until_exited(mcp: &McpClientTools, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = server(mcp, name);
        let error = status["error"].as_str().unwrap_or_default();
        if status["status"] == "down" && error.starts_with("the server process exited (") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for `{name}` to exit: {status}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_starts_and_ends(text: &str, start: &str, end: &str) {
    assert!(
        text.starts_with(start),
        "expected it to start with {start:?}:\n{text}"
    );
    assert!(
        text.ends_with(end),
        "expected it to end with {end:?}:\n{text}"
    );
}

#[test]
fn a_repeatable_call_is_not_run_again_on_a_restarted_server_that_removed_its_tool() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry("mock", dir.path(), DIE_MID_CALL, REMOVED, false)],
    );

    // `read_item` is read-only, so a call the server died during would run again, but the
    // restarted server no longer offers it.
    let out = call(&mcp, "mcp__mock__read_item", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__mock__read_item` may not have finished, because the `mock` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it no longer offers `mcp__mock__read_item`. Check whether it took effect; your tool list shows what the server offers now.",
    );
    // Version 1 took the call and died; version 2 was sent nothing.
    assert_eq!(calls(dir.path()), [r#"1 read_item {"id":"a"}"#]);
    assert_eq!(starts(dir.path()), 2);
    let up = server(&mcp, "mock");
    assert_eq!(up["status"], "connected", "{up}");
    assert_eq!(up["restarts"], 1, "{up}");

    // The model is offered what the restarted server lists, and a later call to the removed
    // tool is refused without reaching it.
    assert_eq!(tool_names(&mcp), ["mcp__mock__do_thing", "mcp__mock__ping"]);
    let later = call(&mcp, "mcp__mock__read_item", json!({"id": "a"}), false);
    assert!(later.is_error, "{}", later.content);
    assert_eq!(calls(dir.path()).len(), 1);
}

#[test]
fn a_call_planned_before_a_restart_is_not_sent_for_a_tool_the_restarted_server_removed() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "mock",
            dir.path(),
            EXIT_AFTER_CALL,
            REMOVED,
            false,
        )],
    );
    assert_eq!(
        call(&mcp, "mcp__mock__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "mock");
    // While the server is down its tools stay listed: calling one is what restarts it.
    assert!(
        tool_names(&mcp).contains(&"mcp__mock__read_item".to_string()),
        "{:?}",
        tool_names(&mcp)
    );

    let out = call(&mcp, "mcp__mock__read_item", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__mock__read_item` did not run, because the `mock` MCP server no longer offers it. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Your tool list shows what the server offers now.",
    );
    // The restart happened, and the restarted server was sent nothing.
    assert_eq!(starts(dir.path()), 2);
    assert_eq!(calls(dir.path()), ["1 ping {}"]);
    assert!(
        !tool_names(&mcp).contains(&"mcp__mock__read_item".to_string()),
        "{:?}",
        tool_names(&mcp)
    );

    // The tools it does offer keep working on the restarted server.
    assert_eq!(
        call(&mcp, "mcp__mock__ping", json!({}), false).content,
        "ping v2 #2: {}"
    );
    assert_eq!(calls(dir.path()), ["1 ping {}", "2 ping {}"]);
}

#[test]
fn a_call_is_not_run_again_when_the_restarted_server_no_longer_marks_it_safe_to_repeat() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "mock",
            dir.path(),
            DIE_MID_CALL,
            NOT_REPEATABLE,
            false,
        )],
    );
    let planned = descriptor(&mcp, "mcp__mock__do_thing");
    assert_eq!((planned.effect, planned.confirm), (Effect::Write, false));

    // Version 1 marked `do_thing` idempotent; version 2 marks it destructive and not
    // idempotent, so running the call again could do it twice.
    let out = call(&mcp, "mcp__mock__do_thing", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__mock__do_thing` may not have finished, because the `mock` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it no longer marks `mcp__mock__do_thing` read-only or idempotent. Check whether it took effect before you call it again.",
    );
    assert_eq!(calls(dir.path()), [r#"1 do_thing {"id":"a"}"#]);
    assert_eq!(starts(dir.path()), 2);

    // The model is offered the tool as the restarted server lists it, and a call the agent
    // makes after checking runs once.
    let now = descriptor(&mcp, "mcp__mock__do_thing");
    assert_eq!((now.effect, now.confirm), (Effect::Consequential, false));
    assert_eq!(
        call(&mcp, "mcp__mock__do_thing", json!({"id": "a"}), false).content,
        r#"do_thing v2 #2: {"id":"a"}"#
    );
    assert_eq!(
        calls(dir.path()),
        [r#"1 do_thing {"id":"a"}"#, r#"2 do_thing {"id":"a"}"#]
    );
}

#[test]
fn a_stale_call_that_misses_a_newly_required_argument_is_refused_before_it_is_sent() {
    let root = tempfile::tempdir().unwrap();
    let idle = tempfile::tempdir().unwrap();
    let busy = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        root.path(),
        vec![
            mock_entry("idle", idle.path(), EXIT_AFTER_CALL, NEW_REQUIRED, false),
            mock_entry("busy", busy.path(), DIE_MID_CALL, NEW_REQUIRED, false),
        ],
    );

    // `idle` stopped between calls. The call was planned against version 1's schema and the
    // restart it triggers brings version 2, which also requires `version`.
    assert_eq!(
        call(&mcp, "mcp__idle__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "idle");
    let out = call(&mcp, "mcp__idle__read_item", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__idle__read_item` did not run, because the `idle` MCP server changed what it takes: missing required argument `version`. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__idle__read_item` again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(idle.path()), 2);
    assert_eq!(calls(idle.path()), ["1 ping {}"]);

    // The model is offered the new schema, and calls are checked against it: a wrong type is
    // refused before it is sent, and a call that fits runs.
    let schema = descriptor(&mcp, "mcp__idle__read_item").input_schema;
    assert_eq!(schema["required"], json!(["id", "version"]), "{schema}");
    let wrong = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "version": "2"}),
        false,
    );
    assert!(wrong.is_error, "{}", wrong.content);
    assert_eq!(
        wrong.content,
        "`mcp__idle__read_item` did not run, because its arguments don't fit its input schema: `version` must be an integer, not a string."
    );
    let fits = call(
        &mcp,
        "mcp__idle__read_item",
        json!({"id": "a", "version": 2}),
        false,
    );
    assert!(!fits.is_error, "{}", fits.content);
    assert_eq!(fits.content, r#"read_item v2 #2: {"id":"a","version":2}"#);
    assert_eq!(
        calls(idle.path()),
        ["1 ping {}", r#"2 read_item {"id":"a","version":2}"#]
    );

    // `busy` died during the call. `read_item` is read-only, so it would run again, but the
    // stale arguments don't fit what the restarted server takes.
    let out = call(&mcp, "mcp__busy__read_item", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__busy__read_item` may not have finished, because the `busy` MCP server stopped during the call: the server process exited (",
        ". Ouro restarted it and it is running again, but did not run the call again, because it changed what `mcp__busy__read_item` takes: missing required argument `version`. Check whether it took effect before you call it again with arguments that fit its new input schema.",
    );
    assert_eq!(starts(busy.path()), 2);
    assert_eq!(calls(busy.path()), [r#"1 read_item {"id":"a"}"#]);
}

#[test]
fn a_call_planned_before_a_restart_waits_for_approval_the_restarted_server_now_needs() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry(
            "guarded",
            dir.path(),
            EXIT_AFTER_CALL,
            DESTRUCTIVE,
            true,
        )],
    );
    // Version 1's `do_thing` isn't destructive, so the policy runs it without asking, even
    // on a server that requires approval.
    let planned = descriptor(&mcp, "mcp__guarded__do_thing");
    assert_eq!((planned.effect, planned.confirm), (Effect::Write, false));
    assert_eq!(
        call(&mcp, "mcp__guarded__ping", json!({}), false).content,
        "ping v1 #1: {}"
    );
    wait_until_exited(&mcp, "guarded");

    // Version 2 marks it destructive: on this server, a person approves each call first.
    let out = call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), false);
    assert!(out.is_error, "{}", out.content);
    assert_starts_and_ends(
        &out.content,
        "`mcp__guarded__do_thing` did not run, because the `guarded` MCP server now marks it destructive, so calling it needs approval. Ouro restarted the server for this call because it was down: the server process exited (",
        "). Call `mcp__guarded__do_thing` again to ask for approval.",
    );
    assert_eq!(starts(dir.path()), 2);
    assert_eq!(calls(dir.path()), ["1 ping {}"]);

    // The model is offered it as needing approval, and an approved call runs.
    let now = descriptor(&mcp, "mcp__guarded__do_thing");
    assert_eq!((now.effect, now.confirm), (Effect::Consequential, true));
    assert_eq!(
        call(&mcp, "mcp__guarded__do_thing", json!({"id": "a"}), true).content,
        r#"do_thing v2 #2: {"id":"a"}"#
    );
    assert_eq!(calls(dir.path()), ["1 ping {}", r#"2 do_thing {"id":"a"}"#]);
}
