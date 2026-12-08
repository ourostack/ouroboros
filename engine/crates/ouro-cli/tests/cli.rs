#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_cli::{EXIT_DONE, EXIT_FINDINGS, EXIT_REFUSED, EXIT_USAGE, Output, run};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(dir: &Path, provider: &str) -> PathBuf {
    let root = dir.join("synthetic.ouro");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "synthetic",
            "humanFacing": {"provider": provider, "model": "m1"},
            "agentFacing": {"provider": provider, "model": "m1"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "I keep promises.");
    write(
        &root,
        "arc/obligations/obl-1.json",
        &json!({"id": "obl-1", "status": "pending", "title": "Reply"}).to_string(),
    );
    root
}

fn call(args: &[&str]) -> Output {
    call_with(args, "")
}

fn call_with(args: &[&str], stdin: &str) -> Output {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run(&args, &mut Cursor::new(stdin.as_bytes().to_vec()))
}

fn json_of(out: &Output) -> Value {
    let text = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    serde_json::from_str(text.trim()).unwrap()
}

#[test]
fn help_json_describes_every_command_with_flags_effects_and_refusals() {
    let out = call(&["help", "--json"]);
    assert_eq!(out.exit, EXIT_DONE);
    let v = json_of(&out);
    let commands = v["data"]["commands"].as_array().unwrap();
    let names: Vec<&str> = commands
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    for expected in [
        "status",
        "doctor",
        "bundle inspect",
        "migrate-arc",
        "run-turn",
        "approve",
    ] {
        assert!(names.contains(&expected), "{expected}");
    }
    let run_turn = commands.iter().find(|c| c["name"] == "run-turn").unwrap();
    assert_eq!(run_turn["effect"], "write");
    assert!(
        run_turn["refusals"]
            .as_array()
            .unwrap()
            .contains(&json!("bundle_not_ready"))
    );
    assert_eq!(call(&[]).exit, EXIT_DONE, "no arguments shows help");
    assert_eq!(json_of(&call(&["--help", "--json"]))["command"], "help");
}

#[test]
fn usage_errors_name_the_valid_choices_and_exit_2() {
    let out = call(&["frobnicate", "--json"]);
    assert_eq!(out.exit, EXIT_USAGE);
    let v = json_of(&out);
    assert_eq!(v["error"]["code"], "usage");
    assert!(
        v["error"]["valid"]
            .as_array()
            .unwrap()
            .contains(&json!("status"))
    );

    let out = call(&["status", "--bogus", "--json"]);
    assert_eq!(out.exit, EXIT_USAGE);
    assert!(
        json_of(&out)["error"]["valid"]
            .as_array()
            .unwrap()
            .contains(&json!("--bundle"))
    );

    assert_eq!(call(&["run-turn", "--json"]).exit, EXIT_USAGE);
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let sideways = call(&[
        "run-turn",
        "--bundle",
        root.to_str().unwrap(),
        "--lane",
        "sideways",
        "--message",
        "x",
        "--json",
    ]);
    assert_eq!(sideways.exit, EXIT_USAGE);
}

#[test]
fn a_missing_bundle_is_refused_with_a_repair_the_agent_can_run() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.ouro");
    let out = call(&["status", "--bundle", missing.to_str().unwrap(), "--json"]);
    assert_eq!(out.exit, EXIT_REFUSED);
    let v = json_of(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "bundle_unreadable");
    assert_eq!(v["error"]["repair"]["actor"], "agent-runnable");
}

#[test]
fn status_doctor_inspect_and_migrate_work_against_a_synthetic_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();

    let status = json_of(&call(&["status", "--bundle", b, "--json"]));
    assert_eq!(status["data"]["ready"], true);
    assert_eq!(status["data"]["state"]["db_present"], false);

    let doctor = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(doctor.exit, EXIT_DONE);

    let inspect = json_of(&call(&["bundle", "inspect", "--bundle", b, "--json"]));
    assert_eq!(inspect["data"]["agent"], "synthetic");

    let migrate = json_of(&call(&["migrate-arc", "--bundle", b, "--json"]));
    assert_eq!(migrate["data"]["counts"]["obligations"], 1);
    let after = json_of(&call(&["status", "--bundle", b, "--json"]));
    assert_eq!(after["data"]["state"]["records"]["obligations"], 1);

    let text = call(&["status", "--bundle", b]);
    assert!(text.stdout.starts_with("agent synthetic: ready"));
}

#[test]
fn doctor_exits_with_findings_when_the_bundle_has_a_blocking_problem() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("broken.ouro");
    write(&root, "agent.json", &json!({"name": "broken"}).to_string());
    let b = root.to_str().unwrap();
    let out = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(out.exit, EXIT_FINDINGS);
    let v = json_of(&out);
    assert_eq!(v["data"]["ok"], false);
    assert!(!v["data"]["diagnostics"].as_array().unwrap().is_empty());

    let turn = call(&[
        "run-turn",
        "--bundle",
        b,
        "--synthetic",
        "--message",
        "hi",
        "--json",
    ]);
    assert_eq!(turn.exit, EXIT_REFUSED);
    assert_eq!(json_of(&turn)["error"]["code"], "bundle_not_ready");
}

#[test]
fn run_turn_synthetic_keeps_a_session_and_replays_are_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "anthropic");
    let b = root.to_str().unwrap();
    let args = [
        "run-turn",
        "--bundle",
        b,
        "--synthetic",
        "--session",
        "a",
        "--message",
        "hello",
        "--inbound-key",
        "k1",
        "--json",
    ];

    let first = json_of(&call(&args));
    assert_eq!(first["data"]["status"], "completed");
    assert_eq!(first["data"]["text"], "synthetic reply: hello");
    assert!(
        first["next"][0]["command"]
            .as_str()
            .unwrap()
            .contains("run-turn")
    );

    let replay = json_of(&call(&args));
    assert_eq!(replay["data"]["status"], "duplicate");
}

#[test]
fn a_real_provider_without_a_credential_is_refused_and_never_called() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "anthropic");
    let out = call(&[
        "run-turn",
        "--bundle",
        root.to_str().unwrap(),
        "--message",
        "hi",
        "--json",
    ]);
    assert_eq!(out.exit, EXIT_REFUSED);
    let v = json_of(&out);
    assert_eq!(v["error"]["code"], "credential_required");
    assert_eq!(v["error"]["repair"]["actor"], "agent-runnable");

    let unknown = bundle(&dir.path().join("x"), "mystery");
    let out = call_with(
        &[
            "run-turn",
            "--bundle",
            unknown.to_str().unwrap(),
            "--message",
            "hi",
            "--credential-stdin",
            "--json",
        ],
        "test-credential\n",
    );
    assert_eq!(json_of(&out)["error"]["code"], "provider_unsupported");
}

#[test]
fn the_ouro_v2_binary_boots_a_synthetic_bundle_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");
    let run_bin = |args: &[&str]| {
        Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };

    assert!(
        run_bin(&["migrate-arc", "--bundle", b, "--json"])
            .status
            .success()
    );

    let turn = run_bin(&[
        "run-turn",
        "--bundle",
        b,
        "--message",
        "end to end",
        "--json",
    ]);
    assert!(
        turn.status.success(),
        "{}",
        String::from_utf8_lossy(&turn.stderr)
    );
    let v: Value = serde_json::from_slice(&turn.stdout).unwrap();
    assert_eq!(v["data"]["text"], "synthetic reply: end to end");

    let tool = run_bin(&[
        "run-turn",
        "--bundle",
        b,
        "--session",
        "t",
        "--message",
        r#"/tool arc_upsert {"kind":"cares","id":"c-9","body":{"title":"written by a turn"}}"#,
        "--json",
    ]);
    let v: Value = serde_json::from_slice(&tool.stdout).unwrap();
    assert_eq!(v["data"]["status"], "completed", "{v}");
    let s: Value =
        serde_json::from_slice(&run_bin(&["status", "--bundle", b, "--json"]).stdout).unwrap();
    assert_eq!(s["data"]["state"]["records"]["cares"], 1);
}

fn serve(command: &str, bundle: &str, requests: &[Value]) -> Vec<Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut child = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args([command, "--bundle", bundle, "--synthetic"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut replies = Vec::new();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // Requests run on worker threads, so `tools/list` sent beside `initialize` can be answered
    // "server not initialized". Lock-step like a real client: wait for each request's own reply
    // (matched by id) before sending the next message.
    for r in requests {
        writeln!(stdin, "{r}").unwrap();
        let Some(id) = r.get("id") else { continue };
        loop {
            let line = lines.next().unwrap_or_else(|| {
                panic!("stdout closed before a reply to {r}; replies so far: {replies:?}")
            });
            let v: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let answered = v.get("method").is_none() && v.get("id") == Some(id);
            replies.push(v);
            if answered {
                break;
            }
        }
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
    replies
}

#[test]
fn mcp_serve_speaks_mcp_over_stdio_and_drives_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();
    assert_eq!(
        call(&["migrate-arc", "--bundle", b, "--json"]).exit,
        EXIT_DONE
    );
    let replies = serve(
        "mcp-serve",
        b,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "ouro_send_message", "arguments": {"message": "hello over mcp"}}}),
        ],
    );
    let by_id = |id: u64| {
        replies
            .iter()
            .find(|r| r["id"] == json!(id))
            .unwrap_or_else(|| panic!("no reply with id {id}: {replies:?}"))
    };
    assert_eq!(by_id(1)["result"]["protocolVersion"], "2025-11-25");
    let tools = by_id(2)["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "ouro_send_message"));
    assert_ne!(by_id(3)["result"]["isError"], json!(true), "{}", by_id(3));
    assert!(by_id(3)["result"].to_string().contains("completed"));
}

#[test]
fn acp_serve_runs_a_prompt_and_streams_the_reply() {
    use std::io::{BufRead, BufReader, Write};
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();
    assert_eq!(
        call(&["migrate-arc", "--bundle", b, "--json"]).exit,
        EXIT_DONE
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["acp-serve", "--bundle", b, "--synthetic"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut send = |v: Value| writeln!(stdin, "{v}").unwrap();
    let mut until = |id: u64, seen: &mut Vec<Value>| loop {
        let v: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        let done = v["id"] == json!(id);
        seen.push(v.clone());
        if done {
            return v;
        }
    };
    let mut seen = Vec::new();
    send(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
    );
    assert_eq!(
        until(1, &mut seen)["result"]["agentInfo"]["name"],
        "ouroboros"
    );
    send(json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": dir.path().to_str().unwrap(), "mcpServers": []}}));
    let session = until(2, &mut seen)["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    send(
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {
        "sessionId": session, "prompt": [{"type": "text", "text": "hello over acp"}]}}),
    );
    let done = until(3, &mut seen);
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    assert!(
        seen.iter().any(|v| v["method"] == "session/update"),
        "the reply streams as session/update: {seen:?}"
    );
    drop(send);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn serve_commands_are_listed_and_need_the_process_stdio() {
    let help = json_of(&call(&["help", "--json"]));
    let names: Vec<&str> = help["data"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"mcp-serve") && names.contains(&"acp-serve"));
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let refused = call(&[
        "mcp-serve",
        "--bundle",
        root.to_str().unwrap(),
        "--synthetic",
        "--json",
    ]);
    assert_eq!(refused.exit, EXIT_REFUSED);
}
