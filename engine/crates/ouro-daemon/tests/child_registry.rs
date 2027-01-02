//! A sub-agent outlives the turn that started it. A later turn of the same conversation checks
//! on, waits for or cancels it by id, `subagent_wait` hands back its result in one call the
//! moment it reports, and a child a stopped daemon left `running` reads `interrupted` after the
//! next daemon starts.
//!
//! Every turn here makes exactly one tool call through the real daemon tool stack, and the test
//! model replies with that tool's whole result, so each check reads what the tool returned.

use ouro_core::{
    CancelToken, ContentBlock, Effect, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, Role, StopReason, Trust, Usage,
};
use ouro_daemon::hands::tools::SUBAGENT_ARC_KIND;
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
fn a_helpers_default_reads_keep_only_viable_mcp_choices() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = super::mcp_contract_revalidation::family_mock(dir.path());
    let daemon = Daemon::open(synthetic_bundle(dir.path()))
        .unwrap()
        .with_extra_tools(Arc::new(mcp));
    let (_gate, model) = gated_model();
    for trust in [Trust::Own, Trust::Family] {
        let session = format!("chat:{}", trust.as_str());
        let mut turn = TurnRequest::new(
            &session,
            r#"/tool subagent_spawn {"task":"List your tools."}"#,
        );
        turn.trust = trust;
        let report = daemon.run_turn_arc(&turn, model.clone()).unwrap();
        let spawned: Value = serde_json::from_str(&report.text).unwrap();
        let id = spawned["id"].as_str().unwrap();
        let waited = call(&daemon, &model, &session, "subagent_wait", json!({"id":id}));
        let sent: Value = serde_json::from_str(waited["summary"].as_str().unwrap()).unwrap();
        assert_eq!(sent, spawned["tools"]);
        assert_eq!(sent, record(&daemon, id)["tools"]);
        let has = |name: &str| {
            sent.as_array()
                .unwrap()
                .contains(&json!(format!("mcp__mock__read_{name}")))
        };
        for name in [
            "both_private",
            "exclusive_private",
            "double_null",
            "required_id",
            "annotated_id",
            "explicit_id",
            "inherited_id",
            "shared_id",
            "described_id",
        ] {
            assert_eq!(has(name), trust == Trust::Family, "{name}: {sent}");
        }
        for name in [
            "optional",
            "null_ok",
            "by_id",
            "exclusive_id",
            "different_id",
            "literal_id",
            "one_null",
            "closed_id",
            "id_first",
            "id_last",
            "id_before_choice",
            "id_after_choice",
            "id_before_flat",
            "id_after_flat",
            "id_before_nested",
            "id_after_nested",
        ] {
            assert!(has(name), "{name}: {sent}");
        }
    }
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
        (Trust::Family, json!(["read_file"]), json!(["read_file"])),
        (Trust::Friend, json!(["peek_session"]), json!([])),
        (Trust::Friend, json!([]), json!([])),
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("chat-{i}");
        let input = json!({"task":"List your tools.", "allowed_tools":requested});
        let mut turn = TurnRequest::new(&session, &format!("/tool subagent_spawn {input}"));
        turn.trust = trust;
        let report = daemon.run_turn_arc(&turn, model.clone()).unwrap();
        let spawned: Value = serde_json::from_str(&report.text).unwrap();
        let id = spawned["id"].as_str().unwrap();
        let waited = call(&daemon, &model, &session, "subagent_wait", json!({"id":id}));
        assert_eq!(waited["status"], "completed", "{waited}");
        let sent: Value = serde_json::from_str(waited["summary"].as_str().unwrap()).unwrap();
        assert_eq!(sent, expected, "{trust:?}");
        assert_eq!(spawned["tools"], expected, "{trust:?}");
        assert_eq!(record(&daemon, id)["tools"], expected, "{trust:?}");
    }
}

#[test]
fn a_child_spawned_without_allowed_tools_gets_the_read_only_tools() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(synthetic_bundle(dir.path())).unwrap();
    let (_gate, model) = gated_model();
    let catalog = daemon.tool_descriptors().unwrap();
    assert!(catalog.iter().any(|d| d.name == "peek_session"));
    // The parent in `call` is a Friend, not the whole daemon.
    let mut read_only: Vec<String> = catalog
        .into_iter()
        .filter(|d| d.effect == Effect::Read)
        .filter(|d| d.needs.is_none_or(|minimum| minimum <= Trust::Friend))
        .map(|d| d.name)
        .collect();
    // Each turn adds this one, for its own model.
    read_only.push("set_effort".into());
    read_only.sort();
    read_only.dedup();
    assert!(read_only.iter().any(|name| name == "sense_status"));
    assert!(!read_only.iter().any(|name| name == "peek_session"));
    assert!(!read_only.iter().any(|name| name == "desk_search"));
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
    let defaults = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_spawn",
        json!({"task":"List your tools.", "allowed_tools":null}),
    );
    assert_eq!(defaults["tools"], json!(read_only));
    let listed = call(
        &daemon,
        &model,
        "chat-1",
        "subagent_wait",
        json!({"id":defaults["id"]}),
    );
    let catalog: Value = serde_json::from_str(listed["summary"].as_str().unwrap()).unwrap();
    assert_eq!(catalog, json!(read_only));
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
