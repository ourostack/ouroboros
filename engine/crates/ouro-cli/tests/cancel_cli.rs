//! `ouro-v2 cancel` stops one turn in the running daemon and says whether it ended.

use ouro_cli::{Output, ax::validate_outcome, run};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
};
use ouro_daemon::{ControlConfig, ControlServer, Daemon, DaemonDescriptor};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("stop.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    std::fs::write(
        root.join("agent.json"),
        json!({"name": "stop", "outward": lane, "inner": lane}).to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    root
}

fn cancel(root: &Path, session: &str) -> (Output, Value) {
    let args = [
        "cancel",
        "--bundle",
        root.to_str().unwrap(),
        "--session",
        session,
        "--json",
    ]
    .map(String::from);
    let out = run(&args, &mut Cursor::new(Vec::new()));
    let text = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    let v: Value = serde_json::from_str(text.trim()).unwrap();
    assert!(validate_outcome(&v).is_empty(), "{v}");
    (out, v)
}

/// Writes a little, then holds the turn until it is stopped.
struct Holds(Mutex<Sender<()>>);

impl ModelExecutor for Holds {
    fn complete(&self, _: &ModelRequest, cancel: &CancelToken) -> Result<ModelStream, ModelError> {
        self.0.lock().unwrap().send(()).unwrap();
        let cancel = cancel.clone();
        let said = Ok(ModelEvent::Block(ContentBlock::text("Thinking")));
        Ok(Box::new(std::iter::once(said).chain(std::iter::once_with(
            move || {
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(ModelError::Cancelled)
            },
        ))))
    }
}

#[test]
fn cancel_stops_one_turn_and_leaves_the_daemon_running() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (_, v) = cancel(&root, "cli");
    assert_eq!(
        v["summary"],
        "`stop` has no daemon running, so no turn is running in it."
    );
    assert_eq!(v["data"]["cancelled"], false);

    let (started, held) = channel();
    let server = ControlServer::start(
        Arc::new(Daemon::open(&root).unwrap()),
        Arc::new(Holds(Mutex::new(started))),
        None,
        ControlConfig::default(),
    )
    .unwrap();
    let client = server.client();
    let turn = std::thread::spawn(move || {
        client.post_message("cli", &json!({"message": "plan the year"}))
    });
    held.recv_timeout(Duration::from_secs(60)).unwrap();

    let (_, v) = cancel(&root, "elsewhere");
    assert_eq!(
        v["summary"],
        "No turn is running in session `elsewhere`, so there was nothing to stop. Turns are running in `cli`."
    );
    let (out, v) = cancel(&root, "cli");
    assert_eq!(out.exit, 0);
    assert_eq!(
        v["data"],
        json!({"session": "cli", "cancelled": true, "ended": true})
    );
    assert_eq!(v["postcondition"]["holds"], true);
    assert!(turn.join().unwrap().is_err(), "the waiting client hears it");
    assert!(server.client().health().is_ok());
}

/// A daemon that answers a cancel or a message with `answer` and `/v1/status` with `status`, each with its
/// HTTP status.
fn stand_in(root: &Path, answer: (u16, Value), status: (u16, Value)) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ouro_daemon::control_api::write_descriptor(
        root,
        &DaemonDescriptor {
            pid: 1,
            addr: listener.local_addr().unwrap().to_string(),
            token: "t".into(),
            agent: "stop".into(),
            started_at_ms: 0,
            #[cfg(windows)]
            windows_process: None,
            sense_socket: None,
            sense_socket_id: None,
        },
    )
    .unwrap();
    std::thread::spawn(move || {
        let healthy = (200, json!({"ok": true}));
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let mut length = 0;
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
            reader.read_exact(&mut vec![0; length]).unwrap();
            let (code, body) = if first.contains("/cancel") || first.contains("/messages") {
                &answer
            } else if first.contains("/v1/status") {
                &status
            } else {
                &healthy
            };
            let body = body.to_string();
            write!(
                stream,
                "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
}

#[test]
fn a_turn_that_does_not_end_is_never_called_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let yes = json!({"session": "cli", "cancelled": true, "summary": "Stopping it"});
    let busy = (200, json!({"active_turns": [{"session_id": "cli"}]}));
    stand_in(&root, (200, yes), busy.clone());
    let (_, v) = cancel(&root, "cli");
    assert_eq!(v["summary"], "Stopping it");
    assert_eq!(v["state"], "queued");
    assert_eq!(v["postcondition"]["holds"], false);
    assert!(
        v["next"][0]["command"].as_str().unwrap().contains("doctor"),
        "{v}"
    );

    let sense = "The turn in session `cli` runs in the `teams` sense";
    let no = json!({"session": "cli", "cancelled": false, "summary": sense});
    stand_in(&root, (200, no.clone()), busy.clone());
    let (out, v) = cancel(&root, "cli");
    assert_ne!(out.exit, 0);
    assert_eq!(v["error"]["code"], "turn_not_stopped");
    assert_eq!(v["error"]["problem"], sense);

    let broken = (500, json!({"error": {"message": "no"}}));
    stand_in(&root, broken.clone(), busy);
    let (_, v) = cancel(&root, "cli");
    assert_eq!(v["error"]["code"], "control_api_error");

    // It can't be told whether the sense's turn runs, so nothing is called stopped.
    stand_in(&root, (200, no), broken);
    let (_, v) = cancel(&root, "cli");
    assert_eq!(v["error"]["code"], "control_api_error");
}

#[test]
fn a_run_turn_that_fails_names_the_way_to_stop_what_may_still_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let broken = (500, json!({"error": {"message": "no"}}));
    stand_in(&root, broken, (200, json!({})));
    let bundle = root.to_str().unwrap();
    let args = ["run-turn", "--bundle", bundle, "--session", "cli"];
    let args = [&args[..], &["--message", "hi", "--json"]].concat();
    let args: Vec<String> = args.into_iter().map(String::from).collect();
    let out = run(&args, &mut Cursor::new(Vec::new()));
    let v: Value = serde_json::from_str(format!("{}{}", out.stdout, out.stderr).trim()).unwrap();
    assert_eq!(v["error"]["code"], "turn_failed", "{v}");
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(
        fix.contains(&format!("cancel --bundle {bundle} --session cli")),
        "{fix}"
    );
}

#[test]
fn doctor_fails_on_a_detached_turn_that_will_not_stop() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let turn = json!({"session": "cli", "transport": "cli", "running_ms": 900_000,
        "since_progress_ms": 900_000, "model_steps": 2, "last_tool": null, "stopping_ms": 90_000});
    stand_in(
        &root,
        (200, json!({})),
        (200, json!({"detached_turns": [turn]})),
    );
    let args = ["doctor", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
    let out = run(&args, &mut Cursor::new(Vec::new()));
    let text = format!("{}{}", out.stdout, out.stderr);
    let v: Value = serde_json::from_str(text.trim()).unwrap();
    let data = &v["data"];
    assert_eq!(data["detached_turns"][0]["agent"], "stop", "{v}");
    assert_eq!(data["ok"], false);
    let lines = data["lines"].as_array().unwrap();
    let line = lines.iter().find(|l| l["area"] == "turns").unwrap();
    assert_eq!(line["ok"], false);
}
