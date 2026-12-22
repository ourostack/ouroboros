#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! The events sense end to end: relayed webhooks become one line each in the events log, and
//! `schedule_task` with `on_event` wakes the agent when one matches, with no turn while it waits.

use ouro_arc::{
    JobMonitor, KIND_JOB_MONITORS, TASK_WATCHING, events_log_path, parse_iso8601_utc_ms,
};
use ouro_core::{ManualClock, Trust};
use ouro_daemon::heart::monitors::scan;
use ouro_daemon::senses::events::{Relay, append, line, pull, spawn_relay};
use ouro_daemon::{BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn make_bundle(dir: &Path, events: Option<Value>) -> PathBuf {
    let root = dir.join("watcher.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    let mut senses = json!({"cli": {"enabled": true}});
    if let Some(events) = events {
        senses["events"] = events;
    }
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "watcher",
            "outward": {"provider": "synthetic", "model": "synthetic-outward"},
            "inner": {"provider": "synthetic", "model": "synthetic-inner"},
            "senses": senses,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    root
}

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    clock: Arc<ManualClock>,
    daemon: Arc<Daemon>,
}

fn world(events: Option<Value>) -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), events);
    let clock = Arc::new(ManualClock::new(
        parse_iso8601_utc_ms("2026-12-21T18:00:00Z").unwrap(),
    ));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    World {
        _dir: dir,
        root,
        clock,
        daemon,
    }
}

impl World {
    fn call(&self, tool: &str, input: Value) -> (Value, bool) {
        self.clock.advance(1_000);
        let mut req = TurnRequest::new("cli", &format!("/tool {tool} {input}"));
        req.trust = Trust::Family;
        self.daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel))
            .unwrap();
        let history: Vec<Value> = serde_json::from_str(
            &std::fs::read_to_string(self.root.join("state/sessions/cli.history.json")).unwrap(),
        )
        .unwrap();
        let block = history
            .iter()
            .rev()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .find(|b| b["type"] == "tool_result")
            .unwrap();
        let text = block["content"].as_str().unwrap();
        let body = serde_json::from_str(text).unwrap_or_else(|_| json!(text));
        (body, block["is_error"].as_bool().unwrap_or(false))
    }

    fn record(&self, id: &str) -> JobMonitor {
        let rec = self
            .daemon
            .arc_store()
            .unwrap()
            .get_record(KIND_JOB_MONITORS, id)
            .unwrap()
            .unwrap();
        serde_json::from_value(rec.body).unwrap()
    }

    fn status(&self, id: &str) -> String {
        let arc = self.daemon.arc_store().unwrap();
        arc.get_scheduled_task(id).unwrap().unwrap().body.status
    }

    fn hear(&self, lines: &[&str]) {
        let lines: Vec<String> = lines.iter().map(|l| (*l).to_string()).collect();
        append(&self.root, &lines).unwrap();
    }
}

#[test]
fn github_and_app_store_events_read_as_one_line_each() {
    let gh = |kind: &str, payload: Value| {
        line(&json!({"source": "github", "type": kind, "payload": payload}))
    };
    let repo = json!({"full_name": "ourostack/ouroboros"});
    assert_eq!(
        gh(
            "pull_request",
            json!({"action": "closed", "number": 2857, "repository": repo, "pull_request": {"merged": true, "title": "Wake agents"}})
        ),
        "github ourostack/ouroboros#2857 pull_request closed merged \"Wake agents\""
    );
    assert_eq!(
        gh(
            "pull_request",
            json!({"action": "opened", "number": 9, "repository": repo, "pull_request": {"title": "Hi"}})
        ),
        "github ourostack/ouroboros#9 pull_request opened \"Hi\""
    );
    assert_eq!(
        gh(
            "check_suite",
            json!({"action": "completed", "repository": repo, "check_suite": {"conclusion": "success", "pull_requests": [{"number": 2857}], "app": {"slug": "github-actions"}}})
        ),
        "github ourostack/ouroboros#2857 check_suite completed success github-actions"
    );
    assert_eq!(
        gh(
            "check_run",
            json!({"action": "created", "repository": repo, "check_run": {"status": "queued", "name": "coverage", "pull_requests": [], "check_suite": {"head_branch": "main"}}})
        ),
        "github ourostack/ouroboros@main check_run created queued \"coverage\""
    );
    assert_eq!(
        gh(
            "check_run",
            json!({"action": "completed", "repository": repo, "check_run": {"conclusion": "failure", "name": "xray", "head_branch": "x", "pull_requests": [{"number": 1}, {"number": 2}]}})
        ),
        "github ourostack/ouroboros#1,#2 check_run completed failure \"xray\""
    );
    assert_eq!(
        gh(
            "workflow_run",
            json!({"action": "completed", "repository": repo, "workflow_run": {"conclusion": "success", "name": "Coverage", "head_branch": "main"}})
        ),
        "github ourostack/ouroboros@main workflow_run completed success \"Coverage\""
    );
    assert_eq!(
        gh(
            "pull_request_review",
            json!({"action": "submitted", "repository": repo, "pull_request": {"number": 3}, "review": {"state": "approved", "user": {"login": "ari"}}})
        ),
        "github ourostack/ouroboros#3 pull_request_review submitted approved by ari"
    );
    assert_eq!(
        gh(
            "issue_comment",
            json!({"action": "created", "repository": repo, "issue": {"number": 4}, "sender": {"login": "ari"}})
        ),
        "github ourostack/ouroboros#4 issue_comment created by ari"
    );
    assert_eq!(
        gh(
            "push",
            json!({"ref": "refs/heads/main", "repository": repo, "pusher": {"name": "ari"}})
        ),
        "github ourostack/ouroboros@main push by ari"
    );
    assert_eq!(
        gh("ping", json!({"repository": repo})),
        "github ourostack/ouroboros ping"
    );
    assert_eq!(
        line(
            &json!({"source": "appstore", "type": "appStoreVersionAppVersionStateUpdated", "query": {"app": "Anyhoo"},
            "payload": {"data": {"attributes": {"oldValue": "WAITING_FOR_REVIEW", "newValue": "IN_REVIEW"}}}})
        ),
        "appstore Anyhoo appStoreVersionAppVersionStateUpdated WAITING_FOR_REVIEW -> IN_REVIEW"
    );
    assert_eq!(
        line(&json!({"source": "appstore", "type": "webhookPingCreated", "payload": {"data": {}}})),
        "appstore app webhookPingCreated"
    );
    assert_eq!(
        line(&json!({"source": "other", "type": "thing"})),
        "other thing"
    );
}

#[test]
fn an_event_monitor_wakes_on_a_matching_event_and_not_on_older_ones() {
    let w = world(None);
    w.hear(&["github ourostack/ouroboros#2857 check_suite completed success github-actions"]);
    let (body, is_error) = w.call(
        "schedule_task",
        json!({"title": "PR 2857 green", "prompt": "Tell Ari it's green.",
               "on_event": "^github ourostack/ouroboros#2857 check_suite completed", "max_wakes": 2}),
    );
    assert!(!is_error, "{body}");
    let id = body["monitor_id"].as_str().unwrap().to_string();
    assert!(
        body["note"].as_str().unwrap().contains("up to 2 times"),
        "{body}"
    );
    assert_eq!(w.status(&id), TASK_WATCHING);
    let now = w.daemon.clock().now_ms();
    // The event heard before the monitor was set doesn't wake it.
    assert!(scan(&w.daemon, now).fired.is_empty());

    w.hear(&[
        "github ourostack/ouroboros#2856 check_suite completed failure github-actions",
        "github ourostack/ouroboros#2857 check_suite completed success github-actions",
    ]);
    assert_eq!(scan(&w.daemon, now).fired, vec![id.clone()]);
    let wake = w.record(&id).wake.unwrap();
    assert_eq!(
        wake.lines,
        vec!["github ourostack/ouroboros#2857 check_suite completed success github-actions"]
    );
    assert!(!wake.last);

    let (list, _) = w.call("list_scheduled_tasks", json!({}));
    let task = list["scheduled_tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
        .unwrap();
    assert_eq!(task["title"], "PR 2857 green");

    let woke = BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::new(SyntheticModel),
        SchedulerConfig::default(),
    )
    .tick();
    assert_eq!(woke.tasks_ran, vec![id.clone()]);
    let arc = w.daemon.arc_store().unwrap();
    let receipt = arc.latest_habit_receipt(&id).unwrap().unwrap();
    assert_eq!(receipt.outcome, "completed");
}

#[test]
fn an_interrupted_wake_does_not_hide_a_working_event_monitor() {
    let w = world(None);
    let arc = w.daemon.arc_store().unwrap();
    let mut ids = Vec::new();
    for max in [2, 1] {
        let (body, error) = w.call(
            "schedule_task",
            json!({"title": "Check result", "prompt": "Report it.", "on_event": "^result", "max_wakes": max}),
        );
        assert!(!error, "{body}");
        ids.push(body["monitor_id"].as_str().unwrap().to_string());
    }
    w.hear(&["result ready"]);
    let now = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, now).fired.len(), 2);
    for token in ["first", "second"] {
        arc.claim_due_scheduled_task(now, token, true, &[])
            .unwrap()
            .unwrap();
    }
    assert_eq!(
        arc.reconcile_interrupted_scheduled_tasks().unwrap().len(),
        2
    );
    let before = w.record(&ids[0]);
    for include_completed in [true, false] {
        let (body, error) = w.call(
            "list_scheduled_tasks",
            json!({"include_completed": include_completed}),
        );
        assert!(!error, "{body}");
        let tasks = body["scheduled_tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), if include_completed { 2 } else { 1 });
        let working = tasks.iter().find(|t| t["id"] == ids[0]).unwrap();
        assert_eq!(working["status"], "watching", "{working}");
        assert_eq!(working["enabled"], true);
        if include_completed {
            let last = tasks.iter().find(|t| t["id"] == ids[1]).unwrap();
            assert_eq!(last["status"], "interrupted");
            assert_eq!(last["enabled"], false);
        }
    }
    assert_eq!(w.status(&ids[0]), "interrupted");
    assert_eq!(w.record(&ids[0]), before);
    w.clock.advance(86_400_000);
    let (active, _) = w.call("list_scheduled_tasks", json!({"include_completed": false}));
    assert_eq!(active["scheduled_tasks"], json!([]));
    assert!(
        arc.claim_due_scheduled_task(now + 60_000, "again", true, &[])
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_event_monitor_says_when_nothing_matched_before_it_expired() {
    let w = world(None);
    let (body, is_error) = w.call(
        "schedule_task",
        json!({"title": "Mini back", "prompt": "Check the mini.", "on_event": "^tailscale aris-mac-mini online", "expires_in_minutes": 1}),
    );
    assert!(!is_error, "{body}");
    assert!(body["note"].as_str().unwrap().contains("(once)"), "{body}");
    let id = body["monitor_id"].as_str().unwrap().to_string();
    w.clock.advance(61_000);
    let now = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, now).fired, vec![id.clone()]);
    let wake = w.record(&id).wake.unwrap();
    assert_eq!((wake.reason.as_str(), wake.last), ("expired", true));

    let prompts = Arc::new(Mutex::new(Vec::new()));
    struct Keep(Arc<Mutex<Vec<String>>>);
    impl ouro_core::ModelExecutor for Keep {
        fn complete(
            &self,
            req: &ouro_core::ModelRequest,
            cancel: &ouro_core::CancelToken,
        ) -> Result<ouro_core::ModelStream, ouro_core::ModelError> {
            let text = req
                .messages
                .iter()
                .map(|m| m.text())
                .collect::<Vec<_>>()
                .join("\n");
            self.0.lock().unwrap().push(text);
            SyntheticModel.complete(req, cancel)
        }
    }
    BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::new(Keep(Arc::clone(&prompts))),
        SchedulerConfig::default(),
    )
    .tick();
    let prompt = prompts.lock().unwrap().join("\n");
    assert!(
        prompt.contains("no event matched `^tailscale aris-mac-mini online` before it expired"),
        "{prompt}"
    );
    assert!(prompt.contains("The monitor is finished."), "{prompt}");
}

#[test]
fn a_matching_event_reads_as_an_event_in_the_wake() {
    let w = world(None);
    let (body, _) = w.call(
        "schedule_task",
        json!({"title": "Review", "prompt": "Ship it.", "on_event": "READY_FOR_DISTRIBUTION"}),
    );
    let id = body["monitor_id"].as_str().unwrap().to_string();
    // A rotated log is read again from its start.
    let log = events_log_path(&w.root);
    w.hear(&["older"]);
    let arc = w.daemon.arc_store().unwrap();
    let rec = arc.get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    let mut monitor = w.record(&id);
    monitor.offset = 1_000;
    arc.cas_update(
        KIND_JOB_MONITORS,
        &id,
        rec.generation,
        &serde_json::to_value(&monitor).unwrap(),
    )
    .unwrap();
    std::fs::write(&log, "appstore Anyhoo appStoreVersionAppVersionStateUpdated PENDING_DEVELOPER_RELEASE -> READY_FOR_DISTRIBUTION\n").unwrap();
    let now = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, now).fired, vec![id.clone()]);
    let rec = w.record(&id);
    assert!(rec.wake.as_ref().unwrap().last);
}

#[test]
fn schedule_task_refuses_an_event_monitor_it_cannot_keep() {
    let w = world(None);
    let (body, is_error) = w.call(
        "schedule_task",
        json!({"title": "t", "prompt": "p", "on_event": "x", "in_minutes": 5}),
    );
    assert!(
        is_error && body.to_string().contains("leave out the timing"),
        "{body}"
    );
    let (body, is_error) = w.call(
        "schedule_task",
        json!({"title": "t", "prompt": "p", "on_event": "("}),
    );
    assert!(
        is_error && body.to_string().contains("`on_event` is not a regex"),
        "{body}"
    );
    let (body, is_error) = w.call(
        "schedule_task",
        json!({"title": "t", "prompt": "p", "on_event": "x", "max_wakes": 0}),
    );
    assert!(
        is_error && body.to_string().contains("`max_wakes`"),
        "{body}"
    );
}

#[test]
fn the_events_log_is_moved_aside_once_long_and_lines_stay_one_per_event() {
    let dir = tempfile::tempdir().unwrap();
    let log = events_log_path(dir.path());
    append(dir.path(), &["a\nb".to_string()]).unwrap();
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "a b\n");
    std::fs::write(&log, vec![b'x'; 8 * 1024 * 1024]).unwrap();
    append(dir.path(), &["fresh".to_string()]).unwrap();
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "fresh\n");
    assert!(log.with_extension("log.1").exists());
}

/// A relay on loopback that answers each request with the next of `replies` (status, body),
/// and records each request's first line and Authorization header.
fn relay_server(replies: Vec<(u16, Value)>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for (status, body) in replies {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            loop {
                let mut l = String::new();
                if reader.read_line(&mut l).unwrap() <= 2 {
                    break;
                }
                request.push_str(&l);
            }
            let first = request.lines().next().unwrap_or_default().to_string();
            let auth = request
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or_default()
                .to_string();
            kept.lock().unwrap().push(format!("{first} | {auth}"));
            let text = body.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
            let _ = stream.flush();
            let mut rest = Vec::new();
            let _ = stream.set_read_timeout(Some(Duration::from_millis(10)));
            let _ = stream.read_to_end(&mut rest);
        }
    });
    (url, seen)
}

fn github_event(seq: u64, id: &str) -> Value {
    json!({"seq": seq, "id": id, "source": "github", "type": "ping", "received_at_ms": 1,
           "payload": {"repository": {"full_name": "ourostack/ouroboros"}}})
}

#[test]
fn pulled_events_are_written_once_and_the_cursor_kept() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "secret-pull-token\n").unwrap();
    let (url, seen) = relay_server(vec![
        (
            200,
            json!({"events": [github_event(1, "d1"), github_event(2, "d2")], "cursor": 2}),
        ),
        // The same event again (a crash before the cursor was kept) is written once.
        (
            200,
            json!({"events": [github_event(2, "d2"), github_event(3, "d3")], "cursor": 3}),
        ),
        (200, json!({"events": [], "cursor": 3})),
        (401, json!({"error": "unauthorized"})),
    ]);
    let w = world(Some(
        json!({"enabled": true, "relay": format!("{url}/"), "tokenFile": token}),
    ));
    let relay = Relay::of(&w.daemon).unwrap();
    assert_eq!(relay.url, url);
    assert_eq!(pull(&w.daemon, &relay, 0).unwrap(), 2);
    assert_eq!(pull(&w.daemon, &relay, 0).unwrap(), 1);
    assert_eq!(pull(&w.daemon, &relay, 0).unwrap(), 0);
    let err = pull(&w.daemon, &relay, 0).unwrap_err();
    assert!(err.contains("event relay"), "{err}");
    let log = std::fs::read_to_string(events_log_path(&w.root)).unwrap();
    assert_eq!(log.lines().count(), 3, "{log}");
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen[0].starts_with("GET /v1/events/watcher?after=0&wait=0"),
        "{seen:?}"
    );
    assert!(
        seen[1].starts_with("GET /v1/events/watcher?after=2&wait=0"),
        "{seen:?}"
    );
    assert!(seen[2].contains("after=3"), "{seen:?}");
    assert!(seen[0].ends_with("Bearer secret-pull-token"), "{seen:?}");

    std::fs::remove_file(&token).unwrap();
    assert!(
        pull(&w.daemon, &relay, 0)
            .unwrap_err()
            .contains("events token")
    );
}

#[test]
fn app_store_events_are_recorded_once_with_the_state_they_name() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "t").unwrap();
    // The attribute names Apple documents differ by event type.
    let event = |seq: u64, id: &str, kind: &str, attributes: Value| {
        json!({"seq": seq, "id": id, "source": "appstore", "type": kind, "query": {"app": "Anyhoo"},
               "received_at_ms": 1_797_876_060_000_u64, "payload": {"data": {"attributes": attributes}}})
    };
    let live = event(
        1,
        "e1",
        "appStoreVersionAppVersionStateUpdated",
        json!({"oldValue": "IN_REVIEW", "newValue": "READY_FOR_DISTRIBUTION"}),
    );
    let beta = event(
        2,
        "e2",
        "buildBetaDetailExternalBuildStateUpdated",
        json!({"oldExternalBuildState": "IN_BETA_REVIEW", "newExternalBuildState": "BETA_APPROVED"}),
    );
    let build = event(
        3,
        "e3",
        "buildUploadStateUpdated",
        json!({"newState": "COMPLETE"}),
    );
    let (url, _) = relay_server(vec![
        (
            200,
            json!({"events": [live, beta, github_event(4, "g1")], "cursor": 4}),
        ),
        (200, json!({"events": [live, build], "cursor": 5})),
    ]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    let relay = Relay::of(&w.daemon).unwrap();
    assert_eq!(pull(&w.daemon, &relay, 0).unwrap(), 3);
    assert_eq!(pull(&w.daemon, &relay, 0).unwrap(), 1);
    let kept = w
        .daemon
        .arc_store()
        .unwrap()
        .flight_events("2026-12-21")
        .unwrap();
    let kept: Vec<&Value> = kept.iter().filter(|e| e["event"] == "appstore").collect();
    let lines: Vec<&str> = kept.iter().map(|e| e["line"].as_str().unwrap()).collect();
    assert_eq!(
        lines,
        [
            "appstore Anyhoo appStoreVersionAppVersionStateUpdated IN_REVIEW -> READY_FOR_DISTRIBUTION",
            "appstore Anyhoo buildBetaDetailExternalBuildStateUpdated IN_BETA_REVIEW -> BETA_APPROVED",
            "appstore Anyhoo buildUploadStateUpdated -> COMPLETE",
        ]
    );
    assert_eq!(kept[0]["id"], "e1");
    assert_eq!(kept[0]["at_ms"], 1_797_876_060_000_u64);
    assert_eq!(kept[0]["payload"], live["payload"]);
}

#[test]
fn the_relay_is_set_up_only_by_an_enabled_events_sense_that_names_one() {
    assert!(Relay::of(&world(None).daemon).is_none());
    assert!(
        Relay::of(&world(Some(json!({"enabled": false, "relay": "https://r"}))).daemon).is_none()
    );
    assert!(Relay::of(&world(Some(json!({"enabled": true}))).daemon).is_none());
    let w = world(Some(
        json!({"enabled": true, "relay": "https://events.ouro.bot"}),
    ));
    let relay = Relay::of(&w.daemon).unwrap();
    assert!(
        relay
            .token_file
            .ends_with(".ouro-cli/v2/watcher/events-token"),
        "{relay:?}"
    );
    assert_eq!(relay.agent, "watcher");
}

#[test]
fn the_relay_thread_pulls_until_stopped_and_backs_off_after_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "t").unwrap();
    let (url, seen) = relay_server(vec![
        (500, json!({})),
        (200, json!({"events": [github_event(1, "d1")], "cursor": 1})),
    ]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    spawn_relay(Arc::clone(&w.daemon), Arc::clone(&stop));
    // No relay set up: nothing starts.
    spawn_relay(world(None).daemon, Arc::clone(&stop));
    let log = events_log_path(&w.root);
    let end = Instant::now() + Duration::from_secs(20);
    while !log.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("github ourostack/ouroboros ping")
    );
    assert_eq!(seen.lock().unwrap().len(), 2);
    let (lock, cvar) = &*stop;
    *lock.lock().unwrap() = true;
    cvar.notify_all();
}

fn netmap(peers: &[(&str, bool)]) -> String {
    let peers: Vec<Value> = peers
        .iter()
        .map(|(name, online)| json!({"Name": format!("{name}.tailnet.ts.net."), "Online": online}))
        .collect();
    serde_json::to_string_pretty(&json!({"Version": "1", "NetMap": {"Peers": peers}})).unwrap()
}

#[test]
fn a_tailscale_peer_going_online_or_offline_is_one_event_line() {
    use ouro_daemon::senses::events::{hear_tailscale, peer_changes};
    let mut known = std::collections::BTreeMap::new();
    let first: Value = serde_json::from_str(&netmap(&[("mini", false), ("laptop", true)])).unwrap();
    assert!(peer_changes(&mut known, &first).is_empty());
    assert!(peer_changes(&mut known, &json!({"Engine": {}})).is_empty());
    let odd = json!({"NetMap": {"Peers": [{"Name": "", "Online": true}, {"Name": "x"}]}});
    assert!(peer_changes(&mut known, &odd).is_empty());

    let w = world(None);
    let stream = format!(
        "Connected.\n{}\n{}\n{}\n",
        netmap(&[("mini", false), ("laptop", true)]),
        "{\"Version\": \"1\", \"Engine\": {\"RBytes\": 1}}",
        netmap(&[("mini", true), ("laptop", true)])
    );
    hear_tailscale(&w.daemon, stream.as_bytes()).unwrap();
    let log = events_log_path(&w.root);
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "tailscale mini online\n"
    );
    // The state is kept: a flip while the watcher was down is heard from the next netmap.
    let again = format!(
        "Connected.\n{}\n",
        netmap(&[("mini", false), ("laptop", true)])
    );
    hear_tailscale(&w.daemon, again.as_bytes()).unwrap();
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .ends_with("tailscale mini offline\n")
    );
    assert!(hear_tailscale(&w.daemon, "Connected.\n{nope".as_bytes()).is_err());
    // As tailscale really sends it: "Connected." goes to stderr, so stdout starts with JSON.
    let bare = format!("{}\n", netmap(&[("mini", true), ("laptop", true)]));
    hear_tailscale(&w.daemon, bare.as_bytes()).unwrap();
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .ends_with("tailscale mini online\n")
    );
}

#[cfg(unix)]
#[test]
fn the_tailscale_watcher_runs_the_command_until_stopped() {
    use ouro_daemon::senses::events::{spawn_tailscale, tailscale_command};
    assert_eq!(tailscale_command(&world(None).daemon), None);
    let on = world(Some(json!({"enabled": true, "tailscale": true})));
    assert_eq!(tailscale_command(&on.daemon).as_deref(), Some("tailscale"));
    let off = world(Some(json!({"enabled": true, "tailscale": false})));
    assert_eq!(tailscale_command(&off.daemon), None);

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("tailscale");
    let maps = dir.path().join("maps");
    std::fs::write(
        &maps,
        format!(
            "{}\n{}\n",
            netmap(&[("mini", false)]),
            netmap(&[("mini", true)])
        ),
    )
    .unwrap();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ \"$*\" = \"debug watch-ipn --initial\" ] || exit 2\necho Connected. >&2\ncat '{}'\nexec sleep 30\n",
            maps.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let w = world(Some(json!({"enabled": true, "tailscale": script})));
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    spawn_tailscale(Arc::clone(&w.daemon), Arc::clone(&stop));
    spawn_tailscale(world(None).daemon, Arc::clone(&stop));
    // A command that can't start is reported and tried again later.
    let missing = world(Some(
        json!({"enabled": true, "tailscale": dir.path().join("nope")}),
    ));
    spawn_tailscale(Arc::clone(&missing.daemon), Arc::clone(&stop));
    // Output it can't read, then an exit: reported, and started again after a pause.
    let broken = dir.path().join("broken");
    std::fs::write(&broken, "#!/bin/sh\nprintf 'Connected.\\n{nope'\n").unwrap();
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
    let bad = world(Some(json!({"enabled": true, "tailscale": broken})));
    let bad_daemon = Arc::clone(&bad.daemon);
    spawn_tailscale(bad_daemon, Arc::clone(&stop));
    let log = events_log_path(&w.root);
    let end = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&log).is_ok_and(|t| t.contains("online")) && Instant::now() < end
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "tailscale mini online\n"
    );
    let failed = || {
        bad.daemon
            .telemetry()
            .iter()
            .any(|e| e.name == "events_tailscale_failed")
    };
    while !failed() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(failed());
    let (lock, cvar) = &*stop;
    *lock.lock().unwrap() = true;
    cvar.notify_all();
    std::thread::sleep(Duration::from_millis(800));
}
