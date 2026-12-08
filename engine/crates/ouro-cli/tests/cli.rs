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
