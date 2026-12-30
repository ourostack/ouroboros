//! A daemon that runs but doesn't answer is never taken for a stopped one.

use ouro_cli::{run, run_printing};
use ouro_daemon::read_descriptor;
use serde_json::{Value, json};
use std::io::{Cursor, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn bundle_in(dir: &Path) -> PathBuf {
    let root = dir.join("slow-daemon-test.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::create_dir_all(root.join("state")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "slow-daemon-test", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    root
}

/// Records this process as the agent's daemon, listening at `addr`.
fn record_daemon(root: &Path, addr: &str) {
    let desc = json!({"pid": std::process::id(), "addr": addr, "token": "t",
        "agent": "slow-daemon-test", "started_at_ms": 1});
    std::fs::write(root.join("state/daemon.json"), desc.to_string()).unwrap();
}

/// What `command` says about an agent whose daemon takes connections and says nothing, as one on
/// an overloaded machine does, and how long it took to say it.
fn ask(command: &[&str]) -> (i32, Value, Duration) {
    ask_after(0, command)
}

/// The same, of a daemon that answers its first `answers` requests and then goes silent.
fn ask_after(answers: usize, command: &[&str]) -> (i32, Value, Duration) {
    ask_with(answers, command, |_| (), |_, ()| ())
}

/// `answers` for a daemon that answers about its health and cuts off everything else.
const ONLY_HEALTH: usize = usize::MAX;

/// The same, with `before` done to the bundle ahead of the command and `after` once it's over.
fn ask_with<T>(
    answers: usize,
    command: &[&str],
    before: impl FnOnce(&Path) -> T,
    after: impl FnOnce(&Path, T),
) -> (i32, Value, Duration) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    // One turn, so there is a database.
    let bundle = root.to_str().unwrap();
    let turn = [
        "run-turn",
        "--synthetic",
        "--message",
        "hi",
        "--bundle",
        bundle,
    ]
    .map(String::from);
    assert_eq!(run(&turn, &mut Cursor::new(Vec::new())).exit, 0);
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap().to_string();
    if answers > 0 {
        let answering = silent.try_clone().unwrap();
        std::thread::spawn(move || {
            for _ in 0..answers {
                let (mut asked, _) = answering.accept().unwrap();
                let mut request = [0; 4096];
                let read = asked.read(&mut request).unwrap();
                if answers == ONLY_HEALTH
                    && !String::from_utf8_lossy(&request[..read]).contains("health")
                {
                    continue;
                }
                asked
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                    .unwrap();
            }
            // The next is cut off. Any after it wait, unanswered.
            drop(answering.accept());
        });
    }
    record_daemon(&root, &addr);

    let mut args: Vec<String> = command.iter().map(ToString::to_string).collect();
    args.extend(["--bundle", bundle, "--json"].map(String::from));
    let held = before(&root);
    let began = Instant::now();
    let out = run(&args, &mut Cursor::new(Vec::new()));
    let took = began.elapsed();
    after(&root, held);
    let now = read_descriptor(&root).expect("its record stays, or nothing could find it");
    assert_eq!(now.addr, addr, "no other daemon took its place");
    let text = format!("{}{}", out.stdout, out.stderr);
    let at = text.find('{').unwrap();
    let mut read = serde_json::Deserializer::from_str(&text[at..]).into_iter();
    (out.exit, read.next().unwrap().unwrap(), took)
}

#[test]
fn status_says_it_runs_and_does_not_wait_long() {
    let (_, v, took) = ask(&["status"]);
    assert_eq!(v["data"]["daemon_running"], true, "{v}");
    assert_eq!(v["data"]["ready"], false, "{v}");
    assert_eq!(v["data"]["status"], "not_answering", "{v}");
    assert_eq!(v["data"]["can_answer"], Value::Null, "{v}");
    let pid = format!(
        "(daemon running, pid {}, not answering)",
        std::process::id()
    );
    assert!(v["summary"].as_str().unwrap().contains(&pid), "{v}");
    assert!(took < Duration::from_secs(20), "{took:?}");
}

#[test]
fn senses_says_what_it_cannot_know() {
    let (_, v, _) = ask(&["senses"]);
    let summary = v["summary"].as_str().unwrap();
    assert!(summary.contains("running but not answering"), "{v}");
    assert_eq!(v["postcondition"]["checked"], false, "{v}");
}

#[test]
fn a_pause_the_daemon_has_not_confirmed_says_so() {
    // Silent all along, silent only once it is asked, and well but for this.
    for answers in [0, 1, ONLY_HEALTH] {
        for (flag, paused) in [("--pause", true), ("--resume", false)] {
            let (exit, v, _) = ask_after(answers, &["senses", flag]);
            assert_ne!(exit, 0, "{v}");
            assert_eq!(v["state"], "uncertain", "{v}");
            assert_eq!(v["data"]["paused"], paused, "the setting is saved: {v}");
            assert_eq!(v["postcondition"]["checked"], false, "{v}");
            assert_eq!(v["postcondition"]["holds"], Value::Null, "{v}");
            let summary = v["summary"].as_str().unwrap();
            assert!(summary.contains("hasn't confirmed it"), "{v}");
            let next = v["next"][0]["command"].as_str().unwrap();
            assert!(next.contains(flag), "asking again is what's left: {v}");
        }
    }
}

/// Holds SQLite's write lock, as a daemon frozen in the middle of a write does.
fn frozen_mid_write(root: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(root)).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    db
}

#[test]
fn a_pause_holds_when_the_daemon_froze_mid_write() {
    for (answers, flag, paused) in [
        (0, "--pause", true),
        (0, "--resume", false),
        (ONLY_HEALTH, "--pause", true),
        (ONLY_HEALTH, "--resume", false),
    ] {
        let before = |root: &Path| {
            let arc = ouro_arc::ArcStore::open_bundle(root).unwrap();
            arc.set_flag("paused", !paused, 1).unwrap();
            frozen_mid_write(root)
        };
        let after = |root: &Path, held: rusqlite::Connection| {
            drop(held);
            let arc = ouro_arc::ArcStore::open_bundle(root).unwrap();
            // The opposite, asked for earlier, reaches the daemon as it wakes.
            assert!(!arc.set_flag_if_newer("paused", !paused, 2).unwrap());
            assert_eq!(arc.flag("paused").unwrap(), paused);
        };
        let (exit, v, _) = ask_with(answers, &["senses", flag], before, after);
        assert_ne!(exit, 0, "{v}");
        assert_eq!(v["state"], "uncertain", "{v}");
        assert_eq!(v["data"]["paused"], paused, "{v}");
        let summary = v["summary"].as_str().unwrap();
        assert!(summary.contains("hasn't confirmed it"), "{v}");
    }
}

#[test]
fn a_pause_that_was_not_saved_says_messages_may_still_go_out() {
    let before = |root: &Path| {
        // Nothing can be renamed over a folder with something in it.
        std::fs::create_dir_all(root.join("state/pause.json/in-the-way")).unwrap();
        frozen_mid_write(root)
    };
    let (exit, v, _) = ask_with(0, &["senses", "--pause"], before, |_, held| drop(held));
    assert_ne!(exit, 0, "{v}");
    let problem = v["error"]["problem"].as_str().unwrap();
    for said in [
        "wasn't saved",
        "messages may still go out",
        "running but not answering",
    ] {
        assert!(problem.contains(said), "{said}: {v}");
    }
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(
        fix.contains("senses --bundle") && fix.contains("--pause"),
        "{v}"
    );
}

/// Following the usual advice, to ask again, would undo what the person chose since.
#[test]
fn a_resume_a_later_pause_overtook_says_the_pause_stands() {
    let later = |root: &Path| {
        let arc = ouro_arc::ArcStore::open_bundle(root).unwrap();
        arc.set_flag("paused", true, i64::MAX as u64).unwrap();
    };
    let (exit, v, _) = ask_with(ONLY_HEALTH, &["senses", "--resume"], later, |_, ()| ());
    assert_ne!(exit, 0, "{v}");
    assert_eq!(v["error"]["code"], "superseded", "{v}");
    let problem = v["error"]["problem"].as_str().unwrap();
    assert!(problem.contains("was paused after"), "{v}");
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(!fix.contains("--resume"), "{v}");
}

#[test]
fn down_says_it_is_still_running() {
    let (exit, v, _) = ask(&["down"]);
    assert_ne!(exit, 0, "{v}");
    assert_eq!(v["error"]["code"], "still_running", "{v}");
    let pid = format!("still running (pid {})", std::process::id());
    assert!(
        v["error"]["problem"].as_str().unwrap().contains(&pid),
        "{v}"
    );
}

#[test]
fn down_says_it_stopped_one_whose_last_reply_was_lost() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    record_daemon(&root, &listener.local_addr().unwrap().to_string());
    let record = root.join("state/daemon.json");
    let daemon = std::thread::spawn(move || {
        loop {
            let (mut asked, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let n = asked.read(&mut request).unwrap();
            let stop = request[..n].starts_with(b"POST /v1/actions/shutdown");
            let body = if stop { "" } else { "{\"ok\":true}" };
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{body}");
            asked.write_all(reply.as_bytes()).unwrap();
            if stop {
                return std::fs::remove_file(&record).unwrap();
            }
        }
    });

    let args = ["down", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
    let out = run(&args, &mut Cursor::new(Vec::new()));
    daemon.join().unwrap();
    assert_eq!(out.exit, 0, "{}{}", out.stdout, out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(v["data"]["was_running"], true, "{v}");
    let summary = v["summary"].as_str().unwrap();
    assert!(summary.starts_with("Stopped daemon"), "{v}");
}

#[test]
fn up_starts_no_second_daemon() {
    let (exit, v, _) = ask(&["up", "--synthetic"]);
    assert_ne!(exit, 0, "{v}");
    assert_eq!(v["error"]["code"], "daemon_not_answering", "{v}");
}

#[test]
fn backup_does_not_say_none_was_running() {
    let (exit, v, _) = ask(&["backup"]);
    assert_eq!(exit, 0, "{v}");
    assert!(v.to_string().contains("running but didn't answer"), "{v}");
}

#[test]
fn a_refusal_is_printed_before_it_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("slow-daemon-test.ouro");
    std::fs::create_dir_all(root.join("state")).unwrap();
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    silent.set_nonblocking(true).unwrap();
    let desc = json!({"pid": std::process::id(), "addr": silent.local_addr().unwrap().to_string(),
        "token": "t", "agent": "slow-daemon-test", "started_at_ms": 1});
    std::fs::write(root.join("state/daemon.json"), desc.to_string()).unwrap();
    for refused in [["sessions", "some-id"], ["obligations", "--all"]] {
        let bundle = ["--bundle", root.to_str().unwrap()];
        let args = [refused, bundle].concat().into_iter().map(String::from);
        let args: Vec<String> = args.collect();
        let mut printed = false;
        run_printing(&args, &mut Cursor::new(Vec::new()), None, |out| {
            assert_eq!(out.exit, 2, "{out:?}");
            assert!(silent.accept().is_err(), "the daemon was asked first");
            printed = true;
        });
        assert!(printed);
        assert!(silent.accept().is_ok(), "the daemon was told: {refused:?}");
    }
}

#[test]
fn failed_status_is_counted_after_the_answer() {
        for (status_code, body, problem) in [
            (500, r#"{"error":"broken"}"#, "HTTP 500"),
            (200, r#"{"ready":"invalid"}"#, "invalid daemon status reply"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = bundle_in(dir.path());
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            record_daemon(&root, &server.server_addr().to_string());
            let (sent, received) = std::sync::mpsc::channel();
            let daemon = std::thread::spawn(move || {
                while let Some(mut request) = server.recv_timeout(Duration::from_secs(3)).unwrap() {
                    match request.url() {
                        "/v1/health" => {
                            request.respond(tiny_http::Response::from_string(r#"{"ok":true}"#)).unwrap();
                        }
                        "/v1/status" => {
                            request.respond(tiny_http::Response::from_string(body).with_status_code(status_code)).unwrap();
                        }
                        "/v1/usage" => {
                            let mut body = String::new();
                            request.as_reader().read_to_string(&mut body).unwrap();
                            sent.send(serde_json::from_str::<Value>(&body).unwrap()).unwrap();
                            request.respond(tiny_http::Response::from_string("{}")).unwrap();
                            break;
                        }
                        other => panic!("unexpected request: {other}"),
                    }
                }
            });
            let args = ["status", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
            let out = run_printing(&args, &mut Cursor::new(Vec::new()), None, |out| {
                assert_ne!(out.exit, 0);
                assert!(received.try_recv().is_err(), "counted before printing");
            });
            let answer: Value = serde_json::from_str(&out.stdout).unwrap();
            assert_eq!(answer["error"]["code"], "arc_store_error");
            assert!(answer["error"]["problem"].as_str().unwrap().contains(problem), "{answer}");
            let usage = received.recv_timeout(Duration::from_secs(1)).expect("failed status was not counted");
            assert_eq!(usage["surface"], "status");
            assert_eq!(usage["kind"], "cli");
            assert_eq!(usage["ok"], false);
            daemon.join().unwrap();
            assert!(received.try_recv().is_err(), "counted more than once");
    }
}
