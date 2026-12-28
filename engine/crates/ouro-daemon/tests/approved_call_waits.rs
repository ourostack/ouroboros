//! An approval answered while its tool server is still starting, as right after the daemon
//! restarts, waits for that start instead of being spent on a tool nobody lists yet.

use ouro_core::policy::ApprovalAnswer;
use ouro_core::{CancelToken, Trust};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Re-entered by these tests: an MCP server with one tool that needs approval. While its folder
/// holds `slow`, it doesn't list the tool until `release` appears, and exits if `broken` does.
#[test]
#[ignore = "child-process helper; run by the tests below"]
fn mock_slow_server() {
    println!();
    let dir = PathBuf::from(std::env::var("MOCK_DIR").unwrap());
    for line in std::io::stdin().lock().lines() {
        let Ok(message) = serde_json::from_str::<Value>(&line.unwrap()) else {
            continue;
        };
        let Some(id) = message.get("id") else {
            continue;
        };
        let result = match message["method"].as_str().unwrap() {
            "initialize" => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock", "version": "1.0.0"},
            }),
            "tools/list" => {
                if dir.join("slow").exists() {
                    std::fs::write(dir.join("listing"), "").unwrap();
                    eventually("the test to let the server go on", || {
                        dir.join("release").exists() || dir.join("broken").exists()
                    });
                    if dir.join("broken").exists() {
                        std::process::exit(3);
                    }
                }
                json!({"tools": [{
                    "name": "poke",
                    "description": "Change something",
                    "inputSchema": {"type": "object"},
                    "annotations": {"destructiveHint": true},
                }]})
            }
            "tools/call" => {
                let mut calls = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("calls"))
                    .unwrap();
                writeln!(calls, "poke").unwrap();
                json!({"content": [{"type": "text", "text": "poked"}], "isError": false})
            }
            _ => json!({}),
        };
        println!("{}", json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
}

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn calls(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("calls")).map_or(0, |log| log.lines().count())
}

/// Asks for approval, restarts the daemon, and answers while another thread is starting the
/// server. `then` runs once the answer has been waiting a while. Returns the turn's text, or why
/// it ended.
fn approve_during_a_start(dir: &Path, then: impl FnOnce(&CancelToken)) -> String {
    let root = dir.join("mock.ouro");
    std::fs::create_dir_all(&root).unwrap();
    let args = [
        "--ignored",
        "--exact",
        "approved_call_waits::mock_slow_server",
        "--nocapture",
    ];
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "mock",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "mcpServers": {"slow_one": {
                "command": std::env::current_exe().unwrap(),
                "args": args,
                "requireApproval": true,
                "env": {"MOCK_DIR": dir},
            }}
        })
        .to_string(),
    )
    .unwrap();
    let mut req = TurnRequest::new("approval", "/tool mcp__slow_one__poke {}");
    req.trust = Trust::Own;
    let asked = Daemon::open(&root)
        .unwrap()
        .run_turn(&req, &SyntheticModel)
        .unwrap();
    let card = asked.approval.unwrap();
    let answer = ApprovalAnswer {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };

    std::fs::write(dir.join("slow"), "").unwrap();
    let mut daemon = Daemon::open(&root).unwrap();
    daemon
        .mcp_tools_mut()
        .unwrap()
        .set_timeout(Duration::from_secs(120));
    let cancel = CancelToken::new();
    std::thread::scope(|scope| {
        let servers = Arc::clone(daemon.mcp_tools());
        scope.spawn(move || servers.ensure_connected());
        eventually("the server to be starting", || dir.join("listing").exists());
        let resumed = scope
            .spawn(|| daemon.resume_with_cancel(&req, &answer, &SyntheticModel, cancel.clone()));
        std::thread::sleep(Duration::from_millis(500));
        let waited = !resumed.is_finished();
        then(&cancel);
        let text = match resumed.join().unwrap() {
            Ok(report) => report.text,
            Err(error) => error.to_string(),
        };
        // A start nobody released would hold the scope open.
        std::fs::write(dir.join("release"), "").unwrap();
        assert!(waited, "the answer didn't wait for the start: {text}");
        text
    })
}

#[test]
fn an_approval_answered_while_its_server_starts_runs_once_the_server_is_up() {
    let dir = tempfile::tempdir().unwrap();
    let text = approve_during_a_start(dir.path(), |_| {
        assert_eq!(calls(dir.path()), 0);
        std::fs::write(dir.path().join("release"), "").unwrap();
    });
    assert_eq!(calls(dir.path()), 1, "{text}");
    assert!(text.contains("poked"), "{text}");
}

#[test]
fn an_approved_call_whose_server_fails_to_start_is_refused_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let text = approve_during_a_start(dir.path(), |_| {
        std::fs::write(dir.path().join("broken"), "").unwrap();
    });
    assert_eq!(calls(dir.path()), 0, "{text}");
    assert!(
        text.contains("the `slow_one` MCP server did not start: "),
        "{text}"
    );
}

#[test]
fn stopping_the_turn_ends_the_wait_and_the_call_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    approve_during_a_start(dir.path(), |cancel| {
        assert!(!dir.path().join("release").exists());
        cancel.cancel();
    });
    assert_eq!(calls(dir.path()), 0);
}
