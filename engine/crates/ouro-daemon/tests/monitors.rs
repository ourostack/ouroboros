//! Job monitors end to end: `shell` with `wake_on` starts a real sandboxed background job, the
//! scheduler watches it with no model turn, and wakes the agent through a scheduled task.

use crate::patience::eventually as wait_for;
use ouro_arc::{
    JobMonitor, JobStatus, KIND_JOB_MONITORS, KIND_SCHEDULED_TASKS, TASK_WATCHING,
    parse_iso8601_utc_ms,
};
use ouro_core::{
    CancelToken, ContentBlock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, Trust,
};
use ouro_daemon::heart::monitors::{
    MAX_FAILED_STARTS, MAX_RELAUNCHES, RAN_WELL_MS, START_AGAIN_MS, Scan, scan,
};
use ouro_daemon::heart::scheduler::run_habit_now_on_daemon;
use ouro_daemon::sense_bridge::DaemonTurnRunner;
use ouro_daemon::{BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, TurnRequest};
use ouro_mind::prompt::turn_context_of;
use ouro_sense_host::runner::TurnRunner;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn make_bundle(dir: &Path) -> PathBuf {
    let root = dir.join("watcher.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "watcher",
            "outward": {"provider": "synthetic", "model": "synthetic-outward"},
            "inner": {"provider": "synthetic", "model": "synthetic-inner"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    root
}

/// Records the prompt of every model call, answering as the synthetic model does.
#[derive(Default)]
struct Prompts {
    prompts: Mutex<Vec<String>>,
    context: Mutex<String>,
    refuses: AtomicBool,
    fails: AtomicBool,
}

impl Prompts {
    fn all(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}

impl ModelExecutor for Prompts {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let last = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == ouro_core::Role::User);
        let text = last.map(|m| m.text()).unwrap_or_default();
        let context = last.and_then(turn_context_of).unwrap_or_default();
        *self.context.lock().unwrap() = context.to_string();
        self.prompts
            .lock()
            .unwrap()
            .push(text.strip_prefix(context).unwrap_or(&text).to_string());
        if self.refuses.load(Ordering::Relaxed) {
            return Err(ModelError::Refused("not this".into()));
        }
        if self.fails.load(Ordering::Relaxed) {
            return Err(ModelError::Invalid("not supported".into()));
        }
        SyntheticModel.complete(req, cancel)
    }
}

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    clock: Arc<ManualClock>,
    daemon: Arc<Daemon>,
    model: Arc<Prompts>,
    scheduler: BackgroundScheduler,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    open_world(dir, root)
}

fn open_world(dir: tempfile::TempDir, root: PathBuf) -> World {
    let clock = Arc::new(ManualClock::new(
        parse_iso8601_utc_ms("2026-12-21T17:00:00Z").unwrap(),
    ));
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_clock(clock.clone())
            .with_messages_home(&root.join("home")),
    );
    let model = Arc::new(Prompts::default());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    World {
        _dir: dir,
        root,
        clock,
        daemon,
        model,
        scheduler,
    }
}

/// The same bundle and clock under a new daemon.
fn restarted(w: World) -> World {
    let daemon = Daemon::open(&w.root).unwrap().with_clock(w.clock.clone());
    let daemon = Arc::new(daemon);
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&w.model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    World {
        daemon,
        scheduler,
        ..w
    }
}

#[cfg(unix)]
fn card_covered(board: &str) -> bool {
    assert!(!board.contains("work on open cards is unknown"), "{board}");
    !board.contains("1 idle cards (")
}

impl World {
    /// Calls `tool` with `input` from a Family turn in session `cli`, returning its result.
    fn call(&self, tool: &str, input: Value) -> (Value, bool) {
        self.call_as(Trust::Family, tool, input)
    }

    fn call_as(&self, trust: Trust, tool: &str, input: Value) -> (Value, bool) {
        self.call_in("cli", trust, tool, input)
    }

    fn call_in(&self, session: &str, trust: Trust, tool: &str, input: Value) -> (Value, bool) {
        self.clock.advance(1_000);
        let mut req = TurnRequest::new(session, &format!("/tool {tool} {input}"));
        req.trust = trust;
        self.daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel))
            .unwrap();
        let history: Vec<Value> = serde_json::from_str(
            &std::fs::read_to_string(
                self.root
                    .join(format!("state/sessions/{session}.history.json")),
            )
            .unwrap(),
        )
        .unwrap();
        let block = history
            .iter()
            .rev()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .find(|b| b["type"] == "tool_result")
            .unwrap();
        let text = ouro_core::outside::unmarked(block["content"].as_str().unwrap());
        let body = serde_json::from_str(text).unwrap_or_else(|_| json!(text));
        (body, block["is_error"].as_bool().unwrap_or(false))
    }

    /// Starts `command` as a monitor and returns its id, or `None` on Windows, whose jobs run in
    /// `cmd`: these commands are written for `sh`.
    fn monitor(&self, command: &str, extra: Value) -> Option<String> {
        if cfg!(windows) {
            return None;
        }
        let mut input = json!({"command": command});
        for (k, v) in extra.as_object().unwrap() {
            input[k] = v.clone();
        }
        let (body, is_error) = self.call("shell", input);
        assert!(!is_error, "{body}");
        Some(body["watch_id"].as_str().unwrap().to_string())
    }

    fn record(&self, id: &str) -> JobMonitor {
        let rec = self
            .arc()
            .get_record(KIND_JOB_MONITORS, id)
            .unwrap()
            .unwrap();
        serde_json::from_value(rec.body).unwrap()
    }

    fn status(&self, id: &str) -> String {
        self.arc()
            .get_scheduled_task(id)
            .unwrap()
            .unwrap()
            .body
            .status
    }

    fn heard_together(&self, ids: &[&str]) {
        let jobs: Vec<_> = ids.iter().map(|id| self.record(id).job_id).collect();
        let prompts = self.model.all();
        assert!(
            prompts
                .iter()
                .any(|prompt| jobs.iter().all(|job| prompt.contains(job))),
            "watch news was not delivered together: {prompts:?}"
        );
    }

    fn tune(&self, id: &str, status: &str) -> Value {
        let (reply, failed) = self.call("tune_watch", json!({"id":id, "status":status}));
        assert!(!failed && reply["status"] == status, "{reply}");
        reply
    }

    fn job(&self, id: &str) -> ouro_arc::JobRecord {
        let job_id = self.record(id).job_id;
        self.daemon.job_manager().unwrap().status(&job_id).unwrap()
    }

    fn arc(&self) -> ouro_arc::ArcStore {
        self.daemon.arc_store().unwrap()
    }

    fn touch(&self, name: &str) {
        std::fs::write(self.root.join(name), "").unwrap();
    }

    fn card(&self) {
        let dir = self.root.join("desk/site/film-day");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
    }

    fn board(&self) -> String {
        // Two reads in the same millisecond would replay the first turn's journal key.
        self.clock.advance(1);
        let board = Prompts::default();
        let mut req = TurnRequest::new("cli:board", "what is open?");
        req.trust = Trust::Family;
        self.daemon.run_turn(&req, &board).unwrap();
        board.context.into_inner().unwrap()
    }

    fn listed(&self, input: Value) -> Value {
        let (list, error) = self.call("list_scheduled_tasks", input);
        assert!(!error, "{list}");
        list["scheduled_tasks"][0].clone()
    }

    /// Waits until the job's log holds `text`.
    fn wait_output(&self, id: &str, text: &str) {
        let jobs = self.daemon.job_manager().unwrap();
        assert!(wait_for(|| jobs
            .log_tail(&self.job(id), 4000)
            .contains(text)));
    }
}

#[cfg(unix)]
#[test]
fn a_read_that_goes_on_wakes_the_agent_once_it_can_have_the_answer() {
    use std::io::{BufRead, BufReader, Write};
    let w = world();
    let folder = w.root.join("home/.ouro-cli/imsg");
    std::fs::create_dir_all(&folder).unwrap();
    let imsg = std::os::unix::net::UnixListener::bind(folder.join("imsg.sock")).unwrap();
    let (held, asked) = (Arc::new(Mutex::new(())), Arc::new(Mutex::new(0)));
    let (hold, count) = (Arc::clone(&held), Arc::clone(&asked));
    std::thread::spawn(move || {
        for stream in imsg.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            *count.lock().unwrap() += 1;
            drop(hold.lock().unwrap());
            let said = json!([{"created_at": "T1", "sender": "Pat", "text": "at six"}]);
            let answer = json!({"id": 7, "participants": ["Pat"], "messages": said});
            writeln!(stream, "{}", json!({"result": answer})).unwrap();
        }
    });
    let read = json!({"chat": 7});
    // Reads while the clock runs fast, and gives the watch left.
    let outlasts = || {
        let done = std::sync::atomic::AtomicBool::new(false);
        let (said, failed) = std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    w.clock.advance(5_000);
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            let said = w.call("read_chat", read.clone());
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            said
        });
        let said = said.as_str().unwrap();
        assert!(
            !failed && said.starts_with("Still reading the chat 7"),
            "{said}"
        );
        let watches = w.arc().list(KIND_JOB_MONITORS).unwrap().into_iter();
        let mut open = watches.filter(|m| m.body["done"] != true);
        open.next().unwrap().id
    };

    let woken = |id: &str| {
        let mut req = TurnRequest::new(
            &format!("scheduled:{id}"),
            &format!("/tool read_chat {read}"),
        );
        req.trust = Trust::Family;
        w.daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel))
            .unwrap();
        let session = w.daemon.canonical_session(&req.session).to_string();
        let history = w.arc().session_history_blob(&session).unwrap().unwrap();
        assert!(history.contains("Pat: at six"), "{history}");
    };

    let holding = held.lock().unwrap();
    let id = outlasts();
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    drop(holding);
    assert!(wait_for(|| w.scheduler.tick().tasks_ran == [id.as_str()]));
    let prompt = w.model.all().pop().unwrap();
    assert!(
        prompt.contains("call `read_chat` once more") && prompt.contains(&read.to_string()),
        "{prompt}"
    );
    assert!(prompt.contains("in session `cli`"), "{prompt}");
    assert!(
        !prompt.contains("at six"),
        "their words come from the tool: {prompt}"
    );
    assert!(!prompt.contains(&w.record(&id).job_id), "{prompt}");
    // The turn it wakes has a session of its own, and gets the answer without a second read.
    woken(&id);
    // So does the chat that asked, once: after that it wants what is true now.
    let (said, _) = w.call("read_chat", read.clone());
    assert!(said.as_str().unwrap().ends_with("Pat: at six"), "{said}");
    assert_eq!(*asked.lock().unwrap(), 2);

    // Once the session has its answer, nothing wakes it.
    w.scheduler.tick();
    let holding = held.lock().unwrap();
    let id = outlasts();
    drop(holding);
    let (said, _) = w.call("read_chat", read.clone());
    assert!(said.as_str().unwrap().ends_with("Pat: at six"), "{said}");
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    assert_eq!(w.status(&id), "cancelled");

    w.scheduler.tick();
    // A wake on its way when the chat asks for itself doesn't read again either.
    let holding = held.lock().unwrap();
    let id = outlasts();
    drop(holding);
    assert!(wait_for(|| w.scheduler.tick().tasks_ran == [id.as_str()]));
    w.call("read_chat", read.clone());
    let read_so_far = *asked.lock().unwrap();
    woken(&id);
    assert_eq!(*asked.lock().unwrap(), read_so_far);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "subprocess fixture; run by process_identity_watch_does_not_start_twice"]
fn process_identity_watch_fixture() {
    let root = PathBuf::from(std::env::var_os("OURO_IDENTITY_WATCH").unwrap());
    let mode = std::env::var("OURO_IDENTITY_MODE").unwrap();
    let w = open_world(tempfile::tempdir().unwrap(), root.clone());
    if mode.starts_with("save") {
        let id = w
            .monitor(
                // 60 s: #4820 fixture, 2026-12-29; a bounded synthetic watch outlasting two scans; guess.
                "echo started >> starts; sleep 60",
                json!({"wake_on": "line", "match": "^not-emitted$", "prompt": "Synthetic watch"}),
            )
            .unwrap();
        let job = w.job(&id);
        if mode == "save-legacy" {
            let ps = std::process::Command::new("/bin/ps")
                .args(["-o", "stat=,lstart=", "-p", &job.pid.to_string()])
                .output()
                .unwrap();
            let legacy = ouro_sandbox::parse_ps(&String::from_utf8_lossy(&ps.stdout)).unwrap();
            rusqlite::Connection::open(w.arc().path())
                .unwrap()
                .execute(
                    "UPDATE jobs SET start_time_ns=?1, start_unix_us=NULL",
                    [legacy.start_token & i64::MAX as u64],
                )
                .unwrap();
        }
        std::fs::write(root.join("watch-id"), id).unwrap();
        assert!(wait_for(
            || std::fs::read_to_string(root.join("starts")).is_ok_and(|s| s == "started\n")
        ));
        std::process::exit(0);
    }
    let id = std::fs::read_to_string(root.join("watch-id")).unwrap();
    let before = w.record(&id).job_id;
    let now = parse_iso8601_utc_ms("2026-12-21T17:00:05Z").unwrap();
    for now in [now, now + 1_000] {
        let scanned = scan(&w.daemon, now);
        assert!(scanned.errors.is_empty(), "{:?}", scanned.errors);
        assert!(scanned.fired.is_empty());
        assert_eq!(
            w.record(&id).job_id,
            before,
            "the running watch started another job"
        );
        assert_eq!(w.job(&id).status, JobStatus::Running);
        assert_eq!(w.arc().list_jobs(None).unwrap().len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("starts")).unwrap(),
            "started\n"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn process_identity_watch_does_not_start_twice() {
    struct OwnedWatches(PathBuf);
    impl Drop for OwnedWatches {
        fn drop(&mut self) {
            let store = ouro_arc::ArcStore::open_bundle(&self.0).unwrap();
            for job in store.list_jobs(None).unwrap() {
                let Ok(Some(info)) = ouro_sandbox::inspect_process(job.pid) else {
                    continue;
                };
                let exit = self.0.join("state/jobs").join(&job.job_id).join("exit");
                if info.matches_start(job.start_time_ns, job.start_unix_us, i64::MAX as u64)
                    == Some(true)
                    || ouro_sandbox::job_argument_matches(job.pid, &info, &exit)
                        .ok()
                        .flatten()
                        == Some(true)
                {
                    ouro_sandbox::kill_tree(job.pid, None);
                }
            }
        }
    }
    for mode in ["save", "save-legacy"] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let _owned = OwnedWatches(root.clone());
        for (mode, zone, locale) in [(mode, "UTC", "C"), ("scan", "Asia/Tokyo", "fr_FR.UTF-8")] {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "monitors::process_identity_watch_fixture",
                    "--nocapture",
                ])
                .env("OURO_IDENTITY_WATCH", &root)
                .env("OURO_IDENTITY_MODE", mode)
                .env("TZ", zone)
                .env("LC_ALL", locale)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_paused_watch_neither_runs_its_command_nor_wakes_after_restart_and_job_loss() {
    use std::os::unix::process::CommandExt;

    const CHILD: &str = "start-and-pause-test-watch";
    let dir = tempfile::tempdir().unwrap();
    if std::env::args_os().next().unwrap() == CHILD {
        let w = open_world(dir, make_bundle(&std::env::current_dir().unwrap()));
        let id = w.monitor(
            "echo start >> starts; if [ -f checkpoint ]; then echo READY-three; else \
             touch checkpoint; echo READY-one; while [ -f checkpoint ] && [ ! -f more ]; do sleep 0.1; done; \
             echo READY-two; fi; sleep 600",
            json!({"wake_on":"line", "match":"^READY", "max_wakes":3, "prompt":"Check site/build"}),
        ).unwrap();
        w.wait_output(&id, "READY-one");
        assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
        w.touch("more");
        w.wait_output(&id, "READY-two");
        // Between wakes: the previous turn is settled, but the next line is still unread.
        let pid = w.job(&id).pid;
        w.tune(&id, "paused");
        assert_eq!(w.job(&id).status, JobStatus::Killed);
        assert!(wait_for(|| !ouro_sandbox::is_alive(pid)));
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg0(CHILD)
        .args(["--exact", std::thread::current().name().unwrap()])
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    let root = dir.path().join("watcher.ouro");
    let w = open_world(dir, root);
    w.clock.advance(60_000);
    let id = w.arc().list(KIND_JOB_MONITORS).unwrap().remove(0).id;
    let paused = w.record(&id);
    assert_eq!(
        (paused.wakes, paused.offset),
        (1, "READY-one\n".len() as u64)
    );
    let card = w.root.join("desk/site/build");
    std::fs::create_dir_all(&card).unwrap();
    std::fs::write(card.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
    let board = Prompts::default();
    let mut req = TurnRequest::new("cli:board", "What's watching?");
    req.trust = Trust::Family;
    w.daemon.run_turn(&req, &board).unwrap();
    let seen = board.context.into_inner().unwrap();
    assert!(
        seen.contains("- paused watches: 1. `list_scheduled_tasks {}`"),
        "{seen}"
    );
    assert!(
        seen.contains(" 1 idle cards (") && !seen.contains("keeping an ask"),
        "{seen}"
    );
    let quiet = || {
        let tick = w.scheduler.tick();
        assert!(
            tick.errors.is_empty() && tick.monitors_fired.is_empty() && tick.tasks_ran.is_empty(),
            "{tick:?}"
        );
        assert!(w.model.all().is_empty());
        assert_eq!(w.record(&id), paused);
        assert_eq!(
            std::fs::read_to_string(w.root.join("starts")).unwrap(),
            "start\n"
        );
    };
    quiet();
    let control = w
        .monitor("echo alive; sleep 60", json!({"wake_on":"exit"}))
        .unwrap();
    w.wait_output(&control, "alive");
    w.daemon
        .job_manager()
        .unwrap()
        .kill(&w.record(&control).job_id)
        .unwrap();
    for watch in [&id, &control] {
        let gone = w.job(watch);
        w.arc()
            .set_job_status(&gone.job_id, gone.generation, JobStatus::Dead, None)
            .unwrap();
    }
    quiet();
    w.wait_output(&control, "alive");
    assert_eq!(w.record(&control).relaunches, 1);
    assert_eq!(w.arc().list_jobs(None).unwrap().len(), 3);
    for input in [json!({}), json!({"id":id})] {
        let (list, failed) = w.call("list_scheduled_tasks", input);
        let task = list["scheduled_tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id)
            .unwrap();
        assert!(
            !failed && task["status"] == "paused" && task["enabled"] == false,
            "{task}"
        );
        assert_eq!(task["observation"]["state"], "paused", "{task}");
    }
    assert!(!w.call("cancel_scheduled_task", json!({"id":control})).1);
    quiet();
    w.tune(&id, "watching");
    assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
    assert_eq!(w.record(&id).wake.unwrap().lines, ["READY-two"]);
    assert_eq!(w.record(&id).job_id, paused.job_id);
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    w.wait_output(&id, "READY-three");
    let (list, _) = w.call("list_scheduled_tasks", json!({}));
    let task = &list["scheduled_tasks"][0];
    assert_eq!(task["watch"]["job_id"], w.record(&id).job_id);
    assert!(
        task["title"]
            .as_str()
            .unwrap()
            .contains(&w.record(&id).job_id)
    );
    assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
    let resumed = w.record(&id);
    assert_eq!(resumed.wake.unwrap().lines, ["READY-three"]);
    assert_eq!((resumed.wakes, resumed.relaunches), (3, 0));
    assert_eq!(
        std::fs::read_to_string(w.root.join("starts")).unwrap(),
        "start\nstart\n"
    );
    assert_eq!(w.job(&id).status, JobStatus::Killed);
}

#[test]
fn pausing_holds_a_queued_event_and_resumes_at_the_next_unread_line() {
    let w = world();
    let (reply, failed) = w.call(
        "schedule_task",
        json!({
            "title":"Build", "prompt":"Check site/build", "on_event":"^build", "max_wakes":3
        }),
    );
    assert!(!failed, "{reply}");
    let id = reply["watch_id"].as_str().unwrap();
    let hear = |line: &str| ouro_daemon::senses::events::append(&w.root, &[line.into()]).unwrap();
    hear("build one");
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()).fired, [id]);
    let queued = w.record(id);
    let claim = w
        .arc()
        .claim_due_scheduled_task(w.daemon.clock().now_ms(), "busy", false, &[])
        .unwrap()
        .unwrap();
    let (reply, denied) = w.call("tune_watch", json!({"id":id,"status":"paused"}));
    assert!(
        denied && reply.to_string().contains("already in a wake turn"),
        "{reply}"
    );
    assert!(w.arc().release_scheduled_task_claim(&claim).unwrap());
    w.tune(id, "paused");
    assert_eq!(w.tune(id, "paused")["changed"], false);
    hear("build two");
    let tick = w.scheduler.tick();
    assert!(
        tick.monitors_fired.is_empty() && tick.tasks_ran.is_empty(),
        "{tick:?}"
    );
    assert!(w.model.all().is_empty());
    assert_eq!(w.record(id).offset, queued.offset);
    assert_eq!(w.record(id).wake, queued.wake);
    // A wake cut off after a step must not escape via the daemon's independent turn recovery.
    let session = format!("scheduled:{id}");
    let key = format!("{session}:{}", queued.wake.unwrap().at_ms);
    let mut payload = serde_json::to_value(TurnRequest::new(&session, "Check site/build")).unwrap();
    payload["inbound_key"] = json!(key);
    payload["owner"] = json!({"boot":"gone", "owner_pid":999_999_999, "owner_start":0});
    let arc = w.arc();
    let now = w.daemon.clock().now_ms();
    arc.record_inbound(
        &ouro_arc::InboundEvent {
            transport: "scheduler",
            idempotency_key: &key,
            payload: &payload,
        },
        now,
    )
    .unwrap();
    arc.begin_turn(&key, 3, now).unwrap();
    arc.note_turn_step(&key, "v2-0.0.1").unwrap();
    assert!(w.daemon.interrupted_turns().unwrap().is_empty());
    assert_eq!(
        arc.turn_attempt(&key).unwrap().unwrap().status,
        ouro_arc::TurnStatus::Pending
    );
    let (reply, denied) = w.call_as(
        Trust::Own,
        "tune_watch",
        json!({"id":id,"status":"watching"}),
    );
    assert!(denied, "{reply}");
    assert_eq!(w.status(id), "paused");
    w.tune(id, "watching");
    assert_eq!(w.tune(id, "watching")["changed"], false);
    assert_eq!(w.scheduler.tick().tasks_ran, [id]);
    assert_eq!(
        arc.turn_attempt(&key).unwrap().unwrap().status,
        ouro_arc::TurnStatus::Completed
    );
    assert_eq!(w.record(id).wake.unwrap().lines, ["build one"]);
    w.clock.advance(1_000);
    assert_eq!(w.scheduler.tick().tasks_ran, [id]);
    assert_eq!(w.record(id).wake.unwrap().lines, ["build two"]);
    w.tune(id, "paused");
    assert!(!w.call("cancel_scheduled_task", json!({"id":id})).1);
    for _ in 0..2 {
        let (reply, denied) = w.call("tune_watch", json!({"id":id, "status":"watching"}));
        assert!(denied && reply.to_string().contains("ended"), "{reply}");
        assert!(w.scheduler.tick().tasks_ran.is_empty());
    }
    assert!(w.record(id).done);
}

#[test]
fn a_final_unread_match_finishes_on_resume_without_launching_a_new_command() {
    let w = world();
    let Some(id) = w.monitor(
        "echo READY; sleep 60",
        json!({"wake_on":"line", "match":"READY"}),
    ) else {
        return;
    };
    w.wait_output(&id, "READY");
    w.tune(&id, "paused");
    w.tune(&id, "watching");
    assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
    assert_eq!(w.record(&id).wake.unwrap().tail, "READY\n");
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    assert_eq!(w.arc().list_jobs(None).unwrap().len(), 1);
    assert!(w.record(&id).done);
}

#[test]
fn a_paused_watch_never_restarts_a_finished_or_expired_command() {
    let w = world();
    let Some(expired) = w.monitor(
        "echo started; sleep 60",
        json!({"wake_on":"exit","expires_in_minutes":1}),
    ) else {
        return;
    };
    w.wait_output(&expired, "started");
    w.tune(&expired, "paused");
    let finished = w.monitor("exit 4", json!({"wake_on":"exit"})).unwrap();
    assert!(wait_for(|| w.job(&finished).status == JobStatus::Exited));
    w.tune(&finished, "paused");
    let job = w.job(&finished);
    w.arc()
        .set_job_status(&job.job_id, job.generation, JobStatus::Dead, None)
        .unwrap();
    let (event, failed) = w.call("schedule_task", json!({
        "title":"Build", "prompt":"Check site/build", "on_event":"^build", "expires_in_minutes":1
    }));
    assert!(!failed, "{event}");
    let event = event["watch_id"].as_str().unwrap();
    w.tune(event, "paused");
    w.clock.advance(60_000);
    ouro_daemon::senses::events::append(&w.root, &["build after deadline".into()]).unwrap();
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    assert!(w.model.all().is_empty());
    w.tune(&expired, "watching");
    w.tune(&finished, "watching");
    w.tune(event, "watching");
    assert_eq!(w.scheduler.tick().tasks_ran.len(), 2);
    w.heard_together(&[&expired, &finished]);
    assert_eq!(w.record(event).wake.unwrap().reason, "expired");
    assert_eq!(w.record(&expired).ended.unwrap().reason, "expired");
    assert_eq!(w.record(&finished).ended.unwrap().exit_code, Some(4));
    assert_eq!(w.arc().list_jobs(None).unwrap().len(), 2);
}

mod related_alarms {
    use super::*;
    use ouro_arc::{ArcStore, InboundEvent};
    use ouro_core::{Clock, ToolCall, ToolContext, ToolExecutor, redact::SecretRedactor};
    use ouro_daemon::ScheduleTools;
    use ouro_hands::{JobManager, ShellTools};
    use ouro_sandbox::{Sandbox, SandboxSpec};

    /// Puts `cards` on the desk of the bundle in `root`.
    fn desk(root: &Path, cards: &[&str]) {
        for card in cards {
            let dir = root.join("desk").join(card);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
        }
    }

    /// The schedule tools of the agent whose bundle is `root`.
    fn tools_in(root: &Path, clock: Arc<ManualClock>) -> (Arc<ArcStore>, ScheduleTools) {
        let store = Arc::new(ArcStore::open_bundle(root).unwrap());
        let tools = ScheduleTools::new(store.clone(), clock).with_bundle_root(root.into());
        (store, tools)
    }

    fn clock() -> Arc<ManualClock> {
        Arc::new(ManualClock::new(
            parse_iso8601_utc_ms("2026-12-27T10:00:00Z").unwrap(),
        ))
    }

    fn caller(session: &str, trust: Trust) -> ToolContext {
        ToolContext {
            bundle_id: "fixture".into(),
            session_id: session.into(),
            trust,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        }
    }

    fn call(tools: &dyn ToolExecutor, ctx: &ToolContext, name: &str, input: Value) -> Value {
        let outcome = tools.execute(
            &ToolCall {
                id: "call".into(),
                name: name.into(),
                input,
            },
            ctx,
        );
        assert!(!outcome.is_error, "{}", outcome.content);
        println!("{name}: {}", outcome.content);
        serde_json::from_str(&outcome.content).unwrap()
    }

    fn start(store: &ArcStore, id: &str, at: u64) -> String {
        let key = format!("scheduled:{id}:{at}");
        store
            .record_inbound(
                &InboundEvent {
                    transport: "scheduler",
                    idempotency_key: &key,
                    payload: &json!({"session": format!("scheduled:{id}")}),
                },
                at,
            )
            .unwrap();
        store.begin_turn(&key, 3, at).unwrap();
        key
    }

    #[test]
    fn a_new_deadline_shows_other_wakes_and_their_actual_turn_cost_but_sets_both() {
        let dir = tempfile::tempdir().unwrap();
        desk(dir.path(), &["ship/blue-boat"]);
        let clock = clock();
        let (store, tools) = tools_in(dir.path(), clock.clone());
        let ctx = caller("cli", Trust::Own);
        let set = |input| call(&tools, &ctx, "schedule_task", input);
        let poll = set(
            json!({"title":"Check the build", "prompt":"Check ship/blue-boat for changes", "every_minutes":5}),
        );
        assert!(poll.get("related_alarms").is_none());
        let id = poll["task"]["id"].as_str().unwrap();
        clock.advance(25 * 60 * 60 * 1000);
        let now = clock.now_ms();
        let since = now - 86_400_000;
        for at in [since - 1, since, now + 1] {
            let key = start(&store, id, at);
            store
                .record_rest(&key, &json!({"reason":"no change"}), at + 2)
                .unwrap();
            store.complete_turn(&key).unwrap();
        }
        let retried = start(&store, id, now - 600_000);
        store.fail_turn(&retried, "interrupted", 3).unwrap();
        store.begin_turn(&retried, 3, now - 500_000).unwrap();
        store.complete_turn(&retried).unwrap();
        let running = start(&store, id, now);
        store.record_rest(&running, &json!({}), now).unwrap();
        start(&store, &format!("{id}-longer"), now);

        let deadline = set(
            json!({"title":"Release deadline", "prompt":"At noon ship/blue-boat must be ready.", "in_minutes":60}),
        );
        assert_eq!(deadline["scheduled"], true);
        let other = &deadline["related_alarms"];
        assert_eq!(other.as_array().unwrap().len(), 1);
        assert_eq!(other[0]["id"], id);
        assert_eq!(other[0]["shared"], "ship/blue-boat");
        assert_eq!(other[0]["purpose"], "Check the build");
        assert_eq!(other[0]["prompt"], "Check ship/blue-boat for changes");
        assert_eq!(other[0]["schedule"], "5m");
        assert_eq!(other[0]["fired_24h"], 3);
        assert_eq!(other[0]["rested_24h"], 1);
        assert_eq!(
            store
                .list_scheduled_tasks()
                .unwrap()
                .iter()
                .filter(|t| t.enabled)
                .count(),
            2
        );
        let failure_watch = set(json!({
            "title":"Wake only on build failure", "prompt":"Read desk/ship/blue-boat/task.md",
            "on_event":"ship/blue-boat build failed"
        }));
        let alarms = failure_watch["related_alarms"].as_array().unwrap();
        assert_eq!(alarms.len(), 2);
        assert!(
            alarms
                .iter()
                .any(|a| a["id"] == deadline["task"]["id"] && a["fired_24h"] == 0)
        );
        assert!(alarms.iter().any(|a| a["id"] == id && a["fired_24h"] == 3));
        let cancelled = call(
            &tools,
            &ctx,
            "cancel_scheduled_task",
            json!({"id":other[0]["id"]}),
        );
        assert_eq!(cancelled["task"]["id"], id);
        assert_eq!(cancelled["cancelled"], true);
        for keep in [&deadline["task"]["id"], &failure_watch["watch_id"]] {
            let kept = store
                .get_scheduled_task(keep.as_str().unwrap())
                .unwrap()
                .unwrap();
            assert!(kept.body.enabled);
        }
    }

    #[test]
    fn shell_and_event_watches_find_the_same_issue_or_pr_across_cards() {
        let dir = tempfile::tempdir().unwrap();
        desk(dir.path(), &["build/check-tests", "deploy/ready"]);
        let clock = clock();
        let (store, tools) = tools_in(dir.path(), clock.clone());
        let redactor = Arc::new(SecretRedactor::new());
        redactor.add_vault_value("private-fixture-text");
        let tools = tools.with_redactor(redactor.clone());
        let sandbox = Arc::new(Sandbox::detect());
        let jobs = Arc::new(JobManager::new(
            store.clone(),
            sandbox.clone(),
            dir.path().join("jobs"),
        ));
        let shell = ShellTools::new(dir.path(), SandboxSpec::locked_down("test"), sandbox, jobs)
            .with_clock(clock.clone())
            .with_redactor(redactor)
            .with_cards(Arc::new(|id| id == "deploy/ready"));
        let ctx = caller("cli", Trust::Family);
        let set = |input| call(&tools, &ctx, "schedule_task", input);
        let run = |input| {
            let watch = call(&shell, &ctx, "shell", input);
            let job_id = watch["job_id"].as_str().unwrap();
            assert!(wait_for(
                || store.get_job(job_id).unwrap().unwrap().status == JobStatus::Exited
            ));
            println!(
                "Fixture job {} exited",
                store.get_job(job_id).unwrap().unwrap().pid
            );
            watch
        };
        let poll = set(
            json!({"title":"Check tests private-fixture-text","prompt":"build/check-tests https://github.com/Boats/Dock/pull/42/files", "every_minutes":10}),
        );
        clock.advance(1_000);
        let event = set(
            json!({"title":"Issue closed","prompt":"ops/close-notice", "on_event":"github boats/dock#7 .*closed"}),
        );
        assert!(event.get("related_alarms").is_none());
        clock.advance(1_000);
        let watch = run(json!({
            "command":"echo ready", "wake_on":"line", "match":"ready", "max_wakes":3,
            "prompt":"Report deploy/ready for boats/dock#42 and https://github.com/boats/dock/issues/7#issuecomment-123"
        }));
        assert!(!watch.to_string().contains("private-fixture-text"));
        let matches = watch["related_alarms"].as_array().unwrap();
        assert_eq!(matches.len(), 2);
        assert!(
            matches
                .iter()
                .any(|a| a["id"] == poll["task"]["id"] && a["shared"] == "boats/dock#42")
        );
        assert!(
            matches
                .iter()
                .any(|a| a["id"] == event["watch_id"] && a["shared"] == "boats/dock#7")
        );
        let id = watch["watch_id"].as_str().unwrap();
        assert_eq!(
            store.get_scheduled_task(id).unwrap().unwrap().body.status,
            TASK_WATCHING
        );
        let key = start(&store, id, clock.now_ms());
        store.record_rest(&key, &json!({}), clock.now_ms()).unwrap();
        store.complete_turn(&key).unwrap();
        let mut rec = store.get_record(KIND_JOB_MONITORS, id).unwrap().unwrap();
        rec.body["wakes"] = json!(1);
        // Earlier monitor records don't include `done`.
        rec.body.as_object_mut().unwrap().remove("done");
        store
            .cas_update(KIND_JOB_MONITORS, id, rec.generation, &rec.body)
            .unwrap();
        let next =
            set(json!({"title":"Publish", "prompt":"Check deploy/ready.", "on_event":"publish"}));
        let related = &next["related_alarms"][0];
        assert_eq!(related["id"], id);
        assert_eq!(related["fired_24h"], 1);
        assert_eq!(related["rested_24h"], 1);
        assert_eq!(related["wakes_left"], 2);
        assert!(!next.to_string().contains("echo ready"));
        let stop = call(
            &tools,
            &ctx,
            "cancel_scheduled_task",
            json!({"id":related["id"]}),
        );
        assert_eq!(stop["cancelled"], true);
        let unrelated = set(
            json!({"title":"Separate", "prompt":"deploy/ready-soon boats/dock#420 other/dock#7", "in_minutes":1}),
        );
        assert!(unrelated.get("related_alarms").is_none());
        let exit = run(
            json!({"command":"echo finished", "wake_on":"exit", "prompt":"Check boats/dock#4"}),
        );
        assert_eq!(exit.as_object().unwrap().len(), 5);
        assert_eq!(exit["portable"], false);
        assert!(exit.get("related_alarms").is_none());
    }

    #[test]
    fn between_wakes_only_the_machine_keeping_an_unpaused_watch_can_count_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        store.set_machine("fixture-a").unwrap();
        let tools = ScheduleTools::new(store.clone(), clock());
        let ctx = caller("cli", Trust::Own);
        let watch = call(
            &tools,
            &ctx,
            "schedule_task",
            json!({
                "title":"Build finished", "prompt":"Check boats/dock#7", "on_event":"finished", "max_wakes":2
            }),
        );
        let id = watch["watch_id"].as_str().unwrap();
        let mut monitor = store.get_record(KIND_JOB_MONITORS, id).unwrap().unwrap();
        monitor.body["wake"] = json!({"reason":"matched", "last":false, "at_ms":1});
        monitor.body["wakes"] = json!(1);
        store
            .cas_update(KIND_JOB_MONITORS, id, monitor.generation, &monitor.body)
            .unwrap();
        let mut task = store.get_record(KIND_SCHEDULED_TASKS, id).unwrap().unwrap();
        task.body["enabled"] = json!(false);
        task.body["status"] = json!("completed");
        store
            .cas_update(KIND_SCHEDULED_TASKS, id, task.generation, &task.body)
            .unwrap();
        let set = || {
            call(
                &tools,
                &ctx,
                "schedule_task",
                json!({"title":"Check", "prompt":"Check boats/dock#7", "in_minutes":1}),
            )
        };
        let here = set();
        assert_eq!(here["related_alarms"][0]["id"], id);
        store
            .cancel_scheduled_task(here["task"]["id"].as_str().unwrap())
            .unwrap();
        store.set_machine("fixture-b").unwrap();
        let there = set();
        assert!(there.get("related_alarms").is_none());
        store
            .cancel_scheduled_task(there["task"]["id"].as_str().unwrap())
            .unwrap();

        // Back on the machine that keeps it, a paused watch wakes nobody, so it isn't listed.
        store.set_machine("fixture-a").unwrap();
        let mut task = store.get_record(KIND_SCHEDULED_TASKS, id).unwrap().unwrap();
        task.body["status"] = json!("paused");
        store
            .cas_update(KIND_SCHEDULED_TASKS, id, task.generation, &task.body)
            .unwrap();
        assert!(set().get("related_alarms").is_none());
    }

    #[test]
    fn only_a_card_on_a_desk_links_alarms_and_a_hidden_reference_never_does() {
        let dir = tempfile::tempdir().unwrap();
        desk(dir.path(), &["release/v2.1", "release/v2.10"]);
        let redactor = Arc::new(SecretRedactor::new());
        redactor.add_vault_value("Hidden/Harbor");
        let tools = tools_in(dir.path(), clock()).1.with_redactor(redactor);
        let ctx = caller("cli", Trust::Own);
        let set = |prompt: &str| {
            call(
                &tools,
                &ctx,
                "schedule_task",
                json!({"title":"Check", "prompt":prompt, "in_minutes":5}),
            )
        };
        let words = "CI/CD 12/24 and/or him/her origin/main src/main.rs state/ouro.db boats/dock \
                     https://github.com/Hidden/Harbor/pull/8";
        let first = set(&format!("{words} boats/dock#42 release/v2.1"));
        let next = set(&format!("{words} boats/dock#43 release/v2.10"));
        assert!(next.get("related_alarms").is_none());
        for prompt in [
            "Read task:release/v2.1.",
            "Read card:release/v2.1",
            "Read ~/desk/release/v2.1/",
            "Read desk/release/v2.1/notes.md",
        ] {
            let same = set(prompt);
            let related = same["related_alarms"].as_array().unwrap();
            assert!(related.iter().any(|a| a["id"] == first["task"]["id"]));
            assert!(related.iter().all(|a| a["shared"] == "release/v2.1"));
            assert!(related.iter().all(|a| a["id"] != next["task"]["id"]));
        }
    }

    #[test]
    fn a_pull_request_is_known_however_an_agent_writes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (_, tools) = tools_in(dir.path(), clock());
        let ctx = caller("cli", Trust::Own);
        let set = |prompt: &str| {
            let input = json!({"title":"Check", "prompt":prompt, "in_minutes":5});
            call(&tools, &ctx, "schedule_task", input)
        };
        let first = set("Look at https://github.com/Boats/Dock/pull/42 again");
        for same in [
            "Run `gh pr checks 42 -R boats/dock --watch`",
            "gh pr checks --interval 30 42 --repo=boats/dock",
            "until gh pr view --repo https://github.com/boats/dock 42; do sleep 60; done",
            "gh -R boats/dock pr view 42",
            "gh pr checks 42 \\\n  -R boats/dock",
            "Run gh pr checks 42 -R boats/dock, then go on.",
            "gh api repos/boats/dock/pulls/42",
            "gh api /repos/boats/dock/pulls/42",
            "PR 42 (boats/dock)",
            "PR #42 on boats/dock.",
            "boats/dock pull request 42",
        ] {
            let related = set(same);
            let related = related["related_alarms"].as_array().unwrap();
            assert!(related.iter().any(|a| a["id"] == first["task"]["id"]));
            assert!(related.iter().all(|a| a["shared"] == "boats/dock#42"));
        }
        let event = json!({
            "title":"Merged", "prompt":"Go on.", "on_event":"boats/dock#(41|42) .*merged"
        });
        let event = call(&tools, &ctx, "schedule_task", event);
        assert_eq!(event["related_alarms"].as_array().unwrap().len(), 12);
        for other in [
            "gh pr checks --interval 42 7 -R boats/dock",
            "gh run watch 42 -R boats/dock",
            "gh pr view 42",
            "PR 42 on boats/pier",
            "REPO=boats/dock; gh pr view 42 -R \"$REPO\"",
            "REPO=boats/pier; gh pr view 42 -R \"$REPO\"",
        ] {
            assert!(set(other).get("related_alarms").is_none(), "{other}");
        }
        set("boats/dock#60 boats/dock#0 boats/dock#1");
        for other in [
            "while true; do gh pr list -R boats/dock; sleep 60; done",
            "for pr in $all; do gh pr checks $pr -R boats/dock\nsleep 60; done",
            "until [ $(gh pr list -R boats/dock --json number | wc -l) -gt 0 ]; do sleep 60; done",
            "gh pr checks $pr -R boats/dock 2>&1 | tee log",
            "Run gh pr checks $pr -R boats/dock every 60 minutes",
        ] {
            assert!(set(other).get("related_alarms").is_none(), "{other}");
        }
    }

    #[test]
    fn another_machines_alarm_says_its_turns_are_not_known_here() {
        let dir = tempfile::tempdir().unwrap();
        let (store, tools) = tools_in(dir.path(), clock());
        store.set_machine("fixture-a").unwrap();
        let ctx = caller("cli", Trust::Own);
        let set = |title: &str, times: u64| {
            let input = json!({"title":title, "prompt":"Check boats/dock#7", "every_minutes":5});
            let set = call(&tools, &ctx, "schedule_task", input);
            let id = set["task"]["id"].as_str().unwrap().to_string();
            for n in 0..times {
                let at = clock().now_ms() - n * 300_000;
                let key = start(&store, &id, at);
                store.record_rest(&key, &json!({}), at).unwrap();
                store.complete_turn(&key).unwrap();
            }
            set
        };
        set("Seldom", 1);
        set("Elsewhere", 0);
        set("Often", 3);
        let mut tasks = store.list_scheduled_tasks().unwrap();
        tasks.retain(|t| t.title == "Elsewhere");
        let task = store.get_scheduled_task(&tasks[0].id).unwrap().unwrap();
        let mut body = json!(task.body);
        body["machine_id"] = json!("fixture-b");
        store
            .cas_update(KIND_SCHEDULED_TASKS, &task.id, task.generation, &body)
            .unwrap();
        // One that has run, or was cancelled, wakes nobody.
        for (title, status) in [("Over", "completed"), ("Stopped", "cancelled")] {
            let input = json!({"title":title, "prompt":"Check boats/dock#7", "in_minutes":5});
            let over = call(&tools, &ctx, "schedule_task", input);
            let id = over["task"]["id"].as_str().unwrap();
            let task = store.get_scheduled_task(id).unwrap().unwrap();
            let mut body = json!(task.body);
            (body["status"], body["enabled"]) = (json!(status), json!(false));
            store
                .cas_update(KIND_SCHEDULED_TASKS, id, task.generation, &body)
                .unwrap();
        }
        let input = json!({
            "title":"Tell Sam", "prompt":"Check boats/dock#7", "in_minutes":5,
            "target_sense":"imessage", "target_conversation_id":"sam"
        });
        call(&tools, &ctx, "schedule_task", input);
        let reply = set("Again", 0);
        let related = reply["related_alarms"].as_array().unwrap();
        let order: Vec<_> = related.iter().map(|a| a["purpose"].as_str()).collect();
        assert_eq!(
            order,
            ["Often", "Seldom", "Tell Sam", "Elsewhere"].map(Some)
        );
        assert_eq!(related[0]["rested_24h"], 3);
        assert!(related[0].get("target_sense").is_none());
        assert_eq!(related[2]["target_sense"], "imessage");
        assert_eq!(related[2]["target_conversation_id"], "sam");
        assert!(related[3].get("fired_24h").is_none());
        assert!(related[3]["counts"].as_str().unwrap().contains("not known"));
    }

    #[test]
    fn another_chats_related_alarm_shows_no_private_links_key() {
        let dir = tempfile::tempdir().unwrap();
        let (_, tools) = tools_in(dir.path(), clock());
        // Made up: it opens nothing.
        let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
        let set = |session: &str, title: &str| {
            let prompt = format!("boats/dock#7: read {link}");
            let input = json!({"title": title, "prompt": prompt, "in_minutes": 5});
            call(&tools, &caller(session, Trust::Own), "schedule_task", input)
        };
        set("mcp:maker", "First");
        let own = &set("mcp:maker", "Second")["related_alarms"];
        assert!(own.to_string().contains(link), "{own}");
        let other = &set("mcp:other", "Third")["related_alarms"];
        assert_eq!(other.as_array().unwrap().len(), 2);
        assert!(
            other
                .to_string()
                .contains("plans.example/s/[REDACTED:link-key]")
                && !other.to_string().contains("q7Zt0VbX3n"),
            "{other}"
        );
    }

    #[test]
    fn an_unreadable_alarm_is_left_out_and_hides_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let (store, tools) = tools_in(dir.path(), clock());
        store
            .put_record(
                KIND_SCHEDULED_TASKS,
                "bad",
                &json!({
                    "status":"active", "enabled":true, "prompt":"broken fixture boats/dock#7",
                }),
            )
            .unwrap();
        let ctx = caller("cli", Trust::Own);
        let input = json!({"title":"Check", "prompt":"Check boats/dock#7", "in_minutes":1});
        let first = call(&tools, &ctx, "schedule_task", input.clone());
        assert!(first.get("related_alarms").is_none());
        let second = call(&tools, &ctx, "schedule_task", input);
        assert_eq!(second["scheduled"], true);
        assert_eq!(second["related_alarms"].as_array().unwrap().len(), 1);
        assert_eq!(second["related_alarms"][0]["id"], first["task"]["id"]);
        assert!(!second.to_string().contains("broken fixture"));
    }

    /// Calls `rest` on its first turn and answers on every later one.
    #[derive(Default)]
    struct RestsOnce(Mutex<bool>);

    impl ModelExecutor for RestsOnce {
        fn complete(
            &self,
            req: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            if std::mem::replace(&mut *self.0.lock().unwrap(), true) {
                return SyntheticModel.complete(req, cancel);
            }
            let rest = json!({"reason": "nothing new"});
            Ok(Box::new(
                [
                    ModelEvent::Block(ContentBlock::tool_use("call-rest", "rest", rest)),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
                .into_iter()
                .map(Ok),
            ))
        }
    }

    #[test]
    fn a_daemons_own_alarms_are_counted_as_the_scheduler_ran_them() {
        let w = world();
        desk(&w.root, &["ship/blue-boat"]);
        let poll = json!({"title":"Look", "prompt":"Check ship/blue-boat", "every_minutes":5});
        let (poll, _) = w.call("schedule_task", poll);
        let model = Arc::new(RestsOnce::default());
        let scheduler =
            BackgroundScheduler::new(w.daemon.clone(), model, SchedulerConfig::default());
        for _ in 0..3 {
            w.clock.advance(5 * 60_000);
            let ran = scheduler.tick();
            assert_eq!(ran.tasks_ran.len(), 1, "{ran:?}");
        }
        let deadline = json!({"title":"Deadline", "prompt":"ship/blue-boat", "in_minutes":90});
        let (deadline, _) = w.call("schedule_task", deadline);
        let related = &deadline["related_alarms"];
        assert_eq!(related.as_array().unwrap().len(), 1);
        assert_eq!(related[0]["id"], poll["task"]["id"]);
        assert_eq!(related[0]["fired_24h"], 3);
        assert_eq!(related[0]["rested_24h"], 1);
        if cfg!(windows) {
            return;
        }
        let watch = json!({
            "command":"echo ready # ship/blue-boat", "wake_on":"exit"
        });
        let (watch, _) = w.call("shell", watch);
        assert_eq!(watch["related_alarms"].as_array().unwrap().len(), 2);
        let again = json!({"title":"Again", "prompt":"ship/blue-boat", "in_minutes":90});
        let (again, _) = w.call("schedule_task", again);
        let related = again["related_alarms"].as_array().unwrap();
        // The watch was set without a prompt, so its command says what it is for.
        assert!(related.iter().any(|a| a["id"] == watch["watch_id"]
            && a["purpose"].as_str().unwrap().contains("echo ready")));
    }

    #[test]
    fn a_friend_only_sees_live_alarms_their_chat_can_cancel() {
        let dir = tempfile::tempdir().unwrap();
        desk(dir.path(), &["ship/blue-boat"]);
        let (store, tools) = tools_in(dir.path(), clock());
        let set = |session, trust, title| {
            call(
                &tools,
                &caller(session, trust),
                "schedule_task",
                json!({"title":title, "prompt":"Check ship/blue-boat for boats/dock#7", "in_minutes":1}),
            )
        };
        set("private", Trust::Own, "private");
        set("other", Trust::Friend, "other");
        let own = set("chat", Trust::Friend, "ours");
        assert!(own.get("related_alarms").is_none());
        let next = set("chat", Trust::Friend, "another");
        let related = next["related_alarms"].as_array().unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0]["id"], own["task"]["id"]);
        // A match on a card would tell a guest who guessed its name that the card exists.
        for _ in 0..2 {
            let guess = json!({"title":"Guess", "prompt":"ship/blue-boat", "in_minutes":1});
            let guess = call(
                &tools,
                &caller("chat", Trust::Friend),
                "schedule_task",
                guess,
            );
            assert!(guess.get("related_alarms").is_none());
        }
        store
            .cancel_scheduled_task(own["task"]["id"].as_str().unwrap())
            .unwrap();
        store
            .cancel_scheduled_task(next["task"]["id"].as_str().unwrap())
            .unwrap();
        assert!(
            set("chat", Trust::Friend, "last")
                .get("related_alarms")
                .is_none()
        );
    }
}

/// Stop only this test's disposable jobs, even if an assertion fails while one is frozen.
#[cfg(unix)]
pub(super) struct WatchCleanup(Arc<ouro_hands::JobManager>, Vec<String>);

#[cfg(unix)]
impl WatchCleanup {
    pub(super) fn new(daemon: &Daemon) -> Self {
        Self(daemon.job_manager().unwrap(), Vec::new())
    }

    pub(super) fn keep(&mut self, job: &str) {
        self.1.push(job.to_owned());
    }
}

#[cfg(unix)]
impl Drop for WatchCleanup {
    fn drop(&mut self) {
        for job in &self.1 {
            self.0.kill(job).unwrap();
        }
    }
}

#[cfg(unix)]
#[test]
fn a_quiet_watch_and_a_frozen_one_read_differently_without_changing_the_job() {
    let w = world();
    w.card();
    let id = w
        .monitor(
            "echo ready; sleep 60",
            json!({"wake_on":"line","match":"^news","prompt":"Read site/film-day."}),
        )
        .unwrap();
    let mut jobs = WatchCleanup::new(&w.daemon);
    let job = w.job(&id);
    jobs.keep(&job.job_id);
    let group = job.pgid.unwrap();
    assert_eq!(group, job.pid);
    assert!(group > 1);
    w.wait_output(&id, "ready");
    let check = || {
        let now = w.daemon.clock().now_ms();
        let read = scan(&w.daemon, now);
        assert!(read.errors.is_empty() && read.fired.is_empty(), "{read:?}");
        now
    };
    check();
    let generation = || {
        w.arc()
            .get_record(KIND_JOB_MONITORS, &id)
            .unwrap()
            .unwrap()
            .generation
    };
    let before = generation();
    w.clock.advance(60_000);
    let quiet = check();
    assert_eq!(generation(), before, "a quiet scan rewrote the monitor");
    let brief = w.listed(json!({}));
    assert_eq!(brief["status"], "watching", "{brief}");
    assert_eq!(brief["observation"]["last_scan_ms"], quiet);
    assert_eq!(brief["observation"]["script_check"], "unknown");
    let board = w.board();
    assert!(
        board.contains("output checked 2026-12-21T17:01:01Z"),
        "{board}"
    );
    assert!(board.contains("script check unknown"), "{board}");

    let signal = |how: &str, target: String| {
        assert_eq!(w.job(&id), job);
        let mut kill = std::process::Command::new("/bin/kill");
        kill.args(["-s", how]);
        // Linux kill can parse a negative group id as another signal.
        if cfg!(target_os = "linux") {
            kill.arg("--");
        }
        let sent = kill.arg(&target).output().unwrap();
        assert!(
            sent.status.success(),
            "{how} {target}: {}",
            String::from_utf8_lossy(&sent.stderr)
        );
    };
    signal("STOP", job.pid.to_string());
    assert!(wait_for(|| w.listed(json!({}))["status"] == "unknown"));
    signal("STOP", format!("-{group}"));
    assert!(wait_for(|| w.listed(json!({}))["status"] == "frozen"));
    let stopped = check();
    w.clock.advance(60_000);
    check();
    for input in [json!({}), json!({"id":id})] {
        let listed = w.listed(input);
        assert_eq!(listed["status"], "frozen", "{listed}");
        assert_eq!(listed["observation"]["last_scan_ms"], quiet);
        assert_eq!(listed["observation"]["first_seen_stopped_ms"], stopped);
    }
    let board = w.board();
    assert!(
        board.contains("not looking") && !board.contains("wakes me"),
        "{board}"
    );
    assert!(
        board.contains(&ouro_arc::format_iso8601_utc(stopped)),
        "{board}"
    );
    assert!(
        board.contains(&ouro_arc::format_iso8601_utc(quiet)),
        "{board}"
    );
    assert_eq!(w.status(&id), TASK_WATCHING);
    assert_eq!(w.record(&id).wakes, 0);
    assert_eq!(w.job(&id), job);

    signal("CONT", format!("-{group}"));
    assert!(wait_for(|| {
        check();
        w.listed(json!({}))["status"] == "watching"
    }));
    assert!(!w.board().contains("not looking"));
    assert_eq!(w.record(&id).relaunches, 0);
}

#[cfg(unix)]
#[test]
fn a_gone_job_is_missing_on_the_board_and_both_lists_without_running_the_watch() {
    let w = world();
    w.card();
    let mut jobs = WatchCleanup::new(&w.daemon);
    let id = w
        .monitor(
            "echo ready; while [ ! -f go ]; do sleep 0.1; done",
            json!({"wake_on":"line","match":"^news",
                "prompt":"Read site/film-day."}),
        )
        .unwrap();
    let job = w.record(&id).job_id;
    jobs.keep(&job);
    w.wait_output(&id, "ready");
    let checked = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, checked), Scan::default());

    assert!(card_covered(&w.board()), "{}", w.board());
    let monitor = w.record(&id);
    w.touch("go");
    let arc = w.arc();
    assert!(wait_for(
        || arc.get_job(&job).unwrap().unwrap().status == JobStatus::Exited
    ));

    // Read after the process has gone but before the scheduler handles its exit.
    let before = arc.list_jobs(None).unwrap();
    let board = w.board();
    assert!(
        board.contains("not looking: job gone") && !board.contains("wakes me"),
        "{board}"
    );
    // It ended by itself, so the next scan wakes the agent for the step.
    assert!(
        card_covered(&board) && board.contains("the next scan deals with"),
        "{board}"
    );
    assert!(
        board.contains(&ouro_arc::format_iso8601_utc(checked)),
        "{board}"
    );
    for input in [json!({}), json!({"id":id})] {
        let listed = w.listed(input);
        assert_eq!(listed["id"], id);
        assert_eq!(listed["status"], "missing", "{listed}");
        assert_eq!(listed["observation"]["last_scan_ms"], checked);
    }
    assert_eq!(w.status(&id), TASK_WATCHING);
    assert_eq!(w.record(&id), monitor);
    assert_eq!(arc.list_jobs(None).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn a_job_stopped_by_hand_covers_its_card_only_while_a_match_waits() {
    // What the job printed counts whether or not a scan has read it.
    for (matched, scanned) in [(false, true), (true, true), (false, false), (true, false)] {
        let w = world();
        w.card();
        let mut jobs = WatchCleanup::new(&w.daemon);
        let id = w
            .monitor(
                "echo news; sleep 60",
                json!({"wake_on":"line","match": if matched { "^news" } else { "^other" },
                    "max_wakes":3, "debounce_seconds":600,
                    "prompt":"Read site/film-day."}),
            )
            .unwrap();
        let job = w.record(&id).job_id;
        jobs.keep(&job);
        w.wait_output(&id, "news");
        if scanned {
            assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()), Scan::default());
        }
        let monitor = w.record(&id);
        assert_eq!(monitor.matched.is_empty(), !(matched && scanned));
        w.daemon.job_manager().unwrap().kill(&job).unwrap();
        let board = w.board();
        assert!(board.contains("not looking: job gone"), "{board}");
        assert_eq!(card_covered(&board), matched, "{board}");
        assert_eq!(w.record(&id), monitor, "reading changed the watch");
        let fired = scan(&w.daemon, w.daemon.clock().now_ms()).fired;
        assert_eq!(fired.len(), usize::from(matched));
    }
}

#[cfg(unix)]
fn card_world() -> World {
    let w = world();
    w.card();
    w
}

/// Stops the whole job group of the watch `id`, as a debugger or a terminal's Ctrl-Z does.
#[cfg(unix)]
fn freeze(w: &World, id: &str) {
    let group = w.job(id).pgid.unwrap();
    assert!(group > 1);
    let mut stop = std::process::Command::new("/bin/kill");
    stop.args(["-s", "STOP"]);
    // Linux kill can parse a negative group id as another signal.
    if cfg!(target_os = "linux") {
        stop.arg("--");
    }
    assert!(stop.arg(format!("-{group}")).status().unwrap().success());
    assert!(wait_for(|| w.listed(json!({}))["status"] == "frozen"));
}

#[cfg(unix)]
#[test]
fn a_frozen_job_covers_its_card_only_when_it_printed_a_match() {
    for matched in [false, true] {
        let w = card_world();
        let mut jobs = WatchCleanup::new(&w.daemon);
        let id = w
            .monitor(
                "echo news; sleep 60",
                json!({"wake_on":"line","match": if matched { "^news" } else { "^other" },
                    "max_wakes":3, "prompt":"Read site/film-day."}),
            )
            .unwrap();
        let job = w.job(&id);
        jobs.keep(&job.job_id);
        w.wait_output(&id, "news");
        freeze(&w, &id);

        let board = w.board();
        assert!(
            card_covered(&board) == matched && board.contains("not looking: job frozen"),
            "{board}"
        );
        w.clock.advance(60_000);
        scan(&w.daemon, w.daemon.clock().now_ms());
        w.clock.advance(60_000);
        scan(&w.daemon, w.daemon.clock().now_ms());
        assert_eq!(w.record(&id).wakes, u32::from(matched));
    }
}

#[cfg(unix)]
#[test]
fn a_match_waiting_past_the_expiry_still_covers_its_card() {
    for matched in [false, true] {
        let w = card_world();
        let mut jobs = WatchCleanup::new(&w.daemon);
        let id = w
            .monitor(
                "echo news; sleep 60",
                json!({"wake_on":"line","match": if matched { "^news" } else { "^other" },
                    "max_wakes":3, "debounce_seconds":600, "expires_in_minutes":1,
                    "prompt":"Read site/film-day."}),
            )
            .unwrap();
        jobs.keep(&w.record(&id).job_id);
        w.wait_output(&id, "news");
        assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()), Scan::default());
        w.clock.advance(60_000);
        let board = w.board();

        assert_eq!(card_covered(&board), matched, "{board}");
        scan(&w.daemon, w.daemon.clock().now_ms());
        let reason = if matched { "matched" } else { "expired" };
        assert_eq!(w.record(&id).wake.unwrap().reason, reason);
        // An expiry notice isn't work on the step.
        let board = w.board();
        assert_eq!(card_covered(&board), matched, "{board}");
    }
}

/// A watch for `^news`, with an hour to run and ten minutes' debounce, that was told `news` once and
/// whose command was then lost and started again at `minute`. The new run has printed `read`, which
/// a scan has read, and then `unread`.
#[cfg(unix)]
fn started_again(
    w: &World,
    jobs: &mut WatchCleanup,
    minute: u64,
    read: &str,
    unread: &str,
) -> String {
    let print = |file: &str, lines: &str| std::fs::write(w.root.join(file), lines).unwrap();
    print("read", "news\n");
    let id = w
        .monitor(
            "cat read; echo part-1; while [ ! -f go ]; do sleep 0.1; done; cat unread; echo part-2; sleep 600",
            json!({"wake_on":"line","match":"^news", "max_wakes":3, "debounce_seconds":600,
                "expires_in_minutes":60, "prompt":"Read site/film-day."}),
        )
        .unwrap();
    jobs.keep(&w.record(&id).job_id);
    w.wait_output(&id, "part-1");
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    w.clock.advance(600_000);
    assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
    w.clock.advance((minute - 10) * 60_000);
    print("read", read);
    lose_job(w, &id);
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    jobs.keep(&w.record(&id).job_id);
    w.wait_output(&id, "part-1");
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    print("unread", unread);
    w.touch("go");
    w.wait_output(&id, "part-2");
    id
}

#[cfg(unix)]
#[test]
fn after_the_expiry_a_line_printed_again_covers_its_card_only_if_somebody_stopped_the_job() {
    for (read, unread, news) in [
        ("news\n", "", false),
        ("", "news\n", false),
        ("news\n", "news two\n", true),
        ("", "news\nnews two\n", true),
        // Printed more often than before, so the second is news.
        ("", "news\nnews\n", true),
    ] {
        for how in ["running", "frozen", "resumed", "stopped"] {
            let case = format!("{how}, read {read:?}, unread {unread:?}");
            let w = card_world();
            let mut jobs = WatchCleanup::new(&w.daemon);
            let id = started_again(&w, &mut jobs, 10, read, unread);
            match how {
                "frozen" => freeze(&w, &id),
                "resumed" => {
                    w.tune(&id, "paused");
                }
                "stopped" => {
                    let job = w.record(&id).job_id;
                    w.daemon.job_manager().unwrap().kill(&job).unwrap();
                }
                _ => {}
            }

            if how != "resumed" {
                let board = w.board();
                assert!(card_covered(&board), "{case}: {board}");
            }
            let left = w.record(&id).expires_at_ms - w.daemon.clock().now_ms();
            w.clock.advance(left);
            if how == "resumed" {
                w.tune(&id, "watching");
            }
            let told = news || how == "stopped";
            let monitor = w.record(&id);
            let board = w.board();
            assert_eq!(card_covered(&board), told, "{case}: {board}");
            // The list calls it over only when the board says it covers nothing.
            let listed = w.listed(json!({"id": id}));
            assert_eq!(listed["status"] != "ended", told, "{case}: {listed}");
            assert_eq!(w.record(&id), monitor, "{case}: reading changed the watch");
            // What the board said is what happens.
            scan(&w.daemon, w.daemon.clock().now_ms());
            let wake = w.record(&id).wake.unwrap();
            let reason = if told { "matched" } else { "expired" };
            assert_eq!(wake.reason, reason, "{case}");
            let board = w.board();
            assert_eq!(card_covered(&board), told, "{case}: {board}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_line_printed_again_too_late_to_be_told_covers_nothing_once_its_job_stopped_looking() {
    for (minute, read, told) in [
        (10, "news\n", true),
        (55, "news\n", false),
        (55, "news two\n", true),
    ] {
        for frozen in [true, false] {
            let case = format!("minute {minute}, read {read:?}, frozen {frozen}");
            let w = card_world();
            let mut jobs = WatchCleanup::new(&w.daemon);
            let id = started_again(&w, &mut jobs, minute, read, "");
            if frozen {
                freeze(&w, &id);
            } else {
                w.tune(&id, "paused");
                w.tune(&id, "watching");
            }
            let monitor = w.record(&id);

            let board = w.board();
            assert!(card_covered(&board) == told, "{case}: {board}");
            assert_eq!(w.record(&id), monitor, "{case}: reading changed the watch");
            // What the board said is what happens.
            w.clock.advance(60_000);
            assert!(scan(&w.daemon, w.daemon.clock().now_ms()).fired.is_empty());
            let left = monitor.expires_at_ms - w.daemon.clock().now_ms();
            w.clock.advance(left.min(600_000));
            scan(&w.daemon, w.daemon.clock().now_ms());
            let after = w.record(&id);
            let reason = if told { "matched" } else { "expired" };
            assert_eq!(after.wake.unwrap().reason, reason, "{case}");
            assert_eq!(after.job_id, monitor.job_id, "{case}");
        }
    }
}

#[cfg(unix)]
#[test]
fn an_end_kept_through_a_pause_covers_its_card_once_resumed() {
    let w = card_world();
    let id = w
        .monitor(
            "exit 4",
            json!({"wake_on":"exit","prompt":"Read site/film-day."}),
        )
        .unwrap();
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));

    w.tune(&id, "paused");
    assert!(!card_covered(&w.board()));
    w.tune(&id, "watching");
    assert_eq!(w.record(&id).ended.unwrap().reason, "exited");
    let board = w.board();
    assert!(card_covered(&board), "{board}");
    let now = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, now).fired, [id]);
    assert_eq!(w.listed(json!({}))["observation"]["last_scan_ms"], now);
}

#[cfg(unix)]
#[test]
fn a_watch_resumed_after_its_expiry_covers_its_card_only_for_a_match_it_printed() {
    for matched in [false, true] {
        let w = card_world();
        let id = w
            .monitor(
                "echo news; sleep 60",
                json!({"wake_on":"line","match": if matched { "^news" } else { "^other" },
                    "expires_in_minutes":1, "prompt":"Read site/film-day."}),
            )
            .unwrap();
        w.wait_output(&id, "news");

        w.tune(&id, "paused");
        w.clock.advance(60_000);
        assert!(!card_covered(&w.board()));
        w.tune(&id, "watching");
        let monitor = w.record(&id);
        let board = w.board();
        assert_eq!(card_covered(&board), matched, "{board}");
        assert_eq!(w.record(&id), monitor, "reading changed the watch");
        scan(&w.daemon, w.daemon.clock().now_ms());
        let reason = if matched { "matched" } else { "expired" };
        assert_eq!(w.record(&id).wake.unwrap().reason, reason);
    }
}

#[cfg(unix)]
#[test]
fn a_job_that_finished_as_its_watch_was_paused_covers_its_card_once_resumed() {
    // The engine can stop after saving a pause and before stopping the job, which then ends alone.
    for (status, code) in [(JobStatus::Exited, Some(4)), (JobStatus::Dead, None)] {
        for when in [
            json!({"wake_on":"exit"}),
            json!({"wake_on":"line","match":"^other"}),
        ] {
            let w = card_world();
            let mut input = when.clone();
            input["expires_in_minutes"] = json!(1);
            input["prompt"] = json!("Read site/film-day.");
            let id = w.monitor("sleep 60", input).unwrap();
            w.tune(&id, "paused");
            let job = w.job(&id);
            w.arc()
                .set_job_status(&job.job_id, job.generation, status, code)
                .unwrap();
            w.clock.advance(60_000);
            w.tune(&id, "watching");
            let monitor = w.record(&id);
            let board = w.board();
            let exited = status == JobStatus::Exited;
            assert_eq!(card_covered(&board), exited, "{when}: {board}");
            assert_eq!(w.record(&id), monitor, "reading changed the watch");
            scan(&w.daemon, w.daemon.clock().now_ms());
            let wake = w.record(&id).wake.unwrap();
            let reason = if exited { "exited" } else { "expired" };
            assert_eq!((wake.reason.as_str(), wake.exit_code), (reason, code));
        }
    }
}

#[cfg(unix)]
#[test]
fn a_standing_watch_whose_command_was_killed_as_it_paused_starts_again_once_resumed() {
    let w = world();
    let mut jobs = WatchCleanup::new(&w.daemon);
    let id = w
        .monitor(
            "sleep 60",
            json!({"wake_on":"line","match":"^RED","max_wakes":5}),
        )
        .unwrap();
    w.tune(&id, "paused");
    let job = w.job(&id);
    w.arc()
        .set_job_status(&job.job_id, job.generation, JobStatus::Exited, Some(137))
        .unwrap();
    w.tune(&id, "watching");
    scan(&w.daemon, w.daemon.clock().now_ms());
    let watch = w.record(&id);
    jobs.keep(&watch.job_id);
    assert_ne!(watch.job_id, job.job_id);
    assert!(watch.wake.is_none() && watch.ended.is_none(), "{watch:?}");
}

#[cfg(unix)]
#[test]
fn a_standing_watch_covers_its_card_between_two_wakes() {
    let w = card_world();
    let (made, error) = w.call(
        "schedule_task",
        json!({"title":"Film", "prompt":"Read site/film-day.", "on_event":"^news", "max_wakes":2}),
    );
    assert!(!error, "{made}");
    let id = made["watch_id"].as_str().unwrap();
    ouro_daemon::senses::events::append(&w.root, &["news".into()]).unwrap();
    assert_eq!(w.scheduler.tick().tasks_ran, [id]);
    assert_eq!(w.status(id), "completed");
    let board = w.board();
    assert!(
        card_covered(&board) && !board.contains("wake due"),
        "{board}"
    );
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()), Scan::default());
    assert_eq!(w.status(id), TASK_WATCHING);
}

#[cfg(unix)]
#[test]
fn a_finished_wake_covers_nothing_once_its_job_is_stopped_by_hand() {
    let w = card_world();
    let mut jobs = WatchCleanup::new(&w.daemon);
    let id = w
        .monitor(
            "echo news; sleep 60",
            json!({"wake_on":"line","match":"^news","max_wakes":3,
                "prompt":"Read site/film-day."}),
        )
        .unwrap();
    let job = w.record(&id).job_id;
    jobs.keep(&job);
    w.wait_output(&id, "news");
    assert!(wait_for(|| {
        w.clock.advance(60_000);
        w.scheduler.tick().tasks_ran == [id.clone()]
    }));
    assert_eq!(w.status(&id), "completed");

    let board = w.board();
    assert!(
        card_covered(&board) && !board.contains("wake due"),
        "{board}"
    );
    w.daemon.job_manager().unwrap().kill(&job).unwrap();
    let board = w.board();
    assert!(!card_covered(&board), "{board}");
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()), Scan::default());
}

#[cfg(unix)]
#[test]
fn an_end_not_told_yet_covers_its_card_whatever_became_of_the_job() {
    // A command can fail to start again while an earlier wake's turn runs. Its job was killed.
    for (reason, told) in [("resume_failed", true), ("stopped", false)] {
        let w = card_world();
        let id = w
            .monitor(
                "echo news; sleep 60",
                json!({"wake_on":"line","match":"^news","max_wakes":3,
                    "prompt":"Read site/film-day."}),
            )
            .unwrap();
        w.wait_output(&id, "news");
        assert!(wait_for(|| {
            w.clock.advance(60_000);
            w.scheduler.tick().tasks_ran == [id.clone()]
        }));
        let job = w.record(&id).job_id;
        w.daemon.job_manager().unwrap().kill(&job).unwrap();
        let arc = w.arc();
        let mut row = arc.get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
        row.body["ended"] = json!({"reason": reason});
        arc.cas_update(KIND_JOB_MONITORS, &id, row.generation, &row.body)
            .unwrap();
        let monitor = w.record(&id);
        let board = w.board();
        assert_eq!(card_covered(&board), told, "{reason}: {board}");
        assert_eq!(w.record(&id), monitor, "reading changed the watch");
        let fired = scan(&w.daemon, w.daemon.clock().now_ms()).fired;
        assert_eq!(fired.len(), usize::from(told), "{reason}");
        let wake = w.record(&id).wake;
        assert_eq!(wake.is_some_and(|w| w.reason == reason), told);
    }
}

#[cfg(unix)]
#[test]
fn a_failed_last_wake_covers_its_card_while_it_will_run_again() {
    for (attempts, again) in [(0, true), (1, true), (2, false)] {
        let w = card_world();
        let id = w
            .monitor(
                "exit 4",
                json!({"wake_on":"exit","prompt":"Read site/film-day."}),
            )
            .unwrap();
        assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
        assert_eq!(
            scan(&w.daemon, w.daemon.clock().now_ms()).fired,
            [id.as_str()]
        );
        let arc = w.arc();
        let mut rec = arc.get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
        rec.body["wake"]["attempts"] = json!(attempts);
        arc.cas_update(KIND_JOB_MONITORS, &id, rec.generation, &rec.body)
            .unwrap();
        let mut task = arc.get_scheduled_task(&id).unwrap().unwrap();
        task.body.status = "interrupted".into();
        task.body.enabled = false;
        let body = serde_json::to_value(&task.body).unwrap();
        arc.cas_update(ouro_arc::KIND_SCHEDULED_TASKS, &id, task.generation, &body)
            .unwrap();
        let board = w.board();
        assert_eq!(card_covered(&board), again, "{board}");
        assert_eq!(w.listed(json!({}))["status"] == "active", again);
        scan(&w.daemon, w.daemon.clock().now_ms());
        assert_eq!(w.status(&id) == "active", again);
    }
}

#[cfg(unix)]
#[test]
fn a_job_that_ended_unseen_before_the_expiry_still_covers_its_card() {
    let w = card_world();
    let id = w
        .monitor(
            "exit 4",
            json!({"wake_on":"exit","expires_in_minutes":1,"prompt":"Read site/film-day."}),
        )
        .unwrap();
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    w.clock.advance(60_000);
    let board = w.board();
    assert!(card_covered(&board), "{board}");
    let now = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, now).fired, [id.as_str()]);
    assert_eq!(w.record(&id).wake.unwrap().reason, "exited");
}

#[cfg(unix)]
#[test]
fn a_job_with_no_record_covers_its_card_and_the_next_scan_deals_with_it() {
    for (relaunches, left) in [(0, true), (MAX_RELAUNCHES, false)] {
        let w = card_world();
        let mut jobs = WatchCleanup::new(&w.daemon);
        let id = w
            .monitor(
                "sleep 60",
                json!({"wake_on":"exit","prompt":"Read site/film-day."}),
            )
            .unwrap();
        jobs.keep(&w.record(&id).job_id);
        let arc = w.arc();
        let mut rec = arc.get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
        rec.body["job_id"] = json!("lost");
        rec.body["relaunches"] = json!(relaunches);
        arc.cas_update(KIND_JOB_MONITORS, &id, rec.generation, &rec.body)
            .unwrap();
        let board = w.board();
        assert!(card_covered(&board), "{board}");
        scan(&w.daemon, w.daemon.clock().now_ms());
        let after = w.record(&id);
        assert_eq!(after.job_id != "lost", left);
        assert_eq!(
            after.wake.map(|w| w.reason),
            (!left).then(|| "crashed".into())
        );
        if left {
            jobs.keep(&after.job_id);
        }
    }
}

#[cfg(unix)]
#[test]
fn the_scan_that_finds_a_job_over_is_its_last_check() {
    for scanned in [false, true] {
        let w = world();
        w.card();
        let id = w
            .monitor(
                "echo done; while [ ! -f go ]; do sleep 0.1; done",
                json!({"wake_on":"line","match":"^other","max_wakes":3,
                    "prompt":"Read site/film-day."}),
            )
            .unwrap();
        w.wait_output(&id, "done");
        if scanned {
            assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()), Scan::default());
        }
        w.touch("go");
        assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
        w.clock.advance(3_600_000);
        let found = w.daemon.clock().now_ms();
        assert_eq!(scan(&w.daemon, found).fired, [id.as_str()]);
        for input in [json!({}), json!({"id":id})] {
            assert_eq!(w.listed(input)["observation"]["last_scan_ms"], found);
        }
        let board = w.board();
        assert!(
            board.contains(&ouro_arc::format_iso8601_utc(found)),
            "{board}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_queued_wake_still_covers_its_card_when_the_job_has_gone() {
    let w = world();
    w.card();
    let arc = w.arc();
    let mut jobs = WatchCleanup::new(&w.daemon);
    let id = w
        .monitor(
            "echo news; while [ ! -f go ]; do sleep 0.1; done",
            json!({"wake_on":"line","match":"^news","max_wakes":3,
                "prompt":"Read site/film-day."}),
        )
        .unwrap();
    let job = w.record(&id).job_id;
    jobs.keep(&job);
    w.wait_output(&id, "news");
    assert!(wait_for(|| {
        w.clock.advance(60_000);
        scan(&w.daemon, w.daemon.clock().now_ms()).fired == [id.clone()]
    }));
    assert!(!w.record(&id).wake.unwrap().last);
    w.touch("go");
    assert!(wait_for(
        || arc.get_job(&job).unwrap().unwrap().status == JobStatus::Exited
    ));
    let board = w.board();
    assert!(
        card_covered(&board) && board.contains("wake queued; not looking: job gone"),
        "{board}"
    );
    assert!(card_covered(&board), "{board}");
}

#[test]
fn a_standing_watch_reports_quiet_checks_during_a_wake_and_keeps_them_on_pause() {
    let w = world();
    w.card();
    let (made, error) = w.call(
        "schedule_task",
        json!({"title":"Film", "prompt":"Check the film.", "on_event":"^news", "max_wakes":2}),
    );
    assert!(!error, "{made}");
    let id = made["watch_id"].as_str().unwrap();
    ouro_daemon::senses::events::append(&w.root, &["news".into()]).unwrap();
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()).fired, [id]);
    w.clock.advance(60_000);
    let checked = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, checked), Scan::default());
    let evidence = format!(
        "event log checked {}",
        ouro_arc::format_iso8601_utc(checked)
    );
    let board = w.board();
    assert!(
        board.contains("wake queued") && board.contains(&evidence),
        "{board}"
    );
    let arc = w.arc();
    // Its last wake covers as much as the ones before it.
    let set_last = |last: bool| {
        let mut rec = arc.get_record(KIND_JOB_MONITORS, id).unwrap().unwrap();
        rec.body["wake"]["last"] = json!(last);
        arc.cas_update(KIND_JOB_MONITORS, id, rec.generation, &rec.body)
            .unwrap();
    };
    set_last(true);
    let board = w.board();
    assert!(board.contains("wake queued"), "{board}");
    set_last(false);
    let claim = arc
        .claim_due_scheduled_task(checked, "busy", false, &[])
        .unwrap()
        .unwrap();
    let board = w.board();
    assert!(
        board.contains("wake running") && board.contains(&evidence),
        "{board}"
    );
    assert!(arc.release_scheduled_task_claim(&claim).unwrap());
    w.tune(id, "paused");
    assert_eq!(w.record(id).last_scan_ms, Some(checked));
    assert_eq!(w.record(id).wakes, 1);
}

#[test]
fn an_event_watch_reports_input_even_when_nothing_matches() {
    let w = world();
    w.card();
    let (made, error) = w.call(
        "schedule_task",
        json!({
            "title":"Film", "prompt":"Read site/film-day.", "on_event":"^wanted"
        }),
    );
    assert!(!error, "{made}");
    let id = made["watch_id"].as_str().unwrap();
    let check = || {
        let now = w.daemon.clock().now_ms();
        assert!(scan(&w.daemon, now).fired.is_empty());
        now
    };
    check();
    assert!(w.listed(json!({}))["observation"]["last_event_seen_ms"].is_null());
    ouro_daemon::senses::events::append(&w.root, &["other event".into()]).unwrap();
    let seen = check();
    w.clock.advance(60_000);
    let quiet = check();
    let brief = w.listed(json!({}));
    assert_eq!(brief["status"], "watching", "{brief}");
    let obs = &brief["observation"];
    assert_eq!(obs["last_event_seen_ms"], seen);
    assert_eq!(obs["last_scan_ms"], quiet);
    assert_eq!(*obs, w.listed(json!({"id":id}))["observation"]);
    let board = w.board();
    assert!(
        board.contains("event log checked 2026-12-21T17:01:02Z"),
        "{board}"
    );
    assert!(
        board.contains("last event seen 2026-12-21T17:00:02Z"),
        "{board}"
    );
    assert_eq!(w.record(id).wakes, 0);

    let log = ouro_arc::events_log_path(&w.root);
    std::fs::rename(&log, log.with_extension("log.1")).unwrap();
    std::fs::create_dir(&log).unwrap();
    w.arc()
        .put_record(
            "event_relay",
            "cursor",
            &json!({
                "at_ms":seen, "failing":{"tried_ms":quiet}
            }),
        )
        .unwrap();
    check();
    let unreadable = w.listed(json!({}));
    assert_eq!(unreadable["status"], "unknown");
    let obs = &unreadable["observation"];
    assert_eq!(obs["last_scan_ms"], quiet);
    assert_eq!(obs["last_event_seen_ms"], seen);
    assert_eq!(obs["relay_checked_ms"], seen);
    assert_eq!(obs["relay_failed_ms"], quiet);
    let board = w.board();
    assert!(
        board.contains("could not check") && board.contains("relay pull failed"),
        "{board}"
    );
}

#[cfg(unix)]
#[test]
fn an_exit_monitor_wakes_once_when_its_command_exits_and_spends_no_turn_while_waiting() {
    let w = world();
    w.card();
    let mut jobs = WatchCleanup::new(&w.daemon);
    let id = w
        .monitor(
            "while [ ! -f go ]; do sleep 0.1; done; echo the mac is up; exit 4",
            json!({"wake_on": "exit", "max_wakes": 2, "prompt": "Tell Ari the Mac is back."}),
        )
        .unwrap();
    jobs.keep(&w.record(&id).job_id);
    assert_eq!(w.status(&id), TASK_WATCHING);
    let (list, _) = w.call("list_scheduled_tasks", json!({"include_completed": false}));
    let listed = &list["scheduled_tasks"][0];
    assert_eq!(listed["status"], "watching");
    assert_eq!(listed["watch"]["wake_on"], "exit");
    let board = w.board();
    assert!(
        board.lines().any(|line| {
            line.contains(&format!("- watch {id} ")) && line.contains("Tell Ari the Mac is back.")
        }),
        "{board}"
    );
    assert!(board.contains("1 idle cards ("), "{board}");
    assert!(!board.contains("work on open cards is unknown"), "{board}");

    let calls = w.model.all().len();
    for _ in 0..3 {
        let quiet = w.scheduler.tick();
        assert!(
            quiet.monitors_fired.is_empty() && quiet.tasks_ran.is_empty(),
            "{quiet:?}"
        );
    }
    assert_eq!(w.model.all().len(), calls, "waiting spent a model turn");

    w.touch("go");
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    let woke = w.scheduler.tick();
    assert_eq!(woke.monitors_fired, vec![id.clone()]);
    assert_eq!(woke.tasks_ran, vec![id.clone()]);
    let prompt = w.model.all().pop().unwrap();
    for part in [
        "Tell Ari the Mac is back.",
        "it exited with code 4",
        "the mac is up",
        "The watch is finished",
        "Prompt written at (UTC): 2026-12-21T17:00:01Z. If a person or a card has said otherwise since, follow that",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }

    let after = w.scheduler.tick();
    assert!(after.monitors_fired.is_empty() && after.tasks_ran.is_empty());
    assert!(w.record(&id).done);
    assert_eq!(w.status(&id), "completed");
}

/// macOS has no `timeout` of its own; without one the command never ran and only the fallback spoke.
#[test]
fn a_monitor_runs_the_command_inside_timeout() {
    let w = world();
    let Some(id) = w.monitor(
        "timeout 20 echo reached it || echo NOTUP",
        json!({"wake_on": "exit", "prompt": "Go on."}),
    ) else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    let log = w.daemon.job_manager().unwrap().log_tail(&w.job(&id), 4000);
    assert_eq!(log, "reached it\n");
}

#[test]
fn the_pr_watch_alternative_wakes_on_a_merge_without_a_relay() {
    let w = world();
    let (watch, error) = w.call(
        "schedule_task",
        json!({"title": "PR closed", "prompt": "Tell me.", "on_event": "^github example/project#42 pull_request closed"}),
    );
    assert!(!error, "{watch}");
    let warning = watch["warning"].as_str().unwrap();
    let pattern = "^(CLOSED|MERGED)$";
    assert!(
        warning.contains(pattern)
            && warning.contains("wake_on: line")
            && warning.contains("gh pr view"),
        "{warning}"
    );
    let Some(id) = w.monitor(
        r#"gh() { echo "$state"; }; for state in OPEN MERGED; do gh pr view 42 -R example/project --json state --jq .state; done"#,
        json!({"wake_on": "line", "match": pattern, "target_sense": "cli", "target_conversation_id": "pr"}),
    ) else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    assert_eq!(
        scan(&w.daemon, w.daemon.clock().now_ms()).fired,
        std::slice::from_ref(&id)
    );
    let wake = w.record(&id).wake.unwrap();
    assert_eq!(wake.reason, "matched");
    assert_eq!(wake.lines, ["MERGED"]);
}

#[test]
fn a_line_monitor_queues_a_match_that_lands_during_a_wake_and_stops_after_max_wakes() {
    let w = world();
    let Some(id) = w.monitor(
        "for i in 1 2 3; do while [ ! -f s$i ]; do sleep 0.1; done; echo \"noise $i\"; echo \"READY $i\"; done; sleep 60",
        json!({"wake_on": "line", "match": "^READY", "max_wakes": 2}),
    ) else {
        return;
    };
    w.touch("s1");
    w.wait_output(&id, "READY 1");
    let now = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, now).fired, vec![id.clone()]);
    assert_eq!(w.status(&id), "active");

    // A second match while the first wake waits to run is kept, not dropped.
    w.touch("s2");
    w.wait_output(&id, "READY 2");
    assert!(scan(&w.daemon, now).fired.is_empty());
    assert_eq!(w.record(&id).matched, vec!["READY 2"]);

    let first = w.scheduler.tick();
    assert_eq!(first.tasks_ran, vec![id.clone()]);
    let prompt = w.model.all().pop().unwrap();
    let marked =
        "Matched lines:\n<outside from=\"a background command's output\">\nREADY 1\n</outside>\n";
    assert!(prompt.contains(marked), "{prompt}");
    assert!(!prompt.contains("noise 1\nREADY 2"), "{prompt}");
    assert!(prompt.contains("1 of 2 wakes used"), "{prompt}");
    assert!(prompt.contains(&format!("id `{id}`")), "{prompt}");

    // Once that turn ends, the queued match wakes the agent again: the last wake stops the job.
    w.clock.advance(1_000);
    let second = w.scheduler.tick();
    assert_eq!(second.monitors_fired, vec![id.clone()]);
    assert_eq!(second.tasks_ran, vec![id.clone()]);
    let prompt = w.model.all().pop().unwrap();
    assert!(prompt.contains("READY 2"), "{prompt}");
    assert!(prompt.contains("The watch is finished"), "{prompt}");
    assert!(wait_for(|| w.job(&id).status == JobStatus::Killed));

    w.touch("s3");
    let calls = w.model.all().len();
    w.scheduler.tick();
    w.scheduler.tick();
    assert_eq!(w.model.all().len(), calls);
    assert!(w.record(&id).done);
}

#[test]
fn a_burst_of_matching_lines_wakes_once_after_the_debounce() {
    let w = world();
    let Some(id) = w.monitor(
        "while [ ! -f go ]; do sleep 0.1; done; echo hit a; echo hit b; echo hit c; sleep 60",
        json!({"wake_on": "line", "match": "hit", "debounce_seconds": 30, "max_wakes": 5}),
    ) else {
        return;
    };
    w.touch("go");
    w.wait_output(&id, "hit c");
    assert!(w.scheduler.tick().monitors_fired.is_empty());
    w.clock.advance(30_000);
    let woke = w.scheduler.tick();
    assert_eq!(woke.monitors_fired, vec![id.clone()]);
    let prompt = w.model.all().pop().unwrap();
    assert!(prompt.contains("hit a\nhit b\nhit c"), "{prompt}");
    assert!(!prompt.contains("more line"), "{prompt}");
    let (_, is_error) = w.call("cancel_scheduled_task", json!({"id": id}));
    assert!(!is_error);
    w.scheduler.tick();
    assert!(wait_for(|| w.job(&id).status == JobStatus::Killed));
}

#[test]
fn a_wake_says_how_many_matching_lines_it_leaves_out() {
    let w = world();
    let burst = "i=0; while [ $i -lt 32 ]; do echo hit $i; i=$((i+1)); done; sleep 60";
    let line = json!({"wake_on": "line", "match": "hit", "debounce_seconds": 30, "max_wakes": 5});
    let Some(id) = w.monitor(burst, line) else {
        return;
    };
    w.wait_output(&id, "hit 31");
    w.scheduler.tick();
    w.clock.advance(30_000);
    assert_eq!(w.scheduler.tick().monitors_fired, [id.as_str()]);
    let prompt = w.model.all().pop().unwrap();
    let job = w.record(&id).job_id;
    let left_out = format!(
        "hit 31\n</outside>\n12 more lines matched before these and can't be shown here. `job_status` with \
         job_id `{job}` shows the end of that job's output, and names the file with all of it \
         except to guests.\n"
    );
    assert!(prompt.contains("output\">\nhit 12\n"), "{prompt}");
    assert!(prompt.contains(&left_out), "{prompt}");
    let (said, failed) = w.call("job_status", json!({"job_id": job}));
    assert!(
        !failed && said["log_tail"].as_str().unwrap().contains("hit 11\n"),
        "{said}"
    );
    let (answer, _) = w.call("cancel_scheduled_task", json!({"id": id}));
    assert!(answer.get("unsent_left_out").is_none(), "{answer}");

    // A command started again runs as another job, and the lines are in the first one's log.
    let killed = "if [ -f ran ]; then sleep 60; fi; touch ran; i=0; while [ $i -lt 32 ]; do \
                  echo hit $i; i=$((i+1)); done; kill -KILL $$";
    let line = json!({"wake_on": "line", "match": "hit", "max_wakes": 5});
    let killed = w.monitor(killed, line).unwrap();
    let first = w.record(&killed).job_id;
    assert!(wait_for(|| w.job(&killed).status == JobStatus::Exited));
    assert_eq!(w.scheduler.tick().monitors_fired, [killed.as_str()]);
    assert_ne!(w.record(&killed).job_id, first);
    let prompt = w.model.all().pop().unwrap();
    let left_out = format!(
        "12 more lines matched before these and can't be shown here. \
                            `job_status` with job_id `{first}` shows"
    );
    assert!(prompt.contains(&left_out), "{prompt}");
    w.call("cancel_scheduled_task", json!({"id": killed}));

    let made = json!({"title": "Build", "prompt": "Check it", "on_event": "^build"});
    let (made, _) = w.call("schedule_task", made);
    let events: Vec<String> = (0..21).map(|i| format!("build {i}")).collect();
    ouro_daemon::senses::events::append(&w.root, &events).unwrap();
    assert_eq!(
        w.scheduler.tick().monitors_fired,
        [made["watch_id"].as_str().unwrap()]
    );
    let prompt = w.model.all().pop().unwrap();
    let left_out =
        "build 20\n</outside>\n1 more line matched before these and can't be shown here. Look at";
    assert!(prompt.contains(left_out), "{prompt}");
}

#[test]
fn a_line_monitor_whose_job_exits_without_a_match_says_so() {
    let w = world();
    let Some(id) = w.monitor(
        "echo nothing to see; exit 2",
        json!({"wake_on": "line", "match": "FOUND"}),
    ) else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    let woke = w.scheduler.tick();
    assert_eq!(woke.monitors_fired, vec![id.clone()]);
    let prompt = w.model.all().pop().unwrap();
    assert!(prompt.contains("it exited with code 2"), "{prompt}");
    assert!(prompt.contains("nothing to see"), "{prompt}");
}

#[test]
fn a_line_monitor_whose_job_ends_well_says_no_line_matched_before_its_prompt() {
    let w = world();
    let Some(id) = w.monitor(
        "echo delivered",
        json!({"wake_on": "line", "match": "^UNDELIVERED", "prompt": "Find out why it failed."}),
    ) else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    assert_eq!(w.scheduler.tick().monitors_fired, vec![id.clone()]);
    let prompt = w.model.all().pop().unwrap();
    let at = |part: &str| {
        prompt
            .find(part)
            .unwrap_or_else(|| panic!("{part}: {prompt}"))
    };
    let unmatched = at("No line matched `^UNDELIVERED`, and the watch is over.");
    assert!(unmatched < at("it exited with code 0"), "{prompt}");
    assert!(unmatched < at("Find out why it failed."), "{prompt}");
}

#[test]
fn a_line_monitor_that_matched_never_says_nothing_did_until_it_ends_without_another() {
    let w = world();
    let Some(id) = w.monitor(
        "echo hit; while [ ! -f go ]; do sleep 0.1; done",
        json!({"wake_on": "line", "match": "hit", "max_wakes": 5}),
    ) else {
        return;
    };
    w.wait_output(&id, "hit");
    assert_eq!(w.scheduler.tick().monitors_fired, vec![id.clone()]);
    let matched = w.model.all().pop().unwrap();
    assert!(matched.contains("a line matched"), "{matched}");
    assert!(!matched.contains("No line matched"), "{matched}");
    w.touch("go");
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    w.clock.advance(1_000);
    let second = w.scheduler.tick();
    assert_eq!(second.monitors_fired, vec![id.clone()]);
    assert_eq!(second.tasks_ran, vec![id.clone()]);
    let ended = w.model.all().pop().unwrap();
    assert!(
        ended.contains("No line matched `hit` since it last woke you"),
        "{ended}"
    );
}

#[test]
fn a_monitor_still_running_at_its_expiry_is_stopped_and_says_it_expired() {
    let w = world();
    let Some(id) = w.monitor(
        "sleep 60",
        json!({"wake_on": "exit", "expires_in_minutes": 1}),
    ) else {
        return;
    };
    w.wait_output(&id, "");
    assert!(w.scheduler.tick().monitors_fired.is_empty());
    w.clock.advance(60_000);
    let woke = w.scheduler.tick();
    assert_eq!(woke.monitors_fired, vec![id.clone()]);
    assert!(w.model.all().pop().unwrap().contains("it expired"));
    assert!(wait_for(|| w.job(&id).status == JobStatus::Killed));
}

#[test]
fn cancelling_a_monitor_stops_its_job_and_killing_the_job_ends_it_quietly() {
    let w = world();
    let Some(cancelled) = w.monitor("sleep 60", json!({"wake_on": "exit"})) else {
        return;
    };
    let killed = w.monitor("sleep 60", json!({"wake_on": "exit"})).unwrap();
    let (_, is_error) = w.call("cancel_scheduled_task", json!({"id": cancelled}));
    assert!(!is_error);
    let job_id = w.record(&killed).job_id;
    let (_, is_error) = w.call("job_kill", json!({"job_id": job_id}));
    assert!(!is_error);
    let calls = w.model.all().len();
    let tick = w.scheduler.tick();
    assert!(tick.monitors_fired.is_empty(), "{tick:?}");
    assert_eq!(w.model.all().len(), calls);
    assert_eq!(w.job(&cancelled).status, JobStatus::Killed);
    assert!(w.record(&cancelled).done && w.record(&killed).done);
    assert_eq!(w.status(&killed), "cancelled");
}

#[test]
fn cancelling_a_watch_gives_the_matched_lines_no_turn_has_had() {
    let w = world();
    let watch = |command: &str| {
        let line = json!({"wake_on": "line", "match": "^READY", "max_wakes": 5});
        w.monitor(command, line)
    };
    let cancel = |id: &str| {
        let (answer, failed) = w.call("cancel_scheduled_task", json!({"id": id}));
        assert!(!failed && answer["job"] == "stopped", "{answer}");
        answer
    };
    // Printed since the last scan, the last of them with no newline yet.
    let Some(unread) = watch("echo noise; echo READY 1; printf 'READY 2'; sleep 60") else {
        return;
    };
    w.wait_output(&unread, "READY 2");
    let both = json!(["READY 1", "READY 2"]);
    assert_eq!(cancel(&unread)["unsent_lines"], both);
    assert_eq!(w.job(&unread).status, JobStatus::Killed);

    // A burst longer than a wake carries is given whole.
    let burst = watch("i=0; while [ $i -lt 30 ]; do echo READY $i; i=$((i+1)); done; sleep 60");
    let burst = burst.unwrap();
    w.wait_output(&burst, "READY 29");
    let answer = cancel(&burst);
    let lines = answer["unsent_lines"].as_array().unwrap();
    assert_eq!(lines.len(), 30, "{answer}");
    assert!(answer.get("unsent_left_out").is_none(), "{answer}");

    // One longer than a single read (8 MiB) and than 1,000 lines gives the latest 1,000.
    let flood = "i=0; while [ $i -lt 1200 ]; do echo READY $i; i=$((i+1)); done; \
                 yes 'nothing of note' | head -c 9000000; echo; echo READY 1200; sleep 60";
    let flood = watch(flood).unwrap();
    w.wait_output(&flood, "READY 1200");
    let latest: Vec<String> = (201..=1200).map(|i| format!("READY {i}")).collect();
    let answer = cancel(&flood);
    assert_eq!(answer["unsent_left_out"], 201);
    let lines = &answer["unsent_lines"];
    assert!(
        *lines == json!(latest),
        "{} lines",
        lines.as_array().unwrap().len()
    );

    // Of long lines it gives only the latest 100 KB, so the answer still fits in the turn.
    let long = "for n in 1 2; do printf \"READY $n \"; yes x | head -c 120000 | tr -d '\\n'; echo; \
                done; echo written; sleep 60";
    let long = watch(long).unwrap();
    w.wait_output(&long, "written");
    let answer = cancel(&long);
    assert_eq!(answer["unsent_left_out"], 1);
    let lines: Vec<String> = serde_json::from_value(answer["unsent_lines"].clone()).unwrap();
    assert!(lines.len() == 1 && lines[0].starts_with("READY 2 x"));
    assert_eq!(lines[0].len(), "READY 2 ".len() + 60_000);

    // A wake still queued that had no room for all, with more printed since it. The count stays
    // with the lines, also when asked for again.
    let over = "i=0; while [ $i -lt 23 ]; do echo READY $i; i=$((i+1)); done; \
                while [ ! -f more ]; do sleep 0.1; done; echo READY 23; sleep 60";
    let over = watch(over).unwrap();
    w.wait_output(&over, "READY 22");
    let now_ms = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, now_ms).fired, [over.as_str()]);
    w.touch("more");
    w.wait_output(&over, "READY 23");
    assert_eq!(cancel(&over)["unsent_left_out"], 3);
    let (again, _) = w.call("cancel_scheduled_task", json!({"id": over}));
    assert_eq!(again["unsent_left_out"], 3);
    assert_eq!(again["unsent_lines"].as_array().unwrap().len(), 21);

    // A wake still queued, with more printed since it. The answer may be lost, so asking again
    // gives the lines again, also after a scan.
    let queued =
        watch("echo READY 1; while [ ! -f on ]; do sleep 0.1; done; echo READY 2; sleep 60")
            .unwrap();
    w.wait_output(&queued, "READY 1");
    assert_eq!(
        scan(&w.daemon, w.daemon.clock().now_ms()).fired,
        [queued.as_str()]
    );
    w.touch("on");
    w.wait_output(&queued, "READY 2");
    assert_eq!(cancel(&queued)["unsent_lines"], both);
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    let (again, _) = w.call("cancel_scheduled_task", json!({"id": queued}));
    assert_eq!(again["unsent_lines"], both);

    // Printed before a pause that no scan came between.
    let paused = watch("echo READY 1; echo READY 2; sleep 60").unwrap();
    w.wait_output(&paused, "READY 2");
    w.tune(&paused, "paused");
    assert_eq!(cancel(&paused)["unsent_lines"], both);

    // A turn has had its only match, so there is nothing to give.
    let told = watch("echo READY 1; sleep 60").unwrap();
    w.wait_output(&told, "READY 1");
    assert_eq!(w.scheduler.tick().tasks_ran, [told.as_str()]);
    assert!(cancel(&told).get("unsent_lines").is_none());
    assert!(w.scheduler.tick().tasks_ran.is_empty());
}

#[test]
fn a_cancel_from_another_chat_hides_a_private_links_key_in_the_unsent_lines() {
    let w = world();
    let made = json!({"title": "Build", "prompt": "Check it", "on_event": "^build"});
    let (made, failed) = w.call("schedule_task", made);
    assert!(!failed, "{made}");
    let id = json!({"id": made["watch_id"]});
    // Made up: it opens nothing.
    let line = "build at https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    ouro_daemon::senses::events::append(&w.root, &[line.to_string()]).unwrap();
    let by = |session, tool| w.call_in(session, Trust::Family, tool, id.clone()).0;

    let other = by("other", "cancel_scheduled_task");
    let hidden = "build at https://plans.example/s/[REDACTED:link-key]";
    assert_eq!(other["unsent_lines"], json!([hidden]), "{other}");
    // It says where the line is whole, and it is.
    let how = other["hidden"].as_str().unwrap();
    assert!(how.contains("list_scheduled_tasks"), "{how}");
    let whole = by("other", "list_scheduled_tasks");
    let watch = &whole["scheduled_tasks"][0]["watch"];
    assert_eq!(watch["matched"], json!([line]), "{whole}");

    let own = by("cli", "cancel_scheduled_task");
    assert_eq!(own["unsent_lines"], json!([line]), "{own}");
    assert!(own.get("hidden").is_none(), "{own}");
}

#[test]
fn cancelling_an_event_watch_gives_its_unread_events_to_a_turn_with_its_trust() {
    let w = world();
    let made = json!({"title": "Build", "prompt": "Check it", "on_event": "^build"});
    let (made, failed) = w.call("schedule_task", made);
    assert!(!failed, "{made}");
    let id = made["watch_id"].as_str().unwrap();
    let append = |lines: &[&str]| {
        let lines: Vec<String> = lines.iter().map(ToString::to_string).collect();
        ouro_daemon::senses::events::append(&w.root, &lines).unwrap();
    };
    append(&["noise", "build one"]);
    // The first is in a wake still queued, and the second hasn't been read.
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()).fired, [id]);
    append(&["build two"]);
    let cancel = |trust| {
        w.call_as(trust, "cancel_scheduled_task", json!({"id": id}))
            .0
    };
    let listed = |trust| {
        let (listed, _) = w.call_as(trust, "list_scheduled_tasks", json!({"id": id}));
        listed["scheduled_tasks"][0]["watch"].clone()
    };
    // Neither listing the task nor cancelling it shows them to a turn with less trust.
    let hidden = || {
        let shown = listed(Trust::Friend);
        assert!(shown.is_object(), "{shown}");
        assert!(!shown.to_string().contains("build one"), "{shown}");
    };
    assert_eq!(listed(Trust::Own)["wake"]["lines"], json!(["build one"]));
    hidden();
    let withheld = cancel(Trust::Friend);
    let said = withheld["unsent_lines"].as_str().unwrap();
    assert!(said.starts_with("2 matched"), "{said}");
    assert!(!withheld.to_string().contains("build one"), "{withheld}");
    let both = json!(["build one", "build two"]);
    assert_eq!(listed(Trust::Own)["matched"], both);
    hidden();
    assert_eq!(cancel(Trust::Own)["unsent_lines"], both);
}

/// Starts a watch whose line matches while its turn runs, then makes `call` on it: at once, or
/// after a step that showed it the wake.
struct CancelsItsWatch {
    call: (&'static str, Value),
    daemon: Arc<Daemon>,
    reads_first: bool,
    steps: Mutex<Vec<String>>,
}

impl ModelExecutor for CancelsItsWatch {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut steps = self.steps.lock().unwrap();
        steps.push(serde_json::to_string(&req.messages).unwrap());
        let arc = self.daemon.arc_store().unwrap();
        let cancel = || {
            let id = arc.list(KIND_JOB_MONITORS).unwrap()[0].id.clone();
            let (name, mut input) = self.call.clone();
            input["id"] = json!(id);
            (name, input)
        };
        let (name, input) = match steps.len() {
            1 => (
                "shell",
                json!({"command": "echo 'match one'; sleep 60", "wake_on": "line",
                       "match": "^match", "max_wakes": 5}),
            ),
            2 => {
                assert!(wait_for(|| {
                    scan(&self.daemon, self.daemon.clock().now_ms());
                    let monitors = arc.list(KIND_JOB_MONITORS).unwrap();
                    monitors.iter().any(|m| !m.body["wake"].is_null())
                }));
                if self.reads_first {
                    ("list_scheduled_tasks", json!({}))
                } else {
                    cancel()
                }
            }
            3 if self.reads_first => cancel(),
            _ => return SyntheticModel.complete(req, &CancelToken::new()),
        };
        let id = format!("call-{}", steps.len());
        Ok(Box::new(
            [
                Ok(ModelEvent::Block(ContentBlock::tool_use(id, name, input))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
            .into_iter(),
        ))
    }
}

#[test]
fn a_turn_that_cancels_its_own_watch_gets_only_the_lines_it_has_not_been_shown() {
    if cfg!(windows) {
        return;
    }
    for reads_first in [false, true] {
        let w = world();
        let model = Arc::new(CancelsItsWatch {
            call: ("cancel_scheduled_task", json!({})),
            daemon: Arc::clone(&w.daemon),
            reads_first,
            steps: Mutex::default(),
        });
        let mut req = TurnRequest::new("cli:chat", "Watch it.");
        req.trust = Trust::Family;
        w.daemon
            .run_turn_arc(&req, Arc::clone(&model) as _)
            .unwrap();
        let steps = model.steps.lock().unwrap();
        let all = steps.last().unwrap();
        assert!(all.contains("cancelled"), "{all}");
        assert_eq!(all.contains("unsent_lines"), !reads_first, "{all}");
        assert_eq!(all.contains("a line matched"), reads_first, "{all}");
    }
}

#[test]
fn a_relaunched_watch_keeps_the_shell_session_id_of_its_starter() {
    check_relaunched_watch(world(), Trust::Family);
}

#[test]
fn a_sandboxed_watch_keeps_its_shell_session_id_and_confinement_after_restart() {
    let w = world();
    if let Err(reason) = w
        .daemon
        .sandbox()
        .select(&ouro_sandbox::SandboxSpec::locked_down("workspace"))
    {
        let (body, failed) = w.call_as(
            Trust::Friend,
            "shell",
            json!({"command": "echo probe", "wake_on": "exit"}),
        );
        assert!(
            failed && body.to_string().contains("sandbox unavailable"),
            "{body}"
        );
        assert!(w.arc().list(KIND_JOB_MONITORS).unwrap().is_empty());
        eprintln!("Sandbox unavailable; verified refusal only: {reason}");
        return;
    }
    check_relaunched_watch(w, Trust::Friend);
}

fn check_relaunched_watch(w: World, trust: Trust) {
    let command = if cfg!(windows) {
        "echo %OURO_SESSION_ID%"
    } else {
        r#"echo "$OURO_SESSION_ID""#
    };
    let (foreground, failed) = w.call_as(trust, "shell", json!({"command": command}));
    assert!(!failed, "{foreground}");
    let starter = foreground["stdout"].as_str().unwrap().trim();
    assert!(!starter.is_empty());
    let (another, failed) = world().call_as(trust, "shell", json!({"command": command}));
    assert!(!failed, "{another}");
    assert_ne!(another["stdout"], foreground["stdout"]);
    let (watch, failed) = w.call_as(
        trust,
        "shell",
        json!({
            "command": command, "wake_on": "exit",
            "target_sense": "teams", "target_conversation_id": "elsewhere"
        }),
    );
    assert!(!failed, "{watch}");
    let id = watch["watch_id"].as_str().unwrap();
    let first = w.record(id).job_id;
    let check = |daemon: &Daemon, job_id: &str, expected: &str| {
        let jobs = daemon.job_manager().unwrap();
        let job = || jobs.store().get_job(job_id).unwrap().unwrap();
        assert!(wait_for(|| job().status == JobStatus::Exited));
        assert_eq!(jobs.log_tail(&job(), 4000).trim(), expected);
        job()
    };
    let original = check(&w.daemon, &first, starter);
    assert_eq!(
        original.sandbox_profile.starts_with("none:"),
        trust == Trust::Family
    );
    // Stand in for a vanished process without leaving any live children.
    w.arc()
        .set_job_status(&first, original.generation, JobStatus::Dead, None)
        .unwrap();
    drop(w.scheduler);
    drop(w.daemon);
    let reopened = Daemon::open(&w.root).unwrap().with_clock(w.clock.clone());
    let arc = reopened.arc_store().unwrap();
    let relaunch = |previous: &str, expected: &str| {
        let scan = scan(&reopened, reopened.clock().now_ms());
        assert!(scan.errors.is_empty(), "{scan:?}");
        let watch = arc.get_record(KIND_JOB_MONITORS, id).unwrap().unwrap();
        let restarted: JobMonitor = serde_json::from_value(watch.body).unwrap();
        assert_ne!(restarted.job_id, previous);
        let job = check(&reopened, &restarted.job_id, expected);
        assert_eq!(job.machine_id, original.machine_id);
        // Named for the chat it runs for, which is its own once its creator is lost.
        let same_chat = job.sandbox_profile == original.sandbox_profile;
        assert_eq!(same_chat, expected == starter || !trust.is_guest());
        let backend =
            |job: &ouro_arc::JobRecord| job.sandbox_profile.split(':').next().map(str::to_owned);
        assert_eq!(backend(&job), backend(&original));
        job
    };
    let mut job = relaunch(&first, starter);

    // An old watch without a usable creator keeps its own scheduled identity.
    let fallback = arc.shell_session_id(&format!("scheduled:{id}")).unwrap();
    assert!(!fallback.is_empty() && fallback != starter);
    for missing in [Value::Null, json!("  ")] {
        let mut task = arc.get_record(KIND_SCHEDULED_TASKS, id).unwrap().unwrap();
        task.body["created_by_session"] = missing;
        arc.cas_update(KIND_SCHEDULED_TASKS, id, task.generation, &task.body)
            .unwrap();
        arc.set_job_status(&job.job_id, job.generation, JobStatus::Dead, None)
            .unwrap();
        job = relaunch(&job.job_id, &fallback);
    }
    eprintln!(
        "Verified {trust:?} watch and relaunch under {}",
        original.sandbox_profile
    );
}

/// It ended at the fourth loss of its life, though it had run for hours after each one before.
#[test]
fn only_losses_soon_after_a_start_use_up_a_watchs_tries() {
    let w = world();
    let when = json!({"wake_on": "exit", "expires_in_minutes": 1_440});
    let Some(id) = w.monitor("sleep 600", when) else {
        return;
    };
    let lose = || {
        let job_id = w.job(&id).job_id;
        w.daemon.job_manager().unwrap().kill(&job_id).unwrap();
        let job = w.arc().get_job(&job_id).unwrap().unwrap();
        w.arc()
            .set_job_status(&job_id, job.generation, JobStatus::Dead, None)
            .unwrap();
        w.scheduler.tick().monitors_fired
    };
    for _ in 0..MAX_RELAUNCHES + 2 {
        assert!(lose().is_empty());
        assert_eq!(w.record(&id).relaunches, 1);
        w.scheduler.tick();
        w.clock.advance(RAN_WELL_MS);
        w.scheduler.tick();
        assert_eq!(w.record(&id).relaunches, 0);
    }

    // Lost each time before it has run that long, it's told once the tries are used up.
    for _ in 0..MAX_RELAUNCHES {
        assert!(lose().is_empty());
        w.scheduler.tick();
        w.clock.advance(RAN_WELL_MS - 1);
        w.scheduler.tick();
    }
    assert_eq!(lose(), [id]);
    let told = w.model.all().pop().unwrap();
    assert!(
        told.contains("could not be started again after 3 tries"),
        "{told}"
    );
}

#[test]
fn a_vanished_job_is_started_again_then_reported_crashed() {
    let w = world();
    let Some(id) = w.monitor("echo run; sleep 60", json!({"wake_on": "exit"})) else {
        return;
    };
    let arc = w.arc();
    let vanish = |w: &World| {
        let job = w.job(&id);
        w.daemon.job_manager().unwrap().kill(&job.job_id).unwrap();
        let job = arc.get_job(&job.job_id).unwrap().unwrap();
        arc.set_job_status(&job.job_id, job.generation, JobStatus::Dead, None)
            .unwrap();
    };
    let first_job = w.record(&id).job_id;
    vanish(&w);
    assert!(w.scheduler.tick().monitors_fired.is_empty());
    let monitor = w.record(&id);
    assert_eq!(monitor.relaunches, 1);
    assert_ne!(monitor.job_id, first_job);
    w.wait_output(&id, "run");

    // Out of relaunches: the next vanish is a crash the agent hears about.
    let rec = arc.get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    let mut body = rec.body;
    body["relaunches"] = json!(MAX_RELAUNCHES);
    arc.cas_update(KIND_JOB_MONITORS, &id, rec.generation, &body)
        .unwrap();
    vanish(&w);
    let woke = w.scheduler.tick();
    assert_eq!(woke.monitors_fired, vec![id.clone()]);
    assert!(
        w.model
            .all()
            .pop()
            .unwrap()
            .contains("vanished and could not be started again after 3 tries")
    );
}

/// Loses the job `id` watches, as a reboot does.
fn lose_job(w: &World, id: &str) {
    let job_id = w.job(id).job_id;
    w.daemon.job_manager().unwrap().kill(&job_id).unwrap();
    let job = w.arc().get_job(&job_id).unwrap().unwrap();
    w.arc()
        .set_job_status(&job_id, job.generation, JobStatus::Dead, None)
        .unwrap();
}

/// Its last wake went on a line it had already been woken for, and the news it waited for was missed.
#[test]
fn what_a_command_prints_again_when_started_again_uses_up_no_wake() {
    let said = |head: &str, line: &str| {
        let line = ouro_core::outside::mark("a background command's output", line);
        format!("{head}:\n{line}\n")
    };
    for paused in [false, true] {
        let w = world();
        let Some(id) = w.monitor(
            "echo A closed; while [ ! -f go ]; do sleep 0.1; done; echo B closed; sleep 60",
            json!({"wake_on": "line", "match": "closed$", "max_wakes": 2}),
        ) else {
            return;
        };
        w.wait_output(&id, "A closed");
        assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
        let first_job = w.record(&id).job_id;
        if paused {
            w.tune(&id, "paused");
            w.tune(&id, "watching");
        } else {
            lose_job(&w, &id);
        }
        assert!(w.scheduler.tick().tasks_ran.is_empty());
        assert_ne!(w.record(&id).job_id, first_job);

        // It may be news, so the agent is told, but not at the cost of a wake it asked for.
        w.wait_output(&id, "A closed");
        w.clock.advance(1_000);
        assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
        let told = w.model.all().pop().unwrap();
        assert!(told.contains(&said("maybe old news", "A closed")), "{told}");
        assert!(told.contains("1 of 2 wakes used"), "{told}");
        assert_eq!(told.contains("started again from the top"), !paused);

        w.touch("go");
        w.wait_output(&id, "B closed");
        w.clock.advance(1_000);
        assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
        let told = w.model.all().pop().unwrap();
        assert!(told.contains(&said("Matched lines", "B closed")), "{told}");
        assert!(!told.contains("old news:"), "{told}");
        assert!(told.contains("The watch is finished"), "{told}");
    }
}

#[test]
fn cancelling_a_restarted_watch_keeps_what_an_earlier_run_printed_apart() {
    let w = world();
    let Some(id) = w.monitor(
        "echo A closed; while [ ! -f go ]; do sleep 0.1; done; echo B closed; sleep 60",
        json!({"wake_on": "line", "match": "closed$", "max_wakes": 5}),
    ) else {
        return;
    };
    w.wait_output(&id, "A closed");
    assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
    lose_job(&w, &id);
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    // The repeat is in a wake still queued, and the news hasn't been read.
    w.wait_output(&id, "A closed");
    w.clock.advance(1_000);
    assert_eq!(
        scan(&w.daemon, w.daemon.clock().now_ms()).fired,
        [id.as_str()]
    );
    assert_eq!(w.record(&id).wake.unwrap().repeats, ["A closed"]);
    w.touch("go");
    w.wait_output(&id, "B closed");

    let cancel = |trust| {
        w.call_as(trust, "cancel_scheduled_task", json!({"id": id}))
            .0
    };
    let withheld = cancel(Trust::Friend);
    let said = withheld["unsent_lines"].as_str().unwrap();
    assert!(said.starts_with("2 matched"), "{said}");
    let (listed, _) = w.call_as(Trust::Friend, "list_scheduled_tasks", json!({"id": id}));
    assert!(
        listed["scheduled_tasks"][0]["watch"].is_object(),
        "{listed}"
    );
    for shown in [withheld, listed] {
        let shown = shown.to_string();
        assert!(
            !shown.contains("A closed\"") && !shown.contains("B closed\""),
            "{shown}"
        );
    }
    // Asked again, it gives the same.
    for _ in 0..2 {
        let answer = cancel(Trust::Own);
        assert_eq!(answer["unsent_lines"], json!(["B closed"]), "{answer}");
        assert_eq!(answer["unsent_repeats"], json!(["A closed"]), "{answer}");
    }
}

/// "It failed again" is news. Only as many as earlier runs printed count as repeats.
#[test]
fn a_line_one_run_prints_twice_wakes_twice_before_and_after_a_relaunch() {
    let w = world();
    let Some(id) = w.monitor(
        "for i in 1 2 3; do while [ ! -f s$i ]; do sleep 0.1; done; echo RED; echo \"past $i\"; done; sleep 60",
        json!({"wake_on": "line", "match": "^RED", "max_wakes": 9}),
    ) else {
        return;
    };
    let printed = |step: &str| {
        w.touch(&format!("s{step}"));
        w.wait_output(&id, &format!("past {step}"));
        w.clock.advance(1_000);
        assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
        let monitor = w.record(&id);
        (monitor.wakes, monitor.wake.unwrap().lines.len())
    };
    assert_eq!(printed("1"), (1, 1));
    assert_eq!(printed("2"), (2, 1));
    // The second loss comes with nothing left over from the first: each run's lines count once.
    for _ in 0..2 {
        lose_job(&w, &id);
        assert!(w.scheduler.tick().tasks_ran.is_empty());
        assert_eq!(printed("2"), (2, 0));
        assert!(w.scheduler.tick().tasks_ran.is_empty());
    }
    assert_eq!(printed("3"), (3, 1));
    w.call("cancel_scheduled_task", json!({"id": id}));
    w.scheduler.tick();
}

#[test]
fn a_lost_jobs_output_is_read_to_its_end_before_the_last_wake() {
    let w = world();
    let Some(id) = w.monitor(
        "[ -f ran ] || { touch ran; echo FOUND one; yes | head -c 9000000; echo FOUND two; }; sleep 60",
        json!({"wake_on": "line", "match": "^FOUND", "max_wakes": 1}),
    ) else {
        return;
    };
    w.wait_output(&id, "FOUND two");
    lose_job(&w, &id);
    // The first scan reads only part of the log, so the wake waits for the rest.
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
    let monitor = w.record(&id);
    assert_eq!(monitor.wake.unwrap().lines, ["FOUND one", "FOUND two"]);
    // That was its last wake, so the command isn't run again for nothing.
    assert_eq!(monitor.relaunches, 0);
}

/// A Mac out of process slots couldn't start `ps`, so every running watch was called dead and some
/// were started twice. Here `ps` can't be found.
#[cfg(target_os = "macos")]
#[test]
fn a_running_watch_is_kept_when_no_process_can_be_started_to_look_at_it() {
    const NO_PS: &str = "OURO_TEST_NO_PS";
    if std::env::var_os(NO_PS).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(NO_PS, "1")
            .env("PATH", "/nonexistent")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let w = world();
    let when = json!({"wake_on": "line", "match": "^READY", "max_wakes": 2});
    let command = "until [ -e go ]; do /bin/sleep 0.1; done; echo READY; exec /bin/sleep 60";
    let id = w.monitor(command, when).unwrap();
    let job_id = w.record(&id).job_id;
    assert!(w.scheduler.tick().monitors_fired.is_empty());
    let jobs = w.daemon.job_manager().unwrap();
    assert!(jobs.reconcile().unwrap().is_empty());
    let watch = w.record(&id);
    assert_eq!((&watch.job_id, watch.relaunches), (&job_id, 0));
    assert_eq!(w.job(&id).status, JobStatus::Running);

    w.touch("go");
    w.wait_output(&id, "READY");
    assert_eq!(w.scheduler.tick().monitors_fired, [id]);
    jobs.kill(&job_id).unwrap();
}

/// The first start that failed ended the watch, though the shortage behind it soon passed.
#[test]
fn a_command_that_cannot_be_started_again_now_is_tried_again_later() {
    for paused in [false, true] {
        let w = world();
        let (home, away) = (w.root.join("work"), w.root.join("moved"));
        std::fs::create_dir(&home).unwrap();
        let when = json!({"wake_on": "exit", "expires_in_minutes": 1_440, "cwd": "work"});
        let Some(id) = w.monitor("sleep 600", when) else {
            return;
        };
        let lost = w.job(&id).job_id;
        if paused {
            w.tune(&id, "paused");
            w.tune(&id, "watching");
        } else {
            lose_job(&w, &id);
        }
        // Nothing can start in a folder that isn't there.
        std::fs::rename(&home, &away).unwrap();
        for _ in 0..3 {
            assert!(w.scheduler.tick().monitors_fired.is_empty());
        }
        let waiting = w.record(&id);
        assert_eq!((&waiting.job_id, waiting.failed_starts), (&lost, 1));
        assert_eq!(waiting.ended, None);
        let board = w.board();
        assert!(
            board.contains("its command couldn't be started, next try"),
            "{board}"
        );
        let listed = w.listed(json!({}));
        assert_eq!(
            listed["observation"]["next_start_ms"],
            json!(waiting.next_start_ms)
        );

        std::fs::rename(&away, &home).unwrap();
        w.clock.advance(START_AGAIN_MS);
        assert!(w.scheduler.tick().monitors_fired.is_empty());
        let again = w.record(&id);
        assert_ne!(again.job_id, lost);
        assert_eq!((again.failed_starts, again.next_start_ms), (0, None));
        assert!(!w.board().contains("couldn't be started"));
        assert_eq!(w.job(&id).status, JobStatus::Running);
        w.daemon.job_manager().unwrap().kill(&again.job_id).unwrap();
    }
}

/// The pause took the killed command's code for its answer and gave up on starting it again.
#[test]
fn a_pause_keeps_a_killed_command_that_waits_to_be_started_again() {
    let w = world();
    let (home, away) = (w.root.join("work"), w.root.join("moved"));
    std::fs::create_dir(&home).unwrap();
    let when = json!({"wake_on": "line", "match": "^RED", "max_wakes": 5, "cwd": "work"});
    let Some(id) = w.monitor("kill -KILL $$", when) else {
        return;
    };
    assert!(wait_for(|| w.job(&id).exit_code == Some(137)));
    let lost = w.job(&id).job_id;
    std::fs::rename(&home, &away).unwrap();
    assert!(w.scheduler.tick().monitors_fired.is_empty());
    assert_eq!(w.record(&id).failed_starts, 1);

    w.tune(&id, "paused");
    std::fs::rename(&away, &home).unwrap();
    w.tune(&id, "watching");
    w.clock.advance(START_AGAIN_MS);
    assert!(w.scheduler.tick().monitors_fired.is_empty());
    let again = w.record(&id);
    assert_ne!(again.job_id, lost);
    assert_eq!((again.ended, again.next_start_ms), (None, None));
}

#[test]
fn a_command_that_can_never_be_started_again_is_told_in_the_end() {
    let w = world();
    let work = w.root.join("work");
    std::fs::create_dir(&work).unwrap();
    let when = json!({"wake_on": "exit", "expires_in_minutes": 1_440, "cwd": "work"});
    let Some(id) = w.monitor("sleep 600", when) else {
        return;
    };
    lose_job(&w, &id);
    std::fs::remove_dir(&work).unwrap();
    for _ in 1..MAX_FAILED_STARTS {
        assert!(w.scheduler.tick().monitors_fired.is_empty());
        w.clock.advance(START_AGAIN_MS);
    }
    assert_eq!(w.scheduler.tick().monitors_fired, [id]);
    let told = w.model.all().pop().unwrap();
    assert!(told.contains("starting it again failed 60 times"), "{told}");
}

/// A shutdown signals every process, and the job's shell may still write its command's end down.
#[test]
fn a_job_the_machines_restart_ended_is_started_again_and_any_other_end_is_told() {
    let w = world();
    let ended = |command: &str, before_boot: bool| {
        let id = w.monitor(command, json!({"wake_on": "exit"}))?;
        assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
        let job_id = w.record(&id).job_id;
        if before_boot {
            let dir = w.root.join("state/jobs").join(job_id);
            ended_long_ago(&dir);
            if cfg!(unix) {
                std::fs::write(dir.join("boot"), "00000000-0000-0000-0000-000000000000").unwrap();
            }
        }
        Some(id)
    };
    let Some(shut_down) = ended("kill -TERM $$", true) else {
        return;
    };
    let finished = ended("exit 3", true).unwrap();
    let signalled = ended("kill -TERM $$", false).unwrap();
    assert_eq!(w.job(&shut_down).exit_code, Some(143));
    let first_job = w.record(&shut_down).job_id;

    let fired = w.scheduler.tick().monitors_fired;
    assert_eq!(fired.len(), 1);
    assert!([&finished, &signalled].contains(&&fired[0]));
    assert_eq!(w.model.all().len(), 1);
    w.heard_together(&[&finished, &signalled]);
    let monitor = w.record(&shut_down);
    assert_eq!(monitor.relaunches, 1);
    assert_ne!(monitor.job_id, first_job);
}

fn ended_long_ago(job_dir: &std::path::Path) {
    let exit = std::fs::File::options()
        .write(true)
        .open(job_dir.join("exit"))
        .unwrap();
    exit.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
}

#[cfg(unix)]
#[test]
fn a_clock_step_is_no_restart_and_a_job_with_no_boot_recorded_goes_by_the_times() {
    let w = world();
    let ended = |keep_boot: bool| {
        let id = w.monitor("kill -TERM $$", json!({"wake_on": "exit"}))?;
        assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
        let dir = w.root.join("state/jobs").join(w.record(&id).job_id);
        ended_long_ago(&dir);
        if !keep_boot {
            std::fs::remove_file(dir.join("boot")).unwrap();
        }
        Some(id)
    };
    let Some(stepped) = ended(true) else {
        return;
    };
    let older = ended(false).unwrap();
    assert_eq!(w.scheduler.tick().monitors_fired, [stepped]);
    assert_eq!(w.record(&older).relaunches, 1);
}

/// macOS killed the watch's command and left the job's shell, so the watch ended as if it had finished.
#[test]
fn a_standing_watch_whose_command_was_killed_is_started_again() {
    let w = world();
    let ended = |command: &str, when: Value| {
        let id = w.monitor(command, when)?;
        assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
        Some(id)
    };
    let line = |wakes: u32| json!({"wake_on": "line", "match": "^RED", "max_wakes": wakes});
    let Some(killed) = ended("kill -KILL $$", line(5)) else {
        return;
    };
    let finished = ended("exit 3", line(5)).unwrap();
    let waited_for = ended("kill -KILL $$", json!({"wake_on": "exit"})).unwrap();
    let last_wake = ended("echo RED; kill -KILL $$", line(1)).unwrap();
    assert_eq!(w.job(&killed).exit_code, Some(137));
    let first_job = w.record(&killed).job_id;

    let fired = w.scheduler.tick().monitors_fired;
    assert_eq!(w.record(&last_wake).relaunches, 0);
    assert_eq!(fired.len(), 1);
    assert!([&finished, &waited_for, &last_wake].contains(&&fired[0]));
    assert_eq!(w.model.all().len(), 1);
    w.heard_together(&[&finished, &waited_for, &last_wake]);
    let monitor = w.record(&killed);
    assert_eq!((monitor.relaunches, monitor.done), (1, false));
    assert_ne!(monitor.job_id, first_job);

    // Killed every time, it's told once the tries are used up.
    for _ in 1..MAX_RELAUNCHES {
        assert!(wait_for(|| w.job(&killed).status == JobStatus::Exited));
        assert!(w.scheduler.tick().monitors_fired.is_empty());
    }
    assert!(wait_for(|| w.job(&killed).status == JobStatus::Exited));
    assert_eq!(w.scheduler.tick().monitors_fired, vec![killed]);
    let told = w.model.all().pop().unwrap();
    assert!(told.contains("it exited with code 137"), "{told}");
}

/// Its process id means nothing on the machine the database was copied to.
#[test]
fn a_monitor_of_another_machine_is_left_to_it() {
    let w = world();
    let arc = w.arc();
    arc.set_machine("old-mac").unwrap();
    let Some(id) = w.monitor("sleep 20", json!({"wake_on": "exit"})) else {
        return;
    };
    let job = w.job(&id);
    assert_eq!(job.machine_id.as_deref(), Some("old-mac"));
    arc.set_machine("new-mac").unwrap();
    let jobs = w.daemon.job_manager().unwrap();
    let refused = jobs.kill(&job.job_id).unwrap_err().to_string();
    assert!(
        refused.contains("another of your machines (old-mac)"),
        "{refused}"
    );
    // As it looks where no such process runs.
    rusqlite::Connection::open(ouro_arc::bundle_db_path(&w.root))
        .unwrap()
        .execute("UPDATE jobs SET pid = 2000000000", [])
        .unwrap();

    assert!(jobs.reconcile().unwrap().is_empty());
    assert_eq!(w.job(&id).status, JobStatus::Running);
    assert!(w.scheduler.tick().monitors_fired.is_empty());
    let monitor = w.record(&id);
    assert_eq!((monitor.relaunches, monitor.done), (0, false));
    assert_eq!(monitor.job_id, job.job_id);
}

#[test]
fn a_monitor_whose_task_or_record_is_gone_is_retired_or_reported() {
    let w = world();
    let Some(id) = w.monitor("sleep 60", json!({"wake_on": "exit"})) else {
        return;
    };
    let arc = w.arc();
    let task = arc.get_record(KIND_SCHEDULED_TASKS, &id).unwrap().unwrap();
    arc.delete_record(KIND_SCHEDULED_TASKS, &id, task.generation)
        .unwrap();
    assert!(w.scheduler.tick().errors.is_empty());
    assert!(w.record(&id).done);
    assert!(wait_for(|| w.job(&id).status == JobStatus::Killed));

    arc.put_record(KIND_JOB_MONITORS, "broken", &json!({"job_id": 1}))
        .unwrap();
    let tick = w.scheduler.tick();
    assert!(
        tick.errors.iter().any(|e| e.contains("job watch `broken`")),
        "{tick:?}"
    );
}

#[test]
fn a_monitor_runs_as_long_and_wakes_as_often_as_asked() {
    let w = world();
    let Some(id) = w.monitor(
        "true",
        json!({"wake_on": "line", "match": "hit", "max_wakes": 5_000,
               "debounce_seconds": 7_200, "expires_in_minutes": 99_999}),
    ) else {
        return;
    };
    let kept = w.record(&id);
    assert_eq!((kept.max_wakes, kept.debounce_ms), (5_000, 7_200_000));
    let lasts = kept.expires_at_ms - w.daemon.clock().now_ms();
    assert!(lasts > 99_998 * 60_000, "{lasts}");
}

#[test]
fn shell_refuses_a_monitor_it_cannot_keep() {
    let w = world();
    for (input, says) in [
        (json!({"wake_on": "soon"}), "`wake_on` is `exit` or `line`"),
        (json!({"wake_on": "line"}), "needs `match`"),
        (json!({"wake_on": "line", "match": "("}), "not a regex"),
        (
            json!({"wake_on": "exit", "match": "x"}),
            "goes with `wake_on: line`",
        ),
        (
            json!({"wake_on": "exit", "target_sense": "teams"}),
            "go together",
        ),
        (
            json!({"wake_on": "exit", "max_wakes": -1}),
            "`max_wakes` must be",
        ),
        (
            json!({"wake_on": "exit", "expires_in_minutes": -1}),
            "`expires_in_minutes` must be",
        ),
    ] {
        let mut input = input;
        input["command"] = json!("true");
        let (body, is_error) = w.call("shell", input);
        assert!(
            is_error && body.to_string().contains(says),
            "{says}: {body}"
        );
    }
    assert!(w.arc().list(KIND_JOB_MONITORS).unwrap().is_empty());
}

/// Tools whose only `shell` must be approved, or with no `shell` at all.
struct NoShell {
    confirm: bool,
}

impl ouro_core::ToolExecutor for NoShell {
    fn descriptors(&self) -> Vec<ouro_core::ToolDescriptor> {
        if !self.confirm {
            return Vec::new();
        }
        vec![
            ouro_core::ToolDescriptor::new("shell", "needs approval", json!({"type": "object"}))
                .with_effect(ouro_core::Effect::Consequential, true),
        ]
    }

    fn execute(
        &self,
        _: &ouro_core::ToolCall,
        _: &ouro_core::ToolContext,
    ) -> ouro_core::ToolOutcome {
        panic!("an unattended call ran past the policy");
    }
}

#[test]
fn a_job_that_cannot_be_started_again_without_a_person_is_reported_crashed() {
    for confirm in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_tools(Box::new(NoShell { confirm }));
        let fresh = scan(&daemon, 0);
        assert_eq!(fresh, ouro_daemon::heart::monitors::Scan::default());

        let arc = daemon.arc_store().unwrap();
        let task = json!({
            "id": "m1", "title": "Monitor", "prompt": "p", "schedule": "when it exits",
            "next_run_ms": null, "last_run_ms": null, "enabled": true, "one_shot": true,
            "status": TASK_WATCHING, "trust": "friend",
        });
        arc.put_record(KIND_SCHEDULED_TASKS, "m1", &task).unwrap();
        let monitor = json!({
            "job_id": "job-gone", "command": "sleep 60", "cwd": ".", "wake_on": "exit",
            "expires_at_ms": u64::MAX, "max_wakes": 1,
        });
        arc.put_record(KIND_JOB_MONITORS, "m1", &monitor).unwrap();
        let now = daemon.clock().now_ms();
        assert_eq!(scan(&daemon, now).fired, vec!["m1".to_string()]);
        let kept: JobMonitor = serde_json::from_value(
            arc.get_record(KIND_JOB_MONITORS, "m1")
                .unwrap()
                .unwrap()
                .body,
        )
        .unwrap();
        assert_eq!(kept.wake.unwrap().reason, "crashed");
        assert_eq!(kept.relaunches, 0);
    }
}

#[test]
fn a_running_scheduler_wakes_the_agent_within_seconds_not_at_its_next_tick() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path());
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = Arc::new(Prompts::default());
    let mut req = TurnRequest::new(
        "cli",
        r#"/tool shell {"command":"sleep 1; echo done","wake_on":"exit","prompt":"Report it."}"#,
    );
    req.trust = Trust::Family;
    daemon.run_turn_arc(&req, Arc::new(SyntheticModel)).unwrap();
    let arc = daemon.arc_store().unwrap();
    let Some(id) = arc
        .list(KIND_JOB_MONITORS)
        .unwrap()
        .first()
        .map(|r| r.id.clone())
    else {
        return; // This host can't sandbox, so no job started.
    };
    let handle = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig {
            // Far longer than the wait below, so only the job's end can wake it.
            tick_interval: Duration::from_secs(600),
            run_on_start: false,
            ..SchedulerConfig::default()
        },
    )
    .spawn();
    assert!(wait_for(|| model
        .all()
        .iter()
        .any(|p| p.contains("Report it."))));
    handle.stop();
    assert!(arc.get_scheduled_task(&id).unwrap().unwrap().body.status == "completed");
}

#[test]
fn a_friend_can_point_a_monitor_at_a_chat_and_the_wake_is_told_to_deliver_there() {
    let w = world();
    let mut req = TurnRequest::new(
        "teams:conv-ari",
        r#"/tool shell {"command":"exit 0","wake_on":"exit","target_sense":"teams","target_conversation_id":"conv-ari"}"#,
    );
    req.trust = Trust::Friend;
    w.daemon
        .run_turn_arc(&req, Arc::new(SyntheticModel))
        .unwrap();
    let Some(rec) = w.arc().list(KIND_JOB_MONITORS).unwrap().into_iter().next() else {
        return;
    };
    let task = w.arc().get_scheduled_task(&rec.id).unwrap().unwrap().body;
    assert_eq!(task.trust.as_deref(), Some("friend"));
    assert_eq!(task.target_sense.as_deref(), Some("teams"));
    assert!(wait_for(|| w.job(&rec.id).status == JobStatus::Exited));
    w.clock.advance(1_000);
    assert_eq!(w.scheduler.tick().monitors_fired, vec![rec.id.clone()]);
    let prompt = w.model.all().pop().unwrap();
    assert!(
        prompt.contains("Delivery target: sense=`teams`, conversation_id=`conv-ari`"),
        "{prompt}"
    );
    assert!(prompt.contains("it exited with code 0"), "{prompt}");
}

#[test]
fn each_wake_of_a_monitor_with_a_chat_is_delivered_afresh_not_as_a_late_retry() {
    let w = world();
    let mut req = TurnRequest::new(
        "teams:conv-ari",
        r#"/tool shell {"command":"echo PING 1; while [ ! -f go ]; do sleep 0.1; done; echo PING 2; sleep 60","wake_on":"line","match":"^PING","max_wakes":2,"target_sense":"teams","target_conversation_id":"conv-ari"}"#,
    );
    req.trust = Trust::Friend;
    w.daemon
        .run_turn_arc(&req, Arc::new(SyntheticModel))
        .unwrap();
    let Some(rec) = w.arc().list(KIND_JOB_MONITORS).unwrap().into_iter().next() else {
        return;
    };
    let id = rec.id;
    w.wait_output(&id, "PING 1");
    // The synthetic model never sends, so the first wake runs its three delivery attempts.
    for _ in 0..3 {
        w.clock.advance(600_000);
        w.scheduler.tick();
    }
    let prompts = w.model.all();
    assert!(
        prompts.iter().any(|p| p.contains("attempt 3 of 3")),
        "{prompts:?}"
    );
    w.touch("go");
    w.wait_output(&id, "PING 2");
    w.clock.advance(1_000);
    assert_eq!(w.scheduler.tick().monitors_fired, vec![id.clone()]);
    let prompt = w.model.all().pop().unwrap();
    assert!(prompt.contains("PING 2"), "{prompt}");
    assert!(!prompt.contains("attempt"), "{prompt}");
}

#[test]
fn a_match_after_a_flood_of_output_is_found_even_once_the_job_has_exited() {
    let w = world();
    let Some(id) = w.monitor(
        "head -c 9000000 /dev/zero | tr '\\0' x; echo; echo FOUND it; exit 0",
        json!({"wake_on": "line", "match": "^FOUND"}),
    ) else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    let now = w.daemon.clock().now_ms();
    // The first scan reads only part of the log, so the job's end waits for the rest.
    assert!(scan(&w.daemon, now).fired.is_empty());
    assert!(w.record(&id).ended.is_some());
    assert_eq!(scan(&w.daemon, now).fired, vec![id.clone()]);
    let wake = w.record(&id).wake.unwrap();
    assert_eq!(
        (wake.reason.as_str(), wake.lines),
        ("matched", vec!["FOUND it".to_string()])
    );
}

#[test]
fn a_wake_cut_off_by_a_restart_runs_again_a_few_times() {
    let w = world();
    let Some(id) = w.monitor("exit 0", json!({"wake_on": "exit"})) else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    let now = w.daemon.clock().now_ms();
    assert_eq!(scan(&w.daemon, now).fired, vec![id.clone()]);
    let cut_off = |w: &World| {
        let rec = w.arc().get_scheduled_task(&id).unwrap().unwrap();
        let mut task = rec.body;
        task.status = "interrupted".into();
        w.arc()
            .cas_update(
                KIND_SCHEDULED_TASKS,
                &id,
                rec.generation,
                &serde_json::to_value(&task).unwrap(),
            )
            .unwrap();
    };
    for attempt in 1..=2 {
        cut_off(&w);
        assert!(scan(&w.daemon, now).fired.is_empty());
        let task = w.arc().get_scheduled_task(&id).unwrap().unwrap().body;
        assert_eq!(task.status, "active");
        assert_eq!(task.next_run_ms, Some(now + 60_000 * attempt));
        assert_eq!(
            w.record(&id).wake.unwrap().attempts,
            u32::try_from(attempt).unwrap()
        );
    }
    cut_off(&w);
    scan(&w.daemon, now);
    assert!(w.record(&id).done);
}

/// Gives up the run of `id` that is due, which three daemons in a row stopped in.
fn cut_off_wake(mut w: World, id: &str, due: u64) -> World {
    let session = format!("scheduled:{id}");
    let key = format!("{session}:{due}");
    let mut payload = serde_json::to_value(TurnRequest::new(&session, "wake")).unwrap();
    payload["inbound_key"] = json!(key);
    payload["owner"] = json!({"boot": "gone", "owner_pid": 999_999_999, "owner_start": 0});
    let arc = w.arc();
    let event = ouro_arc::InboundEvent {
        transport: "scheduler",
        idempotency_key: &key,
        payload: &payload,
    };
    arc.record_inbound(&event, due).unwrap();
    for _ in 0..3 {
        arc.recover_incomplete(9).unwrap();
        arc.begin_turn(&key, 9, due).unwrap();
    }
    w.clock
        .advance(due.saturating_sub(w.daemon.clock().now_ms()));
    // The next daemon, with one pass for each task that is due.
    w = restarted(w);
    w.daemon.interrupted_turns().unwrap();
    w.scheduler.tick();
    scan(&w.daemon, w.daemon.clock().now_ms());
    w
}

/// Three daemons in a row stopped in each run of the wake, so each is given up. The agent hears
/// what the watch found all the same, and a standing watch watches on.
#[test]
fn a_wake_restarts_always_cut_off_is_told_with_what_the_watch_found() {
    for wakes in [1, 2] {
        let mut w = world();
        let watch = json!({"wake_on": "line", "match": "^READY", "max_wakes": wakes,
                           "prompt": "Tell Sam it is ready."});
        let Some(id) = w.monitor("echo READY one; sleep 600", watch) else {
            return;
        };
        w.wait_output(&id, "READY one");
        let now = w.daemon.clock().now_ms();
        assert_eq!(scan(&w.daemon, now).fired, [id.as_str()]);
        let told = |w: &World| {
            let mut tasks = w.arc().list_scheduled_tasks().unwrap();
            tasks.retain(|t| t.id.starts_with("cut-off-"));
            tasks
        };
        let mut runs = 0;
        while let Some(due) = (w.arc().get_scheduled_task(&id).unwrap().unwrap().body)
            .next_run_ms
            .filter(|_| w.record(&id).wake.is_some())
        {
            runs += 1;
            assert!(runs < 10, "it is given up in the end");
            assert!(told(&w).is_empty());
            w = cut_off_wake(w, &id, due);
        }
        assert_eq!(runs, 3);
        let told = told(&w);
        let [one] = &told[..] else {
            panic!("{told:?}");
        };
        for says in [
            "READY one",
            "Tell Sam it is ready.",
            "already have done part",
            "what it had to do won't be tried again",
        ] {
            assert!(one.prompt.contains(says), "{says}: {}", one.prompt);
        }
        assert!(!one.prompt.contains("in this turn"), "{}", one.prompt);
        assert_eq!(one.created_by_session.as_deref(), Some("cli"));
        assert_eq!(w.record(&id).done, wakes == 1);
        w.clock.advance(1_000);
        w.scheduler.tick();
        let heard = w.model.all();
        assert!(heard.iter().any(|p| p.contains("READY one")), "{heard:?}");
        w.call("cancel_scheduled_task", json!({"id": id}));
        scan(&w.daemon, w.daemon.clock().now_ms());
    }
}

/// Runs each try of the wake of `id`, and the scan after it, until it is given up.
fn run_wake_out(w: &World, id: &str) {
    for _ in 0..10 {
        let task = w.arc().get_scheduled_task(id).unwrap().unwrap().body;
        let Some(due) = task.next_run_ms.filter(|_| w.record(id).wake.is_some()) else {
            return;
        };
        let now = w.daemon.clock().now_ms();
        w.clock.advance(due.saturating_sub(now));
        w.scheduler.tick();
        scan(&w.daemon, w.daemon.clock().now_ms());
    }
    panic!("it is given up in the end");
}

#[test]
fn a_wake_that_fails_every_try_is_told_with_what_the_watch_found() {
    for to_a_chat in [false, true] {
        let w = world();
        let mut watch = json!({"wake_on": "line", "match": "^READY", "max_wakes": 2,
                               "prompt": "Tell Sam it is ready."});
        if to_a_chat {
            watch["target_sense"] = json!("teams");
            watch["target_conversation_id"] = json!("conv-ari");
        }
        let Some(id) = w.monitor("echo READY one; sleep 600", watch) else {
            return;
        };
        w.wait_output(&id, "READY one");
        scan(&w.daemon, w.daemon.clock().now_ms());
        w.model.fails.store(true, Ordering::Relaxed);
        run_wake_out(&w, &id);
        let mut told = w.arc().list_scheduled_tasks().unwrap();
        told.retain(|t| t.id.starts_with("cut-off-"));
        let [one] = &told[..] else {
            panic!("{told:?}");
        };
        for says in ["READY one", "Tell Sam it is ready.", "not supported"] {
            assert!(one.prompt.contains(says), "{says}: {}", one.prompt);
        }
        assert!(!one.prompt.contains("was cut off"), "{}", one.prompt);
        assert_eq!(w.status(&id), ouro_arc::TASK_WATCHING, "it watches on");
        w.model.fails.store(false, Ordering::Relaxed);
        w.clock.advance(3_600_000);
        w.scheduler.tick();
        assert_eq!(w.status(&one.id), "completed");
        w.call("cancel_scheduled_task", json!({"id": id}));
        scan(&w.daemon, w.daemon.clock().now_ms());
    }
}

#[test]
fn a_wake_cut_off_and_refused_is_not_put_to_a_model_by_another_task() {
    // Which of its three runs is cut off.
    for cut_off in [0, 2] {
        let mut w = world();
        let watch = json!({"wake_on": "line", "match": "^READY"});
        let Some(id) = w.monitor("echo READY one; sleep 600", watch) else {
            return;
        };
        w.wait_output(&id, "READY one");
        scan(&w.daemon, w.daemon.clock().now_ms());
        w.model.refuses.store(true, Ordering::Relaxed);
        for run in 0..3 {
            let task = w.arc().get_scheduled_task(&id).unwrap().unwrap().body;
            let due = task.next_run_ms.unwrap();
            if run == cut_off {
                w = cut_off_wake(w, &id, due);
            } else {
                let now = w.daemon.clock().now_ms();
                w.clock.advance(due.saturating_sub(now));
                w.scheduler.tick();
                scan(&w.daemon, w.daemon.clock().now_ms());
            }
        }
        assert!(w.record(&id).done);
        let mut told = w.arc().list_scheduled_tasks().unwrap();
        told.retain(|t| t.id.starts_with("cut-off-"));
        assert_eq!(told.len(), 1, "{told:?}");
        for words in [&told[0].title, &told[0].prompt] {
            assert!(words.contains(&id) && !words.contains("READY"), "{words}");
        }
    }
}

#[test]
fn a_paused_daemon_scans_nothing_and_a_job_it_cannot_read_is_left_alone() {
    let w = world();
    let Some(id) = w.monitor("exit 0", json!({"wake_on": "exit"})) else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    let now = w.daemon.clock().now_ms();
    w.daemon.set_paused(true).unwrap();
    assert!(scan(&w.daemon, now).fired.is_empty());
    w.daemon.set_paused(false).unwrap();

    // A job record that can't be read right now is neither relaunched nor ended.
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&w.root)).unwrap();
    let job_id = w.record(&id).job_id;
    let pid: i64 = db
        .query_row("SELECT pid FROM jobs WHERE job_id = ?1", [&job_id], |r| {
            r.get(0)
        })
        .unwrap();
    let set = |pid: i64| {
        db.execute("UPDATE jobs SET pid = ?1 WHERE job_id = ?2", (pid, &job_id))
            .unwrap();
    };
    set(-1);
    assert_eq!(scan(&w.daemon, now), Default::default());
    assert!(w.record(&id).ended.is_none());
    set(pid);
    assert_eq!(scan(&w.daemon, now).fired, vec![id]);
}

/// A turn is for a decision: what spends one on each tick or event says so and points to the
/// script that doesn't, and `shell` says what keeps such a script cheap.
#[test]
fn tools_that_spend_a_turn_per_wake_point_to_a_shell_script() {
    let tools = world().daemon.tool_descriptors().unwrap();
    for (tool, param, says) in [
        ("schedule_task", "every_minutes", "`shell` wake_on: line"),
        ("schedule_task", "on_event", "`shell` wake_on: line"),
        ("schedule_task", "cron", "a model turn"),
        ("tune_habit", "cadence", "a model turn"),
        ("shell", "wake_on", "prints only what needs your decision"),
        ("shell", "wake_on", "starts it again from the top"),
    ] {
        let tool = tools.iter().find(|t| t.name == tool).unwrap();
        let text = tool.input_schema["properties"][param]["description"].as_str();
        assert!(text.unwrap().contains(says), "{param}: {text:?}");
    }
}

/// A model whose first answer starts a job that wakes on exit. Its second waits until a scan has
/// seen the job exit, and `then` says how the turn goes on from there.
struct StartsAJob {
    daemon: Arc<Daemon>,
    then: Then,
    steps: Mutex<Vec<String>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Then {
    /// Takes one more step, and answers.
    Reads,
    /// As `Reads`, with its job still running because it couldn't be stopped.
    ReadsWhileItRuns,
    /// Answers at once, so the wake never reaches the turn.
    Ends,
    /// Takes one more step, whose model call fails with the wake in it.
    Fails,
    /// Reads the wake, calls a tool, and fails on the step after.
    FailsLater,
}

impl ModelExecutor for StartsAJob {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut steps = self.steps.lock().unwrap();
        steps.push(req.messages.last().map(|m| m.text()).unwrap_or_default());
        let step = steps.len();
        let call = |name: &str, input: Value| {
            vec![
                ModelEvent::Block(ContentBlock::tool_use(format!("call-{step}"), name, input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        };
        if step == 2 {
            let arc = self.daemon.arc_store().unwrap();
            let now = self.daemon.clock().now_ms();
            assert!(wait_for(|| {
                let fired = scan(&self.daemon, now).fired;
                assert!(fired.is_empty(), "woke while its starter ran: {fired:?}");
                let monitors = arc.list(KIND_JOB_MONITORS).unwrap();
                monitors.iter().any(|m| !m.body["wake"].is_null())
            }));
        }
        if step == 3 && self.then == Then::ReadsWhileItRuns {
            let arc = self.daemon.arc_store().unwrap();
            let job = arc.list_jobs(None).unwrap().remove(0);
            arc.set_job_status(&job.job_id, job.generation, JobStatus::Running, None)
                .unwrap();
        }
        let events = match (step, self.then) {
            (1, _) => call(
                "shell",
                json!({"command": "echo the mac is up", "wake_on": "exit", "prompt": "Tell Ari."}),
            ),
            (2, Then::Reads | Then::ReadsWhileItRuns | Then::Fails) | (2 | 3, Then::FailsLater) => {
                call("list_scheduled_tasks", json!({}))
            }
            (3, Then::Fails) | (4, Then::FailsLater) => {
                return Err(ModelError::Invalid("cut off".into()));
            }
            _ => vec![
                ModelEvent::TextDelta("Done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Runs a turn with [`StartsAJob`] through `run`, then ticks: what the turn's steps were sent, the
/// prompt of the wake's own turn if one ran, and the monitor's id. `None` where no job can start.
fn job_that_exits_mid_turn(
    w: &World,
    then: Then,
    run: impl FnOnce(Arc<StartsAJob>),
) -> Option<(Vec<String>, Option<String>, String)> {
    if cfg!(windows) {
        return None;
    }
    let model = Arc::new(StartsAJob {
        daemon: Arc::clone(&w.daemon),
        then,
        steps: Mutex::default(),
    });
    run(Arc::clone(&model));
    let id = w.arc().list(KIND_JOB_MONITORS).unwrap()[0].id.clone();
    let before = w.model.all().len();
    let ran = w.scheduler.tick().tasks_ran;
    let prompt = w.model.all().get(before).cloned();
    assert_eq!(ran.is_empty(), prompt.is_none(), "{ran:?}");
    // Told once, whoever was told.
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    assert!(w.record(&id).done);
    assert_eq!(w.status(&id), "completed");
    let steps = model.steps.lock().unwrap().clone();
    Some((steps, prompt, id))
}

fn family_turn(w: &World, model: Arc<StartsAJob>) -> bool {
    let mut req = TurnRequest::new("cli:chat", "Check the Mac.");
    req.trust = Trust::Family;
    w.daemon.run_turn_arc(&req, model).is_ok()
}

#[test]
fn a_job_that_exits_while_its_turn_runs_is_told_to_that_turn_and_starts_no_other() {
    for then in [Then::Reads, Then::ReadsWhileItRuns, Then::FailsLater] {
        let w = world();
        let Some((steps, prompt, id)) = job_that_exits_mid_turn(&w, then, |model| {
            assert_eq!(family_turn(&w, model), then != Then::FailsLater);
        }) else {
            return;
        };
        assert_eq!(prompt, None);
        // As it is stored: asking about a job corrects its record.
        let job = w.arc().get_job(&w.record(&id).job_id).unwrap().unwrap();
        assert_ne!(job.status, JobStatus::Running);
        for part in [
            id.as_str(),
            "it exited with code 0",
            "the mac is up",
            "Tell Ari.",
        ] {
            assert!(steps[2].contains(part), "{part}: {}", steps[2]);
        }
    }
}

#[test]
fn a_job_whose_turn_ends_or_fails_before_it_is_dealt_with_wakes_and_names_the_session() {
    for then in [Then::Ends, Then::Fails] {
        let w = world();
        let Some((_, prompt, _)) = job_that_exits_mid_turn(&w, then, |model| {
            assert_eq!(family_turn(&w, model), then == Then::Ends);
        }) else {
            return;
        };
        let prompt = prompt.unwrap();
        for part in ["the mac is up", "It was started in session `cli:chat`."] {
            assert!(prompt.contains(part), "{part}: {prompt}");
        }
    }
}

#[test]
fn a_habit_and_a_sub_agent_hear_of_their_own_jobs_too() {
    let w = world();
    std::fs::create_dir_all(w.root.join("habits")).unwrap();
    std::fs::write(
        w.root.join("habits/look.md"),
        "---\ntitle: Look\ncadence: 1h\nstatus: active\n---\n\nLook at the Mac.\n",
    )
    .unwrap();
    let habit = job_that_exits_mid_turn(&w, Then::Reads, |model| {
        run_habit_now_on_daemon(&w.daemon, model, "look").unwrap();
    });
    let w = world();
    let child = job_that_exits_mid_turn(&w, Then::Reads, |model| {
        w.daemon
            .delegate_subagent(
                "cli:chat",
                "Look.",
                ouro_mind::LaneName::Outward,
                Trust::Family,
                model,
            )
            .unwrap();
    });
    for (steps, prompt, _) in [habit, child].into_iter().flatten() {
        assert_eq!(prompt, None);
        assert!(steps[2].contains("the mac is up"), "{}", steps[2]);
    }
}

fn finished_watch(daemon: &Daemon, id: &str, session: &str) {
    let arc = daemon.arc_store().unwrap();
    arc.put_record(
        KIND_SCHEDULED_TASKS,
        id,
        &json!({
            "id": id, "title": id, "prompt": format!("Handle {id}."),
            "schedule": "when it exits", "next_run_ms": null, "last_run_ms": null,
            "enabled": true, "one_shot": true, "status": TASK_WATCHING,
            "created_by_session": session, "created_at_ms": daemon.clock().now_ms(),
            "trust": "family",
        }),
    )
    .unwrap();
    arc.put_record(
        KIND_JOB_MONITORS,
        id,
        &json!({
            "job_id": format!("job-{id}"), "command": "echo finished", "cwd": ".",
            "wake_on": "exit", "expires_at_ms": u64::MAX, "max_wakes": 1, "wakes": 1,
            "wake": {
                "reason": "exited", "lines": [format!("news-{id}")], "exit_code": 0,
                "last": true, "at_ms": daemon.clock().now_ms()
            }
        }),
    )
    .unwrap();
}

#[derive(Default)]
struct Overlap {
    older_started: AtomicBool,
    newer_started: AtomicBool,
    let_older_finish: AtomicBool,
    older_finished: AtomicBool,
}

struct OverlappingReply {
    daemon: Arc<Daemon>,
    overlap: Arc<Overlap>,
    older: bool,
    steps: Mutex<usize>,
}

impl ModelExecutor for OverlappingReply {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut step = self.steps.lock().unwrap();
        *step += 1;
        let events = if self.older {
            self.overlap.older_started.store(true, Ordering::SeqCst);
            assert!(wait_for(|| self
                .overlap
                .let_older_finish
                .load(Ordering::SeqCst)));
            vec![
                ModelEvent::TextDelta("The earlier reply ended.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        } else if *step == 1 {
            finished_watch(&self.daemon, "newer", "cli:overlap");
            self.overlap.newer_started.store(true, Ordering::SeqCst);
            assert!(wait_for(|| self
                .overlap
                .older_finished
                .load(Ordering::SeqCst)));
            assert!(
                scan(&self.daemon, self.daemon.clock().now_ms())
                    .fired
                    .is_empty()
            );
            vec![
                ModelEvent::Block(ContentBlock::tool_use(
                    "keep-working",
                    "list_scheduled_tasks",
                    json!({}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            assert_eq!(*step, 2);
            let latest = req.messages.last().unwrap().text();
            assert!(latest.contains("news-newer"), "{latest}");
            vec![
                ModelEvent::TextDelta("The newer reply handled its job.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

#[test]
fn a_stuck_reply_ending_after_a_newer_reply_started_leaves_job_news_in_the_newer_reply() {
    let w = world();
    let overlap = Arc::new(Overlap::default());
    let model = |older| OverlappingReply {
        daemon: Arc::clone(&w.daemon),
        overlap: Arc::clone(&overlap),
        older,
        steps: Mutex::new(0),
    };
    let mut req = TurnRequest::new("cli:overlap", "Handle the command result.");
    req.trust = Trust::Family;
    std::thread::scope(|scope| {
        let older = scope.spawn(|| {
            let result = w
                .daemon
                .run_turn_unjournaled(&req, &model(true), CancelToken::new());
            overlap.older_finished.store(true, Ordering::SeqCst);
            result
        });
        assert!(wait_for(|| overlap.older_started.load(Ordering::SeqCst)));
        DaemonTurnRunner::new(
            Arc::clone(&w.daemon),
            Arc::new(SyntheticModel),
            ouro_mind::LaneName::Outward,
        )
        .abandon("cli:overlap");
        let newer = scope.spawn(|| {
            w.daemon
                .run_turn_unjournaled(&req, &model(false), CancelToken::new())
        });
        assert!(wait_for(|| overlap.newer_started.load(Ordering::SeqCst)));
        overlap.let_older_finish.store(true, Ordering::SeqCst);
        let _ = older.join().unwrap();
        let result = newer.join().unwrap().unwrap();
        assert!(
            result.text.contains("The newer reply handled its job."),
            "{result:?}"
        );
    });
    assert!(w.record("newer").done);
    assert!(w.scheduler.tick().tasks_ran.is_empty());
}

#[test]
fn an_abandoned_reply_still_in_a_model_call_does_not_hold_its_jobs_news() {
    let w = world();
    let overlap = Arc::new(Overlap::default());
    let cancel = CancelToken::new();
    let model = OverlappingReply {
        daemon: Arc::clone(&w.daemon),
        overlap: Arc::clone(&overlap),
        older: true,
        steps: Mutex::new(0),
    };
    let mut req = TurnRequest::new("cli:overlap", "Handle the command result.");
    req.trust = Trust::Family;
    std::thread::scope(|scope| {
        let older = scope.spawn(|| w.daemon.run_turn_unjournaled(&req, &model, cancel.clone()));
        assert!(wait_for(|| overlap.older_started.load(Ordering::SeqCst)));
        finished_watch(&w.daemon, "abandoned", "cli:overlap");
        cancel.abandon();
        DaemonTurnRunner::new(
            Arc::clone(&w.daemon),
            Arc::new(SyntheticModel),
            ouro_mind::LaneName::Outward,
        )
        .abandon("cli:overlap");
        assert_eq!(
            scan(&w.daemon, w.daemon.clock().now_ms()).fired,
            ["abandoned"]
        );
        let tick = w.scheduler.tick();
        overlap.let_older_finish.store(true, Ordering::SeqCst);
        assert!(tick.errors.is_empty(), "{tick:?}");
        assert_eq!(tick.tasks_ran, ["abandoned"]);
        let _ = older.join().unwrap();
    });
    assert_eq!(w.status("abandoned"), "completed");
    let settled = w.scheduler.tick();
    assert!(settled.errors.is_empty(), "{settled:?}");
    assert!(settled.tasks_ran.is_empty(), "{settled:?}");
    assert!(w.record("abandoned").done);
    assert!(
        w.model
            .all()
            .iter()
            .any(|prompt| prompt.contains("news-abandoned"))
    );
}

#[test]
fn an_unrelated_later_chat_turn_does_not_take_over_an_old_watch() {
    let w = world();
    finished_watch(&w.daemon, "old", "cli");
    w.call("list_scheduled_tasks", json!({}));
    assert!(!w.record("old").done);
    assert!(w.record("old").wake.is_some());
    assert_eq!(w.scheduler.tick().tasks_ran, ["old"]);
    assert!(w.scheduler.tick().tasks_ran.is_empty());
}

struct LongJobWatches {
    daemon: Arc<Daemon>,
    steps: Mutex<usize>,
    fails_before_answering: bool,
}

impl ModelExecutor for LongJobWatches {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut step = self.steps.lock().unwrap();
        *step += 1;
        let latest = req.messages.last().unwrap().text();
        match *step {
            1 => {
                for id in ["answered-one", "answered-two", "answered-three"] {
                    finished_watch(&self.daemon, id, "scheduled:long-job");
                }
                assert!(
                    scan(&self.daemon, self.daemon.clock().now_ms())
                        .fired
                        .is_empty()
                );
            }
            2 => {
                for id in ["answered-one", "answered-two", "answered-three"] {
                    assert!(latest.contains(&format!("news-{id}")), "{latest}");
                }
                if self.fails_before_answering {
                    return Err(ModelError::Invalid("context full before answering".into()));
                }
            }
            3 if self.fails_before_answering => {
                let history = req.messages.iter().map(|m| m.text()).collect::<String>();
                for id in ["answered-one", "answered-two", "answered-three"] {
                    assert!(history.contains(&format!("news-{id}")), "{history}");
                }
                return Ok(Box::new(
                    [
                        Ok(ModelEvent::TextDelta("Handled the saved news.".into())),
                        Ok(ModelEvent::Stop(StopReason::EndTurn)),
                    ]
                    .into_iter(),
                ));
            }
            4 => {
                for id in ["unread-one", "unread-two"] {
                    finished_watch(&self.daemon, id, "scheduled:long-job");
                }
                return Err(ModelError::Invalid("context full after more work".into()));
            }
            5 => {
                for id in ["unread-one", "unread-two"] {
                    assert!(latest.contains(&format!("news-{id}")), "{latest}");
                }
                assert!(!latest.contains("news-answered-"), "{latest}");
                return Ok(Box::new(
                    [
                        Ok(ModelEvent::TextDelta("Handled the remaining news.".into())),
                        Ok(ModelEvent::Stop(StopReason::EndTurn)),
                    ]
                    .into_iter(),
                ));
            }
            _ => {}
        }
        Ok(Box::new(
            [
                Ok(ModelEvent::Block(ContentBlock::tool_use(
                    format!("step-{step}"),
                    "list_scheduled_tasks",
                    json!({}),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
            .into_iter(),
        ))
    }
}

fn long_job_with_watches(w: &World, fails_before_answering: bool) -> BackgroundScheduler {
    w.arc()
        .put_record(
            KIND_SCHEDULED_TASKS,
            "long-job",
            &json!({
                "id": "long-job", "title": "Long job", "prompt": "Work while watching.",
                "schedule": "once", "next_run_ms": w.daemon.clock().now_ms(), "last_run_ms": null,
                "enabled": true, "one_shot": true, "status": "active", "trust": "family",
            }),
        )
        .unwrap();
    BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::new(LongJobWatches {
            daemon: Arc::clone(&w.daemon),
            steps: Mutex::new(0),
            fails_before_answering,
        }),
        SchedulerConfig {
            max_runs_per_tick: 1,
            ..SchedulerConfig::default()
        },
    )
}

fn stop_long_job_retry(w: &World) {
    let arc = w.arc();
    let rec = arc.get_scheduled_task("long-job").unwrap().unwrap();
    let mut task = rec.body;
    task.status = "failed".into();
    task.enabled = false;
    task.next_run_ms = None;
    arc.cas_update(
        KIND_SCHEDULED_TASKS,
        "long-job",
        rec.generation,
        &serde_json::to_value(task).unwrap(),
    )
    .unwrap();
}

#[test]
fn answered_watches_stay_settled_when_their_long_job_fails_and_retries() {
    let w = world();
    let scheduler = long_job_with_watches(&w, false);
    assert_eq!(scheduler.tick().tasks_ran, ["long-job"]);
    for id in ["answered-one", "answered-two", "answered-three"] {
        assert!(
            w.record(id).done,
            "{id} was answered before the later failure"
        );
        assert_eq!(w.status(id), "completed");
    }
    assert!(scheduler.tick().tasks_ran.is_empty());
    for id in ["unread-one", "unread-two"] {
        assert_eq!(w.status(id), TASK_WATCHING);
        assert!(w.record(id).wake.is_some());
    }
    w.clock.advance(60_000);
    assert_eq!(scheduler.tick().tasks_ran, ["long-job"]);
    assert_eq!(w.status("long-job"), "completed");
    assert!(scheduler.tick().tasks_ran.is_empty());
    for id in ["unread-one", "unread-two"] {
        assert!(w.record(id).done);
    }
    assert!(w.model.all().is_empty(), "no watch started another session");
}

#[test]
fn unanswered_watches_share_one_fallback_when_their_job_will_not_retry() {
    let w = world();
    let scheduler = long_job_with_watches(&w, false);
    assert_eq!(scheduler.tick().tasks_ran, ["long-job"]);
    stop_long_job_retry(&w);
    let tick = w.scheduler.tick();
    assert_eq!(tick.tasks_ran.len(), 1, "{tick:?}");
    let prompts = w.model.all();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    for id in ["unread-one", "unread-two"] {
        assert!(prompts[0].contains(&format!("news-{id}")), "{prompts:?}");
    }
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    for id in [
        "answered-one",
        "answered-two",
        "answered-three",
        "unread-one",
        "unread-two",
    ] {
        assert!(w.record(id).done, "{id}");
    }
}

#[test]
fn a_retry_still_hears_watches_delivered_before_the_failed_model_call() {
    let w = world();
    let scheduler = long_job_with_watches(&w, true);
    assert_eq!(scheduler.tick().tasks_ran, ["long-job"]);
    assert!(scheduler.tick().tasks_ran.is_empty());
    w.clock.advance(60_000);
    assert_eq!(scheduler.tick().tasks_ran, ["long-job"]);
    assert_eq!(w.status("long-job"), "completed");
    for id in ["answered-one", "answered-two", "answered-three"] {
        assert!(w.record(id).done, "{id}");
    }
    assert!(scheduler.tick().tasks_ran.is_empty());
    assert!(w.model.all().is_empty());
}

#[test]
fn watches_without_an_answer_survive_a_restart_and_go_together() {
    let w = world();
    let scheduler = long_job_with_watches(&w, true);
    assert_eq!(scheduler.tick().tasks_ran, ["long-job"]);
    stop_long_job_retry(&w);
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()).fired.len(), 1);
    let daemon = Arc::new(Daemon::open(&w.root).unwrap().with_clock(w.clock.clone()));
    let model = Arc::new(Prompts::default());
    let scheduler = BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
    let tick = scheduler.tick();
    assert_eq!(tick.tasks_ran.len(), 1, "{tick:?}");
    let prompts = model.all();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    for id in ["answered-one", "answered-two", "answered-three"] {
        assert!(prompts[0].contains(&format!("news-{id}")), "{prompts:?}");
    }
    assert!(scheduler.tick().tasks_ran.is_empty());
}

struct LateWatch(Arc<Daemon>, Mutex<usize>);

impl ModelExecutor for LateWatch {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut step = self.1.lock().unwrap();
        *step += 1;
        let latest = req.messages.last().unwrap().text();
        let events = if *step == 1 {
            for id in ["first", "second"] {
                assert!(latest.contains(&format!("news-{id}")), "{latest}");
            }
            finished_watch(&self.0, "late", "cli:long-job");
            assert!(scan(&self.0, self.0.clock().now_ms()).fired.is_empty());
            vec![
                ModelEvent::Block(ContentBlock::tool_use(
                    "keep-working",
                    "list_scheduled_tasks",
                    json!({}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            assert_eq!(*step, 2);
            assert!(latest.contains("news-late"), "{latest}");
            vec![
                ModelEvent::TextDelta("Handled all three.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

#[test]
fn concurrent_scans_queue_one_fallback_and_late_news_joins_its_running_turn() {
    let w = world();
    for id in ["first", "second"] {
        finished_watch(&w.daemon, id, "cli:long-job");
    }
    let queued = std::thread::scope(|s| {
        let scans: Vec<_> = (0..2)
            .map(|_| s.spawn(|| scan(&w.daemon, w.daemon.clock().now_ms())))
            .collect();
        scans
            .into_iter()
            .map(|s| s.join().unwrap().fired.len())
            .sum::<usize>()
    });
    assert_eq!(queued, 1);
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::new(LateWatch(Arc::clone(&w.daemon), Mutex::new(0))),
        SchedulerConfig::default(),
    );
    assert_eq!(scheduler.tick().tasks_ran.len(), 1);
    assert!(scheduler.tick().tasks_ran.is_empty());
    for id in ["first", "second", "late"] {
        assert!(w.record(id).done, "{id}");
    }
}

struct CancelsGroupedWatch(Arc<Daemon>);

impl ModelExecutor for CancelsGroupedWatch {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let arc = self.0.arc_store().unwrap();
        let companion = arc
            .list_scheduled_tasks()
            .unwrap()
            .into_iter()
            .find(|task| task.status == TASK_WATCHING)
            .unwrap();
        let latest = req.messages.last().unwrap().text();
        assert!(
            latest.contains(&format!("news-{}", companion.id)),
            "{latest}"
        );
        let before: JobMonitor = serde_json::from_value(
            arc.get_record(KIND_JOB_MONITORS, &companion.id)
                .unwrap()
                .unwrap()
                .body,
        )
        .unwrap();
        assert!(!before.done && before.wake.is_some(), "{before:?}");
        let mut cancel = TurnRequest::new(
            "cli:cancel",
            &format!(
                "/tool cancel_scheduled_task {}",
                json!({"id": companion.id})
            ),
        );
        cancel.trust = Trust::Family;
        self.0
            .run_turn_arc(&cancel, Arc::new(SyntheticModel))
            .unwrap();
        SyntheticModel.complete(req, &CancelToken::new())
    }
}

#[test]
fn cancelling_a_grouped_watch_does_not_repeat_news_its_fallback_turn_has_seen() {
    let w = world();
    for id in ["first", "second"] {
        finished_watch(&w.daemon, id, "cli:long-job");
    }
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::new(CancelsGroupedWatch(Arc::clone(&w.daemon))),
        SchedulerConfig::default(),
    );
    assert_eq!(scheduler.tick().tasks_ran.len(), 1);
    let cancelled: Vec<_> = ["first", "second"]
        .into_iter()
        .filter(|id| w.status(id) == "cancelled")
        .collect();
    assert_eq!(cancelled.len(), 1);
    let monitor = w.record(cancelled[0]);
    assert!(monitor.done && monitor.matched.is_empty(), "{monitor:?}");
    for id in ["first", "second"] {
        if id != cancelled[0] {
            assert_eq!(w.status(id), "completed");
        }
    }
    assert!(scheduler.tick().tasks_ran.is_empty());
}

/// Starts a job that prints a line and runs on, reads the line's wake, takes one more step, and
/// then fails.
struct FailsAfterALine(Arc<Daemon>, Mutex<Vec<String>>);

impl ModelExecutor for FailsAfterALine {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut steps = self.1.lock().unwrap();
        steps.push(req.messages.last().map(|m| m.text()).unwrap_or_default());
        let (name, input) = match steps.len() {
            1 => (
                "shell",
                json!({"command": "echo 'match one'; sleep 60", "wake_on": "line",
                       "match": "^match", "max_wakes": 5}),
            ),
            2 => {
                let arc = self.0.arc_store().unwrap();
                assert!(wait_for(|| {
                    scan(&self.0, self.0.clock().now_ms());
                    let monitors = arc.list(KIND_JOB_MONITORS).unwrap();
                    monitors.iter().any(|m| !m.body["wake"].is_null())
                }));
                ("list_scheduled_tasks", json!({}))
            }
            3 | 4 => ("list_scheduled_tasks", json!({"include_completed": true})),
            _ => return Err(ModelError::Invalid("cut off".into())),
        };
        let id = format!("call-{}", steps.len());
        Ok(Box::new(
            [
                Ok(ModelEvent::Block(ContentBlock::tool_use(id, name, input))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
            .into_iter(),
        ))
    }
}

#[test]
fn a_line_a_failed_turn_had_answered_stays_settled_while_its_monitor_watches_on() {
    if cfg!(windows) {
        return;
    }
    let w = world();
    let model = Arc::new(FailsAfterALine(Arc::clone(&w.daemon), Mutex::default()));
    let mut req = TurnRequest::new("cli:chat", "Watch it.");
    req.trust = Trust::Family;
    assert!(
        w.daemon
            .run_turn_arc(&req, Arc::clone(&model) as _)
            .is_err()
    );
    assert!(model.1.lock().unwrap()[2].contains("match one"));
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    assert!(w.model.all().is_empty());
    let id = w.arc().list(KIND_JOB_MONITORS).unwrap()[0].id.clone();
    assert!(w.record(&id).wake.is_none());
    assert_eq!(w.status(&id), TASK_WATCHING);
    let _ = w.daemon.job_manager().unwrap().kill(&w.record(&id).job_id);
}

/// The model of a wake turn that calls `tune_watch` once. `at` is told each step's number and what
/// that step was sent: the wake first, then the tool's answer.
struct TunesItsWatch<F> {
    input: Value,
    at: F,
    steps: Mutex<usize>,
}

impl<F: Fn(usize, &str) + Send + Sync> ModelExecutor for TunesItsWatch<F> {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut step = self.steps.lock().unwrap();
        *step += 1;
        let last = req.messages.last().unwrap();
        let answer = last.content.iter().find_map(|b| match b {
            ContentBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        });
        (self.at)(*step, &answer.unwrap_or_else(|| last.text()));
        let events = if *step == 1 {
            vec![
                ModelEvent::Block(ContentBlock::tool_use(
                    "tune".to_string(),
                    "tune_watch",
                    self.input.clone(),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![
                ModelEvent::TextDelta("Done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Runs the wake turn watch `id` owes, in which the agent calls `tune_watch` with `status`.
fn tune_in_its_own_wake(
    w: &Arc<World>,
    id: &str,
    status: &str,
    at: impl Fn(&World, usize, &str) + Send + Sync + 'static,
) {
    let world = Arc::clone(w);
    let model = Arc::new(TunesItsWatch {
        input: json!({"id": id, "status": status}),
        at: move |step, sent: &str| at(&world, step, sent),
        steps: Mutex::new(0),
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    let tick = scheduler.tick();
    assert_eq!(tick.tasks_ran, [id], "{tick:?}");
    assert_eq!(*model.steps.lock().unwrap(), 2);
}

const FIXED_SCRIPT: &str =
    "echo fixed >> starts; echo READY one; echo READY three; echo end; sleep 60";

/// A watch that runs a script from a file, which has printed the line that wakes the agent. Once
/// there is a file `more` the script prints another line, and then does `then`.
fn watch_of_a_script(w: &World, then: &str) -> Option<String> {
    let script = format!(
        "echo old >> starts; echo READY one; while [ ! -f more ]; do sleep 0.1; done; \
         echo READY two; {then}"
    );
    std::fs::write(w.root.join("watch.sh"), script).unwrap();
    let id = w.monitor(
        "sh watch.sh",
        json!({"wake_on": "line", "match": "^READY", "max_wakes": 5,
               "expires_in_minutes": 90, "prompt": "Check site/build"}),
    )?;
    w.wait_output(&id, "READY one");
    Some(id)
}

impl World {
    fn fix_the_script(&self) {
        std::fs::write(self.root.join("watch.sh"), FIXED_SCRIPT).unwrap();
    }

    fn starts(&self) -> String {
        std::fs::read_to_string(self.root.join("starts")).unwrap()
    }

    /// Looks at the watches as a running scheduler does each second, also during a turn.
    fn scan_mid_turn(&self) {
        for _ in 0..3 {
            let seen = scan(&self.daemon, self.daemon.clock().now_ms());
            assert_eq!(seen, Default::default());
        }
    }

    /// Runs the wake `id` owes next: the new lines it brings, and those that may be old news.
    fn next_wake(&self, id: &str) -> (Vec<String>, Vec<String>) {
        self.clock.advance(1_000);
        assert_eq!(self.scheduler.tick().tasks_ran, [id]);
        let wake = self.record(id).wake.unwrap();
        (wake.lines, wake.repeats)
    }
}

fn lines(said: &[&str]) -> Vec<String> {
    said.iter().map(|line| line.to_string()).collect()
}

/// #5127: it was told to wait for a later turn, so agents set a new watch and cancelled this one.
#[test]
fn a_wake_turn_starts_its_own_watch_again_from_the_script_it_just_fixed() {
    for unread in [false, true] {
        let w = Arc::new(world());
        let Some(id) = watch_of_a_script(&w, "sleep 60") else {
            return;
        };
        let kept = |w: &World| {
            let (watch, task) = (w.record(&id), w.arc().get_scheduled_task(&id).unwrap());
            (
                watch.command,
                watch.expires_at_ms,
                watch.max_wakes,
                task.unwrap().body.prompt,
            )
        };
        let before = kept(&w);
        let old_job = w.job(&id).job_id;
        let watch = id.clone();
        tune_in_its_own_wake(&w, &id, "restart", move |w, step, sent| {
            if step == 1 {
                assert!(sent.contains("READY one"), "{sent}");
                w.fix_the_script();
                if unread {
                    w.touch("more");
                    w.wait_output(&watch, "READY two");
                }
                return;
            }
            let reply: Value = serde_json::from_str(sent).unwrap_or_else(|_| panic!("{sent}"));
            assert_eq!(reply["status"], "watching", "{reply}");
            let note = reply["note"].as_str().unwrap();
            assert!(note.contains("starts again by itself"), "{note}");
            assert!(note.contains("after any wake turn running now"), "{note}");
            let jobs = w.daemon.job_manager().unwrap();
            assert_eq!(jobs.status(&old_job).unwrap().status, JobStatus::Killed);
            w.scan_mid_turn();
            if unread {
                assert_eq!(w.starts(), "old\n");
            } else {
                // It needn't wait for the turn to end.
                w.wait_output(&watch, "end");
                w.scan_mid_turn();
            }
        });
        if unread {
            assert_eq!(w.next_wake(&id), (lines(&["READY two"]), vec![]));
            assert!(w.scheduler.tick().tasks_ran.is_empty());
            w.wait_output(&id, "end");
        }
        let news = (lines(&["READY three"]), lines(&["READY one"]));
        assert_eq!(w.next_wake(&id), news);
        assert!(w.scheduler.tick().tasks_ran.is_empty());
        let wakes = if unread { 3 } else { 2 };
        assert_eq!(w.record(&id).wakes, wakes);
        assert_eq!(w.starts(), "old\nfixed\n");
        assert_eq!(kept(&w), before);
        w.call("cancel_scheduled_task", json!({"id": id}));
    }
}

/// A script that got something wrong has often ended before the agent has fixed it.
#[test]
fn a_wake_turn_starts_its_watch_again_though_the_script_has_ended_since() {
    let w = Arc::new(world());
    let Some(id) = watch_of_a_script(&w, "exit 1") else {
        return;
    };
    let watch = id.clone();
    tune_in_its_own_wake(&w, &id, "restart", move |w, step, sent| {
        if step == 1 {
            w.fix_the_script();
            w.touch("more");
            assert!(wait_for(|| w.job(&watch).status == JobStatus::Exited));
            w.scan_mid_turn();
            assert_eq!(w.record(&watch).ended.unwrap().reason, "exited");
        } else {
            assert!(sent.contains("starts again by itself"), "{sent}");
            w.scan_mid_turn();
        }
    });
    assert_eq!(w.next_wake(&id), (lines(&["READY two"]), vec![]));
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    w.wait_output(&id, "end");
    assert_eq!(w.next_wake(&id).0, ["READY three"]);
    assert_eq!(w.starts(), "old\nfixed\n");
    w.call("cancel_scheduled_task", json!({"id": id}));
}

#[cfg(unix)]
#[test]
fn a_watch_told_to_start_again_does_so_when_the_daemon_stops_before_its_turn_ends() {
    use std::os::unix::process::CommandExt;

    const CHILD: &str = "stop-in-the-wake-turn-of-a-test-watch";
    if std::env::args_os().next().unwrap() == CHILD {
        let here = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir_in(&here).unwrap();
        let w = Arc::new(open_world(dir, make_bundle(&here)));
        let id = watch_of_a_script(&w, "sleep 60").unwrap();
        let watch = id.clone();
        tune_in_its_own_wake(&w, &id, "restart", move |w, step, sent| {
            if step == 1 {
                w.fix_the_script();
                w.touch("more");
                w.wait_output(&watch, "READY two");
                return;
            }
            // Gone before any scan, and before the turn is over.
            let accepted = sent.contains("starts again by itself");
            eprintln!("{sent}");
            std::process::exit(if accepted { 7 } else { 1 });
        });
        unreachable!("the turn went on after its daemon stopped");
    }
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg0(CHILD)
        .args(["--exact", std::thread::current().name().unwrap()])
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(7));
    let root = dir.path().join("watcher.ouro");
    let w = open_world(dir, root);
    w.clock.advance(60_000);
    let id = w.arc().list(KIND_JOB_MONITORS).unwrap().remove(0).id;
    assert_eq!(w.starts(), "old\n");
    // As a daemon does when it starts. The scheduler itself takes up the turn that was cut off.
    assert!(w.daemon.interrupted_turns().unwrap().is_empty());
    let mut told: Vec<Vec<String>> = Vec::new();
    assert!(wait_for(|| {
        w.clock.advance(1_000);
        if !w.scheduler.tick().tasks_ran.is_empty() {
            told.push(w.record(&id).wake.unwrap().lines);
        }
        told.last().is_some_and(|t| t == &["READY three"])
    }));
    // The wake that was cut off is finished first, and is no new one.
    let news = [["READY one"], ["READY two"], ["READY three"]];
    assert_eq!(told, news);
    assert_eq!(w.record(&id).wakes, 3);
    assert_eq!(w.starts(), "old\nfixed\n");
    w.call("cancel_scheduled_task", json!({"id": id}));
}

#[test]
fn pausing_a_watch_from_its_own_wake_turn_says_how_to_load_a_changed_script() {
    let w = Arc::new(world());
    let Some(id) = watch_of_a_script(&w, "sleep 60") else {
        return;
    };
    let watch = id.clone();
    tune_in_its_own_wake(&w, &id, "paused", move |w, step, sent| {
        if step == 2 {
            assert!(sent.contains("use status `restart` now"), "{sent}");
            assert_eq!(w.job(&watch).status, JobStatus::Running);
        }
    });
    w.call("cancel_scheduled_task", json!({"id": id}));
}

/// The daemon can stop between saving the request and stopping the old copy.
#[test]
fn a_restart_that_was_only_saved_still_stops_the_old_copy_and_starts_the_new_one() {
    let w = world();
    let Some(id) = watch_of_a_script(&w, "sleep 60") else {
        return;
    };
    assert_eq!(w.next_wake(&id).0, ["READY one"]);
    let old_job = w.job(&id).job_id;
    w.fix_the_script();
    let saved = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    let mut body = saved.body;
    body["resume_job"] = json!(true);
    body["start_again"] = json!(true);
    w.arc()
        .cas_update(KIND_JOB_MONITORS, &id, saved.generation, &body)
        .unwrap();
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    let jobs = w.daemon.job_manager().unwrap();
    assert_eq!(jobs.status(&old_job).unwrap().status, JobStatus::Killed);
    w.wait_output(&id, "end");
    assert_eq!(w.next_wake(&id).0, ["READY three"]);
    // Asked for once, done once.
    w.scheduler.tick();
    assert_eq!(w.starts(), "old\nfixed\n");
    w.call("cancel_scheduled_task", json!({"id": id}));
}

#[test]
fn a_paused_watch_can_be_started_again_in_one_call() {
    let w = world();
    let Some(id) = watch_of_a_script(&w, "sleep 60") else {
        return;
    };
    assert_eq!(w.next_wake(&id).0, ["READY one"]);
    w.tune(&id, "paused");
    w.fix_the_script();
    let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
    assert!(!failed && reply["status"] == "watching", "{reply}");
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    w.wait_output(&id, "end");
    assert_eq!(w.next_wake(&id).0, ["READY three"]);
    assert_eq!(w.starts(), "old\nfixed\n");
    w.call("cancel_scheduled_task", json!({"id": id}));
}

/// The old command's end was taken for the watch's, so the restart it was told of never came.
#[test]
fn a_restart_outlasts_a_pause_and_a_start_that_failed() {
    for paused in [false, true] {
        let w = world();
        let (home, away) = (w.root.join("work"), w.root.join("moved"));
        std::fs::create_dir(&home).unwrap();
        let when = json!({"wake_on": "line", "match": "^READY", "max_wakes": 5, "cwd": "work"});
        let Some(id) = w.monitor("[ -e fixed ] || exit 1; sleep 60", when) else {
            return;
        };
        assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
        let old = w.job(&id).job_id;
        std::fs::write(home.join("fixed"), "").unwrap();
        let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
        assert!(!failed, "{reply}");
        if paused {
            w.tune(&id, "paused");
            w.tune(&id, "watching");
        }

        std::fs::rename(&home, &away).unwrap();
        for _ in 0..3 {
            assert!(w.scheduler.tick().monitors_fired.is_empty());
        }
        let waiting = w.record(&id);
        assert_eq!((waiting.failed_starts, waiting.ended), (1, None));

        std::fs::rename(&away, &home).unwrap();
        w.clock.advance(START_AGAIN_MS);
        assert!(w.scheduler.tick().monitors_fired.is_empty());
        let again = w.record(&id);
        assert_ne!(again.job_id, old);
        assert!(!again.start_again, "it starts once");
        assert_eq!(w.job(&id).status, JobStatus::Running);
        w.call("cancel_scheduled_task", json!({"id": id}));
    }
}

/// Each refusal says what to do, and leaves the watch as it was.
#[test]
fn a_watch_with_nothing_to_start_again_says_why() {
    let w = Arc::new(world());
    let refused = |id: &str, why: &str| {
        let before = w.record(id);
        let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
        assert!(failed && reply.to_string().contains(why), "{reply}");
        assert_eq!(w.record(id), before);
    };
    let event = json!({"title": "Build", "prompt": "Check site/build", "on_event": "^build"});
    let (reply, failed) = w.call("schedule_task", event);
    assert!(!failed, "{reply}");
    refused(reply["watch_id"].as_str().unwrap(), "runs no command");

    let once = json!({"wake_on": "line", "match": "^READY"});
    let Some(last) = w.monitor("echo READY; sleep 60", once) else {
        return;
    };
    w.wait_output(&last, "READY");
    tune_in_its_own_wake(&w, &last, "restart", |_, step, sent| {
        assert!(
            step == 1 || sent.contains("this wake is its last"),
            "{sent}"
        );
    });

    let ended = w.monitor("exit 4", json!({"wake_on": "exit"})).unwrap();
    assert!(wait_for(|| w.job(&ended).status == JobStatus::Exited));
    refused(&ended, "the command has ended");

    let short = json!({"wake_on": "exit", "expires_in_minutes": 1});
    let expired = w.monitor("sleep 60", short).unwrap();
    w.clock.advance(60_000);
    refused(&expired, "it has expired");
    w.call("cancel_scheduled_task", json!({"id": expired}));
}

/// A crashed script is a likely reason to fix one.
#[test]
fn a_wake_turn_restarts_a_script_that_had_ended_while_wakes_were_left() {
    let w = Arc::new(world());
    w.touch("more");
    let Some(id) = watch_of_a_script(&w, "exit 1") else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    tune_in_its_own_wake(&w, &id, "restart", |w, step, sent| {
        if step == 1 {
            assert!(sent.contains("1 of 5 wakes used"), "{sent}");
            assert!(sent.contains("status `restart`"), "{sent}");
            w.fix_the_script();
        } else {
            assert!(sent.contains("starts again by itself"), "{sent}");
        }
    });
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    w.wait_output(&id, "end");
    let news = (lines(&["READY three"]), lines(&["READY one"]));
    assert_eq!(w.next_wake(&id), news);
    assert_eq!((w.record(&id).wakes, w.record(&id).done), (2, false));
    assert_eq!(w.starts(), "old\nfixed\n");
    w.call("cancel_scheduled_task", json!({"id": id}));
}

/// A line that the script printed just before its time ran out.
#[test]
fn a_wake_that_comes_as_the_watch_runs_out_of_time_offers_no_restart() {
    let w = world();
    let input = json!({"wake_on": "line", "match": "^READY", "max_wakes": 5,
                       "expires_in_minutes": 1});
    let Some(id) = w.monitor("echo READY", input) else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    w.clock.advance(60_000);
    tune_in_its_own_wake(&Arc::new(w), &id, "restart", |_, step, sent| {
        if step == 1 {
            assert!(sent.contains("a line matched"), "{sent}");
            assert!(!sent.contains("status `restart`"), "{sent}");
        } else {
            assert!(sent.contains("it has expired"), "{sent}");
        }
    });
}

/// #6185: a turn that had taken a step since the wake was told that the watch had ended.
#[test]
fn a_watch_that_is_over_starts_again_while_it_has_wakes_and_time_left() {
    let w = world();
    w.touch("more");
    let Some(id) = watch_of_a_script(&w, "exit 1") else {
        return;
    };
    assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
    assert_eq!(w.next_wake(&id).0, ["READY one", "READY two"]);
    w.scheduler.tick();
    let (over, old_job) = (w.record(&id), w.job(&id).job_id);
    assert!(over.done);
    w.fix_the_script();
    let restart = json!({"id": id, "status": "restart"});
    // It isn't another chat's to open again.
    let (reply, failed) = w.call_in("other", Trust::Family, "tune_watch", restart.clone());
    assert!(failed && reply.to_string().contains("has ended"), "{reply}");
    // Nor a task's that the same chat set, which hears nothing of the watch.
    let task = json!({"title": "Later", "prompt": "Look.", "in_minutes": 1});
    let (made, failed) = w.call("schedule_task", task);
    assert!(!failed, "{made}");
    w.clock.advance(60_000);
    let model = Arc::new(TunesItsWatch {
        input: restart.clone(),
        at: |step: usize, sent: &str| assert!(step == 1 || sent.contains("has ended"), "{sent}"),
        steps: Mutex::new(0),
    });
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    assert_eq!(scheduler.tick().tasks_ran.len(), 1);
    assert_eq!(*model.steps.lock().unwrap(), 2);
    assert_eq!(w.record(&id), over);
    let (reply, failed) = w.call("tune_watch", restart);
    assert!(!failed && reply["status"] == "watching", "{reply}");
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    w.wait_output(&id, "end");
    let news = (lines(&["READY three"]), lines(&["READY one"]));
    assert_eq!(w.next_wake(&id), news);
    let again = w.record(&id);
    assert_eq!((again.wakes, again.max_wakes, again.done), (2, 5, false));
    assert_eq!(again.expires_at_ms, over.expires_at_ms);
    assert_ne!(again.job_id, old_job);
    assert_eq!(w.starts(), "old\nfixed\n");

    // Cancelled, it is over for good.
    w.call("cancel_scheduled_task", json!({"id": id}));
    w.scheduler.tick();
    let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
    assert!(failed && reply.to_string().contains("has ended"), "{reply}");
}

/// One watch's turn is told of the others its session set. Each is settled once answered.
#[test]
fn a_wake_turn_restarts_another_watch_it_was_told_of_a_step_ago() {
    struct RestartsTheOther(Mutex<Vec<String>>);
    impl ModelExecutor for RestartsTheOther {
        fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            let mut steps = self.0.lock().unwrap();
            let blocks = req.messages.iter().flat_map(|m| &m.content);
            let told: String = blocks
                .filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
                    _ => None,
                })
                .collect();
            steps.push(told.clone());
            let other = told.split("woke you (watch `").nth(1);
            let other = other.and_then(|t| t.split('`').next()).unwrap_or("none");
            let (name, input) = match steps.len() {
                1 => ("list_scheduled_tasks", json!({})),
                2 => ("tune_watch", json!({"id": other, "status": "restart"})),
                _ => {
                    let events = [
                        ModelEvent::TextDelta("Done.".into()),
                        ModelEvent::Stop(StopReason::EndTurn),
                    ];
                    return Ok(Box::new(events.into_iter().map(Ok)));
                }
            };
            let events = [
                ModelEvent::Block(ContentBlock::tool_use(name.to_string(), name, input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ];
            Ok(Box::new(events.into_iter().map(Ok)))
        }
    }

    let w = world();
    let input = json!({"wake_on": "line", "match": "^READY", "max_wakes": 5});
    let ids: Vec<String> = ["exit 1", "exit 2"]
        .iter()
        .filter_map(|command| w.monitor(command, input.clone()))
        .collect();
    let [one, two] = ids.as_slice() else {
        return;
    };
    for id in [one, two] {
        assert!(wait_for(|| w.job(id).status == JobStatus::Exited));
    }
    w.clock.advance(1_000);
    let model = Arc::new(RestartsTheOther(Mutex::default()));
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    assert_eq!(scheduler.tick().tasks_ran.len(), 1);
    let steps = model.0.lock().unwrap();
    assert!(
        steps.last().unwrap().contains("starts again by itself"),
        "{steps:#?}"
    );
}

#[test]
fn a_watch_that_could_not_move_from_another_machine_is_not_started_here() {
    let w = world();
    let Some(id) = watch_of_a_script(&w, "sleep 60") else {
        return;
    };
    assert_eq!(w.next_wake(&id).0, ["READY one"]);
    let saved = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    let mut body = saved.body;
    body["copy_reason"] = json!("its computer stopped answering");
    w.arc()
        .cas_update(KIND_JOB_MONITORS, &id, saved.generation, &body)
        .unwrap();
    let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
    assert!(
        failed && reply.to_string().contains("can't run here"),
        "{reply}"
    );
    w.call("cancel_scheduled_task", json!({"id": id}));
}

#[test]
fn a_watch_that_is_over_and_out_of_wakes_or_time_stays_so() {
    let w = world();
    let ended = |input: Value| {
        let id = w.monitor("exit 4", input)?;
        assert!(wait_for(|| w.job(&id).status == JobStatus::Exited));
        w.clock.advance(1_000);
        assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
        w.scheduler.tick();
        assert!(w.record(&id).done);
        Some(id)
    };
    let refused = |id: &str, why: &str| {
        let before = w.record(id);
        let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
        assert!(failed && reply.to_string().contains(why), "{reply}");
        assert_eq!(w.record(id), before);
    };
    let Some(used) = ended(json!({"wake_on": "exit"})) else {
        return;
    };
    refused(&used, "all its wakes used");
    let more = json!({"id": used, "max_wakes": 3, "status": "restart"});
    let (reply, failed) = w.call("tune_watch", more);
    assert!(!failed && reply["max_wakes"] == 3, "{reply}");
    w.call("cancel_scheduled_task", json!({"id": used}));

    let late = ended(json!({"wake_on": "exit", "max_wakes": 3, "expires_in_minutes": 1})).unwrap();
    w.clock.advance(60_000);
    refused(&late, "it has expired");
}

/// Starts the job as `shell` does, and then does `race` before the watch can note the new job.
struct RacedShell {
    shell: ouro_hands::ShellTools,
    race: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl ouro_core::ToolExecutor for RacedShell {
    fn descriptors(&self) -> Vec<ouro_core::ToolDescriptor> {
        self.shell.descriptors()
    }

    fn execute(
        &self,
        call: &ouro_core::ToolCall,
        ctx: &ouro_core::ToolContext,
    ) -> ouro_core::ToolOutcome {
        let started = self.shell.execute(call, ctx);
        if let Some(race) = self.race.lock().unwrap().take() {
            race();
        }
        started
    }
}

/// The new copy was stopped unread and a second one started. A script that notes in a file what
/// it has said then never said it to anyone.
#[test]
fn a_turn_that_ends_while_its_watch_starts_again_costs_no_line() {
    for ending in ["completed", "cancelled"] {
        let w = world();
        let Some(id) = watch_of_a_script(&w, "sleep 60") else {
            return;
        };
        let now = w.daemon.clock().now_ms();
        assert_eq!(scan(&w.daemon, now).fired, [id.as_str()]);
        let claim = w.arc().claim_due_scheduled_task(now, "turn", false, &[]);
        assert!(claim.unwrap().is_some());
        let script = "echo fixed >> starts; if [ ! -f said ]; then echo READY three; touch said; \
                      fi; sleep 60";
        std::fs::write(w.root.join("watch.sh"), script).unwrap();
        let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
        assert!(!failed, "{reply}");

        let (arc, said, watch) = (w.arc(), w.root.join("said"), id.clone());
        let race = move || {
            assert!(wait_for(|| said.exists()));
            if ending == "completed" {
                arc.complete_scheduled_task(&watch, "turn", ending).unwrap();
            } else {
                arc.cancel_scheduled_task(&watch).unwrap();
            }
        };
        let shell = ouro_hands::ShellTools::new(
            w.root.as_path(),
            ouro_sandbox::SandboxSpec::locked_down("test"),
            Arc::new(ouro_sandbox::Sandbox::detect()),
            w.daemon.job_manager().unwrap(),
        );
        let daemon = Daemon::open(&w.root)
            .unwrap()
            .with_clock(w.clock.clone())
            .with_tools(Box::new(RacedShell {
                shell,
                race: Mutex::new(Some(Box::new(race))),
            }));
        let seen = scan(&daemon, w.daemon.clock().now_ms());
        if ending == "completed" {
            assert_eq!(seen, Default::default());
            assert_eq!(w.next_wake(&id), (lines(&["READY three"]), vec![]));
            w.call("cancel_scheduled_task", json!({"id": id}));
        }
        w.scheduler.tick();
        assert!(w.record(&id).done);
        assert_eq!(w.starts(), "old\nfixed\n");
        let jobs = w.arc().list_jobs(None).unwrap();
        assert!(jobs.iter().all(|j| j.status == JobStatus::Killed));
    }
}

#[test]
fn restarting_a_watch_of_a_paused_agent_says_it_starts_once_unpaused() {
    let w = world();
    let Some(id) = watch_of_a_script(&w, "sleep 60") else {
        return;
    };
    assert_eq!(w.next_wake(&id).0, ["READY one"]);
    w.fix_the_script();
    w.daemon.set_paused(true).unwrap();
    let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
    assert!(!failed, "{reply}");
    let note = reply["note"].as_str().unwrap();
    assert!(note.contains("once you are unpaused"), "{note}");
    assert!(!note.contains("seconds"), "{note}");
    assert_eq!(w.job(&id).status, JobStatus::Killed);
    w.scheduler.tick();
    assert_eq!(w.starts(), "old\n");
    w.daemon.set_paused(false).unwrap();
    assert!(w.scheduler.tick().tasks_ran.is_empty());
    w.wait_output(&id, "end");
    assert_eq!(w.starts(), "old\nfixed\n");
    w.call("cancel_scheduled_task", json!({"id": id}));
}

/// Losses of the old script say nothing about the new one.
#[test]
fn a_restarted_script_has_all_its_tries() {
    let w = world();
    let Some(id) = watch_of_a_script(&w, "sleep 60") else {
        return;
    };
    assert_eq!(w.next_wake(&id).0, ["READY one"]);
    let saved = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    let mut body = saved.body;
    body["relaunches"] = json!(MAX_RELAUNCHES);
    w.arc()
        .cas_update(KIND_JOB_MONITORS, &id, saved.generation, &body)
        .unwrap();
    let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
    assert!(!failed, "{reply}");
    assert_eq!(w.record(&id).relaunches, 0);
    w.call("cancel_scheduled_task", json!({"id": id}));
}

/// The world of a daemon that ends now, and starts again a minute later on the same bundle.
#[cfg(unix)]
fn after_a_crash(w: World) -> World {
    let World { _dir, root, .. } = w;
    let w = open_world(_dir, root);
    w.clock.advance(60_000);
    w.daemon.job_manager().unwrap();
    w
}

/// The daemon can be killed after it starts a watch's command again and before it saves the new
/// job's id.
#[cfg(unix)]
#[test]
fn a_command_started_by_a_daemon_that_ended_before_saving_so_is_the_only_copy() {
    for next in [
        "watching",
        "asked",
        "restarted",
        "expired",
        "paused",
        "cancelled",
    ] {
        let w = world();
        let input = json!({"wake_on": "line", "match": "^READY", "max_wakes": 5});
        let id = w
            .monitor("echo up >> starts; echo started; sleep 60", input)
            .unwrap();
        w.wait_output(&id, "started");
        if next == "asked" {
            let saved = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
            let mut body = saved.body;
            body["resume_job"] = json!(true);
            body["start_again"] = json!(true);
            w.arc()
                .cas_update(KIND_JOB_MONITORS, &id, saved.generation, &body)
                .unwrap();
        } else {
            lose_job(&w, &id);
        }
        let before = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
        w.scheduler.tick();
        w.wait_output(&id, "started");
        let started = w.job(&id);
        let mut unsaved = before.body;
        assert_ne!(unsaved["job_id"], started.job_id);
        if next == "expired" {
            unsaved["expires_at_ms"] = json!(parse_iso8601_utc_ms("2026-12-21T17:00:30Z").unwrap());
        }
        let now = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
        w.arc()
            .cas_update(KIND_JOB_MONITORS, &id, now.generation, &unsaved)
            .unwrap();

        let w = after_a_crash(w);
        match next {
            "paused" => drop(w.tune(&id, "paused")),
            "restarted" => {
                // It had ended by itself, still unsaved, when the agent asked for a fresh start.
                let jobs = w.daemon.job_manager().unwrap();
                let ended = jobs.kill(&started.job_id).unwrap();
                w.arc()
                    .set_job_status(&ended.job_id, ended.generation, JobStatus::Exited, Some(0))
                    .unwrap();
                let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
                assert!(!failed, "{reply}");
            }
            "cancelled" => drop(w.call("cancel_scheduled_task", json!({"id": id}))),
            _ => {}
        }
        w.scheduler.tick();
        w.scheduler.tick();
        let running = w.arc().list_jobs(Some(JobStatus::Running)).unwrap();
        let running: Vec<_> = running.iter().map(|job| &job.job_id).collect();
        if next == "restarted" {
            w.wait_output(&id, "started");
            assert_eq!(running, [&w.record(&id).job_id]);
            assert_ne!(w.record(&id).job_id, started.job_id);
            w.call("cancel_scheduled_task", json!({"id": id}));
            w.scheduler.tick();
        } else if matches!(next, "watching" | "asked") {
            assert_eq!(running, [&started.job_id], "{next}");
            assert_eq!(w.record(&id).job_id, started.job_id, "{next}");
            assert_eq!(w.record(&id).relaunches, u32::from(next == "watching"));
            w.call("cancel_scheduled_task", json!({"id": id}));
            w.scheduler.tick();
        } else {
            assert!(running.is_empty(), "{next}: {running:?}");
        }
        assert!(wait_for(|| !ouro_sandbox::is_alive(started.pid)), "{next}");
        let starts = std::fs::read_to_string(w.root.join("starts")).unwrap();
        let runs = if next == "restarted" { 3 } else { 2 };
        assert_eq!(starts, "up\n".repeat(runs), "{next}");
    }
}

/// A watch paused while its command was started, unsaved, runs one copy once it is resumed.
#[cfg(unix)]
#[test]
fn a_watch_paused_after_an_unsaved_start_runs_one_copy_when_resumed() {
    let w = world();
    let id = w
        .monitor("echo started; sleep 60", json!({"wake_on": "exit"}))
        .unwrap();
    lose_job(&w, &id);
    let before = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    w.scheduler.tick();
    let now = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    w.arc()
        .cas_update(KIND_JOB_MONITORS, &id, now.generation, &before.body)
        .unwrap();
    let w = after_a_crash(w);
    w.tune(&id, "paused");
    assert!(
        w.arc()
            .list_jobs(Some(JobStatus::Running))
            .unwrap()
            .is_empty()
    );
    w.tune(&id, "watching");
    w.scheduler.tick();
    assert!(w.scheduler.tick().monitors_fired.is_empty());
    let running = w.arc().list_jobs(Some(JobStatus::Running)).unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].job_id, w.record(&id).job_id);
    w.call("cancel_scheduled_task", json!({"id": id}));
    w.scheduler.tick();
}

/// A `line` watch woken for its first run's line. That run is lost, and the daemon is killed after
/// it starts the second and before it saves so. Its id, and the id of each run's job.
#[cfg(unix)]
fn watch_with_an_unsaved_start() -> (World, String, [String; 2]) {
    let w = world();
    let id = w
        .monitor(
            "n=$(cat starts 2>/dev/null || echo 0); n=$((n + 1)); echo $n > starts; \
             echo 'READY common'; echo \"READY run $n\"; sleep 60",
            json!({"wake_on": "line", "match": "^READY", "max_wakes": 5}),
        )
        .unwrap();
    w.wait_output(&id, "READY run 1");
    assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
    w.scheduler.tick();
    assert!(w.record(&id).wake.is_none());
    lose_job(&w, &id);
    let before = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    let first = w.record(&id).job_id;
    w.scheduler.tick();
    w.wait_output(&id, "READY run 2");
    let second = w.record(&id).job_id;
    let now = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    w.arc()
        .cas_update(KIND_JOB_MONITORS, &id, now.generation, &before.body)
        .unwrap();
    (after_a_crash(w), id, [first, second])
}

#[cfg(unix)]
#[test]
fn cancelling_an_unsaved_start_gives_its_unread_lines_and_keeps_repeats_apart() {
    let (w, id, [_, second]) = watch_with_an_unsaved_start();
    let started = w.arc().get_job(&second).unwrap().unwrap();
    for _ in 0..2 {
        let (answer, failed) = w.call("cancel_scheduled_task", json!({"id": id}));
        assert!(!failed, "{answer}");
        assert_eq!(answer["unsent_lines"], json!(["READY run 2"]), "{answer}");
        assert_eq!(
            answer["unsent_repeats"],
            json!(["READY common"]),
            "{answer}"
        );
    }
    assert!(wait_for(|| !ouro_sandbox::is_alive(started.pid)));
    assert!(
        w.arc()
            .list_jobs(Some(JobStatus::Running))
            .unwrap()
            .is_empty()
    );
}

/// The agent can act on the watch before a scan has found the unsaved run.
#[cfg(unix)]
#[test]
fn restarting_or_pausing_after_an_unsaved_start_loses_no_runs_lines() {
    for (paused, killed) in [(false, false), (true, false), (true, true)] {
        let (w, id, [first, _]) = watch_with_an_unsaved_start();
        let job = w.arc().get_job(&first).unwrap().unwrap();
        if killed {
            // Its shell outlived the command and wrote down how it ended.
            w.arc()
                .set_job_status(&first, job.generation, JobStatus::Exited, Some(137))
                .unwrap();
        }
        let log = job.log_path;
        let mut said = std::fs::read_to_string(&log).unwrap();
        said.push_str("READY last of run 1\n");
        std::fs::write(&log, said).unwrap();
        if paused {
            w.tune(&id, "paused");
            w.tune(&id, "watching");
        } else {
            let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
            assert!(!failed, "{reply}");
        }
        let mut heard = Vec::new();
        assert!(
            wait_for(|| {
                w.clock.advance(1_000);
                if !w.scheduler.tick().tasks_ran.is_empty() {
                    heard.extend(w.record(&id).wake.unwrap().lines);
                }
                heard.contains(&"READY run 3".to_string())
            }),
            "{heard:?}"
        );
        let all = ["READY last of run 1", "READY run 2", "READY run 3"];
        assert_eq!(heard, all, "paused: {paused}, killed: {killed}");
        w.call("cancel_scheduled_task", json!({"id": id}));
        w.scheduler.tick();
    }
}

/// A command started unsaved can end before the agent asks for a fresh start. Its end is what the
/// watch waits for, so that is told instead.
#[cfg(unix)]
#[test]
fn the_end_of_an_unsaved_start_is_told_though_a_restart_was_asked_for() {
    let w = world();
    let id = w
        .monitor("echo started; sleep 60", json!({"wake_on": "exit"}))
        .unwrap();
    lose_job(&w, &id);
    let before = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    w.scheduler.tick();
    let started = w.job(&id);
    let now = w.arc().get_record(KIND_JOB_MONITORS, &id).unwrap().unwrap();
    w.arc()
        .cas_update(KIND_JOB_MONITORS, &id, now.generation, &before.body)
        .unwrap();
    let w = after_a_crash(w);
    let jobs = w.daemon.job_manager().unwrap();
    let ended = jobs.kill(&started.job_id).unwrap();
    w.arc()
        .set_job_status(&ended.job_id, ended.generation, JobStatus::Exited, Some(3))
        .unwrap();

    let (reply, failed) = w.call("tune_watch", json!({"id": id, "status": "restart"}));
    assert!(
        failed && reply.to_string().contains("the command has ended"),
        "{reply}"
    );
    let fired = w.scheduler.tick().monitors_fired.len() + w.scheduler.tick().monitors_fired.len();
    assert_eq!(fired, 1);
    let watch = w.record(&id);
    assert_eq!(watch.job_id, started.job_id);
    assert_eq!(watch.ended.unwrap().exit_code, Some(3));
    let running = w.arc().list_jobs(Some(JobStatus::Running)).unwrap();
    assert!(running.is_empty(), "{running:?}");
}

const SETTINGS: [&str; 6] = [
    "portable",
    "max_wakes",
    "debounce_seconds",
    "expires_in_minutes",
    "target_sense",
    "target_conversation_id",
];

#[test]
fn shell_says_briefly_what_a_watch_can_be_set_to_and_tune_watch_says_it_whole() {
    let w = world();
    let tools = w.daemon.tool_descriptors().unwrap();
    let tool = |name: &str| tools.iter().find(|t| t.name == name).unwrap();
    let (shell, tune) = (tool("shell"), tool("tune_watch"));
    let of = |t: &ouro_core::ToolDescriptor, key: &str| t.input_schema["properties"][key].clone();
    for key in ["wake_on", "match", "prompt", "repeatable"] {
        assert!(of(shell, key).is_object(), "{key}");
    }
    let wake_on = of(shell, "wake_on")["description"].to_string();
    for key in SETTINGS {
        assert!(of(tune, key).is_object(), "{key}");
        // A reader of `shell` alone meets every one, as a field or by name.
        assert_ne!(of(shell, key).is_object(), wake_on.contains(key), "{key}");
    }
    assert_eq!(tune.input_schema["required"], json!(["id"]));
    let brief = of(shell, "portable")["description"].to_string();
    for condition in [
        "just reads",
        "needs nothing of this machine's",
        "still finds what it missed",
        "each event as its own distinct line",
    ] {
        assert!(brief.contains(condition), "{condition}");
    }
    // Each is a promise the takeover in `heart/copies/watches.rs` relies on or keeps.
    let portable = of(tune, "portable")["description"].to_string();
    for promise in [
        "only if the command only reads a durable condition or history",
        "can find changes since this watch was set when restarted from the top",
        "needs no files, directory or sign-in belonging to this machine",
        "a stable, distinct matching line so replayed history is not new news",
        "Another answer-capable, unpaused copy can then restart it after this copy has been silent for three minutes",
        "Otherwise no command runs elsewhere: you wake once to decide",
        "repeatable alone does not make a watch portable",
    ] {
        assert!(portable.contains(promise), "{promise}");
    }
}

#[test]
fn shell_still_takes_each_setting_and_its_reply_says_how_to_change_them() {
    let w = world();
    let Some(id) = w.monitor(
        "sleep 60",
        json!({"wake_on": "line", "match": "READY", "max_wakes": 4, "debounce_seconds": 9,
               "expires_in_minutes": 30, "portable": true,
               "target_sense": "teams", "target_conversation_id": "19:abc"}),
    ) else {
        return;
    };
    let (kept, task) = (
        w.record(&id),
        w.arc().get_scheduled_task(&id).unwrap().unwrap(),
    );
    assert_eq!(
        (kept.max_wakes, kept.debounce_ms, kept.portable),
        (4, 9_000, true)
    );
    assert_eq!(
        kept.expires_at_ms,
        task.body.created_at_ms.unwrap() + 30 * 60_000
    );
    assert_eq!(task.body.target_sense.as_deref(), Some("teams"));
    assert_eq!(task.body.target_conversation_id.as_deref(), Some("19:abc"));

    let (reply, _) = w.call("shell", json!({"command": "sleep 60", "wake_on": "exit"}));
    let note = reply["note"].as_str().unwrap();
    let call = format!(
        "tune_watch {{\"id\":\"{}\",\"expires_in_minutes\":",
        reply["watch_id"].as_str().unwrap()
    );
    assert!(note.contains(&call), "{note}");
    for key in SETTINGS {
        assert!(note.contains(key), "{key}: {note}");
    }
}

#[test]
fn unused_watch_counts_preserve_limits_while_zero_clears_debounce() {
    let w = world();
    let (reply, failed) = w.call(
        "schedule_task",
        json!({
            "title": "Ready", "prompt": "Check what changed", "on_event": "READY",
            "max_wakes": 7, "expires_in_minutes": 60, "debounce_seconds": 5
        }),
    );
    assert!(!failed, "{reply}");
    let id = w.arc().list(KIND_JOB_MONITORS).unwrap()[0].id.clone();
    let before = w.record(&id);
    let (reply, failed) = w.call(
        "tune_watch",
        json!({
            "id": id, "max_wakes": 0, "expires_in_minutes": 0, "debounce_seconds": 0
        }),
    );
    assert!(!failed && reply["changed"] == true, "{reply}");
    assert_eq!(reply["debounce_seconds"], 0, "{reply}");
    let mut want = before;
    want.debounce_ms = 0;
    want.settings_epoch += 1;
    assert_eq!(w.record(&id), want);
    for key in ["max_wakes", "expires_in_minutes"] {
        let mut input = json!({"id": id});
        input[key] = json!(-1);
        let (reply, failed) = w.call("tune_watch", input);
        assert!(failed && reply.to_string().contains(key), "{reply}");
        assert_eq!(w.record(&id), want);
    }
}

#[test]
fn tune_watch_changes_only_the_settings_it_is_given() {
    let w = world();
    let Some(id) = w.monitor("sleep 60", json!({"wake_on": "line", "match": "READY"})) else {
        return;
    };
    let tune = |mut input: Value| {
        input["id"] = json!(id);
        w.call("tune_watch", input)
    };
    let before = w.record(&id);
    let (reply, failed) = tune(json!({"max_wakes": 7}));
    assert!(!failed && reply["changed"] == true, "{reply}");
    assert_eq!(reply["status"], TASK_WATCHING);
    assert_eq!(reply["max_wakes"], 7);
    let mut want = before.clone();
    want.max_wakes = 7;
    want.settings_epoch = 1;
    assert_eq!(w.record(&id), want);

    let (reply, failed) = tune(json!({
        "debounce_seconds": 5, "expires_in_minutes": 20_160, "portable": true,
        "target_sense": "teams", "target_conversation_id": "19:abc", "status": "paused"
    }));
    assert!(!failed, "{reply}");
    let (kept, task) = (
        w.record(&id),
        w.arc().get_scheduled_task(&id).unwrap().unwrap(),
    );
    assert_eq!(
        (kept.max_wakes, kept.debounce_ms, kept.portable),
        (7, 5_000, true)
    );
    assert_eq!(
        kept.expires_at_ms,
        w.daemon.clock().now_ms() + 20_160 * 60_000
    );
    assert_eq!(task.body.target_sense.as_deref(), Some("teams"));
    assert_eq!(task.body.target_conversation_id.as_deref(), Some("19:abc"));
    assert_eq!(task.body.status, "paused");

    // While it is held, a setting changes without letting it go.
    let (reply, failed) = tune(json!({"max_wakes": 8}));
    assert!(!failed && reply["status"] == "paused", "{reply}");
    assert_eq!(w.status(&id), "paused");
    let same = w.record(&id);
    for (input, says) in [
        (json!({}), "max_wakes"),
        (json!({"status": "off"}), "restart"),
        (json!({"max_wakes": 0}), "max_wakes"),
        (json!({"portable": "yes"}), "portable"),
        (json!({"target_sense": "teams"}), "go together"),
    ] {
        let (reply, failed) = tune(input.clone());
        assert!(
            failed && reply.to_string().contains(says),
            "{input}: {reply}"
        );
    }
    assert_eq!(w.record(&id), same);
}

#[test]
fn a_watch_that_used_its_one_wake_before_it_was_tuned_goes_on_with_a_restart() {
    let w = Arc::new(world());
    let Some(id) = w.monitor(
        "echo start >> starts; echo READY; sleep 60",
        json!({"wake_on": "line", "match": "READY"}),
    ) else {
        return;
    };
    w.wait_output(&id, "READY");
    assert_eq!(
        scan(&w.daemon, w.daemon.clock().now_ms()).fired,
        [id.as_str()]
    );
    assert!(w.record(&id).wake.unwrap().last);
    let same = w.record(&id);
    let (reply, failed) = w.call("tune_watch", json!({"id": id, "max_wakes": 5}));
    assert!(
        failed && reply.to_string().contains("`status` `restart`"),
        "{reply}"
    );
    let (reply, failed) = w.call(
        "tune_watch",
        json!({"id": id, "max_wakes": 1, "status": "restart"}),
    );
    assert!(failed && reply.to_string().contains("2 or more"), "{reply}");
    assert_eq!(w.record(&id), same);

    let (reply, failed) = w.call(
        "tune_watch",
        json!({"id": id, "max_wakes": 5, "status": "restart"}),
    );
    assert!(!failed, "{reply}");
    let kept = w.record(&id);
    assert_eq!((kept.max_wakes, kept.wakes), (5, 1));
    assert!(!kept.wake.unwrap().last);
    assert_eq!(w.scheduler.tick().tasks_ran, [id.as_str()]);
    assert!(wait_for(|| {
        w.clock.advance(1_000);
        w.scheduler.tick();
        w.starts() == "start\nstart\n"
    }));
    assert!(!w.record(&id).done);
}

#[test]
fn what_cannot_change_now_is_refused_with_the_next_step() {
    let w = world();
    let (reply, failed) = w.call(
        "schedule_task",
        json!({"title": "Build", "prompt": "Check site/build", "on_event": "^build", "max_wakes": 3}),
    );
    assert!(!failed, "{reply}");
    let note = reply["note"].as_str().unwrap();
    assert!(
        note.contains("max_wakes") && !note.contains("portable"),
        "{note}"
    );
    let id = reply["watch_id"].as_str().unwrap();
    let chat = json!({"id": id, "target_sense": "teams", "target_conversation_id": "19:abc"});
    let (reply, failed) = w.call("tune_watch", json!({"id": id, "portable": true}));
    assert!(
        failed && reply.to_string().contains("runs no command"),
        "{reply}"
    );
    ouro_daemon::senses::events::append(&w.root, &["build one".into()]).unwrap();
    assert_eq!(scan(&w.daemon, w.daemon.clock().now_ms()).fired, [id]);
    // The wake already on its way belongs to the chat it was set for.
    let (reply, failed) = w.call("tune_watch", chat.clone());
    assert!(
        failed && reply.to_string().contains("after this wake"),
        "{reply}"
    );
    assert_eq!(w.scheduler.tick().tasks_ran, [id]);
    let (reply, failed) = w.call("tune_watch", chat);
    assert!(!failed, "{reply}");
}

#[test]
fn a_new_expiry_on_a_watch_that_ran_out_of_time_says_it_needs_a_restart() {
    let w = Arc::new(world());
    let Some(id) = w.monitor(
        "echo start >> starts; echo READY; sleep 60",
        json!({"wake_on": "line", "match": "READY", "max_wakes": 5, "expires_in_minutes": 1}),
    ) else {
        return;
    };
    w.wait_output(&id, "READY");
    let fired = scan(&w.daemon, w.daemon.clock().now_ms()).fired;
    assert_eq!(fired, [id.as_str()]);
    w.clock.advance(60_000);
    scan(&w.daemon, w.daemon.clock().now_ms());
    let kept = w.record(&id);
    assert!(kept.ended.is_some() && !kept.wake.unwrap().last);
    let longer = json!({"id": id, "expires_in_minutes": 60});
    let (reply, failed) = w.call("tune_watch", longer.clone());
    assert!(
        failed && reply.to_string().contains("`status` `restart`"),
        "{reply}"
    );
    let mut again = longer;
    again["status"] = json!("restart");
    let (reply, failed) = w.call("tune_watch", again);
    assert!(!failed, "{reply}");
    assert!(wait_for(|| {
        w.clock.advance(1_000);
        w.scheduler.tick();
        w.starts() == "start\nstart\n"
    }));
    assert!(!w.record(&id).done);

    let (reply, _) = w.call(
        "schedule_task",
        json!({"title": "Build", "prompt": "Check it", "on_event": "^build", "max_wakes": 3, "expires_in_minutes": 1}),
    );
    let id = reply["watch_id"].as_str().unwrap();
    ouro_daemon::senses::events::append(&w.root, &["build one".into()]).unwrap();
    scan(&w.daemon, w.daemon.clock().now_ms());
    w.clock.advance(60_000);
    scan(&w.daemon, w.daemon.clock().now_ms());
    let (reply, failed) = w.call("tune_watch", json!({"id": id, "expires_in_minutes": 60}));
    assert!(
        failed && reply.to_string().contains("set a new one"),
        "{reply}"
    );
}

#[test]
fn a_turn_shown_its_own_watchs_wake_cannot_send_that_wake_to_another_chat() {
    if cfg!(windows) {
        return;
    }
    let w = world();
    let chat = json!({"target_sense": "teams", "target_conversation_id": "19:abc"});
    let model = Arc::new(CancelsItsWatch {
        call: ("tune_watch", chat),
        daemon: Arc::clone(&w.daemon),
        reads_first: true,
        steps: Mutex::default(),
    });
    let mut req = TurnRequest::new("cli:chat", "Watch it.");
    req.trust = Trust::Family;
    w.daemon
        .run_turn_arc(&req, Arc::clone(&model) as _)
        .unwrap();
    let steps = model.steps.lock().unwrap();
    assert!(
        steps.last().unwrap().contains("after this wake"),
        "{steps:?}"
    );
    let id = w.arc().list(KIND_JOB_MONITORS).unwrap()[0].id.clone();
    assert!(w.record(&id).wake.is_none());
    w.call("cancel_scheduled_task", json!({"id": id}));
}
