//! One long scheduled turn doesn't hold up the other due tasks and monitor wakes (#3162).
//!
//! Each test holds the turn of a task named `long` open at its model call and checks that the
//! other work starts meanwhile. Where that work comes due only then, the scheduler ticks every
//! 20 ms, so what hasn't started was held up by `long`, not by the wait for the next tick.
//!
//! The turn of a task or habit named `boom` panics instead: that run fails, and nothing else does.

use ouro_arc::{
    ArcStore, KIND_EPISODES, KIND_JOB_MONITORS, MemorySearchOptions, ScheduledTask, TASK_WATCHING,
};
use ouro_core::{CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream, Role, Trust};
use ouro_daemon::senses::events::append;
use ouro_daemon::{
    BackgroundScheduler, Daemon, SchedulerConfig, SchedulerHandle, SyntheticModel, TurnRequest,
};
use ouro_mind::LaneName;
use ouro_mind::prompt::turn_context_of;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(20);
/// Hundreds of those ticks, and less than one of the default 30 s. Only a failing test waits this
/// long.
const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Turns {
    /// `<task> started` and `<task> ended`, in the order they happened.
    seen: Vec<String>,
    let_go: bool,
}

/// Answers every turn at once, except `long`'s, which it holds until [`HoldsLong::let_go`], and
/// the first of `boom`'s, which panics.
#[derive(Default)]
struct HoldsLong {
    turns: Mutex<Turns>,
    changed: Condvar,
}

impl HoldsLong {
    /// Whether `what` happens within [`PATIENCE`].
    fn sees(&self, what: &str) -> bool {
        let turns = self.turns.lock().unwrap();
        let (turns, _) = self
            .changed
            .wait_timeout_while(turns, PATIENCE, |t| !t.seen.iter().any(|s| s == what))
            .unwrap();
        turns.seen.iter().any(|s| s == what)
    }

    fn let_go(&self) {
        self.turns.lock().unwrap().let_go = true;
        self.changed.notify_all();
    }

    fn seen(&self) -> Vec<String> {
        self.turns.lock().unwrap().seen.clone()
    }
}

impl ModelExecutor for HoldsLong {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let user = request.messages.iter().rev().find(|m| m.role == Role::User);
        let text = user.map(|m| m.text()).unwrap_or_default();
        // Without the harness's evidence in front, which may name other tasks.
        let evidence = user.and_then(turn_context_of).unwrap_or_default();
        let asked = text.strip_prefix(evidence).unwrap_or(&text);
        let task = ["long", "next", "next-task", "boom", "heartbeat"]
            .into_iter()
            .find(|id| !asked.starts_with("/tool") && asked.contains(&format!("Run {id}.")))
            .unwrap_or("other");

        let mut turns = self.turns.lock().unwrap();
        let first = !turns.seen.contains(&format!("{task} started"));
        turns.seen.push(format!("{task} started"));
        self.changed.notify_all();
        if task == "boom" && first {
            drop(turns);
            panic!("boom went off");
        }
        if task == "long" || task == "heartbeat" {
            // Longer than a test waits, and not forever: one that panics must still end.
            turns = self
                .changed
                .wait_timeout_while(turns, PATIENCE * 4, |t| !t.let_go)
                .unwrap()
                .0;
        }
        turns.seen.push(format!("{task} ended"));
        self.changed.notify_all();
        drop(turns);
        SyntheticModel.complete(request, cancel)
    }
}

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    daemon: Arc<Daemon>,
    store: ArcStore,
    model: Arc<HoldsLong>,
}

impl World {
    fn new() -> Self {
        Self::with_clock(Arc::new(ouro_core::SystemClock))
    }

    fn with_clock(clock: Arc<dyn ouro_core::Clock>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("busy.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
        let agent = json!({
            "name": "busy",
            "outward": {"provider": "synthetic", "model": "synthetic-outward"},
            "inner": {"provider": "synthetic", "model": "synthetic-inner"},
            "senses": {"cli": {"enabled": true}},
        });
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
        let store = daemon.arc_store().unwrap();
        Self {
            _dir: dir,
            root,
            daemon,
            store,
            model: Arc::default(),
        }
    }

    /// Makes a one-shot task `id` that came due `ago_ms` ago.
    fn due(&self, id: &str, ago_ms: u64) {
        self.due_on(id, ago_ms, "once");
    }

    /// Makes a task `id` on `schedule` that came due `ago_ms` ago.
    fn due_on(&self, id: &str, ago_ms: u64, schedule: &str) {
        let at = self.daemon.clock().now_ms() - ago_ms;
        let task = ScheduledTask {
            id: id.into(),
            title: id.into(),
            prompt: format!("Run {id}."),
            schedule: schedule.into(),
            next_run_ms: Some(at),
            last_run_ms: None,
            enabled: true,
            one_shot: schedule == "once",
            target_sense: None,
            target_conversation_id: None,
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(at),
            trust: Some("friend".into()),
            machine_id: None,
            peer_warnings: Default::default(),
            cut_off_sessions: Default::default(),
            made_for: None,
        };
        self.store.create_scheduled_task(&task).unwrap();
    }

    /// What `tool` returns to a turn on the inner lane, where habits run too.
    fn call(&self, tool: &str, input: serde_json::Value) -> String {
        let mut req = TurnRequest::new("cli", &format!("/tool {tool} {input}"));
        req.trust = Trust::Family;
        req.lane = LaneName::Inner;
        let turn = self.daemon.run_turn_arc(&req, self.model.clone());
        turn.unwrap().text
    }

    fn habit(&self, id: &str) {
        std::fs::create_dir_all(self.root.join("habits")).unwrap();
        let habit = format!("---\ntitle: {id}\ncadence: 1h\n---\n\nRun {id}.\n");
        std::fs::write(self.root.join(format!("habits/{id}.md")), habit).unwrap();
    }

    /// How each run of the task or habit `id` ended, with what its receipt says, oldest first.
    fn runs(&self, id: &str) -> Vec<(String, String)> {
        let mut receipts = self.store.list_habit_receipts(Some(id)).unwrap();
        receipts.sort_by_key(|r| r.ran_at_ms);
        let ended = receipts.into_iter().map(|r| (r.outcome, r.summary));
        ended.collect()
    }

    fn scheduler(&self) -> BackgroundScheduler {
        let config = SchedulerConfig {
            tick_interval: TICK,
            ..SchedulerConfig::default()
        };
        BackgroundScheduler::new(self.daemon.clone(), self.model.clone(), config)
    }

    fn status(&self, id: &str) -> String {
        let task = self.store.get_scheduled_task(id).unwrap().unwrap();
        task.body.status
    }

    /// Starts the scheduler and returns once `long`'s turn is at its model call.
    fn start_with_long_going(&self, tick_interval: Duration) -> SchedulerHandle {
        self.due("long", 1_000);
        let model: Arc<dyn ModelExecutor> = self.model.clone();
        let config = SchedulerConfig {
            tick_interval,
            ..SchedulerConfig::default()
        };
        let handle = BackgroundScheduler::new(self.daemon.clone(), model, config).spawn();
        assert!(self.model.sees("long started"), "long never started");
        assert_eq!(self.status("long"), "running");
        handle
    }

    /// Waits for `next`'s turn while `long` is held, then lets `long` go and has everything end.
    /// `id` is the task `next` runs for.
    fn next_starts_beside_long(&self, handle: SchedulerHandle, id: &str) {
        self.model.sees("next started");
        let (while_held, waiting) = (self.model.seen(), self.status(id));
        self.model.let_go();
        assert!(
            self.model.sees("next ended"),
            "next doesn't run even once long has ended, so something else is wrong: {:?}",
            self.model.seen()
        );
        drop(handle);
        assert!(
            while_held.contains(&"next started".to_string()),
            "a long scheduled turn held up `{id}`: due for {PATIENCE:?}, it was still \
             `{waiting}`, and it started only once `long` ended\n  while long was held: \
             {while_held:?}\n  after it was let go: {:?}",
            self.model.seen()
        );
        let seen = self.model.seen();
        let starts = seen.iter().filter(|s| *s == "long started").count();
        assert_eq!(starts, 1, "long ran again beside itself: {seen:?}");
        assert_eq!(self.status("long"), "completed");
        assert_eq!(self.status(id), "completed");
    }
}

#[test]
fn background_habits_and_the_heartbeat_followup_share_the_pass_limit() {
    for (limit, another_habit, expects_fix) in
        [(1, false, false), (2, false, true), (2, true, false)]
    {
        let w = World::new();
        w.habit("heartbeat");
        if another_habit {
            w.habit("next");
        }
        std::fs::create_dir_all(w.root.join("desk/_friction")).unwrap();
        std::fs::write(
            w.root.join("desk/_friction/send.json"),
            r#"{"fingerprint":"send","occurrences":3}"#,
        )
        .unwrap();
        let config = SchedulerConfig {
            tick_interval: Duration::from_secs(60 * 60),
            max_runs_per_tick: limit,
            ..SchedulerConfig::default()
        };
        let handle = BackgroundScheduler::new(w.daemon.clone(), w.model.clone(), config).spawn();
        let heartbeat_started = w.model.sees("heartbeat started");
        let next_finished = !another_habit || (heartbeat_started && w.model.sees("next ended"));
        let held = w.model.seen();
        w.model.let_go();
        drop(handle);
        assert!(heartbeat_started, "{held:?}");
        assert!(
            next_finished,
            "another due habit waited for heartbeat: {held:?}"
        );
        assert!(!held.contains(&"heartbeat ended".to_string()), "{held:?}");
        let receipts = w.store.list_habit_receipts(None).unwrap();
        assert!(
            receipts.iter().all(|r| r.outcome == "completed"),
            "{receipts:?}"
        );
        assert_eq!(w.runs("heartbeat").len(), 1);
        assert_eq!(w.runs("next").len(), usize::from(another_habit));
        assert_eq!(w.runs("body-fix").len(), usize::from(expects_fix));
        assert!(receipts.len() <= limit, "{receipts:?}");
    }
}

#[test]
fn a_habit_pause_is_reviewed_while_another_habit_is_still_running() {
    let w = World::new();
    w.habit("long");
    let handle = w.scheduler().spawn();
    assert!(w.model.sees("long started"));
    std::fs::write(
        w.root.join("habits/wait.md"),
        "---\nstatus: paused\npause_reason: Run next.\npause_until: 2020-01-01T00:00:00Z\n---\nNever run the habit.\n",
    ).unwrap();
    let heard = w.model.sees("next ended");
    w.model.let_go();
    drop(handle);
    assert!(heard, "{:?}", w.model.seen());
    assert!(w.runs("wait").is_empty());
}

#[test]
fn a_task_that_comes_due_during_a_long_turn_starts_beside_it() {
    let w = World::new();
    let handle = w.start_with_long_going(TICK);
    w.due("next", 0);
    w.next_starts_beside_long(handle, "next");
}

#[test]
fn a_monitor_that_fires_during_a_long_turn_wakes_the_agent_beside_it() {
    let w = World::new();
    let ask = json!({"title": "Build", "prompt": "Run next.", "on_event": "^build done"});
    let mut req = TurnRequest::new("cli", &format!("/tool schedule_task {ask}"));
    req.trust = Trust::Family;
    w.daemon
        .run_turn_arc(&req, Arc::new(SyntheticModel))
        .unwrap();
    let id = w.store.list(KIND_JOB_MONITORS).unwrap()[0].id.clone();
    assert_eq!(w.status(&id), TASK_WATCHING);

    let handle = w.start_with_long_going(TICK);
    append(&w.root, &["build done".to_string()]).unwrap();
    // The monitor is noticed during the long turn; its wake is what has to start.
    let since = Instant::now();
    while w.status(&id) == TASK_WATCHING && since.elapsed() < PATIENCE {
        std::thread::sleep(TICK);
    }
    let noticed = w.status(&id);
    if noticed == TASK_WATCHING {
        w.model.let_go();
    }
    assert_ne!(noticed, TASK_WATCHING, "the event wasn't noticed");
    w.next_starts_beside_long(handle, &id);
}

#[test]
fn two_tasks_due_at_once_start_together_without_waiting_for_the_next_tick() {
    let w = World::new();
    w.due("next", 0);
    let handle = w.start_with_long_going(SchedulerConfig::default().tick_interval);
    w.next_starts_beside_long(handle, "next");
}

#[test]
fn two_due_habits_start_together_and_neither_runs_beside_itself() {
    let w = World::new();
    w.habit("long");
    w.habit("next");
    let handle = w.scheduler().spawn();
    let long_started = w.model.sees("long started");
    let next_finished = w.model.sees("next ended");
    std::thread::sleep(TICK * 5);
    let held = w.model.seen();
    w.model.let_go();
    drop(handle);
    assert!(long_started && next_finished, "{held:?}");
    assert!(!held.contains(&"long ended".into()), "{held:?}");
    assert_eq!(
        held.iter().filter(|s| *s == "long started").count(),
        1,
        "{held:?}"
    );
    assert_eq!(w.runs("long").len(), 1);
    assert_eq!(w.runs("next").len(), 1);
}

#[test]
fn a_habit_added_during_a_long_habit_starts_before_the_long_one_ends() {
    let w = World::new();
    w.habit("long");
    let handle = w.scheduler().spawn();
    let started = w.model.sees("long started");
    w.habit("next");
    let progressed = w.model.sees("next ended");
    let held = w.model.seen();
    w.model.let_go();
    drop(handle);
    assert!(started && progressed, "{held:?}");
    assert!(!held.contains(&"long ended".into()), "{held:?}");
    assert_eq!(w.runs("long").len(), 1);
    assert_eq!(w.runs("next").len(), 1);
}

#[test]
fn an_already_loaded_habit_and_a_task_become_due_during_a_long_habit() {
    let now = ouro_arc::parse_iso8601_utc_ms("2026-12-10T08:30:00Z").unwrap();
    let clock = Arc::new(ouro_core::ManualClock::new(now));
    let w = World::with_clock(clock.clone());
    w.habit("long");
    w.habit("next");
    std::fs::write(
        w.root.join("habits/next.md"),
        "---\ncadence: 1h\nlastRun: 2026-12-10T08:00:00Z\n---\nRun next.\n",
    )
    .unwrap();
    let handle = w.scheduler().spawn();
    let started = w.model.sees("long started");
    let before_due = w.model.seen();
    clock.advance(31 * 60_000);
    w.due("next-task", 0);
    w.model.sees("next ended");
    w.model.sees("next-task ended");
    let until = Instant::now() + PATIENCE;
    while (w.runs("next").is_empty()
        || w.runs("next-task").is_empty()
        || w.status("next-task") != "completed")
        && Instant::now() < until
    {
        std::thread::sleep(TICK);
    }
    let held = w.model.seen();
    let completed = w.status("next-task");
    let habit_runs = w.store.list_habit_receipts(Some("next")).unwrap();
    let task_runs = w.store.list_habit_receipts(Some("next-task")).unwrap();
    w.model.let_go();
    drop(handle);
    assert!(
        started
            && !before_due.contains(&"next started".into())
            && !before_due.contains(&"next-task started".into()),
        "{before_due:?}"
    );
    assert_eq!(completed, "completed", "{held:?}");
    assert!(!held.contains(&"long ended".into()), "{held:?}");
    assert_eq!(
        held.iter().filter(|s| *s == "next started").count(),
        1,
        "{held:?}"
    );
    assert_eq!(
        held.iter().filter(|s| *s == "next-task started").count(),
        1,
        "{held:?}"
    );
    for (runs, kind) in [(&habit_runs, "habit"), (&task_runs, "scheduled_task")] {
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].kind, kind, "{runs:?}");
        assert_eq!(runs[0].outcome, "completed", "{runs:?}");
    }
    assert_ne!(habit_runs[0].id, task_runs[0].id);
    assert_eq!(w.runs("long").len(), 1);
    assert_eq!(w.runs("next").len(), 1);
    assert_eq!(w.runs("next-task").len(), 1);
}

#[test]
fn a_task_receipt_cannot_postpone_a_due_habit_with_the_same_id() {
    let clock = Arc::new(ouro_core::ManualClock::new(
        ouro_arc::parse_iso8601_utc_ms("2026-12-10T09:01:00Z").unwrap(),
    ));
    let w = World::with_clock(clock);
    w.habit("next");
    std::fs::write(
        w.root.join("habits/next.md"),
        "---\ncadence: 1h\nlastRun: 2026-12-10T08:00:00Z\n---\nRun next.\n",
    )
    .unwrap();
    w.due("next", 0);
    let report = w.scheduler().tick();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.tasks_ran, ["next"]);
    assert_eq!(report.habits_ran, ["next"]);
    let mut receipts = w.store.list_habit_receipts(Some("next")).unwrap();
    receipts.sort_by(|a, b| a.kind.cmp(&b.kind));
    assert_eq!(receipts.len(), 2, "{receipts:?}");
    assert_eq!(receipts[0].kind, "habit");
    assert_eq!(receipts[1].kind, "scheduled_task");
    assert!(
        receipts.iter().all(|r| r.outcome == "completed"),
        "{receipts:?}"
    );
    assert_ne!(receipts[0].id, receipts[1].id);
}

#[test]
fn pausing_during_a_long_turn_starts_nothing_until_it_is_resumed() {
    let w = World::new();
    let handle = w.start_with_long_going(TICK);
    w.daemon.set_paused(true).unwrap();
    // A pass that began before the pause ends first.
    std::thread::sleep(TICK * 10);
    w.due("next", 0);
    std::thread::sleep(TICK * 25);
    let (seen, waiting) = (w.model.seen(), w.status("next"));
    w.daemon.set_paused(false).unwrap();
    w.next_starts_beside_long(handle, "next");
    assert_eq!(seen, ["long started"]);
    assert_eq!(waiting, "active");
}

#[test]
fn a_repeating_task_whose_run_panics_runs_again_on_its_schedule() {
    static SCHEDULER_PANICKED: AtomicBool = AtomicBool::new(false);
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some("ouro-scheduler") {
            SCHEDULER_PANICKED.store(true, Ordering::SeqCst);
        }
        report(info);
    }));
    let w = World::new();
    w.due_on("boom", 1_000, "every 1s");
    w.due("next", 0);
    let handle = w.scheduler().spawn();
    assert!(w.model.sees("next ended"), "{:?}", w.model.seen());
    let again = w.model.sees("boom ended");
    let status = w.status("boom");
    drop(handle);
    assert!(
        again,
        "{PATIENCE:?} after its run panicked, a task due every second had not run again: it was \
         still `{status}`"
    );
    let runs = w.runs("boom");
    assert_eq!(runs[0].0, "failed", "{runs:?}");
    assert!(runs[0].1.contains("boom went off"), "{runs:?}");
    assert_eq!(runs[1].0, "completed", "{runs:?}");
    assert_eq!(w.status("next"), "completed");
    assert!(
        !SCHEDULER_PANICKED.load(Ordering::SeqCst),
        "stopping the scheduler panicked"
    );
}

#[test]
fn a_one_shot_whose_run_panics_fails_and_is_tried_again() {
    let w = World::new();
    w.due("boom", 0);
    w.scheduler().tick();
    let runs = w.runs("boom");
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].0, "failed", "{runs:?}");
    assert!(runs[0].1.contains("boom went off"), "{runs:?}");
    // As after any other failure, it waits a minute and tries again.
    let task = w.store.get_scheduled_task("boom").unwrap().unwrap().body;
    assert_eq!(task.status, "active");
    assert!(task.next_run_ms > Some(w.daemon.clock().now_ms()));
}

#[test]
fn a_habit_whose_run_panics_fails_and_the_next_habit_still_runs() {
    let w = World::new();
    w.habit("boom");
    w.habit("next");
    w.scheduler().tick();
    let runs = w.runs("boom");
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].0, "failed", "{runs:?}");
    assert_eq!(w.runs("next")[0].0, "completed");
}

#[test]
fn a_habit_run_by_hand_that_panics_can_run_again() {
    let w = World::new();
    w.habit("boom");
    let said = w.call("run_habit_now", json!({"id": "boom"}));
    assert!(said.contains("boom went off"), "{said}");
    w.scheduler().tick();
    assert_eq!(w.runs("boom")[0].0, "completed");
}

#[test]
fn a_chat_turn_that_panics_fails_and_the_next_one_runs() {
    let w = World::new();
    let ask = || {
        let req = TurnRequest::new("chat", "Run boom.");
        let model = w.model.clone();
        w.daemon
            .run_turn_unjournaled_arc(&req, model, CancelToken::new())
    };
    let failed = ask().unwrap_err().to_string();
    assert!(failed.contains("boom went off"), "{failed}");
    assert!(!w.daemon.is_session_busy("chat"));
    assert_eq!(ask().unwrap().status, "completed");
}

#[test]
fn a_sub_agent_that_panics_reports_it() {
    let w = World::new();
    let spawned = w.call("subagent_spawn", json!({"task": "Run boom."}));
    let id = spawned.split('"').find(|part| part.starts_with("sub-"));
    let said = w.call("subagent_wait", json!({"id": id.expect(&spawned)}));
    assert!(said.contains("interrupted"), "{said}");
    assert!(said.contains("boom went off"), "{said}");
}

#[test]
fn no_turn_that_panics_ends_the_daemons_process() {
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact"])
        .arg("scheduled_turns_side_by_side::the_process")
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    let said = String::from_utf8_lossy(&child.stdout);
    assert!(said.contains("1 passed"), "{said}");
}

/// The process [`no_turn_that_panics_ends_the_daemons_process`] starts, where a panic that
/// nothing catches ends the process, as in the daemon.
#[test]
#[ignore = "started by no_turn_that_panics_ends_the_daemons_process"]
fn the_process() {
    ouro_core::panics::end_process_on_panic();
    a_repeating_task_whose_run_panics_runs_again_on_its_schedule();
    a_habit_whose_run_panics_fails_and_the_next_habit_still_runs();
    a_habit_run_by_hand_that_panics_can_run_again();
    a_chat_turn_that_panics_fails_and_the_next_one_runs();
    a_sub_agent_that_panics_reports_it();
}

/// A read of the store that took 20 s held up status and the scheduler for as long (#3530).
#[test]
fn a_long_read_of_the_store_holds_up_neither_status_nor_a_due_task() {
    let w = World::new();
    let episode = json!({"summary": "Planted the bulbs"});
    w.store
        .put_record(KIND_EPISODES, "bulbs", &episode)
        .unwrap();
    w.store.sync_memory_index(None, 1).unwrap();
    w.due("next", 0);
    let (reading, read_began) = mpsc::channel();
    let (others, others_done) = mpsc::channel::<()>();
    std::thread::scope(|s| {
        let store = w.store.clone();
        let read = s.spawn(move || {
            // The read stays open until `others` is dropped.
            let hold = |_: &ouro_arc::MemoryHit| {
                reading.send(()).unwrap();
                others_done.recv_timeout(PATIENCE) == Err(mpsc::RecvTimeoutError::Disconnected)
            };
            let options = MemorySearchOptions::default();
            store.look_up(Some("bulbs"), &options, &hold).unwrap()
        });
        read_began.recv().unwrap();
        w.daemon.status().unwrap();
        w.scheduler().tick();
        drop(others);
        assert_eq!(w.status("next"), "completed");
        let kept = read.join().unwrap().len();
        assert_eq!(kept, 1, "status and the task waited for the read to end");
    });
}
