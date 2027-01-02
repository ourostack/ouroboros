//! `ouro-v2 desk …` in a made-up home with no Node program to be found, against a stand-in for
//! Desk's server (this test binary, entered again as [`mock_desk`]) that answers with what it was
//! asked. The admin commands are only refused here; `src/desk_admin_tests.rs` runs them.

use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_USAGE};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

const TOOLS: [&str; 10] = [
    "desk_search",
    "desk_context",
    "desk_recall",
    "desk_status",
    "desk_doctor",
    "task_create",
    "task_update",
    "task_archive",
    "track_create",
    "lesson_add",
];

#[test]
#[ignore = "child-process helper; run by the tests in this file"]
fn mock_desk() {
    // libtest has written this test's name without ending the line.
    println!();
    let which = std::env::var("MOCK_DESK").unwrap_or_default();
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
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
                "serverInfo": {"name": "desk", "version": "1.0.0"},
            }),
            "tools/list" => {
                let names = TOOLS.iter().chain(["friction_add"].iter());
                let tools: Vec<Value> = names
                    .map(|name| json!({"name": name, "inputSchema": {"type": "object"}}))
                    .collect();
                json!({"tools": tools})
            }
            "tools/call" => {
                let asked = json!([which, params["name"], params["arguments"]]);
                let refused = params["arguments"]["slug"] == "missing";
                let text = match refused {
                    true => "no task garden/missing".to_string(),
                    false => asked.to_string(),
                };
                json!({"content": [{"type": "text", "text": text}], "isError": refused})
            }
            _ => json!({}),
        };
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
        writeln!(out, "{reply}").unwrap();
        out.flush().unwrap();
    }
}

struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        let root = home.root();
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Tend the garden.").unwrap();
        let server = |which: &str| {
            json!({
                "command": std::env::current_exe().unwrap(),
                "args": ["--ignored", "--exact", "desk_cli::mock_desk", "--nocapture"],
                "env": {"MOCK_DESK": which},
            })
        };
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": "ada", "outward": lane, "inner": lane,
            "mcpServers": {"desk": server("own"), "desk-team": server("team")}});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        home
    }

    fn root(&self) -> PathBuf {
        self.0.path().join("AgentBundles/ada.ouro")
    }

    /// Exit code, stdout and stderr of `ouro-v2 <args>`.
    fn ouro(&self, args: &[&str]) -> (i32, String, String) {
        let home = self.0.path();
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("PATH", home)
            .env_remove("OURO_AGENT_HOME")
            .env_remove("OURO_TURN")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }
}

#[test]
fn each_command_asks_desk_what_the_node_program_asks() {
    let home = Home::new();
    let task = json!({"track": "garden", "slug": "fix-tap"});
    let with = |key: &str, value: Value| {
        let mut task = task.clone();
        task[key] = value;
        task
    };
    let mut done = with("status", json!("done"));
    done["evidence"] = json!({"kind": "commit", "ref": "1a2b3c4"});
    let mut done_by_pr = done.clone();
    done_by_pr["evidence"] = json!({"kind": "pr", "ref": "https://example.test/1"});
    let tasks = json!({"filters": {"kind": "task"}});
    let of_track = json!({"filters": {"kind": "task", "track": "garden"}});
    let all: &[(&[&str], &str, Value)] = &[
        (&["task", "list"], "desk_search", tasks),
        (
            &["task", "list", "--track", "garden"],
            "desk_search",
            of_track.clone(),
        ),
        (
            &["task", "new", "garden/fix-tap"],
            "task_create",
            with("title", json!("fix-tap")),
        ),
        (
            &[
                "task",
                "new",
                "fix-tap",
                "--track",
                "garden",
                "--title",
                "Fix the tap",
            ],
            "task_create",
            with("title", json!("Fix the tap")),
        ),
        (
            &["task", "done", "garden/fix-tap", "--commit", "1a2b3c4"],
            "task_update",
            done,
        ),
        (
            &[
                "task",
                "done",
                "garden/fix-tap",
                "--pr",
                "https://example.test/1",
            ],
            "task_update",
            done_by_pr,
        ),
        (
            &["task", "archive", "garden/fix-tap"],
            "task_archive",
            task.clone(),
        ),
        (
            &["task", "archive", "garden/fix-tap", "--cancelled"],
            "task_archive",
            with("outcome", json!("cancelled")),
        ),
        (
            &["task", "show", "garden/fix-tap"],
            "desk_context",
            task.clone(),
        ),
        (
            &[
                "track",
                "new",
                "garden",
                "--title",
                "Garden",
                "--scope",
                "beds; not the house",
            ],
            "track_create",
            json!({"slug": "garden", "title": "Garden", "scope": "beds; not the house"}),
        ),
        (&["track", "show", "garden"], "desk_search", of_track),
        (
            &["friction", "add", "search", "missed", "a card"],
            "friction_add",
            json!({"body": "search missed a card"}),
        ),
        (
            &[
                "lesson",
                "add",
                "water early",
                "--scope",
                "desk",
                "--topic",
                "watering",
            ],
            "lesson_add",
            json!({"scope": "desk", "topic": "watering", "body": "water early"}),
        ),
        (
            &["search", "leaking", "tap"],
            "desk_search",
            json!({"query": "leaking tap"}),
        ),
        (
            &["recall", "watering"],
            "desk_recall",
            json!({"topic": "watering"}),
        ),
        (&["status"], "desk_status", json!({})),
        (&["doctor"], "desk_doctor", json!({})),
        (&["reindex"], "desk_doctor", json!({"reindex": true})),
    ];
    for (words, tool, given) in all {
        let (exit, out, err) = home.ouro(&[&["desk"], *words, &["--agent", "ada"]].concat());
        assert_eq!(exit, EXIT_DONE, "{words:?}: {err}");
        let asked: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(asked, json!(["own", tool, given]), "{words:?}");
    }
}

#[test]
fn another_desk_is_asked_by_its_name() {
    let home = Home::new();
    let (exit, out, err) = home.ouro(&["desk", "status", "--desk", "team"]);
    assert_eq!(exit, EXIT_DONE, "{err}");
    assert!(out.starts_with(r#"["team""#), "{out}");
    let (exit, _, err) = home.ouro(&["desk", "status", "--desk", "Team/x"]);
    assert_eq!(exit, EXIT_USAGE, "{err}");
    let (exit, _, err) = home.ouro(&["desk", "status", "--desk", "attic"]);
    assert_eq!(exit, EXIT_ERROR);
    assert!(err.contains("no MCP server called `desk-attic`"), "{err}");
}

#[test]
fn what_desk_refuses_fails_under_the_commands_own_name() {
    let home = Home::new();
    let (exit, out, _) = home.ouro(&["desk", "task", "show", "garden/missing", "--json"]);
    assert_eq!(exit, EXIT_ERROR);
    let said: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(said["command"], "desk task show");
    assert_eq!(said["error"]["problem"], "no task garden/missing");
}

#[test]
fn a_line_that_is_missing_something_says_what_before_desk_starts() {
    let home = Home::new();
    for args in [
        &["desk", "task", "show", "fix-tap"][..],
        &["desk", "task", "show", "a/b/c"],
        &["desk", "task", "new", "fix-tap"],
        &["desk", "task", "new", "garden/fix-tap", "--track", "garden"],
        &["desk", "task", "done", "garden/fix-tap"],
        &[
            "desk",
            "task",
            "done",
            "garden/fix-tap",
            "--pr",
            "u",
            "--commit",
            "c",
        ],
        &["desk", "track", "new", "garden"],
        &["desk", "lesson", "add", "water early"],
        &["desk", "search"],
        &["desk", "status", "now"],
        &["desk", "invite"],
        &["desk", "invite", "--name", "Ada", "--account", "acct-1"],
        &["desk", "access", "acct-1", "maybe"],
        &["desk", "access", "../acct-1", "on"],
        &["desk", "delete-account", "acct-1"],
        &["desk", "delete-account", "acct-1", "--yes=false"],
    ] {
        let (exit, out, err) = home.ouro(args);
        assert_eq!(exit, EXIT_USAGE, "{args:?}: {out}{err}");
        assert!(err.contains("Fix:"), "{err}");
    }
    let (_, _, err) = home.ouro(&["desk", "delete-account", "acct-1"]);
    assert!(
        err.contains("cannot be undone") && err.contains("--yes"),
        "{err}"
    );
}

/// They reach no gateway either: a wrong one is refused before anything is sent.
#[test]
fn the_admin_commands_need_no_agent() {
    let empty = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["desk", "delete-account", "acct-1", "--yes", "--gateway"])
        .arg("https://desk.example.invalid")
        .current_dir(empty.path())
        .env("HOME", empty.path())
        .env("USERPROFILE", empty.path())
        .env("PATH", empty.path())
        .env_remove("OURO_AGENT_HOME")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(EXIT_ERROR), "{err}");
    assert!(err.contains("--trust-gateway"), "{err}");
}

#[test]
fn a_group_lists_its_own_commands() {
    let home = Home::new();
    let (exit, out, _) = home.ouro(&["help", "desk", "task"]);
    assert_eq!(exit, EXIT_DONE);
    assert!(
        out.contains("desk task archive") && !out.contains("desk recall"),
        "{out}"
    );
    let (_, out, _) = home.ouro(&["desk", "--help"]);
    assert!(
        out.contains("desk delete-account  As a Hosted Desk admin"),
        "{out}"
    );
}
