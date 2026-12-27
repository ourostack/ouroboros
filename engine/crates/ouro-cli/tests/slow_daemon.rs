//! A daemon that runs but doesn't answer is never taken for a stopped one.

use ouro_cli::run;
use ouro_daemon::read_descriptor;
use serde_json::{Value, json};
use std::io::Cursor;
use std::net::TcpListener;
use std::time::{Duration, Instant};

/// What `command` says about an agent whose daemon takes connections and says nothing, as one on
/// an overloaded machine does, and how long it took to say it.
fn ask(command: &[&str]) -> (i32, Value, Duration) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("slow-daemon-test.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::create_dir_all(root.join("state")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "slow-daemon-test", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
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
    let desc = json!({"pid": std::process::id(), "addr": addr, "token": "t",
        "agent": "slow-daemon-test", "started_at_ms": 1});
    std::fs::write(root.join("state/daemon.json"), desc.to_string()).unwrap();

    let mut args: Vec<String> = command.iter().map(ToString::to_string).collect();
    args.extend(["--bundle", bundle, "--json"].map(String::from));
    let began = Instant::now();
    let out = run(&args, &mut Cursor::new(Vec::new()));
    let took = began.elapsed();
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
