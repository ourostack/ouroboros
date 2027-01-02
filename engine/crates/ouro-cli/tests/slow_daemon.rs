//! A daemon that runs but doesn't answer is never taken for a stopped one.

use crate::patience::PATIENCE;
use ouro_cli::{run, run_printing};
use ouro_daemon::read_descriptor;
use serde_json::{Value, json};
use std::io::{Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// A made-up agent.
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

/// The same, after one turn, so there is a database.
fn bundle(dir: &Path) -> PathBuf {
    let root = bundle_in(dir);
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
    root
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
/// For one that answers about its health and its senses, and cuts off the rest.
const NO_STATUS: usize = usize::MAX - 1;
/// For one that answers about those, and that anything else failed.
const STATUS_FAILS: usize = usize::MAX - 2;

/// The same, with `before` done to the bundle ahead of the command and `after` once it's over.
fn ask_with<T>(
    answers: usize,
    command: &[&str],
    before: impl FnOnce(&Path) -> T,
    after: impl FnOnce(&Path, T),
) -> (i32, Value, Duration) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap().to_string();
    if answers > 0 {
        let answering = silent.try_clone().unwrap();
        std::thread::spawn(move || {
            for _ in 0..answers {
                let (mut asked, _) = answering.accept().unwrap();
                let mut request = [0; 4096];
                let read = asked.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                let health = request.contains("/v1/health");
                let known = health || request.contains("/v1/senses");
                let code = match answers {
                    ONLY_HEALTH if !health => continue,
                    NO_STATUS if !known => continue,
                    STATUS_FAILS if !known => "500 Internal Server Error",
                    _ => "200 OK",
                };
                asked
                    .write_all(format!("HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{{\"ok\":true}}").as_bytes())
                    .unwrap();
            }
            // The next is cut off. Any after it wait, unanswered.
            drop(answering.accept());
        });
    }
    record(&root, std::process::id(), &addr);
    let held = before(&root);
    let began = Instant::now();
    let (exit, v) = say(&root, command);
    let took = began.elapsed();
    after(&root, held);
    let now = read_descriptor(&root).expect("its record stays, or nothing could find it");
    assert_eq!(now.addr, addr, "no other daemon took its place");
    (exit, v, took)
}

/// The exit and answer of `command` for the bundle at `root`.
fn say(root: &Path, command: &[&str]) -> (i32, Value) {
    let mut args: Vec<String> = command.iter().map(ToString::to_string).collect();
    args.extend(["--bundle", root.to_str().unwrap(), "--json"].map(String::from));
    let out = run(&args, &mut Cursor::new(Vec::new()));
    let text = format!("{}{}", out.stdout, out.stderr);
    let at = text.find('{').unwrap();
    let mut read = serde_json::Deserializer::from_str(&text[at..]).into_iter();
    (out.exit, read.next().unwrap().unwrap())
}

/// Records a daemon with process `pid` at `addr`.
fn record(root: &Path, pid: u32, addr: &str) {
    let desc = json!({"pid": pid, "addr": addr, "token": "t",
        "agent": "slow-daemon-test", "started_at_ms": 1});
    std::fs::write(root.join("state/daemon.json"), desc.to_string()).unwrap();
}

/// An address that answers every request with `reply` and hangs up.
fn answers_with(reply: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for asked in listener.incoming() {
            let mut asked = asked.unwrap();
            // One that only looks whether anybody listens says nothing, and has gone.
            if asked.read(&mut [0; 4096]).is_ok_and(|read| read > 0) {
                let _ = asked.write_all(reply.as_bytes());
            }
        }
    });
    addr
}

#[test]
fn status_says_it_runs_and_does_not_wait_long() {
    let (_, v, took) = ask(&["status"]);
    assert_eq!(v["data"]["daemon_running"], true, "{v}");
    assert_eq!(v["data"]["ready"], false, "{v}");
    assert_eq!(v["data"]["status"], "not_answering", "{v}");
    assert_eq!(v["data"]["can_answer"], Value::Null, "{v}");
    assert_eq!(v["data"]["active_turns"], Value::Null, "{v}");
    let unread = v["data"]["state"]["unread"].as_array().unwrap();
    assert!(unread.contains(&json!("active_turns")), "{v}");
    assert_eq!(v["data"]["running_habits"], Value::Null, "{v}");
    assert!(unread.contains(&json!("running_habits")), "{v}");
    assert!(v["data"]["habits_held_since_ms"].is_null(), "{v}");
    assert!(unread.contains(&json!("habits_held_since_ms")), "{v}");
    let pid = format!(
        "(daemon running, pid {}, not answering)",
        std::process::id()
    );
    assert!(v["summary"].as_str().unwrap().contains(&pid), "{v}");
    assert!(took < Duration::from_secs(20), "{took:?}");
}

/// Turns the mail sense on.
fn with_mail(root: &Path) {
    let path = root.join("agent.json");
    let mut agent: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    agent["senses"] = json!({"mail": {"enabled": true}});
    std::fs::write(path, agent.to_string()).unwrap();
}

#[test]
fn status_does_not_call_a_silent_daemons_senses_down() {
    let (_, v, _) = ask_with(0, &["status"], with_mail, |_, ()| ());
    let mail = &v["data"]["self_healing"]["senses"]["mail"];
    assert_eq!(*mail, json!({"ok": null, "code": null}), "{v}");
    assert!(!v.to_string().contains("daemon_not_running"), "{v}");
}

/// `status` of an agent whose daemon answers with a status its own time limit cut short, with
/// `also` named as unread too, and the whole status it should have been.
fn ask_partial(also: Option<&str>) -> (i32, Value, Value) {
    ask_partial_with("status", also, |_| (), |_| ())
}

/// The same for `command`, once `before` has set the agent up and `edit` has changed what the
/// daemon answers.
fn ask_partial_with(
    command: &str,
    also: Option<&str>,
    before: impl FnOnce(&ouro_daemon::Daemon),
    edit: impl FnOnce(&mut Value),
) -> (i32, Value, Value) {
    ask_partial_with_call(command, also, before, edit, |args| {
        run(args, &mut Cursor::new(Vec::new()))
    })
}

fn ask_partial_with_call(
    command: &str,
    also: Option<&str>,
    before: impl FnOnce(&ouro_daemon::Daemon),
    edit: impl FnOnce(&mut Value),
    read: impl FnOnce(&[String]) -> ouro_cli::Output,
) -> (i32, Value, Value) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    with_mail(&root);
    let bundle = root.to_str().unwrap();
    let turn = [
        "run-turn",
        "--synthetic",
        "--message",
        "hi",
        "--bundle",
        bundle,
    ];
    let turn = turn.map(String::from);
    assert_eq!(run(&turn, &mut Cursor::new(Vec::new())).exit, 0);
    let daemon = ouro_daemon::Daemon::open(&root).unwrap();
    before(&daemon);
    let full = daemon.status().unwrap();
    let mut partial = {
        let _budget = ouro_arc::ReadBudget::enter(Duration::ZERO, || false);
        daemon.status().unwrap()
    };
    assert_eq!(partial["status"], "partial", "{partial}");
    let unread = partial["state"]["unread"].as_array_mut().unwrap();
    unread.extend(also.map(|part| json!(part)));
    edit(&mut partial);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    record(&root, std::process::id(), &addr.to_string());
    let finished = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&finished);
    let server = std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            let mut asked = match listener.accept() {
                Ok((asked, _)) => asked,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(error) => panic!("synthetic partial-status listener: {error}"),
            };
            asked.set_nonblocking(false).unwrap();
            asked
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            asked
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = [0; 4096];
            let n = asked.read(&mut request).unwrap();
            // One that only looks whether anybody listens says nothing, and has gone.
            if n == 0 {
                continue;
            }
            let status = request[..n].starts_with(b"GET /v1/status");
            let body = if status {
                partial.to_string()
            } else {
                "{\"ok\":true}".into()
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            asked.write_all(reply.as_bytes()).unwrap();
        }
    });
    let args = [command, "--bundle", bundle, "--json"].map(String::from);
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(&args)));
    finished.store(true, Ordering::Release);
    let joined = server.join();
    let out = match reply {
        Ok(out) => {
            joined.unwrap();
            out
        }
        Err(error) => {
            if let Err(worker_error) = joined {
                eprintln!("synthetic partial-status worker also panicked: {worker_error:?}");
            }
            std::panic::resume_unwind(error)
        }
    };
    assert!(
        TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_err(),
        "synthetic partial-status listener stayed open after its call"
    );
    let v = serde_json::from_str(&format!("{}{}", out.stdout, out.stderr)).unwrap();
    (out.exit, v, full)
}

#[test]
fn a_partial_status_listener_closes_when_its_call_unwinds() {
    let at = std::cell::RefCell::new(None);
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ask_partial_with_call(
            "status",
            None,
            |_| (),
            |_| (),
            |args| {
                let descriptor = read_descriptor(Path::new(&args[2])).unwrap();
                *at.borrow_mut() = Some(descriptor.addr.parse().unwrap());
                panic!("synthetic partial-status caller panic");
            },
        )
    }))
    .unwrap_err();
    assert_eq!(
        failed.downcast_ref::<&str>(),
        Some(&"synthetic partial-status caller panic")
    );
    assert!(
        TcpStream::connect_timeout(at.borrow().as_ref().unwrap(), Duration::from_secs(1)).is_err(),
        "synthetic partial-status listener survived unwinding"
    );
}

#[test]
fn a_local_retry_keeps_a_genuine_last_inbound_error_beside_measured_status() {
    let db = std::cell::RefCell::new(None);
    let (exit, answer, before) = ask_partial_with(
        "status",
        None,
        |daemon| *db.borrow_mut() = Some(ouro_arc::bundle_db_path(daemon.bundle().root())),
        |_| {
            rusqlite::Connection::open(db.borrow().as_ref().unwrap())
                .unwrap()
                .execute_batch(
                    "ALTER TABLE inbound_journal RENAME COLUMN seq TO synthetic_unread_seq",
                )
                .unwrap();
        },
    );
    assert_eq!(exit, 0, "{answer}");
    let data = &answer["data"];
    assert_eq!(data["ready"], true, "{answer}");
    assert_eq!(
        data["state"]["records"], before["state"]["records"],
        "{answer}"
    );
    assert!(data.get("last_inbound_ms").is_none(), "{answer}");
    assert!(
        data["last_inbound_error"].as_str().unwrap().contains("seq"),
        "{answer}"
    );
}

#[test]
fn a_genuine_local_read_error_is_reported_beside_a_live_partial_status() {
    for command in ["status", "doctor"] {
        let db = std::cell::RefCell::new(None);
        let (exit, answer, _) = ask_partial_with(
            command,
            None,
            |daemon| *db.borrow_mut() = Some(ouro_arc::bundle_db_path(daemon.bundle().root())),
            |_| {
                let writer = rusqlite::Connection::open(db.borrow().as_ref().unwrap()).unwrap();
                writer.execute_batch("DROP TABLE obligations").unwrap();
            },
        );
        assert_eq!(exit, ouro_cli::EXIT_REFUSED, "{answer}");
        if command == "doctor" {
            assert!(
                answer["data"]["status_read_error"]
                    .as_str()
                    .unwrap()
                    .contains("no such table: obligations"),
                "{answer}"
            );
            assert!(
                answer["data"]["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|finding| finding["code"] == "status_read_failed"),
                "{answer}"
            );
            continue;
        }
        assert_eq!(answer["data"]["daemon_running"], true, "{answer}");
        assert_eq!(answer["data"]["status"], "partial", "{answer}");
        let why = answer["data"]["state"]["read_error"].as_str().unwrap();
        assert!(
            why.contains("deadline expired") && why.contains("no such table: obligations"),
            "{answer}"
        );
        assert!(
            answer["data"]["message"]
                .as_str()
                .unwrap()
                .contains("no such table: obligations"),
            "{answer}"
        );
    }
}

#[test]
fn doctor_reads_a_pause_a_busy_daemon_had_no_time_to() {
    let connect = |partial: &mut Value| {
        for sense in partial["senses"]["senses"].as_array_mut().unwrap() {
            if sense["id"] == "mail" {
                sense["connected"] = json!(true);
                sense["paused"] = Value::Null;
            }
        }
    };
    let pause = |daemon: &ouro_daemon::Daemon| {
        daemon.set_sense_paused("mail", true).unwrap();
    };
    let (_, v, _) = ask_partial_with("doctor", None, pause, connect);
    let senses = v["data"]["senses"].as_array().unwrap();
    let mail = senses.iter().find(|s| s["sense"] == "mail").unwrap();
    assert_eq!(mail["ok"], false, "{mail}");
    assert_eq!(mail["code"], "sense_paused", "{mail}");
}

#[test]
fn status_keeps_a_late_self_healing_read_failure_in_its_canonical_answer() {
    let saved = std::cell::RefCell::new(None);
    let (exit, answer, before) = ask_partial_with(
        "status",
        None,
        |daemon| {
            let db = ouro_arc::bundle_db_path(daemon.bundle().root());
            let writer = rusqlite::Connection::open(&db).unwrap();
            let now: i64 = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
                .try_into()
                .unwrap();
            writer
                .execute(
                    "INSERT INTO side_effect_journal
                     (idempotency_key, action, digest, supports_idempotency, can_reconcile,
                      status, attempts, receipt, attempted_at_ms, resolved_at_ms, generation)
                     VALUES ('synthetic-send', 'sense.outbound', 'synthetic', 1, 1,
                             'receipt', 1, '{}', ?1, ?1, 1)",
                    [now],
                )
                .unwrap();
            writer.execute_batch(
                "INSERT INTO side_effect_payloads (idempotency_key, payload)
                 VALUES ('synthetic-send', '{\"transport\":\"mail\",\"conversation_id\":\"synthetic\",\"text\":\"made-up\"}')",
            ).unwrap();
            *saved.borrow_mut() = Some((db, daemon.status().unwrap()));
        },
        |reply| {
            let saved = saved.borrow();
            let (db, full) = saved.as_ref().unwrap();
            *reply = full.clone();
            assert!(reply["state"]["read_error"].is_null(), "{reply}");
            let writer = rusqlite::Connection::open(db).unwrap();
            writer
                .execute_batch(
                    "ALTER TABLE side_effect_payloads RENAME TO synthetic_late_status;
                 CREATE VIEW side_effect_payloads AS SELECT idempotency_key,
                 (WITH RECURSIVE slow(n) AS
                    (SELECT 1 UNION ALL SELECT n+1 FROM slow WHERE n<100000000)
                  SELECT original.payload FROM slow WHERE n=100000000) AS payload,
                 approval_checkpoint_id, approval_digest, payload_kind
                 FROM synthetic_late_status original",
                )
                .unwrap();
        },
    );
    assert_eq!(exit, ouro_cli::EXIT_REFUSED, "{answer}");
    let data = &answer["data"];
    assert_eq!(data["status"], "partial", "{answer}");
    assert_eq!(data["ready"], false, "{answer}");
    assert_eq!(
        data["state"]["records"], before["state"]["records"],
        "{answer}"
    );
    assert_eq!(data["diagnostics"], before["diagnostics"], "{answer}");
    assert!(
        data["self_healing"]["error"]
            .as_str()
            .unwrap()
            .contains("deadline expired"),
        "{answer}"
    );
    assert!(
        data["state"]["read_error"]
            .as_str()
            .unwrap()
            .contains("deadline expired"),
        "{answer}"
    );
    assert!(
        data["state"]["unread"]
            .as_array()
            .unwrap()
            .contains(&json!("self_healing")),
        "{answer}"
    );
    assert!(
        data["message"]
            .as_str()
            .unwrap()
            .contains("only partly read"),
        "{answer}"
    );
    assert!(
        answer["summary"].as_str().unwrap().contains("partly read"),
        "{answer}"
    );
    assert_eq!(answer["state"], "uncertain", "{answer}");
    assert_eq!(answer["postcondition"]["holds"], false, "{answer}");
}

#[test]
fn status_reads_what_a_busy_daemon_had_no_time_to() {
    let (exit, v, full) = ask_partial(None);
    assert_eq!(exit, 0, "{v}");
    let data = &v["data"];
    assert_eq!(data["daemon_running"], true, "{v}");
    for key in [
        "status",
        "ready",
        "message",
        "state",
        "paused",
        "senses",
        "pending_approvals",
        "running_jobs",
        "last_inbound_ms",
        "recent_turn_failures",
    ] {
        assert_eq!(data[key], full[key], "{key}: {v}");
    }

    // Only the daemon knows this one, so it stays unread and everything else is still filled in.
    let (exit, v, full) = ask_partial(Some("waiting_for_home"));
    assert_ne!(exit, 0, "{v}");
    let data = &v["data"];
    assert_eq!(data["status"], "partial", "{v}");
    assert_eq!(data["state"]["unread"], json!(["waiting_for_home"]), "{v}");
    let message = data["message"].as_str().unwrap();
    assert!(message.ends_with("Not read: waiting_for_home."), "{v}");
    assert_eq!(data["running_jobs"], full["running_jobs"], "{v}");
}

#[test]
fn status_reads_a_healthy_database_after_waiting_longer_than_its_read_limit() {
    let limit = Duration::from_secs(2);
    let (_, v, took) = ask_with(
        0,
        &["status"],
        |_| ouro_arc::ReadBudget::enter(limit, || false),
        |_, budget| drop(budget),
    );
    assert!(took > limit, "the daemon was waited for: {took:?}");
    assert!(v["data"]["state"]["read_error"].is_null(), "{v}");
    assert_eq!(v["data"]["pending_approvals"], 0, "{v}");
}

#[test]
fn status_is_counted_by_a_daemon_that_is_only_late() {
    let dir = tempfile::tempdir().unwrap();
    let late = TcpListener::bind("127.0.0.1:0").unwrap();
    let root = bundle(dir.path());
    record(
        &root,
        std::process::id(),
        &late.local_addr().unwrap().to_string(),
    );
    let (heard, requests) = mpsc::channel();
    let (printed, prints) = mpsc::channel();
    // Each request is read to its end, so only once its sender has stopped waiting.
    let daemon = std::thread::spawn(move || {
        for asked in late.incoming() {
            let mut request = Vec::new();
            let _ = asked.unwrap().read_to_end(&mut request);
            let request = String::from_utf8(request).unwrap();
            let accounting = request.starts_with("POST /v1/usage ");
            if accounting {
                assert!(
                    prints.try_recv().is_ok(),
                    "the answer must be printed first"
                );
            }
            if heard.send(request).is_err() || accounting {
                return;
            }
        }
    });
    let args = ["status", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
    let mut printed_at = None;
    let out = run_printing(&args, &mut Cursor::new(Vec::new()), None, |_| {
        printed_at = Some(Instant::now());
        printed.send(()).unwrap();
    });
    assert_eq!(out.exit, 0, "{out:?}");
    let accounting_wait = printed_at.unwrap().elapsed();
    assert!(
        accounting_wait < Duration::from_secs(2),
        "{accounting_wait:?}"
    );
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(v["data"]["status"], "not_answering", "{v}");
    let mut counted = String::new();
    while !counted.starts_with("POST /v1/usage ") {
        counted = requests
            .recv_timeout(PATIENCE)
            .expect("the daemon is asked to count it");
    }
    let (_, use_of) = counted.split_once("\r\n\r\n").unwrap();
    let use_of: Value = serde_json::from_str(use_of).unwrap();
    assert_eq!(use_of["surface"], "status", "{use_of}");
    daemon.join().unwrap();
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
    let addr = listener.local_addr().unwrap().to_string();
    record(&root, std::process::id(), &addr);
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

/// Health answers that don't say how the daemon is.
const BROKEN: [(&str, &str); 5] = [
    ("closed with no answer", ""),
    (
        "cut one byte short",
        "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true",
    ),
    (
        "cut short with no length given",
        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"ok\":tr",
    ),
    (
        "empty",
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    ),
    (
        "an error",
        "HTTP/1.1 500 X\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    ),
];

/// Every command that would do the daemon's work itself, or say there is none to do, if it took
/// the daemon for a stopped one.
#[test]
fn a_broken_health_answer_never_means_the_daemon_is_off() {
    let commands: [&[&str]; 6] = [
        &["cancel", "--session", "cli"],
        &["run-turn", "--message", "hi"],
        &["approvals", "--checkpoint", "c", "--digest", "d"],
        &["chat"],
        &["mcp-serve", "--synthetic"],
        &["up", "--synthetic"],
    ];
    // Each waits its full minute, so they wait together.
    std::thread::scope(|all| {
        for command in commands {
            for (case, reply) in BROKEN {
                all.spawn(move || {
                    let dir = tempfile::tempdir().unwrap();
                    let root = bundle(dir.path());
                    record(&root, std::process::id(), &answers_with(reply));
                    let (exit, v) = say(&root, command);
                    assert_ne!(exit, 0, "{command:?}, {case}: {v}");
                    let code = &v["error"]["code"];
                    assert_eq!(code, "daemon_not_answering", "{command:?}, {case}: {v}");
                    let problem = v["error"]["problem"].as_str().unwrap();
                    assert!(problem.contains("is running (pid"), "{command:?}: {v}");
                });
            }
        }
    });
}

#[test]
fn cancel_says_a_daemon_that_is_off_is_off() {
    let gone = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    // The process has ended, and another program has its port by now.
    let mut ended = std::process::Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = ended.id();
    ended.wait().unwrap();
    let here = std::process::id();
    for left in [None, Some((here, gone)), Some((pid, answers_with("")))] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        if let Some((pid, addr)) = &left {
            record(&root, *pid, addr);
        }
        let (exit, v) = say(&root, &["cancel", "--session", "cli"]);
        assert_eq!(exit, 0, "{left:?}: {v}");
        let summary = v["summary"].as_str().unwrap();
        assert!(summary.contains("has no daemon running"), "{left:?}: {v}");
    }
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
    for refused in [["sessions", "--bogus"], ["obligations", "--bogus"]] {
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

/// What doctor says, with Teams on, of a daemon that answers as `answers` says.
fn doctor(answers: usize) -> Value {
    let teams_on = |root: &Path| {
        let path = root.join("agent.json");
        let mut agent: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        agent["senses"] = json!({"teams": {"enabled": true}});
        std::fs::write(path, agent.to_string()).unwrap();
    };
    ask_with(answers, &["doctor"], teams_on, |_, ()| ()).1["data"].take()
}

#[test]
fn doctor_names_no_update_or_restart_for_a_daemon_that_is_only_slow() {
    for answers in [ONLY_HEALTH, NO_STATUS] {
        let build = doctor(answers)["build"].take();
        assert_eq!(build["ok"], true, "{build}");
        assert_eq!(build["unread"], true, "{build}");
        assert!(build["fix"].is_null(), "{build}");
        let says = build["says"].as_str().unwrap();
        assert!(says.contains("is running (pid"), "{says}");
    }
    // Still red, so one that hangs is seen, and it doesn't say the daemon stopped.
    let teams = doctor(ONLY_HEALTH)["senses"][0].take();
    assert_eq!(teams["ok"], false, "{teams}");
    assert_eq!(teams["code"], "daemon_not_answering", "{teams}");
}

#[test]
fn doctor_still_names_the_update_when_the_daemon_answered_that_its_status_failed() {
    let build = doctor(STATUS_FAILS)["build"].take();
    assert_eq!(build["ok"], false, "{build}");
    assert_eq!(build["installed_verified"], false, "{build}");
    assert!(build["fix"].as_str().unwrap().contains("update"), "{build}");
}

/// Records this process as the agent's daemon, listening at `addr`.
fn record_own_daemon(root: &Path, addr: &str) {
    let desc = json!({"pid": std::process::id(), "addr": addr, "token": "t",
        "agent": "slow-daemon-test", "started_at_ms": 1});
    std::fs::write(root.join("state/daemon.json"), desc.to_string()).unwrap();
}

#[test]
fn failed_status_is_counted_after_the_answer() {
    for (status_code, body, problem, json_mode) in [
        (500, r#"{"error":"broken"}"#, "HTTP 500", true),
        (500, r#"{"error":"broken"}"#, "HTTP 500", false),
        (
            200,
            r#"{"ready":"invalid"}"#,
            "invalid daemon status reply",
            true,
        ),
        (
            200,
            r#"{"ready":"invalid"}"#,
            "invalid daemon status reply",
            false,
        ),
    ] {
        let dir = tempfile::Builder::new()
            .prefix("status usage ")
            .tempdir()
            .unwrap();
        let root = bundle_in(dir.path());
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        record_own_daemon(&root, &server.server_addr().to_string());
        let (sent, received) = std::sync::mpsc::channel();
        let daemon = std::thread::spawn(move || {
            while let Some(mut request) = server.recv_timeout(Duration::from_secs(3)).unwrap() {
                match request.url() {
                    "/v1/health" => {
                        request
                            .respond(tiny_http::Response::from_string(r#"{"ok":true}"#))
                            .unwrap();
                    }

                    "/v1/status" => {
                        request
                            .respond(
                                tiny_http::Response::from_string(body)
                                    .with_status_code(status_code),
                            )
                            .unwrap();
                    }
                    "/v1/usage" => {
                        let mut body = String::new();
                        request.as_reader().read_to_string(&mut body).unwrap();
                        sent.send(serde_json::from_str::<Value>(&body).unwrap())
                            .unwrap();
                        request
                            .respond(tiny_http::Response::from_string("{}"))
                            .unwrap();
                        assert!(
                            server
                                .recv_timeout(Duration::from_millis(300))
                                .unwrap()
                                .is_none(),
                            "counted twice"
                        );
                        break;
                    }
                    other => panic!("unexpected request: {other}"),
                }
            }
        });
        let mut args = vec![
            "status".to_string(),
            "--bundle".to_string(),
            root.to_str().unwrap().to_string(),
        ];
        if json_mode {
            args.push("--json".to_string());
        }
        let out = run_printing(&args, &mut Cursor::new(Vec::new()), None, |out| {
            assert_eq!(out.exit, ouro_cli::EXIT_ERROR);
            assert!(received.try_recv().is_err(), "counted before printing");
        });
        if json_mode {
            let answer: Value = serde_json::from_str(&out.stdout).unwrap();
            assert!(out.stderr.is_empty());
            assert_eq!(answer["error"]["code"], "arc_store_error");
            assert!(
                answer["error"]["problem"]
                    .as_str()
                    .unwrap()
                    .contains(problem),
                "{answer}"
            );
        } else {
            assert!(out.stdout.is_empty());
            assert!(out.stderr.contains(problem), "{out:?}");
            assert!(
                out.stderr.contains(&format!(
                    "retry `ouro-v2 status --bundle {}` or run `ouro-v2 doctor --bundle {}`",
                    ouro_core::ouro_cli::shell_word(root.to_str().unwrap()),
                    ouro_core::ouro_cli::shell_word(root.to_str().unwrap())
                )),
                "{out:?}"
            );
        }
        let usage = received
            .recv_timeout(Duration::from_secs(1))
            .expect("failed status was not counted");
        assert_eq!(usage["surface"], "status");
        assert_eq!(usage["kind"], "cli");
        assert_eq!(usage["ok"], false);
        daemon.join().unwrap();
        assert!(received.try_recv().is_err(), "counted more than once");
    }
}

#[test]
fn failed_local_status_is_counted_when_daemon_is_slow() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    db.execute_batch("BEGIN EXCLUSIVE; CREATE TABLE boot(x);")
        .unwrap();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    record_own_daemon(&root, &server.server_addr().to_string());
    let (sent, received) = std::sync::mpsc::channel();
    let daemon = std::thread::spawn(move || {
        while let Some(mut request) = server.recv_timeout(Duration::from_secs(10)).unwrap() {
            match request.url() {
                "/v1/health" => request
                    .respond(tiny_http::Response::from_string(r#"{"ok":true}"#))
                    .unwrap(),
                "/v1/status" => {
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_secs(3));
                        drop(request);
                    });
                }
                "/v1/usage" => {
                    let mut body = String::new();
                    request.as_reader().read_to_string(&mut body).unwrap();
                    sent.send(serde_json::from_str::<Value>(&body).unwrap())
                        .unwrap();
                    request
                        .respond(tiny_http::Response::from_string("{}"))
                        .unwrap();
                    assert!(
                        server
                            .recv_timeout(Duration::from_millis(300))
                            .unwrap()
                            .is_none(),
                        "counted twice"
                    );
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
    assert!(
        answer["error"]["problem"]
            .as_str()
            .unwrap()
            .contains("locked"),
        "{answer}"
    );
    let usage = received
        .recv_timeout(Duration::from_secs(1))
        .expect("failed status was not counted");
    assert_eq!(usage["surface"], "status");
    assert_eq!(usage["ok"], false);
    daemon.join().unwrap();
}

#[test]
fn failed_status_does_not_wait_for_a_slow_usage_reply() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    record_own_daemon(&root, &server.server_addr().to_string());
    let daemon = std::thread::spawn(move || {
        while let Some(request) = server.recv_timeout(Duration::from_secs(3)).unwrap() {
            match request.url() {
                "/v1/health" => request
                    .respond(tiny_http::Response::from_string(r#"{"ok":true}"#))
                    .unwrap(),
                "/v1/status" => request
                    .respond(tiny_http::Response::from_string("{}").with_status_code(500))
                    .unwrap(),
                "/v1/usage" => {
                    std::thread::sleep(Duration::from_secs(2));
                    drop(request);
                    break;
                }
                other => panic!("unexpected request: {other}"),
            }
        }
    });
    let args = ["status", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
    let mut printed_at = None;
    let out = run_printing(&args, &mut Cursor::new(Vec::new()), None, |_| {
        printed_at = Some(Instant::now());
    });
    assert_ne!(out.exit, 0);
    // Allow scheduling slack over #4790's 100 ms while still rejecting the two-second wait.
    assert!(printed_at.unwrap().elapsed() < Duration::from_secs(1));
    daemon.join().unwrap();
}

#[test]
fn status_does_not_contact_an_exited_daemons_reused_port() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let desc = json!({"pid": 0, "addr": listener.local_addr().unwrap().to_string(),
        "token": "t", "agent": "slow-daemon-test", "started_at_ms": 1});
    std::fs::write(root.join("state/daemon.json"), desc.to_string()).unwrap();
    let args = ["status", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
    let out = run(&args, &mut Cursor::new(Vec::new()));
    assert_eq!(out.exit, 0, "{out:?}");
    let answer: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(answer["data"]["daemon_running"], false);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
#[ignore = "child process for status exit test"]
fn status_daemon_process() {
    std::thread::sleep(Duration::from_secs(30));
}

#[test]
fn failed_status_does_not_count_after_daemon_exits() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "slow_daemon::status_daemon_process"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let desc = json!({"pid": child.id(), "addr": server.server_addr().to_string(),
        "token": "t", "agent": "slow-daemon-test", "started_at_ms": 1});
    std::fs::write(root.join("state/daemon.json"), desc.to_string()).unwrap();
    let (exited, wait_for_exit) = std::sync::mpsc::channel();
    let daemon = std::thread::spawn(move || {
        while let Some(request) = server.recv_timeout(Duration::from_secs(5)).unwrap() {
            match request.url() {
                "/v1/health" => request
                    .respond(tiny_http::Response::from_string(r#"{"ok":true}"#))
                    .unwrap(),
                "/v1/status" => {
                    request
                        .respond(tiny_http::Response::from_string("{}").with_status_code(500))
                        .unwrap();
                    wait_for_exit.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert!(
                        server
                            .recv_timeout(Duration::from_millis(500))
                            .unwrap()
                            .is_none(),
                        "the exited daemon was asked to count"
                    );
                    break;
                }
                other => panic!("unexpected request after exit: {other}"),
            }
        }
    });
    let args = ["status", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
    let out = run_printing(&args, &mut Cursor::new(Vec::new()), None, |_| {
        child.kill().unwrap();
        child.wait().unwrap();
        exited.send(()).unwrap();
    });
    assert_eq!(out.exit, ouro_cli::EXIT_ERROR);
    daemon.join().unwrap();
}

#[test]
fn slow_daemon_counts_a_successful_local_status() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    record_own_daemon(&root, &server.server_addr().to_string());
    let (sent, received) = std::sync::mpsc::channel();
    let daemon = std::thread::spawn(move || {
        while let Some(mut request) = server.recv_timeout(Duration::from_secs(5)).unwrap() {
            match request.url() {
                "/v1/health" => request
                    .respond(tiny_http::Response::from_string(r#"{"ok":true}"#))
                    .unwrap(),
                "/v1/status" => {
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_secs(3));
                        drop(request);
                    });
                }
                "/v1/usage" => {
                    let mut body = String::new();
                    request.as_reader().read_to_string(&mut body).unwrap();
                    sent.send(serde_json::from_str::<Value>(&body).unwrap())
                        .unwrap();
                    request
                        .respond(tiny_http::Response::from_string("{}"))
                        .unwrap();
                    assert!(
                        server
                            .recv_timeout(Duration::from_millis(300))
                            .unwrap()
                            .is_none()
                    );
                    break;
                }
                other => panic!("unexpected request: {other}"),
            }
        }
    });
    let args = ["status", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
    let out = run_printing(&args, &mut Cursor::new(Vec::new()), None, |_| {
        assert!(received.try_recv().is_err(), "counted before printing");
    });
    assert_eq!(out.exit, 0);
    let answer: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(answer["data"]["status"], "not_answering");
    let usage = received.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(usage["surface"], "status");
    assert_eq!(usage["ok"], true);
    daemon.join().unwrap();
}

#[test]
fn failed_status_appears_in_real_daemon_ax_usage() {
    failed_status_in_real_daemon(false);
    failed_status_in_real_daemon(true);
}

fn failed_status_in_real_daemon(corrupt_config: bool) {
    use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel};
    use std::process::Command;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let _server = ControlServer::start(
        Arc::clone(&daemon),
        Arc::new(SyntheticModel),
        None,
        ControlConfig::default(),
    )
    .unwrap();
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    let config = std::fs::read(root.join("agent.json")).unwrap();
    if corrupt_config {
        std::fs::write(root.join("agent.json"), "{").unwrap();
    } else {
        // A damaged status table must not prevent the daemon from recording usage.
        db.execute_batch("ALTER TABLE episodes RENAME TO saved_episodes;")
            .unwrap();
    }
    let status = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["status", "--json", "--bundle"])
        .arg(&root)
        .output()
        .unwrap();
    assert_eq!(status.status.code(), Some(ouro_cli::EXIT_ERROR));
    let answer: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(status.stderr.is_empty(), "{status:?}");
    if corrupt_config {
        assert_eq!(answer["error"]["code"], "bundle_unreadable", "{answer}");
        std::fs::write(root.join("agent.json"), config).unwrap();
    } else {
        assert_eq!(answer["error"]["code"], "arc_store_error", "{answer}");
        assert!(
            answer["error"]["problem"]
                .as_str()
                .unwrap()
                .contains("HTTP 500"),
            "{answer}"
        );
        db.execute_batch("ALTER TABLE saved_episodes RENAME TO episodes;")
            .unwrap();
    }
    let usage = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["ax", "usage", "--json", "--bundle"])
        .arg(&root)
        .output()
        .unwrap();
    assert!(usage.status.success(), "{usage:?}");
    let report: Value = serde_json::from_slice(&usage.stdout).unwrap();
    let status = report["data"]["surfaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|surface| surface["kind"] == "cli" && surface["name"] == "status")
        .unwrap();
    assert_eq!(status["calls"], 1, "{report}");
    assert_eq!(status["errors"], 1, "{report}");
}

#[test]
fn failed_bundle_status_does_not_contact_starting_or_exited_daemons() {
    for starting in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle_in(dir.path());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let startup = starting.then(|| ouro_daemon::control_api::Startup::begin(&root).unwrap());
        record(
            &root,
            if starting { std::process::id() } else { 0 },
            &listener.local_addr().unwrap().to_string(),
        );
        std::fs::write(root.join("agent.json"), "{").unwrap();
        let args = ["status", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
        let out = run(&args, &mut Cursor::new(Vec::new()));
        assert_eq!(out.exit, ouro_cli::EXIT_ERROR, "{out:?}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(startup);
    }
}

#[cfg(unix)]
#[test]
fn status_does_not_contact_a_reused_live_pid() {
    for corrupt_config in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle_in(dir.path());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        record_own_daemon(&root, &listener.local_addr().unwrap().to_string());
        let path = root.join("state/daemon.json");
        let mut desc = read_descriptor(&root).unwrap();
        let current = ouro_sandbox::inspect_exactly(desc.pid).unwrap().unwrap();
        desc.process_start_token = Some(current.start_token.wrapping_add(1));
        std::fs::write(path, serde_json::to_vec(&desc).unwrap()).unwrap();
        if corrupt_config {
            std::fs::write(root.join("agent.json"), "{").unwrap();
        }
        let args = ["status", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
        let out = run(&args, &mut Cursor::new(Vec::new()));
        assert_eq!(
            out.exit,
            if corrupt_config {
                ouro_cli::EXIT_ERROR
            } else {
                0
            },
            "{out:?}"
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn failed_status_does_not_count_against_a_replaced_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_in(dir.path());
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    record_own_daemon(&root, &server.server_addr().to_string());
    let daemon = std::thread::spawn(move || {
        while let Some(request) = server.recv_timeout(Duration::from_secs(3)).unwrap() {
            match request.url() {
                "/v1/health" => request
                    .respond(tiny_http::Response::from_string(r#"{"ok":true}"#))
                    .unwrap(),
                "/v1/status" => {
                    request
                        .respond(tiny_http::Response::from_string("{}").with_status_code(500))
                        .unwrap();
                    assert!(
                        server
                            .recv_timeout(Duration::from_millis(500))
                            .unwrap()
                            .is_none(),
                        "the replaced daemon was asked to count"
                    );
                    break;
                }
                other => panic!("unexpected request: {other}"),
            }
        }
    });
    let args = ["status", "--bundle", root.to_str().unwrap(), "--json"].map(String::from);
    let out = run_printing(&args, &mut Cursor::new(Vec::new()), None, |_| {
        let mut desc = read_descriptor(&root).unwrap();
        desc.token = "replacement".into();
        std::fs::write(
            root.join("state/daemon.json"),
            serde_json::to_vec(&desc).unwrap(),
        )
        .unwrap();
    });
    assert_eq!(out.exit, ouro_cli::EXIT_ERROR);
    daemon.join().unwrap();
}
