//! One long scheduled turn doesn't hold up the other due tasks and monitor wakes (#3162).
//!
//! Each test holds the turn of a task named `long` open at its model call and checks that the
//! other work starts meanwhile. Where that work comes due only then, the scheduler ticks every
//! 20 ms, so what hasn't started was held up by `long`, not by the wait for the next tick.

use ouro_arc::{ArcStore, KIND_JOB_MONITORS, ScheduledTask, TASK_WATCHING};
use ouro_core::{CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream, Role, Trust};
use ouro_daemon::senses::events::append;
use ouro_daemon::{
    BackgroundScheduler, Daemon, SchedulerConfig, SchedulerHandle, SyntheticModel, TurnRequest,
};
use ouro_mind::prompt::turn_context_of;
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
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

/// Answers every turn at once, except `long`'s, which it holds until [`HoldsLong::let_go`].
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
        let task = ["long", "next"]
            .into_iter()
            .find(|id| asked.contains(&format!("Run {id}.")))
            .unwrap_or("other");

        let mut turns = self.turns.lock().unwrap();
        turns.seen.push(format!("{task} started"));
        self.changed.notify_all();
        if task == "long" {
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
        let daemon = Arc::new(Daemon::open(&root).unwrap());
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
        let at = self.daemon.clock().now_ms() - ago_ms;
        let task = ScheduledTask {
            id: id.into(),
            title: id.into(),
            prompt: format!("Run {id}."),
            schedule: "once".into(),
            next_run_ms: Some(at),
            last_run_ms: None,
            enabled: true,
            one_shot: true,
            target_sense: None,
            target_conversation_id: None,
            created_by_session: None,
            status: "active".into(),
            claim_token: None,
            claimed_at_ms: None,
            created_at_ms: Some(at),
            trust: Some("friend".into()),
        };
        self.store.create_scheduled_task(&task).unwrap();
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
