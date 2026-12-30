//! An approval answered while its tool server is still starting, as right after the daemon
//! restarts, waits for that start instead of being spent on a tool nobody lists yet.

use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    StopReason, Trust,
};
use ouro_daemon::{
    ControlConfig, ControlServer, Daemon, DaemonTurnRunner, SyntheticModel, TurnRequest,
};
use ouro_mind::LaneName;
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRunner};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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

fn runner(daemon: &Arc<Daemon>, model: Arc<dyn ModelExecutor>) -> DaemonTurnRunner {
    DaemonTurnRunner::new(Arc::clone(daemon), model, LaneName::Outward)
}

/// Starts a sub-agent once the approved call has answered, and keeps the tools it was offered.
#[derive(Default)]
struct Spawns(Mutex<Option<Vec<String>>>);

impl ModelExecutor for Spawns {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let seen = format!("{:?}", request.messages);
        let events = if !seen.contains("poked") {
            let offered = request.tools.iter().map(|t| t.name.clone()).collect();
            *self.0.lock().unwrap() = Some(offered);
            vec![
                ModelEvent::TextDelta("Done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        } else if !seen.contains("Look into it") {
            let input = json!({"task": "Look into it."});
            vec![
                ModelEvent::Block(ContentBlock::tool_use("s", "subagent_spawn", input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            eventually("the sub-agent", || self.0.lock().unwrap().is_some());
            vec![
                ModelEvent::TextDelta("All done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Asks for approval, restarts the daemon, and answers while another thread is starting the
/// server. `then` runs once the answer has been waiting a while. Returns the turn's reply, how
/// long it took after `then`, and the answer.
fn approve_during_a_start(
    dir: &Path,
    then: impl FnOnce(&Arc<Daemon>, &CancelToken),
) -> (TurnReply, Duration, ApprovalDecision) {
    approve_with(dir, Arc::new(SyntheticModel), then)
}

/// [`approve_during_a_start`], with the `model` that goes on after the call.
fn approve_with(
    dir: &Path,
    model: Arc<dyn ModelExecutor>,
    then: impl FnOnce(&Arc<Daemon>, &CancelToken),
) -> (TurnReply, Duration, ApprovalDecision) {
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
    let answer = ApprovalDecision {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
        sender: None,
        group: None,
        reply_to: None,
    };

    std::fs::write(dir.join("slow"), "").unwrap();
    let mut daemon = Daemon::open(&root).unwrap();
    daemon
        .mcp_tools_mut()
        .unwrap()
        .set_timeout(Duration::from_secs(120));
    let daemon = Arc::new(daemon);
    let cancel = CancelToken::new();
    let (reply, took) = std::thread::scope(|scope| {
        scope.spawn(|| daemon.mcp_tools().ensure_connected());
        eventually("the server to be starting", || dir.join("listing").exists());
        let resumed = scope.spawn(|| runner(&daemon, model).resume("approval", &answer, &cancel));
        std::thread::sleep(Duration::from_millis(500));
        let waited = !resumed.is_finished();
        let since = Instant::now();
        then(&daemon, &cancel);
        let reply = resumed.join().unwrap();
        let took = since.elapsed();
        // A start nobody released would hold the scope open.
        std::fs::write(dir.join("release"), "").unwrap();
        assert!(waited, "the answer didn't wait for the start: {reply:?}");
        (reply, took)
    });
    (reply, took, answer)
}

#[test]
fn an_approval_answered_while_its_server_starts_runs_once_the_server_is_up() {
    let dir = tempfile::tempdir().unwrap();
    let (reply, ..) = approve_during_a_start(dir.path(), |_, _| {
        assert_eq!(calls(dir.path()), 0);
        std::fs::write(dir.path().join("release"), "").unwrap();
    });
    assert_eq!(calls(dir.path()), 1, "{reply:?}");
    assert!(
        matches!(&reply, TurnReply::Text(text) if text.contains("poked")),
        "{reply:?}"
    );
}

#[test]
fn a_message_that_comes_while_an_approved_calls_server_starts_is_answered_first() {
    let dir = tempfile::tempdir().unwrap();
    let (reply, ..) = approve_during_a_start(dir.path(), |daemon, _| {
        let mut hello = TurnRequest::new("approval", "hello");
        hello.trust = Trust::Own;
        let (tell, told) = std::sync::mpsc::channel();
        let daemon = Arc::clone(daemon);
        std::thread::spawn(move || {
            let answer = daemon.run_turn(&hello, &SyntheticModel);
            let _ = tell.send(answer.map(|report| report.text));
        });
        // The mock holds its start for 60 seconds, so an answer before that didn't wait for it.
        let answer = told.recv_timeout(Duration::from_secs(40));
        assert!(matches!(&answer, Ok(Ok(_))), "{answer:?}");
        assert_eq!(calls(dir.path()), 0);
        std::fs::write(dir.path().join("release"), "").unwrap();
    });
    assert_eq!(calls(dir.path()), 1, "{reply:?}");
}

#[test]
fn a_sub_agent_started_after_the_wait_has_the_servers_tools() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(Spawns::default());
    let (reply, ..) = approve_with(dir.path(), model.clone(), |_, _| {
        std::fs::write(dir.path().join("release"), "").unwrap();
    });
    let offered = model.0.lock().unwrap().clone();
    let offered = offered.unwrap_or_else(|| panic!("no sub-agent ran: {reply:?}"));
    assert!(
        offered.iter().any(|t| t == "mcp__slow_one__poke"),
        "{offered:?}"
    );
}

#[test]
fn an_approved_call_whose_server_fails_to_start_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (reply, ..) = approve_during_a_start(dir.path(), |_, _| {
        std::fs::write(dir.path().join("broken"), "").unwrap();
    });
    assert_eq!(calls(dir.path()), 0, "{reply:?}");
    let refused = "`mcp__slow_one__poke` did not run: the `slow_one` MCP server did not start: ";
    assert!(
        matches!(&reply, TurnReply::Text(text) if text.contains(refused)),
        "{reply:?}"
    );
}

#[test]
fn cancelling_the_turn_ends_the_wait_and_the_call_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let (reply, took, _) = approve_during_a_start(dir.path(), |_, cancel| cancel.cancel());
    assert_eq!(calls(dir.path()), 0, "{reply:?}");
    // The mock gives up after 60 seconds, which would end the wait too.
    assert!(took < Duration::from_secs(30), "took {took:?}");
}

#[test]
fn an_answer_the_daemon_stops_under_is_kept_for_the_next_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let (reply, _, answer) = approve_during_a_start(dir.path(), |daemon, _| {
        ControlServer::start(
            Arc::clone(daemon),
            Arc::new(SyntheticModel),
            None,
            ControlConfig::default(),
        )
        .unwrap()
        .shutdown();
    });
    assert_eq!(reply, TurnReply::Deferred);
    assert_eq!(calls(dir.path()), 0);

    let next = Arc::new(Daemon::open(dir.path().join("mock.ouro")).unwrap());
    let reply =
        runner(&next, Arc::new(SyntheticModel)).resume("approval", &answer, &CancelToken::new());
    assert_eq!(calls(dir.path()), 1, "{reply:?}");
}
