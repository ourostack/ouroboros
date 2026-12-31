//! A turn runs only once, even if its answer is lost or the daemon is asked to stop.

use ouro_cli::run;
use ouro_core::{CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream};
use ouro_daemon::{ControlClient, ControlConfig, ControlServer, Daemon, read_descriptor};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Longer than any wait here should take.
const PATIENCE: Duration = Duration::from_secs(60);

/// Says that it was asked, then ends the way the test tells it to.
struct Told(
    Mutex<Sender<()>>,
    Mutex<Receiver<Result<String, ModelError>>>,
);

impl ModelExecutor for Told {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.0.lock().unwrap().send(()).unwrap();
        let end = self.1.lock().unwrap().recv_timeout(PATIENCE).unwrap()?;
        Ok(Box::new(std::iter::once(Ok(ModelEvent::TextDelta(end)))))
    }
}

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("long.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "long", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    root
}

fn cli(root: &Path, command: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    cmd.args([command, "--json", "--bundle"])
        .arg(root)
        .env("HOME", root.parent().unwrap())
        .env("USERPROFILE", root.parent().unwrap())
        .env_remove("OURO_AGENT_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn reply(out: &Output) -> Value {
    let text = [&out.stdout[..], &out.stderr[..]].concat();
    serde_json::from_slice(&text)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&text)))
}

#[test]
fn status_recognizes_shutdown_between_health_and_status() {
    use tiny_http::{Response, Server};

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let server = Server::http("127.0.0.1:0").unwrap();
    let desc = serde_json::from_value(json!({
        "pid": std::process::id(), "addr": server.server_addr().to_string(),
        "token": "t", "agent": "long", "started_at_ms": 1, "sense_socket": "long.sock"
    }))
    .unwrap();
    ouro_daemon::write_descriptor(&root, &desc).unwrap();
    let serve = std::thread::spawn(move || {
        let next = || server.recv_timeout(PATIENCE).unwrap().unwrap();
        let health = next();
        assert_eq!(health.url(), "/v1/health");
        health
            .respond(Response::from_string(r#"{"ok":true}"#))
            .unwrap();
        let status = next();
        assert_eq!(status.url(), "/v1/status");
        status
            .respond(
                Response::from_string(r#"{"error":{"code":"daemon_stopping"}}"#)
                    .with_status_code(503),
            )
            .unwrap();
    });
    let out = cli(&root, "status").output().unwrap();
    serve.join().unwrap();
    let result = reply(&out);
    assert!(out.status.success(), "{result}");
    let data = &result["data"];
    assert_eq!(data["status"], "stopping");
    assert_eq!(data["sense_socket"], "long.sock");
    assert_eq!(data["daemon_running"], true);
    assert_eq!(data["can_answer"], false);
    assert_eq!(data["cannot_answer"]["reason"], "stopping");
}

#[test]
fn status_recognizes_ownership_when_shutdown_removes_the_record_during_health() {
    use ouro_daemon::control_api::{DaemonPhase, Startup};
    use tiny_http::{Response, Server};

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let mut owner = Startup::begin(&root).unwrap();
    owner.set_phase(DaemonPhase::Running).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let desc = serde_json::from_value(json!({
        "pid": std::process::id(), "addr": server.server_addr().to_string(),
        "token": "t", "agent": "long", "started_at_ms": 1
    }))
    .unwrap();
    ouro_daemon::write_descriptor(&root, &desc).unwrap();
    let status = cli(&root, "status").spawn().unwrap();
    let health = server.recv_timeout(PATIENCE).unwrap().unwrap();
    assert_eq!(health.url(), "/v1/health");
    owner.set_phase(DaemonPhase::Stopping).unwrap();
    ouro_daemon::remove_descriptor(&root, std::process::id());
    health
        .respond(Response::from_string(r#"{"ok":true}"#))
        .unwrap();
    let out = status.wait_with_output().unwrap();
    let result = reply(&out);
    assert!(out.status.success(), "{result}");
    let data = &result["data"];
    assert_eq!(data["status"], "stopping", "{result}");
    assert_eq!(data["daemon_running"], true);
    assert_eq!(data["ready"], false);
    assert_eq!(data["can_answer"], false);
    drop(owner);
    let stopped = cli(&root, "status").output().unwrap();
    assert_eq!(reply(&stopped)["data"]["daemon_running"], false);
}

#[test]
fn down_says_a_daemon_that_is_still_starting_was_not_asked_to_stop() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let _starting = ouro_daemon::control_api::Startup::begin(&root).unwrap();
    let out = cli(&root, "down").output().unwrap();
    let result = reply(&out);
    assert!(!out.status.success(), "{result}");
    let error = &result["error"];
    assert_eq!(error["code"], "still_running", "{result}");
    assert!(
        error["problem"]
            .as_str()
            .unwrap()
            .contains("still starting")
    );
    assert!(error["fix"].as_str().unwrap().contains("data.ready"));
}

#[test]
fn up_checks_again_under_the_startup_lock_if_another_daemon_got_there_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let server = ControlServer::start(
        daemon,
        Arc::new(ouro_daemon::SyntheticModel),
        None,
        ControlConfig::default(),
    )
    .unwrap();
    let owner = read_descriptor(&root).unwrap();
    // Keep the old port open: it can still accept while another start publishes its record.
    // Its failed health request must not be attributed to the replacement.
    let old = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut stale = owner.clone();
    stale.addr = old.local_addr().unwrap().to_string();
    ouro_daemon::write_descriptor(&root, &stale).unwrap();
    let bundle = root.clone();
    let accepting = old.try_clone().unwrap();
    let other = std::thread::spawn(move || {
        let (mut probe, _) = accepting.accept().unwrap();
        let mut reader = BufReader::new(probe.try_clone().unwrap());
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
        }
        ouro_daemon::write_descriptor(&bundle, &owner).unwrap();
        probe.write_all(b"not an HTTP status line\r\n\r\n").unwrap();
    });
    // A bad bind address makes a missed check fail instead of leaving a second daemon running.
    let out = cli(&root, "up")
        .args(["--synthetic", "--foreground", "--addr", "invalid"])
        .output()
        .unwrap();
    other.join().unwrap();
    drop(old);
    let result = reply(&out);
    assert_eq!(result["data"]["already_running"], true, "{result}");
    assert_eq!(result["data"]["addr"], server.local_addr().to_string());
}

#[test]
fn up_that_loses_a_start_race_finds_the_winner_and_leaves_no_failure() {
    use ouro_daemon::control_api::{DaemonPhase, Startup};

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let mut owner = Startup::begin(&root).unwrap();
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let server = ControlServer::start(
        daemon,
        Arc::new(ouro_daemon::SyntheticModel),
        None,
        ControlConfig::default(),
    )
    .unwrap();
    owner.set_phase(DaemonPhase::Running).unwrap();
    // Its record shows up only once the loser has looked for it, and seen that a daemon runs.
    let desc = read_descriptor(&root).unwrap();
    ouro_daemon::remove_descriptor(&root, desc.pid);
    let up = cli(&root, "up")
        .args(["--synthetic", "--foreground", "--addr", "invalid"])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    ouro_daemon::write_descriptor(&root, &desc).unwrap();
    let result = reply(&up.wait_with_output().unwrap());
    assert_eq!(result["data"]["already_running"], true, "{result}");
    assert_eq!(result["data"]["addr"], server.local_addr().to_string());
    assert!(!root.join("state/daemon.start-failed.json").exists());
}

#[test]
fn up_cannot_replace_a_daemon_finishing_a_scheduled_turn_after_down() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let store = daemon.arc_store().unwrap();
    let task = serde_json::from_value(json!({
        "id": "long", "title": "Long turn", "prompt": "Plan the year.",
        "schedule": "once", "next_run_ms": daemon.clock().now_ms(),
        "enabled": true, "one_shot": true, "status": "active", "trust": "friend"
    }))
    .unwrap();
    store.create_scheduled_task(&task).unwrap();
    let ((asked, was_asked), (tell, told)) = (channel(), channel());
    let model = Arc::new(Told(Mutex::new(asked), Mutex::new(told)));
    let config = ControlConfig {
        sense_socket: Some("synthetic.sock".into()),
        ..ControlConfig::default()
    };
    let server = ControlServer::start(daemon, model, None, config).unwrap();
    was_asked.recv_timeout(PATIENCE).unwrap();
    let original = read_descriptor(&root).unwrap();
    let down = cli(&root, "down").output().unwrap();
    let status = cli(&root, "status").output().unwrap();
    let mut up = cli(&root, "up")
        .args(["--synthetic", "--foreground"])
        .spawn()
        .unwrap();
    // If up starts another daemon, reap our child before failing the test.
    let began = std::time::Instant::now();
    while up.try_wait().unwrap().is_none() {
        if read_descriptor(&root).as_ref() != Some(&original) || began.elapsed() >= PATIENCE {
            let _ = up.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let up = up.wait_with_output().unwrap();
    let mut detached = cli(&root, "up").arg("--synthetic").spawn().unwrap();
    let mut waiting = String::new();
    BufReader::new(detached.stderr.take().unwrap())
        .read_line(&mut waiting)
        .unwrap();
    let owner = read_descriptor(&root).map(|d| d.pid);
    let task = store.get_scheduled_task("long").unwrap().unwrap().body;
    let during_shutdown = server.client().post("/v1/actions/pause", &json!({}));
    tell.send(Ok("The year is planned.".into())).unwrap();
    drop(server);
    let restarted = detached.wait_with_output().unwrap();
    let replacement = read_descriptor(&root).map(|d| d.pid);
    let stopped = cli(&root, "down").output().unwrap();
    eprintln!(
        "Before releasing the turn: original pid {}, owner {owner:?}, task {}",
        original.pid, task.status
    );
    assert_eq!(owner, Some(original.pid), "up replaced the draining daemon");
    assert_eq!(task.status, "running");
    let data = &reply(&status)["data"];
    assert_eq!(data["status"], "stopping", "{data}");
    assert_eq!(data["sense_socket"], "synthetic.sock");
    assert_eq!(data["daemon_running"], true);
    assert_eq!(data["ready"], false);
    assert_eq!(data["can_answer"], false);
    assert_eq!(data["cannot_answer"]["reason"], "stopping");
    let (status, body) = during_shutdown.unwrap();
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], "daemon_stopping");
    for (cmd, out, code) in [
        ("down", down, "still_running"),
        ("up", up, "daemon_not_answering"),
    ] {
        let reply = reply(&out);
        eprintln!("{cmd}: {}", reply["error"]["problem"]);
        assert!(!out.status.success());
        assert_eq!(reply["error"]["code"], code, "{reply}");
        let fix = reply["error"]["fix"].as_str().unwrap();
        assert!(
            fix.contains("daemon_running") && !fix.contains("end process"),
            "{fix}"
        );
        if cmd == "up" {
            assert!(
                reply["error"]["problem"]
                    .as_str()
                    .unwrap()
                    .contains("stopping")
            );
        }
    }
    eprintln!("Detached up: {waiting}After release: owner {replacement:?}");
    assert!(waiting.contains("stopping"), "{waiting}");
    assert!(restarted.status.success(), "{restarted:?}");
    assert_eq!(reply(&restarted)["data"]["already_running"], false);
    assert_ne!(replacement.unwrap(), original.pid);
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(read_descriptor(&root).is_none());
    let receipts = store.list_habit_receipts(Some("long")).unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].outcome, "completed");
}

/// Stands between the bundle's daemon and its clients. It hands each message on and hangs up
/// before the answer, once the turn runs.
fn hang_up_on_messages(root: &Path, running: Receiver<()>) {
    let real = read_descriptor(root).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut between = real.clone();
    between.addr = listener.local_addr().unwrap().to_string();
    ouro_daemon::control_api::write_descriptor(root, &between).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut first, mut length) = (String::new(), 0);
            reader.read_line(&mut first).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            if first.contains("/turns/stream") {
                let client = ControlClient::from_descriptor(&real);
                let body: Value = serde_json::from_slice(&body).unwrap();
                std::thread::spawn(move || client.post_message("desk", &body));
                running.recv_timeout(PATIENCE).unwrap();
                continue;
            }
            let ok = r#"{"ok":true}"#;
            let len = ok.len();
            write!(
                stream,
                "HTTP/1.1 200 X\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{ok}"
            )
            .unwrap();
        }
    });
}

/// What `run-turn` says of a turn whose answer was lost and that then ends with `end`, and its exit.
fn after_the_line_dropped(end: Result<String, ModelError>) -> (i32, Value) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let ((asked, was_asked), (tell, told)) = (channel(), channel());
    let model = Arc::new(Told(Mutex::new(asked), Mutex::new(told)));
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let _server = ControlServer::start(daemon, model, None, ControlConfig::default()).unwrap();
    let (runs, running) = channel();
    hang_up_on_messages(&root, running);

    let bundle = root.to_str().unwrap().to_string();
    let args = ["run-turn", "--bundle", &bundle, "--session", "desk"];
    let args = [&args[..], &["--message", "plan the year", "--json"]].concat();
    let args: Vec<String> = args.into_iter().map(String::from).collect();
    let (done, said) = channel();
    std::thread::spawn(move || done.send(run(&args, &mut Cursor::new(Vec::new()))));
    was_asked.recv_timeout(PATIENCE).unwrap();
    runs.send(()).unwrap();
    // Longer than it waits between two looks.
    let early = said.recv_timeout(Duration::from_secs(5));
    assert!(early.is_err(), "it gave up while the turn ran");
    tell.send(end).unwrap();
    let out = said.recv_timeout(PATIENCE).unwrap();
    assert!(was_asked.try_recv().is_err(), "the turn ran twice");
    let text = format!("{}{}", out.stdout, out.stderr);
    (out.exit, serde_json::from_str(text.trim()).unwrap())
}

#[test]
fn a_turn_whose_answer_was_lost_is_waited_for_and_its_reply_printed() {
    let (exit, v) = after_the_line_dropped(Ok("The year is planned.".into()));
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["status"], "completed", "{v}");
    assert_eq!(v["data"]["text"], "The year is planned.", "{v}");
}

#[test]
fn a_turn_whose_answer_was_lost_and_that_fails_says_why() {
    let why = "the plan has no year";
    let (exit, v) = after_the_line_dropped(Err(ModelError::Invalid(why.into())));
    assert_ne!(exit, 0, "{v}");
    assert_eq!(v["error"]["code"], "turn_failed", "{v}");
    assert!(v["error"]["problem"].as_str().unwrap().contains(why), "{v}");
    assert_eq!(v["data"]["mode"], "daemon", "{v}");
}

/// Runs one turn against a daemon that hangs up on the first `silent` health checks, and says how
/// many turns the daemon's own model was asked for.
fn with_a_slow_daemon(silent: usize) -> (i32, Value, usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let ((asked, was_asked), (tell, told)) = (channel(), channel());
    let model = Arc::new(Told(Mutex::new(asked), Mutex::new(told)));
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let _server = ControlServer::start(daemon, model, None, ControlConfig::default()).unwrap();
    let real = read_descriptor(&root).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut slow = real.clone();
    slow.addr = listener.local_addr().unwrap().to_string();
    ouro_daemon::control_api::write_descriptor(&root, &slow).unwrap();
    let bundle = root.clone();
    std::thread::spawn(move || {
        let mut checks = 0;
        for stream in listener.incoming() {
            let mut first = String::new();
            let mut reader = BufReader::new(stream.unwrap());
            // One that connects and says nothing only looks whether anybody listens.
            if reader.read_line(&mut first).is_ok() && first.contains("/v1/health") {
                checks += 1;
            }
            if checks == silent {
                ouro_daemon::control_api::write_descriptor(&bundle, &real).unwrap();
            }
        }
    });
    tell.send(Ok("From the daemon.".into())).unwrap();
    let bundle = root.to_str().unwrap();
    let args = ["run-turn", "--bundle", bundle, "--message", "hi", "--json"].map(String::from);
    let out = run(&args, &mut Cursor::new(Vec::new()));
    let text = format!("{}{}", out.stdout, out.stderr);
    let v = serde_json::from_str(text.trim()).unwrap();
    (out.exit, v, was_asked.try_iter().count())
}

#[test]
fn a_daemon_that_is_slow_to_answer_still_runs_the_turn() {
    let (exit, v, turns) = with_a_slow_daemon(2);
    assert_eq!((exit, turns), (0, 1), "{v}");
    assert_eq!(v["data"]["text"], "From the daemon.", "{v}");
}

#[test]
fn a_daemon_that_never_answers_is_named_and_no_turn_is_started() {
    let (exit, v, turns) = with_a_slow_daemon(usize::MAX);
    assert_eq!(turns, 0, "{v}");
    assert_ne!(exit, 0, "{v}");
    assert_eq!(v["error"]["code"], "daemon_not_answering", "{v}");
    let problem = v["error"]["problem"].as_str().unwrap();
    assert!(problem.contains("is running (pid"), "{v}");
}

#[test]
fn a_daemon_that_is_gone_is_not_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let gone = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let left = json!({"pid": std::process::id(), "addr": gone.to_string(), "token": "t",
        "agent": "long", "started_at_ms": 1});
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(root.join("state/daemon.json"), left.to_string()).unwrap();
    let bundle = root.to_str().unwrap();
    let args = ["run-turn", "--bundle", bundle, "--message", "hi", "--json"].map(String::from);
    let began = std::time::Instant::now();
    let out = run(&args, &mut Cursor::new(Vec::new()));
    assert!(began.elapsed() < Duration::from_secs(30));
    assert_eq!(out.exit, 0, "{}{}", out.stdout, out.stderr);
}
