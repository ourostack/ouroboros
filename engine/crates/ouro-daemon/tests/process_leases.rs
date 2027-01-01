//! Opening a bundle another live daemon process uses leaves that daemon's running sub-agents
//! running. Only a child whose process is gone reads `interrupted`, and it does once that
//! process stops.
//!
//! The sibling daemon is a real second process: this test binary, run again on its own helper.

use ouro_arc::ArcStore;
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    Role, StopReason, Usage,
};
use ouro_daemon::hands::tools::SUBAGENT_ARC_KIND;
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Longer than any check here should take; a wait this long means the test is broken.
const PATIENCE: Duration = Duration::from_secs(60);

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A synthetic-model bundle; `extra` is merged into its `agent.json`.
fn bundle(dir: &Path, extra: Value) -> PathBuf {
    let root = dir.join("companion.ouro");
    write_file(&root, ".gitignore", "state/\n");
    let mut agent = json!({
        "name": "companion",
        "outward": {"provider": "synthetic", "model": "synthetic-1"},
        "inner": {"provider": "synthetic", "model": "synthetic-1"},
        "senses": {"cli": {"enabled": true}},
    });
    if let (Some(agent), Some(extra)) = (agent.as_object_mut(), extra.as_object()) {
        agent.extend(extra.clone());
    }
    write_file(&root, "agent.json", &agent.to_string());
    write_file(&root, "psyche/SOUL.md", "Helpful, truthful, reversible.");
    root
}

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

#[derive(Default)]
struct GateState {
    open: bool,
    holding: usize,
}

/// Holds every sub-agent whose task starts with `HOLD` at its model call until the gate opens.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

impl Gate {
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
/// child whose task starts with `HOLD` waits at the gate.
struct GatedModel(Arc<Gate>);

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

/// Runs one turn of `session` that calls `tool` once with `input`, and returns what the tool
/// returned.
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
    serde_json::from_str(&report.text).unwrap_or(Value::String(report.text))
}

fn record(store: &ArcStore, id: &str) -> Value {
    store
        .get_record(SUBAGENT_ARC_KIND, id)
        .unwrap()
        .unwrap_or_else(|| panic!("no record for {id}"))
        .body
}

const SIBLING_SESSION: &str = "chat-sibling";
/// What the sibling prints once its child is running: this, then the child's id.
const CHILD_LINE: &str = "sibling child: ";

fn helper(test_name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--ignored",
            "--exact",
            &format!("process_leases::{test_name}"),
            "--nocapture",
            "--test-threads=1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

/// Re-entered by the sibling-daemon test: a second daemon process on the bundle whose path
/// arrives on stdin. It starts a sub-agent that stays at its model call, prints the child's id,
/// and runs until its stdin closes or it is killed. Given no path, it ends at once.
#[test]
#[ignore = "child-process helper; run by the sibling-daemon test"]
fn sibling_daemon_process() {
    let mut stdin = std::io::stdin().lock();
    let mut line = String::new();
    stdin.read_line(&mut line).unwrap_or_default();
    if line.trim().is_empty() {
        return;
    }
    let daemon = Daemon::open(PathBuf::from(line.trim())).unwrap();
    let gate = Arc::new(Gate::default());
    let model: Arc<dyn ModelExecutor> = Arc::new(GatedModel(Arc::clone(&gate)));
    let spawned = call(
        &daemon,
        &model,
        SIBLING_SESSION,
        "subagent_spawn",
        json!({"task": "HOLD: tally the week"}),
    );
    let id = spawned["id"].as_str().unwrap().to_string();
    gate.wait_until_holding(1);
    println!("{CHILD_LINE}{id}");
    let mut rest = Vec::new();
    let _ = stdin.read_to_end(&mut rest);
}

/// Reads the sibling's stdout until it names its running child. The test harness's own
/// `test <name> ... ` may lead the same line.
fn sibling_child(sibling: &mut Child) -> String {
    let stdout = sibling.stdout.take().unwrap();
    for line in BufReader::new(stdout).lines() {
        let line = line.unwrap();
        if let Some((_, id)) = line.split_once(CHILD_LINE) {
            return id.trim().to_string();
        }
    }
    panic!("the sibling daemon ended before its child started");
}

/// A process that ran and is gone: its pid and the start token it had, as records keep it.
fn a_stopped_process() -> (u32, u64) {
    let mut process = helper("sibling_daemon_process").spawn().unwrap();
    let pid = process.id();
    let start = ouro_sandbox::inspect_process(pid)
        .unwrap()
        .map_or(0, |info| info.start_token & ((1 << 53) - 1));
    // Closing its input may not end it: on macOS another test's process can hold the pipe open.
    writeln!(process.stdin.take().unwrap()).unwrap();
    process.wait().unwrap();
    (pid, start)
}

#[test]
fn a_sibling_daemons_live_child_stays_running_and_a_gone_owners_child_goes_on_or_is_over() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({}));

    // Daemon A: another process, with a child working on this bundle.
    let mut sibling = helper("sibling_daemon_process").spawn().unwrap();
    writeln!(sibling.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
    let live = sibling_child(&mut sibling);

    // Records left by processes that are gone.
    let (gone_pid, gone_start) = a_stopped_process();
    {
        let store = ArcStore::open_bundle(&root).unwrap();
        let stale = |id: &str, owner: Value| {
            let mut body = json!({
                "id": id,
                "task": "summarize the week",
                "parent_session": SIBLING_SESSION,
                "state": "running",
                "boot": "a-stopped-process",
            });
            if let (Some(body), Some(owner)) = (body.as_object_mut(), owner.as_object()) {
                body.extend(owner.clone());
            }
            store.put_record(SUBAGENT_ARC_KIND, id, &body).unwrap();
        };
        stale(
            "sub-owner-gone",
            json!({"owner_pid": gone_pid, "owner_start": gone_start}),
        );
        // This process has the pid now, so the one that ran this child stopped.
        stale(
            "sub-pid-reused",
            json!({"owner_pid": std::process::id(), "owner_start": 1}),
        );
    }

    // Daemon B, as the CLI opens it next to a live daemon: reconciles on first use.
    let daemon = Daemon::open(&root).unwrap();
    let store = daemon.arc_store().unwrap();
    assert_eq!(record(&store, &live)["state"], "running", "A still runs it");
    assert_eq!(record(&store, &live)["owner_pid"], sibling.id());
    for gone in ["sub-owner-gone", "sub-pid-reused"] {
        let body = record(&store, gone);
        assert_eq!(body["state"], "interrupted", "{gone}: {body}");
        assert_eq!(body["result"]["status"], "interrupted", "{gone}: {body}");
    }

    // B's own lookups say the same while A lives.
    let model: Arc<dyn ModelExecutor> = Arc::new(GatedModel(Arc::new(Gate::default())));
    let status = call(
        &daemon,
        &model,
        SIBLING_SESSION,
        "subagent_wait",
        json!({"id": live, "timeout_ms": 1}),
    );
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(record(&store, &live)["state"], "running");
    assert!(status["note"].as_str().unwrap().contains("still running"));

    // A stops without its child reporting: now, and only now, it waits for a daemon to go on with it.
    sibling.kill().unwrap();
    sibling.wait().unwrap();
    let status = call(
        &daemon,
        &model,
        SIBLING_SESSION,
        "subagent_wait",
        json!({"id": live, "timeout_ms": 1}),
    );
    assert_eq!(status["status"], "running", "{status}");
    let note = status["note"].as_str().unwrap();
    assert!(note.contains("has stopped, and it goes on"), "{note}");

    // B serves nobody. One that does takes it up.
    let gate = Arc::new(Gate::default());
    let model: Arc<dyn ModelExecutor> = Arc::new(GatedModel(Arc::clone(&gate)));
    let daemon = Arc::new(daemon);
    let config = ouro_daemon::ControlConfig::default();
    let _server = ouro_daemon::ControlServer::start(daemon, model, None, config).unwrap();
    gate.wait_until_holding(1);
    assert_eq!(record(&store, &live)["owner_pid"], std::process::id());
}
