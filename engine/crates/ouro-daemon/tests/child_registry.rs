//! A sub-agent outlives the turn that started it. A later turn of the same conversation checks
//! on, waits for or cancels it by id, `subagent_wait` hands back its result in one call the
//! moment it reports, and a child a stopped daemon left `running` reads `interrupted` after the
//! next daemon starts.
//!
//! Every turn here makes exactly one tool call through the real daemon tool stack, and the test
//! model replies with that tool's whole result, so each check reads what the tool returned.

use ouro_core::{
    CancelToken, ContentBlock, Effect, Message, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, Role, StopReason, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome, Trust, Usage,
};
use ouro_daemon::hands::tools::SUBAGENT_ARC_KIND;
use ouro_daemon::{
    BackgroundScheduler, ControlConfig, ControlServer, Daemon, SchedulerConfig, SyntheticModel,
    TurnRequest,
};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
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
    call_as(daemon, model, session, tool, input, Trust::Friend)
}

fn call_as(
    daemon: &Daemon,
    model: &Arc<dyn ModelExecutor>,
    session: &str,
    tool: &str,
    input: Value,
    trust: Trust,
) -> Value {
    let mut req = TurnRequest::new(session, &format!("/tool {tool} {input}"));
    req.trust = trust;
    let report = daemon.run_turn_arc(&req, Arc::clone(model)).unwrap();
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

struct ResumableModel {
    gate: Option<Arc<Gate>>,
    job_root: Option<PathBuf>,
}

struct BlankRetryModel {
    gate: Option<Arc<Gate>>,
    calls: AtomicUsize,
}

impl ModelExecutor for BlankRetryModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if !request
            .messages
            .iter()
            .any(|m| m.text() == "finish blank retry")
        {
            return GatedModel(Arc::default()).complete(request, cancel);
        }
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Box::new(
                [
                    Ok(ModelEvent::Usage(Usage {
                        input_tokens: 3,
                        ..Usage::default()
                    })),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
                .into_iter(),
            ));
        }
        if let Some(gate) = &self.gate {
            gate.hold(cancel)?;
        }
        Ok(reply("the blank retry finished".into()))
    }
}

struct NoteOnce {
    path: PathBuf,
    gate: Arc<Gate>,
}

impl ToolExecutor for NoteOnce {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "note_once",
                "Writes the synthetic effect.",
                json!({"type":"object"}),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
        ]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        unreachable!("the turn calls the cancellable entry")
    }

    fn execute_cancellable(
        &self,
        _: &ToolCall,
        _: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .unwrap();
        writeln!(file, "acted once").unwrap();
        self.gate.hold(cancel).unwrap();
        ToolOutcome::ok("noted once")
    }
}

impl ModelExecutor for ResumableModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if let Some(root) = &self.job_root {
            std::fs::write(
                root.join("job-request.json"),
                serde_json::to_string(&request.messages).unwrap(),
            )
            .unwrap();
        }
        if request.messages.iter().any(|m| {
            m.text().starts_with("/tool append_file") || m.text().starts_with("/tool note_once")
        }) && request.messages.iter().any(Message::has_tool_use)
        {
            if let Some(gate) = &self.gate {
                gate.hold(cancel)?;
            }

            return Ok(reply("the saved child finished".into()));
        }
        if let Some(root) = &self.job_root
            && request.messages.iter().flat_map(|m| &m.content).any(|b| {
                matches!(b, ContentBlock::Text { text, .. }
                    if text.starts_with("[Scheduled Task: checkpointed child job"))
            })
        {
            let results: Vec<Value> = request
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .filter_map(|b| match b {
                    ContentBlock::ToolResult { content, .. } => serde_json::from_str(content).ok(),
                    _ => None,
                })
                .collect();
            if results
                .iter()
                .any(|r| r["summary"] == "the saved child finished")
            {
                return Ok(reply("the waiting job got its child's result".into()));
            }
            let call = match results
                .iter()
                .find(|r| r["id"].as_str().is_some_and(|id| id.starts_with("sub-")))
            {
                Some(spawned) => {
                    let path = root.join("child-id.json");
                    let mut file = match std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                    {
                        Ok(file) => Some(file),
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                        Err(error) => panic!("could not record the synthetic child id: {error}"),
                    };
                    if let Some(file) = &mut file {
                        write!(file, "{spawned}").unwrap();
                        file.sync_all().unwrap();
                    }
                    ContentBlock::tool_use(
                        "wait-child",
                        "subagent_wait",
                        json!({"id": spawned["id"], "timeout_ms": 10_000}),
                    )
                }
                None => ContentBlock::tool_use(
                    "spawn-child",
                    "subagent_spawn",
                    json!({
                        "task": format!("/tool append_file {}", json!({"path": root.join("effect.txt"), "content": "acted once"})),
                        "allowed_tools": ["append_file"],
                    }),
                ),
            };
            return Ok(Box::new(
                vec![
                    Ok(ModelEvent::Block(call)),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
                .into_iter(),
            ));
        }
        GatedModel(Arc::default()).complete(request, cancel)
    }
}

#[test]
#[ignore = "test-owned process helper"]
fn child_daemon_that_dies() {
    let mut root = String::new();
    std::io::stdin().read_line(&mut root).unwrap();
    if root.trim().is_empty() {
        return;
    }
    let root = Path::new(root.trim());
    let gate = Arc::new(Gate::default());
    let in_call = root.join("in-call").exists();
    let mut daemon = Daemon::open(root).unwrap();
    if in_call {
        daemon = daemon.with_extra_tools(Arc::new(NoteOnce {
            path: root.join("effect.txt"),
            gate: Arc::clone(&gate),
        }));
    }
    let mut model: Arc<dyn ModelExecutor> = Arc::new(ResumableModel {
        gate: (!in_call).then(|| Arc::clone(&gate)),
        job_root: root.join("handoff").exists().then(|| root.to_path_buf()),
    });
    if root.join("blank-budget.json").exists() {
        let budget: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("blank-budget.json")).unwrap())
                .unwrap();
        model = Arc::new(BlankRetryModel {
            gate: Some(Arc::clone(&gate)),
            calls: AtomicUsize::new(0),
        });
        let spawned = call_as(
            &daemon,
            &model,
            "blank-chat",
            "subagent_spawn",
            json!({"task":"finish blank retry", "max_steps":budget["steps"], "max_tokens":budget["tokens"]}),
            Trust::Family,
        );
        std::fs::write(root.join("child-id.json"), spawned.to_string()).unwrap();
    } else if root.join("handoff").exists() {
        let job = call_as(
            &daemon,
            &model,
            "waiting-chat",
            "hand_off",
            json!({
                "job": "checkpointed child job", "done_when": "the child result reaches this job",
                "words": "Finish the synthetic child once.",
            }),
            Trust::Family,
        );
        assert!(job["handed_off"][0].is_string(), "{job}");
        std::fs::write(root.join("job-id.json"), job.to_string()).unwrap();
        let scheduler =
            BackgroundScheduler::new(Arc::new(daemon), model, SchedulerConfig::default());
        std::thread::spawn(move || {
            for _ in 0..4 {
                let tick = scheduler.tick();
                assert!(tick.errors.is_empty(), "{tick:?}");
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    } else {
        let spawned = call_as(
            &daemon,
            &model,
            "waiting-job",
            "subagent_spawn",
            json!({
                "task": if in_call { "/tool note_once {}".into() } else {
                    format!("/tool append_file {}", json!({"path": root.join("effect.txt"), "content": "acted once"}))
                },
                "allowed_tools": [if in_call { "note_once" } else { "append_file" }],
            }),
            Trust::Family,
        );
        std::fs::write(root.join("child-id.json"), spawned.to_string()).unwrap();
    }
    gate.wait_until_holding(1);
    let deadline = Instant::now() + PATIENCE;
    loop {
        match std::fs::read_to_string(root.join("child-id.json")) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(spawned) if spawned["id"].as_str().is_some() => break,
                Ok(spawned) => panic!("the synthetic child has no id: {spawned}"),
                Err(error) if error.is_eof() => {}
                Err(error) => panic!("the synthetic child id is invalid: {error}"),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("the synthetic child id could not be read: {error}"),
        }
        assert!(
            Instant::now() < deadline,
            "the synthetic child id was never recorded"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("child has acted and is waiting");
    std::io::stdout().flush().unwrap();
    std::thread::sleep(PATIENCE);
}

#[test]
fn a_restarted_child_keeps_its_id_and_does_not_repeat_a_completed_effect() {
    restart_child(false, false, false);
}

#[test]
fn startup_resumes_a_child_even_when_no_parent_turn_is_waiting() {
    restart_child(true, false, false);
}

#[test]
fn a_handed_off_job_gets_its_restarted_childs_result() {
    restart_child(true, true, false);
}

#[test]
fn recovery_does_not_replay_an_effect_whose_tool_never_returned() {
    restart_child(true, false, true);
}

#[test]
fn discarded_blank_responses_do_not_restore_their_step_or_token_allowance_after_a_crash() {
    for budget in [
        json!({"steps":2,"tokens":null}),
        json!({"steps":null,"tokens":5}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = synthetic_bundle(dir.path());
        std::fs::write(root.join("blank-budget.json"), budget.to_string()).unwrap();
        let mut dying = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "child_registry::child_daemon_that_dies",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(dying.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
        let ready = BufReader::new(dying.stdout.take().unwrap())
            .lines()
            .any(|line| line.unwrap().contains("child has acted and is waiting"));
        dying.kill().unwrap();
        dying.wait().unwrap();
        assert!(
            ready,
            "the test-owned child did not reach its blank-response retry"
        );
        let spawned: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("child-id.json")).unwrap())
                .unwrap();
        let id = spawned["id"].as_str().unwrap();
        let daemon = Daemon::open(&root).unwrap();
        assert_eq!(record(&daemon, id)["checkpoint"]["progress"]["steps"], 1);
        assert_eq!(
            record(&daemon, id)["checkpoint"]["progress"]["usage"]["input_tokens"],
            3
        );
        let scripted = Arc::new(BlankRetryModel {
            gate: None,
            calls: AtomicUsize::new(0),
        });
        let model: Arc<dyn ModelExecutor> = scripted.clone();
        let result = call(
            &daemon,
            &model,
            "blank-chat",
            "subagent_wait",
            json!({"id":id,"timeout_ms":10_000}),
        );
        let expected = if budget["steps"].is_null() {
            "budget_exceeded"
        } else {
            "failed"
        };
        assert_eq!(result["status"], expected, "{budget}: {result}");
        assert_eq!(scripted.calls.load(Ordering::SeqCst), 1);
        assert_eq!(result["usage"]["input_tokens"], 6);
    }
}

fn restart_child(at_startup: bool, handoff: bool, in_call: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    if handoff {
        std::fs::write(root.join("handoff"), "").unwrap();
    }
    if in_call {
        std::fs::write(root.join("in-call"), "").unwrap();
    }
    let mut dying = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "child_registry::child_daemon_that_dies",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(dying.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
    let ready = BufReader::new(dying.stdout.take().unwrap())
        .lines()
        .any(|line| line.unwrap().contains("child has acted and is waiting"));
    dying.kill().unwrap();
    dying.wait().unwrap();
    assert!(
        ready,
        "the test-owned daemon never reached the interrupted step; last request: {}; job: {}",
        std::fs::read_to_string(root.join("job-request.json")).unwrap_or_default(),
        std::fs::read_to_string(root.join("job-id.json")).unwrap_or_default()
    );
    let spawned: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("child-id.json")).unwrap())
            .unwrap();
    let id = spawned["id"].as_str().unwrap();
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    assert!(root.join("effect.txt").exists(), "{}", record(&daemon, id));
    let model: Arc<dyn ModelExecutor> = Arc::new(ResumableModel {
        gate: None,
        job_root: handoff.then(|| root.clone()),
    });
    let mut server = at_startup.then(|| {
        ControlServer::start(
            Arc::clone(&daemon),
            Arc::clone(&model),
            None,
            ControlConfig::default(),
        )
        .unwrap()
    });
    if at_startup {
        let deadline = Instant::now() + PATIENCE;
        while record(&daemon, id)["state"] != "finished" {
            assert!(Instant::now() < deadline, "startup did not resume {id}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let parent = record(&daemon, id)["parent_session"]
        .as_str()
        .unwrap()
        .to_string();
    let inspection = if handoff {
        gated_model().1
    } else {
        Arc::clone(&model)
    };
    let result = call(
        &daemon,
        &inspection,
        &parent,
        "subagent_wait",
        json!({"id": id, "timeout_ms": 10_000}),
    );
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["summary"], "the saved child finished");
    assert_eq!(
        std::fs::read_to_string(root.join("effect.txt"))
            .unwrap()
            .trim(),
        "acted once"
    );
    assert_eq!(record(&daemon, id)["result"], result);
    if in_call {
        assert!(
            record(&daemon, id)["checkpoint"]["history"]
                .to_string()
                .contains("it may or may not have finished")
        );
        assert_eq!(result["evidence_refs"], json!([]));
    }
    if handoff {
        let job: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("job-id.json")).unwrap())
                .unwrap();
        let job_id = job["handed_off"][0].as_str().unwrap();
        let deadline = Instant::now() + PATIENCE;
        loop {
            let task = daemon
                .arc_store()
                .unwrap()
                .get_scheduled_task(job_id)
                .unwrap()
                .unwrap();
            if task.body.status == "completed" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the handed-off job did not finish: {task:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let saved = daemon
            .arc_store()
            .unwrap()
            .session_history_blob(&parent)
            .unwrap()
            .unwrap();
        assert!(
            saved.contains("the waiting job got its child's result"),
            "{saved}"
        );
    }
    println!(
        "synthetic walk: spawned {id}; killed only its test process after the effect; recovered the same id; subagent_wait returned {result}; effect count: 1; handed-off job: {handoff}"
    );
    if let Some(server) = &mut server {
        server.shutdown();
        assert!(server.is_stopped());
    }
}

fn stopped_child(
    daemon: &Daemon,
    id: &str,
    history: Vec<Message>,
    max_steps: Option<u32>,
    max_tokens: Option<u64>,
    deadline: Option<u64>,
) {
    daemon.arc_store().unwrap().put_record(SUBAGENT_ARC_KIND, id, &json!({
                "id": id, "parent_session": "checkpoint-chat", "state": "running",
                "boot": "stopped-test-process", "owner_pid": std::process::id(),
                "checkpoint": {
                    "spec": {"task": "finish the saved task", "context_slice": [], "allowed_tools": [],
                        "max_steps": max_steps, "max_tokens": max_tokens, "timeout_ms": null, "sandbox_profile": "inherit"},
                    "config": {"bundle_id": "companion", "session_id": format!("checkpoint-chat/{id}"),
                        "lane": "outward", "model": "synthetic-1", "system": [], "max_tokens": 100,
                        "thinking": null, "effort": null, "trust": "friend", "depth": 1, "deadline_ms": deadline},
                    "history": history, "progress": {"steps": 1, "usage": {"input_tokens": 5, "output_tokens": 0,
                        "cache_read_tokens": 0, "cache_write_tokens": 0}},
                },
            })).unwrap();
}

fn saved_opening(id: &str) -> Message {
    Message {
        id: Some(format!("turn:{id}")),
        ..Message::user_text("finish the saved task")
    }
}

#[test]
fn a_saved_terminal_reply_is_returned_without_another_model_call() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let id = "sub-saved-reply";
    stopped_child(
        &daemon,
        id,
        vec![
            saved_opening(id),
            Message::assistant_text("already finished"),
        ],
        None,
        None,
        None,
    );
    let (_gate, model) = gated_model();
    let result = call(
        &daemon,
        &model,
        "checkpoint-chat",
        "subagent_wait",
        json!({"id":id,"timeout_ms":10_000}),
    );
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["summary"], "already finished");
    assert_eq!(
        record(&daemon, id)["checkpoint"]["history"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn recovery_keeps_the_original_step_token_and_time_budgets() {
    for (steps, tokens, deadline, status) in [
        (Some(1), None, None, "budget_exceeded"),
        (None, Some(5), None, "budget_exceeded"),
        (None, None, Some(0), "timed_out"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
        let id = "sub-saved-budget";
        stopped_child(
            &daemon,
            id,
            vec![saved_opening(id)],
            steps,
            tokens,
            deadline,
        );
        let (_gate, model) = gated_model();
        let result = call(
            &daemon,
            &model,
            "checkpoint-chat",
            "subagent_wait",
            json!({"id":id,"timeout_ms":10_000}),
        );
        assert_eq!(result["status"], status, "{result}");
        assert_eq!(result["usage"]["input_tokens"], 5);
        assert_eq!(record(&daemon, id)["checkpoint"]["progress"]["steps"], 1);
    }
}

#[test]
fn a_failed_checkpoint_stops_the_child_before_its_effect_runs() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let connection = rusqlite::Connection::open(daemon.arc_store().unwrap().path()).unwrap();
    connection.execute_batch(
                "CREATE TRIGGER fail_child_step BEFORE UPDATE OF body ON arc_records
                 WHEN NEW.kind = 'subagents' AND json_array_length(json_extract(NEW.body, '$.checkpoint.history')) > 1
                 BEGIN SELECT RAISE(ABORT, 'synthetic checkpoint failure'); END;"
            ).unwrap();
    let (_gate, model) = gated_model();
    let spawned = call_as(
        &daemon,
        &model,
        "checkpoint-chat",
        "subagent_spawn",
        json!({
            "task": format!("/tool append_file {}", json!({"path":root.join("effect.txt"),"content":"acted once"})),
            "allowed_tools": ["append_file"],
        }),
        Trust::Family,
    );
    let result = call(
        &daemon,
        &model,
        "checkpoint-chat",
        "subagent_wait",
        json!({"id":spawned["id"],"timeout_ms":10_000}),
    );
    assert_eq!(result["status"], "failed", "{result}");
    assert!(
        result["summary"]
            .as_str()
            .unwrap()
            .contains("synthetic checkpoint failure")
    );
    assert!(!root.join("effect.txt").exists());
}

#[test]
fn a_durable_result_survives_a_failed_final_state_write_without_replaying_its_effect() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let connection = rusqlite::Connection::open(daemon.arc_store().unwrap().path()).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_final_state BEFORE UPDATE OF body ON arc_records
         WHEN NEW.kind = 'subagents' AND json_extract(NEW.body, '$.state') = 'finished'
         BEGIN SELECT RAISE(ABORT, 'synthetic final state failure'); END;",
        )
        .unwrap();
    let model: Arc<dyn ModelExecutor> = Arc::new(ResumableModel {
        gate: None,
        job_root: None,
    });
    let spawned = call_as(
        &daemon,
        &model,
        "durable-chat",
        "subagent_spawn",
        json!({"task":format!("/tool append_file {}",json!({"path":root.join("effect.txt"),"content":"acted once"})),
            "allowed_tools":["append_file"]}),
        Trust::Family,
    );
    let id = spawned["id"].as_str().unwrap();
    let result = call(
        &daemon,
        &model,
        "durable-chat",
        "subagent_wait",
        json!({"id":id,"timeout_ms":10_000}),
    );
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(record(&daemon, id)["state"], "running");
    assert_eq!(record(&daemon, id)["result"], result);
    drop(daemon);
    let reopened = Daemon::open(&root).unwrap();
    assert_eq!(
        call(
            &reopened,
            &model,
            "durable-chat",
            "subagent_wait",
            json!({"id":id,"timeout_ms":10_000})
        ),
        result
    );
    assert_eq!(
        std::fs::read_to_string(root.join("effect.txt"))
            .unwrap()
            .trim(),
        "acted once"
    );
}

#[test]
fn invalid_recovery_contracts_report_failure_instead_of_running_or_waiting_forever() {
    for (field, value) in [
        ("model", json!("another-model")),
        ("lane", json!("not-a-lane")),
        ("depth", json!(0)),
        ("depth", json!(100)),
        ("session_id", json!("another-chat/sub-invalid")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
        let id = "sub-invalid";
        stopped_child(&daemon, id, vec![saved_opening(id)], None, None, None);
        let store = daemon.arc_store().unwrap();
        let mut saved = store.get_record(SUBAGENT_ARC_KIND, id).unwrap().unwrap();
        saved.body["checkpoint"]["config"][field] = value;
        store
            .cas_update(SUBAGENT_ARC_KIND, id, saved.generation, &saved.body)
            .unwrap();
        let (_gate, model) = gated_model();
        let result = call(
            &daemon,
            &model,
            "checkpoint-chat",
            "subagent_wait",
            json!({"id":id,"timeout_ms":10_000}),
        );
        assert_eq!(result["status"], "failed", "{field}: {result}");
        assert!(
            result["summary"]
                .as_str()
                .unwrap()
                .contains("could not resume")
        );
    }
}

#[test]
fn a_failed_opening_checkpoint_returns_no_handle_and_runs_no_child() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let connection = rusqlite::Connection::open(daemon.arc_store().unwrap().path()).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_child_opening BEFORE INSERT ON arc_records
         WHEN NEW.kind = 'subagents'
         BEGIN SELECT RAISE(ABORT, 'synthetic opening failure'); END;",
        )
        .unwrap();
    let (_gate, model) = gated_model();
    let result = call_as(
        &daemon,
        &model,
        "checkpoint-chat",
        "subagent_spawn",
        json!({
            "task": format!("/tool append_file {}", json!({"path":root.join("effect.txt"),"content":"acted once"})),
            "allowed_tools":["append_file"],
        }),
        Trust::Family,
    );
    assert!(
        result
            .as_str()
            .unwrap()
            .contains("checkpoint could not be saved"),
        "{result}"
    );
    assert!(
        daemon
            .arc_store()
            .unwrap()
            .list(SUBAGENT_ARC_KIND)
            .unwrap()
            .is_empty()
    );
    assert!(!root.join("effect.txt").exists());
}

struct ResumedHold(Arc<Gate>);

impl ModelExecutor for ResumedHold {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if request
            .messages
            .iter()
            .any(|m| m.text() == "finish the saved task")
        {
            self.0.hold(cancel)?;
        }
        GatedModel(Arc::default()).complete(request, cancel)
    }
}

#[test]
fn a_recovered_child_can_be_cancelled_by_its_original_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let id = "sub-cancel-recovered";
    stopped_child(&daemon, id, vec![saved_opening(id)], None, None, None);
    let gate = Arc::new(Gate::default());
    let model: Arc<dyn ModelExecutor> = Arc::new(ResumedHold(Arc::clone(&gate)));
    let result = call(
        &daemon,
        &model,
        "checkpoint-chat",
        "subagent_wait",
        json!({"id":id,"timeout_ms":1}),
    );
    assert_eq!(result["status"], "running", "{result}");
    gate.wait_until_holding(1);
    let cancelled = call(
        &daemon,
        &model,
        "checkpoint-chat",
        "subagent_cancel",
        json!({"id":id}),
    );
    assert_eq!(cancelled["cancelled"], true);
    let result = call(
        &daemon,
        &model,
        "checkpoint-chat",
        "subagent_wait",
        json!({"id":id,"timeout_ms":10_000}),
    );
    assert_eq!(result["status"], "cancelled", "{result}");
    assert!(gate.saw_cancel.load(Ordering::SeqCst));
    assert_eq!(record(&daemon, id)["result"], result);
}

struct ResumeWrite(PathBuf);

impl ModelExecutor for ResumeWrite {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if request
            .messages
            .iter()
            .any(|m| m.text() == "finish the saved task")
        {
            if request.messages.iter().any(Message::has_tool_use) {
                return Ok(reply("saved access still works".into()));
            }
            return Ok(Box::new(
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        "saved-write",
                        "append_file",
                        json!({"path":self.0,"content":"the original actor wrote"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
                .into_iter(),
            ));
        }
        GatedModel(Arc::default()).complete(request, cancel)
    }
}

#[test]
fn a_waiting_callers_trust_does_not_change_the_childs_original_access() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let id = "sub-original-access";
    stopped_child(&daemon, id, vec![saved_opening(id)], None, None, None);
    let store = daemon.arc_store().unwrap();
    let mut saved = store.get_record(SUBAGENT_ARC_KIND, id).unwrap().unwrap();
    saved.body["checkpoint"]["config"]["trust"] = json!("family");
    saved.body["checkpoint"]["spec"]["allowed_tools"] = json!(["append_file"]);
    store
        .cas_update(SUBAGENT_ARC_KIND, id, saved.generation, &saved.body)
        .unwrap();
    let path = root.join("original-access.txt");
    let model: Arc<dyn ModelExecutor> = Arc::new(ResumeWrite(path.clone()));
    let result = call(
        &daemon,
        &model,
        "checkpoint-chat",
        "subagent_wait",
        json!({"id":id,"timeout_ms":10_000}),
    );
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "the original actor wrote"
    );
    assert_eq!(result["evidence_refs"], json!(["saved-write"]));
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
            .contains("Spawn it again"),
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

#[test]
fn a_child_spawned_without_allowed_tools_gets_the_read_only_tools() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let (_gate, model) = gated_model();
    let mut read_only: Vec<String> = daemon
        .tool_descriptors()
        .unwrap()
        .into_iter()
        .filter(|d| d.effect == Effect::Read)
        .map(|d| d.name)
        .collect();
    // Each turn adds this one, for its own model.
    read_only.push("set_effort".into());
    read_only.sort();
    read_only.dedup();
    assert!(read_only.iter().any(|name| name == "sense_status"));
    assert!(!read_only.iter().any(|name| name == "desk_record_write"));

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
        json!({"task": "/tool sense_status {}", "allowed_tools": [""], "sandbox_profile": ""}),
    );
    assert_eq!(filled["tools"], json!(read_only), "{filled}");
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
