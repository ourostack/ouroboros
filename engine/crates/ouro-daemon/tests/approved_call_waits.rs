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

/// Re-entered by these tests: an MCP server with one tool that needs approval and one that only
/// reads. While its folder holds `slow`, it doesn't list them until `release` appears, and exits if `broken` does.
/// The one running when `leave` appears takes that file away and exits.
#[test]
#[ignore = "child-process helper; run by the tests below"]
fn mock_slow_server() {
    println!();
    let dir = PathBuf::from(std::env::var("MOCK_DIR").unwrap());
    let leave = dir.join("leave");
    std::thread::spawn(move || {
        loop {
            if std::fs::remove_file(&leave).is_ok() {
                std::process::exit(0);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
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
                }, {
                    "name": "look",
                    "description": "Read something",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": true},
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

/// How long the mock may take to start. It gives up by itself after 60 seconds.
const START: Duration = Duration::from_secs(120);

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

/// Answers in words, and keeps what it was last asked.
#[derive(Default)]
struct Hears(Mutex<String>);

impl ModelExecutor for Hears {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        *self.0.lock().unwrap() = format!("{:?}", request.messages);
        let events = [
            ModelEvent::TextDelta("Here's your answer.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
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
    approve_with(dir, Arc::new(SyntheticModel), START, then)
}

/// [`approve_during_a_start`], with the `model` that goes on after the call, and how long a turn
/// waits for a server.
fn approve_with(
    dir: &Path,
    model: Arc<dyn ModelExecutor>,
    turn_wait: Duration,
    then: impl FnOnce(&Arc<Daemon>, &CancelToken),
) -> (TurnReply, Duration, ApprovalDecision) {
    let answer = asked(dir);
    std::fs::write(dir.join("slow"), "").unwrap();
    let daemon = restarted(dir, turn_wait);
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

/// A daemon on the bundle [`asked`] made.
fn restarted(dir: &Path, turn_wait: Duration) -> Arc<Daemon> {
    let mut daemon = Daemon::open(dir.join("mock.ouro")).unwrap();
    let servers = daemon.mcp_tools_mut().unwrap();
    servers.set_timeout(START);
    servers.set_turn_wait(turn_wait);
    Arc::new(daemon)
}

/// Asks for approval of a call in a new bundle, and returns the yes to it.
fn asked(dir: &Path) -> ApprovalDecision {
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
    ApprovalDecision {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
        sender: None,
        group: None,
        reply_to: None,
    }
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
fn an_approval_answered_after_its_server_went_away_waits_for_the_restart() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let answer = asked(dir);
    let daemon = restarted(dir, Duration::from_millis(100));
    let up = || daemon.mcp_tools().status_snapshot()["servers"][0]["connected"] == true;
    daemon.mcp_tools().ensure_connected();
    eventually("the first start", up);
    std::fs::write(dir.join("slow"), "").unwrap();
    std::fs::write(dir.join("leave"), "").unwrap();
    eventually("the server to go away", || !up());

    let model = Arc::new(SyntheticModel);
    let cancel = CancelToken::new();
    let reply = std::thread::scope(|scope| {
        let resumed = scope.spawn(|| runner(&daemon, model).resume("approval", &answer, &cancel));
        eventually("the restart", || {
            dir.join("listing").exists() || resumed.is_finished()
        });
        // Longer than a turn waits for a server.
        std::thread::sleep(Duration::from_millis(500));
        let waited = !resumed.is_finished();
        std::fs::write(dir.join("release"), "").unwrap();
        let reply = resumed.join().unwrap();
        assert!(waited, "the answer didn't wait for the restart: {reply:?}");
        reply
    });
    assert_eq!(calls(dir), 1, "{reply:?}");
}

#[test]
fn a_message_that_comes_during_a_long_start_is_answered_without_waiting_for_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(Hears::default());
    let turn_wait = Duration::from_millis(100);
    let (reply, took, _) = approve_with(dir.path(), model.clone(), turn_wait, |_, cancel| {
        cancel.steer("What time is lunch?");
    });
    // The mock gives up after 60 seconds, which would end the wait too.
    assert!(took < Duration::from_secs(30), "took {took:?}");
    assert_eq!(calls(dir.path()), 0);
    assert!(
        matches!(&reply, TurnReply::Text(text) if text.contains("Here's your answer.")),
        "{reply:?}"
    );
    let heard = model.0.lock().unwrap().clone();
    assert!(heard.contains("What time is lunch?"), "{heard}");
    assert!(
        heard.contains("the `slow_one` MCP server is still starting"),
        "{heard}"
    );
}

#[test]
fn a_message_that_comes_early_in_the_wait_does_not_cost_the_approval() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(Hears::default());
    let (reply, ..) = approve_with(dir.path(), model.clone(), START, |_, cancel| {
        cancel.steer("Thanks!");
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(dir.path().join("release"), "").unwrap();
    });
    assert_eq!(calls(dir.path()), 1, "{reply:?}");
    let heard = model.0.lock().unwrap().clone();
    assert!(
        heard.contains("Thanks!") && heard.contains("poked"),
        "{heard}"
    );
}

#[test]
fn a_message_run_as_its_own_turn_during_the_wait_does_not_lose_the_approved_call() {
    let dir = tempfile::tempdir().unwrap();
    let (reply, ..) = approve_during_a_start(dir.path(), |daemon, _| {
        let mut hello = TurnRequest::new("approval", "hello");
        hello.trust = Trust::Own;
        let daemon = Arc::clone(daemon);
        std::thread::spawn(move || daemon.run_turn(&hello, &SyntheticModel));
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(dir.path().join("release"), "").unwrap();
    });
    assert_eq!(calls(dir.path()), 1, "{reply:?}");
}

#[test]
fn a_sub_agent_started_after_the_wait_has_the_servers_tools() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(Spawns::default());
    let (reply, ..) = approve_with(dir.path(), model.clone(), START, |_, _| {
        std::fs::write(dir.path().join("release"), "").unwrap();
    });
    let offered = model.0.lock().unwrap().clone();
    let offered = offered.unwrap_or_else(|| panic!("no sub-agent ran: {reply:?}"));
    assert!(
        offered.iter().any(|t| t == "mcp__slow_one__look"),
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
