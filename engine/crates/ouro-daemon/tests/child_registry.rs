//! A sub-agent outlives the turn that started it. A later turn of the same conversation checks
//! on, waits for or cancels it by id, `subagent_wait` hands back its result in one call the
//! moment it reports. The daemon after one that stopped goes on with a child from its last saved
//! step, and one that saved none reads `interrupted`.
//!
//! Every turn here makes exactly one tool call through the real daemon tool stack, and the test
//! model replies with that tool's whole result, so each check reads what the tool returned.

use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, ManualClock, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, Role, StopReason, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome, Trust, Usage,
};
use ouro_daemon::hands::tools::SUBAGENT_ARC_KIND;
use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel, TurnRequest};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Longer than any check here should take; a wait this long means the test is broken.
const PATIENCE: Duration = Duration::from_secs(60);

/// The timeout given to a wait that should end early. One that runs to it takes at least this long,
/// so a test compares with it: a shorter limit would fail on a slow runner.
const WAIT: Duration = Duration::from_secs(120);

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn synthetic_bundle(dir: &Path) -> PathBuf {
    let root = dir.join("companion.ouro");
    write_file(&root, ".gitignore", "state/\n");
    write_file(
        &root,
        "agent.json",
        &json!({
            "name": "companion",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    );
    write_file(&root, "psyche/SOUL.md", "Helpful, truthful, reversible.");
    root
}

#[derive(Default)]
struct GateState {
    open: bool,
    holding: usize,
}

/// Holds every sub-agent whose task starts with `HOLD` at its model call, until the test opens
/// the gate or the child is cancelled.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
    saw_cancel: AtomicBool,
}

impl Gate {
    fn open(&self) {
        self.state.lock().unwrap().open = true;
        self.changed.notify_all();
    }

    /// Blocks until `count` children are held at their model call.
    fn wait_until_holding(&self, count: usize) {
        let give_up = Instant::now() + PATIENCE;
        let mut state = self.state.lock().unwrap();
        while state.holding < count {
            assert!(
                Instant::now() < give_up,
                "the child never reached its model"
            );
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }

    fn hold(&self, cancel: &CancelToken) -> Result<(), ModelError> {
        let give_up = Instant::now() + PATIENCE;
        let mut state = self.state.lock().unwrap();
        state.holding += 1;
        self.changed.notify_all();
        let outcome = loop {
            if state.open {
                break Ok(());
            }
            if cancel.is_cancelled() {
                self.saw_cancel.store(true, Ordering::SeqCst);
                break Err(ModelError::Cancelled);
            }
            if Instant::now() >= give_up {
                break Err(ModelError::Invalid("held too long".into()));
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(5))
                .unwrap()
                .0;
        };
        state.holding -= 1;
        self.changed.notify_all();
        outcome
    }
}

/// The synthetic model, except that it replies to a tool result with the whole result, and a
/// child whose task starts with `HOLD` waits at the gate, then replies `child finished: <task>`.
struct GatedModel(Arc<Gate>);

fn reply(text: String) -> ModelStream {
    Box::new(
        vec![
            Ok(ModelEvent::TextDelta(text)),
            Ok(ModelEvent::Usage(Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Usage::default()
            })),
            Ok(ModelEvent::Stop(StopReason::EndTurn)),
        ]
        .into_iter(),
    )
}

impl ModelExecutor for GatedModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let Some(last) = request.messages.last().filter(|m| m.role == Role::User) else {
            return SyntheticModel.complete(request, cancel);
        };
        if let Some(result) = last.content.iter().find_map(|b| match b {
            ContentBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        }) {
            return Ok(reply(result));
        }
        if last.text() == "List your tools." {
            let mut names: Vec<_> = request.tools.iter().map(|t| t.name.as_str()).collect();
            names.sort();
            return Ok(reply(json!(names).to_string()));
        }
        let held = last.content.iter().find_map(|b| match b {
            ContentBlock::Text { text, .. } if text.starts_with("HOLD") => Some(text.clone()),
            _ => None,
        });
        match held {
            Some(task) => {
                self.0.hold(cancel)?;
                Ok(reply(format!("child finished: {task}")))
            }
            None => SyntheticModel.complete(request, cancel),
        }
    }
}

fn gated_model() -> (Arc<Gate>, Arc<dyn ModelExecutor>) {
    let gate = Arc::new(Gate::default());
    let model: Arc<dyn ModelExecutor> = Arc::new(GatedModel(Arc::clone(&gate)));
    (gate, model)
}

/// Runs one turn of `session` that calls `tool` once with `input`, and returns what the tool
/// returned: its JSON, or its text when it is not JSON (an error).
fn call(
    daemon: &Daemon,
    model: &Arc<dyn ModelExecutor>,
    session: &str,
    tool: &str,
    input: Value,
) -> Value {
    let report = daemon
        .run_turn_arc(
            &TurnRequest::new(session, &format!("/tool {tool} {input}")),
            Arc::clone(model),
        )
        .unwrap();
    assert_eq!(report.status, "completed", "{report:?}");
    assert_eq!(report.steps, 2, "one tool call, then the reply: {report:?}");
    serde_json::from_str(&report.text).unwrap_or(Value::String(report.text))
}

fn spawn_child(
    daemon: &Daemon,
    model: &Arc<dyn ModelExecutor>,
    session: &str,
    task: &str,
) -> String {
    let spawned = call(
        daemon,
        model,
        session,
        "subagent_spawn",
        json!({"task": task}),
    );
    spawned["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no id in {spawned}"))
        .to_string()
}

fn record(daemon: &Daemon, id: &str) -> Value {
    daemon
        .arc_store()
        .unwrap()
        .get_record(SUBAGENT_ARC_KIND, id)
        .unwrap()
        .unwrap_or_else(|| panic!("no record for {id}"))
        .body
}

#[test]
fn a_later_turn_waits_for_the_child_an_earlier_turn_started_in_one_call() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let (gate, model) = gated_model();

    // Turn 1 starts the child and ends while it is still working.
    let id = spawn_child(&daemon, &model, "chat-1", "HOLD: count the open loops");
    assert!(id.starts_with("sub-"), "{id}");
    gate.wait_until_holding(1);
    let started = record(&daemon, &id);
    assert_eq!(started["state"], "running");
    assert_eq!(started["parent_session"], "chat-1");
    assert_eq!(started["task"], "HOLD: count the open loops");

    // Turn 2 finds the same child still running.
    let status = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": 1}),
    );
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(status["id"], id.as_str());

    // Turn 3 waits once: the child reports while the wait is blocked, and that one call returns
    // its result, long before the wait's own timeout.
    let opener = {
        let gate = Arc::clone(&gate);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            gate.open();
        })
    };
    let asked = Instant::now();
    let waited = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": WAIT.as_secs() * 1000}),
    );
    let took = asked.elapsed();
    opener.join().unwrap();
    assert_eq!(waited["status"], "completed", "{waited}");
    assert_eq!(
        waited["summary"],
        "child finished: HOLD: count the open loops"
    );
    assert!(
        took < WAIT,
        "the wait ended when the child reported, not at its timeout"
    );

    let finished = record(&daemon, &id);
    assert_eq!(finished["state"], "finished");
    assert_eq!(finished["result"]["status"], "completed");
    assert_eq!(
        finished["result"]["summary"],
        "child finished: HOLD: count the open loops"
    );

    // Later turns read the finished child from its record without waiting.
    let again = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": 1}),
    );
    assert_eq!(again["status"], "completed", "{again}");
}

/// A child works for the chat its parent does: its own, or the one that scheduled the parent's task.
#[test]
fn a_child_keeps_the_place_it_was_started_for() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let (gate, model) = gated_model();
    gate.open();
    let store = daemon.arc_store().unwrap();
    let room = ouro_arc::Source::session("teams:room", Some(41));
    for id in ["pack", "from-before"] {
        let task = store.wake_task(id.into(), id.into(), "pack".into(), "friend", 41);
        if id == "pack" {
            store.create_scheduled_task_from(&task, &room).unwrap();
        } else {
            store.create_scheduled_task(&task).unwrap();
        }
    }
    let source = |id: &str| store.record_source(SUBAGENT_ARC_KIND, id).unwrap();
    let chat = spawn_child(&daemon, &model, "chat-1", "count the open loops");
    assert_eq!(source(&chat).place, ouro_arc::Place::Chat("chat-1".into()));
    let packed = spawn_child(&daemon, &model, "scheduled:pack", "count the socks");
    assert_eq!(source(&packed), room);
    assert!(!record(&daemon, &packed).to_string().contains("teams:room"));
    let old = spawn_child(&daemon, &model, "scheduled:from-before", "count the hats");
    assert_eq!(source(&old), ouro_arc::Source::default());
}

#[test]
fn a_later_turn_cancels_the_child_an_earlier_turn_started() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let (gate, model) = gated_model();

    let id = spawn_child(&daemon, &model, "chat-1", "HOLD: draft the long report");
    gate.wait_until_holding(1);

    // Another conversation can neither see nor stop it.
    let foreign = call(
        &daemon,
        &model,
        "chat-2",
        "subagent_wait",
        json!({"id": id, "timeout_ms": 1}),
    );
    assert!(
        foreign.to_string().contains("no sub-agent"),
        "another conversation's child is unknown: {foreign}"
    );
    let foreign_cancel = call(
        &daemon,
        &model,
        "chat-2",
        "subagent_cancel",
        json!({"id": id}),
    );
    assert_eq!(foreign_cancel["cancelled"], false, "{foreign_cancel}");
    assert_eq!(record(&daemon, &id)["state"], "running");

    // A later turn of its own conversation stops it, and its in-flight model call sees that.
    let cancelled = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_cancel",
        json!({"id": id}),
    );
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");
    let waited = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": WAIT.as_secs() * 1000}),
    );
    assert_eq!(waited["status"], "cancelled", "{waited}");
    assert!(gate.saw_cancel.load(Ordering::SeqCst));

    let finished = record(&daemon, &id);
    assert_eq!(finished["state"], "finished");
    assert_eq!(finished["result"]["status"], "cancelled");
}

struct SteppedChild {
    gate: Arc<Gate>,
    waiting: AtomicBool,
    saw_note: AtomicBool,
    successful: AtomicUsize,
}

impl ModelExecutor for SteppedChild {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let child = request.messages.iter().any(|m| m.text() == "SHORT STEPS");
        if !child && request.messages.iter().any(|m| m.text().contains("/tool ")) {
            return GatedModel(Arc::clone(&self.gate)).complete(request, cancel);
        }
        let results: Vec<_> = request
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => Some(json!({"id": tool_use_id, "content": content, "is_error": is_error})),
                _ => None,
            })
            .collect();
        let call = |id: &str, tool: &str, input: Value| -> ModelStream {
            Box::new(
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(id, tool, input))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
                .into_iter(),
            )
        };
        if child {
            assert!(
                !request
                    .messages
                    .iter()
                    .any(|m| m.text().contains("PARENT NOTE"))
            );
            self.successful.store(
                results.iter().filter(|r| r["is_error"] == false).count(),
                Ordering::SeqCst,
            );
            if results.len() == 1 {
                assert_eq!(results[0]["is_error"], false, "{results:?}");
                assert!(
                    results[0]["content"]
                        .as_str()
                        .unwrap()
                        .contains("synthetic-step-1")
                );
                self.gate.hold(cancel)?;
            }
            return Ok(if results.len() < 3 {
                let n = results.len() + 1;
                call(
                    &format!("step-{n}"),
                    "shell",
                    json!({"command": format!("echo synthetic-step-{n}")}),
                )
            } else {
                reply(serde_json::to_string(&results).unwrap())
            });
        }
        if request.messages.iter().any(|m| {
            let text = m.text();
            text.contains("PARENT NOTE") || text.contains("was cancelled. Stop now")
        }) {
            self.saw_note.store(true, Ordering::SeqCst);
        }
        let spawned = results.iter().find_map(|r| {
            let value: Value = serde_json::from_str(r["content"].as_str()?).ok()?;
            value.get("id")?.as_str().map(str::to_string)
        });
        let Some(id) = spawned else {
            return Ok(call(
                "spawn",
                "subagent_spawn",
                json!({"task": "SHORT STEPS", "allowed_tools": ["shell"]}),
            ));
        };
        if let Some(result) = results.iter().rev().find_map(|r| {
            let value: Value = serde_json::from_str(r["content"].as_str()?).ok()?;
            value["status"]
                .as_str()
                .is_some_and(|status| status != "running")
                .then_some(value)
        }) {
            return Ok(reply(result.to_string()));
        }
        self.waiting.store(true, Ordering::SeqCst);
        Ok(call(
            &format!("wait-{}", results.len()),
            "subagent_wait",
            json!({"id": id, "timeout_ms": WAIT.as_secs() * 1000}),
        ))
    }
}

fn parent_note_during_child_steps(tool: &str) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Arc::new(Daemon::open(synthetic_bundle(dir.path())).unwrap());
    let (_, synthetic) = gated_model();
    let job = call(
        &daemon,
        &synthetic,
        "origin",
        "hand_off",
        json!({
            "job": "Run short steps.",
            "done_when": "All three steps finished.",
            "words": "Run short steps."
        }),
    );
    let id = job["handed_off"][0]
        .as_str()
        .unwrap_or_else(|| panic!("{job}"));
    let session = format!("scheduled:{id}");
    let gate = Arc::new(Gate::default());
    let model = Arc::new(SteppedChild {
        gate: Arc::clone(&gate),
        waiting: AtomicBool::new(false),
        saw_note: AtomicBool::new(false),
        successful: AtomicUsize::new(0),
    });
    std::thread::scope(|scope| {
        let parent = scope.spawn(|| {
            let mut req = TurnRequest::new(&session, "PARENT");
            req.trust = Trust::Family;
            daemon.run_turn_arc(&req, model.clone()).unwrap()
        });
        crate::patience::until("the child finished its first short shell step", || {
            gate.state.lock().unwrap().holding == 1
        });
        crate::patience::until("the parent is waiting for its child", || {
            model.waiting.load(Ordering::SeqCst)
        });
        let input = match tool {
            "steer_session" => json!({"session": session, "guidance": "PARENT NOTE"}),
            "hand_off" => json!({"id": id, "say": "PARENT NOTE"}),
            "cancel_scheduled_task" => json!({"id": id}),
            _ => unreachable!(),
        };
        let mut req = TurnRequest::new("origin", &format!("/tool {tool} {input}"));
        req.trust = Trust::Family;
        let injected = daemon.run_turn_arc(&req, synthetic.clone()).unwrap();
        assert_eq!(injected.status, "completed", "{injected:?}");
        gate.open();
        let report = parent.join().unwrap();
        assert_eq!(report.status, "completed", "{report:?}");
        assert!(model.saw_note.load(Ordering::SeqCst), "{report:?}");
        let result: Value = serde_json::from_str(&report.text).unwrap();
        assert_eq!(result["status"], "completed", "{result}");
        let steps: Vec<Value> = serde_json::from_str(result["summary"].as_str().unwrap()).unwrap();
        assert_eq!(steps.len(), 3, "{steps:?}");
        for (i, step) in steps.iter().enumerate() {
            let n = i + 1;
            assert_eq!(step["id"], format!("step-{n}"));
            let stopped = tool == "cancel_scheduled_task" && n > 1;
            assert_eq!(step["is_error"], stopped, "{step}");
            if stopped {
                assert!(
                    step["content"].as_str().unwrap().starts_with("skipped:"),
                    "{step}"
                );
            } else {
                assert!(
                    step["content"]
                        .as_str()
                        .unwrap()
                        .contains(&format!("synthetic-step-{n}")),
                    "{step}"
                );
            }
            assert!(!step["content"].as_str().unwrap().contains("PARENT NOTE"));
        }
        let evidence = if tool == "cancel_scheduled_task" {
            json!(["step-1"])
        } else {
            json!(["step-1", "step-2", "step-3"])
        };
        assert_eq!(result["evidence_refs"], evidence);
        eprintln!(
            "synthetic walk: {tool}; parent read its news; child successful steps: {evidence}"
        );
    });
}

#[test]
fn steering_the_parent_does_not_skip_its_childs_short_shell_steps() {
    parent_note_during_child_steps("steer_session");
}

#[test]
fn telling_the_parent_job_does_not_skip_its_childs_short_shell_steps() {
    parent_note_during_child_steps("hand_off");
}

#[test]
fn cancelling_the_parent_job_still_skips_its_childs_remaining_shell_steps() {
    parent_note_during_child_steps("cancel_scheduled_task");
}

#[test]
fn cancelling_a_child_between_short_shell_steps_still_stops_it() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let gate = Arc::new(Gate::default());
    let stepped = Arc::new(SteppedChild {
        gate: Arc::clone(&gate),
        waiting: AtomicBool::new(false),
        saw_note: AtomicBool::new(false),
        successful: AtomicUsize::new(0),
    });
    let model: Arc<dyn ModelExecutor> = stepped.clone();
    let input = json!({"task": "SHORT STEPS", "allowed_tools": ["shell"]});
    let mut req = TurnRequest::new("chat-1", &format!("/tool subagent_spawn {input}"));
    req.trust = Trust::Family;
    let report = daemon.run_turn_arc(&req, model.clone()).unwrap();
    assert_eq!(report.status, "completed", "{report:?}");
    assert_eq!(report.steps, 2, "{report:?}");
    let spawned: Value = serde_json::from_str(&report.text).unwrap();
    let id = spawned["id"].as_str().unwrap().to_owned();
    eprintln!("synthetic cancellation: spawned child");
    crate::patience::until("the child finished its first short shell step", || {
        gate.state.lock().unwrap().holding == 1
    });
    let (_, caller) = gated_model();
    let cancelled = call(
        &daemon,
        &caller,
        "chat-1",
        "subagent_cancel",
        json!({"id": id}),
    );
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");
    eprintln!("synthetic cancellation: cancelled child");
    let result = call(
        &daemon,
        &caller,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": WAIT.as_secs() * 1000}),
    );
    assert_eq!(result["status"], "cancelled", "{result}");
    assert_eq!(stepped.successful.load(Ordering::SeqCst), 1);
    assert!(gate.saw_cancel.load(Ordering::SeqCst));
}

#[test]
fn waiting_on_an_id_no_spawn_returned_answers_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let (_gate, model) = gated_model();

    let asked = Instant::now();
    let waited = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": "sub-never-spawned", "timeout_ms": WAIT.as_secs() * 1000}),
    );
    assert!(waited.to_string().contains("no sub-agent"), "{waited}");
    assert!(asked.elapsed() < WAIT);
}

#[test]
fn a_child_a_stopped_daemon_left_running_reads_interrupted_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    {
        // The record a daemon process leaves when it stops while its child runs.
        let before = Daemon::open(&root).unwrap();
        let store = before.arc_store().unwrap();
        store
            .put_record(
                SUBAGENT_ARC_KIND,
                "sub-1-orphan",
                &json!({
                    "id": "sub-1-orphan",
                    "task": "summarize the week",
                    "tools": ["sense_status"],
                    "sandbox_profile": "inherit",
                    "started_at_ms": 1,
                    "parent_session": "chat-1",
                    "state": "running",
                    "boot": "a-stopped-process",
                }),
            )
            .unwrap();
        // One saved before records carried a result.
        store
            .put_record(
                SUBAGENT_ARC_KIND,
                "sub-2-legacy",
                &json!({"id": "sub-2-legacy", "parent_session": "chat-1", "state": "interrupted"}),
            )
            .unwrap();
    }

    // The next daemon marks it when it starts, before anyone asks.
    let after = Daemon::open(&root).unwrap();
    let reconciled = record(&after, "sub-1-orphan");
    assert_eq!(reconciled["state"], "interrupted");
    assert_eq!(reconciled["result"]["status"], "interrupted");
    assert_eq!(reconciled["task"], "summarize the week");
    assert_eq!(reconciled["parent_session"], "chat-1");

    let (_gate, model) = gated_model();
    let status = call(
        &after,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": "sub-1-orphan", "timeout_ms": 1}),
    );
    assert_eq!(status["status"], "interrupted", "{status}");
    assert!(
        status["summary"]
            .as_str()
            .unwrap()
            .contains("may already have sent or changed something"),
        "{status}"
    );

    let asked = Instant::now();
    let waited = call(
        &after,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": "sub-1-orphan", "timeout_ms": WAIT.as_secs() * 1000}),
    );
    assert_eq!(waited["status"], "interrupted", "{waited}");
    assert!(asked.elapsed() < WAIT);

    let legacy = call(
        &after,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": "sub-2-legacy", "timeout_ms": 1}),
    );
    assert_eq!(legacy["status"], "interrupted", "{legacy}");

    // Its record answers only the conversation that started it.
    let foreign = call(
        &after,
        &model,
        "chat-2",
        "subagent_wait",
        json!({"id": "sub-1-orphan", "timeout_ms": 1}),
    );
    assert!(foreign.to_string().contains("no sub-agent"), "{foreign}");
}

/// A child that calls what its task names, `CALL <tool> <input>`, then waits at the gate.
struct ActingChild(Arc<Gate>);

impl ModelExecutor for ActingChild {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let task = request.messages.iter().find_map(|m| {
            let text = m.text();
            text.strip_prefix("CALL ").map(str::to_string)
        });
        let Some(task) = task else {
            return GatedModel(Arc::clone(&self.0)).complete(request, cancel);
        };
        if request.messages.iter().any(|m| m.has_tool_use()) {
            self.0.hold(cancel)?;
            return Ok(reply("done".into()));
        }
        let (tool, input) = task.split_once(' ').unwrap();
        Ok(Box::new(
            vec![
                Ok(ModelEvent::Block(ContentBlock::ToolUse {
                    id: "call-1".into(),
                    name: tool.into(),
                    input: serde_json::from_str(input).unwrap(),
                })),
                Ok(ModelEvent::Usage(Usage::default())),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
            .into_iter(),
        ))
    }
}

/// What the parent hears of a child that made one call and was then cut off by a restart.
fn told_of_a_cut_off_child(tool: &str, input: &Value) -> (tempfile::TempDir, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let before = Daemon::open(&root).unwrap();
    let gate = Arc::new(Gate::default());
    let model: Arc<dyn ModelExecutor> = Arc::new(ActingChild(Arc::clone(&gate)));
    let input = json!({"task": format!("CALL {tool} {input}"), "allowed_tools": [tool]});
    let mut ask = TurnRequest::new("chat-1", &format!("/tool subagent_spawn {input}"));
    ask.trust = Trust::Family;
    let spawned = before.run_turn_arc(&ask, Arc::clone(&model)).unwrap();
    let spawned: Value = serde_json::from_str(&spawned.text).unwrap();
    let id = spawned["id"].as_str().unwrap().to_string();
    gate.wait_until_holding(1);

    // The bundle as the killed process leaves it: its database, naming a process that is gone.
    let left = dir.path().join("left");
    let root = synthetic_bundle(&left);
    let mut orphan = record(&before, &id);
    orphan["boot"] = json!("a-stopped-process");
    orphan.as_object_mut().unwrap().remove("owner_pid");
    let store = Daemon::open(&root).unwrap().arc_store().unwrap();
    store.put_record(SUBAGENT_ARC_KIND, &id, &orphan).unwrap();
    drop(store);
    gate.open();

    let after = Daemon::open(&root).unwrap();
    let status = call(
        &after,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": 1}),
    );
    assert_eq!(status["status"], "interrupted", "{status}");
    (dir, id, status["summary"].as_str().unwrap().to_string())
}

#[test]
fn a_parent_hears_what_its_cut_off_child_already_did() {
    let input = json!({"path": "sent.txt", "content": "synthetic order"});
    let (dir, id, told) = told_of_a_cut_off_child("write_file", &input);
    let wrote = dir.path().join("companion.ouro").join("sent.txt");
    assert!(
        wrote.is_file(),
        "the child acted before it was cut off: {told}"
    );
    for part in [
        "`write_file`",
        "synthetic order",
        "(finished)",
        "Check what they did",
        "arc_query",
        &id,
    ] {
        assert!(told.contains(part), "no {part:?} in: {told}");
    }
    assert!(!told.contains("Spawn it again"), "{told}");
}

#[test]
fn a_child_cut_off_after_only_reading_can_be_spawned_again() {
    let (_dir, _id, told) =
        told_of_a_cut_off_child("read_file", &json!({"path": "psyche/SOUL.md"}));
    assert!(told.contains("Spawn it again"), "{told}");
    assert!(!told.contains("may already"), "{told}");
}

#[test]
fn another_daemon_starting_on_the_bundle_leaves_a_live_child_running() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let first = Daemon::open(&root).unwrap();
    let (gate, model) = gated_model();
    let id = spawn_child(&first, &model, "chat-1", "HOLD: watch the inbox");
    gate.wait_until_holding(1);

    // A second daemon in this process runs its start-up check while the child still works.
    let second = Daemon::open(&root).unwrap();
    assert_eq!(record(&second, &id)["state"], "running");
    let status = call(
        &second,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": 1}),
    );
    assert_eq!(status["status"], "running", "{status}");

    let cancelled = call(
        &second,
        &model,
        "chat-1",
        "subagent_cancel",
        json!({"id": id}),
    );
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");
    let waited = call(
        &first,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": WAIT.as_secs() * 1000}),
    );
    assert_eq!(waited["status"], "cancelled", "{waited}");
}

/// Answers a child whose task is `BLANK` with nothing, however often it is asked.
struct BlankChild(Arc<dyn ModelExecutor>);

impl ModelExecutor for BlankChild {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if request.messages.iter().any(|m| m.text() == "BLANK") {
            return Ok(reply(String::new()));
        }
        self.0.complete(request, cancel)
    }
}

#[test]
fn a_child_that_says_nothing_is_failed_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(BlankChild(gated_model().1));
    let id = spawn_child(&daemon, &model, "chat-1", "BLANK");
    let waited = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": 120_000}),
    );
    assert_eq!(waited["status"], "failed", "{waited}");
    let why = waited["summary"].as_str().unwrap();
    assert!(why.contains("it stopped with EndTurn"), "{why}");

    // Handed over from outside a turn, it isn't called completed either.
    let answer = daemon
        .execute_action_arc(
            "delegate",
            &json!({"task": "BLANK"}),
            None,
            model,
            LaneName::Inner,
        )
        .unwrap();
    assert_eq!(answer["ok"], false, "{answer}");
    let outcome = &answer["outcome"];
    assert_eq!(outcome["state"], "failed", "{answer}");
    let why = outcome["error"]["message"].as_str().unwrap();
    assert!(why.contains("it stopped with EndTurn"), "{why}");
}

#[test]
fn a_helpers_receipt_record_and_request_agree_on_its_named_tools() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let (_gate, model) = gated_model();
    let both = json!(["read_file", "peek_session"]);
    for (i, (trust, requested, expected)) in [
        (Trust::Friend, both.clone(), json!(["read_file"])),
        (Trust::Family, both, json!(["peek_session", "read_file"])),
        (Trust::Friend, json!(["peek_session"]), json!([])),
        (Trust::Friend, json!([]), json!([])),
        (
            Trust::Acquaintance,
            json!(["peek_session", "read_file", "schedule_task"]),
            json!(["read_file"]),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("chat-{i}");
        let input = json!({"task": "List your tools.", "allowed_tools": requested});
        let mut turn = TurnRequest::new(&session, &format!("/tool subagent_spawn {input}"));
        turn.trust = trust;
        let report = daemon.run_turn_arc(&turn, model.clone()).unwrap();
        let spawned: Value = serde_json::from_str(&report.text).unwrap();
        let id = spawned["id"].as_str().unwrap();
        let waited = call(
            &daemon,
            &model,
            &session,
            "subagent_wait",
            json!({"id": id}),
        );
        assert_eq!(waited["status"], "completed", "{waited}");
        let sent: Value = serde_json::from_str(waited["summary"].as_str().unwrap()).unwrap();
        assert_eq!(sent, expected, "{trust:?}");
        assert_eq!(spawned["tools"], expected, "{trust:?}");
        assert_eq!(record(&daemon, id)["tools"], expected, "{trust:?}");
        for name in ["peek_session", "schedule_task"] {
            let asked = |tools: &Value| tools.as_array().unwrap().contains(&json!(name));
            let kept_back = asked(&requested) && !asked(&expected);
            let told = spawned["note"].to_string().contains(name);
            assert_eq!(told, kept_back, "{name}: {spawned}");
        }
    }
}

#[test]
fn a_guest_child_spawned_without_allowed_tools_gets_the_guests_read_only_tools() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let (_gate, model) = gated_model();
    let catalog = daemon.tool_descriptors().unwrap();
    assert!(catalog.iter().any(|d| d.name == "look_up"));
    // The child inherits the Friend turn's reads, not every read the daemon knows.
    let mut read_only: Vec<String> = catalog
        .into_iter()
        .filter(|d| (d.effect == Effect::Read || d.looks_up_web) && !d.refuses_guests)
        .filter(|d| d.needs.is_none_or(|needs| needs <= Trust::Friend))
        .map(|d| d.name)
        .collect();
    // Each turn adds this one, for its own model.
    read_only.push("set_effort".into());
    read_only.sort();
    read_only.dedup();
    for held in ["sense_status", "web_search", "fetch_url"] {
        assert!(read_only.iter().any(|name| name == held), "{held}");
    }
    for private in ["arc_query", "desk_search", "peek_session"] {
        assert!(!read_only.iter().any(|name| name == private));
    }
    assert!(!read_only.iter().any(|name| name == "desk_record_write"));
    assert!(read_only.iter().any(|name| name == "sent_message_status"));

    let spawned = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_spawn",
        json!({"task": "/tool sense_status {}"}),
    );
    assert_eq!(spawned["tools"], json!(read_only), "{spawned}");
    let id = spawned["id"].as_str().unwrap();
    assert_eq!(record(&daemon, id)["tools"], json!(read_only));
    // Some models fill every field: blank ones ask for nothing else.
    let filled = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_spawn",
        json!({"task": "/tool sense_status {}", "allowed_tools": [""], "sandbox_profile": "",
            "max_steps": 0, "max_tokens": 0, "timeout_ms": 0}),
    );
    assert_eq!(filled["tools"], json!(read_only), "{filled}");
    let waited = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": filled["id"], "timeout_ms": 0}),
    );
    assert_eq!(waited["status"], "completed", "{waited}");
    let waited = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": id, "timeout_ms": WAIT.as_secs() * 1000}),
    );
    assert_eq!(waited["status"], "completed", "{waited}");
    assert_eq!(
        waited["evidence_refs"].as_array().unwrap().len(),
        1,
        "the read tool ran: {waited}"
    );

    // A tool that changes things is out of the child's reach.
    let writer = spawn_child(
        &daemon,
        &model,
        "chat-1",
        r#"/tool desk_record_write {"text":"from a child"}"#,
    );
    let waited = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id": writer, "timeout_ms": WAIT.as_secs() * 1000}),
    );
    assert_eq!(waited["status"], "completed", "{waited}");
    assert!(
        waited["summary"]
            .as_str()
            .unwrap()
            .contains("unknown tool `desk_record_write`"),
        "{waited}"
    );
    assert_eq!(waited["evidence_refs"], json!([]), "{waited}");
}

/// `act` notes what it did. `hang` notes that it began, and never ends.
struct Acts(PathBuf);

impl ToolExecutor for Acts {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let tool = |name: &str| {
            ToolDescriptor::new(name, "Acts.", json!({"type": "object"}))
                .with_effect(Effect::Consequential, false)
        };
        vec![tool("act"), tool("hang")]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        let did = format!("{} {}", call.name, call.input["n"]);
        let mut file = std::fs::File::options();
        let file = file.create(true).append(true).open(&self.0);
        writeln!(file.unwrap(), "{did}").unwrap();
        if call.name == "hang" {
            loop {
                std::thread::park();
            }
        }
        ToolOutcome::ok(format!("did {did}"))
    }
}

/// A child told to `WORK` acts once, then acts again and hangs in one step. Once it has the results
/// of that step, its report is all it was told. One told to `STALL` reports that at once, unless
/// the daemon is to die in its first request, which is then noted in this file and never ends.
struct Works(Option<PathBuf>);

impl ModelExecutor for Works {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let task = serde_json::to_string(&request.messages[0].content).unwrap();
        if task.contains("STALL") && !task.contains("/tool") {
            if let Some(did) = &self.0 {
                std::fs::write(did, "hang\n").unwrap();
                loop {
                    std::thread::park();
                }
            }
            return Ok(reply(serde_json::to_string(&request.messages).unwrap()));
        }
        if !task.contains("WORK") || task.contains("/tool") {
            return GatedModel(Arc::default()).complete(request, cancel);
        }
        let steps = request.messages.iter().filter(|m| m.has_tool_use()).count();
        let uses = |calls: &[(&str, u8)]| {
            let blocks = calls.iter().map(|(name, n)| {
                let use_ = ContentBlock::tool_use(format!("c{n}"), *name, json!({"n": n}));
                Ok(ModelEvent::Block(use_))
            });
            let mut events: Vec<_> = blocks.collect();
            events.push(Ok(ModelEvent::Stop(StopReason::ToolUse)));
            Ok(Box::new(events.into_iter()) as ModelStream)
        };
        match steps {
            0 => uses(&[("act", 1)]),
            1 => uses(&[("act", 2), ("hang", 3)]),
            _ => Ok(reply(serde_json::to_string(&request.messages).unwrap())),
        }
    }
}

fn worker(root: &Path) -> Daemon {
    let acts = Arc::new(Acts(root.join("did.txt")));
    Daemon::open(root).unwrap().with_extra_tools(acts)
}

const STEPS: &str = "subagent_steps";

/// Re-entered by the test below: a daemon whose child acts, for the test to kill. The bundle
/// and the child's task arrive on stdin.
#[test]
#[ignore = "child-process helper; run by the test below"]
fn daemon_that_dies_while_its_child_acts() {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let root = PathBuf::from(line.trim());
    let daemon = worker(&root);
    let mut task = String::new();
    std::io::stdin().read_line(&mut task).unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(Works(Some(root.join("did.txt"))));
    let input = json!({"task": task.trim(), "allowed_tools": ["act", "hang"], "max_steps": 3});
    let spawned = call(&daemon, &model, "job", "subagent_spawn", input);
    std::fs::write(root.join("id.tmp"), spawned["id"].as_str().unwrap()).unwrap();
    std::fs::rename(root.join("id.tmp"), root.join("id.txt")).unwrap();
    std::thread::sleep(Duration::from_secs(600));
}

/// Kills a daemon whose child has saved that many `steps` and goes on with the child in the next one, whose clock is
/// `away` later. Returns everything the child was told, and what it did.
fn goes_on_after(task: &str, steps: u64, away: Duration) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let helper = "child_registry::daemon_that_dies_while_its_child_acts";
    let mut dying = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", helper])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(dying.stdin.take().unwrap(), "{}\n{task}", root.display()).unwrap();
    let did = || std::fs::read_to_string(root.join("did.txt")).unwrap_or_default();
    let give_up = Instant::now() + PATIENCE;
    while !did().contains("hang") || !root.join("id.txt").exists() {
        assert!(Instant::now() < give_up, "the child never hung: {}", did());
        std::thread::sleep(Duration::from_millis(20));
    }
    dying.kill().unwrap();
    dying.wait().unwrap();
    let id = std::fs::read_to_string(root.join("id.txt")).unwrap();

    let now = ouro_core::SystemClock.now_ms() + away.as_millis() as u64;
    let daemon = Arc::new(worker(&root).with_clock(Arc::new(ManualClock::new(now))));
    assert_eq!(record(&daemon, &id)["state"], "running", "it can go on");
    let model: Arc<dyn ModelExecutor> = Arc::new(Works(None));
    let config = ControlConfig::default();
    let _server = ControlServer::start(daemon.clone(), model.clone(), None, config).unwrap();
    let wait = json!({"id": id, "timeout_ms": WAIT.as_millis() as u64});
    let result = call(&daemon, &model, "job", "subagent_wait", wait);
    assert_eq!(result["status"], "completed", "{result}");
    let usage = &result["usage"];
    assert_eq!(
        usage["input_tokens"], 1,
        "only its report says what it used"
    );
    let taken = &record(&daemon, &id)["taken_over"];
    assert_eq!(
        taken[0]["after_steps"], steps,
        "its record still says so: {taken}"
    );
    let store = daemon.arc_store().unwrap();
    assert!(store.list(STEPS).unwrap().is_empty(), "they go with it");
    assert!(store.list("subagent_ended_calls").unwrap().is_empty());
    (result["summary"].as_str().unwrap().into(), did())
}

#[test]
fn a_child_goes_on_after_its_daemon_died_and_does_nothing_twice() {
    let (told, did) = goes_on_after("WORK", 2, Duration::ZERO);
    assert_eq!(did, "act 1\nact 2\nhang 3\n", "nothing was done twice");
    for part in [
        "did act 1",
        "did act 2",
        "may or may not have finished",
        "You were cut off",
    ] {
        assert!(told.contains(part), "no {part:?} in {told}");
    }
    assert!(!told.contains("time_utc: "), "it knows the time: {told}");
}

#[test]
fn a_child_that_goes_on_hours_later_is_told_the_time() {
    for (task, steps) in [("WORK", 2), ("STALL", 0)] {
        let (told, _) = goes_on_after(task, steps, Duration::from_secs(2 * 3600));
        assert_eq!(told.matches("time_utc: ").count(), 1, "{task}: {told}");
    }
}

/// Leaves child `id` of `job` as a daemon that is gone would, with `steps` if it had saved any.
fn leave(daemon: &Daemon, id: &str, steps: Option<Value>) {
    let store = daemon.arc_store().unwrap();
    let left = json!({
        "parent_session": "job", "state": "running", "boot": "gone", "owner_pid": 999_999_999,
        "calls": {"total": 1, "latest": [{"tool": "send", "input": "{}", "outcome": "finished"}]},
    });
    store.put_record(SUBAGENT_ARC_KIND, id, &left).unwrap();
    if let Some(steps) = steps {
        store.put_record(STEPS, id, &steps).unwrap();
    }
}

#[test]
fn a_child_that_cannot_go_on_is_over_and_its_parent_hears_what_it_did() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Arc::new(Daemon::open(synthetic_bundle(dir.path())).unwrap());
    daemon.arc_store().unwrap();
    // One that this version can't read, one that stops the daemon each time, and one that an older
    // version ended.
    leave(&daemon, "sub-odd", Some(json!({"steps": {"spec": "odd"}})));
    leave(&daemon, "sub-bad", Some(json!({"steps": {}, "tries": 3})));
    // Cancelled while it was still in a call.
    leave(&daemon, "sub-stopped", Some(json!({"steps": {}})));
    let store = daemon.arc_store().unwrap();
    let mut stopped = store
        .get_record(SUBAGENT_ARC_KIND, "sub-stopped")
        .unwrap()
        .unwrap();
    stopped.body["cancelled"] = json!(true);
    let (id, body) = ("sub-stopped", &stopped.body);
    store
        .cas_update(SUBAGENT_ARC_KIND, id, stopped.generation, body)
        .unwrap();
    store.put_record(STEPS, "sub-over", &json!({})).unwrap();
    let (_gate, model) = gated_model();
    let config = ControlConfig::default();
    let _server = ControlServer::start(daemon.clone(), model.clone(), None, config).unwrap();
    for id in ["sub-odd", "sub-bad"] {
        let wait = json!({"id": id, "timeout_ms": WAIT.as_millis() as u64});
        let result = call(&daemon, &model, "job", "subagent_wait", wait);
        assert_eq!(result["status"], "interrupted", "{result}");
        let told = result["summary"].as_str().unwrap();
        assert!(told.contains("`send` (finished)"), "{told}");
    }
    assert_eq!(
        record(&daemon, "sub-stopped")["result"]["status"],
        "cancelled"
    );
    assert!(store.list(STEPS).unwrap().is_empty());
}
