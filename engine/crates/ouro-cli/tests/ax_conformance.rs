//! Automated Ouro AX conformance suite for `ouro-v2` matching `ourostack/ouro-ui-core`
//! (`rust/ouro-ax`) standards:
//! - `help --json` machine-readable catalog schema,
//! - single-line `--json` stdout output with zero ANSI escape sequences,
//! - valid `ax: "outcome/1"` envelopes across every command and failure path,
//! - deterministic exit codes (`0` ok, `1` error, `2` usage, `3` findings),
//! - one-line human error messages naming the concrete fix (`ouro-v2: <thing>: <problem>. Fix: <fix>.`),
//! - real end-to-end daemon lifecycle (`up` -> `status` -> `senses` -> `run-turn` -> `approvals` -> `down`).

use ouro_cli::ax::{OUTCOME_VERSION, validate_outcome};
use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_FINDINGS, EXIT_USAGE, Output, run};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn synthetic_bundle(dir: &Path) -> PathBuf {
    let root = dir.join("ax-agent.ouro");
    write(&root, ".gitignore", "state/\n");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "ax-agent",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "teams": {"enabled": true}},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "Keep promises and obey Ouro AX.");
    write(
        &root,
        "arc/obligations/obl-1.json",
        &json!({"id": "obl-1", "status": "open", "title": "Verify AX"}).to_string(),
    );
    root
}

fn call(args: &[&str]) -> Output {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    run(&owned, &mut Cursor::new(Vec::new()))
}

fn assert_single_line_json(out: &Output) -> Value {
    assert!(
        out.stderr.is_empty(),
        "--json output must write to stdout only, got stderr: {:?}",
        out.stderr
    );
    assert!(
        !out.stdout.contains('\u{1b}'),
        "output must contain zero ANSI escape codes"
    );
    let trimmed = out.stdout.trim_end_matches('\n');
    assert!(
        !trimmed.contains('\n'),
        "--json must be a single line, got:\n{trimmed}"
    );
    serde_json::from_str(trimmed).unwrap_or_else(|e| panic!("invalid JSON ({e}): {trimmed}"))
}

fn assert_valid_ax_outcome(out: &Output) -> Value {
    let v = assert_single_line_json(out);
    assert_eq!(v["ax"], OUTCOME_VERSION, "missing ax: outcome/1 in {v}");
    let errs = validate_outcome(&v);
    assert!(errs.is_empty(), "outcome/1 invalid: {errs:?}\nvalue={v}");
    v
}

fn assert_one_line_error_with_fix(out: &Output) {
    assert!(
        out.stdout.is_empty(),
        "text error must not pollute stdout: {:?}",
        out.stdout
    );
    assert!(
        !out.stderr.contains('\u{1b}'),
        "error must contain zero ANSI escape codes"
    );
    let trimmed = out.stderr.trim_end_matches('\n');
    assert!(
        !trimmed.contains('\n'),
        "error text must be exactly one line, got:\n{trimmed}"
    );
    assert!(
        trimmed.starts_with("ouro-v2: "),
        "error line must start with tool name `ouro-v2: `, got: {trimmed}"
    );
    assert!(
        trimmed.contains("Fix:"),
        "error line must name the concrete fix (`Fix:`), got: {trimmed}"
    );
}

#[test]
fn help_json_conforms_to_ouro_ax_catalog_schema() {
    let out = call(&["help", "--json"]);
    assert_eq!(out.exit, EXIT_DONE);
    let v = assert_single_line_json(&out);

    assert_eq!(v["tool"], "ouro-v2");
    assert!(v["about"].as_array().is_some_and(|a| !a.is_empty()));
    assert!(v["effects"]["private"].is_string());
    assert!(v["effects"]["others"].is_string());
    assert!(v["switches"].is_array());
    assert!(v["agents"].is_array());
    assert!(v["personOnly"].is_array());
    assert!(v["voice"].is_array());
    assert!(v["errorShape"]["error"]["message"].is_string());

    // Base exit codes 0 ok, 1 error, 2 usage, 3 findings must be numbered without gaps.
    let exits = v["exitCodes"].as_array().unwrap();
    assert_eq!(exits.len(), 4);
    for (idx, expected_name) in ["ok", "error", "usage", "findings"].iter().enumerate() {
        assert_eq!(exits[idx]["code"], json!(idx));
        assert_eq!(exits[idx]["name"], json!(expected_name));
    }

    let commands = v["commands"].as_array().unwrap();
    let required_commands = [
        "status",
        "clone",
        "up",
        "down",
        "restart",
        "cancel",
        "flight",
        "peer-board",
        "doctor",
        "auth",
        "bundle inspect",
        "migrate-arc",
        "db compact",
        "ax usage",
        "senses",
        "approvals",
        "mcp-serve",
        "acp-serve",
        "run-turn",
        "time-turns",
        "chat",
        "update",
        "rollback",
        "help",
    ];
    for name in required_commands {
        let cmd = commands
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("missing required command `{name}` in help --json"));
        assert!(
            matches!(cmd["effect"].as_str(), Some("private" | "others")),
            "command `{name}` effect must be private|others"
        );
        assert!(cmd["whoSees"].is_string(), "{name}");
        assert!(
            cmd["summary"].as_str().is_some_and(|s| !s.is_empty()),
            "{name}"
        );
        assert!(
            cmd["usage"]
                .as_str()
                .is_some_and(|s| s.starts_with("ouro-v2")),
            "{name}"
        );
        assert_eq!(cmd["inputSchema"]["type"], "object", "{name}");
        assert_eq!(cmd["inputSchema"]["additionalProperties"], false, "{name}");
        assert!(
            cmd["examples"].as_array().is_some_and(|e| !e.is_empty()),
            "{name}"
        );
    }
}

#[test]
fn compact_preview_does_not_prune_or_turn_a_restored_history_into_local_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let b = root.to_str().unwrap();
    let preview = ["db", "compact", "--bundle", b, "--dry-run", "--json"];
    let empty = call(&preview);
    assert_eq!(empty.exit, EXIT_DONE);
    assert!(!ouro_arc::bundle_db_path(&root).exists());
    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    store.append_flight_event("2020-01-01", &json!({})).unwrap();
    let session = "scheduled:task-old";
    let history =
        json!([{"role":"user","content":[{"type":"text","text":"kept private"}]}]).to_string();
    store
        .put_session_history_blob_cas(session, &history, 0)
        .unwrap();
    store
        .put_record(
            "scheduled_tasks",
            "task-old",
            &json!({
                "id":"task-old", "title":"old", "prompt":"old", "schedule":"1h",
                "enabled":false, "one_shot":true, "status":"completed", "last_run_ms":1000
            }),
        )
        .unwrap();
    store.set_machine("synthetic").unwrap();
    let out = call(&preview);
    assert_eq!(out.exit, EXIT_DONE);
    let data = &assert_valid_ax_outcome(&out)["data"];
    assert_eq!(data["would_delete_flight_events"], 0);
    assert_eq!(data["history"]["eligible"], 0);
    assert_eq!(data["history"]["protected"], 1);
    assert!(data["history"]["confirmation"].is_null());
    assert!(!out.stdout.contains("kept private"));
    assert_eq!(store.flight_events("2020-01-01").unwrap().len(), 1);
    assert_eq!(store.session_history_blob(session).unwrap(), Some(history));
    let flight = call(&[
        "db",
        "compact",
        "--bundle",
        b,
        "--dry-run",
        "--retain-days",
        "30",
        "--json",
    ]);
    let flight_data = &assert_valid_ax_outcome(&flight)["data"];
    assert_eq!(flight_data["would_delete_flight_events"], 1);
    assert!(flight_data["history"]["confirmation"].is_null());
    let mixed = call(&[
        "db",
        "compact",
        "--bundle",
        b,
        "--apply-history",
        "example",
        "--max-rows",
        "0",
        "--json",
    ]);
    assert_eq!(mixed.exit, EXIT_USAGE);
    let stale = call(&[
        "db",
        "compact",
        "--bundle",
        b,
        "--apply-history",
        "stale",
        "--json",
    ]);
    assert_ne!(stale.exit, EXIT_DONE);
    assert_eq!(store.flight_events("2020-01-01").unwrap().len(), 1);
}

#[test]
fn usage_counts_the_tool_selected_from_a_real_search() {
    use ouro_core::{ContentBlock, ModelEvent, StopReason};
    use ouro_daemon::{Daemon, TurnRequest};
    use ouro_mind::testing::ScriptedModel;
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let mut settings: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("agent.json")).unwrap()).unwrap();
    settings["desk"] = json!(false);
    write(&root, "agent.json", &settings.to_string());
    let model = ScriptedModel::new(Box::new(|req, step| {
        let call = match step {
            0 => ContentBlock::tool_use("find", "find_tools", json!({"names":["list_skills"]})),
            1 => {
                let ContentBlock::ToolResult {
                    content,
                    is_error: false,
                    ..
                } = &req.messages.last().unwrap().content[0]
                else {
                    panic!("expected a successful tool search");
                };
                let found: Value = serde_json::from_str(content).unwrap();
                let name = found["matches"][0]["name"].as_str().unwrap();
                assert_eq!(name, "list_skills");
                writeln!(std::io::stdout().lock(), "Synthetic find_tools: {content}").unwrap();
                ContentBlock::tool_use("list", name, json!({}))
            }
            _ => {
                return Ok(vec![
                    ModelEvent::TextDelta("Listed skills.".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]);
            }
        };
        Ok(vec![
            ModelEvent::Block(call),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    }));
    let daemon = Daemon::open(&root).unwrap().with_machine("synthetic");
    let report = daemon
        .run_turn(
            &TurnRequest::new("sample", "Which skills can you load?"),
            &model,
        )
        .unwrap();
    assert_eq!(report.status, "completed");
    drop(daemon);

    let bundle = root.to_str().unwrap();
    let usage = call(&["ax", "usage", "--bundle", bundle, "--json"]);
    let result = assert_valid_ax_outcome(&usage);
    let data = &result["data"];
    assert_eq!(data["searches"], 1);
    assert_eq!(data["uses_after_search"], 1);
    let selected = data["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "tool" && s["name"] == "list_skills")
        .unwrap();
    assert_eq!(selected["after_search"], 1);
    let text = call(&["ax", "usage", "--bundle", bundle]);
    assert_eq!(text.exit, EXIT_DONE);
    assert!(
        text.stdout
            .contains("searches: 1, tools used after search: 1")
    );
    writeln!(
        std::io::stdout().lock(),
        "Synthetic ouro-v2: {}",
        text.stdout.trim()
    )
    .unwrap();
    writeln!(
        std::io::stdout().lock(),
        "Synthetic ax usage row: {selected}"
    )
    .unwrap();
}

#[test]
fn every_standard_command_emits_valid_single_line_ax_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let b = root.to_str().unwrap();

    // 1. status
    let st = call(&["status", "--bundle", b, "--json"]);
    assert_eq!(st.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&st);
    assert_eq!(v["action"], "status");
    assert_eq!(v["state"], "done");

    // 2. doctor: teams is enabled and no daemon runs, so nothing answers there (red, exit 1)
    let doc = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(doc.exit, EXIT_FINDINGS);
    let v = assert_valid_ax_outcome(&doc);
    assert_eq!(v["action"], "doctor");
    assert_eq!(v["data"]["ok"], false);
    assert_eq!(v["data"]["senses"][0]["code"], "daemon_not_running");

    // 3. bundle inspect
    let insp = call(&["bundle", "inspect", "--bundle", b, "--json"]);
    assert_eq!(insp.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&insp);
    assert_eq!(v["action"], "bundle inspect");
    assert!(
        v["data"]["skills"]
            .as_array()
            .unwrap()
            .contains(&json!("skill-management"))
    );

    // 4. migrate-arc (--export --prune-stale)
    let mig = call(&[
        "migrate-arc",
        "--bundle",
        b,
        "--export",
        "--prune-stale",
        "--json",
    ]);
    assert_eq!(mig.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&mig);
    assert_eq!(v["action"], "migrate-arc");
    assert!(v["data"]["export"].is_object());

    // 4b. db compact (with populated flight_events + age/cap pruning + VACUUM)
    {
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        for i in 0..5 {
            store
                .append_flight_event("2020-01-01", &json!({"old": i}))
                .unwrap();
        }
        for i in 0..3 {
            store
                .append_flight_event("2099-01-01", &json!({"keep": i}))
                .unwrap();
        }
    }
    let cmp = call(&[
        "db",
        "compact",
        "--bundle",
        b,
        "--retain-days",
        "30",
        "--max-rows",
        "2",
        "--json",
    ]);
    assert_eq!(cmp.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&cmp);
    assert_eq!(v["action"], "db compact");
    assert_eq!(v["data"]["before_rows"], 8);
    assert_eq!(v["data"]["deleted_by_age"], 5);
    assert_eq!(v["data"]["deleted_by_cap"], 1);
    assert_eq!(v["data"]["after_rows"], 2);
    assert_eq!(v["data"]["vacuumed"], true);

    // Invalid --retain-days exits with EXIT_USAGE (2) and one-line fix.
    let bad_cmp = call(&["db", "compact", "--bundle", b, "--retain-days", "nope"]);
    assert_eq!(bad_cmp.exit, EXIT_USAGE);
    assert_one_line_error_with_fix(&bad_cmp);

    // 4c. ax usage: the live census, with declared tools nobody used at 0
    std::fs::create_dir_all(root.join("experiments")).unwrap();
    std::fs::write(
        root.join("experiments/terse-shell.json"),
        r#"{"tool":"shell","variants":{"terse":{"description":"Run a command."}}}"#,
    )
    .unwrap();
    {
        let store = std::sync::Arc::new(ouro_arc::ArcStore::open_bundle(&root).unwrap());
        let ledger = ouro_daemon::nerves::surface_usage::UsageLedger::new(store);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let shell = ouro_daemon::nerves::surface_usage::Surface {
            kind: "tool".into(),
            name: "shell".into(),
        };
        ledger.record(now, &shell, "s1", false);
        ledger.record(now + 1, &shell, "s1", true);
    }
    let plain = call(&["ax", "usage", "--bundle", b]);
    assert_eq!(plain.stdout.trim_end().lines().count(), 1);
    {
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let base = format!("model-use:{}:synthetic-1", ouro_arc::day_from_ms(now));
        for (metric, by) in [
            ("discarded_input_tokens", 11),
            ("discarded_output_tokens", 7),
            ("incomplete_discarded_usage", 1),
        ] {
            store.incr_counter(&format!("{base}:{metric}"), by).unwrap();
        }
        let base = format!("step-time:{}:turn:step", ouro_arc::day_from_ms(now));
        for (metric, by) in [
            ("count", 2),
            ("total_ms", 4_000_000),
            ("longest_ms", 3_700_000),
            ("over_10_min", 1),
            ("over_1_h", 1),
        ] {
            store.incr_counter(&format!("{base}:{metric}"), by).unwrap();
        }
    }
    let plain = call(&["ax", "usage", "--bundle", b]);
    assert_eq!(
        plain.stdout.trim_end().lines().nth(1),
        Some(
            "dropped requests to synthetic-1: 11 input, 7 output, 0 cache read and 0 cache write tokens; 1 not fully counted"
        )
    );
    assert_eq!(
        plain.stdout.lines().nth(2),
        Some(
            "turn steps: 2, 2000 s on average, 3700 s the longest; 1 of 10 minutes or more, 1 of an hour or more"
        )
    );
    assert!(plain.stdout.contains("don't add the two together"));
    let usage = call(&["ax", "usage", "--bundle", b, "--days", "7", "--json"]);
    assert_eq!(usage.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&usage);
    assert_eq!(v["action"], "ax usage");
    assert_eq!(v["data"]["days"], 7);
    assert!(v["data"]["since"].is_string(), "the first day counted: {v}");
    assert_eq!(v["data"]["step_times"][0]["longest_ms"], 3_700_000);
    assert!(v["data"]["step_times_since"].is_string() && v["data"]["step_times_note"].is_string());
    let surfaces = v["data"]["surfaces"].as_array().unwrap();
    assert_eq!(v["data"]["searches"], 0);
    assert_eq!(v["data"]["uses_after_search"], 0);
    assert!(
        surfaces
            .iter()
            .any(|s| s["name"] == "find_tools" && s["after_search"] == 0)
    );
    let shell = surfaces.iter().find(|s| s["name"] == "shell").unwrap();
    assert_eq!(
        (shell["calls"].clone(), shell["errors"].clone()),
        (json!(2), json!(1))
    );
    assert!(
        surfaces
            .iter()
            .any(|s| s["kind"] == "tool" && s["calls"] == 0),
        "declared tools nobody used must show at 0: {v}"
    );
    assert!(
        surfaces
            .iter()
            .any(|s| s["kind"] == "cli" && s["name"] == "ax-usage"),
        "CLI commands are declared surfaces too: {v}"
    );
    assert!(
        surfaces
            .iter()
            .any(|s| s["kind"] == "mcp" && s["name"] == "ouro_status" && s["calls"] == 0),
        "the tools mcp-serve offers are declared surfaces too: {v}"
    );
    for (kind, name) in [
        ("skill", "skill-management"),
        ("prompt", "instructions"),
        ("experiment", "terse-shell.control"),
        ("experiment", "terse-shell.terse"),
    ] {
        assert!(
            surfaces
                .iter()
                .any(|s| s["kind"] == kind && s["name"] == name && s["calls"] == 0),
            "{kind} {name} is a declared surface too: {v}"
        );
    }
    // With no daemon running, the CLI never writes the database to count itself.
    let compact = surfaces
        .iter()
        .find(|s| s["kind"] == "cli" && s["name"] == "db-compact")
        .unwrap();
    assert_eq!(compact["calls"], 0, "{v}");
    let bad_usage = call(&["ax", "usage", "--bundle", b, "--days", "soon"]);
    assert_eq!(bad_usage.exit, EXIT_USAGE);
    assert_one_line_error_with_fix(&bad_usage);

    // 5. senses (read, --pause, --resume)
    let sen = call(&["senses", "--bundle", b, "--json"]);
    assert_eq!(sen.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&sen);
    assert_eq!(v["data"]["paused"], false);
    let listed = call(&["senses", "--bundle", b]).stdout;
    for sense in v["data"]["senses"].as_array().unwrap() {
        let state = sense["status"].as_str().unwrap();
        assert!(listed.contains(state), "{listed}");
    }
    assert!(listed.contains("the notices it sends are on"), "{listed}");

    let paused = call(&["senses", "--bundle", b, "--pause", "--json"]);
    assert_eq!(paused.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&paused);
    assert_eq!(v["data"]["paused"], true);
    assert_eq!(v["state"], "done");
    let how = v["postcondition"]["how"].as_str().unwrap();
    assert!(how.contains("none is running"), "{how}");

    let resumed = call(&["senses", "--bundle", b, "--resume", "--json"]);
    assert_eq!(resumed.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&resumed);
    assert_eq!(v["data"]["paused"], false);

    // 6. approvals (empty list)
    let appr = call(&["approvals", "--bundle", b, "--json"]);
    assert_eq!(appr.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&appr);
    assert_eq!(v["data"]["approvals"], json!([]));

    // 7. auth (--check)
    let auth = call(&[
        "auth",
        "--bundle",
        b,
        "--provider",
        "anthropic",
        "--check",
        "--json",
    ]);
    assert_eq!(auth.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&auth);
    assert_eq!(v["action"], "auth");
    assert_eq!(v["data"]["provider"], "anthropic");

    // 8. run-turn
    let turn = call(&[
        "run-turn",
        "--bundle",
        b,
        "--synthetic",
        "--message",
        "hello ax",
        "--json",
    ]);
    assert_eq!(turn.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&turn);
    assert_eq!(v["action"], "run-turn");
    assert_eq!(v["data"]["text"], "synthetic reply: hello ax");

    // 9. chat (piped non-TTY fallback + slash commands + valid outcome/1 in --json mode)
    let chat_args: Vec<String> = [
        "chat",
        "--bundle",
        b,
        "--synthetic",
        "--session",
        "ax-repl",
        "--trust",
        "family",
        "--json",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    let chat_script = b"/status\nhello repl\n/tools\n/quit\n".to_vec();
    let chat_out = run(&chat_args, &mut Cursor::new(chat_script));
    assert_eq!(chat_out.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&chat_out);
    assert_eq!(v["action"], "chat");
    assert_eq!(v["data"]["turns"], 1);
    assert_eq!(v["data"]["commands"], 3);

    // 10. update validates --repo and --version flags deterministically with EXIT_USAGE (2)
    let bad_repo = call(&["update", "--repo", "not-a-repo", "--check"]);
    assert_eq!(bad_repo.exit, EXIT_USAGE);
    assert_one_line_error_with_fix(&bad_repo);

    let bad_ver = call(&["update", "--version", "v1-0.1.0", "--check", "--json"]);
    assert_eq!(bad_ver.exit, EXIT_USAGE);
    let v = assert_valid_ax_outcome(&bad_ver);
    assert_eq!(v["state"], "refused");
    assert_eq!(v["error"]["code"], "usage");

    let mixed = call(&[
        "update",
        "--from-main",
        "--install-dir",
        b,
        "--check",
        "--json",
    ]);
    assert_eq!(mixed.exit, EXIT_USAGE);
    assert_eq!(assert_valid_ax_outcome(&mixed)["error"]["code"], "usage");
    let unspecified = call(&["update", "--from-main"]);
    assert_eq!(unspecified.exit, EXIT_USAGE);
    assert_one_line_error_with_fix(&unspecified);
    // The lull job installs where its own program is, so it takes no other option.
    let lull = call(&["update", "--at-lull", "--check", "--json"]);
    assert_eq!(lull.exit, EXIT_USAGE);
    let v = assert_valid_ax_outcome(&lull);
    assert_eq!(v["error"]["code"], "usage");

    // 11. down (when not running -> clean idempotent outcome)
    let down = call(&["down", "--bundle", b, "--json"]);
    assert_eq!(down.exit, EXIT_DONE);
    let v = assert_valid_ax_outcome(&down);
    assert_eq!(v["data"]["was_running"], false);
}

#[test]
fn errors_follow_deterministic_exit_codes_and_one_line_fix_format() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let b = root.to_str().unwrap();

    // Unknown command with typo -> exit 2, did_you_mean suggestion, one-line Fix text & valid JSON outcome.
    let typo_text = call(&["statuz"]);
    assert_eq!(typo_text.exit, EXIT_USAGE);
    assert_one_line_error_with_fix(&typo_text);
    assert!(typo_text.stderr.contains("status"), "{}", typo_text.stderr);

    let typo_json = call(&["statuz", "--json"]);
    assert_eq!(typo_json.exit, EXIT_USAGE);
    let v = assert_valid_ax_outcome(&typo_json);
    assert_eq!(v["state"], "refused");
    assert_eq!(v["error"]["code"], "usage");
    assert_eq!(v["error"]["exit"], EXIT_USAGE);

    // Unknown flag -> exit 2, suggests closest flag.
    let bad_flag = call(&["status", "--bundel", b]);
    assert_eq!(bad_flag.exit, EXIT_USAGE);
    assert_one_line_error_with_fix(&bad_flag);
    assert!(bad_flag.stderr.contains("--bundle"), "{}", bad_flag.stderr);

    // Invalid enum value -> exit 2.
    let bad_lane = call(&[
        "run-turn",
        "--bundle",
        b,
        "--message",
        "x",
        "--lane",
        "nope",
    ]);
    assert_eq!(bad_lane.exit, EXIT_USAGE);
    assert_one_line_error_with_fix(&bad_lane);

    // Conflicting flags (--pause --resume) -> exit 2.
    let unused = call(&["senses", "--bundle", b, "--bring", "--speech-model", "none"]);
    assert_eq!(unused.exit, 2, "{unused:?}");
    assert!(
        format!("{unused:?}").contains("does not take it"),
        "{unused:?}"
    );
    let conflict = call(&["senses", "--bundle", b, "--pause", "--resume"]);
    assert_eq!(conflict.exit, EXIT_USAGE);
    assert_one_line_error_with_fix(&conflict);
    let stray = call(&["senses", "--bundle", b, "--listen", "127.0.0.1:1"]);
    assert_eq!(stray.exit, EXIT_USAGE);
    assert_one_line_error_with_fix(&stray);

    // Missing bundle -> exit 1, one-line Fix text and valid outcome/1 in JSON.
    let missing = dir.path().join("nope.ouro");
    let miss_text = call(&["status", "--bundle", missing.to_str().unwrap()]);
    assert_eq!(miss_text.exit, EXIT_ERROR);
    assert_one_line_error_with_fix(&miss_text);

    let miss_json = call(&["status", "--bundle", missing.to_str().unwrap(), "--json"]);
    assert_eq!(miss_json.exit, EXIT_ERROR);
    let v = assert_valid_ax_outcome(&miss_json);
    assert_eq!(v["state"], "failed");
    assert_eq!(v["error"]["code"], "bundle_unreadable");

    // Broken bundle -> doctor exits 3 (findings).
    let broken = dir.path().join("broken.ouro");
    write(
        &broken,
        "agent.json",
        &json!({"name": "broken"}).to_string(),
    );
    let doc = call(&["doctor", "--bundle", broken.to_str().unwrap(), "--json"]);
    assert_eq!(doc.exit, EXIT_FINDINGS);
    let v = assert_valid_ax_outcome(&doc);
    assert_eq!(v["findings"], true);
}

#[test]
fn binary_up_status_senses_run_turn_and_down_lifecycle_over_loopback_api() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let b = root.to_str().unwrap();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");
    struct DownGuard {
        exe: &'static str,
        bundle: String,
    }
    impl Drop for DownGuard {
        fn drop(&mut self) {
            let _ = Command::new(self.exe)
                .args(["down", "--bundle", &self.bundle, "--json"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _guard = DownGuard {
        exe,
        bundle: b.to_string(),
    };
    let run_bin = |args: &[&str]| {
        Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };

    // With no daemon up, `status` still answers.
    let stopped = run_bin(&["status", "--bundle", b, "--json"]);
    let stopped: Value = serde_json::from_slice(&stopped.stdout).unwrap();
    assert_eq!(stopped["data"]["daemon_running"], false, "{stopped}");

    // Start daemon with `ouro-v2 up --synthetic --json`
    let up = run_bin(&["up", "--bundle", b, "--synthetic", "--json"]);
    assert!(
        up.status.success(),
        "up failed: stdout={} stderr={}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );
    let up_json: Value = serde_json::from_slice(&up.stdout).unwrap();
    assert_eq!(up_json["ax"], OUTCOME_VERSION);
    assert!(validate_outcome(&up_json).is_empty());
    assert_eq!(up_json["data"]["already_running"], false);

    // Calling `up` again is idempotent (singleton daemon).
    let up2 = run_bin(&["up", "--bundle", b, "--synthetic", "--json"]);
    assert!(up2.status.success());
    let up2_json: Value = serde_json::from_slice(&up2.stdout).unwrap();
    assert_eq!(up2_json["data"]["already_running"], true);

    // `status` talks to the live daemon!
    let status = run_bin(&["status", "--bundle", b, "--json"]);
    assert!(status.status.success());
    let st_json: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(st_json["data"]["daemon_running"], true);

    // `run-turn` routes through the live daemon Control API!
    let turn = run_bin(&[
        "run-turn",
        "--bundle",
        b,
        "--session",
        "live-cli",
        "--message",
        "via live daemon",
        "--json",
    ]);
    assert!(turn.status.success());
    let turn_json: Value = serde_json::from_slice(&turn.stdout).unwrap();
    assert_eq!(
        turn_json["data"]["text"],
        "synthetic reply: via live daemon"
    );
    assert_eq!(turn_json["data"]["mode"], "daemon");
    let said = String::from_utf8_lossy(&turn.stderr);
    assert!(!said.contains("isn't running"), "{said}");

    // `chat` pipes cleanly through the live daemon Control API in non-TTY mode!
    let mut chat_child = Command::new(exe)
        .args([
            "chat",
            "--bundle",
            b,
            "--session",
            "live-chat",
            "--trust",
            "family",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut child_in = chat_child.stdin.take().unwrap();
        child_in
            .write_all(b"/status\nhello live chat\n/sessions\n/quit\n")
            .unwrap();
    }
    let chat_out = chat_child.wait_with_output().unwrap();
    assert!(
        chat_out.status.success(),
        "chat failed: stderr={}",
        String::from_utf8_lossy(&chat_out.stderr)
    );
    let chat_stdout = String::from_utf8_lossy(&chat_out.stdout);
    assert!(chat_stdout.contains("mode=daemon"), "{chat_stdout}");
    assert!(
        chat_stdout.contains("synthetic reply: hello live chat"),
        "{chat_stdout}"
    );
    assert!(chat_stdout.contains("live-cli"), "{chat_stdout}");
    assert!(chat_stdout.contains("goodbye."), "{chat_stdout}");

    // `senses --pause` toggles live daemon pause!
    let paused = run_bin(&["senses", "--bundle", b, "--pause", "--json"]);
    assert!(paused.status.success());
    let p_json: Value = serde_json::from_slice(&paused.stdout).unwrap();
    assert_eq!(p_json["data"]["paused"], true);
    assert_eq!(p_json["state"], "done");
    assert_eq!(p_json["postcondition"]["holds"], true);
    assert_eq!(p_json["postcondition"]["how"], "asked the running daemon");

    // A refused command counts too, for the agent it was about: named, or the one it was run in.
    // A word that isn't a command isn't kept.
    let refused = [
        &["sessions", "some-id", "extra", "--bundle", b][..],
        &["obligations", "--all", "--status", "pending"],
        &["obligations", "--limit", "201"],
        &["cofee", "--bundle", b],
        &["memory", "teapot"],
        &["help", "teapot"],
        &["teapot", "--help", "--bundle", b],
        // About another agent, or every agent, so not counted here.
        &["senses", "--agnt", "bob"],
        &["doctor", "--all", "--bogus"],
    ];
    for args in refused {
        let out = Command::new(exe).args(args).current_dir(&root).output();
        assert_eq!(out.unwrap().status.code(), Some(EXIT_USAGE), "{args:?}");
    }

    // Each command the CLI ran was counted by the live daemon, including `ax usage` itself.
    let usage = run_bin(&["ax", "usage", "--bundle", b, "--json"]);
    assert!(usage.status.success());
    let usage_json: Value = serde_json::from_slice(&usage.stdout).unwrap();
    let counted = |name: &str| {
        usage_json["data"]["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["kind"] == "cli" && s["name"] == name)
            .map(|s| s["calls"].as_u64().unwrap())
            .unwrap_or(0)
    };
    assert_eq!(counted("status"), 1, "{usage_json}");
    assert_eq!(counted("run-turn"), 1, "{usage_json}");
    assert!(counted("senses") >= 1, "{usage_json}");
    let surfaces = usage_json["data"]["surfaces"].as_array().unwrap();
    let row = |name: &str| {
        let mut rows = surfaces.iter();
        rows.find(|s| s["kind"] == "cli" && s["name"] == name)
    };
    assert_eq!(counted("doctor"), 0, "{usage_json}");
    assert_eq!(row("senses").unwrap()["errors"], 0, "{usage_json}");
    for (name, times) in [
        ("sessions", 1),
        ("obligations", 2),
        ("unknown-command", 2),
        ("help", 2),
    ] {
        let used = row(name).unwrap();
        assert_eq!(used["calls"], times, "{used}");
        assert_eq!(used["errors"], times, "{used}");
    }
    let ledger = usage_json.to_string();
    for typed in ["some-id", "cofee", "teapot"] {
        assert!(!ledger.contains(typed), "{typed}: {ledger}");
    }

    // `down` cleanly shuts down daemon and flushes snapshots!
    let down = run_bin(&["down", "--bundle", b, "--json"]);
    assert!(
        down.status.success(),
        "down failed after status was counted: stdout={} stderr={}",
        String::from_utf8_lossy(&down.stdout),
        String::from_utf8_lossy(&down.stderr)
    );
    let down_json: Value = serde_json::from_slice(&down.stdout).unwrap();
    assert_eq!(down_json["data"]["was_running"], true);
    assert!(!root.join("state/daemon.json").exists());
}

#[test]
fn status_says_in_plain_text_when_every_backup_shares_the_lanes_sign_in() {
    let says = "Every backup model of the outward lane signs in to github-copilot";
    for (backup, shared) in [("github-copilot", 1), ("anthropic", 0)] {
        let dir = tempfile::tempdir().unwrap();
        let root = synthetic_bundle(dir.path());
        let agent = json!({
            "name": "ax-agent",
            "outward": {"provider": "github-copilot", "model": "first"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "providerFallback": {"outward": [{"provider": backup, "model": "second"}]},
        });
        write(&root, "agent.json", &agent.to_string());
        let out = call(&["status", "--bundle", root.to_str().unwrap()]);
        assert_eq!(out.stdout.matches(says).count(), shared, "{}", out.stdout);
    }
}
