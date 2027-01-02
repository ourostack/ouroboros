//! The interactive control plane through the real `ouro-v2` entry points: `status` for people,
//! the `chat` REPL's model and context reports, and `mcp-serve` talking to a live daemon.

use ouro_cli::{EXIT_DONE, Output, run, run_with};
use ouro_core::Trust;
use serde_json::{Value, json};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod message_context;

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("plane.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "plane",
            "outward": {"provider": "anthropic", "model": "claude-opus-5", "effort": "high"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "teams": {"enabled": false}},
            "context": {"max_tokens": 400_000},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Keep the plane steady.").unwrap();
    root
}

fn call(args: &[&str], stdin: &str) -> Output {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run(&args, &mut Cursor::new(stdin.as_bytes().to_vec()))
}

#[test]
fn status_shows_each_lane_the_work_waiting_and_the_senses_at_a_glance() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();

    let text = call(&["status", "--bundle", b], "");
    assert_eq!(text.exit, EXIT_DONE);
    let mut lines: Vec<&str> = text.stdout.lines().collect();
    let start = lines.remove(1);
    assert!(
        start.starts_with("  start it: `ouro-v2 up --bundle "),
        "{start}"
    );
    assert_eq!(
        lines,
        [
            "agent plane: stopped",
            "  outward: anthropic/claude-opus-5, effort high, 400k window (oldest messages drop past about 400k)",
            "  inner: synthetic/synthetic-1, effort provider default, 200k window (oldest messages drop past about 183.6k)",
            "  work: 0 approval(s) waiting; 0 job(s) running",
            "  senses: cli configured, teams disabled",
        ]
    );

    let v: Value =
        serde_json::from_str(&call(&["status", "--bundle", b, "--json"], "").stdout).unwrap();
    assert_eq!(
        v["summary"], "agent plane: stopped",
        "the summary stays one line"
    );
    assert_eq!(v["data"]["lanes"]["outward"]["effort"], "high");
    assert_eq!(v["data"]["lanes"]["outward"]["context_window"], 400_000);
    assert_eq!(v["data"]["lanes"]["inner"]["model"], "synthetic-1");
}

#[test]
fn chat_reports_the_model_that_answers_and_where_history_trims() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let b = root.to_str().unwrap();
    let long = "please keep track of the launch checklist ".repeat(25);
    let script = format!("{long}\n{long}\n{long}\n{long}\n/status\n/quit\n");

    let out = call(&["chat", "--bundle", b, "--synthetic", "--json"], &script);
    assert_eq!(out.exit, EXIT_DONE, "{}", out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    let transcript = v["data"]["transcript"].as_array().unwrap();
    let entry = |command: &str| {
        transcript
            .iter()
            .find(|t| t["command"] == command)
            .unwrap_or_else(|| panic!("no {command} in {transcript:?}"))
    };

    let status = entry("/status");
    assert_eq!(
        status["model"], "synthetic",
        "--synthetic answers, not agent.json"
    );
    assert_eq!(status["lane"]["model"], "claude-opus-5");
    assert_eq!(status["lane"]["effort"], "high");
    assert_eq!(status["context"]["context_window"], 400_000);
    assert_eq!(status["context"]["trims_at"], 400_000);
    assert!(
        status["context"]["session_text_tokens_estimate"]
            .as_u64()
            .unwrap()
            > 500
    );
}

/// The MCP server's stdout, shared with the test.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn replies(&self) -> Vec<Value> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

/// A bundle whose lanes run offline, with Ari among its friends.
fn synthetic_bundle(dir: &Path) -> PathBuf {
    let root = dir.join("keeper.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::create_dir_all(root.join("friends")).unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "keeper",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
    std::fs::write(
        root.join("friends/ari.json"),
        json!({"id": "0e2b9e85-ari", "name": "Ari", "trustLevel": "family"}).to_string(),
    )
    .unwrap();
    root
}

/// Stdin for an MCP client that sends one message at a time, each request only after the
/// reply to the one before it, and closes once the last reply is in.
struct OneAtATime {
    messages: Vec<Value>,
    next: usize,
    pending: Cursor<Vec<u8>>,
    awaiting: Option<Value>,
    out: Captured,
}

impl Read for OneAtATime {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.pending.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            if let Some(id) = self.awaiting.take() {
                let deadline = Instant::now() + Duration::from_secs(60);
                while Instant::now() < deadline && !self.out.replies().iter().any(|r| r["id"] == id)
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let Some(message) = self.messages.get(self.next) else {
                return Ok(0);
            };
            self.next += 1;
            self.awaiting = message.get("id").cloned();
            self.pending = Cursor::new(format!("{message}\n").into_bytes());
        }
    }
}

/// Runs `mcp-serve` over stdio with `args`, makes `calls` one after another as `tools/call`
/// requests after the handshake, and returns each reply's `result` in order.
fn mcp_session(args: &[&str], calls: &[(&str, Value)]) -> Vec<Value> {
    let mut messages = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    ];
    for (i, (name, arguments)) in calls.iter().enumerate() {
        messages.push(
            json!({"jsonrpc": "2.0", "id": i + 2, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}}),
        );
    }
    let out = Captured::default();
    let mut stdin = OneAtATime {
        messages,
        next: 0,
        pending: Cursor::new(Vec::new()),
        awaiting: None,
        out: out.clone(),
    };
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let result = run_with(&args, &mut stdin, Some(Box::new(out.clone())));
    assert_eq!(result.exit, EXIT_DONE, "{}", result.stderr);
    let replies = out.replies();
    (0..calls.len())
        .map(|i| {
            replies
                .iter()
                .find(|r| r["id"] == json!(i + 2))
                .unwrap_or_else(|| panic!("no reply to call {i}: {replies:?}"))["result"]
                .clone()
        })
        .collect()
}

fn reply_text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[test]
fn mcp_serve_speaks_v1_tools_through_the_running_daemon_for_a_friend() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Arc::new(ouro_daemon::Daemon::open(&root).unwrap());
    let server = ouro_daemon::ControlServer::start(
        Arc::clone(&daemon),
        Arc::new(ouro_daemon::SyntheticModel),
        None,
        ouro_daemon::ControlConfig::default(),
    )
    .unwrap();
    assert!(
        root.join("state/daemon.json").exists(),
        "the daemon says where it listens"
    );

    let b = root.to_str().unwrap();
    let results = mcp_session(
        &["mcp-serve", "--bundle", b, "--friend", "ari"],
        &[
            ("status", json!({})),
            ("send_message", json!({"message": "are you there?"})),
            (
                "send_message",
                json!({"message": "Decide: ship it? yes or no"}),
            ),
            ("check_response", json!({})),
            ("send_message", json!({})),
            ("catchup", json!({})),
        ],
    );

    let status = reply_text(&results[0]);
    assert!(
        status.starts_with("agent=keeper\tdaemon=running\tstatus=ready\tengine=ouroboros-v2 "),
        "{status}"
    );
    assert!(
        status.contains("friend=Ari (0e2b9e85-ari)\ttrust=family"),
        "{status}"
    );
    assert_eq!(results[0]["structuredContent"]["daemon"]["running"], true);

    assert_ne!(results[1]["isError"], true, "{}", results[1]);
    assert_eq!(reply_text(&results[1]), "synthetic reply: are you there?");
    assert_eq!(
        reply_text(&results[2]),
        "synthetic reply: Decide: ship it? yes or no"
    );
    assert_eq!(
        reply_text(&results[3]),
        "no pending messages",
        "replies already returned do not come back"
    );
    assert!(reply_text(&results[4]).starts_with("[missing-message]"));
    let catchup = reply_text(&results[5]);
    assert!(
        catchup.starts_with("Recent sessions (1):\n  - mcp:0e2b9e85-ari:"),
        "{catchup}"
    );
    assert!(catchup.contains("Running now: no turns"), "{catchup}");

    // Both turns ran in the daemon, in one conversation bound to Ari.
    let listing = daemon.list_conversations().unwrap();
    let conversations = listing["conversations"].as_array().unwrap();
    assert_eq!(conversations.len(), 1, "{listing}");
    let id = conversations[0]["id"].as_str().unwrap();
    assert!(id.starts_with("mcp:0e2b9e85-ari:"), "{id}");
    let said: Vec<&str> = conversations[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["text"].as_str())
        .collect();
    assert_eq!(said, ["are you there?", "Decide: ship it? yes or no"]);
    drop(server);
}

#[test]
fn mcp_reports_a_refused_turn_once_without_replaying_the_message() {
    let response = ouro_providers::FakeResponse::sse(
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"}}\n\n\
         data: {\"type\":\"message_stop\"}\n\n",
    );
    check_mcp_refusal(response, Trust::Acquaintance);
    // The notice is its provider's, so the person hears nothing of it.
    let why = "This request was declined. See https://provider.example/safety.";
    let response = ouro_providers::FakeResponse::sse(&format!(
        "data: {}\n\ndata: {{\"type\":\"message_stop\"}}\n\n",
        json!({"type":"message_delta","delta":{"stop_reason":"refusal",
            "stop_details":{"type":"refusal","category":"cyber","explanation":why}}})
    ));
    check_mcp_refusal(response, Trust::Family);
}

#[test]
fn mcp_never_repairs_a_policy_rejection_after_a_large_http_error_field() {
    let body = json!({"error":{"message":"x".repeat(64 * 1024),"type":"content_policy_violation"}});
    check_mcp_refusal(
        ouro_providers::FakeResponse::json(400, &body),
        Trust::Acquaintance,
    );
}

fn check_mcp_refusal(response: ouro_providers::FakeResponse, trust: Trust) {
    use ouro_core::{ManualClock, ModelError, ModelEvent, StopReason, telemetry::MemorySink};
    use ouro_daemon::{BackgroundScheduler, ControlServer, Daemon, LaneExecutorRegistry};
    use ouro_mind::testing::ScriptedModel;
    use ouro_providers::{
        AnthropicConfig, AnthropicProvider, FailoverChain, FailoverEntry, FakeTransport,
    };

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    std::fs::write(
        root.join("friends/rook.json"),
        json!({"id":"rook", "name":"Rook", "trustLevel":trust}).to_string(),
    )
    .unwrap();
    let now = 1_800_000_000_000;
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    // Hold background work until we can inspect what survived a restart.
    daemon.set_paused(true).unwrap();
    let store = daemon.arc_store().unwrap();
    store
        .record_rest(
            "BOARD_ONLY",
            &json!({"session":"other","reason":"REASON_ONLY"}),
            now,
        )
        .unwrap();
    let wire = Arc::new(FakeTransport::new());
    wire.route("/v1/messages", response);
    let primary = AnthropicProvider::new(AnthropicConfig::new("test-key"), wire.clone());
    let backup = Arc::new(ScriptedModel::failing(ModelError::Invalid(
        "backup called".into(),
    )));
    let chain = FailoverChain::new(
        "outward",
        vec![
            FailoverEntry::new("outward", "primary", "test", Arc::new(primary)),
            FailoverEntry::new("outward", "backup", "test", backup.clone()),
        ],
        Arc::new(MemorySink::default()),
        clock.clone(),
    )
    .unwrap();
    let notices = Arc::new(ScriptedModel::new(Box::new(|_, _| {
        Ok(vec![ModelEvent::Stop(StopReason::Other("refusal".into()))])
    })));
    let lanes = LaneExecutorRegistry::new(Arc::new(chain)).with_inner(notices.clone());
    let server =
        ControlServer::start_with_lanes(daemon.clone(), lanes.clone(), None, Default::default())
            .unwrap();
    let results = mcp_session(
        &[
            "mcp-serve",
            "--bundle",
            root.to_str().unwrap(),
            "--friend",
            "rook",
            "--synthetic",
        ],
        &[
            ("send_message", json!({"message":"REQUEST_ONLY"})),
            ("check_response", json!({})),
        ],
    );
    let reply = &results[0];
    let data = &reply["structuredContent"];
    assert_eq!(data["status"], "refused", "{reply}");
    assert_eq!(data["received"], true);
    assert_eq!(data["retryable"], false);
    assert_eq!(data["silent"], false);
    let text = reply_text(reply).to_lowercase().replace('’', "'");
    eprintln!("{}", reply_text(reply));
    assert_eq!(reply_text(reply), ouro_daemon::REFUSAL_REPLY);
    assert!(!text.contains("request_only") && !text.contains("500"));
    assert_eq!(reply_text(&results[1]), "no pending messages");
    assert_eq!(wire.request_count(), 1);
    let sent = wire
        .last_request()
        .unwrap()
        .body_json()
        .unwrap()
        .to_string();
    assert!(sent.contains("REQUEST_ONLY"));
    assert_eq!(sent.contains("BOARD_ONLY"), trust == Trust::Family);
    assert!(!sent.contains("REASON_ONLY"));
    assert_eq!(backup.call_count(), 0);
    assert_eq!(notices.call_count(), 0);

    let original = store.recent_turns(0, 1).unwrap().pop().unwrap();
    assert_eq!(
        store.turn_origin(&original.key).unwrap(),
        Some(("mcp".into(), Some("rook".into()), trust))
    );
    let tasks = store.list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert!(task.one_shot && task.target_sense.is_none() && task.target_conversation_id.is_none());
    assert_eq!(task.next_run_ms, Some(now));
    assert!(!task.prompt.contains("REQUEST_ONLY") && !task.prompt.contains("BOARD_ONLY"));
    drop(server);
    drop(daemon);

    let restarted = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
    assert!(restarted.interrupted_turns().unwrap().is_empty());
    let mut req = ouro_daemon::TurnRequest::new(&original.chat, "REQUEST_ONLY");
    req.inbound_key = Some(original.key.clone());
    req.transport = Some("mcp".into());
    assert_eq!(restarted.turn_end(&req).unwrap().unwrap().status, "refused");
    assert_eq!(
        restarted.run_turn(&req, backup.as_ref()).unwrap().status,
        "refused"
    );
    assert_eq!(backup.call_count(), 0);
    restarted.set_paused(false).unwrap();
    let scheduler = BackgroundScheduler::with_lanes(restarted, lanes, Default::default());
    assert_eq!(scheduler.tick().tasks_ran, [task.id.as_str()]);
    let calls = notices.requests();
    assert_eq!(calls.len(), 1);
    let notice = serde_json::to_string(&calls[0]).unwrap();
    let reference = format!(
        "journal #{}",
        store.inbound_sequence(&original.key).unwrap()
    );
    assert!(notice.contains("Rook") && notice.contains(&reference));
    assert!(!notice.contains(&original.key) && !notice.contains(&original.chat));
    assert!(notice.contains(&format!("trust: {trust:?}")));
    assert!(!notice.contains("REQUEST_ONLY") && !notice.contains("BOARD_ONLY"));
    eprintln!("{}", task.prompt);
    assert_eq!(
        store.recent_turns(0, 1).unwrap()[0].chat,
        format!("scheduled:{}", task.id)
    );
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert!(
        store
            .list_scheduled_tasks()
            .unwrap()
            .iter()
            .all(|t| !t.enabled)
    );
    assert_eq!(notices.call_count(), 1);
    assert_eq!(wire.request_count(), 1);
    assert_eq!(backup.call_count(), 0);
}

#[test]
fn mcp_serve_without_a_daemon_runs_no_turn_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let b = root.to_str().unwrap();
    let results = mcp_session(
        &["mcp-serve", "--bundle", b],
        &[("status", json!({})), ("get_task", json!({}))],
    );
    let status = reply_text(&results[0]);
    assert!(
        status.starts_with("agent=keeper\tdaemon=not-running\n"),
        "{status}"
    );
    assert_eq!(reply_text(&results[1]), "No active tasks for keeper");
    assert!(
        !root.join("state/sessions").exists(),
        "nothing ran in this process: {:?}",
        std::fs::read_dir(root.join("state")).map(|d| d.count())
    );
}

#[cfg(windows)]
#[test]
fn mcp_serve_on_a_copy_does_not_contact_the_original_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(&dir.path().join("original"));
    let daemon = Arc::new(ouro_daemon::Daemon::open(&root).unwrap());
    let server = ouro_daemon::ControlServer::start(
        Arc::clone(&daemon),
        Arc::new(ouro_daemon::SyntheticModel),
        None,
        ouro_daemon::ControlConfig::default(),
    )
    .unwrap();
    let copy = synthetic_bundle(&dir.path().join("copy"));
    std::fs::create_dir_all(copy.join("state")).unwrap();
    std::fs::copy(
        root.join("state/daemon.json"),
        copy.join("state/daemon.json"),
    )
    .unwrap();

    let results = mcp_session(
        &["mcp-serve", "--bundle", copy.to_str().unwrap()],
        &[
            ("status", json!({})),
            ("send_message", json!({"message": "must stay on the copy"})),
            ("ouro_status", json!({})),
            ("ouro_delegate", json!({"task": "must stay on the copy"})),
        ],
    );
    assert_eq!(results[0]["structuredContent"]["daemon"]["running"], false);
    assert_eq!(results[1]["isError"], true, "{}", results[1]);
    assert_eq!(results[2]["structuredContent"]["ready"], false);
    assert_ne!(
        results[3]["structuredContent"]["result"]["status"],
        "completed"
    );
    let conversations = daemon.list_conversations().unwrap();
    assert_eq!(conversations["conversations"].as_array().unwrap().len(), 0);

    let spy = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let mut copied_record = ouro_daemon::read_descriptor(&copy).unwrap();
    copied_record.addr = spy.server_addr().to_string();
    ouro_daemon::write_descriptor(&copy, &copied_record).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let requests = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            loop {
                match spy.recv_timeout(Duration::from_millis(50)).unwrap() {
                    Some(request) => {
                        requests.lock().unwrap().push(request.url().to_string());
                        let _ = request.respond(tiny_http::Response::empty(503));
                    }
                    None if stop.load(std::sync::atomic::Ordering::Relaxed) => break,
                    None => {}
                }
            }
        });
        let result = std::panic::catch_unwind(|| {
            mcp_session(
                &["mcp-serve", "--bundle", copy.to_str().unwrap()],
                &[("status", json!({})), ("ouro_status", json!({}))],
            );
            let models = call(
                &[
                    "models",
                    "--test",
                    "--second",
                    "--bundle",
                    copy.to_str().unwrap(),
                    "--json",
                ],
                "",
            );
            let models: Value = serde_json::from_str(&models.stdout).unwrap();
            assert_eq!(models["error"]["code"], "credential_required", "{models}");
            call(
                &[
                    "restart",
                    "--sense",
                    "cli",
                    "--bundle",
                    copy.to_str().unwrap(),
                    "--json",
                ],
                "",
            );
        });
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        worker.join().unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    });
    assert!(requests.lock().unwrap().is_empty(), "{requests:?}");
    drop(server);
}
