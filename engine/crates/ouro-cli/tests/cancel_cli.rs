//! `ouro-v2 cancel` stops one turn in the running daemon and says whether it ended.

use ouro_cli::{EXIT_DONE, EXIT_ERROR, Output, ax::validate_outcome, run};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
};
use ouro_daemon::{ControlClient, ControlConfig, ControlServer, Daemon, DaemonDescriptor};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
        json!({"session": "cli", "cancelled": true, "ended": true, "waiting": 0})
    );
    assert_eq!(v["postcondition"]["holds"], true);
    assert!(turn.join().unwrap().is_err(), "the waiting client hears it");
    assert!(server.client().health().is_ok());
}

fn listen(root: &Path) -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ouro_daemon::control_api::write_descriptor(
        root,
        &DaemonDescriptor {
            pid: 1,
            addr: listener.local_addr().unwrap().to_string(),
            token: "t".into(),
            agent: "stop".into(),
            started_at_ms: 0,
            #[cfg(unix)]
            process_start_token: None,
            #[cfg(windows)]
            windows_process: None,
            sense_socket: None,
            sense_socket_id: None,
        },
    )
    .unwrap();
    listener
}

/// A daemon that answers a cancel or a message with `answer` and `/v1/status` with `status`, each with its
/// HTTP status.
fn stand_in(root: &Path, answer: (u16, Value), status: (u16, Value)) {
    let listener = listen(root);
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
fn the_turn_that_takes_the_stopped_ones_place_is_not_mistaken_for_it() {
    let turn = |started: u64| json!({"session_id": "cli", "transport": "a2a", "conversation_id": "c", "started_ms": started});
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let answer = json!({"ok": true, "session": "cli", "cancelled": true, "stopped": turn(1),
        "waiting": 1, "summary": "Stopping"});
    stand_in(
        &root,
        (200, answer),
        (200, json!({"active_turns": [turn(2)]})),
    );
    let (out, v) = cancel(&root, "cli");
    assert_eq!(out.exit, 0);
    assert_eq!(
        v["summary"],
        "Stopped the turn in session `cli`. The daemon is still running, and the steps the turn finished are saved. The message waiting behind it is answered next."
    );
    assert_eq!(v["data"]["waiting"], 1);

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let over = json!({"ok": true, "session": "cli", "cancelled": false, "finished": true,
        "summary": "The turn has finished"});
    stand_in(
        &root,
        (200, over),
        (200, json!({"active_turns": [turn(1)]})),
    );
    let (out, v) = cancel(&root, "cli");
    assert_eq!(
        out.exit, 0,
        "a turn handing over its answer is no failure: {v}"
    );
    assert_eq!(v["data"]["cancelled"], false);
}

const NOT_FOUND: &str =
    "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

fn before_deadline<T>(deadline: Instant, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    while Instant::now() < deadline {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
            result => return result,
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "cancel did not finish",
    ))
}

// A single foreground server owns every request and reports any failure to the test.
// The child waits for each response, so no background accept or worker thread is needed.
fn serve_cancel(
    listener: TcpListener,
    child: &mut Child,
    reply: &str,
    early: bool,
) -> io::Result<(ExitStatus, usize)> {
    let deadline = Instant::now() + ControlClient::DEFAULT_READ_TIMEOUT;
    let mut cancels = 0;
    listener.set_nonblocking(true)?;
    while Instant::now() < deadline {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if let Some(status) = child.try_wait()? {
                    return Ok((status, cancels));
                }
                std::thread::yield_now();
                continue;
            }
            Err(e) => return Err(e),
        };
        stream.set_nonblocking(true)?;
        // Avoid reading ahead into the body. The early refusal needs unread data
        // in the socket, not just in a BufReader. These fixture requests fit in 4 KiB.
        let mut buf = [0; 4096];
        let mut used = 0;
        while !buf[..used].ends_with(b"\r\n\r\n") {
            if used == buf.len() {
                return Err(io::Error::other("cancel request headers did not end"));
            }
            before_deadline(deadline, || stream.read_exact(&mut buf[used..used + 1]))?;
            used += 1;
        }
        let head = std::str::from_utf8(&buf[..used]).map_err(io::Error::other)?;
        let mut lines = head.lines();
        let request = lines.next().unwrap_or_default();
        let mut words = request.split_whitespace();
        let (method, path) = (words.next(), words.next());
        let (wire, leave_body) = match (method, path) {
            (Some("POST"), Some("/v1/turns/cli/cancel")) => {
                cancels += 1;
                (reply, early)
            }
            (Some("GET"), Some("/v1/status")) => (
                "HTTP/1.1 200 OK\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"active_turns\":[]}",
                false,
            ),
            (Some("GET"), Some("/v1/health")) | (Some("POST"), Some("/v1/usage")) => (
                "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                false,
            ),
            _ => return Err(io::Error::other(format!("unexpected request: {request}"))),
        };
        if method == Some("POST") {
            let length = lines
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .filter(|n| (1..=buf.len()).contains(n))
                .ok_or_else(|| io::Error::other("missing or invalid request length"))?;
            if leave_body {
                if before_deadline(deadline, || stream.peek(&mut [0]))? != 1 {
                    return Err(io::Error::other("no request body to leave unread"));
                }
            } else {
                let mut received = 0;
                while received < length {
                    let n = before_deadline(deadline, || stream.read(&mut buf[received..length]))?;
                    if n == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    received += n;
                }
            }
        }
        let mut rest = wire.as_bytes();
        while !rest.is_empty() {
            let written = before_deadline(deadline, || stream.write(rest))?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            rest = &rest[written..];
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "cancel did not exit",
    ))
}

fn cancel_with_reply(reply: &str, early: bool, exit: i32) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let listener = listen(&root);
    let stdout = dir.path().join("stdout");
    let stderr = dir.path().join("stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    command.env_clear();
    #[cfg(windows)]
    command.env(
        "SystemRoot",
        std::env::var_os("SystemRoot").expect("Windows system directory"),
    );
    let mut child = command
        .env("HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .env("TMPDIR", dir.path())
        .env("TEMP", dir.path())
        .env("TMP", dir.path())
        // Nothing listens here: a command for this machine's daemon must not go through a proxy.
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .current_dir(dir.path())
        .args(["cancel", "--bundle"])
        .arg(&root)
        .args(["--session", "cli", "--json"])
        .stdin(Stdio::null())
        .stdout(File::create_new(&stdout).unwrap())
        .stderr(File::create_new(&stderr).unwrap())
        .spawn()
        .unwrap();
    let (status, cancels) = match serve_cancel(listener, &mut child, reply, early) {
        Ok(result) => result,
        Err(error) => {
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let killed = child.kill();
                let until = Instant::now() + ControlClient::DEFAULT_READ_TIMEOUT;
                let reaped = before_deadline(until, || {
                    child.try_wait()?.ok_or(io::ErrorKind::WouldBlock.into())
                });
                if let Err(why) = reaped {
                    panic!(
                        "{error}; failed to reap {}: {why}; kill: {killed:?}",
                        child.id()
                    );
                }
            }
            panic!("{error}");
        }
    };
    // A single synthetic outcome and its diagnostics must fit on one small page.
    for log in [&stdout, &stderr] {
        assert!(
            log.metadata().unwrap().len() <= 16 * 1024,
            "oversized {}",
            log.display()
        );
    }
    let stderr = std::fs::read_to_string(stderr).unwrap();
    assert!(stderr.is_empty(), "{stderr}");
    let v: Value = serde_json::from_slice(&std::fs::read(stdout).unwrap()).unwrap();
    assert_eq!(cancels, 1, "the daemon must get the operation once: {v}");
    assert_eq!(status.code(), Some(exit), "{v}");
    assert!(validate_outcome(&v).is_empty(), "{v}");
    if exit == EXIT_ERROR {
        assert_eq!(v["error"]["code"], "control_api_error", "{v}");
        assert_eq!(v["postcondition"]["holds"], false, "{v}");
        assert!(
            v["error"]["problem"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "{v}"
        );
        assert_eq!(
            v["error"]["fix"],
            format!(
                "run `ouro-v2 doctor --bundle {} --json`",
                ouro_core::ouro_cli::path_word(&root)
            ),
            "{v}"
        );
    }
    v
}

#[test]
fn cancel_keeps_a_complete_reply_when_the_daemon_closes_immediately() {
    let stopped = cancel_with_reply(
        "HTTP/1.1 200 OK\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{\"cancelled\":true}",
        false,
        EXIT_DONE,
    );
    assert_eq!(stopped["data"]["cancelled"], true, "{stopped}");
    assert_eq!(stopped["data"]["ended"], true, "{stopped}");
    let refused = cancel_with_reply(NOT_FOUND, false, EXIT_ERROR);
    assert_eq!(refused["error"]["problem"], "HTTP 404: request failed");
}

#[cfg(target_os = "macos")]
#[test]
fn cancel_reports_an_early_refusal_even_when_the_peer_leaves_the_request_unread() {
    let refused = cancel_with_reply(NOT_FOUND, true, EXIT_ERROR);
    assert_eq!(refused["error"]["problem"], "HTTP 404: request failed");
}

#[test]
fn cancel_reports_an_incomplete_reply_instead_of_claiming_the_turn_ended() {
    // Even valid JSON is not an answer if the promised last byte never came.
    let failed = cancel_with_reply(
        "HTTP/1.1 200 OK\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{\"cancelled\":true}",
        false,
        EXIT_ERROR,
    );
    let problem = failed["error"]["problem"].as_str().unwrap();
    assert!(problem.contains("read the daemon's reply"), "{failed}");
    assert!(!problem.starts_with("HTTP "), "{failed}");
}

#[test]
fn cancel_reports_a_disconnect_before_any_reply() {
    cancel_with_reply("", false, EXIT_ERROR);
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
    for unknown in [broken, (200, json!({}))] {
        stand_in(&root, (200, no.clone()), unknown);
        let (_, v) = cancel(&root, "cli");
        assert_eq!(v["error"]["code"], "control_api_error", "{v}");
    }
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
    let shown = ouro_core::ouro_cli::path_word(&root);
    assert!(
        fix.contains(&format!("cancel --bundle {shown} --session cli")),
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
