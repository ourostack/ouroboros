//! The events sense end to end: relayed webhooks become one line each in the events log, and
//! `schedule_task` with `on_event` wakes the agent when one matches, with no turn while it waits.

use ouro_arc::{
    JobMonitor, KIND_JOB_MONITORS, TASK_WATCHING, events_log_path, parse_iso8601_utc_ms,
};
use ouro_core::{Clock, ManualClock, Trust};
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
    let id = body["watch_id"].as_str().unwrap().to_string();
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
fn an_event_monitor_says_when_nothing_matched_before_it_expired() {
    let w = world(None);
    let (body, is_error) = w.call(
        "schedule_task",
        json!({"title": "Mini back", "prompt": "Check the mini.", "on_event": "^tailscale aris-mac-mini online", "expires_in_minutes": 1}),
    );
    assert!(!is_error, "{body}");
    assert!(body["note"].as_str().unwrap().contains("(once)"), "{body}");
    let id = body["watch_id"].as_str().unwrap().to_string();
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
    assert!(prompt.contains("The watch is finished."), "{prompt}");
}

#[test]
fn a_matching_event_reads_as_an_event_in_the_wake() {
    let w = world(None);
    let (body, _) = w.call(
        "schedule_task",
        json!({"title": "Review", "prompt": "Ship it.", "on_event": "READY_FOR_DISTRIBUTION"}),
    );
    let id = body["watch_id"].as_str().unwrap().to_string();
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
        json!({"title": "t", "prompt": "p", "on_event": "(", "in_minutes": 0, "every_minutes": 0}),
    );
    assert!(
        is_error && body.to_string().contains("`on_event` is not a regex"),
        "{body}"
    );
    let (body, is_error) = w.call(
        "schedule_task",
        json!({"title": "t", "prompt": "p", "on_event": "x", "max_wakes": -1}),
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
    relay_server_before_reply(replies, || {})
}

fn relay_server_before_reply(
    replies: Vec<(u16, Value)>,
    before_reply: impl Fn() + Send + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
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
            before_reply();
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

fn watch(w: &World, pattern: &str) -> Value {
    let (reply, error) = w.call(
        "schedule_task",
        json!({"title": "Watch", "prompt": "Tell me.", "on_event": pattern}),
    );
    assert!(!error && reply["watch_id"].is_string(), "{reply}");
    reply
}

/// Leaves the record of a pull that found nothing.
fn pulled(w: &World) {
    let arc = w.daemon.arc_store().unwrap();
    arc.put_record("event_relay", "cursor", &json!({"cursor": 0, "at_ms": 1}))
        .unwrap();
}

/// What the relay answers an unsigned webhook when it has a secret for `source`, and when not
/// (apps/event-relay/src/event-log.ts, `accept`, in ouro-work-substrate).
fn wired(source: &str) -> (u16, Value) {
    let error = format!("the {source} signature does not match this agent's secret");
    (401, json!({"ok": false, "error": error}))
}

/// A stand-in that answers after the check's limit leaves the source unknown, so tests that ask it
/// accept that too, and never a claim that the watch won't fire. `source_warning_tests` and
/// `source_reply_tests` check what each answer means without waiting for one.
fn unknown(reply: &Value) -> bool {
    assert!(!reply.to_string().contains("won't fire"), "{reply}");
    match reply.get("warning") {
        Some(warning) => warning.as_str().unwrap().contains("couldn't verify"),
        None => reply["note"]
            .as_str()
            .unwrap()
            .contains("doesn't say which repositories"),
    }
}

fn sources(repositories: Value) -> (u16, Value) {
    (
        200,
        json!({"agent": "watcher", "github": {"configured": true, "repositories": repositories}}),
    )
}

#[test]
fn a_quiet_configured_source_can_deliver_a_pr_closure_after_setup() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "test").unwrap();
    let closed = json!({
        "seq": 1, "id": "closure", "source": "github", "type": "pull_request",
        "received_at_ms": parse_iso8601_utc_ms("2026-12-21T18:00:02Z").unwrap(),
        "payload": {"repository": {"full_name": "example/project"}, "number": 42,
                    "action": "closed", "pull_request": {"merged": true, "title": "Ship"}}
    });
    let (url, asked) = relay_server(vec![wired("github"), sources(json!(["Example/Project"]))]);
    // The pull has its own stand-in, so an unread setup answer can't be taken for its events.
    let (events, seen) = relay_server(vec![(200, json!({"events": [closed], "cursor": 1}))]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    pulled(&w);
    let reply = watch(&w, "^github example/project#42 pull_request closed");
    if !unknown(&reply) {
        assert!(reply.get("warning").is_none(), "{reply}");
        assert_eq!(
            *asked.lock().unwrap(),
            [
                "POST /v1/hooks/watcher/github HTTP/1.1 | ",
                "GET /v1/agents/watcher/sources HTTP/1.1 | Authorization: Bearer test"
            ]
        );
    }
    let id = reply["watch_id"].as_str().unwrap();
    assert_eq!(w.status(id), TASK_WATCHING);
    assert!(!events_log_path(&w.root).exists());
    let arc = w.daemon.arc_store().unwrap();
    let kept = arc.get_record("event_relay", "cursor").unwrap().unwrap();
    assert_eq!(kept.body, json!({"cursor": 0, "at_ms": 1}));
    assert!(scan(&w.daemon, w.daemon.clock().now_ms()).fired.is_empty());

    w.clock.advance(1_000);
    let relay = Relay {
        url: events,
        ..Relay::of(&w.daemon).unwrap()
    };
    assert_eq!(pull(&w.daemon, &relay, 0).unwrap(), 1);
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("GET /v1/events/watcher?after=0&wait=0 "));
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()).fired, [id]);
    assert_eq!(
        w.record(id).wake.unwrap().lines,
        ["github example/project#42 pull_request closed merged \"Ship\""]
    );
    let ran = BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::new(SyntheticModel),
        SchedulerConfig::default(),
    )
    .tick();
    assert_eq!(ran.tasks_ran, [id]);
    assert_eq!(w.status(id), "completed");
}

#[test]
fn a_local_event_still_wakes_a_watch_on_a_repository_the_relay_does_not_list() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "test").unwrap();
    let (url, _) = relay_server(vec![
        wired("github"),
        sources(json!(["another/project", "example/project-tools"])),
        wired("github"),
        sources(json!([])),
        wired("github"),
        sources(json!([])),
        wired("github"),
        sources(json!([])),
    ]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    pulled(&w);
    for (pattern, line) in [
        (
            r"(?i)^github example/project#(7|8) issue_comment",
            "github example/project#7 issue_comment edited",
        ),
        (
            r"github example/project@main push",
            "github example/project@main push",
        ),
        (
            r"^github\s+example/project#42\s+pull_request closed",
            "github example/project#42 pull_request closed",
        ),
        (
            r"^github(\s+)example/project#43",
            "github example/project#43 issues opened",
        ),
    ] {
        let reply = watch(&w, pattern);
        // A slow answer reads as unknown, so the exact words are checked in `source_warning_tests`.
        assert!(
            reply["warning"].is_string()
                || reply["note"]
                    .as_str()
                    .unwrap()
                    .contains("doesn't say which repositories"),
            "{reply}"
        );
        let id = reply["watch_id"].as_str().unwrap();
        assert_eq!(w.status(id), TASK_WATCHING);
        w.hear(&[line]);
        assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()).fired, [id]);
    }
}

#[test]
fn an_unknown_repository_list_keeps_the_note_without_claiming_delivery_will_fail() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "test").unwrap();
    for answer in [
        sources(Value::Null),
        (404, json!({"error": "not found"})),
        (401, json!({"error": "private diagnostic"})),
        (500, json!({"error": "private diagnostic"})),
        (
            200,
            json!({"agent": "another", "github": {"configured": true, "repositories": []}}),
        ),
        sources(json!(["not a repository"])),
        sources(json!([false])),
    ] {
        let (url, _) = relay_server(vec![wired("github"), answer]);
        let w = world(Some(
            json!({"enabled": true, "relay": url, "tokenFile": token}),
        ));
        pulled(&w);
        let reply = watch(&w, r"^github example/project\s+ping$");
        assert!(unknown(&reply), "{reply}");
        assert!(!reply.to_string().contains("private diagnostic"));
    }
}

#[test]
fn a_pattern_covering_multiple_repositories_does_not_ask_for_a_list() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "test").unwrap();
    let patterns = [
        "^github example/project#7|^github example/other#8",
        "^github example/project.*#7",
        "^github example/project",
        r"^github example/project\s*.*",
        r"^github(\s+)example/project#7|^github(\s+)example/other#7",
    ];
    let (url, seen) = relay_server(vec![wired("github"); patterns.len()]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    pulled(&w);
    for pattern in patterns {
        let reply = watch(&w, pattern);
        assert!(unknown(&reply), "{reply}");
    }
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|r| r.starts_with("POST /v1/hooks/"))
    );
}

#[test]
fn an_unverified_watch_still_hears_an_edit_to_an_existing_comment() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "test").unwrap();
    let edited = json!({
        "seq": 1, "id": "edit", "source": "github", "type": "issue_comment",
        "received_at_ms": parse_iso8601_utc_ms("2026-12-21T18:00:02Z").unwrap(),
        "payload": {"repository": {"full_name": "example/project"}, "issue": {"number": 7},
                    "action": "edited", "sender": {"login": "reviewer"}}
    });
    let (url, _) = relay_server(vec![
        (500, json!({"ok": false, "error": "private diagnostic"})),
        (200, json!({"events": [edited], "cursor": 1})),
    ]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    pulled(&w);
    let reply = watch(&w, "^github example/project#7 issue_comment");
    let warning = reply["warning"].as_str().unwrap();
    assert!(
        warning.contains("couldn't verify") && warning.contains("updated_at"),
        "{warning}"
    );
    w.clock.advance(1_000);
    pull(&w.daemon, &Relay::of(&w.daemon).unwrap(), 0).unwrap();
    let id = reply["watch_id"].as_str().unwrap();
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()).fired, [id]);
    assert_eq!(
        w.record(id).wake.unwrap().lines,
        ["github example/project#7 issue_comment edited by reviewer"]
    );
}

#[test]
fn setup_does_not_probe_unnamed_sources_and_distinguishes_unknown_answers() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "test").unwrap();
    let (url, seen) = relay_server(vec![
        // None of these is the relay saying which sources it takes.
        (401, json!({"error": "private diagnostic"})),
        (404, json!("private diagnostic")),
        (202, json!({"accepted": true})),
    ]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    let warning = watch(&w, "^github ping")["warning"].to_string();
    assert!(warning.contains("hasn't pulled"), "{warning}");
    pulled(&w);
    for pattern in [
        "^a2a ",
        "^tailscale host online",
        "pull_request closed",
        "github-actions",
        "desk online",
        "^github x|^desk y",
    ] {
        let reply = watch(&w, pattern);
        assert!(reply.get("warning").is_none(), "{reply}");
    }
    assert!(seen.lock().unwrap().is_empty());
    for pattern in ["^github ping", "(?i)^AppStore Example", "^desk news"] {
        let reply = watch(&w, pattern);
        let warning = reply["warning"].as_str().unwrap();
        assert!(
            warning.contains("couldn't verify") && warning.contains("wake_on: line"),
            "{warning}"
        );
        assert!(
            !warning.contains("won't fire") && !warning.contains("private diagnostic"),
            "{warning}"
        );
    }
}

#[test]
fn setup_reports_unknown_when_a_refusal_arrives_after_the_check_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "test").unwrap();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let held = Arc::clone(&release);
    let (url, _) = relay_server_before_reply(
        vec![(
            404,
            json!({"ok": false, "error": "this agent takes no desk webhooks"}),
        )],
        move || {
            let (lock, ready) = &*held;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = ready.wait(released).unwrap();
            }
        },
    );
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    pulled(&w);
    let reply = watch(&w, r"(?i)^desk\s+news");
    // The stand-in cannot answer until the real product timeout has returned.
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    let warning = reply["warning"].as_str().unwrap();
    assert!(
        warning.contains("couldn't verify") && warning.contains("the relay check failed"),
        "{warning}"
    );
    assert!(!warning.contains("won't fire"), "{warning}");
    let id = reply["watch_id"].as_str().unwrap();
    assert_eq!(w.status(id), TASK_WATCHING);
    w.hear(&["desk news"]);
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()).fired, [id]);
}

#[test]
fn a_source_the_relay_takes_is_unverified_while_this_machine_cannot_pull() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "test").unwrap();
    // The pull is refused; the webhook address would still say the source is wired.
    let (url, seen) = relay_server(vec![(401, json!({"ok": false})), wired("github")]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    spawn_relay(Arc::clone(&w.daemon), Arc::clone(&stop));
    let failed = || {
        let arc = w.daemon.arc_store().unwrap();
        let kept = arc.get_record("event_relay", "cursor").unwrap();
        kept.is_some_and(|r| r.body["failing"].is_object())
    };
    crate::patience::eventually(failed);
    *stop.0.lock().unwrap() = true;
    stop.1.notify_all();
    assert!(failed() && seen.lock().unwrap().len() == 1);
    let reply = watch(&w, "^github ping");
    let warning = reply["warning"].as_str().unwrap();
    assert!(
        warning.contains("last pull from the relay failed"),
        "{warning}"
    );
}

#[test]
fn no_relay_is_different_from_an_unreadable_pull_token() {
    let w = world(None);
    let reply = watch(&w, "^github ping");
    assert!(
        reply["warning"].as_str().unwrap().contains("won't fire"),
        "{reply}"
    );
    // A local adapter can still supply the line.
    w.hear(&["github ping"]);
    assert_eq!(
        scan(&w.daemon, w.daemon.clock().now_ms()).fired,
        [reply["watch_id"].as_str().unwrap()]
    );

    let mixed = watch(
        &w,
        "^github example/project#42 issue_comment edited|^github example/project#42 pull_request closed",
    );
    let warning = mixed["warning"].as_str().unwrap();
    assert!(
        warning.contains("wake_on: line") && !warning.contains("gh pr view"),
        "{warning}"
    );
    let merged = watch(&w, "^github example/project#42 pull_request closed merged");
    let warning = merged["warning"].as_str().unwrap();
    assert!(
        warning.contains("match: ^MERGED$") && !warning.contains("CLOSED"),
        "{warning}"
    );

    let w = world(Some(
        json!({"enabled": true, "relay": "http://127.0.0.1:1", "tokenFile": w.root.join("missing")}),
    ));
    let reply = watch(&w, "^github ping");
    let warning = reply["warning"].as_str().unwrap();
    assert!(
        warning.contains("couldn't verify") && !warning.contains("missing"),
        "{warning}"
    );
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
fn a_late_event_wakes_only_monitors_set_before_the_relay_got_it() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "t").unwrap();
    let start = parse_iso8601_utc_ms("2026-12-21T18:00:00Z").unwrap();
    let at = |seq: u64, minutes: u64| {
        let mut event = github_event(seq, &format!("d{seq}"));
        event["received_at_ms"] = json!(start + minutes * 60_000);
        event
    };
    let (url, _) = relay_server(vec![(
        200,
        json!({"events": [at(1, 10), at(2, 119)], "cursor": 2}),
    )]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    let watch = |title: &str| {
        let input =
            json!({"title": title, "prompt": "p", "on_event": "^github ourostack/ouroboros ping$"});
        w.call("schedule_task", input).0["watch_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    // The machine is off from here until 20:00; the first event came at 18:10.
    let before = watch("before");
    w.clock.advance(60 * 60_000);
    let after = watch("after");
    w.clock.advance(60 * 60_000);
    assert_eq!(
        pull(&w.daemon, &Relay::of(&w.daemon).unwrap(), 0).unwrap(),
        2
    );
    let mut fired = scan(&w.daemon, w.daemon.clock().now_ms()).fired;
    fired.sort();
    let mut both = vec![before.clone(), after.clone()];
    both.sort();
    assert_eq!(fired, both);
    let old = "github ourostack/ouroboros ping (late, from 2026-12-21T18:10:00Z)";
    let new = "github ourostack/ouroboros ping (late, from 2026-12-21T19:59:00Z)";
    assert_eq!(w.record(&before).wake.unwrap().lines, [old, new]);
    assert_eq!(w.record(&after).wake.unwrap().lines, [new]);
}

#[test]
fn a_monitor_that_expired_while_the_machine_slept_still_hears_its_event() {
    use ouro_core::{CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream, Role};

    #[derive(Default)]
    struct Board(Mutex<String>);
    impl ModelExecutor for Board {
        fn complete(
            &self,
            req: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            *self.0.lock().unwrap() = req
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .and_then(ouro_mind::prompt::turn_context_of)
                .unwrap_or_default()
                .to_string();
            SyntheticModel.complete(req, cancel)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "t").unwrap();
    let start = parse_iso8601_utc_ms("2026-12-21T18:00:00Z").unwrap();
    let mut event = github_event(1, "d1");
    event["received_at_ms"] = json!(start + 30 * 60_000);
    let (url, _) = relay_server(vec![
        (200, json!({"events": [event], "cursor": 1})),
        (200, json!({"events": [], "cursor": 1})),
    ]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    w.daemon
        .arc_store()
        .unwrap()
        .set_machine("relay-machine")
        .unwrap();
    for name in ["match", "expire"] {
        let card = w.daemon.bundle().root().join("desk/relay").join(name);
        std::fs::create_dir_all(&card).unwrap();
        std::fs::write(card.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
    }
    let watch = |pattern: &str, card: &str| {
        let input = json!({"title": "t",
            "prompt": format!("Check relay/{card}."),
            "on_event": pattern, "expires_in_minutes": 60});
        w.call("schedule_task", input).0["watch_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (heard, unheard) = (watch("ping", "match"), watch("push", "expire"));
    let check = |expected: [(&str, bool); 2]| {
        let before = [w.record(&heard), w.record(&unheard)];
        let (brief, failed) = w.call("list_scheduled_tasks", json!({"include_completed":true}));
        assert!(!failed, "{brief}");
        let model = Board::default();
        let mut req = TurnRequest::new("cli:reader", "What is watching?");
        req.trust = Trust::Family;
        w.daemon.run_turn(&req, &model).unwrap();
        let board = model.0.into_inner().unwrap();
        let idle = expected.iter().filter(|(_, covered)| !covered).count();
        if idle == 0 {
            assert!(!board.contains("idle cards ("), "{board}");
        } else {
            assert!(board.contains(&format!("{idle} idle cards (")), "{board}");
        }
        assert!(!board.contains("work on open cards is unknown"), "{board}");
        for (i, id) in [&heard, &unheard].into_iter().enumerate() {
            let (detail, failed) = w.call("list_scheduled_tasks", json!({"id":id}));
            assert!(!failed, "{detail}");
            let row = brief["scheduled_tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == *id)
                .unwrap();
            assert_eq!(
                (
                    row["status"].as_str().unwrap(),
                    detail["scheduled_tasks"][0]["status"].as_str().unwrap(),
                ),
                (expected[i].0, expected[i].0),
                "brief: {brief}\ndetail: {detail}\nboard: {board}",
            );
            assert_eq!(w.record(id), before[i]);
        }
    };
    let scan = || scan(&w.daemon, w.daemon.clock().now_ms()).fired;
    check([("watching", true), ("watching", true)]);
    // It wakes two hours later, and scans before its first pull is back.
    w.clock.advance(2 * 60 * 60_000);
    assert!(scan().is_empty());
    check([("watching", true), ("watching", true)]);
    let relay = Relay::of(&w.daemon).unwrap();
    pull(&w.daemon, &relay, 0).unwrap();
    assert_eq!(scan(), std::slice::from_ref(&heard));
    assert_eq!(w.record(&heard).wake.unwrap().reason, "matched");
    check([("active", true), ("watching", true)]);
    // Once nothing more is waiting, the other one expires.
    pull(&w.daemon, &relay, 0).unwrap();
    assert_eq!(scan(), std::slice::from_ref(&unheard));
    assert_eq!(w.record(&unheard).wake.unwrap().reason, "expired");
    check([("active", true), ("active", false)]);
    let ran = BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::new(SyntheticModel),
        SchedulerConfig::default(),
    )
    .tick();
    assert_eq!(ran.tasks_ran.len(), 2);
    check([("completed", false), ("completed", false)]);
}

#[test]
fn a_monitor_reads_a_log_moved_aside_to_its_end() {
    let w = world(None);
    w.hear(&["before the monitor"]);
    let (body, _) = w.call(
        "schedule_task",
        json!({"title": "t", "prompt": "p", "on_event": "^(last|first)$"}),
    );
    let id = body["watch_id"].as_str().unwrap().to_string();
    w.hear(&["last"]);
    let log = events_log_path(&w.root);
    std::fs::rename(&log, log.with_extension("log.1")).unwrap();
    w.hear(&["first"]);
    scan(&w.daemon, w.daemon.clock().now_ms());
    assert_eq!(w.record(&id).wake.unwrap().lines, ["last", "first"]);
}

#[test]
fn doctor_says_when_this_machine_hears_no_events_and_what_it_missed() {
    use ouro_daemon::senses::events::doctor;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    let (url, _) = relay_server(vec![
        (200, json!({"events": [github_event(7, "d7")], "cursor": 7})),
        // Two answers to one long absence: 9 to 19 are gone, and then 21 to 23.
        (
            200,
            json!({"events": [github_event(8, "d8"), github_event(20, "d20")], "cursor": 20}),
        ),
        (
            200,
            json!({"events": [github_event(24, "d24")], "cursor": 24}),
        ),
    ]);
    assert!(doctor(&world(None).daemon).is_none());
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    let relay = Relay::of(&w.daemon).unwrap();
    let line = || {
        let line = doctor(&w.daemon).unwrap();
        let part = |key: &str| line[key].as_str().unwrap_or_default().to_string();
        let state = match (line["ok"] == true, line["unread"] == true) {
            (true, false) => "green",
            (true, true) => "unproven",
            (false, _) => "red",
        };
        (state, part("says"), part("fix"))
    };
    let (state, says, fix) = line();
    assert!(state == "red" && says.contains("events token"), "{says}");
    assert!(
        fix.starts_with("copy `") && fix.contains("another machine"),
        "{fix}"
    );
    // A token no header can carry is refused, and not printed.
    std::fs::write(&token, "secret\nsecond").unwrap();
    assert!(!pull(&w.daemon, &relay, 0).unwrap_err().contains("secret"));
    let (state, says, _) = line();
    assert!(state == "red" && !says.contains("secret"), "{says}");

    // A first pull starts where the relay's log does: nothing before it was missed.
    std::fs::write(&token, "t").unwrap();
    assert_eq!(line().0, "unproven");
    pull(&w.daemon, &relay, 0).unwrap();
    let green = (
        "green",
        "last asked the relay <1m ago".into(),
        String::new(),
    );
    assert_eq!(line(), green);
    // Just awake after an hour, before the next pull: no alarm.
    w.clock.advance(60 * 60_000);
    assert_eq!(line().0, "unproven");

    pull(&w.daemon, &relay, 0).unwrap();
    let first_gap = doctor(&w.daemon).unwrap()["problem"].clone();
    w.clock.advance(60_000);
    pull(&w.daemon, &relay, 0).unwrap();
    assert_eq!(doctor(&w.daemon).unwrap()["problem"], first_gap);
    let (state, says, _) = line();
    assert!(
        state == "red" && says.contains("dropped 14 events"),
        "{says}"
    );
    // A day later the gap is no longer news.
    w.clock.advance(25 * 60 * 60_000);
    assert_eq!(line().0, "unproven");
}

#[test]
fn a_missed_events_gap_is_told_once_across_a_day_and_the_next_gap_is_news() {
    use ouro_daemon::senses::events::doctor;
    use ouro_daemon::senses::peers::{CHECK_EVERY, Peer, check};
    use std::cell::RefCell;

    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "synthetic").unwrap();
    let (url, _) = relay_server(vec![
        (200, json!({"events": [github_event(7, "d7")], "cursor": 7})),
        (
            200,
            json!({"events": [github_event(20, "d20")], "cursor": 20}),
        ),
        (
            200,
            json!({"events": [github_event(24, "d24")], "cursor": 24}),
        ),
        (200, json!({"events": [], "cursor": 24})),
        (
            200,
            json!({"events": [github_event(40, "d40")], "cursor": 40}),
        ),
        (200, json!({"events": [], "cursor": 40})),
        (
            200,
            json!({"events": [github_event(60, "d60")], "cursor": 60}),
        ),
    ]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    let relay = Relay::of(&w.daemon).unwrap();
    pull(&w.daemon, &relay, 0).unwrap();
    w.clock.advance(60 * 60_000);
    pull(&w.daemon, &relay, 0).unwrap();
    let first = doctor(&w.daemon).unwrap();
    w.clock.advance(60_000);
    pull(&w.daemon, &relay, 0).unwrap();
    assert_eq!(doctor(&w.daemon).unwrap()["problem"], first["problem"]);
    assert!(
        doctor(&w.daemon).unwrap()["says"]
            .as_str()
            .unwrap()
            .contains("15 events")
    );

    let observer_dir = tempfile::tempdir().unwrap();
    let observer_root = make_bundle(observer_dir.path(), None);
    let peers_dir = observer_root.join("state/senses/a2a");
    std::fs::create_dir_all(&peers_dir).unwrap();
    std::fs::write(
        peers_dir.join("peers.json"),
        json!([
            {"name": "Watcher", "did": "did:key:synthetic", "url": "https://synthetic.invalid"}
        ])
        .to_string(),
    )
    .unwrap();
    let answers = RefCell::new(Vec::new());
    let probe = |_: &Peer| {
        Ok(json!({
            "name": "watcher", "metadata": {"ouro": {"machine": "synthetic"}}
        }))
    };
    let read = |_: &str, _: &str| Ok(answers.borrow().clone().into());
    let look = |daemon: &Daemon| {
        let mut line = doctor(&w.daemon).unwrap();
        line["area"] = json!("events");
        *answers.borrow_mut() = ouro_daemon::senses::events::doctor_lines(&line)
            .into_iter()
            .map(|mut line| {
                line["area"] = json!("events");
                line
            })
            .collect();
        check(
            daemon,
            &probe,
            &|_, _| None,
            &|_| Some(String::new()),
            &|_| false,
            &read,
            &|| Err("local status unavailable in this test".into()),
            std::path::Path::new("no-fleet-here.json"),
        )
        .unwrap();
        line
    };
    let count = |daemon: &Daemon| {
        daemon
            .arc_store()
            .unwrap()
            .list_scheduled_tasks()
            .unwrap()
            .len()
    };
    {
        let observer = Daemon::open(&observer_root)
            .unwrap()
            .with_clock(w.clock.clone());
        assert_eq!(look(&observer)["ok"], false);
        assert_eq!(count(&observer), 1);
        // Every ordinary peer read for the whole first day, not only reminder boundaries.
        for minute in 0..24 * 60 {
            w.clock.advance(CHECK_EVERY.as_millis() as u64);
            if (1..=3).contains(&minute) {
                // Finish catch-up, lose more events, and finish again within ten minutes.
                pull(&w.daemon, &relay, 0).unwrap();
            }
            look(&observer);
            assert_eq!(count(&observer), if minute < 29 { 1 } else { 2 });
        }
    }
    let observer = Daemon::open(&observer_root)
        .unwrap()
        .with_clock(w.clock.clone());
    look(&observer);
    assert_eq!(count(&observer), 2, "restart does not announce a known gap");
    // A later loss has a new durable identity and a new notice.
    pull(&w.daemon, &relay, 0).unwrap();
    w.clock.advance(30 * 60_000);
    let second = look(&observer);
    assert_ne!(second["problem"], first["problem"]);
    assert_eq!(second["ok"], false);
    assert_eq!(count(&observer), 3);
}

#[test]
fn unfinished_catch_up_survives_time_restart_and_two_losses_between_notice_reads() {
    use ouro_daemon::senses::events::{doctor, doctor_lines};
    use ouro_daemon::senses::peers::{Doctor, tell_red};
    use std::cell::RefCell;

    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "synthetic").unwrap();
    let (url, _) = relay_server(vec![
        (200, json!({"events":[github_event(7,"d7")],"cursor":7})),
        (200, json!({"events":[github_event(20,"d20")],"cursor":20})),
        (200, json!({"events":[github_event(21,"d21")],"cursor":21})),
        (200, json!({"events":[github_event(24,"d24")],"cursor":24})),
        (200, json!({"events":[],"cursor":24})),
        (200, json!({"events":[github_event(40,"d40")],"cursor":40})),
    ]);
    let World {
        _dir,
        root,
        clock,
        daemon,
    } = world(Some(json!({"enabled":true,"relay":url,"tokenFile":token})));
    let relay = Relay::of(&daemon).unwrap();
    pull(&daemon, &relay, 0).unwrap();
    pull(&daemon, &relay, 0).unwrap();
    let first = doctor(&daemon).unwrap()["problem"].clone();
    let observer = tempfile::tempdir().unwrap();
    let sent = RefCell::new(Vec::new());
    let send = |fresh: &[String], _: Option<&str>| {
        sent.borrow_mut().extend_from_slice(fresh);
        Ok(())
    };
    let announce = |daemon: &Daemon| {
        let lines: Vec<Value> = doctor_lines(&doctor(daemon).unwrap())
            .into_iter()
            .map(|mut line| {
                line["area"] = json!("events");
                line
            })
            .collect();
        tell_red(
            observer.path(),
            "watcher",
            &mut Doctor::default(),
            &lines,
            daemon.clock().now_ms(),
            &send,
        )
        .unwrap();
    };
    announce(&daemon);
    assert_eq!(sent.borrow().len(), 1);
    drop(daemon);
    clock.advance(25 * 60 * 60_000);
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    pull(&daemon, &relay, 0).unwrap();
    pull(&daemon, &relay, 0).unwrap();
    assert_eq!(
        doctor(&daemon).unwrap()["problem"],
        first,
        "unfinished catch-up has no time limit"
    );
    assert_eq!(
        daemon
            .arc_store()
            .unwrap()
            .get_record("event_relay", "cursor")
            .unwrap()
            .unwrap()
            .body["gaps"][0]["missed"],
        14,
        "a contiguous old page does not end the same absence"
    );
    announce(&daemon);
    assert_eq!(
        sent.borrow().len(),
        1,
        "resumed catch-up is not another notice"
    );
    pull(&daemon, &relay, 0).unwrap();
    pull(&daemon, &relay, 0).unwrap();
    let report = doctor(&daemon).unwrap();
    let lines: Vec<Value> = doctor_lines(&report)
        .into_iter()
        .map(|mut line| {
            line["area"] = json!("events");
            line
        })
        .collect();
    assert_eq!(
        lines.len(),
        2,
        "both losses survive until somebody reads them"
    );
    assert_ne!(lines[0]["problem"], lines[1]["problem"]);
    tell_red(
        observer.path(),
        "watcher",
        &mut Doctor::default(),
        &lines,
        clock.now_ms(),
        &send,
    )
    .unwrap();
    assert_eq!(sent.borrow().len(), 2);
    tell_red(
        observer.path(),
        "watcher",
        &mut Doctor::default(),
        &lines,
        clock.now_ms(),
        &send,
    )
    .unwrap();
    assert_eq!(
        sent.borrow().len(),
        2,
        "a fresh reader adopts every gap receipt"
    );
}

#[test]
fn reaching_current_events_separates_the_next_loss_without_a_clean_pull() {
    use ouro_daemon::senses::events::{doctor, doctor_lines};
    use ouro_daemon::senses::peers::{Doctor, tell_red};
    use std::cell::RefCell;

    for hours in [6, 25] {
        for older_tail in [false, true] {
            let token_dir = tempfile::tempdir().unwrap();
            let token = token_dir.path().join("events-token");
            std::fs::write(&token, "synthetic").unwrap();
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.server_addr());
            let World {
                _dir,
                root,
                clock,
                daemon,
            } = world(Some(json!({"enabled":true,"relay":url,"tokenFile":token})));
            let received = clock.clone();
            let serving = std::thread::spawn(move || {
                for seq in [7, 20, 40] {
                    let request = server.recv().unwrap();
                    let mut event = github_event(seq, &format!("d{seq}"));
                    event["received_at_ms"] = json!(if seq == 20 && older_tail {
                        1
                    } else {
                        received.now_ms()
                    });
                    request
                        .respond(tiny_http::Response::from_string(
                            json!({"events":[event],"cursor":seq}).to_string(),
                        ))
                        .unwrap();
                }
            });
            let observer = tempfile::tempdir().unwrap();
            let notices = RefCell::new(Vec::new());
            let announce = |daemon: &Daemon| {
                let report = doctor(daemon).unwrap();
                let lines: Vec<Value> = doctor_lines(&report)
                    .into_iter()
                    .map(|mut line| {
                        line["area"] = json!("events");
                        line
                    })
                    .collect();
                tell_red(
                    observer.path(),
                    "traveler",
                    &mut Doctor::default(),
                    &lines,
                    daemon.clock().now_ms(),
                    &|fresh, _| {
                        notices.borrow_mut().extend_from_slice(fresh);
                        Ok(())
                    },
                )
                .unwrap();
            };
            let relay = Relay::of(&daemon).unwrap();
            pull(&daemon, &relay, 0).unwrap();
            pull(&daemon, &relay, 0).unwrap();
            let first = doctor(&daemon).unwrap()["problem"].clone();
            announce(&daemon);
            if older_tail {
                let store = daemon.arc_store().unwrap();
                let record = store.get_record("event_relay", "cursor").unwrap().unwrap();
                let mut body = record.body;
                body.as_object_mut().unwrap().remove("at_ms");
                store
                    .cas_update("event_relay", "cursor", record.generation, &body)
                    .unwrap();
            }
            drop(daemon);
            clock.advance(hours * 60 * 60_000);
            let daemon = Daemon::open(&root).unwrap().with_clock(clock);
            pull(&daemon, &relay, 0).unwrap();
            assert_ne!(doctor(&daemon).unwrap()["problem"], first);
            announce(&daemon);
            assert_eq!(
                notices.borrow().len(),
                2,
                "{hours} hours, older tail {older_tail}"
            );
            serving.join().unwrap();
        }
    }
}

#[test]
fn a_legacy_gap_keeps_its_identity_when_catch_up_continues() {
    use ouro_daemon::senses::events::{doctor, doctor_lines};
    use ouro_daemon::senses::peers::{Doctor, tell_red};
    use std::cell::{Cell, RefCell};

    for pause in [0, 25 * 60 * 60_000] {
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("events-token");
        std::fs::write(&token, "synthetic").unwrap();
        let (url, _) = relay_server(vec![
            (200, json!({"events":[github_event(7,"d7")],"cursor":7})),
            (200, json!({"events":[github_event(20,"d20")],"cursor":20})),
            (200, json!({"events":[github_event(24,"d24")],"cursor":24})),
            (200, json!({"events":[],"cursor":24})),
            (200, json!({"events":[github_event(40,"d40")],"cursor":40})),
        ]);
        let w = world(Some(json!({"enabled":true,"relay":url,"tokenFile":token})));
        let relay = Relay::of(&w.daemon).unwrap();
        pull(&w.daemon, &relay, 0).unwrap();
        pull(&w.daemon, &relay, 0).unwrap();
        let store = w.daemon.arc_store().unwrap();
        let record = store.get_record("event_relay", "cursor").unwrap().unwrap();
        let mut legacy = record.body;
        let mut gap = legacy["gaps"][0].clone();
        gap.as_object_mut().unwrap().remove("id");
        let body = legacy.as_object_mut().unwrap();
        body.remove("gaps");
        body.remove("catching_up");
        body.insert("gap".into(), gap);
        store
            .cas_update("event_relay", "cursor", record.generation, &legacy)
            .unwrap();
        let first = doctor(&w.daemon).unwrap()["problem"].clone();
        let observer = tempfile::tempdir().unwrap();
        let observer_store = ouro_arc::ArcStore::open_bundle(observer.path()).unwrap();
        let seen = RefCell::new(Doctor::default());
        let legacy_view = Cell::new(true);
        let count = || observer_store.list_scheduled_tasks().unwrap().len();
        let tell = || {
            let lines: Vec<Value> = doctor_lines(&doctor(&w.daemon).unwrap())
                .into_iter()
                .map(|mut line| {
                    line["area"] = json!("events");
                    if legacy_view.get() {
                        line["problem"] = json!("missed relayed events");
                    }
                    line
                })
                .collect();
            let mut state: Doctor =
                serde_json::from_value(serde_json::to_value(&*seen.borrow()).unwrap()).unwrap();
            tell_red(
                observer.path(),
                "watcher",
                &mut state,
                &lines,
                w.clock.now_ms(),
                &|fresh, id| {
                    let task = observer_store.wake_task(
                        id.unwrap().into(),
                        "gap".into(),
                        fresh.join("\n"),
                        "family",
                        w.clock.now_ms(),
                    );
                    match observer_store.put_record(
                        ouro_arc::KIND_SCHEDULED_TASKS,
                        &task.id,
                        &serde_json::to_value(&task).unwrap(),
                    ) {
                        Ok(_) | Err(ouro_arc::ArcError::AlreadyExists { .. }) => Ok(()),
                        Err(error) => Err(error.to_string()),
                    }
                },
            )
            .unwrap();
            *seen.borrow_mut() = state;
        };
        tell();
        legacy_view.set(false);
        assert_eq!(count(), 1);
        w.clock.advance(pause);
        pull(&w.daemon, &relay, 0).unwrap();
        assert_eq!(doctor(&w.daemon).unwrap()["problem"], first);
        tell();
        assert_eq!(count(), 1);
        pull(&w.daemon, &relay, 0).unwrap();
        pull(&w.daemon, &relay, 0).unwrap();
        assert_ne!(
            doctor(&w.daemon).unwrap()["problem"],
            first,
            "another gap in the same clock tick is distinct"
        );
        tell();
        assert_eq!(count(), 2);
        tell();
        assert_eq!(count(), 2);
    }
}

#[test]
fn doctor_turns_red_when_pulls_keep_failing_and_not_over_a_sleep() {
    use ouro_daemon::senses::events::doctor;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("events-token");
    std::fs::write(&token, "t").unwrap();
    let (url, seen) = relay_server(vec![(500, json!({})), (401, json!({}))]);
    let w = world(Some(
        json!({"enabled": true, "relay": url, "tokenFile": token}),
    ));
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let arc = w.daemon.arc_store().unwrap();
    let failing = || {
        let record = arc.get_record("event_relay", "cursor").unwrap();
        record.map_or(Value::Null, |r| r.body["failing"].clone())
    };
    spawn_relay(Arc::clone(&w.daemon), Arc::clone(&stop));
    crate::patience::until("a pull failed", || failing().is_object());
    let first = failing();
    assert!(
        first["why"].as_str().unwrap().contains("status code 500"),
        "{first}"
    );
    assert_eq!(doctor(&w.daemon).unwrap()["ok"], true);
    // The second failure comes two minutes later: one failure, going on.
    w.clock.advance(2 * 60_000);
    crate::patience::until("it failed again", || failing() != first);
    assert_eq!(seen.lock().unwrap().len(), 2);
    let (lock, cvar) = &*stop;
    *lock.lock().unwrap() = true;
    cvar.notify_all();
    assert_eq!(failing()["since_ms"], first["since_ms"]);

    let set = |since_ago: u64, tried_ago: u64, why: &str| {
        let record = arc.get_record("event_relay", "cursor").unwrap().unwrap();
        let now = w.daemon.clock().now_ms();
        let mut body = record.body.clone();
        body["failing"] =
            json!({"since_ms": now - since_ago, "tried_ms": now - tried_ago, "why": why});
        arc.cas_update("event_relay", "cursor", record.generation, &body)
            .unwrap();
        doctor(&w.daemon).unwrap()
    };
    let hour = 60 * 60_000;
    // A watch due to expire waits for the relay after a sleep, but not on a relay that stays away.
    let input = json!({"title": "t", "prompt": "p", "on_event": "ping", "expires_in_minutes": 1});
    let (watch, _) = w.call("schedule_task", input);
    let scan = || scan(&w.daemon, w.daemon.clock().now_ms()).fired;
    w.clock.advance(2 * 60_000);
    set(3 * hour, 2 * hour, "event relay: x");
    assert!(scan().is_empty());
    set(hour, 60_000, "event relay: status code 401");
    assert_eq!(scan(), [watch["watch_id"].as_str().unwrap()]);

    let red = set(hour, 60_000, "event relay: status code 500");
    assert_eq!(red["ok"], false);
    assert!(red["fix"].as_str().unwrap().contains("/health"), "{red}");
    let refused = set(hour, 60_000, "event relay: status code 401");
    assert!(
        refused["fix"].as_str().unwrap().starts_with("copy `"),
        "{refused}"
    );
    // It failed before the machine slept, and hasn't tried since.
    assert_eq!(set(3 * hour, 2 * hour, "event relay: x")["ok"], true);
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
    // Only a run that has gone wrong gets this far.
    // 120 s: Claude 12-31, #5660. The pause after the failure is 5 s, and a busy Windows runner took over 20 s
    // in all; the rest is a guess at what a slower one needs.
    let end = Instant::now() + Duration::from_secs(120);
    // The file is there a moment before its line is.
    let heard = || {
        let lines = std::fs::read_to_string(&log).unwrap_or_default();
        lines.contains("github ourostack/ouroboros ping")
    };
    while !heard() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(heard());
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
            "#!/bin/sh\n[ \"$*\" = \"debug watch-ipn --initial\" ] || exit 2\necho Connected. >&2\ncat '{}'\nexec sleep 600\n",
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
    crate::patience::until("the log said who is online", || {
        std::fs::read_to_string(&log).is_ok_and(|t| t.contains("online"))
    });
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
    crate::patience::until("the broken one was reported", failed);
    let (lock, cvar) = &*stop;
    *lock.lock().unwrap() = true;
    cvar.notify_all();
    std::thread::sleep(Duration::from_millis(800));
}
