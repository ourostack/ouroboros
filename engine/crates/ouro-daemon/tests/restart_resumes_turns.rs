//! A daemon killed in the middle of its turns loses none of them: the next daemon goes on with
//! each from its last saved step, never runs a finished call again, and replies once.
//!
//! The daemon that dies is a real second process: this test binary, run again on its own helper.

use crate::quiet_looks::QuietLooks;
use ouro_arc::{ArcStore, InboundEvent, ScheduledTask, TurnStatus};
use ouro_core::exec::Alive;
use ouro_core::policy::{ApprovalAnswer, ApprovalStore};
use ouro_core::telemetry::MemorySink;
use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, Effort, ManualClock, Message, ModelError, ModelEvent,
    ModelExecutor, ModelFallback, ModelRequest, ModelStream, Role, StopReason, ToolCall,
    ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, TriedModel, Trust,
};
use ouro_daemon::{
    BackgroundScheduler, ControlConfig, ControlServer, Daemon, DaemonTurnRunner, SchedulerConfig,
    TurnRequest, ensure_sense_token, host_config_from_daemon,
};
use ouro_mcp::{CallContext, McpServer, ServerBackend, ToolCallResult, ToolSpec, serve_stdio};
use ouro_mind::LaneName;
use ouro_sense_host::friends::BundleFriends;
use ouro_sense_host::host::{Host, HostParts, Said};
use ouro_sense_host::runner::ReplyTo;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, NullSink, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Longer than any check here should take; a wait this long means the test is broken.
const PATIENCE: Duration = Duration::from_secs(60);
const REPLY: &str = "It is noted.";
/// What the daemon that dies prints once every turn is at the point it is cut off in.
const STUCK: &str = "all turns are stuck";
/// Cut off after its call returned and before its reply.
const AFTER_CALL: &str = "mcp-v1:desk:1";
/// Cut off while its call runs.
const IN_CALL: &str = "mcp-v1:kitchen:1";
const REMINDER: &str = "scheduled:rem-1:1000";
const TURNS: [&str; 3] = [AFTER_CALL, IN_CALL, REMINDER];

/// While a bundle has this file, [`start`] takes its build to be on trial.
const ON_TRIAL: &str = "on-trial";

/// Counts the turns that got stuck. A daemon with none lets every turn finish.
struct Stuck(Option<(Mutex<usize>, Condvar)>);

impl Stuck {
    fn stay(&self) {
        if let Some((count, changed)) = &self.0 {
            *count.lock().unwrap() += 1;
            changed.notify_all();
            std::thread::sleep(PATIENCE);
        }
    }

    fn wait_for(&self, turns: usize) {
        let (count, changed) = self.0.as_ref().unwrap();
        let count = count.lock().unwrap();
        let (count, _) = changed
            .wait_timeout_while(count, PATIENCE, |count| *count < turns)
            .unwrap();
        assert!(*count >= turns, "{count} of {turns} turns got stuck");
    }
}

/// Notes what it is told in a file, so a call that runs twice shows.
struct NoteTool(PathBuf, Arc<Stuck>);

impl ToolExecutor for NoteTool {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("note", "Writes a note.", json!({"type": "object"}))
                .with_effect(Effect::Write, false)
                .in_chat(),
            ToolDescriptor::new(
                "sign",
                "Writes a note someone okayed.",
                json!({"type": "object"}),
            )
            .with_effect(Effect::Consequential, true)
            .in_chat(),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)
            .unwrap();
        // One write, so the lines of turns that run at once stay whole.
        let line = format!("{}\n", ctx.session_id);
        file.write_all(line.as_bytes()).unwrap();
        if ctx.session_id == "kitchen" {
            self.1.stay();
        }
        ToolOutcome::ok(format!("noted by {}", call.id))
    }
}

/// A [`NoteTool`] whose calls do their work and then never return.
struct HungSign(NoteTool, Arc<Stuck>);

impl ToolExecutor for HungSign {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.0.descriptors()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let done = self.0.execute(call, ctx);
        self.1.stay();
        done
    }
}

/// Calls `note` once, then replies.
struct NoteModel(Arc<Stuck>, Mutex<Vec<Vec<Message>>>);

impl ModelExecutor for NoteModel {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.1.lock().unwrap().push(req.messages.clone());
        let noted = req.messages.iter().any(Message::has_tool_use);
        let events = if noted {
            self.0.stay();
            vec![
                ModelEvent::TextDelta(REPLY.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        } else {
            vec![
                ModelEvent::Block(ContentBlock::tool_use("call_0", "note", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("companion.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "companion", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    root
}

fn start(root: &Path, stuck: Arc<Stuck>) -> (Arc<Daemon>, Arc<NoteModel>, ControlServer) {
    let tool = NoteTool(root.join("notes.txt"), Arc::clone(&stuck));
    let trial = root.join(ON_TRIAL);
    let daemon = Daemon::open(root)
        .unwrap()
        .with_tools(Box::new(tool))
        .with_trial(Arc::new(move || trial.exists()));
    let daemon = Arc::new(daemon);
    let model = Arc::new(NoteModel(stuck, Mutex::default()));
    let config = ControlConfig::default();
    let server = ControlServer::start(Arc::clone(&daemon), model.clone(), None, config).unwrap();
    (daemon, model, server)
}

fn ask(server: &ControlServer, key: &str) -> Result<Value, String> {
    let session = key.split(':').nth(1).unwrap();
    server.client().post_message(
        session,
        &json!({"message": "note it", "inbound_key": key, "transport": "mcp"}),
    )
}

/// Re-entered by the test below: a daemon on the bundle whose path arrives on stdin, stuck in
/// all its turns until it is killed. Given no path, it ends at once.
#[test]
#[ignore = "child-process helper; run by the restart test"]
fn daemon_that_dies() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let (_daemon, _model, server) = start(Path::new(line.trim()), Arc::clone(&stuck));
    std::thread::scope(|s| {
        for key in [AFTER_CALL, IN_CALL] {
            let server = &server;
            s.spawn(move || ask(server, key));
        }
        stuck.wait_for(TURNS.len());
        println!("{STUCK}");
    });
}

fn reminder() -> ScheduledTask {
    serde_json::from_value(json!({
        "id": "rem-1", "title": "Note it", "prompt": "note it",
        "schedule": "1970-01-01T00:00:01Z", "next_run_ms": 1000, "last_run_ms": null,
        "enabled": true, "one_shot": true, "status": "active",
    }))
    .unwrap()
}

// Only the test polls this snapshot. The scheduler checks ownership under a write lock.
fn observed_task(store: &ArcStore, id: &str) -> ScheduledTask {
    let sql = "SELECT body FROM scheduled_tasks WHERE id = ?1";
    let body = store.find_payload(sql, &[id]).unwrap().unwrap();
    serde_json::from_value(body).unwrap()
}

#[test]
fn a_waiter_and_a_task_observer_see_committed_progress_during_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (waiter, _, reader) = quiet(&root);
    let writer = ArcStore::open_bundle(&root).unwrap();
    cut_off(&writer, "desk", AFTER_CALL, 1, false);
    let mut req = TurnRequest::new("desk", "note it");
    req.inbound_key = Some(AFTER_CALL.into());
    writer.create_scheduled_task(&reminder()).unwrap();
    let claimed = writer
        .claim_due_scheduled_task(1000, "first", true, &[])
        .unwrap()
        .unwrap();
    writer
        .transaction(|tx| {
            let kind = ouro_arc::KIND_SCHEDULED_TASKS;
            let task = tx.get_record(kind, "rem-1")?.unwrap();
            let cancelled = ScheduledTask {
                status: "cancelled".into(),
                enabled: false,
                next_run_ms: None,
                claim_token: None,
                claimed_at_ms: None,
                ..claimed.task
            };
            tx.cas_update(kind, "rem-1", task.generation, &json!(cancelled))?;
            assert!(waiter.turn_end(&req).unwrap().is_none());
            assert_eq!(observed_task(&reader, "rem-1").status, "running");
            Ok(())
        })
        .unwrap();
    assert_eq!(observed_task(&reader, "rem-1").status, "cancelled");
    assert!(
        !reader
            .retry_scheduled_task("rem-1", &claimed.claim_token, 2000)
            .unwrap()
    );
}

#[test]
fn a_daemon_killed_mid_turn_loses_no_turn_and_repeats_no_side_effect() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    store.create_scheduled_task(&reminder()).unwrap();

    let mut dying = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "restart_resumes_turns::daemon_that_dies",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(dying.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
    let mut lines = BufReader::new(dying.stdout.take().unwrap()).lines();
    assert!(lines.any(|line| line.unwrap().contains(STUCK)));
    dying.kill().unwrap();
    dying.wait().unwrap();
    for key in TURNS {
        let turn = store.poll_turn_attempt(key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Running, "{key}");
    }

    // Whoever waits for one is told that it isn't over, and then its reply.
    let mut waited_for = TurnRequest::new("desk", "note it");
    waited_for.inbound_key = Some(AFTER_CALL.into());
    let reader = Daemon::open(&root).unwrap();
    assert!(reader.turn_end(&waited_for).unwrap().is_none());

    let (daemon, model, server) = start(&root, Arc::new(Stuck(None)));
    until_over(&store, &TURNS);
    let sql = "SELECT json_array(attempts, last_error) FROM turn_attempts WHERE inbound_key = ?1";
    for key in TURNS {
        let tries = store.find_payload(sql, &[key]).unwrap().unwrap();
        assert_eq!(tries, json!([2, null]), "{key}");
    }

    let end = reader.turn_end(&waited_for).unwrap().unwrap();
    assert_eq!((&*end.status, &*end.text), ("completed", REPLY));

    // Each call ran once, and each turn replied once, from one more request.
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    let mut noted: Vec<&str> = notes.lines().collect();
    noted.sort_unstable();
    assert_eq!(noted, ["desk", "kitchen", "scheduled:rem-1"]);
    assert_eq!(model.1.lock().unwrap().len(), TURNS.len());
    for (session, result) in [
        ("desk", "noted by call_0"),
        ("kitchen", "it may or may not have finished"),
        ("scheduled:rem-1", "noted by call_0"),
    ] {
        let saved = store.session_history_blob(session).unwrap().unwrap();
        let history: Vec<Message> = serde_json::from_str(&saved).unwrap();
        let replies = history.iter().filter(|m| m.text() == REPLY).count();
        assert_eq!((history.len(), replies), (5, 1), "{history:?}");
        assert!(saved.contains(result), "{saved}");
        assert_eq!(history[3].role, Role::User);
        assert!(history[3].text().contains("You were cut off"), "{saved}");
    }
    // Sending one again gets no second run, and nothing reads as a failed turn.
    assert_eq!(ask(&server, AFTER_CALL).unwrap()["status"], "duplicate");
    let status = daemon.status().unwrap();
    assert_eq!(status["recent_turn_failures"]["count"], 0, "{status}");
    // The daemon notes why it stopped a turn beside its end.
    let mut stopped = TurnRequest::new("kitchen", "note it");
    stopped.inbound_key = Some(IN_CALL.into());
    store
        .note_turn_error(IN_CALL, "stopped on request")
        .unwrap();
    let end = reader.turn_end(&stopped).unwrap().unwrap();
    assert_eq!(
        (&*end.status, &*end.text),
        ("abandoned", "stopped on request")
    );
    let task = || observed_task(&store, "rem-1");
    let give_up = Instant::now() + PATIENCE;
    while task().status != "completed" {
        assert!(Instant::now() < give_up, "{:?}", task());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until each of `keys` is `end`, and gives how often each was started.
fn started_until(store: &ArcStore, keys: &[&str], end: TurnStatus) -> Vec<u32> {
    let give_up = Instant::now() + PATIENCE;
    let ended = |key: &&str| loop {
        let turn = store.poll_turn_attempt(key).unwrap().unwrap();
        if turn.status == end {
            break turn.attempts;
        }
        assert!(Instant::now() < give_up, "{key}: {turn:?}");
        std::thread::sleep(Duration::from_millis(20));
    };
    keys.iter().map(ended).collect()
}

const DIES: &str = "restart_resumes_turns::daemon_that_dies";

#[test]
fn a_release_that_crashes_at_every_start_ends_no_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    store.create_scheduled_task(&reminder()).unwrap();
    // The first start is on the old build, which the update's restart cuts off.
    killed_once_stuck(DIES, &root);
    store.note_update_cuts_turns().unwrap();
    std::fs::write(root.join(ON_TRIAL), "").unwrap();
    for _ in 0..5 {
        killed_once_stuck(DIES, &root);
    }
    std::fs::remove_file(root.join(ON_TRIAL)).unwrap();

    let (_daemon, model, _server) = start(&root, Arc::new(Stuck(None)));
    let started = started_until(&store, &TURNS, TurnStatus::Completed);
    assert_eq!(started, [7; TURNS.len()]);
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    let mut noted: Vec<&str> = notes.lines().collect();
    noted.sort_unstable();
    assert_eq!(noted, ["desk", "kitchen", "scheduled:rem-1"]);
    assert_eq!(model.1.lock().unwrap().len(), TURNS.len());
    for session in noted {
        let saved = store.session_history_blob(session).unwrap().unwrap();
        assert_eq!(saved.matches(REPLY).count(), 1, "{saved}");
    }
    assert!(told(&store).is_empty());
}

#[test]
fn a_turn_that_crashes_a_good_build_is_given_up_though_a_release_was_on_trial_at_its_first_crash() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    store.create_scheduled_task(&reminder()).unwrap();
    std::fs::write(root.join(ON_TRIAL), "").unwrap();
    killed_once_stuck(DIES, &root);
    std::fs::remove_file(root.join(ON_TRIAL)).unwrap();
    for _ in 0..3 {
        killed_once_stuck(DIES, &root);
    }
    let _running = start(&root, Arc::new(Stuck(None)));
    let started = started_until(&store, &[AFTER_CALL, IN_CALL], TurnStatus::Abandoned);
    assert_eq!(started, [4, 4]);
}

#[cfg(unix)]
/// Notes what it is told, then stays in the call until it may return. One in `kitchen` never does.
struct GatedNote(PathBuf, Arc<(Mutex<(usize, bool)>, Condvar)>);

#[cfg(unix)]
impl GatedNote {
    fn new(root: &Path) -> Self {
        Self(root.join("notes.txt"), Arc::default())
    }
}

#[cfg(unix)]
/// Waits until `calls` calls run.
fn in_call(gate: &(Mutex<(usize, bool)>, Condvar), calls: usize) {
    let (state, changed) = gate;
    let state = state.lock().unwrap();
    let waited = changed.wait_timeout_while(state, PATIENCE, |s| s.0 < calls);
    assert!(!waited.unwrap().1.timed_out(), "the calls never began");
}

#[cfg(unix)]
/// Lets the calls return.
fn open(gate: &(Mutex<(usize, bool)>, Condvar)) {
    gate.0.lock().unwrap().1 = true;
    gate.1.notify_all();
}

#[cfg(unix)]
impl ToolExecutor for GatedNote {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        NoteTool(self.0.clone(), Arc::new(Stuck(None))).descriptors()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let done = NoteTool(self.0.clone(), Arc::new(Stuck(None))).execute(call, ctx);
        let (state, changed) = &*self.1;
        let mut state = state.lock().unwrap();
        state.0 += 1;
        changed.notify_all();
        let never = ctx.session_id == "kitchen";
        drop(changed.wait_while(state, |s| never || !s.1).unwrap());
        done
    }
}

#[cfg(unix)]
/// What a daemon that lets go prints before what it answered.
const LET_GO_SAID: &str = "let go: ";
#[cfg(unix)]
const LATE: &str = "mcp-v1:late:1";
#[cfg(unix)]
/// Long enough for the other call to be saved on a busy machine. The test waits it out.
const LET_GO_WITHIN: Duration = Duration::from_secs(15);

#[cfg(unix)]
/// Runs the helper `named` on `root` until it ends, and answers what it said when it let go.
fn let_go_by(named: &str, root: &Path) -> Value {
    let mut leaving = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", named, "--nocapture"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(leaving.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
    let lines = BufReader::new(leaving.stdout.take().unwrap()).lines();
    let said = lines
        .map_while(Result::ok)
        .find_map(|line| Some(line.split_once(LET_GO_SAID)?.1.to_string()));
    leaving.wait().unwrap();
    serde_json::from_str(&said.expect("the helper let go")).unwrap()
}

#[cfg(unix)]
/// Re-entered by the test below: a daemon asked to let go while one call is about to return and
/// another never does, and asked something new after that. It then ends as if it was killed.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_lets_go() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    // A failed check must end it: a call that never returns would keep it for ever.
    std::panic::set_hook(Box::new(|why| {
        eprintln!("{why}");
        std::process::exit(101);
    }));
    let root = Path::new(line.trim());
    let tool = GatedNote::new(root);
    let gate = Arc::clone(&tool.1);
    let daemon = Arc::new(Daemon::open(root).unwrap().with_tools(Box::new(tool)));
    let model = Arc::new(NoteModel(Arc::new(Stuck(None)), Mutex::default()));
    let config = ControlConfig::default();
    let server = ControlServer::start(daemon, model.clone(), None, config).unwrap();
    std::thread::scope(|s| {
        for key in [AFTER_CALL, IN_CALL] {
            let server = &server;
            s.spawn(move || ask(server, key));
        }
        in_call(&gate, 2);
        let asked = Instant::now();
        let letting = s.spawn(|| server.client().let_go(LET_GO_WITHIN).unwrap());
        while !server.is_letting_go() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!letting.is_finished(), "it waits for the call");
        open(&gate);
        let mut said = letting.join().unwrap();
        assert!(asked.elapsed() >= LET_GO_WITHIN, "one never ends");
        let before = model.1.lock().unwrap().len();
        said["late"] = ask(&server, LATE).unwrap()["status"].clone();
        said["asked_since"] = json!(model.1.lock().unwrap().len() - before);
        println!("{LET_GO_SAID}{said}");
        std::process::exit(0);
    });
}

#[cfg(unix)]
#[test]
fn a_daemon_that_lets_go_finishes_steps_and_the_next_one_goes_on_from_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let said = let_go_by("restart_resumes_turns::daemon_that_lets_go", &root);
    assert_eq!((&said["ran"], &said["still"]), (&json!(2), &json!(1)));
    // What comes after it is kept for the next daemon, and no model is asked.
    assert_eq!(said["late"], "in_progress");
    assert_eq!(said["asked_since"], 0);

    let store = ArcStore::open_bundle(&root).unwrap();
    let turn = |key| store.poll_turn_attempt(key).unwrap().unwrap();
    assert_eq!(turn(AFTER_CALL).status, TurnStatus::Pending);
    assert_eq!(
        turn(IN_CALL).status,
        TurnStatus::Running,
        "still in its call"
    );
    assert_eq!(
        (turn(LATE).status, turn(LATE).attempts),
        (TurnStatus::Pending, 0)
    );

    // The one cut off in its first step ran on this version too. Have it be an older one.
    let ran_on = store.turn_ran_on(IN_CALL).unwrap();
    assert_eq!(ran_on.as_deref(), Some(ouro_daemon::ENGINE_VERSION));
    store.note_turn_runs(IN_CALL, "v2-0.0.1").unwrap();

    let (_daemon, model, _server) = start(&root, Arc::new(Stuck(None)));
    let give_up = Instant::now() + PATIENCE;
    for key in [AFTER_CALL, IN_CALL, LATE] {
        while turn(key).status != TurnStatus::Completed {
            assert!(Instant::now() < give_up, "{key}: {:?}", turn(key));
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    let mut noted: Vec<&str> = notes.lines().collect();
    noted.sort_unstable();
    assert_eq!(noted, ["desk", "kitchen", "late"], "each call ran once");
    // One more request for each that had called, and two for the one that hadn't begun.
    assert_eq!(model.1.lock().unwrap().len(), 4);
    let told = |session| store.session_history_blob(session).unwrap().unwrap();
    let whole = "cut nothing off";
    let cut = "You were cut off";
    assert!(told("desk").contains(whole) && !told("desk").contains(cut));
    assert!(told("kitchen").contains(cut) && !told("kitchen").contains(whole));
    assert!(told("kitchen").contains("it may or may not have finished"));
    let moved = "You moved from ouro-v2 ";
    assert!(told("kitchen").contains(&format!("{moved}v2-0.0.1 to")));
    assert!(!told("desk").contains(moved));
    assert!(!told("late").contains(cut) && !told("late").contains(whole));
}

#[cfg(unix)]
/// Re-entered by the test below: a daemon asked to let go in the middle of a chat turn's call.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_lets_go_of_a_chat() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    // A failed check must end it: a call that never returns would keep it for ever.
    std::panic::set_hook(Box::new(|why| {
        eprintln!("{why}");
        std::process::exit(101);
    }));
    let root = Path::new(line.trim());
    let tool = GatedNote::new(root);
    let gate = Arc::clone(&tool.1);
    let model = Arc::new(NoteModel(Arc::new(Stuck(None)), Mutex::default()));
    let (daemon, host, sense, outbox, _) =
        connected_with(root, Arc::new(tool), model.clone(), NOON, None);
    let config = ControlConfig::default();
    let server = ControlServer::start(daemon, model, Some(host), config).unwrap();
    say(&sense, "m1", "note it", NOON);
    in_call(&gate, 1);
    std::thread::scope(|s| {
        let letting = s.spawn(|| server.client().let_go(PATIENCE).unwrap());
        while !server.is_letting_go() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!letting.is_finished(), "it waits for the call");
        // Another message comes while it does. It is taken in, and nothing answers it here.
        say(&sense, "m2", "and the red one", NOON + MIN);
        // This process ends once the first turn has left, so the message has to be saved by then.
        let store = ArcStore::open_bundle(root).unwrap();
        let give_up = Instant::now() + PATIENCE;
        while store
            .turn_attempt("imessage:imessage:m2")
            .unwrap()
            .is_none()
        {
            assert!(Instant::now() < give_up, "the message was never taken in");
            std::thread::sleep(Duration::from_millis(5));
        }
        open(&gate);
        let mut said = letting.join().unwrap();
        said["sent"] = json!(outbox.0.lock().unwrap().len());
        println!("{LET_GO_SAID}{said}");
        std::process::exit(0);
    });
}

#[cfg(unix)]
#[test]
fn a_chat_turn_that_was_let_go_is_answered_once_by_the_next_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let said = let_go_by(
        "restart_resumes_turns::daemon_that_lets_go_of_a_chat",
        &root,
    );
    assert_eq!((&said["still"], &said["sent"]), (&json!(0), &json!(0)));

    let alive = Arc::new(Stuck(None));
    let model = Arc::new(NoteModel(Arc::clone(&alive), Mutex::default()));
    let (host, sense, outbox, _) = chatting(&root, alive, model, NOON + 2 * MIN);
    let store = ArcStore::open_bundle(&root).unwrap();
    let done = |id: &str| {
        let turn = store
            .turn_attempt(&format!("imessage:imessage:{id}"))
            .unwrap();
        turn.is_some_and(|t| t.status == TurnStatus::Completed)
    };
    let give_up = Instant::now() + PATIENCE;
    while !(done("m1") && done("m2")) {
        assert!(Instant::now() < give_up, "a message was never answered");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(host.wait_idle(PATIENCE));
    let answers = outbox.0.lock().unwrap().clone();
    assert!(
        (1..=2).contains(&answers.len()) && answers.iter().all(|a| a == REPLY),
        "one answer for each message at most: {answers:?}"
    );
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    assert_eq!(notes.lines().count(), 1, "its call ran once");
    sense.shutdown();
    host.shutdown();
}

#[cfg(unix)]
/// Asks for two notes in one step, then replies.
struct TwoNotes(NoteModel);

#[cfg(unix)]
impl ModelExecutor for TwoNotes {
    fn complete(&self, req: &ModelRequest, on: &CancelToken) -> Result<ModelStream, ModelError> {
        if req.messages.iter().any(Message::has_tool_use) {
            return self.0.complete(req, on);
        }
        let note = |id| ModelEvent::Block(ContentBlock::tool_use(id, "note", json!({})));
        let stop = ModelEvent::Stop(StopReason::ToolUse);
        let events = [note("call_0"), note("call_1"), stop];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

#[cfg(unix)]
/// Notes what it is told, answers the first call with an image, and never returns from the second.
struct HangsSecond(NoteTool, Arc<Stuck>);

#[cfg(unix)]
impl ToolExecutor for HangsSecond {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.0.descriptors()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let mut done = self.0.execute(call, ctx);
        if call.id == "call_1" {
            self.1.stay();
        }
        done.media = vec![ContentBlock::media(
            "data:image/png;base64,iVBORw0KGgo=",
            "image/png",
            None,
        )];
        done
    }
}

#[cfg(unix)]
/// Re-entered by the test below: a daemon that ends in the second call of a turn's step.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_in_a_second_call() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let root = Path::new(line.trim());
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let free = || Arc::new(Stuck(None));
    let tool = HangsSecond(NoteTool(root.join("notes.txt"), free()), Arc::clone(&stuck));
    let daemon = Arc::new(Daemon::open(root).unwrap().with_tools(Box::new(tool)));
    let model = Arc::new(TwoNotes(NoteModel(free(), Mutex::default())));
    let server = ControlServer::start(daemon, model, None, ControlConfig::default()).unwrap();
    std::thread::scope(|s| {
        s.spawn(|| ask(&server, AFTER_CALL));
        stuck.wait_for(1);
        println!("{LET_GO_SAID}null");
        std::process::exit(0);
    });
}

#[cfg(unix)]
#[test]
fn a_call_that_ended_keeps_its_result_when_the_daemon_dies_in_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let_go_by(
        "restart_resumes_turns::daemon_that_dies_in_a_second_call",
        &root,
    );
    let store = ArcStore::open_bundle(&root).unwrap();
    let kept = store.kept_call_results(AFTER_CALL).unwrap();
    assert_eq!(kept.len(), 1);
    // By name, as saved history has it: the bytes are in a file.
    let image = kept[0].to_string();
    assert!(image.contains("\"session-media:"), "{image}");

    let (_daemon, model, _server) = start(&root, Arc::new(Stuck(None)));
    started_until(&store, &[AFTER_CALL], TurnStatus::Completed);
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    assert_eq!(notes.lines().count(), 2, "each call ran once");
    assert_eq!(model.1.lock().unwrap().len(), 1);
    let saved = store.session_history_blob("desk").unwrap().unwrap();
    assert!(saved.contains("noted by call_0"), "{saved}");
    let unknown = "it may or may not have finished";
    assert_eq!(saved.matches(unknown).count(), 1, "{saved}");
    assert!(store.kept_call_results(AFTER_CALL).unwrap().is_empty());
}

/// When the message below comes in.
const NOON: u64 = 1_798_113_600_000;
const MIN: u64 = 60_000;
const CHAT: &str = "imessage:imessage:m1";

const SAM_MAIL: &str = "sam@example.com";

/// Takes what the agent sends, except [`LOST`], at the clock's time.
struct Outbox(Mutex<Vec<String>>, Arc<ManualClock>);

/// What a chat never confirms.
const LOST: &str = "never confirmed";

impl SenseHandler for Outbox {
    fn outbound(&self, sent: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if sent.text == LOST {
            return Err(RpcError::new(-1, "no answer"));
        }
        let mut went = self.0.lock().unwrap();
        went.push(sent.text);
        Ok(DeliveryReceipt {
            external_message_id: format!("sent-{}", went.len()),
            delivered_at: self.1.now_ms(),
            other_message_ids: vec![],
        })
    }
}

/// A daemon on `root` whose chat sense is connected, at `now`.
fn chatting(
    root: &Path,
    stuck: Arc<Stuck>,
    model: Arc<dyn ModelExecutor>,
    now: u64,
) -> (Host, SenseClient, Arc<Outbox>, Arc<ManualClock>) {
    let (_, host, sense, outbox, clock) = connected(root, stuck, model, now);
    (host, sense, outbox, clock)
}

/// [`chatting`], with the daemon itself.
fn connected(
    root: &Path,
    stuck: Arc<Stuck>,
    model: Arc<dyn ModelExecutor>,
    now: u64,
) -> (
    Arc<Daemon>,
    Host,
    SenseClient,
    Arc<Outbox>,
    Arc<ManualClock>,
) {
    let tool = Arc::new(NoteTool(root.join("notes.txt"), stuck));
    connected_with(root, tool, model, now, None)
}

/// [`connected`], with `tools`, and a chat turn that dies after `stall` instead of three minutes,
/// or twice that in one step of getting ready.
fn connected_with(
    root: &Path,
    tools: Arc<dyn ToolExecutor>,
    model: Arc<dyn ModelExecutor>,
    now: u64,
    stall: Option<Duration>,
) -> (
    Arc<Daemon>,
    Host,
    SenseClient,
    Arc<Outbox>,
    Arc<ManualClock>,
) {
    connected_in("imessage", root, tools, model, now, stall)
}

/// [`chatting`] at noon, with a model that takes its own second looks.
fn looking(
    root: &Path,
    model: Arc<dyn ModelExecutor>,
) -> (Host, SenseClient, Arc<Outbox>, Arc<ManualClock>) {
    let tool = Arc::new(NoteTool(root.join("notes.txt"), Arc::new(Stuck(None))));
    let (_, host, sense, outbox, clock) = connected_as("imessage", root, tool, model, NOON, None);
    (host, sense, outbox, clock)
}

/// [`connected_with`], in `sense`.
fn connected_in(
    sense: &str,
    root: &Path,
    tools: Arc<dyn ToolExecutor>,
    model: Arc<dyn ModelExecutor>,
    now: u64,
    stall: Option<Duration>,
) -> (
    Arc<Daemon>,
    Host,
    SenseClient,
    Arc<Outbox>,
    Arc<ManualClock>,
) {
    connected_as(sense, root, tools, Arc::new(QuietLooks(model)), now, stall)
}

/// [`connected_in`], whose model is asked for second looks too.
fn connected_as(
    sense: &str,
    root: &Path,
    tools: Arc<dyn ToolExecutor>,
    model: Arc<dyn ModelExecutor>,
    now: u64,
    stall: Option<Duration>,
) -> (
    Arc<Daemon>,
    Host,
    SenseClient,
    Arc<Outbox>,
    Arc<ManualClock>,
) {
    let clock = Arc::new(ManualClock::new(now));
    let daemon = Daemon::open(root).unwrap().with_extra_tools(tools);
    let daemon = Arc::new(daemon.with_clock(Arc::clone(&clock) as Arc<dyn Clock>));
    let mut config = host_config_from_daemon(&daemon, vec![]);
    config.typing_renew_ms = 20;
    if let Some(stall) = stall {
        config.stall_ms = stall.as_millis() as u64;
        config.ready_stall_ms = 2 * config.stall_ms;
    }
    let host = Host::new(HostParts {
        config,
        store: daemon.arc_store().unwrap(),
        friends: Arc::new(BundleFriends::new(root)),
        runner: Arc::new(DaemonTurnRunner::new(
            Arc::clone(&daemon),
            model,
            LaneName::Outward,
        )),
        clock: daemon.clock(),
        telemetry: Arc::new(MemorySink::default()),
    });
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(root, sense).unwrap();
    let (outbox, serving) = (
        Arc::new(Outbox(Mutex::default(), Arc::clone(&clock))),
        host.clone(),
    );
    let connector = move || -> std::io::Result<Connection> {
        let (sense, end) = duplex();
        let serving = serving.clone();
        std::thread::spawn(move || serving.serve_connection(end));
        Ok(sense)
    };
    let sense = SenseClient::start(
        ClientConfig::new(sense, &token, Capabilities::default()),
        Arc::new(connector),
        Arc::clone(&outbox) as Arc<dyn SenseHandler>,
        Arc::new(NullSink),
    );
    assert!(sense.wait_connected(PATIENCE));
    (daemon, host, sense, outbox, clock)
}

/// Sam sends `text` at `sent_at`.
fn say(sense: &SenseClient, id: &str, text: &str, sent_at: u64) {
    say_with(sense, id, text, sent_at, json!({"message_id": id}));
}

/// [`say`], with what else the sense says of it.
fn say_with(sense: &SenseClient, id: &str, text: &str, sent_at: u64, meta: Value) {
    say_as(sense, ["imessage", "+15550100100"], id, text, sent_at, meta);
}

/// [`say_with`], in the sense and from the address in `from`.
fn say_as(sense: &SenseClient, from: [&str; 2], id: &str, text: &str, sent_at: u64, meta: Value) {
    let message = json!({"idempotency_key": id, "transport": from[0],
        "conversation_id": "sam", "sender_external_id": from[1], "sent_at": sent_at,
        "transport_meta": meta,
        "content_blocks": [{"kind": "text", "text": text}], "attachments": []});
    let message = serde_json::from_value(message).unwrap();
    assert!(sense.send_inbound(&message).unwrap().accepted);
}

/// A bundle whose agent chats with Sam.
fn chat_bundle(dir: &Path) -> PathBuf {
    let root = bundle(dir);
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "companion", "outward": lane, "inner": lane,
        "senses": {"imessage": {"enabled": true}, "mail": {"enabled": true, "trust_ceiling": "family"}}});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    let sam = json!({"id": "sam", "name": "Sam", "kind": "human", "trustLevel": "family",
        "externalIds": [{"provider": "imessage", "externalId": "+15550100100"},
            {"provider": "mail", "externalId": SAM_MAIL}]});
    std::fs::create_dir_all(root.join("friends")).unwrap();
    std::fs::write(root.join("friends/sam.json"), sam.to_string()).unwrap();
    root
}

/// Runs the helper `named` on `root` in a process of its own, and kills it once it is stuck.
fn killed_once_stuck(named: &str, root: &Path) {
    let mut dying = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", named, "--nocapture"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(dying.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
    let mut lines = BufReader::new(dying.stdout.take().unwrap()).lines();
    assert!(lines.any(|line| line.unwrap().contains(STUCK)));
    dying.kill().unwrap();
    dying.wait().unwrap();
}

/// Re-entered by the test below: a daemon killed 43 minutes into a chat turn.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_in_a_long_chat_turn() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let root = Path::new(line.trim());
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let model = Arc::new(NoteModel(Arc::clone(&stuck), Mutex::default()));
    let (_host, sense, _outbox, clock) = chatting(root, Arc::clone(&stuck), model, NOON);
    say(&sense, "m1", "note it", NOON);
    stuck.wait_for(1);
    clock.advance(43 * MIN);
    let store = ArcStore::open_bundle(root).unwrap();
    let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
    let give_up = Instant::now() + PATIENCE;
    while store.find_payload(sql, &[CHAT]).unwrap().unwrap()["alive_ms"] != NOON + 43 * MIN {
        assert!(Instant::now() < give_up, "never noted that it still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("{STUCK}");
    std::thread::sleep(PATIENCE);
}

#[test]
fn a_long_chat_turn_goes_on_after_a_restart_unless_it_stopped_long_ago() {
    // One given up still gets its message answered, by the turn that answers what a chat is owed.
    for (down, status) in [
        (MIN, TurnStatus::Completed),
        (31 * MIN, TurnStatus::Abandoned),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = chat_bundle(dir.path());
        killed_once_stuck(
            "restart_resumes_turns::daemon_that_dies_in_a_long_chat_turn",
            &root,
        );
        let store = ArcStore::open_bundle(&root).unwrap();
        let turn = || store.turn_attempt(CHAT).unwrap().unwrap();
        assert_eq!(turn().status, TurnStatus::Running);

        let now = NOON + 43 * MIN + down;
        let alive = Arc::new(Stuck(None));
        let model = Arc::new(NoteModel(Arc::clone(&alive), Mutex::default()));
        let (host, sense, outbox, _) = chatting(&root, alive, model, now);
        let give_up = Instant::now() + PATIENCE;
        while outbox.0.lock().unwrap().is_empty() {
            assert!(Instant::now() < give_up, "never answered: {:?}", turn());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(host.wait_idle(PATIENCE));
        assert_eq!(turn().status, status, "{:?}", turn());
        assert_eq!(*outbox.0.lock().unwrap(), [REPLY]);
        let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
        assert_eq!(notes.lines().count(), 1, "its call ran once");
        sense.shutdown();
        host.shutdown();
    }
}

/// Calls `note` twice, then replies, each once it is let on. A stuck one stays in the model after
/// its first call.
struct TwoStepModel {
    stuck: Arc<Stuck>,
    /// The tool it calls first, and `note` after it.
    first: &'static str,
    /// How many of its requests may go on.
    go: Mutex<usize>,
    going: Condvar,
    asked: Mutex<Vec<Vec<Message>>>,
}

impl TwoStepModel {
    fn new(stuck: Arc<Stuck>) -> Arc<Self> {
        let go = if stuck.0.is_some() { 0 } else { usize::MAX };
        Self::letting_on(stuck, "note", go)
    }

    /// Nothing gets stuck, and each request waits for [`Self::let_on`].
    fn holding(first: &'static str) -> Arc<Self> {
        Self::letting_on(Arc::new(Stuck(None)), first, 0)
    }

    fn letting_on(stuck: Arc<Stuck>, first: &'static str, go: usize) -> Arc<Self> {
        Arc::new(Self {
            stuck,
            first,
            go: Mutex::new(go),
            going: Condvar::new(),
            asked: Mutex::default(),
        })
    }

    fn let_on(&self, requests: usize) {
        *self.go.lock().unwrap() = requests;
        self.going.notify_all();
    }
}

impl ModelExecutor for TwoStepModel {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let nth = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(req.messages.clone());
            asked.len()
        };
        let calls = req.messages.iter().filter(|m| m.has_tool_use()).count();
        if calls == 1 {
            self.stuck.stay();
        }
        let going = self.go.lock().unwrap();
        drop(self.going.wait_while(going, |go| *go < nth).unwrap());
        let events = if calls == 2 {
            vec![
                ModelEvent::TextDelta(REPLY.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        } else {
            let id = format!("call_{calls}");
            let tool = if calls == 0 { self.first } else { "note" };
            vec![
                ModelEvent::Block(ContentBlock::tool_use(id, tool, json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

const READ: [&str; 2] = ["and the red one too", "it is by the door"];
const UNREAD: &str = "what about the blue one";

/// Re-entered by the test below: a daemon killed in a chat turn that has read two more messages,
/// and not yet a third.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_after_reading_more_messages() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let root = Path::new(line.trim());
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let model = TwoStepModel::new(Arc::clone(&stuck));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_host, sense, _outbox, _clock) = chatting(root, Arc::clone(&stuck), brain, NOON);
    say(&sense, "m1", "note it", NOON);
    let give_up = Instant::now() + PATIENCE;
    while model.asked.lock().unwrap().is_empty() {
        assert!(Instant::now() < give_up, "the turn never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    say(&sense, "m2", READ[0], NOON);
    say(&sense, "m3", READ[1], NOON);
    model.let_on(1);
    stuck.wait_for(1);
    say(&sense, "m4", UNREAD, NOON);
    println!("{STUCK}");
    std::thread::sleep(PATIENCE);
}

/// Every message a cut-off chat turn had read while it worked came to it again as if it were new,
/// and none said when it was sent (ouroboros#3554).
#[test]
fn a_chat_turn_reads_no_message_twice_after_a_restart_and_hears_how_old_the_others_are() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    killed_once_stuck(
        "restart_resumes_turns::daemon_that_dies_after_reading_more_messages",
        &root,
    );
    // Inspect the real checkpoint before another daemon can repair the joins.
    let store = ArcStore::open_bundle(&root).unwrap();
    let keys = ["m1", "m2", "m3", "m4"].map(|m| format!("imessage:imessage:{m}"));
    let saved = store.session_history_blob("imessage:sam").unwrap().unwrap();
    for (key, words) in keys[1..3].iter().zip(READ) {
        assert_eq!(saved.matches(words).count(), 1);
        assert_eq!(store.joined_turn(key).unwrap().as_deref(), Some(CHAT));
    }
    assert!(!saved.contains(UNREAD));
    assert_eq!(store.joined_turn(&keys[3]).unwrap(), None);

    let alive = Arc::new(Stuck(None));
    let model = TwoStepModel::new(Arc::clone(&alive));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, outbox, _) = chatting(&root, alive, brain, NOON + 6 * MIN);
    until_over(&store, &keys.each_ref().map(String::as_str));
    assert!(host.wait_idle(PATIENCE));
    let asked = model.asked.lock().unwrap();
    let last = serde_json::to_string(asked.last().unwrap()).unwrap();
    for read in READ {
        assert_eq!(last.matches(read).count(), 1, "{read}: {last}");
    }
    assert_eq!(last.matches(UNREAD).count(), 1, "{last}");
    assert!(
        last.contains("[Sent 6 min ago]\\n[message m4, reply_to: ")
            && last.contains(&format!("}}]\\n{UNREAD}")),
        "{last}"
    );
    assert!(
        last.contains("Sam has waited 6 min for your reply"),
        "{last}"
    );
    assert_eq!(*outbox.0.lock().unwrap(), [REPLY]);
    sense.shutdown();
    host.shutdown();
}

const ANSWER: &str = "it is noted";

/// Answers with `send_message`, then calls `note`, where a stuck one stays, then rests.
struct AnsweringModel {
    stuck: Arc<Stuck>,
    asked: Mutex<Vec<Vec<Message>>>,
}

impl AnsweringModel {
    fn new(stuck: Arc<Stuck>) -> Arc<Self> {
        let asked = Mutex::default();
        Arc::new(Self { stuck, asked })
    }
}

impl ModelExecutor for AnsweringModel {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.asked.lock().unwrap().push(req.messages.clone());
        let calls = req.messages.iter().filter(|m| m.has_tool_use()).count();
        let to = json!({"sense": "imessage", "conversation_id": "sam", "text": ANSWER});
        let call = |name: &str, input: Value| {
            vec![
                ModelEvent::Block(ContentBlock::tool_use(format!("call_{calls}"), name, input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        };
        let events = match calls {
            0 => call("send_message", to),
            1 => {
                self.stuck.stay();
                call("note", json!({}))
            }
            _ => vec![
                ModelEvent::TextDelta("NO_REPLY".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Re-entered by the test below: a daemon killed after it answered the message its turn opened
/// with, and before it read one sent four minutes later.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_after_answering() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let root = Path::new(line.trim());
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let brain = AnsweringModel::new(Arc::clone(&stuck)) as Arc<dyn ModelExecutor>;
    let (_host, sense, outbox, clock) = chatting(root, Arc::clone(&stuck), brain, NOON);
    say(&sense, "m1", "note it", NOON);
    stuck.wait_for(1);
    assert_eq!(*outbox.0.lock().unwrap(), [ANSWER]);
    clock.advance(4 * MIN);
    say(&sense, "m2", UNREAD, NOON + 4 * MIN);
    println!("{STUCK}");
    std::thread::sleep(PATIENCE);
}

/// After a restart the wait counted from noon, though that message had its answer (ouroboros#3554).
#[test]
fn a_chat_turn_that_goes_on_counts_the_wait_from_the_message_not_answered_yet() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    killed_once_stuck(
        "restart_resumes_turns::daemon_that_dies_after_answering",
        &root,
    );
    let alive = Arc::new(Stuck(None));
    let model = AnsweringModel::new(Arc::clone(&alive));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, outbox, _) = chatting(&root, alive, brain, NOON + 6 * MIN);
    let store = ArcStore::open_bundle(&root).unwrap();
    until_over(&store, &[CHAT, "imessage:imessage:m2"]);
    assert!(host.wait_idle(PATIENCE));
    let asked = model.asked.lock().unwrap();
    let last = serde_json::to_string(asked.last().unwrap()).unwrap();
    assert!(
        last.contains("[Sam has waited 2 min for your reply; you last wrote to them 6 min ago."),
        "{last}"
    );
    assert_eq!(last.matches("Sam has waited").count(), 2, "{last}");
    assert!(outbox.0.lock().unwrap().is_empty(), "nothing is sent twice");
    sense.shutdown();
    host.shutdown();
}

/// The friends server of a test's bundle: keeps the events it is told of in a file beside it.
struct Listener;

/// The first friends that counts what is owed by what it was told.
const TAKES_LATE: &str = "@ouro.bot/friends@0.1.0-alpha.62";

/// How long it takes to hear something when a test makes it `slow`, and to answer `perceive` when
/// one makes it `slow-picture`.
const SLOW_TO_HEAR: Duration = Duration::from_millis(300);

impl ServerBackend for Listener {
    fn server_info(&self) -> (String, String) {
        // As every alpha does, unless the test has another server stand in front of it.
        match std::fs::read_to_string("proxy") {
            Ok(name) => (name, "1.0.0".into()),
            Err(_) => ("friends-mcp-server".into(), "0.1.0".into()),
        }
    }

    fn tools(&self) -> Vec<ToolSpec> {
        let tool = |name: &str, schema| ToolSpec::new(name, "Hears.", schema);
        let any = json!({"type": "object"});
        let mut roster = any.clone();
        // A friends that can't replace a roster would raise strangers' trust instead.
        if !Path::new("old-friends").exists() {
            roster["properties"] = json!({"replaceMembers": {"type": "boolean"}});
        }
        vec![
            tool("observe", any.clone()),
            tool("perceive", any),
            tool("upsert_group", roster),
        ]
    }

    fn call_tool(&self, name: &str, args: Value, _: &CallContext) -> ToolCallResult {
        if name == "upsert_group" {
            std::fs::write("roster.json", args.to_string()).unwrap();
            return ToolCallResult::text("{}");
        }
        if name == "perceive" {
            if Path::new("slow-picture").exists() {
                std::thread::sleep(SLOW_TO_HEAR);
            }
            // As friends counts it: what people said since the agent last did. Up to alpha.61 that
            // goes by time, or when it was heard for an event without one; then by what was told.
            let heard = std::fs::read_to_string("heard.jsonl").unwrap_or_default();
            let mut events = finished_events(&heard);
            let time = |event: &Value| {
                let at = event["at"].as_str().or(event["heard"].as_str());
                at.unwrap().to_string()
            };
            let started = std::fs::read_to_string("version").unwrap_or_default();
            if started.trim() != TAKES_LATE {
                events.sort_by_key(time);
            }
            let mut owed = Vec::new();
            for event in &events {
                match event["from"].as_str() {
                    Some("agent") => owed.clear(),
                    _ => owed.push(event["messageId"].as_str().unwrap().to_string()),
                }
            }
            if let Ok(picture) = std::fs::read_to_string("picture.json") {
                assert_eq!(args["parts"], json!(true));
                return ToolCallResult::text(picture);
            }
            if Path::new("quotes").exists() {
                return ToolCallResult::text(quoted(&events).to_string());
            }
            let text = format!("owed by you: {owed:?}");
            return ToolCallResult::text(json!({ "text": text }).to_string());
        }
        if Path::new("slow").exists() {
            std::thread::sleep(SLOW_TO_HEAR);
        }
        let before = std::fs::read_to_string("heard.jsonl").unwrap_or_default();
        let mut heard = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("heard.jsonl")
            .unwrap();
        let now = std::time::SystemTime::now();
        let now = now.duration_since(std::time::UNIX_EPOCH).unwrap();
        let now = ouro_daemon::format_utc_iso8601(now.as_millis() as u64);
        for event in args["events"].as_array().unwrap() {
            let mut event = event.clone();
            event["heard"] = json!(now);
            // A message it has by its id is one it was told of before a restart.
            let id = event["messageId"].as_str().map(|id| format!("{id:?}"));
            if !id.is_some_and(|id| before.contains(&id)) {
                // In one write, so that a test reading along never meets half a line.
                heard.write_all(format!("{event}\n").as_bytes()).unwrap();
            }
        }
        ToolCallResult::text("{}")
    }
}

/// What friends says of a room where the agent wrote nothing, as the newest of its `events`
/// comes: each message quoted, and how old it is.
fn quoted(events: &[Value]) -> Value {
    let at = |event: &Value| ouro_arc::parse_iso8601_utc_ms(event["at"].as_str().unwrap()).unwrap();
    let now = events.iter().map(at).max().unwrap();
    let owed = events
        .iter()
        .map(|event| json!({"quote": event["text"], "ageSeconds": (now - at(event)) / 1_000}));
    let owed: Vec<Value> = owed.collect();
    let said = owed.iter().map(|o| {
        let (quote, age) = (o["quote"].as_str().unwrap(), &o["ageSeconds"]);
        format!("Sam wrote to you {age}s ago (\"{quote}\")")
    });
    let text = format!("Now: owed by you: {}.", said.collect::<Vec<_>>().join("; "));
    json!({"text": text, "now": {"owed": owed}})
}

#[test]
#[ignore = "child-process helper; the friends server of the test below"]
fn serve_friends() {
    println!();
    let server = McpServer::new(Arc::new(Listener));
    serve_stdio(&server, std::io::stdin(), std::io::stdout()).unwrap();
}

/// Gives `root` a friends server, and returns what it heard so far: who from, the message's id and
/// its text.
fn listened(root: &Path) -> impl Fn() -> Vec<(String, String, String)> + use<> {
    let path = root.join("agent.json");
    let mut agent: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    agent["mcpServers"] = json!({"friends": {
        "command": std::env::current_exe().unwrap(),
        "args": ["--ignored", "--exact", "restart_resumes_turns::serve_friends", "--nocapture"],
    }});
    std::fs::write(&path, agent.to_string()).unwrap();
    let heard = root.join("heard.jsonl");
    move || {
        let heard = std::fs::read_to_string(&heard).unwrap_or_default();
        // The server may be halfway through writing the last line.
        let whole = heard.rfind('\n').map_or("", |end| &heard[..end]);
        let heard = whole.lines().map(|line| {
            let event: Value = serde_json::from_str(line).unwrap();
            let part = |name: &str| event[name].as_str().unwrap_or_default().to_string();
            (part("from"), part("messageId"), part("text"))
        });
        heard.collect()
    }
}

/// [`listened`], its friends server started as npm's `version` of it.
#[cfg(unix)]
fn listened_on(root: &Path, version: &str) -> impl Fn() -> Vec<(String, String, String)> + use<> {
    use std::os::unix::fs::PermissionsExt;
    let heard = listened(root);
    let path = root.join("agent.json");
    let mut agent: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let friends = &mut agent["mcpServers"]["friends"];
    let mut serve = format!("exec {}", friends["command"]);
    for arg in friends["args"].as_array().unwrap() {
        serve += &format!(" {arg}");
    }
    let npx = root.join("npx");
    let script = format!("#!/bin/sh\necho \"$2\" > version\n{serve}\n");
    std::fs::write(&npx, script).unwrap();
    std::fs::set_permissions(&npx, std::fs::Permissions::from_mode(0o700)).unwrap();
    *friends = json!({"command": "npx", "env": {"PATH": format!("{}:/usr/bin:/bin", root.display())},
        "args": ["-y", format!("@ouro.bot/friends@{version}"), "--dir", "friends"]});
    std::fs::write(&path, agent.to_string()).unwrap();
    heard
}

/// friends heard only the message a chat turn opened with, and none that joined it while it ran
/// (ouroboros#3570).
#[test]
fn friends_hears_each_message_a_running_turn_reads_as_it_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let heard = listened(&root);
    let sam = |id: &str, text: &str| ("sam".to_string(), id.to_string(), text.to_string());
    let mut expected = vec![sam("m1", "note it"), sam("m2", READ[0]), sam("m3", READ[1])];

    let model = TwoStepModel::holding("note");
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, _outbox, _) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
    let give_up = Instant::now() + PATIENCE;
    let until = |what: &str, done: &dyn Fn() -> bool| {
        while !done() {
            assert!(Instant::now() < give_up, "{what}: {:?}", heard());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    say(&sense, "m1", "note it", NOON);
    until("the turn never started", &|| {
        model.asked.lock().unwrap().len() == 1
    });
    say(&sense, "m2", READ[0], NOON);
    say(&sense, "m3", READ[1], NOON);
    model.let_on(1);
    until("not heard while the turn runs", &|| heard().len() == 3);
    assert_eq!(heard(), expected);
    model.let_on(3);
    assert!(host.wait_idle(PATIENCE));
    expected.push(("agent".into(), "sent-1".into(), REPLY.into()));
    assert_eq!(heard(), expected);
    sense.shutdown();
    host.shutdown();
}

/// A turn held up by its friends server says so, rather than blaming what else its host does.
#[test]
fn waiting_for_friends_before_a_turn_is_measured_as_that() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let _heard = listened(&root);
    std::fs::write(root.join("slow"), "").unwrap();
    let quiet = Script::new(vec![], Ok("NO_REPLY"));
    let (daemon, host, sense, _outbox, _) = connected(&root, Arc::new(Stuck(None)), quiet, NOON);
    say(&sense, "m1", "note it", NOON);
    until("no turn", &root, || {
        let told = daemon.telemetry();
        told.iter().any(|event| event.name == "turn_preparation")
    });
    let told = daemon.telemetry();
    let ready = told.iter().find(|event| event.name == "turn_preparation");
    let attrs = &ready.unwrap().attrs;
    let part = |name: &str| attrs["phases_ms"][name].as_u64().unwrap();
    assert!(part("friends") >= 300, "{attrs:?}");
    assert!(
        part("host") + part("friends") <= attrs["elapsed_ms"].as_u64().unwrap(),
        "counted twice: {attrs:?}"
    );
    assert!(host.wait_idle(PATIENCE));
    sense.shutdown();
    host.shutdown();
}

/// A turn told late who wrote says which part of that took the time (ouroboros#6635).
#[test]
fn a_slow_picture_of_the_room_is_measured_as_that_part_of_what_a_turn_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let _heard = listened(&root);
    std::fs::write(root.join("slow-picture"), "").unwrap();
    let quiet = Script::new(vec![], Ok("NO_REPLY"));
    let (daemon, host, sense, _outbox, _) = connected(&root, Arc::new(Stuck(None)), quiet, NOON);
    say(&sense, "m1", "note it", NOON);
    until("no turn", &root, || {
        let told = daemon.telemetry();
        told.iter().any(|event| event.name == "turn_preparation")
    });
    let told = daemon.telemetry();
    let ready = told.iter().find(|event| event.name == "turn_preparation");
    let attrs = &ready.unwrap().attrs;
    let parts = attrs["evidence_parts"].as_object().unwrap();
    let part = |name: &str| parts[name].as_u64().unwrap();
    let slow = SLOW_TO_HEAR.as_millis() as u64;
    assert!(part("picture_ms") >= slow, "{attrs:?}");
    // The others are looked up beside the steps before it.
    let names = ["owed_ms", "sends_ms", "limits_ms"];
    let all: u64 = names.iter().map(|name| part(name)).sum();
    assert!(
        all <= attrs["phases_ms"]["evidence"].as_u64().unwrap(),
        "counted twice: {attrs:?}"
    );
    assert!(host.wait_idle(PATIENCE));
    sense.shutdown();
    host.shutdown();
}

/// Re-entered by the test below: a daemon killed in a chat turn once friends has heard the two
/// messages it read, whose sense gave them no id.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_after_telling_of_messages_without_ids() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let root = Path::new(line.trim());
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let model = TwoStepModel::new(Arc::clone(&stuck));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_host, sense, _outbox, _clock) = chatting(root, Arc::clone(&stuck), brain, NOON);
    say_with(&sense, "m1", "note it", NOON, json!({}));
    until("the turn never started", root, || {
        model.asked.lock().unwrap().len() == 1
    });
    say_with(&sense, "m2", READ[0], NOON, json!({}));
    model.let_on(1);
    stuck.wait_for(1);
    until("not told", root, || kept(root).len() == 2);
    println!("{STUCK}");
    std::thread::sleep(PATIENCE);
}

/// friends knows a message it has by its id, so one told again after a restart needs the same one.
#[test]
fn a_message_whose_sense_gives_no_id_is_told_again_under_the_same_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let heard = listened(&root);
    let sams = || {
        let heard = heard().into_iter().filter(|(from, ..)| from == "sam");
        heard.map(|(_, id, text)| [id, text]).collect::<Vec<_>>()
    };
    killed_once_stuck(
        "restart_resumes_turns::daemon_that_dies_after_telling_of_messages_without_ids",
        &root,
    );
    let first = sams();
    let told = [[CHAT, "note it"], ["imessage:imessage:m2", READ[0]]];
    assert_eq!(first, told.map(|said| said.map(str::to_string)));

    // friends keeps one of each id: with none kept, it shows what it is told now.
    std::fs::write(root.join("heard.jsonl"), "").unwrap();
    let alive = Arc::new(Stuck(None));
    let brain = TwoStepModel::new(Arc::clone(&alive)) as Arc<dyn ModelExecutor>;
    let (host, sense, _outbox, _) = chatting(&root, alive, brain, NOON + MIN);
    until_over(&ArcStore::open_bundle(&root).unwrap(), &[CHAT]);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(sams(), first);
    sense.shutdown();
    host.shutdown();
}

/// Re-entered by the test below: a daemon killed in a chat turn that read one message, wrote, and
/// only then read another, sent before it wrote.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_after_reading_a_message_late() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let root = Path::new(line.trim());
    let note = || vec![("note", json!({}))];
    let steps = vec![note(), vec![sends("sam", ANSWER)], note()];
    let model = Script::new(steps, Ok("NO_REPLY"));
    model.let_on(0);
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_host, sense, outbox, clock) = chatting(root, Arc::new(Stuck(None)), brain, NOON);
    let asked = |requests: usize| {
        until("the turn stopped", root, || {
            model.asked.load(Ordering::SeqCst) == requests
        });
        clock.advance(MIN);
    };
    say(&sense, "m1", "note it", NOON);
    asked(1);
    say(&sense, "m2", READ[0], NOON + MIN);
    model.let_on(1);
    asked(2);
    model.let_on(2);
    asked(3);
    assert_eq!(*outbox.0.lock().unwrap(), [ANSWER]);
    say(&sense, "m3", UNREAD, NOON + MIN);
    model.let_on(3);
    asked(4);
    println!("{STUCK}");
    std::thread::sleep(PATIENCE);
}

/// friends goes by the order it is told. A turn that went on after a restart told it all it had read
/// and then what it had written, so what it read last looked answered (ouroboros#3981).
#[test]
#[cfg(unix)]
fn a_message_read_after_the_answer_is_still_owed_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let heard = listened_on(&root, "0.1.0-alpha.62");
    killed_once_stuck(
        "restart_resumes_turns::daemon_that_dies_after_reading_a_message_late",
        &root,
    );
    // As when friends was down until the restart.
    let path = root.join("heard.jsonl");
    std::fs::write(&path, "").unwrap();

    let model = Script::new(vec![], Ok("NO_REPLY"));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let alive = Arc::new(Stuck(None));
    let (host, sense, _outbox, _) = chatting(&root, alive, brain, NOON + 6 * MIN);
    until_over(&ArcStore::open_bundle(&root).unwrap(), &[CHAT]);
    assert!(host.wait_idle(PATIENCE));
    let heard = heard();
    let heard: Vec<_> = heard.iter().map(|(_, id, _)| id.as_str()).collect();
    assert_eq!(heard[..4], ["m1", "m2", "sent-1", "m3"]);
    assert_eq!(model.owed.lock().unwrap()[0], "\"m3\"");
    let events = std::fs::read_to_string(&path).unwrap();
    let answer: Value = serde_json::from_str(events.lines().nth(2).unwrap()).unwrap();
    assert_eq!(answer["replyTo"], "m2", "the last it had read by then");
    sense.shutdown();
    host.shutdown();
}

/// friends heard what a turn sent only once the turn was over (ouroboros#3695).
#[test]
fn friends_hears_an_answer_while_the_turn_that_sent_it_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let heard = listened(&root);
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let brain = AnsweringModel::new(Arc::clone(&stuck)) as Arc<dyn ModelExecutor>;
    let (_host, sense, _outbox, _) = chatting(&root, Arc::clone(&stuck), brain, NOON);
    say(&sense, "m1", "note it", NOON);
    stuck.wait_for(1);
    let give_up = Instant::now() + PATIENCE / 2;
    while heard().len() < 2 {
        assert!(Instant::now() < give_up, "{:?}", heard());
        std::thread::sleep(Duration::from_millis(5));
    }
    let answer = (
        "agent".to_string(),
        "sent-1".to_string(),
        ANSWER.to_string(),
    );
    assert_eq!(heard()[1], answer);
}

/// After a restart a turn was told it still owed the message it had answered (ouroboros#3695).
#[test]
fn a_chat_turn_that_goes_on_owes_no_message_it_answered() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let heard = listened(&root);
    killed_once_stuck(
        "restart_resumes_turns::daemon_that_dies_after_answering",
        &root,
    );
    // The daemon may die before it tells friends: then the next one does.
    let path = root.join("heard.jsonl");
    let before = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, before.lines().next().unwrap().to_string() + "\n").unwrap();

    let alive = Arc::new(Stuck(None));
    let model = AnsweringModel::new(Arc::clone(&alive));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, _outbox, _) = chatting(&root, alive, brain, NOON + 6 * MIN);
    let store = ArcStore::open_bundle(&root).unwrap();
    until_over(&store, &[CHAT, "imessage:imessage:m2"]);
    assert!(host.wait_idle(PATIENCE));
    let asked = model.asked.lock().unwrap();
    let first = serde_json::to_string(&asked[0]).unwrap();
    let owed = first.rsplit("owed by you: ").next().unwrap();
    assert!(owed.starts_with("[]"), "{first}");
    let heard = heard();
    let heard: Vec<_> = heard.iter().map(|(_, id, _)| id.as_str()).collect();
    assert_eq!(heard, ["m1", "sent-1", "m2", ""], "and rests after m2");
    let events = std::fs::read_to_string(&path).unwrap();
    let answer: Value = serde_json::from_str(events.lines().nth(1).unwrap()).unwrap();
    assert_eq!(answer["text"], ANSWER);
    assert_eq!(answer["at"], "2026-12-24T12:00:00.000Z", "as first sent");
    sense.shutdown();
    host.shutdown();
}

/// Makes each step's calls in turn, each step once it is let on, then ends as `end` says.
struct Script {
    steps: Vec<Vec<(&'static str, Value)>>,
    end: Result<&'static str, ModelError>,
    /// How many of its requests may go on.
    go: Mutex<usize>,
    going: Condvar,
    asked: AtomicUsize,
    /// What the newest turn each request holds was told it owes.
    owed: Mutex<Vec<String>>,
}

impl Script {
    fn new(
        steps: Vec<Vec<(&'static str, Value)>>,
        end: Result<&'static str, ModelError>,
    ) -> Arc<Self> {
        Arc::new(Self {
            steps,
            end,
            go: Mutex::new(1),
            going: Condvar::new(),
            asked: AtomicUsize::new(0),
            owed: Mutex::default(),
        })
    }

    fn let_on(&self, requests: usize) {
        *self.go.lock().unwrap() = requests;
        self.going.notify_all();
    }
}

impl ModelExecutor for Script {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let told = serde_json::to_string(&req.messages).unwrap();
        let owed = told.rsplit("owed by you: [").next().unwrap();
        let owed = owed.split(']').next().unwrap().replace('\\', "");
        self.owed.lock().unwrap().push(owed);
        let nth = self.asked.fetch_add(1, Ordering::SeqCst);
        let going = self.go.lock().unwrap();
        drop(self.going.wait_while(going, |go| *go <= nth).unwrap());
        let events = match self.steps.get(nth) {
            Some(calls) => {
                let calls = calls.iter().enumerate().map(|(i, (name, input))| {
                    let id = format!("call_{nth}_{i}");
                    ModelEvent::Block(ContentBlock::tool_use(id, *name, input.clone()))
                });
                let said = ModelEvent::TextDelta("not sent yet".into());
                std::iter::once(said)
                    .chain(calls)
                    .chain([ModelEvent::Stop(StopReason::ToolUse)])
                    .collect::<Vec<_>>()
            }
            None => vec![
                ModelEvent::TextDelta(self.end.clone()?.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// What a `send_message` call sends to `chat`.
fn sends(chat: &str, text: &str) -> (&'static str, Value) {
    let to = json!({"sense": "imessage", "conversation_id": chat, "text": text});
    ("send_message", to)
}

/// The events in what was read of `heard.jsonl`, but for a last line still being written.
fn finished_events(heard: &str) -> Vec<Value> {
    let whole = heard.rfind('\n').map_or("", |end| &heard[..end]);
    let events = whole
        .lines()
        .map(|line| serde_json::from_str(line).unwrap());
    events.collect()
}

/// A test read half of the line the friends server was writing, and failed on it (ouroboros#4221).
#[test]
fn a_line_friends_is_still_writing_is_read_once_it_is_whole() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let heard = listened(&root);
    let mut file = std::fs::File::create(root.join("heard.jsonl")).unwrap();
    let first = "{\"from\":\"sam\",\"messageId\":\"m1\",\"text\":\"hi\"}\n";
    file.write_all(first.as_bytes()).unwrap();
    let second = "{\"from\":\"sam\",\"messageId\":\"m2\",\"text\":\"yes\"}\n";
    let (half, rest) = second.split_at(second.find("es").unwrap());

    file.write_all(half.as_bytes()).unwrap();
    assert_eq!(heard().len(), 1);
    assert_eq!(kept(&root).len(), 1);

    file.write_all(rest.as_bytes()).unwrap();
    assert_eq!(heard()[1].2, "yes");
    assert_eq!(kept(&root)[1][1], "yes");

    // A finished line that isn't JSON is a fault to report.
    file.write_all(b"{\"from\":\"sa\n").unwrap();
    let read = |read: &dyn Fn()| std::panic::catch_unwind(std::panic::AssertUnwindSafe(read));
    assert!(read(&|| drop(heard())).is_err());
    assert!(read(&|| drop(kept(&root))).is_err());
}

/// Every event friends kept, in the order it heard them: who from, its words and when it was sent.
fn kept(root: &Path) -> Vec<[String; 3]> {
    kept_of(root, |_| true)
}

fn kept_of(root: &Path, which: impl Fn(&Value) -> bool) -> Vec<[String; 3]> {
    let heard = std::fs::read_to_string(root.join("heard.jsonl")).unwrap_or_default();
    let events = finished_events(&heard).into_iter();
    let part = |event: &Value, name: &str| event[name].as_str().unwrap_or_default().to_string();
    let events = events.filter(|event| which(event));
    events
        .map(|event| ["from", "text", "at"].map(|name| part(&event, name)))
        .collect()
}

fn until(what: &str, root: &Path, done: impl Fn() -> bool) {
    let give_up = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < give_up, "{what}: {:?}", kept(root));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Adds Jo, who shares a chat with Sam, to `root`.
fn befriend_jo(root: &Path) {
    let jo = json!({"id": "jo", "name": "Jo", "kind": "human", "trustLevel": "family",
        "externalIds": [{"provider": "imessage", "externalId": JO}]});
    std::fs::write(root.join("friends/jo.json"), jo.to_string()).unwrap();
}

const SAM: &str = "+15550100100";
const JO: &str = "+15550100101";

/// `from` writes in the chat Sam and Jo share.
fn say_in_club(sense: &SenseClient, id: &str, from: &str, text: &str, sent_at: u64) {
    let message = json!({"idempotency_key": id, "transport": "imessage",
        "conversation_id": "club", "sender_external_id": from, "sent_at": sent_at,
        "transport_meta": {"message_id": id, "is_group": true, "chat_name": "Book club",
            "participants": [SAM, JO]},
        "content_blocks": [{"kind": "text", "text": text}], "attachments": []});
    let message = serde_json::from_value(message).unwrap();
    assert!(sense.send_inbound(&message).unwrap().accepted);
}

/// friends heard that a turn wrote, but not what or when (ouroboros#3603). What Jo wrote between
/// two of its messages waits for a turn of its own, and is still owed an answer then. friends
/// before alpha.62 would take it for answered if it were told when Jo wrote it.
#[test]
fn friends_hears_the_words_and_times_of_two_messages_around_another_persons() {
    two_messages_around_another_persons("unknown", "", |root| Box::new(listened(root)));
    #[cfg(unix)]
    for (version, jo_at) in [
        ("0.1.0-alpha.61", ""),
        ("0.1.0-alpha.62", "2026-12-24T12:02:00.000Z"),
        ("latest", ""),
    ] {
        two_messages_around_another_persons(version, jo_at, |root| {
            Box::new(listened_on(root, version))
        });
    }
}

/// The version a proxy gives is its own, so an old friends behind it is not taken for a new one.
#[test]
#[cfg(unix)]
fn a_friends_behind_a_server_of_another_name_is_of_no_known_version() {
    two_messages_around_another_persons("proxied", "", |root| {
        std::fs::write(root.join("proxy"), "friends-proxy").unwrap();
        Box::new(listened_on(root, "0.1.0-alpha.61"))
    });
}

/// An `agent.json` may name npx by its full path, and friends' version is known then too (#3850).
#[test]
#[cfg(unix)]
fn a_friends_started_by_npxs_full_path_is_of_a_known_version() {
    let jo_at = "2026-12-24T12:02:00.000Z";
    two_messages_around_another_persons("full path", jo_at, |root| {
        let heard = listened_on(root, "0.1.0-alpha.62");
        let path = root.join("agent.json");
        let mut agent: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        agent["mcpServers"]["friends"]["command"] = json!(root.join("npx"));
        std::fs::write(&path, agent.to_string()).unwrap();
        Box::new(heard)
    });
}

type Heard = Box<dyn Fn() -> Vec<(String, String, String)>>;

fn two_messages_around_another_persons(
    version: &str,
    jo_at: &str,
    listened: impl FnOnce(&Path) -> Heard,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    befriend_jo(&root);
    let heard = listened(&root);
    let steps = vec![
        vec![sends("club", ANSWER)],
        vec![sends("club", "the red one too")],
    ];
    let model = Script::new(steps, Ok("NO_REPLY"));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, _outbox, clock) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
    let event = |from: &str, text: &str, at: &str| {
        [from, text, &format!("2026-12-24T{at}Z")].map(str::to_string)
    };

    say_in_club(&sense, "m1", SAM, "note it", NOON);
    until("not heard while the turn runs", &root, || {
        heard().len() == 2
    });
    let first = [
        event("sam", "note it", "12:00:00.000"),
        event("agent", ANSWER, "12:00:00.000"),
    ];
    assert_eq!(kept(&root), first);
    clock.advance(2 * MIN);
    say_in_club(&sense, "m2", JO, UNREAD, NOON + 2 * MIN);
    clock.advance(3 * MIN);
    model.let_on(usize::MAX);
    until("Jo has no turn", &root, || heard().len() >= 4);
    assert!(host.wait_idle(PATIENCE));

    let [sam, one] = first;
    let two = event("agent", "the red one too", "12:05:00.000");
    let jo = ["jo", UNREAD, jo_at].map(str::to_string);
    assert_eq!(kept(&root)[..4], [sam, one, two, jo], "{version}");
    let owed = model.owed.lock().unwrap().last().unwrap().clone();
    assert_eq!(owed, "\"m2\"", "{version}");
    sense.shutdown();
    host.shutdown();
}

/// friends knew only who had spoken in a group (friends#1087). It looks a friend up by the exact
/// handle on their record, and would call one it can't find a stranger.
#[test]
fn friends_hears_who_is_in_a_group_before_its_picture() {
    let kept = "+1 (555) 010-0100";
    for (old, provider, hears) in [
        (false, "imessage-handle", true),
        (false, "bluebubbles", false),
        (true, "imessage-handle", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = chat_bundle(dir.path());
        let _heard = listened(&root);
        let sam = json!({"id": "sam", "name": "Sam", "kind": "human", "trustLevel": "family",
            "externalIds": [{"provider": provider, "externalId": kept}]});
        std::fs::write(root.join("friends/sam.json"), sam.to_string()).unwrap();
        if old {
            std::fs::write(root.join("old-friends"), "").unwrap();
        }
        let model = Script::new(vec![], Ok("NO_REPLY"));
        model.let_on(usize::MAX);
        let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
        let (host, sense, _outbox, _) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
        say_in_club(&sense, "m1", SAM, "note it", NOON);
        until("no turn ran", &root, || {
            !model.owed.lock().unwrap().is_empty()
        });
        assert!(host.wait_idle(PATIENCE));
        let told = std::fs::read(root.join("roster.json")).ok();
        let told = told.map(|t| serde_json::from_slice::<Value>(&t).unwrap());
        let person = |handle| json!({"provider": "imessage-handle", "externalId": handle});
        let everyone = json!({"groupExternalId": "imessage:club", "replaceMembers": true,
            "participants": [person(kept), person(JO)]});
        assert_eq!(told, hears.then_some(everyone), "{provider}, old: {old}");
        sense.shutdown();
        host.shutdown();
    }
}

/// A rest counts as the agent's last word too, and what it sent before a restart still does.
#[test]
fn a_message_from_before_the_agents_last_word_is_still_owed_an_answer() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    befriend_jo(&root);
    let heard = listened(&root);
    let model = Script::new(vec![], Ok("NO_REPLY"));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    model.let_on(0);
    let (host, sense, _outbox, clock) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
    say_in_club(&sense, "m1", SAM, "note it", NOON);
    until("no turn", &root, || heard().len() == 1);
    clock.advance(2 * MIN);
    say_in_club(&sense, "m2", JO, UNREAD, NOON + 2 * MIN);
    clock.advance(3 * MIN);
    model.let_on(usize::MAX);
    until("Jo has no turn", &root, || heard().len() >= 3);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(*model.owed.lock().unwrap(), ["\"m1\"", "\"m2\""]);
    sense.shutdown();
    host.shutdown();

    let sends = Script::new(vec![vec![sends("club", ANSWER)]], Ok("NO_REPLY"));
    let quiet = Script::new(vec![], Ok("NO_REPLY"));
    sends.let_on(usize::MAX);
    // What friends hears without a time is as old as the test: start from nothing.
    std::fs::remove_file(root.join("heard.jsonl")).unwrap();
    for (model, id, from, sent_at) in [
        (&sends, "m3", SAM, NOON + 10 * MIN),
        (&quiet, "m4", JO, NOON + 9 * MIN),
    ] {
        let brain = Arc::clone(model) as Arc<dyn ModelExecutor>;
        let now = NOON + 10 * MIN;
        let (host, sense, _outbox, _) = chatting(&root, Arc::new(Stuck(None)), brain, now);
        say_in_club(&sense, id, from, READ[0], sent_at);
        until("no answer", &root, || {
            heard().iter().any(|(_, m, _)| m == id)
        });
        assert!(host.wait_idle(PATIENCE));
        let owed = model.owed.lock().unwrap();
        assert_eq!(owed.last().unwrap(), &format!("{id:?}"));
        drop(owed);
        sense.shutdown();
        host.shutdown();
    }
}

/// After a restart, a message newer than what the agent last sent is told first, and doesn't make an
/// older one look answered.
#[test]
fn a_message_older_than_the_last_send_before_a_restart_is_told_without_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    befriend_jo(&root);
    let _heard = listened(&root);
    let wrote = Script::new(vec![vec![sends("club", ANSWER)]], Ok("NO_REPLY"));
    wrote.let_on(usize::MAX);
    let now = NOON + 2 * MIN;
    let (host, sense, _outbox, _) = chatting(&root, Arc::new(Stuck(None)), wrote, now);
    say_in_club(&sense, "m1", SAM, "note it", now);
    until("no answer", &root, || !ours(&root).is_empty());
    assert!(host.wait_idle(PATIENCE));
    sense.shutdown();
    host.shutdown();

    let quiet = Script::new(vec![], Ok("NO_REPLY"));
    let (daemon, host, sense, _outbox, _) =
        connected(&root, Arc::new(Stuck(None)), quiet, NOON + 6 * MIN);
    for (id, name, sent_at) in [("m2", "sam", NOON + 5 * MIN), ("m3", "jo", NOON)] {
        let mut turn = TurnRequest::new("imessage:club", READ[0]);
        turn.friend_id = Some(name.into());
        turn.reply_to = Some(ReplyTo {
            sense: "imessage".into(),
            conversation_id: "club".into(),
            message_id: Some(id.into()),
            in_reply_to: None,
        });
        let said = Said {
            message_id: Some(id.into()),
            text: READ[0].into(),
            at_ms: Some(sent_at),
        };
        daemon.observe_said(&turn, &[said]);
    }
    let told = kept(&root);
    let [sam, jo] = &told[told.len() - 2..] else {
        panic!("{told:?}")
    };
    assert_eq!([&*sam[0], &*sam[2]], ["sam", "2026-12-24T12:05:00.000Z"]);
    assert_eq!([&*jo[0], &*jo[2]], ["jo", ""]);
    sense.shutdown();
    host.shutdown();
}

/// friends heard nothing of what a turn had sent in the step it asked for an approval in
/// (ouroboros#3603).
#[test]
fn friends_hears_what_a_turn_delivered_before_it_waited_for_an_approval() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let heard = listened(&root);
    let asks = some_sends().into_iter().chain([("sign", json!({}))]);
    let model = Script::new(vec![asks.collect()], Ok("NO_REPLY"));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, outbox, _) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
    say(&sense, "m1", "note it", NOON);
    model.let_on(usize::MAX);
    until("not heard", &root, || heard().len() >= 2);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(ours(&root), [answered()]);
    say(&sense, "m2", "approve", NOON);
    until("never went on", &root, || {
        model.asked.load(Ordering::SeqCst) == 2
    });
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(ours(&root), [answered()], "told once: {:?}", outbox.0);
    sense.shutdown();
    host.shutdown();
}

/// The other turn's send counted as this one's, so friends never heard what this one said. Outside
/// iMessage the person never got it either (ouroboros#4529).
#[test]
fn a_resumed_turn_is_heard_after_another_turn_wrote_in_its_chat() {
    for name in ["imessage", "telegram"] {
        a_resumed_turn_is_heard_on(name);
    }
}

fn a_resumed_turn_is_heard_on(name: &str) {
    let on = |(tool, mut input): (&'static str, Value)| {
        input["sense"] = json!(name);
        (tool, input)
    };
    let asks = vec![on(sends("sam", REPLY)), ("sign", json!({}))];
    for (how, steps, end) in [
        ("replied", vec![], REPLY),
        ("waits for an approval", vec![asks], "NO_REPLY"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = chat_bundle(dir.path());
        for file in ["agent.json", "friends/sam.json"] {
            let path = root.join(file);
            let saved = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, saved.replace("imessage", name)).unwrap();
        }
        let _heard = listened(&root);
        let result =
            |text: String| Message::user(vec![ContentBlock::tool_result("call_0", text, false)]);
        let (send, input) = on(sends("sam", ANSWER));
        let receipt = json!({"delivered": true, "message_id": "other-1", "delivered_at": NOON});
        let history = [
            asked(&format!("{name}:{name}:m1")),
            call("note", json!({})),
            result("noted".into()),
            asked(&format!("{name}:{name}:other")),
            call(send, input),
            result(receipt.to_string()),
            Message::assistant_text("NO_REPLY"),
        ];
        save(
            &ArcStore::open_bundle(&root).unwrap(),
            &format!("{name}:sam"),
            &history,
        );

        let model = Script::new(steps, Ok(end));
        let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
        let tool = NoteTool(root.join("notes.txt"), Arc::new(Stuck(None)));
        let (_, host, sense, outbox, _) =
            connected_in(name, &root, Arc::new(tool), brain, NOON, None);
        let meta = json!({"message_id": "m1"});
        say_as(&sense, [name, "+15550100100"], "m1", "note it", NOON, meta);
        until(how, &root, || model.asked.load(Ordering::SeqCst) == 1);
        assert!(host.wait_idle(PATIENCE));
        let told: Vec<_> = ours(&root).into_iter().map(|[_, text, _]| text).collect();
        let got = outbox.0.lock().unwrap().clone();
        let replies = got.iter().filter(|text| *text == REPLY).count();
        assert_eq!(
            (told, replies),
            (vec![REPLY.to_string()], 1),
            "{name}, {how}: {got:?}"
        );
        sense.shutdown();
        host.shutdown();
    }
}

/// One message to Sam that arrives, one that may not have, and one to another chat.
fn some_sends() -> Vec<(&'static str, Value)> {
    vec![
        sends("sam", ANSWER),
        sends("sam", LOST),
        sends("other", REPLY),
    ]
}

/// The one of [`some_sends`] friends is told of.
fn answered() -> [String; 3] {
    ["agent", ANSWER, "2026-12-24T12:00:00.000Z"].map(str::to_string)
}

/// The agent's own messages, as friends kept them.
fn ours(root: &Path) -> Vec<[String; 3]> {
    kept_of(root, |e| e["from"] == "agent" && e["type"] == "message")
}

/// friends counted a turn's last words as said before they were sent, so a message whose answer
/// never arrived was no longer owed one (ouroboros#4314).
#[test]
fn a_message_whose_answer_never_arrived_is_still_owed_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let _heard = listened(&root);
    let model = Script::new(vec![], Ok(LOST));
    model.let_on(usize::MAX);
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, _outbox, clock) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
    say(&sense, "m1", "note it", NOON);
    until("no turn", &root, || model.asked.load(Ordering::SeqCst) == 1);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(ours(&root), [[""; 3]; 0]);
    clock.advance(MIN);
    say(&sense, "m2", READ[0], NOON + MIN);
    until("no second turn", &root, || {
        model.asked.load(Ordering::SeqCst) >= 2
    });
    assert!(host.wait_idle(PATIENCE));
    let owed = model.owed.lock().unwrap();
    assert!(owed.last().unwrap().contains("\"m1\""), "{owed:?}");
    drop(owed);
    sense.shutdown();
    host.shutdown();
}

/// friends heard nothing more of a turn once it had stopped for an approval (ouroboros#3664).
#[test]
fn friends_hears_the_rest_of_a_turn_an_approval_lets_go_on() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let heard = listened(&root);
    let model = TwoStepModel::holding("sign");
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, outbox, _) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
    let give_up = Instant::now() + PATIENCE;
    let until = |what: &str, done: &dyn Fn() -> bool| {
        while !done() {
            assert!(Instant::now() < give_up, "{what}: {:?}", heard());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let asked = |requests: usize| model.asked.lock().unwrap().len() == requests;

    model.let_on(1);
    say(&sense, "m1", "note it", NOON);
    until("no card", &|| outbox.0.lock().unwrap().len() == 1);
    assert!(host.wait_idle(PATIENCE));
    say(&sense, "m2", "approve", NOON);
    until("the turn never went on", &|| asked(2));
    say(&sense, "m3", READ[0], NOON);
    model.let_on(2);
    until("not heard while the turn runs", &|| heard().len() == 3);
    model.let_on(3);
    assert!(host.wait_idle(PATIENCE));

    let sam = |id: &str, text: &str| ("sam".to_string(), id.to_string(), text.to_string());
    // The card was the first message.
    let answer = ("agent".into(), "sent-2".into(), REPLY.into());
    assert_eq!(
        heard(),
        [
            sam("m1", "note it"),
            sam("m2", "approve"),
            sam("m3", READ[0]),
            answer
        ]
    );
    sense.shutdown();
    host.shutdown();
}

/// Its usual model blocks the chat and another stands in: it asks for a signature, then an outage
/// takes both, then whoever is asked answers.
#[derive(Default)]
struct StandsIn(Mutex<Vec<Option<String>>>);

impl ModelExecutor for StandsIn {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        // Without tools it is asked to sum the chat up once the turn is over.
        let nth = if req.tools.is_empty() {
            usize::MAX
        } else {
            let mut asked = self.0.lock().unwrap();
            asked.push(req.fallback.as_ref().map(|to| to.to.clone()));
            asked.len()
        };
        let tried = TriedModel {
            model: "synthetic-1".into(),
            outcome: "cyber".into(),
            said: None,
        };
        let events = match nth {
            1 => {
                return Err(ModelError::RefusedForNow {
                    category: "cyber".into(),
                    fallback: Box::new(ModelFallback {
                        from: "synthetic-1".into(),
                        to: "older".into(),
                        tried: vec![tried],
                        ..ModelFallback::default()
                    }),
                });
            }
            2 => vec![
                ModelEvent::Block(ContentBlock::tool_use("call_0", "sign", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ],
            3 | 4 => return Err(ModelError::Unavailable("down".into())),
            _ => vec![
                ModelEvent::TextDelta(REPLY.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// The model that blocked the chat would read what it blocked again (#6575).
#[test]
fn a_stand_in_keeps_a_turn_that_an_outage_ends_after_an_approval() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let model = Arc::new(StandsIn::default());
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, outbox, clock) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
    say(&sense, "m1", "note it", NOON);
    until("no card", &root, || outbox.0.lock().unwrap().len() == 1);
    assert!(host.wait_idle(PATIENCE));
    say(&sense, "m2", "approve", NOON);
    until("never went on", &root, || {
        model.0.lock().unwrap().len() >= 4
    });
    // Time passes only between tries: a turn that is running would be given up as dead.
    until("never tried again", &root, || {
        assert!(host.wait_idle(PATIENCE));
        clock.advance(MIN);
        host.poll_outage_replays();
        model.0.lock().unwrap().len() >= 5
    });
    assert!(host.wait_idle(PATIENCE));
    let older = || Some("older".to_string());
    // Out of reach, it gives way to the agent's own model, and the next try asks it again.
    let asked = [None, older(), older(), None, older()];
    assert_eq!(*model.0.lock().unwrap(), asked);
    assert_eq!(outbox.0.lock().unwrap().len(), 2, "the card and one answer");
    sense.shutdown();
    host.shutdown();
}

/// `key`'s opening message, as its turn saved it.
fn asked(key: &str) -> Message {
    let asked = Message::user_text("note it");
    let mut asked = ouro_mind::prompt::attach_turn_context(&asked, "trust: Friend (saved)");
    asked.id = Some(format!("turn:{key}"));
    asked
}

fn call(name: &str, input: Value) -> Message {
    Message::assistant(vec![ContentBlock::tool_use("call_0", name, input)])
}

fn save(store: &ArcStore, session: &str, history: &[Message]) {
    let saved = serde_json::to_string(history).unwrap();
    store
        .put_session_history_blob_cas_if_no_active_approval(session, &saved, 0)
        .unwrap();
}

/// Leaves turn `key` as a process that is gone left it: running, with `attempts` starts.
pub(crate) fn cut_off(store: &ArcStore, session: &str, key: &str, attempts: u32, command: bool) {
    cut_off_in(999_999_999, store, session, key, attempts, command);
}

/// The same for a turn that process `pid` ran. When that process started was never saved.
fn cut_off_in(pid: u32, store: &ArcStore, session: &str, key: &str, attempts: u32, command: bool) {
    let mut payload = serde_json::to_value(TurnRequest::new(session, "note it")).unwrap();
    payload["inbound_key"] = json!(key);
    payload["owner"] = json!({"boot": "gone", "owner_pid": pid, "owner_start": 0});
    payload["command"] = json!(command);
    let event = InboundEvent {
        transport: "test",
        idempotency_key: key,
        payload: &payload,
    };
    let now = ouro_core::Clock::now_ms(&ouro_core::SystemClock);
    store.record_inbound(&event, now).unwrap();
    for _ in 0..attempts {
        store.recover_incomplete(9).unwrap();
        store.begin_turn(key, 9, now).unwrap();
    }
}

fn wait_for_approval(store: &ArcStore, session: &str) {
    let checkpoint = serde_json::from_value(json!({
        "id": session, "bundle_id": "b", "session_id": session, "nonce": "n", "digest": "d",
        "tool_call": {"id": "call_0", "name": "note", "input": {}}, "expires_at_ms": 9,
        "min_approver_trust": "friend", "call_index": 0, "completed": [],
    }));
    store.put(&checkpoint.unwrap()).unwrap();
}

/// A daemon on `root` that no server runs, with the model its turns use.
fn quiet(root: &Path) -> (Arc<Daemon>, Arc<NoteModel>, ArcStore) {
    let stuck = Arc::new(Stuck(None));
    let tool = NoteTool(root.join("notes.txt"), Arc::clone(&stuck));
    let daemon = Arc::new(Daemon::open(root).unwrap().with_tools(Box::new(tool)));
    let store = daemon.arc_store().unwrap();
    (daemon, Arc::new(NoteModel(stuck, Mutex::default())), store)
}

#[cfg(unix)]
/// A command of turn `turn` that runs apart from the daemon, asked for by the call of [`call`].
fn apart(root: &Path, turn: &str, command: &str) -> ouro_sandbox::Apart {
    let asked = ouro_sandbox::Asked {
        turn: turn.into(),
        session: "desk".into(),
        call: "call_0".into(),
        spec: ouro_sandbox::SandboxSpec::unsandboxed("owner"),
        command: ouro_sandbox::CommandSpec::new("/bin/sh", &["-c", command], root),
        capabilities: ouro_sandbox::Capabilities {
            os: ouro_sandbox::HostOs::current(),
            native: None,
            containers: Vec::new(),
        },
        overflow_dir: None,
    };
    let folder = root.join("state/commands").join(turn.replace(':', "-"));
    ouro_sandbox::Apart::ask(&folder, &asked).unwrap()
}

#[cfg(unix)]
/// Re-entered by the test below: the process of the command whose folder arrives on stdin.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn command_apart() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if !line.trim().is_empty() {
        ouro_sandbox::Apart::at(line.trim()).run().unwrap();
    }
}

#[cfg(unix)]
/// Starts `command`'s process.
fn run_apart(command: &ouro_sandbox::Apart) -> std::process::Child {
    let mut runs = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "restart_resumes_turns::command_apart",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(runs.stdin.take().unwrap(), "{}", command.folder().display()).unwrap();
    runs
}

/// A command that outlived its daemon is waited for by the next one, and never started again. One
/// whose turn is given up is ended.
#[cfg(unix)]
#[test]
fn a_turn_waits_for_the_command_that_outlived_its_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let shell = json!({"command": "echo ran >> notes.txt"});
    save(&store, "desk", &[asked(AFTER_CALL), call("shell", shell)]);
    cut_off(&store, "desk", AFTER_CALL, 1, false);
    let wanted = apart(
        &root,
        AFTER_CALL,
        "echo ran >> notes.txt; until [ -e go ]; do sleep 0.05; done; echo made it",
    );
    // Its turn was cut off too often, so this start gives it up.
    let given_up = "mcp-v1:old:1";
    cut_off(&store, "old", given_up, 3, false);
    let unwanted = apart(&root, given_up, "sleep 300");
    let [mut runs, mut unwanted_runs] = [&wanted, &unwanted].map(run_apart);
    let give_up = Instant::now() + PATIENCE;
    let until = |what: &str, done: &dyn Fn() -> bool| {
        while !done() {
            assert!(Instant::now() < give_up, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let begun = || root.join("notes.txt").exists();
    until("the commands never started", &|| {
        begun() && unwanted.stands() == ouro_sandbox::Stands::Runs
    });

    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = Arc::new(NoteModel(Arc::new(Stuck(None)), Mutex::default()));
    let config = ControlConfig::default();
    let _server = ControlServer::start(daemon, model.clone(), None, config).unwrap();
    unwanted_runs.wait().unwrap();
    let turn = || store.poll_turn_attempt(AFTER_CALL).unwrap().unwrap();
    until("the turn was never taken up", &|| turn().attempts == 2);
    // So that restarts while it waits don't count towards giving it up.
    let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
    until("the turn never waited", &|| {
        store.find_payload(sql, &[AFTER_CALL]).unwrap().unwrap()["stepped"] == 2
    });
    // The turn that tells of the one given up asks the same model, whenever it comes.
    let asked = || {
        let id = format!("turn:{AFTER_CALL}");
        let asked = model.1.lock().unwrap();
        asked.iter().flatten().any(|m| m.id.as_ref() == Some(&id))
    };
    assert!(!asked(), "it waits first");
    std::fs::write(root.join("go"), "").unwrap();
    until("the turn never ended", &|| {
        turn().status == TurnStatus::Completed
    });
    assert!(asked(), "it went on");
    assert!(runs.wait().unwrap().success());
    let saved = store.session_history_blob("desk").unwrap().unwrap();
    assert!(saved.contains("made it"), "{saved}");
    assert!(!saved.contains("may or may not have finished"), "{saved}");
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    assert_eq!(notes, "ran\n", "it ran once");
    assert!(ouro_sandbox::Apart::all(&root.join("state/commands")).is_empty());
}

/// The command of a job that was told to wait outlives the daemon too, and the next one doesn't let
/// it go on.
#[cfg(unix)]
#[test]
fn a_command_of_a_job_that_stands_still_does_so_after_a_restart_too() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let (id, session) = ("handoff-1", "scheduled:handoff-1");
    let job = json!({"asker": "desk", "job": "Count", "held": "Wait!", "began_ms": 1});
    store
        .put_record(ouro_arc::KIND_HAND_OFFS, id, &job)
        .unwrap();
    let task: ouro_arc::ScheduledTask = serde_json::from_value(json!({
        "id": id, "title": "Count", "prompt": "Count", "schedule": "1d", "enabled": true,
        "next_run_ms": u32::MAX as u64 * 1_000, "one_shot": true, "status": "active",
        "trust": "friend",
    }))
    .unwrap();
    store.create_scheduled_task(&task).unwrap();
    let endless = "while :; do printf x >> ticks; sleep 0.05; done";
    let shell = call("shell", json!({"command": endless}));
    save(&store, session, &[asked(AFTER_CALL), shell]);
    cut_off(&store, session, AFTER_CALL, 1, false);
    let command = apart(&root, AFTER_CALL, endless);
    let mut runs = run_apart(&command);
    let ticks = || std::fs::metadata(root.join("ticks")).map_or(0, |ticks| ticks.len());
    crate::patience::until("the command starts", || ticks() > 3);

    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = Arc::new(NoteModel(Arc::new(Stuck(None)), Mutex::default()));
    let _server = ControlServer::start(daemon, model, None, ControlConfig::default()).unwrap();
    let mut last = ticks();
    crate::patience::until("the command stands still", || {
        std::thread::sleep(Duration::from_millis(500));
        std::mem::replace(&mut last, ticks()) == last
    });
    let turn = store.poll_turn_attempt(AFTER_CALL).unwrap().unwrap();
    assert_eq!(turn.status, TurnStatus::Running);
    assert_eq!(command.stands(), ouro_sandbox::Stands::Runs);
    command.stop().unwrap();
    runs.wait().unwrap();
}

#[test]
fn a_turn_every_restart_cut_off_is_given_up_and_told() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _, store) = quiet(&root);
    cut_off(&store, "desk", AFTER_CALL, 3, false);
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    let turn = store.turn_attempt(AFTER_CALL).unwrap().unwrap();
    assert_eq!(turn.status, TurnStatus::Abandoned);
    assert!(turn.last_error.unwrap().contains("3 times"));
    let status = daemon.status().unwrap();
    assert_eq!(status["recent_turn_failures"]["count"], 1, "{status}");
    assert_eq!(told(&store).len(), 1);
}

/// Where the system names its starts: a caller that gave the message to somebody else when the
/// machine went down names the start it was for.
#[cfg(not(windows))]
#[test]
fn a_message_for_an_earlier_start_of_the_machine_neither_goes_on_nor_starts() {
    const EARLIER: &str = "00000000-0000-4000-8000-000000000000";
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let now = ouro_sandbox::boot_session_id().unwrap();
    let body = |key: &str, boot: &str| json!({"message": "note it", "inbound_key": key, "transport": "mcp", "boot_id": boot});
    const ANSWERED: &str = "mcp-v1:hall:1";
    const FAILED: &str = "mcp-v1:porch:1";
    const ASKS: &str = "mcp-v1:shed:1";
    save(
        &store,
        "hall",
        &[asked(ANSWERED), Message::assistant_text(REPLY)],
    );
    save(&store, "shed", &[asked(ASKS), call("note", json!({}))]);
    wait_for_approval(&store, "shed");
    for (session, key, boot, starts) in [
        ("desk", AFTER_CALL, EARLIER, 1),
        ("hall", ANSWERED, EARLIER, 1),
        ("porch", FAILED, EARLIER, 1),
        ("shed", ASKS, EARLIER, 1),
        // Given up for its many restarts, the agent would be woken to answer it after all.
        ("attic", "mcp-v1:attic:1", EARLIER, 3),
        ("kitchen", IN_CALL, now.as_str(), 1),
    ] {
        let mut req = TurnRequest::new(session, "note it");
        req.inbound_key = Some(key.into());
        req.boot_id = Some(boot.into());
        let mut payload = json!(req);
        payload["owner"] = json!({"boot": "gone", "owner_pid": u32::MAX, "owner_start": 0});
        let event = InboundEvent {
            transport: "mcp",
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
        for _ in 0..starts {
            store.recover_incomplete(9).unwrap();
            store.begin_turn(key, 9, 1).unwrap();
        }
    }
    store.fail_turn(FAILED, "provider unreachable", 9).unwrap();
    store.complete_turn(ASKS).unwrap();

    let (_daemon, model, server) = start(&root, Arc::new(Stuck(None)));
    until_over(
        &store,
        &[AFTER_CALL, "mcp-v1:attic:1", IN_CALL, ANSWERED, FAILED],
    );
    let post = |session: &str, key: &str, boot: &str| {
        let answer = server.client().post_message(session, &body(key, boot));
        answer.unwrap()["status"].clone()
    };
    assert_eq!(post("kitchen", IN_CALL, &now), "duplicate");
    assert_eq!(post("desk", AFTER_CALL, EARLIER), "cancelled");
    assert_eq!(post("porch", FAILED, EARLIER), "cancelled");
    // Its answer was saved before the machine went down.
    assert_eq!(post("hall", ANSWERED, EARLIER), "duplicate");
    // Nobody is asked to approve what somebody else may have done, not even before it is sent again.
    assert!(store.list_approvals(None).unwrap().is_empty());
    assert_eq!(post("shed", ASKS, EARLIER), "cancelled");
    // One the machine went down with before it got here.
    assert_eq!(post("desk", "mcp-v1:desk:2", EARLIER), "cancelled");
    assert_eq!(post("desk", "mcp-v1:desk:2", EARLIER), "cancelled");

    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    assert_eq!(notes, "kitchen\n");
    assert_eq!(model.1.lock().unwrap().len(), 2);
    assert!(told(&store).is_empty());
}

/// Finishes one call each time its daemon starts, then is cut off. With nothing to cut it off, it
/// replies.
struct StepModel(Arc<Stuck>, AtomicUsize);

impl ModelExecutor for StepModel {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
        let first = !req.messages.last().unwrap().content.iter().any(result);
        let events = if self.0.0.is_some() && first {
            let id = format!("call_{}", self.1.fetch_add(1, Ordering::SeqCst));
            vec![
                ModelEvent::Block(ContentBlock::tool_use(id, "note", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            self.0.stay();
            vec![
                ModelEvent::TextDelta(REPLY.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

fn stepping(root: &Path, stuck: Arc<Stuck>) -> ControlServer {
    let tool = NoteTool(root.join("notes.txt"), Arc::clone(&stuck));
    let daemon = Arc::new(Daemon::open(root).unwrap().with_tools(Box::new(tool)));
    let model = Arc::new(StepModel(stuck, AtomicUsize::default()));
    ControlServer::start(daemon, model, None, ControlConfig::default()).unwrap()
}

/// Re-entered by the test below, until its two turns are stuck.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_between_steps() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let root = Path::new(line.trim());
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let store = ArcStore::open_bundle(root).unwrap();
    let new = store.turn_attempt(AFTER_CALL).unwrap().is_none();
    let server = stepping(root, Arc::clone(&stuck));
    std::thread::scope(|s| {
        for key in [AFTER_CALL, IN_CALL].iter().filter(|_| new) {
            let server = &server;
            s.spawn(move || ask(server, key));
        }
        stuck.wait_for(2);
        println!("{STUCK}");
    });
    std::thread::sleep(PATIENCE);
}

#[test]
fn a_turn_that_gets_further_each_time_outlasts_any_number_of_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let turn = |key: &str| store.turn_attempt(key).unwrap().unwrap();
    // The kitchen's turn is cut off in its call every time, so it is given up at the fourth start,
    // and the turn that tells the agent gets stuck in its place.
    for starts in 1..=4 {
        let mut dying = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "restart_resumes_turns::daemon_that_dies_between_steps",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(dying.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
        let mut lines = BufReader::new(dying.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap().contains(STUCK)));
        dying.kill().unwrap();
        dying.wait().unwrap();
        let desk = turn(AFTER_CALL);
        assert_eq!((desk.status, desk.attempts), (TurnStatus::Running, starts));
    }
    let kitchen = turn(IN_CALL);
    let given_up = (TurnStatus::Abandoned, 3);
    assert_eq!((kitchen.status, kitchen.attempts), given_up);
    assert!(kitchen.last_error.unwrap().contains("3 times"));
    assert_eq!(told(&store).len(), 1);

    let _server = stepping(&root, Arc::new(Stuck(None)));
    until_over(&store, &[AFTER_CALL]);
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    let ran = notes.lines().filter(|line| *line == "desk").count();
    assert_eq!(ran, 4, "each finished call ran once");
    let saved = store.session_history_blob("desk").unwrap().unwrap();
    assert_eq!(saved.matches(REPLY).count(), 1, "{saved}");
}

fn lives_until_told_to_end() -> std::process::Child {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "restart_resumes_turns::daemon_that_dies",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// Ends it with a line, since closing its input may not. macOS can't open a pipe that other
/// processes never inherit, so one started by another test at that moment can hold it open.
fn end(mut child: std::process::Child) {
    writeln!(child.stdin.take().unwrap()).unwrap();
    child.wait().unwrap();
}

/// What the agent was woken to hear about messages left unanswered.
fn told(store: &ArcStore) -> Vec<String> {
    let mut tasks = store.list_scheduled_tasks().unwrap();
    tasks.retain(|t| t.title == "Messages were left unanswered");
    tasks.into_iter().map(|t| t.prompt).collect()
}

#[test]
fn a_turn_that_fails_after_a_restart_is_over_and_the_agent_is_told_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _, store) = quiet(&root);
    cut_off(&store, "desk", AFTER_CALL, 1, false);
    let config = ControlConfig::default();
    let _server = ControlServer::start(Arc::clone(&daemon), Arc::new(Down), None, config).unwrap();
    let give_up = Instant::now() + PATIENCE;
    // The daemon tells the agent first so a restart between writes can't lose the notice.
    let turn = loop {
        let notices = told(&store).len();
        let turn = store.poll_turn_attempt(AFTER_CALL).unwrap().unwrap();
        if notices > 0 && turn.status == TurnStatus::Abandoned {
            break turn;
        }
        assert!(
            Instant::now() < give_up,
            "{AFTER_CALL}: waiting for notice and abandonment; notices={notices}, \
             status={:?}, attempts={}",
            turn.status,
            turn.attempts
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(turn.attempts, 2);
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    let told = told(&store);
    assert_eq!(told.len(), 1);
    assert!(told[0].contains(&format!("- `{AFTER_CALL}`: ")), "{told:?}");
    assert!(told[0].contains("not supported"), "{told:?}");
}

#[test]
fn a_failed_turn_its_sender_or_the_agent_knows_of_is_over_and_not_told_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _, store) = quiet(&root);
    for (key, command, why) in [
        ("stopped", false, "stopped on request before it finished"),
        ("still", false, "stood still: no step for 10 minutes"),
        ("command", true, "the model said no"),
    ] {
        cut_off(&store, "desk", key, 1, command);
        store.fail_turn(key, why, 3).unwrap();
    }
    cut_off(&store, "desk", "cut-off-command", 3, true);
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    for key in ["stopped", "still", "command", "cut-off-command"] {
        let turn = store.turn_attempt(key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Abandoned, "{key}");
    }
    assert!(told(&store).is_empty());
}

/// The daemon this one replaces may still answer its caller, who may send the message again.
#[test]
fn a_failed_turn_is_told_once_its_process_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _, store) = quiet(&root);
    let old = lives_until_told_to_end();
    cut_off_in(old.id(), &store, "desk", AFTER_CALL, 1, false);
    store.fail_turn(AFTER_CALL, "no vault", 3).unwrap();
    let status = || store.turn_attempt(AFTER_CALL).unwrap().unwrap().status;
    for _ in 0..2 {
        assert!(daemon.interrupted_turns().unwrap().is_empty());
        assert_eq!(status(), TurnStatus::Pending);
        assert!(told(&store).is_empty());
    }
    end(old);
    for _ in 0..2 {
        assert!(daemon.interrupted_turns().unwrap().is_empty());
        assert_eq!(status(), TurnStatus::Abandoned);
        assert_eq!(told(&store).len(), 1);
    }
}

#[test]
fn a_turn_that_could_not_start_after_a_restart_is_kept_for_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let agent = std::fs::read(root.join("agent.json")).unwrap();
    // No lane names a model, so no turn can start.
    std::fs::write(root.join("agent.json"), r#"{"name": "companion"}"#).unwrap();
    let (daemon, model, store) = quiet(&root);
    cut_off(&store, "desk", AFTER_CALL, 1, false);
    let refused = daemon.run_turn(&TurnRequest::new("other", "hi"), model.as_ref());
    assert!(refused.is_err());
    let config = ControlConfig::default();
    let server = ControlServer::start(daemon, model, None, config).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    drop(server);
    let turn = store.turn_attempt(AFTER_CALL).unwrap().unwrap();
    assert_eq!((turn.status, turn.attempts), (TurnStatus::Pending, 1));
    assert!(told(&store).is_empty());

    std::fs::write(root.join("agent.json"), agent).unwrap();
    let (next, _, _) = quiet(&root);
    assert_eq!(next.interrupted_turns().unwrap().len(), 1);
}

#[cfg(windows)]
#[test]
fn windows_waits_for_the_last_foreground_exit_before_starting_another_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, model, store) = quiet(&root);
    cut_off(&store, "desk", AFTER_CALL, 1, false);
    cut_off(&store, "kitchen", IN_CALL, 1, false);
    let gates = root.join("state/foreground-jobs");
    std::fs::create_dir_all(&gates).unwrap();
    let pending = |id: &str| {
        let path = gates.join(format!("{id}.job"));
        std::fs::write(
            &path,
            format!("{}\nobserving\n", json!({"session":"desk","invocation":id})),
        )
        .unwrap();
        path
    };
    let first = pending("first");
    let last = pending("last");
    let release = |path| {
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(b"exited\n")
            .unwrap();
    };
    let resume = || {
        for turn in daemon.interrupted_turns().unwrap() {
            daemon.run_turn(&turn, model.as_ref()).unwrap();
        }
    };
    resume();
    let attempts = |key| store.turn_attempt(key).unwrap().unwrap().attempts;
    assert_eq!(attempts(IN_CALL), 2, "the unrelated turn runs");
    assert_eq!(attempts(AFTER_CALL), 1, "the command may still be running");
    assert_eq!(
        daemon.status().unwrap()["waiting_for_foreground_exit"][0],
        "desk"
    );
    release(first);
    resume();
    assert_eq!(
        attempts(AFTER_CALL),
        1,
        "another command still holds the turn"
    );
    release(last);
    resume();
    assert_eq!(attempts(AFTER_CALL), 2);
    assert_eq!(
        store.turn_attempt(AFTER_CALL).unwrap().unwrap().status,
        TurnStatus::Completed
    );
    assert!(daemon.interrupted_turns().unwrap().is_empty());
}

#[test]
fn a_cut_off_turn_answers_with_what_it_saved() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, model, store) = quiet(&root);
    let run = |session: &str, clean: bool| {
        let mut req = TurnRequest::new(session, "note it");
        req.inbound_key = Some("k".into());
        req.clean_context = clean;
        daemon
            .run_turn_unjournaled(&req, model.as_ref(), CancelToken::new())
            .unwrap()
    };

    save(
        &store,
        "replied",
        &[asked("k"), Message::assistant_text(REPLY)],
    );
    let replied = run("replied", false);
    assert_eq!((&*replied.status, &*replied.text), ("completed", REPLY));
    save(&store, "asks", &[asked("k"), call("note", json!({}))]);
    wait_for_approval(&store, "asks");
    assert_eq!(run("asks", false).status, "awaiting_approval");
    assert!(model.1.lock().unwrap().is_empty(), "the model isn't asked");
    let told = daemon.telemetry();
    assert!(told.iter().all(|event| event.name != "turn_preparation"));

    // The turn that answers for one that failed starts from its own message.
    save(&store, "failed", &[asked("k"), call("note", json!({}))]);
    assert_eq!(run("failed", true).text, REPLY);
    assert_eq!(model.1.lock().unwrap()[0].len(), 1);
}

/// Refuses every request, pointing at the last result in it.
struct RefusesLastResult;

impl ModelExecutor for RefusesLastResult {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
        let sent = req.sendable().messages;
        let at = (sent.iter().rposition(|m| m.content.iter().any(result))).unwrap();
        Err(ModelError::InvalidRequest(format!(
            "HTTP 400: messages.{at}.content.0: this block is refused"
        )))
    }
}

/// A restart answers the call a turn was cut off in. Until that is saved, no stored item is it,
/// though an older result with the same id whose output has left looks like it.
#[test]
fn a_result_a_restart_added_is_not_named_as_an_older_stored_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _, store) = quiet(&root);
    let left = ouro_mind::context::OUTPUT_LEFT;
    let older = [
        Message::user_text("note the shed"),
        call("note", json!({})),
        Message::user(vec![ContentBlock::tool_result("call_0", left, true)]),
        Message::assistant_text(REPLY),
    ];
    let run = |session: &str, steps: &[Message]| {
        save(&store, session, &[&older[..], steps].concat());
        let mut req = TurnRequest::new(session, "note it");
        req.inbound_key = Some("k".into());
        let failed = daemon.run_turn_unjournaled(&req, &RefusesLastResult, CancelToken::new());
        failed.unwrap_err().to_string()
    };

    let failed = run("cut-off", &[asked("k"), call("note", json!({}))]);
    assert!(failed.contains("this block is refused"), "{failed}");
    assert!(!failed.contains("[stored history item"), "{failed}");

    // One that was saved is named; items are numbered from 1.
    let noted = Message::user(vec![ContentBlock::tool_result("call_0", "noted", false)]);
    let failed = run("saved", &[asked("k"), call("note", json!({})), noted]);
    assert!(failed.contains("[stored history item 7]"), "{failed}");
}

#[test]
fn only_a_turn_still_wanted_goes_on_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let habit = "---\ntitle: Walk\nschedule: 1h\n---\nnote it\n";
    std::fs::create_dir_all(root.join("habits")).unwrap();
    std::fs::write(root.join("habits/walk.md"), habit).unwrap();
    let (daemon, model, store) = quiet(&root);
    // A habit that has never run is due now, whenever that is: its turn started at another time.
    cut_off(&store, "habit:walk", "habit:walk:5", 1, false);
    let done = Message::user(vec![ContentBlock::tool_result("call_0", "noted", false)]);
    let steps = [asked("habit:walk:5"), call("note", json!({})), done];
    save(&store, "habit:walk", &steps);
    cut_off(&store, "habit:gone", "habit:gone:5", 1, false);
    cut_off(&store, "scheduled:gone", "scheduled:gone:5", 1, false);
    cut_off(&store, "cli", "cli:cli:5", 1, true);

    assert!(daemon.interrupted_turns().unwrap().is_empty());
    let config = SchedulerConfig::default();
    let scheduler = BackgroundScheduler::new(Arc::clone(&daemon), model, config);
    let ticked = scheduler.tick();
    assert_eq!(ticked.habits_ran, ["walk"], "{ticked:?}");
    let turn = store.turn_attempt("habit:walk:5").unwrap().unwrap();
    assert_eq!(turn.status, TurnStatus::Completed);
    assert!(!root.join("notes.txt").exists(), "its call isn't repeated");
    for (key, why) in [
        ("habit:gone:5", "no longer on"),
        ("scheduled:gone:5", "no longer on"),
        ("cli:cli:5", "command running this turn was stopped"),
    ] {
        let turn = store.turn_attempt(key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Abandoned, "{key}");
        assert!(turn.last_error.unwrap().contains(why), "{key}");
    }
}

#[test]
fn a_superseded_pause_question_cannot_resume_after_a_second_restart() {
    for cancelled in [false, true] {
        restart_after_pause_change(cancelled);
    }
}

fn restart_after_pause_change(cancelled: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    std::fs::create_dir_all(root.join("habits")).unwrap();
    let path = root.join("habits/walk.md");
    std::fs::write(&path, "---\nstatus: paused\n---\nnote it\n").unwrap();
    let key = {
        let (daemon, model, store) = quiet(&root);
        BackgroundScheduler::new(daemon, model, SchedulerConfig::default()).tick();
        let task = store.list_scheduled_tasks().unwrap().remove(0);
        let session = format!("scheduled:{}", task.id);
        let key = format!("{session}:{}", task.next_run_ms.unwrap());
        cut_off(&store, &session, &key, 1, false);
        store.note_turn_step(&key, "v2-0.0.1").unwrap();
        if cancelled {
            store.cancel_scheduled_task(&task.id).unwrap();
        }
        key
    };
    std::fs::write(
        &path,
        "---\nstatus: paused\npause_reason: Replaced\npause_until: permanent\n---\nnote it\n",
    )
    .unwrap();
    for _ in 0..2 {
        let (daemon, model, store) = quiet(&root);
        assert!(daemon.interrupted_turns().unwrap().is_empty());
        let report = BackgroundScheduler::new(daemon, model, SchedulerConfig::default()).tick();
        assert!(
            report.tasks_ran.is_empty() && report.errors.is_empty(),
            "{report:?}"
        );
        assert_eq!(
            store.turn_attempt(&key).unwrap().unwrap().status,
            if cancelled {
                TurnStatus::Abandoned
            } else {
                TurnStatus::Completed
            }
        );
    }
}

/// A turn gives its watch a new script by cancelling the watch and starting another. Cut off in
/// between, it went unfinished and nobody was told (ouroboros#3553).
#[test]
fn a_turn_that_cancelled_its_own_task_goes_on_from_its_steps_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    std::fs::create_dir_all(root.join("habits")).unwrap();
    let habit = "---\ntitle: Walk\nschedule: 1h\nstatus: paused\n---\nnote it\n";
    std::fs::write(root.join("habits/walk.md"), habit).unwrap();
    let (daemon, _, store) = quiet(&root);
    let task: ScheduledTask = serde_json::from_value(json!({
        "id": "watch", "title": "Watch", "prompt": "note it", "schedule": "1m",
        "next_run_ms": 1000, "last_run_ms": null, "enabled": true, "one_shot": false,
        "status": "active",
    }))
    .unwrap();
    store.create_scheduled_task(&task).unwrap();
    store.cancel_scheduled_task("watch").unwrap();
    let keys = ["habit:walk:5", "scheduled:watch:1000"];
    for key in keys {
        let session = key.rsplit_once(':').unwrap().0;
        let done = Message::user(vec![ContentBlock::tool_result("call_0", "noted", false)]);
        save(
            &store,
            session,
            &[asked(key), call("note", json!({})), done],
        );
        cut_off(&store, session, key, 1, false);
        store.note_turn_step(key, "v2-0.0.1").unwrap();
    }
    // One that keeps being cut off without another step is over. No task looks after it, so the
    // agent is told.
    let stuck = "scheduled:watch:500";
    cut_off(&store, "scheduled:watch", stuck, 1, false);
    store.note_turn_step(stuck, "v2-0.0.1").unwrap();
    for _ in 0..3 {
        store.recover_incomplete(9).unwrap();
        store.begin_turn(stuck, 9, 1).unwrap();
    }
    drop(daemon);

    let (_daemon, model, _server) = start(&root, Arc::new(Stuck(None)));
    until_over(&store, &keys);
    // The turn that hears of the stuck one may already have made a call of its own.
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap_or_default();
    let repeated = |note: &str| ["habit:walk", "scheduled:watch"].contains(&note);
    assert!(!notes.lines().any(repeated), "a call was repeated: {notes}");
    let asked = model.1.lock().unwrap();
    for key in keys {
        let id = format!("turn:{key}");
        let of = |messages: &&Vec<Message>| messages[0].id.as_ref() == Some(&id);
        let mut of_turn = asked.iter().filter(of).peekable();
        assert!(of_turn.peek().is_some(), "{key}: {asked:?}");
        assert!(of_turn.all(|messages| messages.len() > 3), "{asked:?}");
    }
    drop(asked);
    let told = told(&store);
    assert!(
        matches!(&told[..], [one] if one.contains(stuck)),
        "{told:?}"
    );
}

#[test]
fn a_turn_another_machine_was_running_when_the_database_was_copied_is_left_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, model, store) = quiet(&root);
    store.set_machine("old-mac").unwrap();
    cut_off(&store, "desk", AFTER_CALL, 1, false);
    cut_off(&store, "desk", "every-time", 3, false);
    cut_off(&store, "desk", "failed", 1, false);
    store.fail_turn("failed", "no vault", 3).unwrap();
    store.set_machine("new-mac").unwrap();
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    for (key, why) in [
        (AFTER_CALL, "another machine"),
        ("every-time", "another machine"),
        ("failed", "no vault"),
    ] {
        let turn = store.turn_attempt(key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Abandoned, "{key}");
        assert!(turn.last_error.unwrap().contains(why), "{key}");
    }
    assert!(told(&store).is_empty(), "its own machine tells of it");
    assert!(model.1.lock().unwrap().is_empty(), "the model isn't asked");
}

#[test]
fn a_task_is_settled_by_what_its_turn_did_before_the_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, model, store) = quiet(&root);
    let task = |id: &str, to: Option<&str>| {
        let task: ScheduledTask = serde_json::from_value(json!({
            "id": id, "title": id, "prompt": "note it", "schedule": "1970-01-01T00:00:01Z",
            "next_run_ms": 1000, "last_run_ms": null, "enabled": true, "one_shot": true,
            "status": "active", "target_sense": to.map(|_| "imessage"),
            "target_conversation_id": to,
        }))
        .unwrap();
        store.create_scheduled_task(&task).unwrap();
        (format!("scheduled:{id}"), format!("scheduled:{id}:1000"))
    };
    // Finished, and cut off before its task was settled.
    let (session, key) = task("finished", None);
    cut_off(&store, &session, &key, 1, false);
    store.complete_turn(&key).unwrap();
    // Waiting for an approval.
    let (session, key) = task("asks", Some("sam"));
    save(&store, &session, &[asked(&key), call("note", json!({}))]);
    wait_for_approval(&store, &session);
    cut_off(&store, &session, &key, 1, false);
    store.complete_turn(&key).unwrap();
    // Sent, and given up after the third restart.
    let (session, key) = task("sent", Some("sam"));
    let to = json!({"sense": "imessage", "conversation_id": "sam", "text": "Time to go"});
    let receipt = r#"{"delivered": true}"#;
    let sent = Message::user(vec![ContentBlock::tool_result("call_0", receipt, false)]);
    save(
        &store,
        &session,
        &[asked(&key), call("send_message", to), sent],
    );
    cut_off(&store, &session, &key, 3, false);

    daemon.interrupted_turns().unwrap();
    let config = SchedulerConfig::default();
    let ticked = BackgroundScheduler::new(daemon, model.clone(), config).tick();
    let status = |id: &str| store.get_scheduled_task(id).unwrap().unwrap().body.status;
    assert_eq!(status("finished"), "completed", "{ticked:?}");
    assert_eq!(status("sent"), "completed", "{ticked:?}");
    assert_ne!(status("asks"), "active", "it isn't run again: {ticked:?}");
    assert!(model.1.lock().unwrap().is_empty(), "no turn runs again");
}

/// The daemon that starts once three in a row stopped in the run of `task` that is due, and what
/// its first pass did.
fn stopped_three_times(
    root: &Path,
    clock: &Arc<ManualClock>,
    task: &str,
) -> (BackgroundScheduler, Arc<NoteModel>, Vec<String>) {
    let stuck = Arc::new(Stuck(None));
    let store = ArcStore::open_bundle(root).unwrap();
    let due = observed_task(&store, task).next_run_ms.unwrap();
    clock.advance(due.saturating_sub(clock.now_ms()));
    let session = format!("scheduled:{task}");
    cut_off(&store, &session, &format!("{session}:{due}"), 3, false);
    let tool = NoteTool(root.join("notes.txt"), Arc::clone(&stuck));
    let daemon = Daemon::open(root).unwrap().with_clock(clock.clone());
    let daemon = Arc::new(daemon.with_tools(Box::new(tool)));
    daemon.interrupted_turns().unwrap();
    let model = Arc::new(NoteModel(stuck, Mutex::default()));
    let config = SchedulerConfig {
        max_runs_per_tick: 1,
        ..SchedulerConfig::default()
    };
    let scheduler = BackgroundScheduler::new(daemon, model.clone(), config);
    let ticked = scheduler.tick();
    assert_eq!(ticked.tasks_ran, [task], "{ticked:?}");
    (scheduler, model, ticked.errors)
}

/// The tasks that tell of one that was lost.
fn told_of_cut_off(store: &ArcStore, id: &str) -> Vec<ScheduledTask> {
    let mut tasks = store.list_scheduled_tasks().unwrap();
    tasks.retain(|t| t.id.starts_with(&format!("cut-off-{id}")));
    tasks
}

#[test]
fn a_one_time_task_given_up_after_restarts_runs_again_knowing_it_may_have_acted() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let clock = Arc::new(ManualClock::new(5_000));
    store.create_scheduled_task(&reminder()).unwrap();
    // Its call may have gone through: nothing says how it ended.
    let steps = [asked(REMINDER), call("note", json!({}))];
    save(&store, "scheduled:rem-1", &steps);
    let (scheduler, model, _) = stopped_three_times(&root, &clock, "rem-1");
    let task = observed_task(&store, "rem-1");
    assert_eq!((&*task.status, task.enabled), ("active", true), "{task:?}");
    assert!(task.next_run_ms.unwrap() > clock.now_ms(), "not at once");
    assert!(model.1.lock().unwrap().is_empty());

    clock.advance(task.next_run_ms.unwrap() - clock.now_ms());
    assert_eq!(scheduler.tick().tasks_ran, ["rem-1"]);
    assert_eq!(observed_task(&store, "rem-1").status, "completed");
    let asked = model.1.lock().unwrap();
    let sent = asked.last().unwrap();
    let prompt = sent.last().unwrap().text();
    assert!(prompt.contains("may already have sent"), "{prompt}");
    assert!(sent.iter().any(Message::has_tool_use), "it sees the call");
    assert!(told_of_cut_off(&store, "rem-1").is_empty());
}

#[test]
fn a_one_time_task_restarts_always_cut_off_is_told_and_so_it_stays_until_heard() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let clock = Arc::new(ManualClock::new(5_000));
    store.create_scheduled_task(&reminder()).unwrap();
    let mut to_a_chat = reminder();
    to_a_chat.id = "rem-2".into();
    to_a_chat.target_sense = Some("imessage".into());
    to_a_chat.target_conversation_id = Some("sam".into());
    for id in ["rem-1", "rem-2"] {
        if id == "rem-2" {
            store.create_scheduled_task(&to_a_chat).unwrap();
        }
        for _ in 0..2 {
            stopped_three_times(&root, &clock, id);
            assert_eq!(observed_task(&store, id).status, "active");
            assert!(told_of_cut_off(&store, id).is_empty());
        }
        let (_, _, errors) = stopped_three_times(&root, &clock, id);
        assert_eq!(observed_task(&store, id).status, "failed");
        let unsure = errors
            .iter()
            .any(|e| e.contains("may or may not have reached"));
        assert_eq!(unsure, id == "rem-2", "{errors:?}");
        let told = told_of_cut_off(&store, id);
        let [one] = &told[..] else {
            panic!("{id}: {told:?}");
        };
        let session = format!("scheduled:{id}");
        for says in ["note it", "already have done part", &session] {
            assert!(one.prompt.contains(says), "{says}: {}", one.prompt);
        }
        assert_eq!(one.prompt.contains("`sam`"), id == "rem-2");
        let unknown = one.prompt.contains("whether it was sent isn't known");
        assert_eq!(unknown, id == "rem-2", "{}", one.prompt);
        assert!(!one.prompt.contains("Not delivered"), "{}", one.prompt);

        // However often that one is cut off too, it isn't lost.
        for _ in 0..5 {
            stopped_three_times(&root, &clock, &one.id);
            assert_eq!(observed_task(&store, &one.id).status, "active");
        }
        let (daemon, model, _) = quiet(&root);
        let scheduler = BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
        assert_eq!(scheduler.tick().tasks_ran, [one.id.as_str()]);
        assert_eq!(observed_task(&store, &one.id).status, "completed");
        assert!(!model.1.lock().unwrap().is_empty());
        assert_eq!(told_of_cut_off(&store, id).len(), 1, "told once");
    }
}

/// A model that is asked, and fails. It may have its task cancelled first.
struct Fails(Option<ArcStore>);

impl ModelExecutor for Fails {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        if let Some(store) = &self.0 {
            store.cancel_scheduled_task("rem-1").unwrap();
        }
        Err(ModelError::Invalid("not supported".into()))
    }
}

/// Runs the task that is due with a model that fails.
fn fails(root: &Path, clock: &Arc<ManualClock>, id: &str, store: Option<ArcStore>) {
    let due = observed_task(&ArcStore::open_bundle(root).unwrap(), id).next_run_ms;
    clock.advance(due.unwrap().saturating_sub(clock.now_ms()));
    let daemon = Daemon::open(root).unwrap().with_clock(clock.clone());
    let config = SchedulerConfig {
        max_runs_per_tick: 1,
        ..SchedulerConfig::default()
    };
    let model = Arc::new(Fails(store));
    let ticked = BackgroundScheduler::new(Arc::new(daemon), model, config).tick();
    assert_eq!(ticked.tasks_ran, [id], "{ticked:?}");
}

#[test]
fn a_task_cut_off_and_then_cancelled_is_not_told_of_and_one_that_then_fails_is() {
    for cancelled in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let store = ArcStore::open_bundle(&root).unwrap();
        let clock = Arc::new(ManualClock::new(5_000));
        store.create_scheduled_task(&reminder()).unwrap();
        for _ in 0..2 {
            stopped_three_times(&root, &clock, "rem-1");
        }
        let cancels = cancelled.then(|| ArcStore::open_bundle(&root).unwrap());
        fails(&root, &clock, "rem-1", cancels);
        let told = told_of_cut_off(&store, "rem-1");
        assert_eq!(told.is_empty(), cancelled, "{told:?}");
        let Some(one) = told.first() else { continue };
        assert!(one.prompt.contains("not supported"), "{}", one.prompt);
        // Being cut off uses up none of its own tries.
        for _ in 0..3 {
            stopped_three_times(&root, &clock, &one.id);
        }
        fails(&root, &clock, &one.id, None);
        assert_eq!(observed_task(&store, &one.id).status, "active");
    }
}

#[test]
fn a_notice_with_a_chat_that_failed_twice_is_still_tried_again_when_restarts_cut_it_off() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let clock = Arc::new(ManualClock::new(5_000));
    let mut notice = reminder();
    notice.id = "cut-off-rem-1-5".into();
    notice.target_sense = Some("imessage".into());
    notice.target_conversation_id = Some("sam".into());
    store.create_scheduled_task(&notice).unwrap();
    for _ in 0..2 {
        fails(&root, &clock, &notice.id, None);
    }
    for _ in 0..3 {
        stopped_three_times(&root, &clock, &notice.id);
        assert_eq!(observed_task(&store, &notice.id).status, "active");
    }
    fails(&root, &clock, &notice.id, None);
    assert_eq!(observed_task(&store, &notice.id).status, "active");
}

/// A model whose turn ends with these events, or is refused.
struct Ends(Option<Vec<ModelEvent>>, Mutex<Vec<Vec<Message>>>);

impl ModelExecutor for Ends {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.1.lock().unwrap().push(req.messages.clone());
        let refused = || ModelError::Refused("not this".into());
        Ok(Box::new(
            self.0.clone().ok_or_else(refused)?.into_iter().map(Ok),
        ))
    }
}

/// friends isn't told that a turn was refused, so it quoted the message as still owed to every
/// later turn of the chat, and each was refused for it (ouroboros#5586).
#[test]
fn a_refused_message_is_not_quoted_by_friends_to_the_chats_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let _heard = listened(&root);
    std::fs::write(root.join("quotes"), "").unwrap();
    let model = Arc::new(Ends(None, Mutex::default()));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, _outbox, clock) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
    let asked = |words: &str| {
        let asked = model.1.lock().unwrap();
        let mut told = asked.iter().map(|m| serde_json::to_string(m).unwrap());
        told.rfind(|told| told.contains(words))
    };
    say(&sense, "m1", "SECRET", NOON);
    until("the first has no turn", &root, || asked("SECRET").is_some());
    assert!(host.wait_idle(PATIENCE));
    clock.advance(2 * MIN);
    say(&sense, "m2", "what about lunch", NOON + 2 * MIN);
    until("the second has no turn", &root, || {
        asked("about lunch").is_some()
    });
    assert!(host.wait_idle(PATIENCE));
    let told = asked("about lunch").unwrap();
    assert!(!told.contains("SECRET"), "{told}");
    assert!(
        told.contains("Sam wrote to you 120s ago (words left out: the model refused a turn here)"),
        "{told}"
    );
    assert!(told.contains("0s ago (\\\"what about lunch\\\")"), "{told}");
    sense.shutdown();
    host.shutdown();
}

/// On 2027-01-02 a busy chat opened at 20,639 tokens with every line of friends' picture in it.
#[test]
fn a_turn_with_no_room_keeps_what_friends_says_cannot_wait_and_counts_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let _heard = listened(&root);
    let parts = json!([
        {"text": "Norm: no calls after nine."},
        {"text": "\nSam (family)"},
        {"text": ": likes long walks", "waits": "about", "count": 1},
        {"text": "; keeps bees", "waits": "about", "count": 1},
        {"text": "\nYou promised Sam the plan by noon."},
        {"text": "\nWho is where now: Sam is at the lake", "waits": "where", "count": 1},
        {"text": "\n9 more promises: call now", "waits": "promises", "count": 9},
        {"text": "\n79 more norms and 3 more impressions: call impressions", "waits": "norms", "count": 82},
    ]);
    let text = |waits: bool| -> String {
        let parts = parts.as_array().unwrap().iter();
        let parts = parts.filter(|p| waits || p["waits"].is_null());
        parts.map(|p| p["text"].as_str().unwrap()).collect()
    };
    let picture = json!({"text": text(true), "parts": parts});
    std::fs::write(root.join("picture.json"), picture.to_string()).unwrap();
    let says = ModelEvent::TextDelta(REPLY.into());
    let ends = vec![says, ModelEvent::Stop(StopReason::EndTurn)];
    let model = Arc::new(Ends(Some(ends), Mutex::default()));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, _outbox, clock) = chatting(&root, Arc::new(Stuck(None)), brain, NOON);
    let asked = |id: &str, words: &str| {
        say(&sense, id, words, clock.now_ms());
        let told = || {
            let asked = model.1.lock().unwrap();
            let all = asked.iter().flatten().map(Message::text);
            all.into_iter().find(|text| text.contains(words))
        };
        until("the message has no turn", &root, || told().is_some());
        assert!(host.wait_idle(PATIENCE));
        clock.advance(2 * MIN);
        told().unwrap()
    };
    let left = "- not shown, for room";
    let seen = asked("m1", "what about lunch");
    assert!(seen.contains(&text(true)) && !seen.contains(left), "{seen}");

    let saved = root.join("state/opening.json");
    let mut opening: Value = serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap();
    opening["scale"] = json!(50.0);
    std::fs::write(&saved, opening.to_string()).unwrap();
    let seen = asked("m2", "and what about supper");
    assert!(seen.contains(&text(false)), "{seen}");
    assert!(!seen.contains("bees") && !seen.contains("lake"), "{seen}");
    let count = "- not shown, for room: 2 things about the people here, 1 person's whereabouts, \
                 82 more norms and impressions, 9 more promises, not due yet (for both, call impressions with \
                 the person, or with room \"imessage:sam\"). `peek_session {}` gives them first.";
    assert!(seen.contains(count), "{seen}");
    let kept = || -> Vec<String> {
        let files = std::fs::read_dir(root.join("state/left-out"))
            .into_iter()
            .flatten();
        files
            .map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap())
            .collect()
    };
    let gone = [
        "Sam (family): likes long walks; keeps bees",
        "Who is where now: Sam is at the lake",
        "9 more promises: call now",
        "79 more norms and 3 more impressions: call impressions",
    ];
    let [lines] = &kept()[..] else {
        panic!("one chat's lines");
    };
    // After whom they were for.
    assert_eq!(lines.split_once('\n').unwrap().1, gone.join("\n"));

    // The next turn has room again, so nothing stays behind from this one.
    opening["scale"] = json!(1.0);
    std::fs::write(&saved, opening.to_string()).unwrap();
    let seen = asked("m3", "and breakfast");
    assert!(seen.contains(&text(true)) && !seen.contains(left), "{seen}");
    assert_eq!(kept(), [""; 0]);
    sense.shutdown();
    host.shutdown();
}

/// One that was refused is told of without its words, which would be refused too. One that waits
/// for a yes may still send.
#[test]
fn a_reminder_cut_off_that_then_ends_without_sending_is_told_of() {
    let says = ModelEvent::TextDelta(REPLY.into());
    let signs = ModelEvent::Block(ContentBlock::tool_use("call_0", "sign", json!({})));
    for (events, told) in [
        (Some(vec![says, ModelEvent::Stop(StopReason::EndTurn)]), 1),
        (None, 1),
        (Some(vec![signs, ModelEvent::Stop(StopReason::ToolUse)]), 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let store = ArcStore::open_bundle(&root).unwrap();
        let clock = Arc::new(ManualClock::new(5_000));
        let mut to_a_chat = reminder();
        to_a_chat.target_sense = Some("imessage".into());
        to_a_chat.target_conversation_id = Some("sam".into());
        store.create_scheduled_task(&to_a_chat).unwrap();
        for _ in 0..2 {
            stopped_three_times(&root, &clock, "rem-1");
        }
        clock.advance(600_000);
        let tool = NoteTool(root.join("notes.txt"), Arc::new(Stuck(None)));
        let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
        let daemon = Arc::new(daemon.with_tools(Box::new(tool)));
        let model = Arc::new(Ends(events, Mutex::default()));
        let config = SchedulerConfig {
            max_runs_per_tick: 1,
            ..SchedulerConfig::default()
        };
        let ticked = BackgroundScheduler::new(daemon, model.clone(), config).tick();
        assert_eq!(
            observed_task(&store, "rem-1").status,
            "failed",
            "{ticked:?}"
        );
        let asked = model.1.lock().unwrap();
        let prompt = asked[0].last().unwrap().text();
        assert!(prompt.contains("may already have sent"), "{prompt}");
        assert!(!prompt.contains("did not deliver it"), "{prompt}");
        let notices = told_of_cut_off(&store, "");
        assert_eq!(notices.len(), told, "{ticked:?}");
        if let (Some(one), None) = (notices.first(), &model.0) {
            assert!(!one.prompt.contains("note it"), "{}", one.prompt);
            assert!(one.prompt.contains("`sam`"), "{}", one.prompt);
        } else if let Some(one) = notices.first() {
            let says = "may have sent it. This one didn't";
            assert!(one.prompt.contains(says), "{}", one.prompt);
            assert!(!one.prompt.contains("Not delivered"), "{}", one.prompt);
            let unsure = |e: &String| e.contains("may or may not have reached");
            assert!(ticked.errors.iter().any(unsure), "{ticked:?}");
        }
        let signed = store.list_approvals(None).unwrap().len();
        let waits = ticked.errors.iter().any(|e| {
            e.contains("waiting for approval") && e.contains("may or may not have reached")
        });
        assert_eq!(signed > 0, waits, "{ticked:?}");
        let sure = |e: &String| e.contains("was not delivered");
        assert!(!ticked.errors.iter().any(sure), "{ticked:?}");
    }
}

#[test]
fn a_task_cut_off_and_then_stopped_for_going_in_circles_is_told_of() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let clock = Arc::new(ManualClock::new(5_000));
    store.create_scheduled_task(&reminder()).unwrap();
    stopped_three_times(&root, &clock, "rem-1");
    clock.advance(600_000);
    let tool = NoteTool(root.join("notes.txt"), Arc::new(Stuck(None)));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let daemon = Arc::new(daemon.with_tools(Box::new(tool)));
    let again = ModelEvent::Block(ContentBlock::tool_use("call_0", "note", json!({})));
    let events = vec![again, ModelEvent::Stop(StopReason::ToolUse)];
    let model = Arc::new(Ends(Some(events), Mutex::default()));
    let config = SchedulerConfig {
        max_runs_per_tick: 1,
        ..SchedulerConfig::default()
    };
    let ticked = BackgroundScheduler::new(daemon, model, config).tick();
    let last = store.latest_habit_receipt("rem-1").unwrap().unwrap();
    assert_eq!(last.outcome, "loop_broken", "{ticked:?}");
    assert_eq!(told_of_cut_off(&store, "rem-1").len(), 1, "{ticked:?}");
}

/// What failed the task may still fail what tells of it, so that is tried until it is heard.
#[test]
fn a_one_time_task_that_fails_every_try_is_told_once_when_the_agent_can_run_again() {
    for to in [None, Some("sam")] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let store = ArcStore::open_bundle(&root).unwrap();
        let clock = Arc::new(ManualClock::new(5_000));
        let mut task = reminder();
        task.target_sense = to.map(|_| "imessage".into());
        task.target_conversation_id = to.map(str::to_string);
        store.create_scheduled_task(&task).unwrap();
        for _ in 0..3 {
            assert!(told_of_cut_off(&store, "rem-1").is_empty());
            fails(&root, &clock, "rem-1", None);
        }
        assert_eq!(observed_task(&store, "rem-1").status, "failed");
        let told = told_of_cut_off(&store, "");
        let [one] = &told[..] else {
            panic!("{told:?}");
        };
        for says in ["note it", "not supported", "won't be tried again"] {
            assert!(one.prompt.contains(says), "{says}: {}", one.prompt);
        }
        assert_eq!(one.prompt.contains("`sam`"), to.is_some());
        assert!(!one.prompt.contains("was cut off"), "{}", one.prompt);

        for _ in 0..8 {
            fails(&root, &clock, &one.id, None);
            let waits = observed_task(&store, &one.id);
            assert_eq!(waits.status, "active");
            let wait = waits.next_run_ms.unwrap() - clock.now_ms();
            assert!((60_000..=3_600_000).contains(&wait), "{wait}");
        }
        assert_eq!(told_of_cut_off(&store, "").len(), 1, "nothing tells of it");
        let (daemon, model, _) = quiet(&root);
        let scheduler = BackgroundScheduler::new(daemon, model.clone(), SchedulerConfig::default());
        assert_eq!(scheduler.tick().tasks_ran, [one.id.as_str()]);
        assert_eq!(observed_task(&store, &one.id).status, "completed");
        let asked = model.1.lock().unwrap();
        assert!(asked[0].last().unwrap().text().contains("note it"));
        assert!(scheduler.tick().tasks_ran.is_empty());
        assert_eq!(told_of_cut_off(&store, "").len(), 1, "told once");
    }
}

/// A model that refuses what a lost task was for would leave the agent knowing nothing.
#[test]
fn what_tells_of_a_lost_task_is_told_without_its_words_once_a_model_refuses_them() {
    for guest in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let store = ArcStore::open_bundle(&root).unwrap();
        let clock = Arc::new(ManualClock::new(5_000));
        let mut task = reminder();
        task.target_sense = Some("imessage".into());
        task.target_conversation_id = Some("sam".into());
        task.trust = guest.then(|| "friend".into());
        store.create_scheduled_task(&task).unwrap();
        for _ in 0..3 {
            fails(&root, &clock, "rem-1", None);
        }
        let told = told_of_cut_off(&store, "rem-1").remove(0);
        // Why it failed can name what a guest isn't shown.
        assert_eq!(told.prompt.contains("not supported"), !guest, "{told:?}");
        let tick = || {
            clock.advance(600_000);
            let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
            let model = Arc::new(Ends(None, Mutex::default()));
            let config = SchedulerConfig {
                max_runs_per_tick: 1,
                ..SchedulerConfig::default()
            };
            BackgroundScheduler::new(Arc::new(daemon), model, config)
                .tick()
                .tasks_ran
        };
        assert_eq!(tick(), [told.id.as_str()]);
        let wordless = told_of_cut_off(&store, "refused-rem-1");
        let [one] = &wordless[..] else {
            panic!("{wordless:?}");
        };
        assert!(one.prompt.contains("`rem-1`") && one.prompt.contains("`sam`"));
        for words in [&one.title, &one.prompt] {
            assert!(!words.to_lowercase().contains("note it"), "{words}");
        }
        assert_eq!(one.trust, told.trust);
        assert_eq!(tick(), [one.id.as_str()]);
        assert!(tick().is_empty());
        assert_eq!(told_of_cut_off(&store, "").len(), 2, "nothing tells of it");
    }
}

/// Going in circles ends a task at its first run. A daemon that stops before it settles the task
/// leaves that to the next one.
#[test]
fn a_task_that_ended_early_is_told_of_also_when_the_daemon_stopped_before_it_was_settled() {
    for stopped in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let store = ArcStore::open_bundle(&root).unwrap();
        store.create_scheduled_task(&reminder()).unwrap();
        let again = ModelEvent::Block(ContentBlock::tool_use("call_0", "note", json!({})));
        let events = vec![again, ModelEvent::Stop(StopReason::ToolUse)];
        let model = Arc::new(Ends(Some(events), Mutex::default()));
        if stopped {
            let (daemon, ..) = quiet(&root);
            let mut run = TurnRequest::new("scheduled:rem-1", "note it");
            run.inbound_key = Some(REMINDER.into());
            let ran = daemon.try_run_scheduled_turn_arc(&run, model.clone());
            assert_eq!(ran.unwrap().unwrap().status, "loop_broken");
        }
        let asked = model.1.lock().unwrap().len();
        let (daemon, ..) = quiet(&root);
        let config = SchedulerConfig {
            max_runs_per_tick: 1,
            ..SchedulerConfig::default()
        };
        let ticked = BackgroundScheduler::new(daemon, model.clone(), config).tick();
        assert_eq!(ticked.tasks_ran, ["rem-1"], "{ticked:?}");
        let more = model.1.lock().unwrap().len() > asked;
        assert_eq!(more, !stopped, "a run that ended isn't run again");
        let last = store.latest_habit_receipt("rem-1").unwrap().unwrap();
        assert_eq!(last.outcome, "loop_broken", "{ticked:?}");
        assert!(!last.summary.is_empty());
        assert_eq!(observed_task(&store, "rem-1").status, "failed");
        let told = told_of_cut_off(&store, "");
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].prompt.contains(&last.summary), "{}", told[0].prompt);
    }
}

/// The turn that says a message was refused may do nothing else, and what told of it could.
#[test]
fn a_refusals_notice_that_is_cut_off_is_tried_again_and_never_told_by_another_task() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let clock = Arc::new(ManualClock::new(5_000));
    for (id, to) in [("refusal-1", None), ("refusal-2", Some("sam"))] {
        let mut notice = reminder();
        notice.id = id.into();
        notice.target_sense = to.map(|_| "imessage".into());
        notice.target_conversation_id = to.map(str::to_string);
        store.create_scheduled_task(&notice).unwrap();
        for _ in 0..5 {
            stopped_three_times(&root, &clock, id);
            assert_eq!(observed_task(&store, id).status, "active");
        }
        assert!(told_of_cut_off(&store, "").is_empty());
        store.cancel_scheduled_task(id).unwrap();
    }
}

#[test]
fn scheduled_looks_at_an_in_doubt_session_do_not_record_preparation() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, model, store) = quiet(&root);
    let old = lives_until_told_to_end();
    cut_off_in(old.id(), &store, "scheduled:rem-1", REMINDER, 1, false);
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    let count = || {
        store
            .query_readonly(
                "SELECT count(*) AS n FROM daemon_events WHERE kind = 'turn_preparation'",
                ouro_arc::QueryOptions::default(),
            )
            .unwrap()
            .rows[0]["n"]
            .as_u64()
            .unwrap()
    };
    let before = count();
    let request = TurnRequest::new("scheduled:rem-1", "note it");
    for _ in 0..4 {
        assert!(
            daemon
                .try_run_scheduled_turn_arc(&request, model.clone())
                .unwrap()
                .is_none()
        );
    }
    let after = count();
    end(old);
    assert_eq!(after, before);
}

#[test]
fn a_turn_whose_daemon_may_still_live_goes_on_once_it_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, model, store) = quiet(&root);
    let reminder: ScheduledTask = serde_json::from_value(json!({
        "id": "rem-1", "title": "Note it", "prompt": "note it",
        "schedule": "1970-01-01T00:00:01Z", "next_run_ms": 1000, "last_run_ms": null,
        "enabled": true, "one_shot": true, "status": "active",
    }))
    .unwrap();
    store.create_scheduled_task(&reminder).unwrap();
    let old = lives_until_told_to_end();
    cut_off_in(old.id(), &store, "desk", AFTER_CALL, 1, false);
    cut_off_in(old.id(), &store, "scheduled:rem-1", REMINDER, 1, false);
    // The old daemon works on another wake of this one, so its conversation is taken too.
    let wake = "scheduled:rem-2:500";
    cut_off_in(old.id(), &store, "scheduled:rem-2", wake, 1, false);
    let mut second = reminder.clone();
    second.id = "rem-2".into();
    store.create_scheduled_task(&second).unwrap();

    let config = SchedulerConfig::default();
    let scheduler = BackgroundScheduler::new(Arc::clone(&daemon), model, config);
    let task = || store.get_scheduled_task("rem-1").unwrap().unwrap().body;
    for _ in 0..2 {
        assert!(daemon.interrupted_turns().unwrap().is_empty());
        // The scheduler leaves the reminder due, rather than settle it by a turn it can't see.
        let ticked = scheduler.tick();
        assert_eq!(ticked.skipped_session_busy, 2, "{ticked:?}");
        assert!(
            store
                .turn_attempt("scheduled:rem-2:1000")
                .unwrap()
                .is_none()
        );
        assert_eq!(task().status, "active");
    }

    // One that came in since the first look is another's to run, and is left alone.
    cut_off(&store, "kitchen", IN_CALL, 1, false);
    end(old);
    let turns = daemon.interrupted_turns().unwrap();
    let keys: Vec<_> = turns.iter().map(|t| t.session.as_str()).collect();
    assert_eq!(keys, ["desk"]);
    let ticked = scheduler.tick();
    assert_eq!(ticked.tasks_ran, ["rem-1", "rem-2"], "{ticked:?}");
    let went_on = store.turn_attempt(wake).unwrap().unwrap();
    assert_eq!(went_on.status, TurnStatus::Completed);
    assert_eq!(task().status, "completed");
    let untouched = store.turn_attempt(IN_CALL).unwrap().unwrap();
    assert_eq!(untouched.status, TurnStatus::Running);
    assert!(daemon.interrupted_turns().unwrap().is_empty());
}

#[cfg(windows)]
#[test]
fn windows_unreadable_exit_proof_only_holds_its_known_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _, store) = quiet(&root);
    let gates = root.join("state/foreground-jobs");
    std::fs::create_dir_all(&gates).unwrap();
    let path = gates.join("lost.job");
    std::fs::write(
        &path,
        "{\"session\":\"desk\",\"invocation\":\"lost\"}\nobserving\n",
    )
    .unwrap();
    daemon.interrupted_turns().unwrap();
    std::fs::write(path, [0xff]).unwrap();
    cut_off(&store, "desk", AFTER_CALL, 1, false);
    cut_off(&store, "kitchen", IN_CALL, 1, false);
    let replacement = Daemon::open(&root).unwrap();
    let recovered = replacement.interrupted_turns().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].session, "kitchen");
    assert_eq!(
        replacement.status().unwrap()["waiting_for_foreground_exit"][0],
        "desk"
    );
}

#[cfg(windows)]
#[test]
fn windows_lost_observer_keeps_only_its_scheduled_task_in_doubt() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, model, store) = quiet(&root);
    for id in ["rem-1", "other"] {
        let task: ScheduledTask = serde_json::from_value(json!({
            "id": id, "title":"Synthetic", "prompt":"note it",
            "schedule":"1970-01-01T00:00:01Z", "next_run_ms":1000, "last_run_ms":null,
            "enabled":true, "one_shot":true, "status":"active",
        }))
        .unwrap();
        store.create_scheduled_task(&task).unwrap();
    }
    cut_off(&store, "scheduled:rem-1", REMINDER, 1, false);
    let gates = root.join("state/foreground-jobs");
    std::fs::create_dir_all(&gates).unwrap();
    let gate = gates.join("previous.job");
    std::fs::write(
        &gate,
        format!(
            "{}\nobserving\n",
            json!({"session":"scheduled:rem-1","invocation":"previous"})
        ),
    )
    .unwrap();
    let scheduler =
        BackgroundScheduler::new(Arc::clone(&daemon), model, SchedulerConfig::default());
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    assert_eq!(scheduler.tick().tasks_ran, ["other"]);
    std::fs::rename(&gate, gates.join("moved")).unwrap();
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    assert!(scheduler.tick().tasks_ran.is_empty());
    let replacement = Daemon::open(&root).unwrap();
    assert!(replacement.interrupted_turns().unwrap().is_empty());
    assert_eq!(
        replacement.status().unwrap()["waiting_for_foreground_exit"][0],
        "scheduled:rem-1"
    );
    assert_eq!(store.turn_attempt(REMINDER).unwrap().unwrap().attempts, 1);
    assert_eq!(
        store
            .get_scheduled_task("rem-1")
            .unwrap()
            .unwrap()
            .body
            .next_run_ms,
        Some(1000)
    );
    std::fs::OpenOptions::new()
        .append(true)
        .open(gates.join("moved"))
        .unwrap()
        .write_all(b"exited\n")
        .unwrap();
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    assert_eq!(scheduler.tick().tasks_ran, ["rem-1"]);
    assert_eq!(store.turn_attempt(REMINDER).unwrap().unwrap().attempts, 2);
}

/// A model whose provider is down.
struct Down;

impl ModelExecutor for Down {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        Err(ModelError::Invalid("not supported".into()))
    }
}

#[test]
fn a_scheduled_run_that_failed_is_over_and_a_turn_someone_asked_for_can_be_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _, store) = quiet(&root);
    let run = |key: &str| {
        let mut req = TurnRequest::new("desk", "note it");
        req.inbound_key = Some(key.into());
        daemon.try_run_scheduled_turn_arc(&req, Arc::new(Down))
    };
    for (key, left) in [
        ("habit:walk:5", TurnStatus::Abandoned),
        ("mcp:desk:5", TurnStatus::Pending),
    ] {
        assert!(run(key).is_err());
        assert_eq!(store.turn_attempt(key).unwrap().unwrap().status, left);
    }
    // One an earlier build left pending is settled at start, with why it failed.
    let key = "scheduled:rem-1:5";
    cut_off(&store, "scheduled:rem-1", key, 1, false);
    store.fail_turn(key, "stale", 3).unwrap();
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    let turn = store.turn_attempt(key).unwrap().unwrap();
    assert_eq!(turn.status, TurnStatus::Abandoned);
    assert_eq!(turn.last_error.as_deref(), Some("stale"));
    let asked = store.turn_attempt("mcp:desk:5").unwrap().unwrap();
    assert_eq!(asked.status, TurnStatus::Pending);
}

#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_in_tasks() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let (_daemon, _model, _server) = start(Path::new(line.trim()), Arc::clone(&stuck));
    stuck.wait_for(3);
    println!("{STUCK}");
    std::thread::sleep(PATIENCE);
}

#[test]
fn a_daemon_killed_in_several_tasks_goes_on_with_each_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let ids = ["rem-1", "rem-2", "rem-3"];
    for id in ids {
        let task: ScheduledTask = serde_json::from_value(json!({
            "id": id, "title": "Note it", "prompt": "note it",
            "schedule": "1970-01-01T00:00:01Z", "next_run_ms": 1000, "last_run_ms": null,
            "enabled": true, "one_shot": true, "status": "active",
        }))
        .unwrap();
        store.create_scheduled_task(&task).unwrap();
    }
    let mut dying = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "restart_resumes_turns::daemon_that_dies_in_tasks",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(dying.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
    let mut lines = BufReader::new(dying.stdout.take().unwrap()).lines();
    assert!(lines.any(|line| line.unwrap().contains(STUCK)));
    dying.kill().unwrap();
    dying.wait().unwrap();
    let status = |id: &str| observed_task(&store, id).status;
    assert_eq!(ids.map(status), ["running", "running", "running"]);
    let (_daemon, _model, server) = start(&root, Arc::new(Stuck(None)));
    let give_up = Instant::now() + PATIENCE;
    while ids.iter().any(|id| status(id) != "completed") {
        assert!(Instant::now() < give_up, "{:?}", ids.map(status));
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(server);
    for id in ids {
        let turn = store
            .turn_attempt(&format!("scheduled:{id}:1000"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (turn.status, turn.attempts),
            (TurnStatus::Completed, 2),
            "{id}"
        );
        let saved = store
            .session_history_blob(&format!("scheduled:{id}"))
            .unwrap()
            .unwrap();
        let history: Vec<Message> = serde_json::from_str(&saved).unwrap();
        let replies = history.iter().filter(|m| m.text() == REPLY).count();
        assert_eq!(replies, 1, "{id}");
    }
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    let mut noted: Vec<&str> = notes.lines().collect();
    noted.sort_unstable();
    assert_eq!(
        noted,
        ["scheduled:rem-1", "scheduled:rem-2", "scheduled:rem-3"]
    );
}

#[test]
#[ignore = "bounded child-process helper for two active habits"]
fn daemon_that_dies_in_habits() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let (_daemon, _model, _server) = start(Path::new(line.trim()), Arc::clone(&stuck));
    stuck.wait_for(2);
    println!("{STUCK}");
    std::io::stdout().flush().unwrap();
    std::thread::sleep(PATIENCE);
}

#[test]
fn restarting_during_two_active_habits_loses_neither_and_repeats_no_saved_work() {
    use crate::turn_watchdog::stop_and_reap;

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    std::fs::create_dir_all(root.join("habits")).unwrap();
    for id in ["first", "second"] {
        std::fs::write(
            root.join(format!("habits/{id}.md")),
            "---\ncadence: 1h\nlastRun: 1970-01-01T00:00:00Z\n---\nnote it\n",
        )
        .unwrap();
    }
    let log_path = dir.path().join("two-habits.log");
    let mut dying = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "restart_resumes_turns::daemon_that_dies_in_habits",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(std::fs::File::create(&log_path).unwrap())
        .spawn()
        .unwrap();
    writeln!(dying.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
    let deadline = Instant::now() + PATIENCE;
    let ready = loop {
        let log = std::fs::read_to_string(&log_path).unwrap();
        if log.contains(STUCK) {
            break true;
        }
        if dying.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let reaped = stop_and_reap(&mut dying);
    assert!(
        ready,
        "{reaped}: {}",
        std::fs::read_to_string(&log_path).unwrap()
    );

    let store = ArcStore::open_bundle(&root).unwrap();
    for id in ["first", "second"] {
        let turn = store
            .turn_attempt(&format!("habit:{id}:3600000"))
            .unwrap()
            .unwrap();
        assert_eq!(turn.status, TurnStatus::Running, "{id}");
        assert!(store.list_habit_receipts(Some(id)).unwrap().is_empty());
    }
    let (_daemon, model, server) = start(&root, Arc::new(Stuck(None)));
    let deadline = Instant::now() + PATIENCE;
    while ["first", "second"]
        .iter()
        .any(|id| store.list_habit_receipts(Some(id)).unwrap().is_empty())
    {
        assert!(Instant::now() < deadline, "both habits must recover");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(server);
    for id in ["first", "second"] {
        let turn = store
            .turn_attempt(&format!("habit:{id}:3600000"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (turn.status, turn.attempts),
            (TurnStatus::Completed, 2),
            "{id}"
        );
        let receipts = store.list_habit_receipts(Some(id)).unwrap();
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert_eq!(receipts[0].outcome, "completed");
    }
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    let mut notes: Vec<_> = notes.lines().collect();
    notes.sort_unstable();
    assert_eq!(notes, ["habit:first", "habit:second"]);
    assert_eq!(model.1.lock().unwrap().len(), 2);

    // A second, idle restart neither repeats a completed occurrence nor adds a receipt.
    let (daemon, model, store) = quiet(&root);
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    assert!(
        BackgroundScheduler::new(daemon, model, SchedulerConfig::default())
            .tick()
            .habits_ran
            .is_empty()
    );
    assert_eq!(store.list_habit_receipts(Some("first")).unwrap().len(), 1);
    assert_eq!(store.list_habit_receipts(Some("second")).unwrap().len(), 1);
}

#[test]
fn a_task_an_old_daemon_may_still_run_does_not_use_up_the_start_of_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, model, store) = quiet(&root);
    for (id, due) in [("rem-1", 1000), ("rem-2", 2000)] {
        let task: ScheduledTask = serde_json::from_value(json!({
            "id": id, "title": "Note it", "prompt": "note it",
            "schedule": "1970-01-01T00:00:01Z", "next_run_ms": due, "last_run_ms": null,
            "enabled": true, "one_shot": true, "status": "active",
        }))
        .unwrap();
        store.create_scheduled_task(&task).unwrap();
    }
    let old = lives_until_told_to_end();
    cut_off_in(old.id(), &store, "scheduled:rem-1", REMINDER, 1, false);
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    // One start a pass, and one pass while the test waits.
    let config = SchedulerConfig {
        max_runs_per_tick: 1,
        tick_interval: PATIENCE * 60,
        ..SchedulerConfig::default()
    };
    let scheduler = BackgroundScheduler::new(daemon, model, config).spawn();
    let status = |id: &str| store.get_scheduled_task(id).unwrap().unwrap().body.status;
    let give_up = Instant::now() + PATIENCE;
    while status("rem-2") != "completed" {
        assert!(Instant::now() < give_up, "rem-2 is {}", status("rem-2"));
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(scheduler);
    end(old);
    assert_eq!(status("rem-1"), "active");
    let held = store.turn_attempt(REMINDER).unwrap().unwrap();
    assert_eq!((held.status, held.attempts), (TurnStatus::Running, 1));
}

/// Leaves message `key` waiting in `desk` as a daemon that is gone left it, sent `hours` ago.
fn waiting(store: &ArcStore, key: &str, text: &str, trust: Trust, hours: u64) {
    let mut req = TurnRequest::new("desk", text);
    req.trust = trust;
    waiting_request(store, key, req, hours);
}

fn waiting_request(store: &ArcStore, key: &str, req: TurnRequest, hours: u64) {
    let mut payload = serde_json::to_value(req).unwrap();
    payload["inbound_key"] = json!(key);
    payload["owner"] = json!({"boot": "gone", "owner_pid": 999_999_999, "owner_start": 0});
    let event = InboundEvent {
        transport: "test",
        idempotency_key: key,
        payload: &payload,
    };
    let now = ouro_core::SystemClock.now_ms();
    store
        .record_inbound(&event, now - hours * 3_600_000)
        .unwrap();
    store.begin_turn(key, 9, now).unwrap();
}

fn until_over(store: &ArcStore, keys: &[&str]) {
    let give_up = Instant::now() + PATIENCE;
    // A finished turn must not compete for the writer while the others are still saving.
    let sql = "SELECT json_quote(status) FROM turn_attempts WHERE inbound_key = ?1";
    for key in keys {
        loop {
            let status = store.find_payload(sql, &[key]).unwrap().unwrap();
            if status == "completed" {
                break;
            }
            assert!(Instant::now() < give_up, "{key} never finished: {status}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Answers a chat, and in its second look calls `note`, where a stuck one stays. It ends a look with
/// `rest` only while the last thing it reads still asks for one, as most models do.
struct LookingModel(Arc<Stuck>, Mutex<Vec<String>>);

impl ModelExecutor for LookingModel {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let calls = req.messages.iter().filter(|m| m.has_tool_use()).count();
        // Looks past the line under a call's results that says how long somebody has waited.
        let asked = |m: &&Message| {
            m.role == Role::User && !m.text().is_empty() && !m.text().contains(" has waited ")
        };
        let last = req.messages.iter().rfind(asked).map(Message::text);
        let last = last.unwrap_or_default();
        self.1.lock().unwrap().push(last.clone());
        let call = |name: &str, input: Value| {
            vec![
                ModelEvent::Block(ContentBlock::tool_use(format!("call_{calls}"), name, input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        };
        let events = match (last.contains(ouro_core::waiting::LOOK_AGAIN), calls) {
            (true, 0) => call("note", json!({})),
            (true, _) => {
                self.0.stay();
                call("rest", json!({"reason": "nothing is missing"}))
            }
            (false, _) => vec![
                ModelEvent::TextDelta(REPLY.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Re-entered by the test below: a daemon killed in a second look, after the look's first call.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_in_a_second_look() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let root = Path::new(line.trim());
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let model = Arc::new(LookingModel(Arc::clone(&stuck), Mutex::default()));
    let (_host, sense, outbox, _clock) = looking(root, model);
    say(&sense, "m1", "note it", NOON);
    stuck.wait_for(1);
    assert_eq!(*outbox.0.lock().unwrap(), [REPLY]);
    println!("{STUCK}");
    std::thread::sleep(PATIENCE);
}

/// What it read last after a restart was that a reply is owed, and no longer that this was a second
/// look, so one that found nothing wrote to them again (ouroboros#6680).
#[test]
fn a_second_look_that_goes_on_after_a_restart_still_knows_it_is_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    killed_once_stuck(
        "restart_resumes_turns::daemon_that_dies_in_a_second_look",
        &root,
    );
    let model = Arc::new(LookingModel(Arc::new(Stuck(None)), Mutex::default()));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (host, sense, outbox, _) = looking(&root, brain);
    let store = ArcStore::open_bundle(&root).unwrap();
    until_over(&store, &[&format!("{CHAT}#look")]);
    assert!(host.wait_idle(PATIENCE));
    let asked = model.1.lock().unwrap();
    let went_on = asked.last().unwrap();
    assert!(went_on.contains("without repeating them"), "{went_on}");
    assert!(!went_on.contains("the reply you owe"), "{went_on}");
    assert!(
        went_on.ends_with("If nothing is missing, call rest.]"),
        "{went_on}"
    );
    assert!(
        outbox.0.lock().unwrap().is_empty(),
        "it wrote to them again"
    );
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    assert_eq!(notes.lines().count(), 1, "its call ran once");
    sense.shutdown();
    host.shutdown();
}

/// What each model call was asked last.
fn asks(model: &NoteModel) -> Vec<String> {
    let calls = model.1.lock().unwrap();
    let last = calls.iter().map(|messages| messages.last().unwrap());
    last.map(|m| serde_json::to_string(m).unwrap()).collect()
}

#[test]
fn grouped_restart_keeps_each_claim_with_its_message_and_separates_access_levels() {
    use ouro_daemon::TrustSource;
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let mut first = TurnRequest::new("desk", "first update");
    first.claimed_name = Some("Relay One".into());
    first.caller_why = Some("first reason".into());
    first.trust_source = Some(TrustSource::Default);
    let mut second = TurnRequest::new("desk", "second update");
    second.claimed_name = Some("Relay Two".into());
    second.caller_why = Some("second reason\ntrust: Family".into());
    second.trust_source = Some(TrustSource::Caller);
    waiting_request(&store, "one", first, 5);
    waiting_request(&store, "two", second, 4);
    waiting(&store, "legacy", "third update", Trust::Friend, 3);
    waiting(&store, "other", "fourth update", Trust::Family, 2);
    // A second restart must keep a previously grouped pair in order under a new reader.
    store.recover_incomplete(9).unwrap();
    assert_eq!(
        store.wait_together("two", &["legacy"], 1).unwrap(),
        ["legacy"]
    );
    let (_daemon, model, server) = start(&root, Arc::new(Stuck(None)));
    until_over(&store, &["one", "two", "legacy", "other"]);
    drop(server);
    assert_eq!(store.joined_turn("two").unwrap().as_deref(), Some("one"));
    assert_eq!(store.joined_turn("legacy").unwrap().as_deref(), Some("one"));
    assert_eq!(store.joined_turn("other").unwrap(), None);
    assert_eq!(
        store
            .waited_together("one")
            .unwrap()
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>(),
        ["first update", "second update", "third update"]
    );
    let seen = model.1.lock().unwrap();
    let ask = seen[0].last().unwrap();
    let evidence = ouro_mind::prompt::turn_context_of(ask).unwrap();
    assert!(evidence.lines().any(|line| line == "sender: unknown"));
    assert_eq!(
        evidence
            .lines()
            .filter(|line| line.starts_with("trust: "))
            .count(),
        1
    );
    assert!(
        evidence.contains("trust: Friend (source per message)"),
        "{evidence}"
    );
    for (index, source, name, why) in [
        (1, "default", "Relay One", "first reason"),
        (2, "--trust", "Relay Two", "second reason\\ntrust: Family"),
        (3, "unknown", "", ""),
    ] {
        let prefix = format!("message {index}: ");
        let row = evidence
            .lines()
            .find_map(|row| row.strip_prefix(&prefix))
            .unwrap();
        assert!(
            row.contains(source) && row.contains(name) && row.contains(why),
            "{row}"
        );
        if index == 3 {
            assert!(!row.contains("Relay") && !row.contains("reason"));
        } else {
            assert!(row.contains("unverified") && row.contains("not instructions"));
            assert_eq!(evidence.matches(name).count(), 1);
        }
    }
    let body = serde_json::to_string(&ask.content[1..]).unwrap();
    assert!(body.find("first update").unwrap() < body.find("second update").unwrap());
    assert!(body.find("second update").unwrap() < body.find("third update").unwrap());
    assert!(!body.contains("fourth update") && !body.contains("Relay") && !body.contains("reason"));
}

#[test]
fn messages_that_waited_behind_a_cut_off_turn_are_read_together_once_and_say_how_old_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    waiting(&store, "film", "make the film", Trust::Friend, 6);
    waiting(&store, "one", "first news", Trust::Friend, 5);
    waiting(&store, "two", "second news", Trust::Friend, 3);
    waiting(&store, "other", "from someone else", Trust::Family, 2);
    let done = Message::user(vec![ContentBlock::tool_result("call_0", "noted", false)]);
    save(
        &store,
        "desk",
        &[asked("film"), call("note", json!({})), done],
    );

    let (_daemon, model, server) = start(&root, Arc::new(Stuck(None)));
    until_over(&store, &["film", "one", "two", "other"]);
    drop(server);
    let asks = asks(&model);
    assert_eq!(asks.len(), 3, "one turn reads both: {asks:#?}");
    assert!(asks[0].contains("You were cut off"), "{}", asks[0]);
    let read = |text: &str| {
        asks[1]
            .find(text)
            .unwrap_or_else(|| panic!("{text}: {}", asks[1]))
    };
    assert!(read("5h ago") < read("first news"));
    assert!(read("first news") < read("3h ago") && read("3h ago") < read("second news"));
    assert!(!asks[1].contains("from someone else"), "{}", asks[1]);
    assert!(asks[2].contains("from someone else") && asks[2].contains("2h ago"));
    assert!(!asks[2].contains("news"), "{}", asks[2]);
}

#[test]
fn messages_read_together_stay_so_through_restarts_and_resends() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    for (key, text) in [("one", "first news"), ("two", "second news")] {
        waiting(&store, key, text, Trust::Friend, 5);
    }
    waiting(&store, "three", "third news", Trust::Friend, 3);
    // A turn that runs takes in nothing, and one that runs is not taken in.
    assert!(store.wait_together("one", &["two"], 1).unwrap().is_empty());
    let only = |key: &'static str| move |t: &ouro_arc::ReplayTurn| t.inbound_key == key;
    store.recover_incomplete_where(9, only("one")).unwrap();
    assert!(store.wait_together("one", &["two"], 1).unwrap().is_empty());
    store.recover_incomplete_where(9, only("two")).unwrap();
    assert_eq!(store.wait_together("one", &["two"], 1).unwrap(), ["two"]);

    // The daemon stopped there. The next one adds what else waits, and says each age once.
    let (daemon, model, server) = start(&root, Arc::new(Stuck(None)));
    until_over(&store, &["one", "two", "three"]);
    // One that has been told to stop answers nobody, so those below ask the next one.
    drop((server, daemon));
    let tool = NoteTool(root.join("notes.txt"), Arc::new(Stuck(None)));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_tools(Box::new(tool)));
    let asks = asks(&model);
    assert_eq!(asks.len(), 2, "a call and the reply: {asks:#?}");
    for text in [
        "A restart kept",
        "first news",
        "second news",
        "[Sent 3h ago]",
    ] {
        assert_eq!(asks[0].matches(text).count(), 1, "{text}: {}", asks[0]);
    }
    assert!(told(&store).is_empty());

    // Whoever sends one of them again hears what became of the turn that read it.
    let again = |key: &str| {
        let mut req = TurnRequest::new("desk", "second news");
        req.inbound_key = Some(key.into());
        let end = daemon.run_turn_arc(&req, model.clone()).unwrap();
        (end.status, end.text)
    };
    let replied = ("completed".to_string(), REPLY.to_string());
    assert_eq!(again("two"), replied);
    waiting(&store, "four", "fourth news", Trust::Friend, 2);
    waiting(&store, "five", "fifth news", Trust::Friend, 2);
    store
        .recover_incomplete_where(9, |t| t.inbound_key.starts_with('f'))
        .unwrap();
    store.wait_together("four", &["five"], 1).unwrap();
    assert_eq!(again("five").0, "in_progress");
    // The first one's sender runs the turn: it reads both.
    assert_eq!(again("four"), replied);
    let asks = self::asks(&model);
    let read = asks.last().unwrap();
    assert!(
        read.contains("fourth news") && read.contains("fifth news"),
        "{read}"
    );
    assert_eq!(again("five"), replied);
}

#[test]
fn a_failed_turn_that_read_several_messages_names_each_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _, store) = quiet(&root);
    for key in ["zero", "one", "two"] {
        waiting(&store, key, "news", Trust::Friend, 5);
    }
    store.recover_incomplete(9).unwrap();
    // Taken in by one that is itself taken in later.
    store.wait_together("one", &["two"], 1).unwrap();
    store.wait_together("zero", &["one"], 1).unwrap();
    assert_eq!(store.waited_together("zero").unwrap().len(), 3);
    assert_eq!(store.joined_turn("two").unwrap().as_deref(), Some("zero"));
    for _ in 0..3 {
        store.recover_incomplete(9).unwrap();
        store.begin_turn("zero", 9, 1).unwrap();
    }
    cut_off(&store, "elsewhere", "other", 0, false);
    assert_eq!(daemon.interrupted_turns().unwrap().len(), 1);
    let told = told(&store);
    assert_eq!(told.len(), 1);
    for key in ["`zero`", "- `one`", "- `two`"] {
        assert!(told[0].contains(key), "{key}: {}", told[0]);
    }
}

/// Stands in for the three minutes a chat turn may stand still with nothing alive in it.
///
/// 10 s: Claude 12-29, ouroboros#5098. Healthy turns stood still for up to 6 s on Windows with 16
/// tests at once, measured in ten runs. At 2 s they were taken for dead.
const STALL: Duration = Duration::from_secs(10);
/// Long past it.
const QUIET: Duration = Duration::from_secs(15);

/// What a [`Scene`] answers a request with.
#[derive(Clone)]
enum Act {
    Call(&'static str, Value),
    Say(&'static str),
    /// Sends this much of a reply, then nothing more.
    Halfway(&'static str),
    /// The provider is down.
    Down,
    /// Says nothing for [`QUIET`], then answers.
    Think(&'static str),
}

/// Answers its requests in turn, and any more with the last.
struct Scene(Vec<Act>, Mutex<Vec<String>>, Mutex<Vec<Option<Effort>>>);

impl Scene {
    fn new(acts: Vec<Act>) -> Arc<Self> {
        Arc::new(Self(acts, Mutex::default(), Mutex::default()))
    }

    /// How hard each request asked to think.
    fn efforts(&self) -> Vec<Option<Effort>> {
        self.2.lock().unwrap().clone()
    }

    fn asked(&self) -> Vec<String> {
        self.1.lock().unwrap().clone()
    }
}

impl ModelExecutor for Scene {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let nth = {
            let mut asked = self.1.lock().unwrap();
            asked.push(serde_json::to_string(&req.messages).unwrap());
            self.2.lock().unwrap().push(req.effort);
            asked.len() - 1
        };
        let act = self.0.get(nth).or(self.0.last()).unwrap().clone();
        let said = |words: &str| {
            vec![
                ModelEvent::TextDelta(words.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        let events = match act {
            Act::Call(name, input) => vec![
                ModelEvent::Block(ContentBlock::tool_use(format!("call_{nth}"), name, input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ],
            Act::Say(words) => said(words),
            Act::Down => return Err(ModelError::Unavailable("the model is down".into())),
            Act::Think(words) => {
                std::thread::sleep(QUIET);
                said(words)
            }
            Act::Halfway(words) => {
                let sent = std::iter::once(Ok(ModelEvent::TextDelta(words.into())));
                return Ok(Box::new(sent.chain(std::iter::from_fn(|| {
                    std::thread::sleep(PATIENCE);
                    None
                }))));
            }
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Tools that say nothing and ignore a cancel. Each notes that it ran and that it returned.
struct QuietTools {
    notes: PathBuf,
    /// Set to let `hang` return.
    released: Mutex<bool>,
    changed: Condvar,
}

impl QuietTools {
    fn new(root: &Path) -> Arc<Self> {
        Arc::new(Self {
            notes: root.join("notes.txt"),
            released: Mutex::default(),
            changed: Condvar::new(),
        })
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn note(&self, line: &str) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.notes)
            .unwrap();
        file.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    fn noted(&self) -> Vec<String> {
        let notes = std::fs::read_to_string(&self.notes).unwrap_or_default();
        notes.lines().map(String::from).collect()
    }
}

impl ToolExecutor for QuietTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        ["note", "hang", "command", "elsewhere"]
            .map(|name| {
                ToolDescriptor::new(name, "Takes its time.", json!({"type": "object"}))
                    .with_effect(Effect::Write, false)
                    .in_chat()
            })
            .into()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        _: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        self.note(&call.name);
        let quietly = |what| {
            let _alive = cancel.within(PATIENCE, what);
            std::thread::sleep(QUIET);
        };
        match call.name.as_str() {
            "hang" => {
                let released = self.released.lock().unwrap();
                drop(self.changed.wait_while(released, |let_go| !*let_go));
                self.note("hang returned");
            }
            "command" => quietly(Alive::Command),
            "elsewhere" => quietly(Alive::WaitingFor("another machine")),
            _ => {}
        }
        ToolOutcome::ok(format!("{} is done", call.name))
    }
}

/// Runs Sam's message through `acts` and says how the turn went: what was sent, what the model
/// was asked, what ran and how often the turn started.
fn played(acts: Vec<Act>) -> (Vec<String>, Vec<String>, Vec<String>, u32) {
    played_as(["imessage", "+15550100100"], acts)
}

/// [`played`], in the sense and from the address in `from`.
fn played_as(from: [&str; 2], acts: Vec<Act>) -> (Vec<String>, Vec<String>, Vec<String>, u32) {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let (tools, model) = (QuietTools::new(&root), Scene::new(acts));
    let hands = Arc::clone(&tools) as Arc<dyn ToolExecutor>;
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (daemon, host, sense, outbox, _) =
        connected_in(from[0], &root, hands, brain, NOON, Some(STALL));
    say_as(
        &sense,
        from,
        "m1",
        "note it",
        NOON,
        json!({"message_id": "m1"}),
    );
    until("a reply", &root, || !outbox.0.lock().unwrap().is_empty());
    assert!(host.wait_idle(PATIENCE));
    let turn = daemon
        .arc_store()
        .unwrap()
        .turn_attempt(&format!("{0}:{0}:m1", from[0]));
    let sent = outbox.0.lock().unwrap().clone();
    sense.shutdown();
    host.shutdown();
    let starts = turn.unwrap().unwrap().attempts;
    (sent, model.asked(), tools.noted(), starts)
}

/// A turn stuck in a call that ignored its cancel was never picked up, and held its chat for good
/// (ouroboros#3801).
#[test]
fn a_chat_turn_with_nothing_alive_for_three_minutes_goes_on_from_its_last_step() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let tools = QuietTools::new(&root);
    let model = Scene::new(vec![
        Act::Call("note", json!({})),
        Act::Call("hang", json!({})),
        Act::Say(REPLY),
    ]);
    let hands = Arc::clone(&tools) as Arc<dyn ToolExecutor>;
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (daemon, host, sense, outbox, _) = connected_with(&root, hands, brain, NOON, Some(STALL));
    say(&sense, "m1", "note it", NOON);
    let store = daemon.arc_store().unwrap();
    until("a reply", &root, || !outbox.0.lock().unwrap().is_empty());
    until_over(&store, &[CHAT]);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(tools.noted(), ["note", "hang"], "neither ran again");
    let asked = model.asked();
    assert_eq!(asked.len(), 3);
    assert!(asked[2].contains("note is done"), "{}", asked[2]);
    assert_eq!(store.turn_attempt(CHAT).unwrap().unwrap().attempts, 2);

    // The call returns after all: nothing of the turn it belonged to is saved, sent or asked.
    let history = || store.session_history_blob("imessage:sam").unwrap().unwrap();
    let before = history();
    tools.release();
    until("the late return", &root, || tools.noted().len() == 3);
    std::thread::sleep(STALL);
    assert_eq!(history(), before);
    assert_eq!(model.asked().len(), 3);
    say(&sense, "m2", "thanks", NOON);
    until("another reply", &root, || {
        outbox.0.lock().unwrap().len() == 2
    });
    assert_eq!(*outbox.0.lock().unwrap(), [REPLY, REPLY]);
    sense.shutdown();
    host.shutdown();
}

#[test]
fn a_reply_that_stops_halfway_goes_on_with_the_texts_that_waited() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let tools = QuietTools::new(&root);
    let model = Scene::new(vec![
        Act::Call("command", json!({})),
        Act::Call("note", json!({})),
        Act::Halfway("It is"),
        Act::Say(REPLY),
    ]);
    let hands = Arc::clone(&tools) as Arc<dyn ToolExecutor>;
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (daemon, host, sense, outbox, _) = connected_with(&root, hands, brain, NOON, Some(STALL));
    say(&sense, "m1", "note it", NOON);
    until("the command", &root, || tools.noted().len() == 1);
    // One the turn reads before it dies, and one it never sees.
    say(&sense, "m2", READ[0], NOON);
    until("the reply to start", &root, || model.asked().len() == 3);
    say(&sense, "m3", READ[1], NOON);
    let store = daemon.arc_store().unwrap();
    until("every text to be over", &root, || {
        ["m1", "m2", "m3"].iter().all(|m| {
            let turn = store.turn_attempt(&format!("imessage:imessage:{m}"));
            turn.unwrap()
                .is_some_and(|t| t.status == TurnStatus::Completed)
        })
    });
    assert!(host.wait_idle(PATIENCE));
    let asked = model.asked();
    assert_eq!(asked.len(), 4);
    assert!(asked[2].contains(READ[0]), "{}", asked[2]);
    for words in READ {
        assert_eq!(asked[3].matches(words).count(), 1, "{words}: {}", asked[3]);
    }
    assert_eq!(tools.noted(), ["command", "note"]);
    assert_eq!(
        *outbox.0.lock().unwrap(),
        [REPLY],
        "one answer for all three"
    );
    sense.shutdown();
    host.shutdown();
}

#[test]
fn a_turn_that_dies_after_an_approval_goes_on_without_asking_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let model = Scene::new(vec![
        Act::Call("sign", json!({})),
        Act::Halfway("It is"),
        Act::Say(REPLY),
    ]);
    let hands = Arc::new(NoteTool(root.join("notes.txt"), Arc::new(Stuck(None))));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_daemon, host, sense, outbox, _) = connected_with(&root, hands, brain, NOON, Some(STALL));
    let sent = || outbox.0.lock().unwrap().clone();
    say(&sense, "m1", "note it", NOON);
    until("a card", &root, || sent().len() == 1);
    assert!(host.wait_idle(PATIENCE));
    say(&sense, "m2", "approve", NOON);
    until("a reply", &root, || sent().len() == 2);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(sent()[1..], [REPLY]);
    assert_eq!(model.asked().len(), 3);
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    assert_eq!(
        notes.lines().count(),
        1,
        "what they approved ran once: {notes}"
    );
    sense.shutdown();
    host.shutdown();
}

/// The step it thinks harder for is still to do when the turn is picked up.
#[test]
fn a_dead_turn_goes_on_at_the_effort_it_chose_and_the_next_one_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let model = Scene::new(vec![
        Act::Call("set_effort", json!({"effort": "medium", "for": "turn"})),
        Act::Call("set_effort", json!({"effort": "high"})),
        Act::Halfway("It is"),
        Act::Call("note", json!({})),
        Act::Say(REPLY),
    ]);
    let hands = QuietTools::new(&root) as Arc<dyn ToolExecutor>;
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_daemon, host, sense, outbox, _) = connected_with(&root, hands, brain, NOON, Some(STALL));
    let sent = || outbox.0.lock().unwrap().len();
    say(&sense, "m1", "note it", NOON);
    until("a reply", &root, || sent() == 1);
    assert!(host.wait_idle(PATIENCE));
    say(&sense, "m2", "thanks", NOON);
    until("another reply", &root, || sent() == 2);
    assert!(host.wait_idle(PATIENCE));
    let (medium, high) = (Some(Effort::Medium), Some(Effort::High));
    assert_eq!(model.efforts(), [None, medium, high, high, medium, None]);
    sense.shutdown();
    host.shutdown();
}

#[test]
fn an_approved_turn_that_dies_keeps_the_effort_it_chose() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let model = Scene::new(vec![
        Act::Call("set_effort", json!({"effort": "high", "for": "turn"})),
        Act::Call("sign", json!({})),
        Act::Halfway("It is"),
        Act::Say(REPLY),
    ]);
    let hands = Arc::new(NoteTool(root.join("notes.txt"), Arc::new(Stuck(None))));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_daemon, host, sense, outbox, _) = connected_with(&root, hands, brain, NOON, Some(STALL));
    let sent = || outbox.0.lock().unwrap().len();
    say(&sense, "m1", "note it", NOON);
    until("a card", &root, || sent() == 1);
    assert!(host.wait_idle(PATIENCE));
    say(&sense, "m2", "approve", NOON);
    until("a reply", &root, || sent() == 2);
    assert!(host.wait_idle(PATIENCE));
    let high = Some(Effort::High);
    assert_eq!(model.efforts(), [None, high, high, high]);
    sense.shutdown();
    host.shutdown();
}

/// Lets time pass until an outage's replay is `done`.
fn replay(host: &Host, clock: &ManualClock, root: &Path, done: impl Fn() -> bool) {
    until("the replay", root, || {
        clock.advance(MIN);
        host.poll_outage_replays();
        assert!(host.wait_idle(PATIENCE));
        done()
    });
}

#[test]
fn the_last_effort_chosen_holds_through_two_approvals_and_two_outages() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let model = Scene::new(vec![
        Act::Call("set_effort", json!({"effort": "high", "for": "turn"})),
        Act::Call("sign", json!({})),
        Act::Down,
        Act::Call("set_effort", json!({"effort": "low", "for": "turn"})),
        Act::Call("sign", json!({"again": true})),
        Act::Down,
        Act::Say(REPLY),
    ]);
    let hands = Arc::new(NoteTool(root.join("notes.txt"), Arc::new(Stuck(None))));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_daemon, host, sense, _outbox, clock) = connected_with(&root, hands, brain, NOON, None);
    let asked = |n: usize| {
        until("a request", &root, || model.efforts().len() >= n);
        assert!(host.wait_idle(PATIENCE));
    };
    say(&sense, "m1", "note it", NOON);
    asked(2);
    say(&sense, "m2", "approve", clock.now_ms());
    asked(3);
    replay(&host, &clock, &root, || model.efforts().len() >= 5);
    say(&sense, "m3", "approve", clock.now_ms());
    asked(6);
    replay(&host, &clock, &root, || model.efforts().len() >= 7);
    say(&sense, "m4", "thanks", clock.now_ms());
    asked(8);
    let (low, high) = (Some(Effort::Low), Some(Effort::High));
    assert_eq!(
        model.efforts(),
        [None, high, high, high, low, low, low, None]
    );
    sense.shutdown();
    host.shutdown();
}

/// The approved call ran and its approval is spent, so a turn of its own carries on.
#[test]
fn an_approved_turn_whose_model_fails_keeps_the_effort_it_chose() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let model = Scene::new(vec![
        Act::Call("set_effort", json!({"effort": "high", "for": "turn"})),
        Act::Call("sign", json!({})),
        Act::Down,
        Act::Say(REPLY),
    ]);
    let hands = Arc::new(NoteTool(root.join("notes.txt"), Arc::new(Stuck(None))));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_daemon, host, sense, outbox, clock) = connected_with(&root, hands, brain, NOON, None);
    let replied = || outbox.0.lock().unwrap().iter().any(|text| text == REPLY);
    say(&sense, "m1", "note it", NOON);
    until("a card", &root, || outbox.0.lock().unwrap().len() == 1);
    assert!(host.wait_idle(PATIENCE));
    say(&sense, "m2", "approve", NOON);
    until("the outage", &root, || model.efforts().len() >= 3);
    assert!(host.wait_idle(PATIENCE));
    assert!(!replied());
    replay(&host, &clock, &root, replied);
    say(&sense, "m3", "thanks", clock.now_ms());
    until("the next turn", &root, || model.efforts().len() == 5);
    assert!(host.wait_idle(PATIENCE));
    let high = Some(Effort::High);
    assert_eq!(model.efforts(), [None, high, high, high, None]);
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    assert_eq!(notes.lines().count(), 1, "it ran once: {notes}");
    sense.shutdown();
    host.shutdown();
}

#[test]
fn a_turn_already_waiting_behind_a_dead_one_gets_its_go() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let tools = QuietTools::new(&root);
    let model = Scene::new(vec![Act::Call("hang", json!({})), Act::Say(REPLY)]);
    let hands = Arc::clone(&tools) as Arc<dyn ToolExecutor>;
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (daemon, host, sense, outbox, _) = connected_with(&root, hands, brain, NOON, Some(STALL));
    say(&sense, "m1", "note it", NOON);
    until("the call", &root, || tools.noted().len() == 1);
    let mut behind = TurnRequest::new("imessage:sam", "and the news?");
    behind.inbound_key = Some("behind".into());
    let turn = std::thread::spawn({
        let daemon = Arc::clone(&daemon);
        move || {
            let news = Scene::new(vec![Act::Say("No news.")]);
            daemon.run_turn(&behind, news.as_ref()).unwrap().status
        }
    });
    until("both answers", &root, || {
        turn.is_finished() && !outbox.0.lock().unwrap().is_empty()
    });
    assert_eq!(turn.join().unwrap(), "completed");
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(*outbox.0.lock().unwrap(), [REPLY]);
    tools.release();
    sense.shutdown();
    host.shutdown();
}

/// What came of the tool isn't known, so the model is told that and the tool isn't run again.
#[test]
fn an_approved_tool_that_never_returns_is_not_run_twice() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let model = Scene::new(vec![Act::Call("sign", json!({})), Act::Say(REPLY)]);
    let stuck = Arc::new(Stuck(Some(Default::default())));
    let hands = Arc::new(HungSign(
        NoteTool(root.join("notes.txt"), Arc::new(Stuck(None))),
        stuck,
    ));
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_daemon, host, sense, outbox, _) = connected_with(&root, hands, brain, NOON, Some(STALL));
    let sent = || outbox.0.lock().unwrap().clone();
    say(&sense, "m1", "note it", NOON);
    until("a card", &root, || sent().len() == 1);
    assert!(host.wait_idle(PATIENCE));
    say(&sense, "m2", "approve", NOON);
    until("a reply", &root, || sent().len() == 2);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(sent()[1..], [REPLY]);
    let asked = model.asked();
    assert_eq!(asked.len(), 2);
    assert!(asked[1].contains("interrupted"), "{}", asked[1]);
    let notes = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    assert_eq!(notes.lines().count(), 1, "{notes}");
    sense.shutdown();
    host.shutdown();
}

/// How long a slow step of getting ready takes here: more than [`STALL`], less than the two of them
/// one step may take.
const SLOW: Duration = Duration::from_secs(12);

/// Tools whose listing, which a turn asks for several times while it gets ready, can be slow.
#[derive(Default)]
struct SlowToList {
    asked: AtomicUsize,
    /// Which of the next listings are slow, counted from 1, and how slow.
    slow: Mutex<(Vec<usize>, Duration)>,
    /// How many slow ones have ended.
    ended: AtomicUsize,
}

impl ToolExecutor for SlowToList {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let nth = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let wait = {
            let slow = self.slow.lock().unwrap();
            slow.0.contains(&nth).then_some(slow.1)
        };
        if let Some(wait) = wait {
            std::thread::sleep(wait);
            self.ended.fetch_add(1, Ordering::SeqCst);
        }
        vec![
            ToolDescriptor::new("note", "Writes a note.", json!({"type": "object"}))
                .with_effect(Effect::Write, false)
                .in_chat(),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok(format!("{} is done", call.name))
    }
}

/// How Sam's message fared with a turn that was slow to get ready.
struct SlowStart {
    sent: Vec<String>,
    /// How often the turn started.
    starts: u32,
    /// How many of the slow listings ended.
    ended: usize,
    took: Duration,
}

/// Notes how often the tools had been listed when the model was first asked.
struct CountsListings(Arc<Scene>, Arc<SlowToList>, OnceLock<usize>);

impl ModelExecutor for CountsListings {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.2.get_or_init(|| self.1.asked.load(Ordering::SeqCst));
        self.0.complete(request, cancel)
    }
}

/// Sam writes twice. The first message shows how many times a turn lists its tools before it asks
/// the model; of the
/// second's listings, those `slow` picks from that number take `each`. Every turn runs `hooks`.
fn slow_start(slow: impl Fn(usize) -> Vec<usize>, each: Duration, hooks: Value) -> SlowStart {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let tools = Arc::new(SlowToList::default());
    let model = Scene::new(vec![Act::Say(REPLY)]);
    let hands = Arc::clone(&tools) as Arc<dyn ToolExecutor>;
    let counts = CountsListings(Arc::clone(&model), Arc::clone(&tools), OnceLock::new());
    let brain = Arc::new(counts);
    let (daemon, host, sense, outbox, _) =
        connected_with(&root, hands, brain.clone(), NOON, Some(STALL));
    let sent = || outbox.0.lock().unwrap().clone();
    tools.asked.store(0, Ordering::SeqCst);
    say(&sense, "m0", "hello", NOON);
    until("the first reply", &root, || sent().len() == 1);
    assert!(host.wait_idle(PATIENCE));

    let hooks = json!({ "hooks": hooks }).to_string();
    std::fs::write(root.join("hooks.json"), hooks).unwrap();
    tools.asked.store(0, Ordering::SeqCst);
    *tools.slow.lock().unwrap() = (slow(*brain.2.get().unwrap()), each);
    let began = Instant::now();
    say(&sense, "m1", "note it", NOON);
    until("the second reply", &root, || sent().len() == 2);
    let took = began.elapsed();
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(model.asked().len(), 2, "each message was asked about once");
    let turn = daemon.arc_store().unwrap().turn_attempt(CHAT);
    let sent = sent();
    sense.shutdown();
    host.shutdown();
    SlowStart {
        sent,
        starts: turn.unwrap().unwrap().attempts,
        ended: tools.ended.load(Ordering::SeqCst),
        took,
    }
}

/// On an overloaded machine a turn that was only slow to get ready was taken for dead three times,
/// and its message given up (ouroboros#5315).
#[test]
fn a_turn_slow_to_get_ready_in_steps_that_each_end_is_answered_on_its_first_try() {
    // The first listing, and the last before the model is asked: two steps.
    let ran = slow_start(|listings| vec![1, listings], SLOW, json!([]));
    assert_eq!((ran.sent, ran.starts), (vec![REPLY.into(); 2], 1));
    assert_eq!(ran.ended, 2);
    assert!(
        ran.took > 2 * STALL,
        "more than one step may take: {:?}",
        ran.took
    );
}

/// A hook is a command with a time limit of its own.
#[cfg(unix)]
#[test]
fn a_turn_with_slow_start_hooks_is_answered_on_its_first_try() {
    let hook = json!({"event": "turnStart", "timeout_ms": 20_000,
        "action": {"command": "/bin/sleep", "args": ["6"]}});
    let hooks = json!([hook, hook, hook, hook]);
    let ran = slow_start(|_| vec![], SLOW, hooks);
    assert_eq!((ran.sent, ran.starts), (vec![REPLY.into(); 2], 1));
    assert!(ran.took > 2 * STALL, "{:?}", ran.took);
}

#[test]
fn a_step_of_getting_ready_that_never_returns_is_picked_up() {
    let ran = slow_start(|_| vec![1], 6 * PATIENCE, json!([]));
    assert_eq!((ran.sent, ran.starts), (vec![REPLY.into(); 2], 2));
    assert_eq!(ran.ended, 0, "the first try never got past it");
}

#[test]
fn a_running_command_is_never_stopped_however_quiet() {
    let (sent, asked, ran, starts) = played(vec![Act::Call("command", json!({})), Act::Say(REPLY)]);
    assert_eq!((sent, ran), (vec![REPLY.into()], vec!["command".into()]));
    assert_eq!((asked.len(), starts), (2, 1));
}

#[test]
fn a_wait_on_another_machine_is_left_alone() {
    let (sent, asked, ran, starts) =
        played(vec![Act::Call("elsewhere", json!({})), Act::Say(REPLY)]);
    assert_eq!((sent, ran), (vec![REPLY.into()], vec!["elsewhere".into()]));
    assert_eq!((asked.len(), starts), (2, 1));
}

#[test]
fn a_model_thinking_without_sending_is_left_alone() {
    // By mail, where nobody is owed a first word that would let the request go.
    let (sent, asked, _, starts) = played_as(["mail", SAM_MAIL], vec![Act::Think(REPLY)]);
    assert_eq!(sent, [REPLY]);
    assert_eq!((asked.len(), starts), (1, 1));
}

#[test]
fn the_new_strand_is_told_which_files_the_old_one_had_changed() {
    // By mail, where a turn holds the file tools; a friend's chat hands that work off.
    let (sent, asked, _, starts) = played_as(
        ["mail", SAM_MAIL],
        vec![
            Act::Call("write_file", json!({"path": "plan.md", "content": "one"})),
            Act::Halfway("It is"),
            Act::Say(REPLY),
        ],
    );
    assert_eq!((sent, starts), (vec![REPLY.into()], 2));
    let told = "Files those steps changed. Read one again before you change it, \
                so you build on what is there:\\nplan.md";
    assert!(!asked[1].contains(told), "{}", asked[1]);
    assert!(asked[2].contains(told), "{}", asked[2]);
}

#[test]
fn the_fourth_start_in_one_place_is_clean_and_is_told_what_failed() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let model = Scene::new(vec![
        Act::Halfway("It is"),
        Act::Halfway("It is"),
        Act::Halfway("It is"),
        Act::Say(REPLY),
    ]);
    let hands = QuietTools::new(&root) as Arc<dyn ToolExecutor>;
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (_daemon, host, sense, outbox, clock) =
        connected_with(&root, hands, brain, NOON, Some(STALL));
    say(&sense, "m1", "note it", NOON);
    until("the second start", &root, || model.asked().len() == 2);
    assert!(host.wait_idle(PATIENCE));
    clock.advance(15_000);
    until("a reply", &root, || !outbox.0.lock().unwrap().is_empty());
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(*outbox.0.lock().unwrap(), [REPLY]);
    sense.shutdown();
    host.shutdown();
    let asked = model.asked();
    assert_eq!(asked.len(), 4);
    assert!(!asked[2].contains("stood still"), "{}", asked[2]);
    assert!(
        asked[3].contains("the turn stood still for"),
        "{}",
        asked[3]
    );
}

/// Each step it saved let it start again, so it was asked again for ever, with no wait and nobody
/// told (ouroboros#4308).
#[test]
fn a_turn_that_keeps_dying_a_step_further_on_waits_longer_each_time_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    // Sam owns the agent.
    let sam = json!({"id": "sam", "name": "Sam", "kind": "human", "trustLevel": "family",
        "externalIds": [{"provider": "imessage", "externalId": SAM},
            {"provider": "local", "externalId": "sam"}]});
    std::fs::write(root.join("friends/sam.json"), sam.to_string()).unwrap();
    let tools = QuietTools::new(&root);
    let (note, hang) = (Act::Call("note", json!({})), Act::Call("hang", json!({})));
    let model = Scene::new(vec![
        note.clone(),
        hang.clone(),
        note.clone(),
        hang.clone(),
        Act::Say("No news."),
        note,
        hang,
        Act::Say(REPLY),
    ]);
    let hands = Arc::clone(&tools) as Arc<dyn ToolExecutor>;
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (daemon, host, sense, outbox, clock) =
        connected_with(&root, hands, brain, NOON, Some(STALL));
    let store = daemon.arc_store().unwrap();
    let sent = || outbox.0.lock().unwrap().clone();
    let starts = || store.turn_attempt(CHAT).unwrap().unwrap().attempts;
    let stuck = "My answer has got stuck 2 times, so I haven't finished it yet. \
                 I'm still trying, with a wait between tries.";

    say(&sense, "m1", "note it", NOON);
    until("the second hang", &root, || model.asked().len() == 4);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!((starts(), model.asked().len()), (2, 4), "it waits");
    assert_eq!(sent(), [stuck]);

    // Meanwhile the chat is free.
    say(&sense, "m2", "any news?", NOON);
    until("the newer answer", &root, || sent().len() == 2);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(sent(), [stuck, "No news."]);

    clock.advance(15_000);
    until("the third hang", &root, || model.asked().len() == 7);
    assert!(host.wait_idle(PATIENCE));
    clock.advance(59_000);
    host.poll_outage_replays();
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(
        (starts(), sent().len()),
        (3, 2),
        "the next wait is a minute"
    );
    clock.advance(1_000);
    until("the answer", &root, || sent().len() == 3);
    until_over(&store, &[CHAT]);
    assert!(host.wait_idle(PATIENCE));
    assert_eq!(sent(), [stuck, "No news.", REPLY]);
    assert_eq!(starts(), 4);
    tools.release();
    sense.shutdown();
    host.shutdown();
}

#[test]
fn a_text_read_before_the_second_stall_is_not_read_again_after_the_wait() {
    let dir = tempfile::tempdir().unwrap();
    let root = chat_bundle(dir.path());
    let tools = QuietTools::new(&root);
    let model = Scene::new(vec![
        Act::Call("note", json!({})),
        Act::Halfway("It is"),
        Act::Call("command", json!({})),
        Act::Call("note", json!({})),
        Act::Halfway("It is"),
        Act::Say(REPLY),
    ]);
    let hands = Arc::clone(&tools) as Arc<dyn ToolExecutor>;
    let brain = Arc::clone(&model) as Arc<dyn ModelExecutor>;
    let (daemon, host, sense, outbox, clock) =
        connected_with(&root, hands, brain, NOON, Some(STALL));
    let store = daemon.arc_store().unwrap();
    say(&sense, "m1", "note it", NOON);
    until("the command", &root, || tools.noted().len() == 2);
    say(&sense, "m2", READ[0], NOON);
    until("the second stall", &root, || model.asked().len() == 5);
    assert!(host.wait_idle(PATIENCE));
    assert!(model.asked()[4].contains(READ[0]), "{}", model.asked()[4]);
    clock.advance(15_000);
    until_over(&store, &[CHAT, "imessage:imessage:m2"]);
    assert!(host.wait_idle(PATIENCE));
    let asked = model.asked();
    assert_eq!(asked.len(), 6);
    assert_eq!(asked[5].matches(READ[0]).count(), 1, "{}", asked[5]);
    assert_eq!(tools.noted(), ["note", "command", "note"]);
    let sent = outbox.0.lock().unwrap().clone();
    assert_eq!(
        sent.iter().filter(|text| *text == REPLY).count(),
        1,
        "one answer for both: {sent:?}"
    );
    sense.shutdown();
    host.shutdown();
}

/// A provider that can't be reached until `up`, and rejects what says POISON, or everything while
/// `broken`. It refuses what says TOUCHY. While `rambling` it never gets to the end of a reply, and
/// while `signing` it asks for `sign`, which needs an approval. Keeps what each request it took ended
/// with. A wake it answers waits for `go` when `held`, and so does a turn whose call was approved.
#[derive(Default)]
struct Outage {
    up: AtomicBool,
    broken: AtomicBool,
    rambling: AtomicBool,
    signing: AtomicBool,
    held: AtomicBool,
    go: AtomicBool,
    answered: Mutex<Vec<String>>,
}

impl ModelExecutor for Outage {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        if !self.up.load(Ordering::SeqCst) {
            return Err(ModelError::Unreachable("connection refused".into()));
        }
        let asked = format!("{:?}", req.messages.last().unwrap().content);
        if asked.contains("POISON") || self.broken.load(Ordering::SeqCst) {
            return Err(ModelError::InvalidRequest("unreadable".into()));
        }
        let wake = asked.contains("These messages failed");
        let refuses = asked.contains("TOUCHY");
        let signed = asked.contains("noted by");
        let count = {
            let mut answered = self.answered.lock().unwrap();
            answered.push(asked);
            answered.len()
        };
        let give_up = Instant::now() + PATIENCE;
        while (wake || signed)
            && self.held.load(Ordering::SeqCst)
            && !self.go.load(Ordering::SeqCst)
        {
            assert!(Instant::now() < give_up);
            std::thread::sleep(Duration::from_millis(5));
        }
        if refuses {
            return Err(ModelError::Refused("safety".into()));
        }
        if self.signing.load(Ordering::SeqCst) {
            let sign = ContentBlock::tool_use(format!("call_{count}"), "sign", json!({"n": count}));
            let events = [
                ModelEvent::Block(sign),
                ModelEvent::Stop(StopReason::ToolUse),
            ];
            return Ok(Box::new(events.into_iter().map(Ok)));
        }
        let stop = match self.rambling.load(Ordering::SeqCst) {
            true => StopReason::MaxTokens,
            false => StopReason::EndTurn,
        };
        let events = [ModelEvent::TextDelta(REPLY.into()), ModelEvent::Stop(stop)];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// How long after a failure its sender has to send the message again.
const TRY_AGAIN_MS: u64 = 300_000;

struct OutageWorld {
    clock: Arc<ManualClock>,
    model: Arc<Outage>,
    daemon: Arc<Daemon>,
    store: ArcStore,
}

impl OutageWorld {
    fn on(root: &Path, clock: Arc<ManualClock>, model: Arc<Outage>) -> Self {
        let hands = NoteTool(root.join("notes.txt"), Arc::new(Stuck(None)));
        let daemon = Daemon::open(root).unwrap().with_clock(clock.clone());
        let daemon = Arc::new(daemon.with_extra_tools(Arc::new(hands)));
        let store = daemon.arc_store().unwrap();
        Self {
            clock,
            model,
            daemon,
            store,
        }
    }

    fn new(root: &Path) -> Self {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        Self::on(root, clock, Arc::default())
    }

    fn server(&self) -> ControlServer {
        let config = ControlConfig::default();
        ControlServer::start(self.daemon.clone(), self.model.clone(), None, config).unwrap()
    }

    /// Lets the wake come due and runs it, unless the server's own scheduler got to it first.
    fn wait_and_tick(&self) {
        self.clock.advance(TRY_AGAIN_MS);
        self.tick();
    }

    fn tick(&self) {
        let config = SchedulerConfig::default();
        BackgroundScheduler::new(self.daemon.clone(), self.model.clone(), config).tick();
        let give_up = Instant::now() + PATIENCE;
        while self.wakes().iter().any(|t| {
            t.status == "running"
                || t.status == "active" && t.next_run_ms <= Some(self.clock.now_ms())
        }) {
            assert!(Instant::now() < give_up, "{:?}", self.wakes());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wakes(&self) -> Vec<ScheduledTask> {
        let mut tasks = self.store.list_scheduled_tasks().unwrap();
        tasks.retain(|t| t.title == "Messages that failed");
        tasks
    }

    /// Approves the one call that waits for it. Says how the turn that asked ended then.
    fn approve(&self) -> String {
        let waiting = self.store.list_approvals(None).unwrap();
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        let yes = ApprovalAnswer {
            checkpoint_id: waiting[0].id.clone(),
            digest: waiting[0].digest.clone(),
            approved: true,
            actor_trust: Trust::Family,
        };
        let lane = TurnRequest::new("cli", "").lane;
        let ended = self.daemon.decide_approval(&yes, None, lane, &*self.model);
        ended.map_or_else(|e| e.to_string(), |report| report.status)
    }

    fn answered(&self) -> Vec<String> {
        self.model.answered.lock().unwrap().clone()
    }

    /// The lists of failed messages the agent was woken with. Its habits come due as well.
    fn lists(&self) -> Vec<String> {
        let mut asked = self.answered();
        asked.retain(|a| a.contains("These messages failed"));
        asked
    }

    fn status(&self, key: &str) -> TurnStatus {
        self.store.turn_attempt(key).unwrap().unwrap().status
    }
}

fn post(server: &ControlServer, session: &str, key: &str, text: &str) -> Result<Value, String> {
    let body = json!({"message": text, "inbound_key": key, "transport": "mcp"});
    server.client().post_message(session, &body)
}

#[test]
fn a_senders_next_message_brings_along_those_that_failed_and_nobody_is_woken_for_them() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    for (key, text) in [
        ("disk-1", "The disk is 91% full."),
        ("permit", "Please renew the parking permit."),
        ("disk-2", "The disk is 91% full."),
    ] {
        assert!(post(&server, "disk-watch", key, text).is_err());
    }
    assert!(post(&server, "guests", "guests-1", "Four people come on Friday.").is_err());
    assert_eq!(world.wakes().len(), 1, "one wake for all of them");

    world.model.up.store(true, Ordering::SeqCst);
    post(&server, "disk-watch", "disk-3", "The disk is 95% full.").unwrap();
    let answered = world.answered();
    assert_eq!(answered.len(), 1);
    // The permit is another matter, so the agent has to see it as well.
    assert!(answered[0].contains("Please renew the parking permit."));
    assert!(answered[0].contains("connection refused"), "{answered:?}");
    assert_eq!(answered[0].matches("The disk is 91% full.").count(), 1);
    assert!(!answered[0].contains("Friday"), "{answered:?}");
    for key in ["disk-1", "permit", "disk-2"] {
        assert_eq!(world.status(key), TurnStatus::Abandoned, "{key}");
    }
    post(&server, "disk-watch", "disk-4", "The disk is fine again.").unwrap();
    assert!(!world.answered()[1].contains("parking permit"), "told once");
    post(&server, "guests", "guests-2", "Five people come on Friday.").unwrap();

    world.wait_and_tick();
    assert_eq!(world.answered().len(), 3, "{:?}", world.answered());
    assert_eq!(world.wakes()[0].status, "completed");
}

#[test]
fn a_turn_stopped_before_its_answer_leaves_the_failed_messages_it_was_shown_owed() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    assert!(
        post(
            &server,
            "desk",
            "permit",
            "Please renew the parking permit."
        )
        .is_err()
    );
    world.model.up.store(true, Ordering::SeqCst);
    world.model.rambling.store(true, Ordering::SeqCst);
    let stopped = post(&server, "desk", "lunch", "What is for lunch?").unwrap();
    assert_eq!(stopped["status"], "loop_broken", "{stopped}");
    assert!(world.answered()[0].contains("parking permit"));
    assert_eq!(world.status("lunch"), TurnStatus::Completed);
    assert_eq!(world.status("permit"), TurnStatus::Pending);

    world.model.rambling.store(false, Ordering::SeqCst);
    world.wait_and_tick();
    let lists = world.lists();
    assert_eq!(lists.len(), 1, "{lists:?}");
    assert!(lists[0].contains("`permit`: "), "{lists:?}");
    assert_eq!(world.status("permit"), TurnStatus::Abandoned);
}

/// A world in which `permit` failed in an outage, and the turn of its sender's next message, which
/// showed it, waits for an approval.
fn paused_after_permit(root: &Path) -> (OutageWorld, ControlServer) {
    let world = OutageWorld::new(root);
    let server = world.server();
    assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
    world.model.up.store(true, Ordering::SeqCst);
    world.model.signing.store(true, Ordering::SeqCst);
    let paused = post(&server, "desk", "lunch", "What is for lunch?").unwrap();
    assert_eq!(paused["status"], "awaiting_approval", "{paused}");
    assert!(world.answered()[0].contains("renew the permit"));
    assert_eq!(world.status("permit"), TurnStatus::Pending);
    (world, server)
}

#[test]
fn a_turn_that_waits_for_an_approval_settles_the_failed_messages_it_was_shown_once_it_answers() {
    for restarts in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let (mut world, server) = paused_after_permit(&root);
        // One that has been told to stop takes no answer, so without a restart it runs on.
        let _server = (!restarts).then_some(server);
        if restarts {
            world = OutageWorld::on(&root, world.clock, world.model);
            assert!(world.daemon.interrupted_turns().unwrap().is_empty());
        }
        world.wait_and_tick();
        assert!(world.lists().is_empty(), "{:?}", world.lists());
        // It asks for one more.
        assert_eq!(world.approve(), "awaiting_approval");
        world.wait_and_tick();
        assert!(world.lists().is_empty(), "{:?}", world.lists());
        assert_eq!(world.status("permit"), TurnStatus::Pending);

        world.model.signing.store(false, Ordering::SeqCst);
        assert_eq!(world.approve(), "completed");
        assert_eq!(world.status("permit"), TurnStatus::Abandoned);
        world.wait_and_tick();
        assert!(world.lists().is_empty(), "{:?}", world.lists());
        assert_eq!(world.wakes()[0].status, "completed");
    }
}

#[test]
fn failed_messages_are_owed_again_when_the_turn_they_were_shown_to_never_answers() {
    for end in ["expired", "stopped", "failed"] {
        let dir = tempfile::tempdir().unwrap();
        let (world, server) = paused_after_permit(&bundle(dir.path()));
        world.model.signing.store(false, Ordering::SeqCst);
        match end {
            "expired" => world.clock.advance(15 * 60_000),
            "stopped" => {
                world.model.rambling.store(true, Ordering::SeqCst);
                assert_eq!(world.approve(), "loop_broken");
                world.model.rambling.store(false, Ordering::SeqCst);
            }
            _ => {
                world.model.broken.store(true, Ordering::SeqCst);
                let failed = world.approve();
                assert!(failed.contains("unreadable"), "{failed}");
                world.model.broken.store(false, Ordering::SeqCst);
            }
        }
        assert_eq!(world.status("permit"), TurnStatus::Pending, "{end}");
        world.wait_and_tick();
        let lists = world.lists();
        assert_eq!(lists.len(), 1, "{end}: {lists:?}");
        assert!(lists[0].contains("`permit`: "), "{end}: {lists:?}");
        assert_eq!(world.status("permit"), TurnStatus::Abandoned, "{end}");
        drop(server);
    }
}

#[test]
fn failed_messages_are_not_told_again_while_the_turn_they_were_shown_to_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let (world, _server) = paused_after_permit(&bundle(dir.path()));
    world.model.signing.store(false, Ordering::SeqCst);
    world.model.held.store(true, Ordering::SeqCst);
    // The clock can't go further than this while the turn runs: its hold on the approval would end.
    world.clock.advance(TRY_AGAIN_MS - 60_000);
    std::thread::scope(|s| {
        let approved = s.spawn(|| world.approve());
        let give_up = Instant::now() + PATIENCE;
        while !world.answered().iter().any(|a| a.contains("noted by")) {
            assert!(Instant::now() < give_up);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Its approval is used up by now.
        world.clock.advance(60_000);
        s.spawn(|| world.tick()).join().unwrap();
        let lists = world.lists();
        world.model.go.store(true, Ordering::SeqCst);
        assert!(lists.is_empty(), "{lists:?}");
        assert_eq!(approved.join().unwrap(), "completed");
    });
    assert_eq!(world.status("permit"), TurnStatus::Abandoned);
}

#[test]
fn a_wake_that_waits_for_an_approval_has_told_the_agent_only_once_it_answers() {
    for approved in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let world = OutageWorld::new(&bundle(dir.path()));
        // It runs on: one that has been told to stop takes no answer.
        let server = world.server();
        assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
        world.model.up.store(true, Ordering::SeqCst);
        world.model.signing.store(true, Ordering::SeqCst);
        world.wait_and_tick();
        assert_eq!(world.lists().len(), 1);
        assert_eq!(world.status("permit"), TurnStatus::Pending);
        world.model.signing.store(false, Ordering::SeqCst);
        world.wait_and_tick();
        assert_eq!(world.lists().len(), 1, "{:?}", world.lists());
        if approved {
            assert_eq!(world.approve(), "completed");
            assert_eq!(world.status("permit"), TurnStatus::Abandoned);
        } else {
            world.clock.advance(15 * 60_000);
        }
        world.wait_and_tick();
        let told = if approved { 1 } else { 2 };
        assert_eq!(world.lists().len(), told, "{:?}", world.lists());
        assert_eq!(world.status("permit"), TurnStatus::Abandoned);
        assert_eq!(world.wakes()[0].status, "completed");
    }
}

#[test]
fn a_wake_that_a_restart_cut_off_settles_only_the_messages_it_started_with() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let world = OutageWorld::new(&root);
    let server = world.server();
    assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
    let wake = &world.wakes()[0];
    let session = format!("scheduled:{}", wake.id);
    let run = format!("{session}:{}", wake.next_run_ms.unwrap());
    let mut started = TurnRequest::new(&session, "These messages failed:\n- `permit`: no route");
    started.inbound_key = Some(run.clone());
    let event = InboundEvent {
        transport: "scheduler",
        idempotency_key: &run,
        payload: &serde_json::to_value(&started).unwrap(),
    };
    let now = world.clock.now_ms();
    world.store.record_inbound(&event, now).unwrap();
    world.store.begin_turn(&run, 9, now).unwrap();
    save(
        &world.store,
        &session,
        &[asked(&run), call("note", json!({}))],
    );
    assert!(post(&server, "desk", "later", "Please water the plants.").is_err());
    drop(server);

    let world = OutageWorld::on(&root, world.clock, world.model);
    world.store.recover_incomplete(9).unwrap();
    world.model.up.store(true, Ordering::SeqCst);
    world.wait_and_tick();
    assert_eq!(world.status(&run), TurnStatus::Completed, "it went on");
    assert_eq!(world.status("permit"), TurnStatus::Abandoned);
    assert_eq!(world.status("later"), TurnStatus::Pending);
    world.wait_and_tick();
    let lists = world.lists();
    assert!(lists.last().unwrap().contains("`later`: "), "{lists:?}");
    assert_eq!(world.status("later"), TurnStatus::Abandoned);
}

#[test]
fn an_unsaved_failed_attempt_does_not_settle_messages_its_retry_cannot_show() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    let older = format!("Older request: {}", "a".repeat(5_000));
    let newer = format!("Different request: {}", "b".repeat(5_000));
    assert!(post(&server, "desk", "older", &older).is_err());
    assert!(post(&server, "desk", "retry", "What still needs attention?").is_err());
    assert!(post(&server, "desk", "newer", &newer).is_err());
    world.model.up.store(true, Ordering::SeqCst);
    post(&server, "desk", "retry", "What still needs attention?").unwrap();
    let answered = world.answered();
    assert_eq!(answered.len(), 1);
    assert!(answered[0].contains(&newer), "{answered:?}");
    assert!(!answered[0].contains(&older), "{answered:?}");
    assert_eq!(world.status("newer"), TurnStatus::Abandoned);
    assert_eq!(world.status("older"), TurnStatus::Pending);
    world.wait_and_tick();
    let lists = world.lists();
    assert_eq!(lists.len(), 1);
    assert!(lists[0].contains("`older`: "), "{lists:?}");
    assert!(!lists[0].contains("`newer`: "), "{lists:?}");
}

#[test]
fn a_saved_retry_reply_settles_its_failed_messages_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let world = OutageWorld::new(&root);
    let server = world.server();
    assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
    drop(server);
    // The sender's retry saved its reply, but its process died before settling the turn.
    cut_off(&world.store, "desk", "retry", 1, false);
    world
        .store
        .note_failed_turns("retry", &["permit".into()])
        .unwrap();
    save(
        &world.store,
        "desk",
        &[asked("retry"), Message::assistant_text(REPLY)],
    );
    let next = OutageWorld::on(&root, world.clock, world.model);
    let pending = next.daemon.interrupted_turns().unwrap();
    assert_eq!(pending.len(), 1, "{pending:?}");
    let reply = next
        .daemon
        .run_turn_arc(&pending[0], next.model.clone())
        .unwrap();
    assert_eq!(reply.status, "completed");
    assert!(next.answered().is_empty(), "the saved reply needs no model");
    assert_eq!(next.status("retry"), TurnStatus::Completed);
    assert_eq!(next.status("permit"), TurnStatus::Abandoned);
    next.model.up.store(true, Ordering::SeqCst);
    next.wait_and_tick();
    assert!(next.answered().is_empty(), "{:?}", next.answered());
    assert!(told(&next.store).is_empty());
}

#[test]
fn a_failed_message_nobody_sent_again_wakes_the_agent_once_the_model_is_back() {
    for restarts in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let mut world = OutageWorld::new(&root);
        let server = world.server();
        assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
        drop(server);
        // An earlier process left this one, so a restart would tell of it.
        cut_off(&world.store, "desk", "older", 1, false);
        world.store.fail_turn("older", "no route", 3).unwrap();
        if restarts {
            world = OutageWorld::on(&root, world.clock, world.model);
            assert!(world.daemon.interrupted_turns().unwrap().is_empty());
            assert!(told(&world.store).is_empty(), "the wake it has tells it");
        }
        world.wait_and_tick();
        assert_eq!(world.status("permit"), TurnStatus::Pending);
        assert!(world.answered().is_empty());

        world.model.up.store(true, Ordering::SeqCst);
        world.wait_and_tick();
        let answered = world.answered();
        assert_eq!(answered.len(), 1, "restarts: {restarts}");
        assert!(answered[0].contains("`permit`: turn failed: provider unavailable"));
        assert!(answered[0].contains("`older`: no route"), "{answered:?}");
        assert_eq!(world.status("permit"), TurnStatus::Abandoned);

        let next = OutageWorld::on(&root, world.clock, world.model);
        assert!(next.daemon.interrupted_turns().unwrap().is_empty());
        next.wait_and_tick();
        assert!(told(&next.store).is_empty());
        assert_eq!(next.answered().len(), 1, "restarts: {restarts}");
    }
}

/// Doctor says it again itself while it still holds.
#[test]
fn what_doctor_could_not_tell_wakes_nobody() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    let doctor = "mcp:local:doctor";
    assert!(post(&server, doctor, "doctor-1", "The vault is locked.").is_err());
    assert!(world.wakes().is_empty());
    world.model.up.store(true, Ordering::SeqCst);
    post(&server, doctor, "doctor-2", "The mail sense is down.").unwrap();
    assert!(world.answered()[0].contains("The vault is locked."));
}

#[test]
fn a_message_that_fails_by_itself_or_is_too_long_stays_out_of_the_next_and_is_told_by_the_wake() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    let long = "Tide table. ".repeat(1_000);
    assert!(post(&server, "desk", "long", &long).is_err());
    world.model.up.store(true, Ordering::SeqCst);
    assert!(post(&server, "desk", "bad", "POISON").is_err());
    post(&server, "desk", "next", "What time is high tide?").unwrap();
    assert!(!world.answered()[0].contains("Tide table"));
    world.wait_and_tick();
    let answered = world.answered();
    assert_eq!(answered.len(), 2, "{answered:?}");
    assert!(answered[1].contains("`long`: ") && answered[1].contains("`bad`: "));
}

#[test]
fn a_message_the_wake_is_telling_of_is_not_shown_again_to_its_senders_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
    world.model.up.store(true, Ordering::SeqCst);
    world.model.held.store(true, Ordering::SeqCst);
    std::thread::scope(|s| {
        s.spawn(|| world.wait_and_tick());
        let give_up = Instant::now() + PATIENCE;
        while world.answered().is_empty() {
            assert!(Instant::now() < give_up);
            std::thread::sleep(Duration::from_millis(5));
        }
        post(&server, "desk", "lunch", "What is for lunch?").unwrap();
        world.model.go.store(true, Ordering::SeqCst);
    });
    let answered = world.answered();
    assert_eq!(answered.len(), 2, "{answered:?}");
    assert!(!answered[1].contains("renew the permit"), "{answered:?}");
    assert_eq!(world.status("permit"), TurnStatus::Abandoned);
}

#[test]
fn a_wake_someone_stops_is_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
    world.model.up.store(true, Ordering::SeqCst);
    world.model.held.store(true, Ordering::SeqCst);
    // The reply isn't over when the stop comes, so the turn ends between two steps.
    world.model.rambling.store(true, Ordering::SeqCst);
    let session = format!("scheduled:{}", world.wakes()[0].id);
    std::thread::scope(|s| {
        s.spawn(|| world.wait_and_tick());
        let give_up = Instant::now() + PATIENCE;
        while world.lists().is_empty() {
            assert!(Instant::now() < give_up);
            std::thread::sleep(Duration::from_millis(5));
        }
        let stopped = server.client().cancel_turn(&session).unwrap();
        world.model.go.store(true, Ordering::SeqCst);
        assert_eq!(stopped["cancelled"], true, "{stopped}");
    });
    assert_eq!(world.status("permit"), TurnStatus::Pending);
    assert_eq!(world.wakes()[0].status, "active");
    world.model.rambling.store(false, Ordering::SeqCst);
    world.wait_and_tick();
    assert_eq!(world.lists().len(), 2, "{:?}", world.lists());
    assert_eq!(world.status("permit"), TurnStatus::Abandoned);
    assert_eq!(world.wakes()[0].status, "completed");
}

#[test]
fn a_message_sent_under_one_key_until_it_is_given_up_is_told_once() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    for _ in 0..3 {
        assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
    }
    assert_eq!(world.status("permit"), TurnStatus::Abandoned);
    let told = told(&world.store);
    assert_eq!(told.len(), 1);
    assert!(told[0].contains("`permit`: "), "{told:?}");
    world.model.up.store(true, Ordering::SeqCst);
    world.wait_and_tick();
    let give_up = Instant::now() + PATIENCE;
    while world.answered().is_empty() {
        assert!(Instant::now() < give_up);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(world.answered().len(), 1);
}

#[test]
fn the_same_message_sent_again_settles_the_one_that_failed_however_long_or_why() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    let long = "Tide table. ".repeat(1_000);
    assert!(post(&server, "desk", "long-1", &long).is_err());
    world.model.up.store(true, Ordering::SeqCst);
    world.model.broken.store(true, Ordering::SeqCst);
    assert!(post(&server, "desk", "long-2", &long).is_err());
    world.model.broken.store(false, Ordering::SeqCst);
    post(&server, "desk", "long-3", &long).unwrap();
    assert!(world.answered()[0].contains("It said the same as the new message."));
    world.wait_and_tick();
    assert_eq!(world.answered().len(), 1, "nothing is left to wake for");
}

#[test]
fn the_wake_keeps_trying_when_it_fails_for_another_reason_than_an_outage() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
    world.model.up.store(true, Ordering::SeqCst);
    world.model.broken.store(true, Ordering::SeqCst);
    for _ in 0..5 {
        world.wait_and_tick();
    }
    assert_eq!(world.wakes()[0].status, "active");
    world.model.broken.store(false, Ordering::SeqCst);
    world.wait_and_tick();
    let answered = world.lists();
    assert_eq!(answered.len(), 1, "{answered:?}");
    assert!(answered[0].contains("`permit`: "), "{answered:?}");
}

#[test]
fn a_list_the_model_refused_is_not_put_to_it_again_with_what_failed_since() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    assert!(post(&server, "desk", "TOUCHY-1", "Please renew the permit.").is_err());
    world.model.up.store(true, Ordering::SeqCst);
    world.wait_and_tick();
    let asked = world.lists().len();
    assert!(asked > 0 && world.wakes()[0].status == "completed");
    world.model.up.store(false, Ordering::SeqCst);
    assert!(post(&server, "guests", "guests-1", "Four people come on Friday.").is_err());
    world.model.up.store(true, Ordering::SeqCst);
    world.wait_and_tick();
    let answered = world.lists();
    assert_eq!(answered.len(), asked + 1, "{answered:?}");
    assert!(answered[asked].contains("`guests-1`: "), "{answered:?}");
    assert!(!answered[asked].contains("TOUCHY"), "{answered:?}");
}

/// The scheduler goes on with that job itself, so the agent mustn't do it as well.
#[test]
fn a_job_that_goes_on_after_its_question_is_not_told_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    let job = "asks_owed:cp-1:0";
    cut_off(&world.store, "scheduled:bins", job, 1, false);
    world.store.fail_turn(job, "no route", 3).unwrap();
    assert!(post(&server, "desk", "permit", "Please renew the permit.").is_err());
    world.model.up.store(true, Ordering::SeqCst);
    world.wait_and_tick();
    let lists = world.lists();
    assert_eq!(lists.len(), 1, "{lists:?}");
    assert!(lists[0].contains("`permit`: "), "{lists:?}");
    assert!(!lists[0].contains("asks_owed"), "{lists:?}");
    assert_eq!(world.status(job), TurnStatus::Pending);
}

/// A restart leaves such a job to the scheduler while it is owed. With nobody to go on with it, the
/// agent is told.
#[test]
fn a_restart_tells_of_a_job_after_its_question_only_when_nobody_goes_on_with_it() {
    for owed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _, store) = quiet(&bundle(dir.path()));
        let job = "asks_owed:cp-1:0";
        cut_off(&store, "scheduled:bins", job, 1, false);
        store.fail_turn(job, "no route", 3).unwrap();
        if owed {
            store.incr_counter("asks_owed:cp-1", 1).unwrap();
        }
        assert!(daemon.interrupted_turns().unwrap().is_empty());
        let status = store.turn_attempt(job).unwrap().unwrap().status;
        let (left, notices) = match owed {
            true => (TurnStatus::Pending, 0),
            false => (TurnStatus::Abandoned, 1),
        };
        assert_eq!(status, left, "owed: {owed}");
        assert_eq!(told(&store).len(), notices, "owed: {owed}");
    }
}

#[test]
fn more_failed_messages_than_one_list_takes_are_told_over_several_wakes() {
    let dir = tempfile::tempdir().unwrap();
    let world = OutageWorld::new(&bundle(dir.path()));
    let server = world.server();
    for n in 0..60 {
        let key = format!("alert-{n:02}");
        let payload = serde_json::to_value(TurnRequest::new("desk", "note it")).unwrap();
        let event = InboundEvent {
            transport: "test",
            idempotency_key: &key,
            payload: &payload,
        };
        world.store.record_inbound(&event, 1).unwrap();
        world.store.begin_turn(&key, 9, 1).unwrap();
        world.store.fail_turn(&key, "no route", 3).unwrap();
    }
    assert!(post(&server, "guests", "guests-1", "Four people come on Friday.").is_err());
    world.model.up.store(true, Ordering::SeqCst);
    world.wait_and_tick();
    world.wait_and_tick();
    let answered = world.answered();
    let listed: Vec<usize> = answered
        .iter()
        .map(|a| a.matches("no route").count())
        .collect();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_eq!(listed.iter().sum::<usize>(), 60, "{listed:?}");
    assert_eq!(world.wakes()[0].status, "completed");
}
