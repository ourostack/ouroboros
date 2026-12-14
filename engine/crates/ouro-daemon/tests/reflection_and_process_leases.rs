//! Three things the daemon keeps true across compactions and processes:
//!
//! * A promise the agent makes after a compaction is new to reflection: reflecting opens its
//!   obligation once, and reflecting again opens nothing. With `reflection.auto` on, the daemon
//!   reflects on its own after a quiet spell and before a compaction summarizes turns.
//! * Opening a bundle another live daemon process uses leaves that daemon's running sub-agents
//!   running. Only a child whose process is gone reads `interrupted`, and it does once that
//!   process stops.
//! * `POST /v1/sessions/:id/compact` compacts inside the session's lock, with the lane's model,
//!   and says what it did.
//!
//! The sibling daemon is a real second process: this test binary, run again on its own helper.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{ArcStore, KIND_OBLIGATIONS};
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, Role, StopReason, Trust, Usage,
};
use ouro_daemon::tools::SUBAGENT_ARC_KIND;
use ouro_daemon::{
    ControlClient, ControlConfig, ControlServer, Daemon, SyntheticModel, TurnRequest,
};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Longer than any check here should take; a wait this long means the test is broken.
const PATIENCE: Duration = Duration::from_secs(60);

const AGENDA: &str = "I'll send the agenda by Friday.";
const ROOM: &str = "I'll book the room by Monday.";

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

/// Answers each turn by the cue its user message carries, so the test says exactly what the
/// agent promised and in which turn: `[agenda]` and `[room]` get a promise, anything else a
/// plain acknowledgement.
struct Script;

impl ModelExecutor for Script {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let said = request
            .messages
            .last()
            .filter(|m| m.role == Role::User)
            .map(Message::text)
            .unwrap_or_default();
        let text = if said.contains("[agenda]") {
            AGENDA
        } else if said.contains("[room]") {
            ROOM
        } else {
            "Noted."
        };
        Ok(reply(text.to_string()))
    }
}

/// `line` with a long paragraph after it, so a summary of the turn is shorter than the turn.
fn long(line: &str) -> String {
    let notes = "The planning notes cover travel, rooms, meals and the schedule for each day. ";
    format!("{line} {}", notes.repeat(12))
}

fn say(daemon: &Daemon, session: &str, text: &str) {
    let model: Arc<dyn ModelExecutor> = Arc::new(Script);
    let report = daemon
        .run_turn_arc(&TurnRequest::new(session, text), model)
        .unwrap();
    assert_eq!(report.status, "completed", "{report:?}");
}

/// The obligations stored for `content`, however many reflections read it.
fn obligations_for(store: &ArcStore, content: &str) -> usize {
    store
        .list(KIND_OBLIGATIONS)
        .unwrap()
        .iter()
        .filter(|record| record.body["content"] == content)
        .count()
}

#[test]
fn a_promise_made_after_a_compaction_opens_its_obligation_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(bundle(dir.path(), json!({}))).unwrap();
    let session = "chat-offsite";
    say(
        &daemon,
        session,
        &long("We are planning the team offsite for March."),
    );
    say(
        &daemon,
        session,
        &long("The venue holds forty people. [agenda]"),
    );
    say(&daemon, session, &long("Catering is sorted."));
    say(&daemon, session, &long("Travel is booked for everyone."));

    let first = daemon.reflect_session(session).unwrap();
    assert_eq!(first.promises.len(), 1, "{first:?}");
    assert_eq!(first.promises[0].quoted_snippet, AGENDA);
    assert_eq!(first.promises[0].turn_index, 3);
    assert_eq!(first.obligations_opened, vec![first.promises[0].id.clone()]);
    // Eight messages so far: turns 0 to 7.
    let high_water = 7;

    let compacted = daemon
        .compact_session(session, LaneName::Outward, Trust::Friend, None)
        .unwrap();
    assert_eq!(compacted["compacted"], true, "{compacted}");
    assert!(
        compacted["after_messages"].as_u64() < compacted["before_messages"].as_u64(),
        "{compacted}"
    );
    assert_eq!(compacted["mode"], "mechanical", "{compacted}");
    assert!(
        !compacted["why"].as_str().unwrap_or_default().is_empty(),
        "{compacted}"
    );

    // The history is shorter now, but the next turns are numbered past every turn before.
    say(&daemon, session, "One more thing for the offsite. [room]");
    let second = daemon.reflect_session(session).unwrap();
    let room = second
        .promises
        .iter()
        .find(|p| p.quoted_snippet == ROOM)
        .unwrap_or_else(|| panic!("the promise after the compaction was read: {second:?}"));
    assert!(room.turn_index > high_water, "{second:?}");
    assert_eq!(second.obligations_opened, vec![room.id.clone()]);
    assert!(
        second.promises.iter().all(|p| p.quoted_snippet != AGENDA),
        "the compaction summary holds no promise to read again: {second:?}"
    );

    let third = daemon.reflect_session(session).unwrap();
    assert!(third.obligations_opened.is_empty(), "{third:?}");
    assert!(third.episodes_saved.is_empty(), "{third:?}");

    let store = daemon.arc_store().unwrap();
    assert_eq!(obligations_for(&store, AGENDA), 1);
    assert_eq!(obligations_for(&store, ROOM), 1);
}

/// The `trigger` of every `session_reflected` event so far.
fn reflection_triggers(daemon: &Daemon) -> Vec<String> {
    daemon
        .telemetry()
        .iter()
        .filter(|e| e.component == "daemon" && e.name == "session_reflected")
        .map(|e| e.attrs["trigger"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[test]
fn with_auto_reflection_on_the_daemon_reflects_after_a_quiet_spell_and_before_a_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let auto = json!({"reflection": {"auto": true, "idleSeconds": 0}});
    let daemon = Daemon::open(bundle(dir.path(), auto)).unwrap();
    let session = "chat-auto";
    say(
        &daemon,
        session,
        &long("We are planning the team offsite for March."),
    );
    say(
        &daemon,
        session,
        &long("The venue holds forty people. [agenda]"),
    );
    say(&daemon, session, &long("Catering is sorted."));
    assert!(daemon.settle_reflections(PATIENCE));
    let store = daemon.arc_store().unwrap();
    assert_eq!(
        obligations_for(&store, AGENDA),
        1,
        "no one asked to reflect"
    );
    assert!(reflection_triggers(&daemon).contains(&"idle".to_string()));

    let compacted = daemon
        .compact_session(session, LaneName::Outward, Trust::Friend, None)
        .unwrap();
    assert_eq!(compacted["compacted"], true, "{compacted}");
    assert!(daemon.settle_reflections(PATIENCE));
    assert!(reflection_triggers(&daemon).contains(&"compaction".to_string()));

    say(&daemon, session, "One more thing for the offsite. [room]");
    assert!(daemon.settle_reflections(PATIENCE));
    assert_eq!(obligations_for(&store, AGENDA), 1);
    assert_eq!(obligations_for(&store, ROOM), 1);
    // Asked to reflect now, it finds the daemon already did.
    let asked = daemon.reflect_session(session).unwrap();
    assert!(asked.obligations_opened.is_empty(), "{asked:?}");
}

#[test]
fn auto_reflection_stays_off_unless_agent_json_turns_it_on() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::open(bundle(dir.path(), json!({}))).unwrap();
    say(
        &daemon,
        "chat-manual",
        "The venue holds forty people. [agenda]",
    );
    assert!(daemon.settle_reflections(Duration::ZERO));
    assert!(reflection_triggers(&daemon).is_empty());
    assert_eq!(obligations_for(&daemon.arc_store().unwrap(), AGENDA), 0);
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
            test_name,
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
    let start =
        ouro_sandbox::inspect_process(pid).map_or(0, |info| info.start_token & ((1 << 53) - 1));
    drop(process.stdin.take());
    process.wait().unwrap();
    (pid, start)
}

#[test]
fn a_sibling_daemons_live_child_stays_running_and_a_gone_owners_child_reads_interrupted() {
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
        "subagent_status",
        json!({"id": live}),
    );
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(record(&store, &live)["state"], "running");

    // A stops without its child reporting: now, and only now, the child reads interrupted.
    sibling.kill().unwrap();
    sibling.wait().unwrap();
    let status = call(
        &daemon,
        &model,
        SIBLING_SESSION,
        "subagent_status",
        json!({"id": live}),
    );
    assert_eq!(status["status"], "interrupted", "{status}");
    assert_eq!(record(&store, &live)["state"], "interrupted");
}

/// The synthetic model, counting the calls it answers.
struct Counted(AtomicUsize);

impl ModelExecutor for Counted {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        SyntheticModel.complete(request, cancel)
    }
}

#[test]
fn compact_through_the_control_api_waits_for_the_session_lock_and_says_what_it_did() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Arc::new(Daemon::open(bundle(dir.path(), json!({}))).unwrap());
    let session = "chat-long";
    for line in [
        "We are planning the team offsite for March.",
        "The venue holds forty people.",
        "Catering is sorted.",
    ] {
        say(&daemon, session, &long(line));
    }
    let lane_model = Arc::new(Counted(AtomicUsize::new(0)));
    let mut server = ControlServer::start(
        Arc::clone(&daemon),
        Arc::clone(&lane_model) as Arc<dyn ModelExecutor>,
        None,
        ControlConfig {
            write_descriptor: false,
            ..ControlConfig::default()
        },
    )
    .unwrap();
    let client = ControlClient::new(server.base_url(), server.bearer_token());

    let lock = daemon.session_lock(session);
    let held = lock.lock().unwrap();
    let (done, finished) = mpsc::channel();
    let caller = {
        let client = client.clone();
        std::thread::spawn(move || {
            let result = client.compact_session(session, LaneName::Outward, Trust::Friend);
            done.send(Instant::now()).unwrap();
            result
        })
    };
    // A turn holds the session: the compaction waits for it.
    assert!(
        finished.recv_timeout(Duration::from_millis(400)).is_err(),
        "compacted while the session was locked"
    );
    let released = Instant::now();
    drop(held);
    let returned = finished.recv_timeout(PATIENCE).unwrap();
    assert!(returned >= released);
    let data = caller.join().unwrap().unwrap();

    assert_eq!(data["session"], session);
    assert_eq!(data["compacted"], true, "{data}");
    assert_eq!(data["before_messages"], 6, "{data}");
    assert!(data["after_messages"].as_u64().unwrap() < 6, "{data}");
    assert!(
        data["after_tokens"].as_u64().unwrap() <= data["before_tokens"].as_u64().unwrap(),
        "{data}"
    );
    // The lane's own model wrote the summary.
    assert_eq!(data["mode"], "model", "{data}");
    assert_eq!(data["why"], Value::Null, "{data}");
    assert_eq!(data["lane"], "outward");
    assert_eq!(data["model"], "synthetic-1");
    assert!(lane_model.0.load(Ordering::SeqCst) > 0);
    assert!(
        !data["transcripts"].as_array().unwrap().is_empty(),
        "{data}"
    );

    // An unknown lane is refused before anything is touched.
    let (status, refused) = client
        .post_turn(
            &format!("/v1/sessions/{session}/compact"),
            &json!({"lane": "sideways"}),
        )
        .unwrap();
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["code"], "invalid_lane", "{refused}");
    server.shutdown();
}
