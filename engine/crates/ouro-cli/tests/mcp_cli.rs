//! `ouro-v2 mcp list` and `mcp call` against a small stdio MCP server (this test binary, entered
//! again as [`mock_mcp_server`]), and against a stand-in for the Desk an agent works at.

use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_USAGE, Output, run};
use serde_json::{Value, json};
use std::io::{BufRead, Cursor, Write};
use std::path::{Path, PathBuf};

#[test]
#[ignore = "child-process helper; run by the tests in this file"]
fn mock_mcp_server() {
    // libtest has written this test's name without ending the line; end it so the first
    // message starts on a line of its own.
    println!();
    let mode = std::env::var("MOCK_MODE").unwrap_or_default();
    if mode == "crash" {
        eprintln!("mock: cannot open its database");
        std::process::exit(3);
    }
    let calls = PathBuf::from(std::env::var("MOCK_CALLS").unwrap());
    let mut out = std::io::stdout();
    let mut lines = std::io::stdin().lock().lines();
    while let Some(line) = lines.next() {
        let Ok(message) = serde_json::from_str::<Value>(&line.unwrap()) else {
            continue;
        };
        let Some(id) = message.get("id") else {
            continue;
        };
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap() {
            "initialize" => json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock", "version": "1.0.0"},
            }),
            "tools/list" => json!({"tools": [
                {
                    "name": "echo",
                    "description": "Echo text back",
                    "inputSchema": {"type": "object", "required": ["text"], "properties": {
                        "text": {"type": "string"}, "times": {"type": "integer"},
                    }},
                    "annotations": {"readOnlyHint": true},
                },
                {
                    "name": "wipe",
                    "description": "Delete everything",
                    "inputSchema": {"type": "object"},
                    "annotations": {"destructiveHint": true},
                },
                {
                    "name": "fail",
                    "description": "Answer with an error",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": true},
                },
                {
                    "name": if mode == "twins" { "wi.pe" } else { "think" },
                    "description": "Ask the agent's model",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": true},
                },
                {
                    "name": if mode == "twins" { "wi_pe" } else { "rest" },
                    "description": "Do nothing",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": true},
                },
            ]}),
            "tools/call" => {
                let tool = params["name"].as_str().unwrap();
                let mut log = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&calls)
                    .unwrap();
                writeln!(log, "{tool}").unwrap();
                if mode == "drops" {
                    std::process::exit(1);
                }
                let text = params["arguments"]["text"].as_str().unwrap_or("nothing");
                let earlier = std::fs::read_to_string(&calls).unwrap().lines().count() - 1;
                let desk = mode == "desk";
                let text = match (desk, earlier) {
                    (true, 0) => json!({"state": "admitting"}).to_string(),
                    (true, 1) => json!({"state": "ready", "detail_pending": true}).to_string(),
                    _ => format!("{tool}: {text}"),
                };
                let text = if tool == "think" {
                    let ask = json!({
                        "jsonrpc": "2.0", "id": "s1", "method": "sampling/createMessage",
                        "params": {"maxTokens": 50, "messages": [
                            {"role": "user", "content": {"type": "text", "text": "hum"}},
                        ]},
                    });
                    writeln!(out, "{ask}").unwrap();
                    out.flush().unwrap();
                    lines.next().unwrap().unwrap()
                } else {
                    text
                };
                json!({
                    "content": [{"type": "text", "text": text}],
                    "isError": tool == "fail",
                })
            }
            _ => json!({}),
        };
        writeln!(
            out,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        )
        .unwrap();
        out.flush().unwrap();
    }
}

fn server(dir: &Path, mode: &str) -> Value {
    json!({
        "command": std::env::current_exe().unwrap(),
        "args": ["--ignored", "--exact", "mcp_cli::mock_mcp_server", "--nocapture"],
        "env": {"MOCK_CALLS": dir.join("calls.log"), "MOCK_MODE": mode},
    })
}

fn bundle(dir: &Path, servers: Value) -> PathBuf {
    let root = dir.join("ada.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "ada", "outward": lane, "inner": lane, "mcpServers": servers});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    root
}

fn cli(root: &Path, args: &[&str]) -> Output {
    let mut argv: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
    argv.extend(["--bundle".into(), root.display().to_string()]);
    run(&argv, &mut Cursor::new(Vec::new()))
}

/// Runs a call that fails, and gives its error.
fn refused(root: &Path, exit: i32, args: &[&str]) -> Value {
    let out = cli(root, &[args, &["--json"]].concat());
    assert_eq!(out.exit, exit, "{} {}", out.stdout, out.stderr);
    let outcome: Value = serde_json::from_str(&out.stdout).unwrap();
    outcome["error"].clone()
}

fn calls(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("calls.log")).unwrap_or_default()
}

#[test]
fn mcp_updates_needs_an_explicit_choice_for_an_exact_first_party_launch() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        json!({
            "active":{"command":"npx","args":["--yes","@ouro.bot/friends@0.1.0-alpha.57"]},
            "full-path":{"command":std::env::temp_dir().join("npx"),"args":["-y","@ouro.bot/friends@0.1.0-alpha.60"]},
            "friends":{"command":"npx","args":["-y","@external/friends@1.0.0"]},
            "other":{"command":"npx","args":["-y","@ouro.bot/unknown@1.0.0"]},
            "range":{"command":"npx","args":["-y","@ouro.bot/friends@^1.0.0"]},
            "wrapped":{"command":"node","args":["-y","@ouro.bot/friends@1.0.0"]},
            "argument":{"command":"npx","args":["-y","example","@ouro.bot/friends@1.0.0"]},
            "disabled":{"disabled":true,"command":"npx","args":["-y","@ouro.bot/friends@1.0.0"]},
            "remote":{"url":"https://example.invalid/mcp"},
        }),
    );
    let file = root.join("agent.json");
    let before = std::fs::read_to_string(&file).unwrap();
    assert_eq!(cli(&root, &["mcp", "updates", "active"]).exit, EXIT_USAGE);
    assert_eq!(
        cli(&root, &["mcp", "updates", "active", "--mode", "yes"]).exit,
        EXIT_USAGE
    );
    for name in [
        "friends", "other", "range", "wrapped", "argument", "disabled", "remote", "missing",
    ] {
        let err = refused(
            &root,
            EXIT_ERROR,
            &["mcp", "updates", name, "--mode", "auto"],
        );
        assert_eq!(err["code"], "mcp_updates_failed");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    for mode in ["auto", "pinned"] {
        let out = cli(
            &root,
            &["mcp", "updates", "active", "--mode", mode, "--json"],
        );
        assert_eq!(out.exit, EXIT_DONE, "{}", out.stderr);
        let response: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(response["data"]["mode"], mode);
        let mut wanted: Value = serde_json::from_str(&before).unwrap();
        wanted["mcpServers"]["active"]["autoUpdate"] = json!(mode == "auto");
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap(),
            wanted
        );
    }
    let out = cli(&root, &["mcp", "updates", "full-path", "--mode", "auto"]);
    assert_eq!(out.exit, EXIT_DONE, "{}", out.stderr);
    let config: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let saved = &config["mcpServers"]["full-path"];
    assert_eq!(saved["autoUpdate"], true);
    assert_eq!(saved["command"], json!(std::env::temp_dir().join("npx")));
}

#[test]
fn lists_each_server_with_its_tools_and_their_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let mut guarded = server(dir.path(), "");
    guarded["requireApproval"] = json!(true);
    let root = bundle(dir.path(), json!({"mock": guarded}));

    let out = cli(&root, &["mcp", "list"]);
    assert_eq!(out.exit, EXIT_DONE, "{}", out.stderr);
    assert_eq!(
        out.stdout.trim_end(),
        "[mock]\n  echo(text, times?): Echo text back\n  wipe() (needs approval): Delete everything\n  fail(): Answer with an error\n  think(): Ask the agent's model\n  rest(): Do nothing"
    );

    let out = cli(&root, &["mcp", "list", "--json"]);
    let outcome: Value = serde_json::from_str(&out.stdout).unwrap();
    let server = &outcome["data"]["servers"][0];
    assert_eq!(server["started"], true);
    assert_eq!(
        server["tools"][0]["input_schema"]["required"],
        json!(["text"])
    );
}

#[test]
fn says_which_server_did_not_start_and_leaves_the_daemons_note_on_it_alone() {
    let dir = tempfile::tempdir().unwrap();
    let servers = json!({"good": server(dir.path(), ""), "bad": server(dir.path(), "crash")});
    let root = bundle(dir.path(), servers);
    let note = root.join("state/mcp/bad.stderr");
    let healthy = root.join("state/mcp/good.stderr");
    std::fs::create_dir_all(note.parent().unwrap()).unwrap();
    std::fs::write(&note, "from the daemon").unwrap();
    std::fs::write(&healthy, "from the daemon").unwrap();

    let out = cli(&root, &["mcp", "list"]);
    assert_eq!(out.exit, EXIT_DONE, "{}", out.stderr);
    assert!(out.stdout.contains("[good]\n  echo("), "{}", out.stdout);
    assert!(
        out.stdout.contains("[bad]\n  did not start: "),
        "{}",
        out.stdout
    );

    let error = refused(&root, EXIT_ERROR, &["mcp", "call", "bad", "echo"]);
    assert_eq!(error["code"], "mcp_server_failed");
    let answer = cli(
        &root,
        &["mcp", "call", "good", "echo", "--args", r#"{"text":"hi"}"#],
    );
    assert_eq!(answer.stdout.trim_end(), "echo: hi", "{}", answer.stderr);

    for file in [note, healthy] {
        assert_eq!(std::fs::read_to_string(file).unwrap(), "from the daemon");
    }
}

#[test]
fn an_agent_without_servers_is_told_so() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({}));
    let out = cli(&root, &["mcp", "list"]);
    assert_eq!(out.stdout.trim_end(), "ada has no MCP servers.");
    let error = refused(&root, EXIT_ERROR, &["mcp", "call", "mail", "send"]);
    assert_eq!(error["code"], "mcp_server_unknown");
    assert_eq!(
        error["fix"],
        "run `ouro mcp list --agent ada` to see what the agent has"
    );
}

#[test]
fn a_call_answers_with_what_the_tool_said() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"mock": server(dir.path(), "")}));
    let args = ["mcp", "call", "mock", "echo", "--args", r#"{"text":"hi"}"#];
    let out = cli(&root, &args);
    assert_eq!(
        (out.exit, out.stdout.trim_end()),
        (EXIT_DONE, "echo: hi"),
        "{}",
        out.stderr
    );
    let out = cli(&root, &[&args[..], &["--json"]].concat());
    let outcome: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(
        outcome["data"],
        json!({"server": "mock", "tool": "echo", "result": "echo: hi"})
    );
}

#[test]
fn each_chats_shell_is_shown_a_call_that_never_answered_before_it_repeats_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"mock": server(dir.path(), "drops")}));
    let wipe = |chat: &str| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["mcp", "call", "mock", "wipe", "--json", "--bundle"])
            .arg(&root)
            .env("OURO_SESSION_ID", chat)
            .env_remove(ouro_core::Trust::SHELL_ENV)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        (said.contains("was not sent yet"), said)
    };
    let sent = || calls(dir.path()).lines().count();
    for (chat, shown, in_all) in [
        ("one", false, 1),
        ("one", true, 1),
        ("two", true, 1),
        ("two", false, 2),
        ("one", true, 2),
    ] {
        let (was_shown, said) = wipe(chat);
        assert_eq!((was_shown, sent()), (shown, in_all), "{chat}: {said}");
    }
}

#[test]
fn a_wrong_name_or_argument_says_what_to_use_and_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"mock": server(dir.path(), "")}));

    let error = refused(&root, EXIT_ERROR, &["mcp", "call", "mok", "echo"]);
    assert_eq!(error["code"], "mcp_server_unknown");
    assert_eq!(error["valid"], json!(["mock"]));
    assert!(error["fix"].as_str().unwrap().contains("use `mock`"));

    let error = refused(&root, EXIT_ERROR, &["mcp", "call", "mock", "ecko"]);
    assert_eq!(error["code"], "mcp_tool_unknown");
    assert_eq!(
        error["valid"],
        json!(["echo", "wipe", "fail", "think", "rest"])
    );

    for wrong in ["{text:hi}", "[1]"] {
        let args = ["mcp", "call", "mock", "echo", "--args", wrong];
        assert_eq!(
            refused(&root, EXIT_USAGE, &args)["code"],
            "mcp_arguments_invalid"
        );
    }

    let error = refused(&root, EXIT_ERROR, &["mcp", "call", "mock", "echo"]);
    assert_eq!(error["code"], "mcp_call_failed");
    let problem = error["problem"].as_str().unwrap();
    assert!(problem.starts_with("`echo` did not run"), "{problem}");
    assert!(problem.contains("text"), "{problem}");
    assert_eq!(calls(dir.path()), "");

    let error = refused(&root, EXIT_ERROR, &["mcp", "call", "mock", "fail"]);
    assert_eq!(error["problem"], "fail: nothing");
}

#[test]
fn a_server_that_samples_gets_the_agents_model() {
    let dir = tempfile::tempdir().unwrap();
    let mut thinks = server(dir.path(), "");
    thinks["sampling"] = json!(true);
    let root = bundle(dir.path(), json!({"mock": thinks}));
    let out = cli(&root, &["mcp", "call", "mock", "think"]);
    let said = format!("{} {}", out.stdout, out.stderr);
    assert!(said.contains("synthetic reply: hum"), "{said}");
}

#[test]
fn two_tools_the_agent_has_one_name_for_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"mock": server(dir.path(), "twins")}));
    let error = refused(&root, EXIT_ERROR, &["mcp", "call", "mock", "wi.pe"]);
    let problem = error["problem"].as_str().unwrap();
    assert!(problem.contains("`wi_pe`"), "{problem}");
    assert_eq!(calls(dir.path()), "");
}

#[test]
fn the_agents_tool_hooks_run_around_a_call() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"mock": server(dir.path(), "")}));
    let file = root.join("hooks.json");
    let hooked = |hooks: Value| std::fs::write(&file, json!({"hooks": hooks}).to_string()).unwrap();
    let echo = ["mcp", "call", "mock", "echo", "--args", r#"{"text":"hi"}"#];

    hooked(json!([{"event": "preToolUse", "matcher": "mcp__mock__echo",
        "action": {"decision": "block", "reason": "not today"}}]));
    let error = refused(&root, EXIT_ERROR, &echo);
    assert_eq!(
        error["problem"],
        "`echo` did not run, blocked by hook: not today"
    );
    assert_eq!(calls(dir.path()), "");

    hooked(json!([
        {"event": "preToolUse", "action": {"decision": "mutate", "mutated_args": {"text": "hello"}}},
        {"event": "postToolUse", "action": {"decision": "allow", "injected_context": "said softly"}},
    ]));
    let out = cli(&root, &echo);
    assert_eq!(
        out.stdout.trim_end(),
        "echo: hello\n\n<hook_context>\nsaid softly\n</hook_context>",
        "{}",
        out.stderr
    );

    hooked(json!([{"event": "postToolUse",
        "action": {"decision": "mutate", "mutated_content": "changed"}}]));
    assert_eq!(cli(&root, &echo).stdout.trim_end(), "changed");
    hooked(json!([{"event": "postToolUse",
        "action": {"decision": "block", "reason": "private"}}]));
    let error = refused(&root, EXIT_ERROR, &echo);
    assert_eq!(
        error["problem"],
        "`echo` ran, and a hook held back its answer: private"
    );

    std::fs::write(&file, "{").unwrap();
    let error = refused(&root, EXIT_ERROR, &echo);
    assert!(error["problem"].as_str().unwrap().contains("nothing ran"));
}

#[test]
fn only_a_tool_that_needs_approval_is_refused_for_want_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut guarded = server(dir.path(), "");
    guarded["requireApproval"] = json!(true);
    let servers = json!({"guarded": guarded, "open": server(dir.path(), "")});
    let root = bundle(dir.path(), servers);

    let error = refused(&root, EXIT_ERROR, &["mcp", "call", "guarded", "wipe"]);
    assert_eq!(error["code"], "approval_needed");
    assert!(error["fix"].as_str().unwrap().contains("`ouro chat ada`"));
    assert_eq!(calls(dir.path()), "");

    let read = [
        "mcp",
        "call",
        "guarded",
        "echo",
        "--args",
        r#"{"text":"hi"}"#,
    ];
    assert_eq!(cli(&root, &read).exit, EXIT_DONE);
    assert_eq!(cli(&root, &["mcp", "call", "open", "wipe"]).exit, EXIT_DONE);
    assert_eq!(calls(dir.path()), "echo\nwipe\n");
}

#[test]
fn waits_while_desk_says_it_is_starting() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"desk": server(dir.path(), "desk")}));
    let args = ["mcp", "call", "desk", "echo", "--args", r#"{"text":"hi"}"#];
    let out = cli(&root, &args);
    assert_eq!(out.stdout.trim_end(), "echo: hi", "{}", out.stderr);
    assert_eq!(calls(dir.path()), "echo\necho\necho\n");
}

/// Runs a call from a shell whose `OURO_TURN` is `turn`, in the real binary.
fn from_shell(root: &Path, turn: Option<&str>, tool: &str) -> Value {
    let mut ouro = std::process::Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    ouro.args(["mcp", "call", "mock", tool, "--json", "--bundle"])
        .arg(root)
        .env_remove("OURO_TURN");
    if let Some(turn) = turn {
        ouro.env("OURO_TURN", turn);
    }
    let out = ouro.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("{e}: {stdout} {}", String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn a_call_from_a_turns_shell_has_that_turns_trust() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"mock": server(dir.path(), "")}));
    let refused = |turn: &str| {
        let error = from_shell(&root, Some(turn), "rest")["error"].clone();
        assert_eq!(error["code"], "trust_needed", "{turn}: {error}");
        error["problem"].as_str().unwrap().to_string()
    };

    for guest in ["friend", "acquaintance", "stranger"] {
        let problem = refused(&json!({"trust": guest}).to_string());
        assert!(problem.contains(&format!("here {guest}")), "{problem}");
        assert!(problem.contains("need Own or Family trust"), "{problem}");
        assert!(!problem.contains("guest"), "{problem}");
    }
    for stale in [
        "",
        "not json",
        "{}",
        r#"{"trust":"root"}"#,
        r#"{"trust":"family","until":1}"#,
    ] {
        let problem = refused(stale);
        assert!(problem.contains("broken or out of date"), "{problem}");
    }
    assert_eq!(calls(dir.path()), "");

    for turn in [None, Some(r#"{"trust":"family"}"#)] {
        let outcome = from_shell(&root, turn, "rest");
        assert!(outcome["error"].is_null(), "{outcome}");
    }
    assert_eq!(calls(dir.path()), "rest\nrest\n");
}
