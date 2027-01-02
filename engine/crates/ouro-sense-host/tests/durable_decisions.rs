//! Durable decisions: a pending approval outlives a restart, and a turn that answered one is
//! replayed from the decision its first attempt recorded. After a provider outage the approved
//! step has run exactly once and the person gets the real answer, never "I did nothing". Every
//! test runs on a manual clock and polls replays by hand.

use crate::common::*;
use ouro_arc::{ArcStore, InboundEvent, SideEffectAttempt, TurnStatus};
use ouro_core::exec::{
    CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, SeqRng, StopReason, ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust,
};
use ouro_core::hooks::Hooks;
use ouro_core::message::{ContentBlock as Block, Effect, Message, ToolDescriptor};
use ouro_core::policy::{
    ApprovalAnswer, ApprovalCheckpoint, ApprovalDisposition, ApprovalError, ApprovalStage,
    ApprovalStore, PolicyEngine,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{MemorySink, NullSink, TelemetryEvent};
use ouro_core::turn::{
    HistoryCommitError, HistoryOwnershipFence, TurnConfig, TurnDeps, TurnError, TurnObserver,
    TurnOutcome, resume_turn_durable, resume_turn_observed, run_turn_observed,
};
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Copies, Host, HostParts, Said, Say, ask_send_key};
use ouro_sense_host::identity::GroupChat;
use ouro_sense_host::runner::{
    ApprovalDecision, ApprovalPrompt, ReplyTo, ResumeReply, TurnReply, TurnRequest, TurnRunner,
};
use ouro_sense_host::steer::QUEUE_MODE;
use ouro_sense_sdk::*;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const START_MS: u64 = 1_000_000;
const OUTAGE_NOTICE: &str = "My answer couldn't reach my model (model unreachable), so I haven't answered yet; I'll retry when it's back.";

// ---- a host that restarts on its own database ----------------------------------------------

/// A host on the bundle in `dir`, as a daemon starts one: a fresh store handle on the same
/// database, a manual clock, and replays only when the test polls.
fn host_on(dir: &Path, clock: &Arc<ManualClock>, runner: Arc<dyn TurnRunner>) -> Rig {
    host_numbering(true, dir, clock, runner)
}

/// [`host_on`], whose requests are numbered `in_order` or, as in use, at random.
fn host_numbering(
    in_order: bool,
    dir: &Path,
    clock: &Arc<ManualClock>,
    runner: Arc<dyn TurnRunner>,
) -> Rig {
    std::fs::create_dir_all(dir.join("staging")).unwrap();
    let store = ArcStore::open_bundle(dir).unwrap();
    let mut cfg = config(dir);
    cfg.numbers_in_order = in_order;
    cfg.outage_replay.tick = None;
    let sink = Arc::new(MemorySink::default());
    let probe = Arc::new(Probe::new());
    let host = Host::new(HostParts {
        config: cfg,
        store: store.clone(),
        friends: Arc::new(StaticFriends(vec![
            owner_friend("alice", Trust::Family, "chat-dm", "alice-ext"),
            friend("erin", Trust::Family, "chat-dm", "erin-ext"),
        ])),
        runner: probed(runner, &probe),
        clock: clock.clone(),
        telemetry: sink.clone(),
    });
    watch(&sink, probe);
    Rig {
        // The bundle outlives every host on it, so the test owns its folder, not the rig.
        dir: tempfile::tempdir().unwrap(),
        host,
        store,
        sink,
    }
}

fn imessage_host_on(dir: &Path, clock: &Arc<ManualClock>, runner: Arc<dyn TurnRunner>) -> Rig {
    std::fs::create_dir_all(dir.join("staging")).unwrap();
    let store = ArcStore::open_bundle(dir).unwrap();
    let mut cfg = config(dir);
    cfg.outage_replay.tick = None;
    cfg.senses.push(SenseBinding::new(
        "imessage",
        "tok-imessage",
        vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Family,
        }],
        false,
    ));
    let sink = Arc::new(MemorySink::default());
    let probe = Arc::new(Probe::new());
    let host = Host::new(HostParts {
        config: cfg,
        store: store.clone(),
        friends: Arc::new(StaticFriends(vec![owner_friend(
            "alice",
            Trust::Family,
            "imessage",
            "alice-ext",
        )])),
        runner: probed(runner, &probe),
        clock: clock.clone(),
        telemetry: sink.clone(),
    });
    watch(&sink, probe);
    Rig {
        dir: tempfile::tempdir().unwrap(),
        host,
        store,
        sink,
    }
}

fn imessage_dm(key: &str, text: &str) -> InboundParams {
    inbound("imessage", "c1", "alice-ext", key, text)
}

fn connected_imessage(rig: &Rig) -> (SenseClient, Arc<Recorder>) {
    let (client, rec) = connect(&rig.host, "imessage", "tok-imessage", text_caps());
    assert!(client.wait_connected(T));
    watch_sense(rig, &rec);
    (client, rec)
}

fn connected_with(rig: &Rig, caps: Capabilities) -> (SenseClient, Arc<Recorder>) {
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    watch_sense(rig, &rec);
    (client, rec)
}

fn connected(rig: &Rig) -> (SenseClient, Arc<Recorder>) {
    connected_with(rig, text_caps())
}

/// Stops the host and its sense, as a crash or a restart does.
fn stop(rig: Rig, client: SenseClient) {
    client.shutdown();
    rig.host.shutdown();
}

// ---- why a wait for idle timed out -----------------------------------------------------------

const PROBE_LABELS: [&str; 4] = [
    "runner.run entered",
    "runner.run returned",
    "runner.resume entered",
    "runner.resume returned",
];

/// Fixed-label checkpoints on a rig's runner: how often each was reached and when it was last
/// reached, in milliseconds since the rig started. Atomics only, so a report never waits on the
/// host, and no request or reply content is kept.
struct Probe {
    start: Instant,
    counts: [AtomicUsize; 4],
    last_us: [AtomicU64; 4],
}

impl Probe {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            counts: Default::default(),
            last_us: Default::default(),
        }
    }

    fn mark(&self, label: usize) {
        let us = u64::try_from(self.start.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.last_us[label].store(us, Ordering::SeqCst);
        self.counts[label].fetch_add(1, Ordering::SeqCst);
    }
}

/// Passes every call to the rig's own runner unchanged, marking the probe around it.
struct ProbedRunner {
    inner: Arc<dyn TurnRunner>,
    probe: Arc<Probe>,
}

impl TurnRunner for ProbedRunner {
    fn refusal_settled(&self, session: &str) {
        self.inner.refusal_settled(session);
    }

    #[cfg(windows)]
    fn wait_for_foreground(&self, session: &str) -> bool {
        self.inner.wait_for_foreground(session)
    }

    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        self.probe.mark(0);
        let reply = self.inner.run(req, on_delta);
        self.probe.mark(1);
        reply
    }

    fn resume(&self, session_id: &str, d: &ApprovalDecision, cancel: &CancelToken) -> TurnReply {
        self.probe.mark(2);
        let reply = self.inner.resume(session_id, d, cancel);
        self.probe.mark(3);
        reply
    }

    fn resume_with_disposition(
        &self,
        session_id: &str,
        d: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> ResumeReply {
        self.probe.mark(2);
        let reply = self.inner.resume_with_disposition(session_id, d, cancel);
        self.probe.mark(3);
        reply
    }

    fn arrived(
        &self,
        to: &ReplyTo,
        group: Option<&GroupChat>,
        said: &Said,
        read: Option<&[String]>,
    ) {
        self.inner.arrived(to, group, said, read);
    }
}

fn probed(runner: Arc<dyn TurnRunner>, probe: &Arc<Probe>) -> Arc<dyn TurnRunner> {
    Arc::new(ProbedRunner {
        inner: runner,
        probe: Arc::clone(probe),
    })
}

/// A probed rig, found by its telemetry sink, with the senses connected to it.
struct Watched {
    sink: Arc<MemorySink>,
    probe: Arc<Probe>,
    senses: Vec<Arc<Recorder>>,
}

thread_local! {
    // Only the test's own thread registers and reports, so this needs no lock.
    static WATCHED: RefCell<Vec<Watched>> = const { RefCell::new(Vec::new()) };
}

fn watch(sink: &Arc<MemorySink>, probe: Arc<Probe>) {
    WATCHED.with(|w| {
        w.borrow_mut().push(Watched {
            sink: Arc::clone(sink),
            probe,
            senses: Vec::new(),
        });
    });
}

fn watch_sense(rig: &Rig, rec: &Arc<Recorder>) {
    WATCHED.with(|w| {
        if let Some(w) = w
            .borrow_mut()
            .iter_mut()
            .find(|w| Arc::ptr_eq(&w.sink, &rig.sink))
        {
            w.senses.push(Arc::clone(rec));
        }
    });
}

/// Where a rig's work stood when a wait for idle gave up: what the wait was waiting on, how far
/// its runner got, and how many messages reached each sense. Built only when that wait fails;
/// it never blocks on a lock the host may hold and reads no store.
fn idle_report(rig: &Rig) -> String {
    use std::fmt::Write as _;
    let (queued, recovering) = rig.host.idle_counts();
    let mut out = format!("idle counts: queued={queued} recovering={recovering}");
    WATCHED.with(|w| {
        let w = w.borrow();
        let Some(w) = w.iter().find(|w| Arc::ptr_eq(&w.sink, &rig.sink)) else {
            out.push_str("; this rig has no probe");
            return;
        };
        let _ = write!(out, "; at {}ms", w.probe.start.elapsed().as_millis());
        for (i, label) in PROBE_LABELS.iter().enumerate() {
            let n = w.probe.counts[i].load(Ordering::SeqCst);
            if n == 0 {
                let _ = write!(out, "; {label}: never");
            } else {
                let last = w.probe.last_us[i].load(Ordering::SeqCst) / 1000;
                let _ = write!(out, "; {label}: {n}x, last at {last}ms");
            }
        }
        for (i, rec) in w.senses.iter().enumerate() {
            match rec.outbound.try_lock() {
                Ok(sent) => {
                    let _ = write!(out, "; sense {i} received {} outbound", sent.len());
                }
                Err(_) => {
                    let _ = write!(out, "; sense {i} outbound count unavailable (busy)");
                }
            }
        }
    });
    out
}

/// A turn held inside its runner keeps the host busy, and the report says where it is: queued,
/// inside the runner, nothing sent yet, and no message text. Once released, the same rig goes
/// idle and its report shows the turn finished.
#[test]
fn a_wait_that_times_out_reports_where_the_turn_got_to() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let entered_tx = Mutex::new(entered_tx);
    let released = Mutex::new(released);
    let runner = FnRunner::new(move |_, _| {
        let _ = entered_tx.lock().unwrap().send(());
        let _ = released.lock().unwrap().recv_timeout(T);
        TurnReply::Text("done".into())
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

    client.send_inbound(&dm("m1", "private words")).unwrap();
    entered.recv_timeout(T).unwrap();
    assert!(!rig.host.wait_idle(Duration::from_millis(50)));
    let held = idle_report(&rig);
    assert!(
        held.starts_with("idle counts: queued=1 recovering=0"),
        "{held}"
    );
    assert!(
        held.contains("; runner.run entered: 1x, last at "),
        "{held}"
    );
    assert!(held.contains("; runner.run returned: never"), "{held}");
    assert!(held.contains("; sense 0 received "), "{held}");
    assert!(!held.contains("private words"), "{held}");

    release.send(()).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts(), vec!["done".to_string()]);
    let done = idle_report(&rig);
    assert!(
        done.starts_with("idle counts: queued=0 recovering=0"),
        "{done}"
    );
    assert!(
        done.contains("; runner.run returned: 1x, last at "),
        "{done}"
    );
    let sent = rec.outbound.lock().unwrap().len();
    assert!(
        done.contains(&format!("; sense 0 received {sent} outbound")),
        "{done}"
    );
    stop(rig, client);
}

fn dm(key: &str, text: &str) -> InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

/// The turn key of the message `key` sent with [`dm`].
fn turn_key(key: &str) -> String {
    format!("chat:chat-dm:{key}")
}

fn turn(rig: &Rig, key: &str) -> (TurnStatus, u32) {
    let t = rig.store.turn_attempt(&turn_key(key)).unwrap().unwrap();
    (t.status, t.attempts)
}

fn imessage_turn(rig: &Rig, key: &str) -> (TurnStatus, u32) {
    let t = rig
        .store
        .turn_attempt(&format!("imessage:imessage:{key}"))
        .unwrap()
        .unwrap();
    (t.status, t.attempts)
}

/// The idempotency keys of everything sent, in order.
fn keys(rec: &Recorder) -> Vec<String> {
    rec.outbound
        .lock()
        .unwrap()
        .iter()
        .map(|o| o.idempotency_key.clone())
        .collect()
}

fn host_events(rig: &Rig, name: &str) -> Vec<TelemetryEvent> {
    rig.sink
        .events()
        .into_iter()
        .filter(|e| e.component == "sense_host" && e.name == name)
        .collect()
}

fn attr<'a>(e: &'a TelemetryEvent, name: &str) -> &'a Value {
    e.attrs.get(name).unwrap_or(&Value::Null)
}

/// No message the person got says the host dropped their answer or gave up on the turn.
fn assert_nothing_dropped(rec: &Recorder) {
    for text in rec.texts() {
        for dropped in ["did nothing", "isn't current", "couldn't finish"] {
            assert!(!text.contains(dropped), "{text}");
        }
    }
}

// ---- the daemon's turn loop, with a model that goes down -----------------------------------

/// A model the test takes down and brings back. Asked to ship, it calls `deploy`. Handed the
/// deploy's result, or told the deploy was approved and ran, it answers with that result.
/// Anything else it asks about, as a model does with a bare "1" and nothing to say what it
/// answers.
#[derive(Default)]
struct ShipModel {
    down: AtomicBool,
    /// The text of the newest message in each request that reached it.
    asked: Mutex<Vec<String>>,
}

impl ShipModel {
    fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }
}

impl ModelExecutor for ShipModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(ModelError::Unavailable("provider unreachable".into()));
        }
        // Empty when the newest message holds only the deploy's result.
        let newest = request
            .messages
            .last()
            .map(Message::text)
            .unwrap_or_default();
        self.asked.lock().unwrap().push(newest.clone());
        if newest.starts_with("ship") {
            let call = Block::tool_use("call-ship", "deploy", json!({"release": "v7"}));
            return Ok(Box::new(
                vec![
                    Ok(ModelEvent::Block(call)),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
                .into_iter(),
            ));
        }
        let result = request
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .find_map(|b| match b {
                Block::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            });
        let reply = match result {
            Some(result) if newest.is_empty() || newest.starts_with("[approved earlier") => {
                format!("Shipped: {result}")
            }
            _ => format!("What should I do with \"{newest}\"?"),
        };
        Ok(Box::new(
            vec![
                Ok(ModelEvent::TextDelta(reply)),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
            .into_iter(),
        ))
    }
}

/// A deploy that needs approval, counting the times it really ran.
#[derive(Default)]
struct DeployTool {
    runs: AtomicUsize,
}

impl ToolExecutor for DeployTool {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("deploy", "Deploy a release", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if !ctx.approved {
            return ToolOutcome::error("refused: not approved");
        }
        let run = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        let release = call.input["release"].as_str().unwrap_or("unknown");
        ToolOutcome::ok(format!("deployed {release}, run {run}"))
    }
}

/// The `ouro_core` turn loop with the daemon's approval boundary: checkpoints single-use in the
/// host's own store, each session's history saved after every completed step, and a failed
/// model call leaving the history as last saved.
struct CoreRunner {
    store: ArcStore,
    model: ShipModel,
    tool: DeployTool,
    clock: Arc<ManualClock>,
    rng: SeqRng,
    histories: Mutex<HashMap<String, Vec<Message>>>,
    resumes: AtomicUsize,
    #[cfg(windows)]
    held_session: Mutex<Option<String>>,
}

impl CoreRunner {
    fn new(store: ArcStore, clock: Arc<ManualClock>) -> Arc<Self> {
        Arc::new(Self {
            store,
            model: ShipModel::default(),
            tool: DeployTool::default(),
            clock,
            rng: SeqRng::default(),
            histories: Mutex::new(HashMap::new()),
            resumes: AtomicUsize::new(0),
            #[cfg(windows)]
            held_session: Mutex::default(),
        })
    }

    fn tool_runs(&self) -> usize {
        self.tool.runs.load(Ordering::SeqCst)
    }

    fn resumes(&self) -> usize {
        self.resumes.load(Ordering::SeqCst)
    }

    fn save(&self, session: &str, history: &[Message]) {
        self.histories
            .lock()
            .unwrap()
            .insert(session.to_string(), history.to_vec());
    }

    fn drive(
        &self,
        session: &str,
        trust: Trust,
        cancel: &CancelToken,
        step: impl FnOnce(
            &TurnDeps,
            &TurnConfig,
            &mut Vec<Message>,
            TurnObserver<'_>,
        ) -> Result<TurnOutcome, TurnError>,
    ) -> TurnReply {
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let redactor = SecretRedactor::new();
        let deps = TurnDeps {
            model: &self.model,
            tools: &self.tool,
            hooks: &hooks,
            policy: &policy,
            approvals: &self.store,
            telemetry: &NullSink,
            redactor: &redactor,
            clock: self.clock.as_ref(),
            rng: &self.rng,
            cancel,
        };
        let mut cfg = TurnConfig::new("testagent", session, "outward", "test-model");
        cfg.trust = trust;
        let mut history = self
            .histories
            .lock()
            .unwrap()
            .get(session)
            .cloned()
            .unwrap_or_default();
        let mut checkpoint = |h: &[Message]| self.save(session, h);
        let observer = TurnObserver {
            on_step_complete: Some(&mut checkpoint),
            ..TurnObserver::default()
        };
        match step(&deps, &cfg, &mut history, observer) {
            Ok(outcome) => {
                self.save(session, &history);
                match outcome {
                    TurnOutcome::Completed { text, .. } => TurnReply::Text(text),
                    TurnOutcome::AwaitingApproval(cp) => TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: cp.id,
                        digest: cp.digest,
                        summary: format!("Run `{}`", cp.tool_call.name),
                        min_trust: cp.min_approver_trust,
                        expires_at_ms: cp.expires_at_ms,
                    }),
                    other => TurnReply::Failed {
                        retryable: false,
                        outage: false,
                        detail: format!("{other:?}"),
                    },
                }
            }
            Err(TurnError::Model(e)) => TurnReply::Failed {
                retryable: e.is_outage(),
                outage: e.is_outage(),
                detail: e.to_string(),
            },
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        }
    }
}

impl TurnRunner for CoreRunner {
    #[cfg(windows)]
    fn wait_for_foreground(&self, session: &str) -> bool {
        self.held_session.lock().unwrap().as_deref() != Some(session)
    }

    fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        let user = Message::user_text(req.text.clone());
        self.drive(
            &req.session_id,
            req.sender.effective,
            &req.cancel,
            |d, c, h, o| run_turn_observed(d, c, h, user, o),
        )
    }

    fn resume(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> TurnReply {
        self.resume_with_disposition(session_id, decision, cancel)
            .reply
    }

    fn resume_with_disposition(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> ResumeReply {
        self.resumes.fetch_add(1, Ordering::SeqCst);
        let answer = ApprovalAnswer {
            checkpoint_id: decision.checkpoint_id.clone(),
            digest: decision.digest.clone(),
            approved: decision.approved,
            actor_trust: decision.actor_trust,
        };
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let redactor = SecretRedactor::new();
        let deps = TurnDeps {
            model: &self.model,
            tools: &self.tool,
            hooks: &hooks,
            policy: &policy,
            approvals: &self.store,
            telemetry: &NullSink,
            redactor: &redactor,
            clock: self.clock.as_ref(),
            rng: &self.rng,
            cancel,
        };
        let mut cfg = TurnConfig::new("testagent", session_id, "outward", "test-model");
        cfg.trust = decision.actor_trust;
        let mut history = self
            .histories
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .unwrap_or_default();
        let mut commit = |h: &[Message],
                          _fence: Option<&HistoryOwnershipFence>|
         -> Result<(), HistoryCommitError> {
            self.save(session_id, h);
            Ok(())
        };
        let report = resume_turn_durable(
            &deps,
            &cfg,
            &mut history,
            &answer,
            TurnObserver::default(),
            Some(&mut commit),
        );
        let checkpoint_unknown = matches!(
            report.result,
            Err(TurnError::Approval(ApprovalError::Unknown(_)))
        );
        let checkpoint_already_claimed = matches!(
            report.result,
            Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
        );
        let reply = match report.result {
            Ok(outcome) => {
                self.save(session_id, &history);
                match outcome {
                    TurnOutcome::Completed { text, .. } => TurnReply::Text(text),
                    TurnOutcome::AwaitingApproval(cp) => TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: cp.id,
                        digest: cp.digest,
                        summary: format!("Run `{}`", cp.tool_call.name),
                        min_trust: cp.min_approver_trust,
                        expires_at_ms: cp.expires_at_ms,
                    }),
                    other => TurnReply::Failed {
                        retryable: false,
                        outage: false,
                        detail: format!("{other:?}"),
                    },
                }
            }
            Err(TurnError::Model(e)) => TurnReply::Failed {
                retryable: e.is_outage(),
                outage: e.is_outage(),
                detail: e.to_string(),
            },
            Err(TurnError::HistoryPersist(detail)) => TurnReply::Failed {
                retryable: true,
                outage: false,
                detail,
            },
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        };
        ResumeReply {
            reply,
            disposition: report.disposition,
            checkpoint_retired: report.checkpoint_retired,
            checkpoint_unknown,
            checkpoint_already_claimed,
        }
    }
}

/// How the person approves the deploy.
enum Approve {
    /// Presses the card's Approve button.
    Button,
    /// Types `1`.
    Typed,
}

/// The deploy is approved as the model goes down, so it runs and the reply after it fails;
/// the provider is back when the replay's wait is over.
fn approve_through_an_outage(how: Approve) {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let runner = CoreRunner::new(store, clock.clone());
    let rig = host_on(dir.path(), &clock, runner.clone());
    let caps = Capabilities {
        composed_ui: true,
        ..Capabilities::default()
    };
    let (client, rec) = connected_with(&rig, caps);
    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    let card = rec.outbound.lock().unwrap()[0].composed_ui.clone().unwrap();
    // Byte for byte what the approval is bound to.
    let bound = rig.store.list_approvals(None).unwrap();
    let bound = bound[0].tool_call.input.to_string();
    assert_eq!(bound, r#"{"release":"v7"}"#);
    assert_eq!(card.body, format!("Run `deploy`\n\n```\n{bound}\n```"));
    assert_eq!(runner.tool_runs(), 0);

    runner.model.set_down(true);
    let answer = match how {
        Approve::Button => {
            let mut press = dm("m2", "");
            press.content_blocks = vec![ContentBlock::ApprovalAnswer {
                request_id: card.actions[0].id.clone(),
                digest: card.actions[0].approval_digest.clone().unwrap(),
                decision: Decision::Granted,
            }];
            press
        }
        Approve::Typed => dm("m2", "1"),
    };
    client.send_inbound(&answer).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(runner.tool_runs(), 1);
    assert_eq!(turn(&rig, "m2"), (TurnStatus::Pending, 1));
    assert_eq!(rec.texts()[1], OUTAGE_NOTICE);

    runner.model.set_down(false);
    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

    assert_eq!(
        runner.tool_runs(),
        1,
        "the approved deploy ran exactly once"
    );
    assert_eq!(rec.texts().len(), 3, "{:?}", rec.texts());
    assert_eq!(
        rec.texts()[2],
        "Shipped: deployed v7, run 1",
        "the real resumed answer"
    );
    assert_nothing_dropped(&rec);
    assert_eq!(
        runner.resumes(),
        1,
        "a spent approval is never resumed again"
    );
    assert_eq!(
        keys(&rec),
        vec![
            format!("out:{}:1", turn_key("m1")),
            format!("notice:{}:1:1", turn_key("m2")),
            format!("out:{}:1", turn_key("m2")),
        ]
    );
    assert_eq!(turn(&rig, "m2"), (TurnStatus::Completed, 2));
    // The model was told what had been decided, after the deploy's result in its history.
    let asked = runner.model.asked.lock().unwrap().clone();
    assert!(
        asked
            .last()
            .unwrap()
            .starts_with("[approved earlier: Run `deploy`. It ran, as above,"),
        "{asked:?}"
    );
    let replayed = host_events(&rig, "decision_replayed");
    assert_eq!(replayed.len(), 1);
    assert_eq!(attr(&replayed[0], "kind"), "approval");
    assert_eq!(attr(&replayed[0], "how"), "carry_on");
    stop(rig, client);
}

#[test]
fn an_approved_step_runs_once_and_its_real_answer_arrives_after_an_outage() {
    approve_through_an_outage(Approve::Button);
}

#[test]
fn a_typed_approval_cut_off_by_an_outage_runs_once_and_answers() {
    approve_through_an_outage(Approve::Typed);
}

#[cfg(windows)]
#[test]
fn windows_reconnect_waits_for_the_approved_thread_before_spending_the_last_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let runner = CoreRunner::new(store.clone(), clock.clone());
    let first = host_on(dir.path(), &clock, runner.clone());
    let (client, _) = connected(&first);
    let mut request = dm("m1", "ship v7");
    request.thread_id = Some("release".into());
    client.send_inbound(&request).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    runner.model.set_down(true);
    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(runner.tool_runs(), 1);
    assert_eq!(turn(&first, "m2"), (TurnStatus::Pending, 1));
    stop(first, client);

    // Attempt two was cut off during a foreground command in the approved thread.
    runner.model.set_down(false);
    store.begin_turn(&turn_key("m2"), 3, START_MS).unwrap();
    *runner.held_session.lock().unwrap() = Some("chat-dm:c1#release".into());
    let next = host_on(dir.path(), &clock, runner.clone());
    let (client, rec) = connected(&next);
    assert!(next.host.wait_idle(T), "{}", idle_report(&next));
    assert_eq!(turn(&next, "m2").1, 2);
    assert!(rec.texts().is_empty());
    client.shutdown();
    wait_for("the sense to go", || !next.host.is_connected("chat"));

    *runner.held_session.lock().unwrap() = None;
    let (client, rec) = connected(&next);
    assert!(next.host.wait_idle(T), "{}", idle_report(&next));
    assert_eq!(turn(&next, "m2"), (TurnStatus::Completed, 3));
    assert_eq!(rec.texts(), ["Shipped: deployed v7, run 1"]);
    assert_eq!(runner.tool_runs(), 1);
    assert_eq!(runner.resumes(), 1);
    stop(next, client);
}

// ---- a model that answers with what it was told --------------------------------------------

/// A model the test takes down and brings back, keeping the text of every turn that reached it.
#[derive(Default)]
struct Provider {
    down: AtomicBool,
    heard: Mutex<Vec<String>>,
}

impl Provider {
    fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    fn heard(&self) -> Vec<String> {
        self.heard.lock().unwrap().clone()
    }

    fn runner(self: &Arc<Self>) -> Arc<FnRunner> {
        let provider = Arc::clone(self);
        FnRunner::new(move |req, _| {
            provider.heard.lock().unwrap().push(req.text.clone());
            if provider.down.load(Ordering::SeqCst) {
                return TurnReply::Failed {
                    retryable: true,
                    outage: true,
                    detail: "provider unreachable".into(),
                };
            }
            TurnReply::Text(format!("answer: {}", req.text))
        })
    }
}

#[test]
fn a_pick_recorded_on_a_choice_card_before_they_were_removed_replays_as_plain_words() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(Provider::default());
    let rig = host_on(dir.path(), &clock, provider.runner());
    let (client, rec) = connected(&rig);

    // A heart, sent while the model is down, whose first attempt an older host read as a pick.
    provider.set_down(true);
    client.send_inbound(&dm("m1", "<3")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    rig.store
        .save_side_effect_payload(
            &format!("decisions:turn:{}", turn_key("m1")),
            &json!({"kind": "choice", "note": "[picked on your choice card NAME: 3 Glowworm]"}),
        )
        .unwrap();

    provider.set_down(false);
    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(provider.heard(), vec!["<3", "<3"]);
    assert_eq!(rec.texts(), vec![OUTAGE_NOTICE, "answer: <3"]);
    assert_eq!(turn(&rig, "m1"), (TurnStatus::Completed, 2));
    stop(rig, client);
}

// ---- approvals across restarts, crashes and denials ----------------------------------------

/// A runner whose turns ask to run `deploy`, and whose resumes say what was decided.
fn approval_runner() -> Arc<FnRunner> {
    let mut r = FnRunner::new(|_, _| TurnReply::NeedsApproval(deploy_prompt()));
    Arc::get_mut(&mut r).unwrap().resume =
        Box::new(|d: &ApprovalDecision| TurnReply::Text(format!("approved={}", d.approved)));
    r
}

fn deploy_prompt() -> ApprovalPrompt {
    ApprovalPrompt {
        checkpoint_id: "cp1".into(),
        digest: "dig1".into(),
        summary: "Run `deploy`".into(),
        min_trust: Trust::Friend,
        expires_at_ms: START_MS + 15 * 60 * 1000,
    }
}

#[test]
fn a_pending_approval_still_answers_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let first = host_on(dir.path(), &clock, approval_runner());
    let (client, rec) = connected(&first);
    client.send_inbound(&dm("a1", "deploy it")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert!(rec.texts()[0].contains("Reply 1 to Approve"));

    stop(first, client);
    let second = host_on(dir.path(), &clock, approval_runner());
    let (client, rec) = connected(&second);
    client.send_inbound(&dm("a2", "1")).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(rec.texts(), vec!["approved=true"]);
    let restored = host_events(&second, "decisions_restored");
    assert_eq!(restored.len(), 1);
    assert_eq!(attr(&restored[0], "approvals"), 1);

    // Answered, it stays answered: the next host has nothing to open again.
    stop(second, client);
    let third = host_on(dir.path(), &clock, approval_runner());
    assert!(host_events(&third, "decisions_restored").is_empty());
    third.host.shutdown();
}

/// The card and the yes can be somewhere else in the chat; the answer is still about what was
/// asked. A restart between them doesn't lose the place.
#[test]
fn an_approved_answer_goes_where_the_question_was_asked() {
    for (asked_in, said_in, under) in [
        (Some("t1"), None, Some("m1")),
        (Some("t1"), Some("t2"), Some("m1")),
        (None, Some("t2"), None),
        (None, None, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let written = |key: &str, id: &str, text: &str, thread: Option<&str>| {
            let mut p = dm(key, text);
            p.transport_meta["message_id"] = json!(id);
            if let Some(root) = thread {
                p.transport_meta["reply_to"] = json!({"message_id": root});
            }
            p
        };
        let first = host_on(dir.path(), &clock, approval_runner());
        let (client, rec) = connected(&first);
        (client.send_inbound(&written("a1", "m1", "deploy it", asked_in))).unwrap();
        assert!(first.host.wait_idle(T), "{}", idle_report(&first));
        assert_eq!(rec.outbound.lock().unwrap()[0].in_reply_to, None);
        stop(first, client);

        let second = host_on(dir.path(), &clock, approval_runner());
        let (client, rec) = connected(&second);
        (client.send_inbound(&written("a2", "m2", "1", said_in))).unwrap();
        assert!(second.host.wait_idle(T), "{}", idle_report(&second));
        let sent: Vec<_> = (rec.outbound.lock().unwrap().iter())
            .map(|o| (o.text.clone(), o.in_reply_to.clone()))
            .collect();
        let answer = ("approved=true".to_string(), under.map(String::from));
        assert_eq!(sent, [answer], "{asked_in:?} {said_in:?}");
        stop(second, client);
    }
}

/// A runner whose `/ask <tool>` turns ask to run that tool, and whose others echo.
fn asking_runner(clock: &Arc<ManualClock>) -> Arc<FnRunner> {
    let clock = clock.clone();
    let mut r = FnRunner::new(move |req, _| match req.text.split_once("/ask ") {
        Some((_, tool)) => TurnReply::NeedsApproval(ApprovalPrompt {
            checkpoint_id: format!("cp-{tool}"),
            digest: format!("dig-{tool}"),
            summary: format!("Run `{tool}`"),
            min_trust: Trust::Friend,
            expires_at_ms: clock.now_ms() + 15 * 60 * 1000,
        }),
        None => TurnReply::Text(format!("echo: {}", req.text)),
    });
    Arc::get_mut(&mut r).unwrap().resume = Box::new(|d: &ApprovalDecision| {
        TurnReply::Text(format!("{} approved={}", d.checkpoint_id, d.approved))
    });
    r
}

#[test]
fn two_requests_waiting_in_one_chat_are_each_answered_by_their_own_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let say = |rig: &Rig, client: &SenseClient, rec: &Recorder, key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(rig));
        rec.texts().last().unwrap().clone()
    };
    let card = say(&rig, &client, &rec, "m1", "/ask deploy");
    assert!(
        card.contains("Reply 1 to Approve\nReply 2 to Deny"),
        "{card}"
    );
    let echo = say(&rig, &client, &rec, "m2", "is it raining?");
    assert!(echo.contains("echo:"), "{echo}");
    let card = say(&rig, &client, &rec, "m3", "/ask publish");
    assert!(
        card.contains("Reply 3 to Approve\nReply 4 to Deny"),
        "{card}"
    );

    let which = "I can't tell which request you mean, so I did nothing. Still waiting:\n\n\
                 - Run `deploy`: reply 1 to approve or 2 to deny\n\
                 - Run `publish`: reply 3 to approve or 4 to deny";
    assert_eq!(say(&rig, &client, &rec, "m4", "approve"), which);

    // Both stay open through a restart, under the same numbers.
    stop(rig, client);
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let said = |key, text| say(&rig, &client, &rec, key, text);
    assert_eq!(said("m5", "approve"), which);
    assert_eq!(said("m6", "3"), "cp-publish approved=true");
    let stale = said("m7", "4");
    assert!(
        stale.contains("echo:"),
        "a number no card has is only words"
    );
    assert_eq!(said("m8", "deny"), "cp-deploy approved=false");
    stop(rig, client);
}

/// Two requests for one tool, which only their arguments tell apart.
#[test]
fn two_requests_for_the_same_tool_are_told_apart_by_what_they_would_do() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let asked: Arc<Mutex<Vec<ApprovalPrompt>>> = Arc::default();
    let next = asked.clone();
    let rig = host_on(
        dir.path(),
        &clock,
        FnRunner::new(move |_, _| match next.lock().unwrap().pop() {
            Some(prompt) => TurnReply::NeedsApproval(prompt),
            None => TurnReply::Text("Nothing to ask.".into()),
        }),
    );
    let (client, rec) = connected(&rig);
    let long = "x".repeat(2_000);
    for (key, place) in [("m1", "Harbour Kitchen"), ("m2", &*long)] {
        let call = ToolCall {
            id: "call-1".into(),
            name: "book".into(),
            input: json!({ "place": place }),
        };
        let rng = SeqRng::default();
        let mut cp = ApprovalCheckpoint::new(
            &rng,
            "bundle",
            "s",
            &call,
            clock.now_ms(),
            900_000,
            0,
            vec![],
        );
        cp.id = format!("cp-{key}");
        cp.digest = cp.recompute_digest();
        ApprovalStore::put(&rig.store, &cp).unwrap();
        asked.lock().unwrap().push(ApprovalPrompt {
            checkpoint_id: cp.id.clone(),
            digest: cp.digest.clone(),
            summary: "Run `book`".into(),
            min_trust: Trust::Friend,
            expires_at_ms: cp.expires_at_ms,
        });
        client.send_inbound(&dm(key, "book it")).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    }
    client.send_inbound(&dm("m3", "approve")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    let which = rec.texts().last().unwrap().clone();
    for part in [
        "reply 1 to approve or 2 to deny\n```\n{\"place\":\"Harbour Kitchen\"}\n```",
        "reply 3 to approve or 4 to deny\n```\n{\"place\":\"xxx",
        "xxx… (cut here; the request itself shows all of it)",
    ] {
        assert!(which.contains(part), "{part} in {which}");
    }
    stop(rig, client);
}

const WHICH_BUT_PUBLISH: &str = "I can't tell which request you mean, so I did nothing. \
     Still waiting:\n\n- Run `publish`: reply 3 to approve or 4 to deny";

/// The other request's number isn't guidance for the call that runs, and what is said around it is
/// read once.
#[test]
fn another_requests_number_sent_while_an_approved_call_runs_answers_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let (gate, ran) = (
        Arc::new(Gate::default()),
        Arc::new(Mutex::new(Vec::<String>::new())),
    );
    let mut runner = asking_runner(&clock);
    let (held, runs) = (gate.clone(), ran.clone());
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |d: &ApprovalDecision| {
        runs.lock().unwrap().push(d.checkpoint_id.clone());
        if d.checkpoint_id == "cp-deploy" {
            held.pass();
        }
        TurnReply::Text(format!("{} approved={}", d.checkpoint_id, d.approved))
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    for (key, text) in [("m1", "/ask deploy"), ("m2", "/ask publish")] {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    }
    client.send_inbound(&dm("m3", "1")).unwrap();
    gate.wait_reached(1);
    for (key, text) in [("m4", "how's it going?"), ("m5", "3"), ("m6", "and lunch?")] {
        client.send_inbound(&dm(key, text)).unwrap();
        wait_for("the message is in", || {
            rig.store.turn_attempt(&turn_key(key)).unwrap().is_some()
        });
    }
    // Only the first question joins the call's turn: that turn could take "3" as guidance.
    let joined = host_events(&rig, "turn_steered");
    assert_eq!(joined.len(), 1);
    assert_eq!(attr(&joined[0], "count"), 1);
    gate.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(*ran.lock().unwrap(), ["cp-deploy", "cp-publish"]);
    let said = rec.texts()[2..].join("\n");
    for once in [
        "cp-deploy approved=true",
        "cp-publish approved=true",
        "how's it going?",
        "and lunch?",
    ] {
        assert_eq!(said.matches(once).count(), 1, "{once}: {said}");
    }
    stop(rig, client);
}

#[test]
fn an_approve_sent_again_while_the_first_is_acted_on_never_answers_the_other_request() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let gate = Arc::new(Gate::default());
    let mut runner = asking_runner(&clock);
    let held = gate.clone();
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |d: &ApprovalDecision| {
        if d.checkpoint_id == "cp-deploy" {
            held.pass();
        }
        TurnReply::Text(format!("{} approved={}", d.checkpoint_id, d.approved))
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    for (key, text) in [("m1", "/ask deploy"), ("m2", "/ask publish")] {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    }
    client.send_inbound(&dm("m3", "1")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&dm("m4", "approve")).unwrap();
    wait_for("the second word is in", || {
        rig.store.turn_attempt(&turn_key("m4")).unwrap().is_some()
    });
    gate.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(
        rec.texts()[2..],
        ["cp-deploy approved=true", WHICH_BUT_PUBLISH]
    );

    // With the first settled, the word can only mean the one that waits.
    client.send_inbound(&dm("m5", "approve")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts().last().unwrap(), "cp-publish approved=true");
    stop(rig, client);
}

#[test]
fn an_approve_sent_again_while_the_reply_is_on_its_way_never_answers_the_other_request() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    for (key, text) in [("m1", "/ask deploy"), ("m2", "/ask publish")] {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    }
    // The chat app holds the first reply, so the host can't know yet that it landed.
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    *rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    client.send_inbound(&dm("m3", "1")).unwrap();
    gate.wait_reached(1);
    // The app hears that a message is in only once it is done with the reply it holds.
    std::thread::scope(|s| {
        s.spawn(|| client.send_inbound(&dm("m4", "approve")).unwrap());
        wait_for("the second word is in", || {
            rig.store.turn_attempt(&turn_key("m4")).unwrap().is_some()
        });
        gate.release();
    });
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(
        rec.texts()[2..],
        ["cp-deploy approved=true", WHICH_BUT_PUBLISH]
    );
    stop(rig, client);
}

#[test]
fn an_approve_sent_again_between_two_attempts_never_answers_the_other_request() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let mut runner = asking_runner(&clock);
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(|d: &ApprovalDecision| {
        if d.checkpoint_id == "cp-deploy" {
            return TurnReply::Failed {
                retryable: true,
                outage: true,
                detail: "provider unreachable".into(),
            };
        }
        TurnReply::Text(format!("{} approved={}", d.checkpoint_id, d.approved))
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    said("m1", "/ask deploy");
    said("m2", "/ask publish");
    assert_eq!(said("m3", "1"), OUTAGE_NOTICE);
    assert_eq!(turn(&rig, "m3"), (TurnStatus::Pending, 1));
    assert_eq!(said("m4", "approve"), WHICH_BUT_PUBLISH);
    // A number still means the card it is on.
    assert_eq!(said("m5", "3"), "cp-publish approved=true");

    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(turn(&rig, "m3"), (TurnStatus::Completed, 2));
    stop(rig, client);
}

#[test]
fn a_settled_cards_numbers_are_not_reissued_after_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let first = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, _) = connected(&first);
    for (key, text) in [("old-ask", "/ask deploy"), ("old-answer", "1")] {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    }
    stop(first, client);
    let second = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&second);
    client.send_inbound(&dm("new-ask", "/ask publish")).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert!(
        rec.texts().last().unwrap().contains("Reply 3 to Approve"),
        "{:?}",
        rec.texts()
    );
    client
        .send_inbound(&dm("repeated-old-answer", "approve 1"))
        .unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert!(
        !rec.texts()
            .iter()
            .any(|text| text == "cp-publish approved=true")
    );
    client.send_inbound(&dm("new-answer", "3")).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(rec.texts().last().unwrap(), "cp-publish approved=true");
    stop(second, client);
}

#[test]
fn only_a_confirmed_receipt_disambiguates_a_repeated_approve_mid_reply() {
    for confirmed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let rig = host_on(dir.path(), &clock, asking_runner(&clock));
        let (client, rec) = connected(&rig);
        for (key, text) in [("m1", "/ask deploy"), ("m2", "/ask publish")] {
            client.send_inbound(&dm(key, text)).unwrap();
            assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        }
        let gate = Arc::new(Gate::default());
        let held = gate.clone();
        let store = rig.store.clone();
        *rec.during.lock().unwrap() = Some(Box::new(move || {
            let key = format!("out:{}:1", turn_key("m3"));
            store
                .record_receipt(
                    &key,
                    &json!({
                        "external_message_id": "synthetic-progress",
                        "delivered_at": if confirmed { START_MS } else { DELIVERY_UNCONFIRMED },
                    }),
                    START_MS,
                )
                .unwrap();
            held.pass();
        }));
        client.send_inbound(&dm("m3", "1")).unwrap();
        gate.wait_reached(1);
        std::thread::scope(|scope| {
            scope.spawn(|| client.send_inbound(&dm("m4", "approve")).unwrap());
            wait_for("the repeated answer is in", || {
                rig.store.turn_attempt(&turn_key("m4")).unwrap().is_some()
            });
            gate.release();
        });
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        assert_eq!(
            rec.texts().last().unwrap(),
            if confirmed {
                "cp-publish approved=true"
            } else {
                WHICH_BUT_PUBLISH
            }
        );
        stop(rig, client);
    }
}

/// A scheduled job's call `id`, which waits for a yes and was asked about in Alice's chat, as
/// request 101 and up.
fn job_asks(rig: &Rig, clock: &Arc<ManualClock>, id: &str) -> String {
    let call = ToolCall {
        id: "call-1".into(),
        name: id.into(),
        input: json!({}),
    };
    let (rng, job) = (SeqRng::default(), format!("scheduled:{id}"));
    let ttl = 15 * 60 * 1000;
    let mut cp =
        ApprovalCheckpoint::new(&rng, "bundle", &job, &call, clock.now_ms(), ttl, 0, vec![]);
    cp.id = format!("job-{id}");
    ApprovalStore::put(&rig.store, &cp).unwrap();
    let chat = dm("unused", "").conversation_id;
    let ask = rig.host.put_question(&cp, id, "chat", &chat).unwrap();
    let key = ask_send_key(&cp.id);
    (rig.host)
        .send_proactive("chat", &chat, &ask.text, &key)
        .unwrap();
    cp.id
}

fn job_approved(rig: &Rig, id: &str) -> Option<bool> {
    let answer = rig.host.ask_answer(id).unwrap();
    answer.map(|answer| answer.approved)
}

#[test]
fn a_jobs_number_respects_a_settled_card_on_an_aliased_transport_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let mut card = seeded_approval("chat-dm:c1", "old-card", START_MS + 15 * 60 * 1000);
    card["first"] = json!(101);
    seed_card(&store, 1, card);
    store.incr_counter("decisions:opened", 1).unwrap();
    store.incr_counter("decisions:settled", 1).unwrap();
    drop(store);
    let rig = host_on(dir.path(), &clock, echo_and_resume());
    let (client, _) = connected(&rig);
    let id = job_asks(&rig, &clock, "publish");
    assert_eq!(rig.host.asked(&id).unwrap().unwrap().number, 103);
    client
        .send_inbound(&dm("old-number", "approve 101"))
        .unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(job_approved(&rig, &id), None);
    client
        .send_inbound(&dm("new-number", "approve 103"))
        .unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(job_approved(&rig, &id), Some(true));
    stop(rig, client);
}

#[test]
fn a_job_and_two_cards_waiting_in_one_chat_are_each_answered_by_their_own_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    said("m1", "/ask deploy");
    said("m2", "/ask publish");
    let job = job_asks(&rig, &clock, "book");

    let told = said("m3", "approve");
    for part in [
        "approved and denied nothing",
        "a job's request (Run `book`)",
        "the card in this chat (Run `deploy`)",
        "the card in this chat (Run `publish`)",
    ] {
        assert!(told.contains(part), "{part} in {told}");
    }
    assert_eq!(job_approved(&rig, &job), None);
    assert_eq!(said("m4", "3"), "cp-publish approved=true");
    assert_eq!(job_approved(&rig, &job), None);
    let told = said("m5", "deny 101");
    assert!(told.contains("[This denied the request"), "{told}");
    assert_eq!(job_approved(&rig, &job), Some(false));
    // With only the one card left, the word can only mean that.
    assert_eq!(said("m6", "approve"), "cp-deploy approved=true");
    stop(rig, client);
}

#[test]
fn the_word_with_a_cards_number_answers_that_card_only() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    said("m1", "/ask deploy");
    said("m2", "/ask publish");
    let job = job_asks(&rig, &clock, "book");

    assert_eq!(said("m3", "Approve 3."), "cp-publish approved=true");
    assert_eq!(job_approved(&rig, &job), None);
    assert_eq!(said("m4", "deny #2"), "cp-deploy approved=false");
    assert_eq!(job_approved(&rig, &job), None);
    let told = said("m5", "approve 101");
    assert!(told.contains("[This approved the request"), "{told}");
    assert_eq!(job_approved(&rig, &job), Some(true));
    stop(rig, client);
}

#[test]
fn a_word_that_disagrees_with_its_number_answers_nothing_and_asks() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    said("m1", "/ask deploy");
    said("m2", "/ask publish");
    let asks = "The word and the number you sent don't match, so I did nothing. Still waiting:\n\n\
                - Run `publish`: reply 3 to approve or 4 to deny";
    assert_eq!(said("m3", "deny 3"), asks);
    let job = job_asks(&rig, &clock, "book");
    assert_eq!(said("m4", "approve 4"), asks);
    assert_eq!(job_approved(&rig, &job), None);

    // Every request still waits.
    assert_eq!(said("m5", "approve 3"), "cp-publish approved=true");
    assert_eq!(said("m6", "approve 1"), "cp-deploy approved=true");
    assert_eq!(job_approved(&rig, &job), None);
    stop(rig, client);
}

#[test]
fn a_word_that_disagrees_with_its_number_mid_turn_gets_its_own_answer() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let gate = Arc::new(Gate::default());
    let runner = holding("look it up", &clock, &gate);
    let rig = host_on(dir.path(), &clock, runner.clone());
    let (client, rec) = connected(&rig);
    client.send_inbound(&dm("m1", "/ask deploy")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    client.send_inbound(&dm("m2", "look it up")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&dm("m3", "deny 1")).unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert!(host_events(&rig, "turn_steered").is_empty());
    let told = rec.texts().last().unwrap().clone();
    assert!(told.contains("don't match"), "{told}");
    // Only the agent's own words count as an answer.
    let arrived = runner.arrived.lock().unwrap().clone();
    let [(_, said)] = arrived.as_slice() else {
        panic!("{arrived:?}");
    };
    assert!(said.text.contains("look it up"), "{}", said.text);
    client.send_inbound(&dm("m4", "approve 1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts().last().unwrap(), "cp-deploy approved=true");
    stop(rig, client);
}

#[test]
fn a_card_and_a_job_never_share_a_number() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    let job = job_asks(&rig, &clock, "book");
    // Each card takes two numbers, so the last of these would be 101 and 102.
    for n in 0..50 {
        said(&format!("ask-{n}"), &format!("/ask step-{n}"));
    }
    let card = said("ask-50", "/ask step-50");
    assert!(card.contains("Reply 102 to Approve"), "{card}");
    let next = job_asks(&rig, &clock, "pay");
    assert_eq!(rig.host.asked(&next).unwrap().unwrap().number, 104);
    said("m1", "approve 101");
    assert_eq!(job_approved(&rig, &job), Some(true));
    assert_eq!(said("m2", "deny 103"), "cp-step-50 approved=false");
    stop(rig, client);
}

#[test]
fn an_approve_sent_again_while_a_card_is_acted_on_never_answers_a_job() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let gate = Arc::new(Gate::default());
    let mut runner = asking_runner(&clock);
    let held = gate.clone();
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |d: &ApprovalDecision| {
        held.pass();
        TurnReply::Text(format!("{} approved={}", d.checkpoint_id, d.approved))
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, _rec) = connected(&rig);
    client.send_inbound(&dm("m1", "/ask deploy")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    client.send_inbound(&dm("m2", "approve")).unwrap();
    gate.wait_reached(1);
    // No card waits any more, and the job's question is the only one open.
    let job = job_asks(&rig, &clock, "book");
    client.send_inbound(&dm("m3", "approve")).unwrap();
    wait_for("the second word is in", || {
        rig.store.turn_attempt(&turn_key("m3")).unwrap().is_some()
    });
    gate.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(job_approved(&rig, &job), None);

    // Once the first is answered, the word can only mean the job.
    client.send_inbound(&dm("m4", "approve")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(job_approved(&rig, &job), Some(true));
    stop(rig, client);
}

/// A runner like [`asking_runner`] that holds each turn whose text has `told`.
fn holding(told: &'static str, clock: &Arc<ManualClock>, gate: &Arc<Gate>) -> Arc<FnRunner> {
    let (asks, held) = (asking_runner(clock), gate.clone());
    let mut r = FnRunner::new(move |req, ctx| {
        if req.text.contains(told) {
            held.pass();
        }
        asks.run(req, ctx)
    });
    Arc::get_mut(&mut r).unwrap().resume = Box::new(|d: &ApprovalDecision| {
        TurnReply::Text(format!("{} approved={}", d.checkpoint_id, d.approved))
    });
    r
}

#[test]
fn an_approve_sent_again_after_a_jobs_answer_never_answers_a_card() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let gate = Arc::new(Gate::default());
    let rig = host_on(
        dir.path(),
        &clock,
        holding("[This approved the request", &clock, &gate),
    );
    let (client, rec) = connected(&rig);
    client.send_inbound(&dm("m1", "/ask deploy")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    let job = job_asks(&rig, &clock, "book");
    client.send_inbound(&dm("m2", "approve 101")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&dm("m3", "approve")).unwrap();
    wait_for("the second word is in", || {
        rig.store.turn_attempt(&turn_key("m3")).unwrap().is_some()
    });
    gate.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(job_approved(&rig, &job), Some(true));
    let texts = rec.texts();
    assert!(
        !texts.iter().any(|t| t.contains("cp-deploy approved")),
        "{texts:?}"
    );
    assert!(
        texts
            .last()
            .unwrap()
            .ends_with("Still waiting:\n\n- Run `deploy`: reply 1 to approve or 2 to deny"),
        "{texts:?}"
    );
    stop(rig, client);
}

#[test]
fn an_approve_sent_again_after_a_jobs_answer_never_answers_the_next_job() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let gate = Arc::new(Gate::default());
    let rig = host_on(
        dir.path(),
        &clock,
        holding("[This approved the request", &clock, &gate),
    );
    let (client, _rec) = connected(&rig);
    let first = job_asks(&rig, &clock, "book");
    client.send_inbound(&dm("m1", "approve")).unwrap();
    gate.wait_reached(1);
    let next = job_asks(&rig, &clock, "pay");
    client.send_inbound(&dm("m2", "approve")).unwrap();
    wait_for("the second word is in", || {
        rig.store.turn_attempt(&turn_key("m2")).unwrap().is_some()
    });
    gate.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(job_approved(&rig, &first), Some(true));
    assert_eq!(job_approved(&rig, &next), None);
    stop(rig, client);
}

#[test]
fn a_word_never_answers_a_job_while_a_cards_delivery_is_unconfirmed() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let sense = FlakyApprovalCardSense::new(true);
    let client = connect_custom(&rig.host, "chat", "tok-chat", text_caps(), sense.clone());
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    };
    said("m1", "/ask deploy");
    let job = job_asks(&rig, &clock, "book");
    // The person may have seen the card, so the word could mean either.
    said("m2", "approve");
    assert_eq!(job_approved(&rig, &job), None);
    said("m3", "approve 101");
    assert_eq!(job_approved(&rig, &job), Some(true));
    stop(rig, client);
}

/// One chat where a job asks at the start, `then` asks ten minutes on, and six minutes later the
/// job's question has run out. Returns what each of two bare words did.
fn words_after_a_job_ran_out(then: impl Fn(&Rig, &SenseClient)) -> (Rig, [String; 2]) {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let mut rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let job = job_asks(&rig, &clock, "book");
    clock.advance(10 * 60 * 1000);
    then(&rig, &client);
    clock.advance(6 * 60 * 1000);
    let said = ["w1", "w2"].map(|key| {
        client.send_inbound(&dm(key, "approve")).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    });
    assert_eq!(job_approved(&rig, &job), None);
    client.shutdown();
    // The caller still reads the store, so its folder outlives this function.
    rig.dir = dir;
    (rig, said)
}

#[test]
fn a_word_for_a_job_that_ran_out_never_answers_the_card_still_waiting() {
    let (rig, [first, second]) = words_after_a_job_ran_out(|rig, client| {
        client.send_inbound(&dm("m1", "/ask deploy")).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(rig));
    });
    for part in ["the request (Run `book`), which ended", "(Run `deploy`)"] {
        assert!(first.contains(part), "{part} in {first}");
    }
    // Told so, they can only mean the one that waits.
    assert_eq!(second, "cp-deploy approved=true");
    rig.host.shutdown();
}

#[test]
fn a_word_for_a_job_that_ran_out_never_answers_the_next_job() {
    let clock = Arc::new(ManualClock::new(START_MS + 10 * 60 * 1000));
    let (rig, [first, second]) = words_after_a_job_ran_out(|rig, _| {
        job_asks(rig, &clock, "pay");
    });
    assert!(
        first.contains("the request (Run `book`), which ended"),
        "{first}"
    );
    assert!(second.contains("[This approved the request"), "{second}");
    rig.host.shutdown();
}

#[test]
fn a_word_for_a_card_that_ran_out_never_answers_a_job_before_they_are_told() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let gate = Arc::new(Gate::default());
    let rig = host_on(dir.path(), &clock, holding("denied nothing", &clock, &gate));
    let (client, rec) = connected(&rig);
    client.send_inbound(&dm("m1", "/ask deploy")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    clock.advance(10 * 60 * 1000);
    let job = job_asks(&rig, &clock, "book");
    clock.advance(6 * 60 * 1000);
    client.send_inbound(&dm("m2", "approve")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&dm("m3", "approve")).unwrap();
    wait_for("the second word is in", || {
        rig.store.turn_attempt(&turn_key("m3")).unwrap().is_some()
    });
    // The second word may get a turn of its own, which is held too.
    gate.release();
    gate.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(job_approved(&rig, &job), None);
    let texts = rec.texts();
    assert!(
        texts
            .iter()
            .any(|t| t.contains("on a card (Run `deploy`), which ended")),
        "{texts:?}"
    );

    client.send_inbound(&dm("m4", "approve")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(job_approved(&rig, &job), Some(true));
    stop(rig, client);
}

/// A chat where a card has run out and a job's question, asked while it was open, still waits.
fn card_ran_out_beside_a_job(dir: &Path, clock: &Arc<ManualClock>) -> (Rig, SenseClient, String) {
    let rig = host_on(dir, clock, asking_runner(clock));
    let (client, _rec) = connected(&rig);
    client.send_inbound(&dm("m1", "/ask deploy")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    clock.advance(10 * 60 * 1000);
    let job = job_asks(&rig, clock, "book");
    clock.advance(6 * 60 * 1000);
    (rig, client, job)
}

#[test]
fn a_word_for_a_card_that_ran_out_never_answers_a_job_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let (first, client, job) = card_ran_out_beside_a_job(dir.path(), &clock);
    stop(first, client);
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    for (key, approved) in [("m2", None), ("m3", Some(true))] {
        client.send_inbound(&dm(key, "approve")).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        assert_eq!(job_approved(&rig, &job), approved, "{key}");
    }
    let texts = rec.texts();
    let told = |t: &String| t.contains("on a card (Run `deploy`), which ended");
    assert!(texts.iter().any(told), "{texts:?}");
    stop(rig, client);
}

#[test]
fn a_strangers_word_tells_nobody_that_a_card_ran_out() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let (rig, client, job) = card_ran_out_beside_a_job(dir.path(), &clock);
    let say = |sender: &str, key: &str| {
        let mut said = inbound("chat-dm", "c1", sender, key, "approve");
        said.transport_meta = json!({"is_group": true});
        client.send_inbound(&said).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        job_approved(&rig, &job)
    };
    assert_eq!(say("nobody-known", "m2"), None);
    assert_eq!(say("alice-ext", "m3"), None);
    stop(rig, client);
}

#[test]
fn a_job_that_ran_out_before_a_card_opened_leaves_the_word_to_the_card() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let job = job_asks(&rig, &clock, "book");
    clock.advance(16 * 60 * 1000);
    let asked = rig.store.get_side_effect(&ask_send_key(&job)).unwrap();
    let asked = asked.unwrap().receipt.unwrap()["external_message_id"].clone();
    let said = |p: &InboundParams| {
        client.send_inbound(p).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    said(&dm("m1", "/ask deploy"));
    // Sent as a reply to the job's own message, it still isn't for the card.
    let mut reply = dm("m2", "approve");
    reply.transport_meta = json!({"reply_to": {"message_id": asked}});
    let told = said(&reply);
    assert!(told.contains("approved and denied nothing"), "{told}");
    assert_eq!(said(&dm("m3", "approve")), "cp-deploy approved=true");
    stop(rig, client);
}

#[test]
fn an_approve_answers_nothing_while_the_job_questions_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    said("m1", "/ask deploy");
    let call = ToolCall {
        id: "call-1".into(),
        name: "book".into(),
        input: json!({}),
    };
    let (rng, now) = (SeqRng::default(), clock.now_ms());
    let cp = ApprovalCheckpoint::new(&rng, "bundle", "s", &call, now, 60_000, 0, vec![]);
    ApprovalStore::put(&rig.store, &cp).unwrap();
    let key = format!("decisions:ask:{}", cp.id);
    (rig.store)
        .save_side_effect_payload(&key, &json!({"conversation": "not a question"}))
        .unwrap();
    let told = said("m2", "approve");
    assert!(told.contains("couldn't be read"), "{told}");
    // The card's own number needs no question to be read.
    assert_eq!(said("m3", "approve 1"), "cp-deploy approved=true");
    stop(rig, client);
}

#[test]
fn a_word_for_a_request_that_expired_never_answers_the_one_still_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let runner = asking_runner(&clock);
    let rig = host_on(dir.path(), &clock, runner.clone());
    let (client, rec) = connected(&rig);
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    said("m1", "/ask deploy");
    clock.advance(10 * 60 * 1000);
    said("m2", "/ask publish");
    clock.advance(6 * 60 * 1000);
    let which = said("m3", "approve");
    assert!(
        which.ends_with("Still waiting:\n\n- Run `publish`: reply 3 to approve or 4 to deny"),
        "{which}"
    );
    assert_eq!(said("m4", "approve"), "cp-publish approved=true");
    // Only the agent's own words count as an answer.
    let arrived = runner.arrived.lock().unwrap().clone();
    let arrived: Vec<_> = arrived.iter().map(|(_, said)| said.text.as_str()).collect();
    assert_eq!(arrived, ["cp-publish approved=true"]);
    stop(rig, client);
}

#[test]
fn an_expired_approval_is_not_opened_again_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let first = host_on(dir.path(), &clock, approval_runner());
    let (client, _rec) = connected(&first);
    client.send_inbound(&dm("a1", "deploy it")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));

    stop(first, client);
    clock.advance(15 * 60 * 1000);
    let second = host_on(dir.path(), &clock, approval_runner());
    let restored = host_events(&second, "decisions_restored");
    assert_eq!(restored.len(), 1);
    assert_eq!(attr(&restored[0], "approvals"), 0);
    assert_eq!(attr(&restored[0], "settled"), 1);
    second.host.shutdown();

    // Settled once, it is not read again.
    let third = host_on(dir.path(), &clock, approval_runner());
    assert!(host_events(&third, "decisions_restored").is_empty());
    third.host.shutdown();
}

#[test]
fn a_restarted_approval_losing_ownership_keeps_its_previously_joined_message() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let decision = turn_key("decision");
    let member = turn_key("member");
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    for (id, text) in [("decision", "1"), ("member", "already read")] {
        let key = turn_key(id);
        store
            .record_inbound(
                &InboundEvent {
                    transport: "chat-dm",
                    idempotency_key: &key,
                    payload: &json!({"sense_id":"chat", "key":key, "params":dm(id, text),
                        "bound_approval":null}),
                },
                START_MS,
            )
            .unwrap();
    }
    store.begin_turn(&decision, 3, START_MS).unwrap();
    store
        .save_side_effect_payload(
            &format!("decisions:turn:{decision}"),
            &json!({"kind":"approval", "session_id":"chat-dm:c1", "checkpoint_id":"cp1",
                "digest":"dig1", "approved":true, "actor_trust":"family", "summary":"Run `deploy`"}),
        )
        .unwrap();
    store.join_turn(&decision, &member, START_MS).unwrap();
    drop(store);

    let (entered, resumed) = mpsc::channel();
    let (go, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let mut runner = echo_runner();
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |_| {
        entered.send(()).unwrap();
        wait.lock().unwrap().recv_timeout(PARKED).unwrap();
        TurnReply::RefusalUnconfirmed
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    resumed.recv_timeout(T).unwrap();
    assert_eq!(turn(&rig, "decision"), (TurnStatus::Running, 2));
    wait_for("both replay jobs admitted", || {
        rig.host.idle_counts() == (2, 0)
    });
    assert!(host_events(&rig, "turn_steered").is_empty());
    // No turn_saved callback on attempt two. A different worker claims only the
    // decision, and one new message arrives that neither attempt has read.
    let winner = ArcStore::open_bundle(dir.path()).unwrap();
    winner
        .recover_incomplete_where(3, |t| t.inbound_key == decision)
        .unwrap();
    assert_eq!(
        winner.begin_turn(&decision, 3, START_MS).unwrap(),
        ouro_arc::TurnStart::Started { attempt: 3 }
    );
    client.send_inbound(&dm("fresh", "fresh question")).unwrap();
    go.send(()).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts(), ["echo: fresh question"]);
    assert_eq!(turn(&rig, "fresh"), (TurnStatus::Completed, 1));
    assert_eq!(turn(&rig, "decision"), (TurnStatus::Running, 3));
    assert_eq!(turn(&rig, "member"), (TurnStatus::Pending, 0));
    assert_eq!(winner.joined_turn(&member).unwrap(), Some(decision.clone()));
    assert!(
        winner
            .side_effect_payload(&format!("decisions:refusal_stop:{decision}"))
            .unwrap()
            .is_none()
    );
    stop(rig, client);
}

/// The chat's telling was saved, and the crash came before the refusal was on record.
#[test]
fn a_crash_before_a_refusal_after_an_approval_is_recorded_still_refuses_what_was_asked() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let (asked, decision) = (turn_key("asked"), turn_key("decision"));
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    for (id, text) in [
        ("asked", "ship v7"),
        ("decision", "1"),
        ("decision#refused", "the facts"),
    ] {
        let key = turn_key(id);
        let payload = json!({"sense_id": "chat", "key": key, "params": dm(id, text),
            "bound_approval": null});
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        store.record_inbound(&event, START_MS).unwrap();
    }
    store.begin_turn(&asked, 3, START_MS).unwrap();
    store.complete_turn(&asked).unwrap();
    store.begin_turn(&decision, 3, START_MS).unwrap();
    let approved = json!({"kind": "approval", "session_id": "chat-dm:c1", "checkpoint_id": "cp1",
        "digest": "dig1", "approved": true, "actor_trust": "family", "summary": "Run `deploy`",
        "origin": {"key": asked, "friend_id": null, "trust": "family"}});
    store
        .save_side_effect_payload(&format!("decisions:turn:{decision}"), &approved)
        .unwrap();
    drop(store);

    let mut runner = FnRunner::new(|_, _| TurnReply::Text("It was blocked.".into()));
    Arc::get_mut(&mut runner).unwrap().resume =
        Box::new(|_| panic!("the refused turn was asked again"));
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    wait_for("the refusal on record", || {
        rig.store.turn_refused(&asked).unwrap()
    });
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert!(rig.store.turn_refused(&decision).unwrap());
    assert_eq!(rec.texts(), ["It was blocked."]);
    stop(rig, client);
}

#[test]
fn a_crash_while_resuming_resumes_again_when_the_turn_is_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let resumes = Arc::new(AtomicUsize::new(0));
    let mut runner = FnRunner::new(|_, _| TurnReply::NeedsApproval(deploy_prompt()));
    let counted = resumes.clone();
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |d: &ApprovalDecision| {
        // The first resume dies before it returns, as a crashing daemon does.
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("the daemon died while resuming");
        }
        TurnReply::Text(format!("approved={}", d.approved))
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    client.send_inbound(&dm("a1", "deploy it")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    client.send_inbound(&dm("a2", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(resumes.load(Ordering::SeqCst), 1);
    assert_eq!(rec.texts().len(), 1, "{:?}", rec.texts());
    assert_eq!(turn(&rig, "a2"), (TurnStatus::Pending, 1));

    // The sense comes back, and its reconnect recovers the turn.
    client.shutdown();
    wait_for("the sense to go", || !rig.host.is_connected("chat"));
    let (client, rec) = connected(&rig);
    wait_for("the recovered turn", || {
        turn(&rig, "a2").0 == TurnStatus::Completed
    });
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(resumes.load(Ordering::SeqCst), 2);
    assert_eq!(rec.texts(), vec!["approved=true"]);
    let replayed = host_events(&rig, "decision_replayed");
    assert_eq!(replayed.len(), 1);
    assert_eq!(attr(&replayed[0], "how"), "resume");
    stop(rig, client);
}

/// The turn that takes over is on the approval's own message, but still carries on the first one.
#[test]
fn a_turn_that_takes_over_from_an_approved_one_says_which_request_it_carries_on() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let ran = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&ran);
    let mut runner = FnRunner::new(move |req, _| {
        let keys = (req.inbound_key.clone(), req.answers.clone());
        seen.lock().unwrap().push((req.clean_context, keys));
        if req.clean_context {
            return TurnReply::Text("sorry".into());
        }
        TurnReply::NeedsApproval(deploy_prompt())
    });
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(|_| TurnReply::Failed {
        retryable: false,
        outage: false,
        detail: "HTTP 400".into(),
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, _rec) = connected(&rig);
    client.send_inbound(&dm("a1", "deploy it")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    client.send_inbound(&dm("a2", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    let ran = ran.lock().unwrap().clone();
    let (first, key) = (&ran[0].1.0, &ran[1].1.0);
    assert!(ran[1].0 && first.is_some() && first != key, "{ran:?}");
    assert_eq!(ran[1].1.1, [first.clone().unwrap()]);
    stop(rig, client);
}

#[test]
fn a_denial_cut_off_by_an_outage_carries_on_with_what_was_decided() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let mut runner = FnRunner::new(|req, _| {
        if req.text.starts_with('[') {
            return TurnReply::Text(req.text.clone());
        }
        TurnReply::NeedsApproval(deploy_prompt())
    });
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(|_| TurnReply::Failed {
        retryable: true,
        outage: true,
        detail: "provider unreachable".into(),
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    client.send_inbound(&dm("a1", "deploy it")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    client.send_inbound(&dm("a2", "2")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts()[1], OUTAGE_NOTICE);

    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(
        rec.texts()[2],
        "[denied earlier: Run `deploy`. It did not run, and you were cut off before you \
         finished replying: finish now.]"
    );
    assert_eq!(turn(&rig, "a2"), (TurnStatus::Completed, 2));
    stop(rig, client);
}

#[test]
fn a_panic_while_resuming_is_replayed_while_the_sense_stays_connected() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let resumes = AtomicUsize::new(0);
    let mut runner = FnRunner::new(|_, _| TurnReply::NeedsApproval(deploy_prompt()));
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |d: &ApprovalDecision| {
        assert!(resumes.fetch_add(1, Ordering::SeqCst) > 0, "a bug");
        TurnReply::Text(format!("approved={}", d.approved))
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    client.send_inbound(&dm("a1", "deploy it")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    client.send_inbound(&dm("a2", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(turn(&rig, "a2"), (TurnStatus::Pending, 1));

    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(turn(&rig, "a2"), (TurnStatus::Completed, 2));
    assert_eq!(rec.texts()[1], "approved=true");
    stop(rig, client);
}

#[test]
fn a_panicking_turn_does_not_end_the_daemons_process() {
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "durable_decisions::the_process"])
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    let said = String::from_utf8_lossy(&child.stdout);
    assert!(said.contains("1 passed"), "{said}");
}

/// The process [`a_panicking_turn_does_not_end_the_daemons_process`] starts.
#[test]
#[ignore = "started by a_panicking_turn_does_not_end_the_daemons_process"]
fn the_process() {
    ouro_core::panics::end_process_on_panic();
    a_panic_while_resuming_is_replayed_while_the_sense_stays_connected();
}

// ---- what a restart reads ------------------------------------------------------------------

/// A guest asked, and Family approved. The turn that finishes after the provider went down, or in
/// the next daemon after one died, is still the guest's.
#[test]
fn a_guests_turn_that_carries_on_after_family_approved_it_stays_the_guests() {
    let origin = json!({"key": turn_key("a1"), "friend_id": null, "trust": "friend"});
    for died in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let keep = |fact: &str, value: Value| store.save_side_effect_payload(fact, &value).unwrap();
        if died {
            // What a daemon leaves that used the approval and died before the reply.
            let key = turn_key("a2");
            let payload = json!({"sense_id": "chat", "key": key, "params": dm("a2", "1"), "bound_approval": null});
            let event = InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &payload,
            };
            store.record_inbound(&event, START_MS).unwrap();
            store.begin_turn(&key, 3, START_MS).unwrap();
            keep(
                &format!("decisions:turn:{key}"),
                json!({"kind": "approval", "origin": origin, "session_id": "chat-dm:c1",
                    "checkpoint_id": "cp1", "digest": "dig1", "approved": true,
                    "actor_trust": "family", "summary": "Run `deploy`"}),
            );
            keep(
                &format!("decisions:resumed:{key}"),
                json!({"disposition": "executed"}),
            );
        } else {
            store.incr_counter("decisions:opened", 1).unwrap();
            let mut card = seeded_approval("chat-dm:c1", "cp1", START_MS + 60_000);
            card["origin"] = origin.clone();
            seed_card(&store, 1, card);
            keep(
                "decisions:delivered:cp1",
                json!({"delivered": true, "checkpoint_id": "cp1", "digest": "dig1"}),
            );
        }
        let ran = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&ran);
        let mut runner = FnRunner::new(move |req, _| {
            seen.lock().unwrap().push(req.sender.effective);
            TurnReply::Text("done".into())
        });
        Arc::get_mut(&mut runner).unwrap().resume = Box::new(|_| TurnReply::Failed {
            retryable: true,
            outage: true,
            detail: "provider unreachable".into(),
        });
        let rig = host_on(dir.path(), &clock, runner);
        let (client, rec) = connected(&rig);
        if !died {
            // Alice is Family.
            client.send_inbound(&dm("a2", "1")).unwrap();
            assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
            clock.advance(15_000);
            assert_eq!(rig.host.poll_outage_replays(), 1);
        }
        wait_for("the guest's reply", || {
            turn(&rig, "a2").0 == TurnStatus::Completed
        });
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        assert_eq!(rec.texts().last().unwrap(), "done", "died: {died}");
        assert_eq!(*ran.lock().unwrap(), [Trust::Friend], "died: {died}");
        stop(rig, client);
    }
}

/// Writes card `id` as an earlier host would have kept it.
fn seed_card(store: &ArcStore, id: u64, card: Value) {
    store
        .save_side_effect_payload(&format!("decisions:card:{id}"), &card)
        .unwrap();
}

/// The approval card the host sends for [`deploy_prompt`].
fn approval_ui() -> Value {
    let action = |id: &str, label: &str, style| UiAction {
        id: id.into(),
        label: label.into(),
        style,
        approval_digest: Some("dig1".into()),
    };
    serde_json::to_value(ComposedUi {
        title: "Approval needed".into(),
        body: "Run `deploy`".into(),
        facts: vec![UiFact {
            label: "Needs".into(),
            value: "Friend trust or higher".into(),
        }],
        actions: vec![
            action("approve", "Approve", UiStyle::Primary),
            action("deny", "Deny", UiStyle::Destructive),
        ],
    })
    .unwrap()
}

/// A runner that echoes each turn and says what each resume decided.
fn echo_and_resume() -> Arc<FnRunner> {
    let mut r = echo_runner();
    Arc::get_mut(&mut r).unwrap().resume =
        Box::new(|d: &ApprovalDecision| TurnReply::Text(format!("approved={}", d.approved)));
    r
}

fn seeded_approval(conversation: &str, checkpoint: &str, expires_at_ms: u64) -> Value {
    json!({
        "kind": "approval",
        "conversation": conversation,
        "session_id": conversation,
        "out_key": "out:chat:chat-dm:old:1",
        "checkpoint_id": checkpoint,
        "digest": "dig1",
        "summary": "Run `deploy`",
        "min_trust": "friend",
        "expires_at_ms": expires_at_ms,
        "ui": approval_ui(),
    })
}

#[test]
fn a_restart_settles_the_cards_it_cannot_use_and_opens_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let live = START_MS + 60_000;
    store.incr_counter("decisions:opened", 8).unwrap();
    // 1: a card no host can read.
    seed_card(&store, 1, json!({"kind": "letter"}));
    // 2: an approval that expired while no host ran.
    seed_card(&store, 2, seeded_approval("chat-dm:c1", "cp-old", START_MS));
    // 3 and 4: two approvals open in one conversation, where only the newer still counts.
    seed_card(
        &store,
        3,
        seeded_approval("chat-dm:c1", "cp-replaced", live),
    );
    seed_card(&store, 4, seeded_approval("chat-dm:c1", "cp1", live));
    store
        .save_side_effect_payload(
            "decisions:delivered:cp1",
            &json!({"delivered": true, "checkpoint_id": "cp1", "digest": "dig1"}),
        )
        .unwrap();
    // 5 and 8: choice cards, kept from before choice cards were removed.
    let choice = |key: &str| json!({"kind": "choice", "conversation": "chat-dm:c1", "key": key, "ui": approval_ui(), "open_until_ms": live});
    seed_card(&store, 5, choice("k5"));
    seed_card(&store, 8, choice("k8"));
    // 6: a number given out to a card never written.
    // 7: a card already settled.
    seed_card(&store, 7, choice("k7"));
    store
        .save_side_effect_payload("decisions:closed:7", &json!({"reason": "closed"}))
        .unwrap();

    let rig = host_on(dir.path(), &clock, echo_and_resume());
    let restored = host_events(&rig, "decisions_restored");
    assert_eq!(restored.len(), 1);
    assert_eq!(attr(&restored[0], "approvals"), 1);
    assert_eq!(attr(&restored[0], "settled"), 5);
    let reason = |id: u64| {
        rig.store
            .side_effect_payload(&format!("decisions:closed:{id}"))
            .unwrap()
            .map(|v| v["reason"].clone())
    };
    assert_eq!(reason(1), Some(json!("unreadable")));
    assert_eq!(reason(2), Some(json!("expired")));
    assert_eq!(reason(3), Some(json!("replaced")));
    assert_eq!(reason(5), Some(json!("unreadable")));
    assert_eq!(reason(8), Some(json!("unreadable")));
    assert_eq!(reason(4), None);
    // Everything before the first card still open is settled, and not read again.
    assert_eq!(rig.store.counter("decisions:settled").unwrap(), 3);

    // The newer approval still answers.
    let (client, rec) = connected(&rig);
    client.send_inbound(&dm("a2", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts()[0], "approved=true");
    assert_eq!(reason(4), Some(json!("answered")));
    stop(rig, client);
}

// ---- real checkpoint-consuming crash-window regressions ------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResumeCrash {
    None,
    /// Crash on entry to `runner.resume`, before `ouro_core` touches the checkpoint or runs the tool.
    BeforeTool,
    /// Not a crash: the daemon stops before the answer is used, and puts it back for the next one.
    DefersBeforeTool,
    /// Crash inside `model.complete` during the post-tool `drive(...)`, after the tool ran,
    /// `ApprovalStage::Executed` was persisted in SQLite, and `on_step_complete` saved history.
    DuringPostToolModel,
    /// Crash inside `runner.resume` right after `resume_turn_observed` executed the tool, saved
    /// history, and deleted the SQLite checkpoint — before `host.rs` records `decisions:resumed`.
    AfterCheckpointConsumed,
}

struct CrashableShipModel {
    inner: ShipModel,
    crash_on_post_tool: AtomicBool,
    refuse_on_post_tool: AtomicBool,
    takeover: Mutex<Option<(ArcStore, String, bool)>>,
}

impl CrashableShipModel {
    fn new(crash_on_post_tool: bool) -> Self {
        Self {
            inner: ShipModel::default(),
            crash_on_post_tool: AtomicBool::new(crash_on_post_tool),
            refuse_on_post_tool: AtomicBool::new(false),
            takeover: Mutex::new(None),
        }
    }
}

impl ModelExecutor for CrashableShipModel {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let has_tool_result = request.messages.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, Block::ToolResult { .. }))
        });
        if has_tool_result && self.crash_on_post_tool.swap(false, Ordering::SeqCst) {
            panic!("simulated daemon crash during post-tool model step");
        }
        if has_tool_result && self.refuse_on_post_tool.swap(false, Ordering::SeqCst) {
            if let Some((winner, id, retire)) = self.takeover.lock().unwrap().take() {
                let current = winner.get_with_generation(&id).unwrap().unwrap();
                if retire {
                    winner
                        .retire_approval_with_disposition(&id, ApprovalDisposition::Executed)
                        .unwrap();
                } else {
                    let mut claimed = current.checkpoint;
                    let ApprovalStage::Executed { claim_id, .. } = &mut claimed.stage else {
                        panic!("tool was not committed before takeover");
                    };
                    *claim_id = "other-owner".into();
                    assert!(
                        winner
                            .compare_and_swap_approval(current.generation, &claimed)
                            .unwrap()
                    );
                }
            }
            return Err(ModelError::Refused("safety".into()));
        }
        self.inner.complete(request, cancel)
    }
}

/// Real `ouro_core` runner backed by SQLite `ArcStore` approvals and on-disk session history,
/// mirroring `ouro-daemon`'s crash-restart boundary across full `Host` restarts.
struct DiskCoreRunner {
    store: ArcStore,
    sessions_dir: PathBuf,
    model: CrashableShipModel,
    tool: Arc<DeployTool>,
    clock: Arc<ManualClock>,
    rng: SeqRng,
    resumes: AtomicUsize,
    refusals: Mutex<Vec<String>>,
    crash: ResumeCrash,
    crashed: AtomicBool,
}

impl DiskCoreRunner {
    fn new(
        store: ArcStore,
        sessions_dir: PathBuf,
        tool: Arc<DeployTool>,
        clock: Arc<ManualClock>,
        crash: ResumeCrash,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            sessions_dir,
            model: CrashableShipModel::new(crash == ResumeCrash::DuringPostToolModel),
            tool,
            clock,
            rng: SeqRng::default(),
            resumes: AtomicUsize::new(0),
            refusals: Mutex::default(),
            crash,
            crashed: AtomicBool::new(false),
        })
    }

    fn resumes(&self) -> usize {
        self.resumes.load(Ordering::SeqCst)
    }

    fn history_path(&self, session: &str) -> PathBuf {
        let safe: String = session
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.sessions_dir.join(format!("{safe}.json"))
    }

    fn load(&self, session: &str) -> Vec<Message> {
        std::fs::read_to_string(self.history_path(session))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn save(&self, session: &str, history: &[Message]) {
        std::fs::create_dir_all(&self.sessions_dir).unwrap();
        let body = serde_json::to_string(history).unwrap();
        std::fs::write(self.history_path(session), body).unwrap();
    }

    fn drive(
        &self,
        session: &str,
        trust: Trust,
        cancel: &CancelToken,
        step: impl FnOnce(
            &TurnDeps,
            &TurnConfig,
            &mut Vec<Message>,
            TurnObserver<'_>,
        ) -> Result<TurnOutcome, TurnError>,
    ) -> TurnReply {
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let redactor = SecretRedactor::new();
        let deps = TurnDeps {
            model: &self.model,
            tools: self.tool.as_ref(),
            hooks: &hooks,
            policy: &policy,
            approvals: &self.store,
            telemetry: &NullSink,
            redactor: &redactor,
            clock: self.clock.as_ref(),
            rng: &self.rng,
            cancel,
        };
        let mut cfg = TurnConfig::new("testagent", session, "outward", "test-model");
        cfg.trust = trust;
        let mut history = self.load(session);
        let mut checkpoint = |h: &[Message]| self.save(session, h);
        let observer = TurnObserver {
            on_step_complete: Some(&mut checkpoint),
            ..TurnObserver::default()
        };
        match step(&deps, &cfg, &mut history, observer) {
            Ok(outcome) => {
                self.save(session, &history);
                match outcome {
                    TurnOutcome::Completed { text, .. } => TurnReply::Text(text),
                    TurnOutcome::AwaitingApproval(cp) => TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: cp.id,
                        digest: cp.digest,
                        summary: format!("Run `{}`", cp.tool_call.name),
                        min_trust: cp.min_approver_trust,
                        expires_at_ms: cp.expires_at_ms,
                    }),
                    other => TurnReply::Failed {
                        retryable: false,
                        outage: false,
                        detail: format!("{other:?}"),
                    },
                }
            }
            Err(TurnError::Model(e)) => TurnReply::Failed {
                retryable: e.is_outage(),
                outage: e.is_outage(),
                detail: e.to_string(),
            },
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        }
    }
}

impl TurnRunner for DiskCoreRunner {
    fn refusal_settled(&self, session: &str) {
        self.refusals.lock().unwrap().push(session.to_owned());
    }

    fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        if self.model.refuse_on_post_tool.load(Ordering::SeqCst) {
            req.cancel.read_note("note:helper:live");
        }
        let user = Message::user_text(req.text.clone());
        self.drive(
            &req.session_id,
            req.sender.effective,
            &req.cancel,
            |d, c, h, o| run_turn_observed(d, c, h, user, o),
        )
    }

    fn resume(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> TurnReply {
        self.resumes.fetch_add(1, Ordering::SeqCst);
        if self.crash == ResumeCrash::BeforeTool && !self.crashed.swap(true, Ordering::SeqCst) {
            panic!("simulated daemon crash before tool execution");
        }
        if self.crash == ResumeCrash::DefersBeforeTool {
            return TurnReply::Deferred;
        }
        let answer = ApprovalAnswer {
            checkpoint_id: decision.checkpoint_id.clone(),
            digest: decision.digest.clone(),
            approved: decision.approved,
            actor_trust: decision.actor_trust,
        };
        let reply = self.drive(session_id, decision.actor_trust, cancel, |d, c, h, o| {
            resume_turn_observed(d, c, h, &answer, o)
        });
        if self.crash == ResumeCrash::AfterCheckpointConsumed
            && !self.crashed.swap(true, Ordering::SeqCst)
        {
            panic!("simulated daemon crash after checkpoint consumption and before host resumed");
        }
        reply
    }
}

fn crash_after_checkpoint_consumed(how: Approve) {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let tool = Arc::new(DeployTool::default());
    let caps = Capabilities {
        composed_ui: true,
        ..Capabilities::default()
    };

    let store1 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner1 = DiskCoreRunner::new(
        store1,
        sessions.clone(),
        tool.clone(),
        clock.clone(),
        ResumeCrash::AfterCheckpointConsumed,
    );
    let first = host_on(dir.path(), &clock, runner1.clone());
    let (client, rec) = connected_with(&first, caps.clone());

    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    let card = rec.outbound.lock().unwrap()[0].composed_ui.clone().unwrap();
    let pending = first.store.list_approvals(None).unwrap();
    assert_eq!(pending.len(), 1);
    let cp_id = pending[0].id.clone();
    assert_eq!(tool.runs.load(Ordering::SeqCst), 0);

    let answer = match how {
        Approve::Button => {
            let mut press = dm("m2", "");
            press.content_blocks = vec![ContentBlock::ApprovalAnswer {
                request_id: card.actions[0].id.clone(),
                digest: card.actions[0].approval_digest.clone().unwrap(),
                decision: Decision::Granted,
            }];
            press
        }
        Approve::Typed => dm("m2", "1"),
    };
    client.send_inbound(&answer).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));

    // Prove the crash landed in the exact spent-checkpoint window: tool executed once,
    // SQLite checkpoint is genuinely gone, and `host.rs` never persisted `decisions:resumed`.
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(runner1.resumes(), 1);
    assert!(
        ApprovalStore::get(&first.store, &cp_id).unwrap().is_none(),
        "checkpoint was consumed in SQLite before the crash"
    );
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:resumed:{}", turn_key("m2")))
            .unwrap()
            .is_none(),
        "host did not persist decisions:resumed before the crash"
    );
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:resuming:{}", turn_key("m2")))
            .unwrap()
            .is_some(),
        "host persisted in-flight resuming marker before calling runner.resume"
    );
    assert_eq!(rec.texts().len(), 1, "{:?}", rec.texts());
    assert_eq!(turn(&first, "m2"), (TurnStatus::Pending, 1));

    // Full host + store restart on the same SQLite database and session history.
    stop(first, client);
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = DiskCoreRunner::new(
        store2,
        sessions,
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let second = host_on(dir.path(), &clock, runner2.clone());
    let (client, rec) = connected_with(&second, caps);
    wait_for("recovered approval turn", || {
        turn(&second, "m2").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));

    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        1,
        "approved tool executed strictly once across restart"
    );
    assert_eq!(
        runner2.resumes(),
        0,
        "recovery must never call runner.resume against a spent checkpoint"
    );
    assert_eq!(rec.texts(), vec!["Shipped: deployed v7, run 1"]);
    assert_nothing_dropped(&rec);
    assert_eq!(keys(&rec), vec![format!("out:{}:1", turn_key("m2"))]);
    assert_eq!(turn(&second, "m2"), (TurnStatus::Completed, 2));
    let replayed = host_events(&second, "decision_replayed");
    assert_eq!(replayed.len(), 1);
    assert_eq!(attr(&replayed[0], "kind"), "approval");
    assert_eq!(attr(&replayed[0], "how"), "carry_on");
    stop(second, client);
}

#[test]
fn a_refusal_survives_retirement_before_the_host_records_resume() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let tool = Arc::new(DeployTool::default());
    let runner = |crash| {
        DiskCoreRunner::new(
            ArcStore::open_bundle(dir.path()).unwrap(),
            sessions.clone(),
            tool.clone(),
            clock.clone(),
            crash,
        )
    };
    let before = runner(ResumeCrash::AfterCheckpointConsumed);
    before
        .model
        .refuse_on_post_tool
        .store(true, Ordering::SeqCst);
    let first = host_on(dir.path(), &clock, before.clone());
    let (client, rec) = connected(&first);
    first
        .store
        .record_steer(
            "note:helper:live",
            "chat-dm:c1",
            "PRIVATE_LIVE_NOTE",
            START_MS,
        )
        .unwrap();
    first
        .store
        .record_steer("note:helper:other", "chat-dm:c1", "UNRELATED", START_MS)
        .unwrap();
    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T));
    let id = first.store.list_approvals(None).unwrap()[0].id.clone();
    // Restart replays the answer's thread, not the original turn's mailbox.
    let mut answer = dm("m2", "1");
    answer.thread_id = Some("answer".into());
    client.send_inbound(&answer).unwrap();
    assert!(first.host.wait_idle(T));
    assert!(before.crashed.load(Ordering::SeqCst));
    assert!(!before.model.refuse_on_post_tool.load(Ordering::SeqCst));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    let (checkpoint, disposition) = first
        .store
        .get_approval_checkpoint_and_disposition(&id)
        .unwrap();
    assert!(checkpoint.is_none());
    assert_eq!(
        disposition,
        Some(ouro_core::turn::ApprovalDisposition::Executed)
    );
    assert_eq!(
        first.store.retired_refusal(&id).unwrap().as_deref(),
        Some("safety")
    );
    assert_eq!(
        first.store.refused_steer_read("note:helper:live").unwrap(),
        Some(true)
    );
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:resumed:{}", turn_key("m2")))
            .unwrap()
            .is_none()
    );
    assert_eq!(turn(&first, "m2"), (TurnStatus::Pending, 1));
    assert_eq!(rec.texts().len(), 1);
    stop(first, client);
    drop(before);

    let after = runner(ResumeCrash::None);
    let second = host_on(dir.path(), &clock, after.clone());
    let (client, rec) = connected(&second);
    wait_for("the approval reply is settled", || {
        turn(&second, "m2").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T));
    assert_eq!(after.resumes(), 0);
    assert_eq!(*after.refusals.lock().unwrap(), ["chat-dm:c1"]);
    assert!(
        after.model.inner.asked.lock().unwrap().is_empty(),
        "retired refusal reached the model again"
    );
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(rec.texts(), [ouro_sense_host::runner::REFUSAL_REPLY]);
    assert_eq!(second.store.list_scheduled_tasks().unwrap().len(), 1);
    assert!(second.store.turn_refused(&turn_key("m1")).unwrap());
    assert!(second.store.turn_refused(&turn_key("m2")).unwrap());
    assert_eq!(
        second.store.refused_steer_read("note:helper:live").unwrap(),
        Some(true)
    );
    assert_eq!(
        second
            .store
            .refused_steer_read("note:helper:other")
            .unwrap(),
        None
    );
    assert_eq!(
        second
            .store
            .turn_attempt(&turn_key("m1"))
            .unwrap()
            .unwrap()
            .last_error
            .as_deref(),
        Some("safety")
    );
    stop(second, client);
}

#[test]
fn a_lost_refusal_survives_a_crash_before_the_approval_answer_finishes() {
    check_lost_refusal_after_crash(false);
}

#[test]
fn a_stopped_approval_crashing_on_its_last_attempt_is_not_owed() {
    check_lost_refusal_after_crash(true);
}

fn check_lost_refusal_after_crash(last_attempt: bool) {
    for retired in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let tool = Arc::new(DeployTool::default());
        let runner = |crash| {
            DiskCoreRunner::new(
                ArcStore::open_bundle(dir.path()).unwrap(),
                dir.path().join("sessions"),
                tool.clone(),
                clock.clone(),
                crash,
            )
        };
        let before = runner(ResumeCrash::AfterCheckpointConsumed);
        let first = if last_attempt {
            host_on_with_attempts(dir.path(), &clock, before.clone(), 1)
        } else {
            host_on(dir.path(), &clock, before.clone())
        };
        let (client, rec) = connected(&first);
        client.send_inbound(&dm("m1", "ship v7")).unwrap();
        assert!(first.host.wait_idle(T));
        let id = first.store.list_approvals(None).unwrap()[0].id.clone();
        *before.model.takeover.lock().unwrap() = Some((
            ArcStore::open_bundle(dir.path()).unwrap(),
            id.clone(),
            retired,
        ));
        before
            .model
            .refuse_on_post_tool
            .store(true, Ordering::SeqCst);
        client.send_inbound(&dm("m2", "1")).unwrap();
        assert!(first.host.wait_idle(T));
        assert!(before.crashed.load(Ordering::SeqCst));
        assert!(!before.model.refuse_on_post_tool.load(Ordering::SeqCst));
        assert_eq!(rec.texts().len(), 1);
        let expected = if last_attempt {
            TurnStatus::Abandoned
        } else {
            TurnStatus::Pending
        };
        assert_eq!(turn(&first, "m2"), (expected, 1));
        assert_eq!(
            first
                .store
                .side_effect_payload(&format!("decisions:refusal_stop:{}", turn_key("m2")))
                .unwrap(),
            Some(json!({}))
        );
        let winner = first
            .store
            .get_approval_checkpoint_and_disposition(&id)
            .unwrap();
        assert_eq!(winner.0.is_none(), retired);
        assert_eq!(winner.1, retired.then_some(ApprovalDisposition::Executed));
        stop(first, client);
        drop(before);

        let after = runner(ResumeCrash::None);
        let second = host_on(dir.path(), &clock, after.clone());
        if last_attempt {
            let store = &second.store;
            assert!(store.owed_inbound(0).unwrap().is_empty());
            // This message joined the same turn, but its own question is still owed.
            let key = turn_key("m2-extra");
            let payload = json!({
                "sense_id": "chat", "key": key, "bound_approval": null,
                "params": dm("m2-extra", "STILL_OWED"),
            });
            store
                .record_inbound(
                    &InboundEvent {
                        transport: "chat-dm",
                        idempotency_key: &key,
                        payload: &payload,
                    },
                    START_MS,
                )
                .unwrap();
            store.join_turn(&turn_key("m2"), &key, START_MS).unwrap();
            store.fail_turn(&key, "abandoned with its turn", 0).unwrap();
            let owed = store.owed_in_chat("chat-dm", "c1", 0).unwrap();
            assert_eq!(owed.len(), 1);
            assert_eq!(owed[0].inbound_key, key);
        }
        let (client, rec) = connected(&second);
        wait_for("only the unrelated question may run", || {
            if last_attempt {
                !rec.texts().is_empty()
            } else {
                turn(&second, "m2").0 == TurnStatus::Completed
            }
        });
        assert!(second.host.wait_idle(T));
        assert_eq!(after.resumes(), 0);
        assert_eq!(
            second
                .store
                .get_approval_checkpoint_and_disposition(&id)
                .unwrap(),
            winner
        );
        assert!(second.store.retired_refusal(&id).unwrap().is_none());
        assert!(!second.store.turn_refused(&turn_key("m1")).unwrap());
        assert!(second.store.list_scheduled_tasks().unwrap().is_empty());
        assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
        if last_attempt {
            let asked = after.model.inner.asked.lock().unwrap();
            assert_eq!(asked.len(), 1);
            assert!(asked[0].contains("[harness: owed]"));
            assert!(asked[0].contains("  > STILL_OWED\n"));
            assert!(!asked[0].contains("  > 1\n"));
            assert_eq!(turn(&second, "m2"), (TurnStatus::Abandoned, 1));
        } else {
            assert!(after.model.inner.asked.lock().unwrap().is_empty());
            assert!(rec.texts().is_empty());
            client.send_inbound(&dm("m3", "unrelated")).unwrap();
            assert!(second.host.wait_idle(T));
        }
        assert_eq!(after.model.inner.asked.lock().unwrap().len(), 1);
        assert_eq!(rec.texts().len(), 1);
        stop(second, client);
    }
}

#[test]
fn an_unconfirmed_refusal_cannot_settle_over_the_approval_winner() {
    struct StaleRunner(ArcStore);
    impl TurnRunner for StaleRunner {
        fn run(&self, _: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
            TurnReply::NeedsApproval(deploy_prompt())
        }
        fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
            unreachable!()
        }
        fn resume_with_disposition(
            &self,
            _: &str,
            decision: &ApprovalDecision,
            _: &CancelToken,
        ) -> ResumeReply {
            self.0
                .retire_approval_with_disposition(
                    &decision.checkpoint_id,
                    ApprovalDisposition::Executed,
                )
                .unwrap();
            ResumeReply {
                reply: TurnReply::Refused {
                    reason: "safety".into(),
                    already_sent: false,
                },
                disposition: None,
                checkpoint_retired: false,
                checkpoint_unknown: false,
                checkpoint_already_claimed: false,
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let runner = Arc::new(StaleRunner(ArcStore::open_bundle(dir.path()).unwrap()));
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);
    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), 1);
    assert_eq!(
        rig.store.approval_disposition("cp1").unwrap(),
        Some(ApprovalDisposition::Executed)
    );
    assert!(!rig.store.turn_refused(&turn_key("m1")).unwrap());
    assert!(!rig.store.turn_refused(&turn_key("m2")).unwrap());
    assert_eq!(turn(&rig, "m2"), (TurnStatus::Completed, 1));
    assert!(
        rig.store
            .side_effect_payload(&format!("decisions:refusal_stop:{}", turn_key("m2")))
            .unwrap()
            .is_some()
    );
    assert!(
        rig.store
            .side_effect_payload(&format!("decisions:resumed:{}", turn_key("m2")))
            .unwrap()
            .is_none()
    );
    assert!(rig.store.list_scheduled_tasks().unwrap().is_empty());
    assert!(host_events(&rig, "recovery_turn").is_empty());
    assert!(
        host_events(&rig, "alert")
            .iter()
            .any(|e| attr(e, "kind") == "refusal_retirement_unconfirmed")
    );
    stop(rig, client);
}

#[test]
fn a_crash_after_checkpoint_consumption_before_host_records_resumed_carries_on_once() {
    crash_after_checkpoint_consumed(Approve::Button);
}

#[test]
fn a_typed_approval_crash_after_checkpoint_consumption_carries_on_once() {
    crash_after_checkpoint_consumed(Approve::Typed);
}

#[test]
fn a_crash_during_post_tool_model_call_recovers_from_executed_checkpoint_without_rerunning_tool() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let tool = Arc::new(DeployTool::default());

    let store1 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner1 = DiskCoreRunner::new(
        store1,
        sessions.clone(),
        tool.clone(),
        clock.clone(),
        ResumeCrash::DuringPostToolModel,
    );
    let first = host_on(dir.path(), &clock, runner1.clone());
    let (client, rec) = connected(&first);

    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    let cp_id = first.store.list_approvals(None).unwrap()[0].id.clone();

    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));

    // Tool ran once, checkpoint transitioned to Executed in SQLite, and host never reached resumed.
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    let cp = ApprovalStore::get(&first.store, &cp_id)
        .unwrap()
        .expect("checkpoint remains persisted in SQLite while drive is in flight");
    assert!(
        matches!(cp.stage, ApprovalStage::Executed { approved: true, .. }),
        "expected Executed stage, got {:?}",
        cp.stage
    );
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:resumed:{}", turn_key("m2")))
            .unwrap()
            .is_none()
    );
    assert_eq!(rec.texts().len(), 1, "{:?}", rec.texts());
    assert_eq!(turn(&first, "m2"), (TurnStatus::Pending, 1));

    // Full host + store restart; recovery resumes from the Executed checkpoint without rerunning.
    stop(first, client);
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = DiskCoreRunner::new(
        store2,
        sessions,
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let second = host_on(dir.path(), &clock, runner2.clone());
    let (client, rec) = connected(&second);
    wait_for("recovered executed checkpoint turn", || {
        turn(&second, "m2").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));

    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        1,
        "executed tool must not run a second time on recovery"
    );
    assert_eq!(runner2.resumes(), 1);
    assert!(
        ApprovalStore::get(&second.store, &cp_id).unwrap().is_none(),
        "checkpoint is removed once recovery completes"
    );
    assert_eq!(rec.texts(), vec!["Shipped: deployed v7, run 1"]);
    assert_nothing_dropped(&rec);
    assert_eq!(keys(&rec), vec![format!("out:{}:1", turn_key("m2"))]);
    assert_eq!(turn(&second, "m2"), (TurnStatus::Completed, 2));
    stop(second, client);
}

#[test]
fn an_answer_put_back_as_the_daemon_stops_is_applied_by_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let tool = Arc::new(DeployTool::default());
    let start = |crash| {
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let sessions = dir.path().join("sessions");
        let runner = DiskCoreRunner::new(store, sessions, tool.clone(), clock.clone(), crash);
        let rig = host_on(dir.path(), &clock, runner);
        let (client, rec) = connected(&rig);
        (rig, client, rec)
    };
    let (first, client, rec) = start(ResumeCrash::DefersBeforeTool);
    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(rec.texts().len(), 1, "{:?}", rec.texts());
    assert_eq!(turn(&first, "m2"), (TurnStatus::Pending, 0));
    stop(first, client);

    let (second, client, rec) = start(ResumeCrash::None);
    wait_for("the answer that was put back", || {
        turn(&second, "m2").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(rec.texts(), vec!["Shipped: deployed v7, run 1"]);
    stop(second, client);
}

#[test]
fn a_crash_before_tool_execution_resumes_and_executes_approved_tool_once() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let tool = Arc::new(DeployTool::default());

    let store1 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner1 = DiskCoreRunner::new(
        store1,
        sessions.clone(),
        tool.clone(),
        clock.clone(),
        ResumeCrash::BeforeTool,
    );
    let first = host_on(dir.path(), &clock, runner1.clone());
    let (client, rec) = connected(&first);

    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    let cp_id = first.store.list_approvals(None).unwrap()[0].id.clone();

    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));

    assert_eq!(tool.runs.load(Ordering::SeqCst), 0);
    let cp = ApprovalStore::get(&first.store, &cp_id)
        .unwrap()
        .expect("checkpoint stays Pending when crash happens before tool execution");
    assert!(cp.stage.is_pending());
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:resuming:{}", turn_key("m2")))
            .unwrap()
            .is_some()
    );
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:resumed:{}", turn_key("m2")))
            .unwrap()
            .is_none()
    );
    assert_eq!(rec.texts().len(), 1, "{:?}", rec.texts());
    assert_eq!(turn(&first, "m2"), (TurnStatus::Pending, 1));

    // Full restart: checkpoint is still Pending, so recovery runs the approved tool once.
    stop(first, client);
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = DiskCoreRunner::new(
        store2,
        sessions,
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let second = host_on(dir.path(), &clock, runner2.clone());
    let (client, rec) = connected(&second);
    wait_for("recovered pre-tool turn", || {
        turn(&second, "m2").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));

    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        1,
        "approved tool executes exactly once after pre-tool crash"
    );
    assert_eq!(runner2.resumes(), 1);
    assert!(ApprovalStore::get(&second.store, &cp_id).unwrap().is_none());
    assert_eq!(rec.texts(), vec!["Shipped: deployed v7, run 1"]);
    assert_nothing_dropped(&rec);
    assert_eq!(keys(&rec), vec![format!("out:{}:1", turn_key("m2"))]);
    assert_eq!(turn(&second, "m2"), (TurnStatus::Completed, 2));
    stop(second, client);
}

struct OtherCopy(ArcStore);

impl Copies for OtherCopy {
    fn alone(&self) -> bool {
        false
    }

    fn done(&self, key: &str) -> bool {
        self.0
            .turn_attempt(ouro_arc::answers(key))
            .unwrap()
            .is_some_and(|turn| turn.status == TurnStatus::Completed)
    }

    fn given(&self, key: &str) -> Say {
        if self.done(key) { Say::Done } else { Say::Act }
    }

    fn say(&self, key: &str, _: &str, _: &str, _: Option<&str>) -> Say {
        self.given(key)
    }

    fn nobody_on(&self, _: &str, _: u64) -> bool {
        true
    }
}

#[test]
fn an_approved_call_replays_when_another_copy_answers_the_same_text() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let tool = Arc::new(DeployTool::default());

    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let runner = DiskCoreRunner::new(
        store,
        sessions.clone(),
        tool.clone(),
        clock.clone(),
        ResumeCrash::BeforeTool,
    );
    let first = imessage_host_on(dir.path(), &clock, runner);
    let (client, _) = connected_imessage(&first);
    client.send_inbound(&imessage_dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    client.send_inbound(&imessage_dm("m2", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 0);
    assert_eq!(imessage_turn(&first, "m2"), (TurnStatus::Pending, 1));
    let first_store = first.store.clone();
    let decision = first_store
        .side_effect_payload("decisions:turn:imessage:imessage:m2")
        .unwrap()
        .unwrap();
    assert_eq!(decision["kind"], "approval");
    assert_eq!(decision["approved"], true);
    stop(first, client);

    let other_dir = tempfile::tempdir().unwrap();
    let other = imessage_host_on(other_dir.path(), &clock, echo_runner());
    other
        .host
        .set_copies(Arc::new(OtherCopy(first_store.clone())));
    let (other_client, other_rec) = connected_imessage(&other);
    other_client.send_inbound(&imessage_dm("m2", "1")).unwrap();
    wait_for("second copy's approval-text reply", || {
        imessage_turn(&other, "m2").0 == TurnStatus::Completed
    });
    assert!(other.host.wait_idle(T), "{}", idle_report(&other));
    other_client
        .send_inbound(&imessage_dm("m3", "ordinary message"))
        .unwrap();
    wait_for("second copy's ordinary reply", || {
        imessage_turn(&other, "m3").0 == TurnStatus::Completed
    });
    assert!(other.host.wait_idle(T), "{}", idle_report(&other));
    assert_eq!(other_rec.texts(), ["echo: 1", "echo: ordinary message"]);
    assert_eq!(imessage_turn(&other, "m2"), (TurnStatus::Completed, 1));
    assert_eq!(imessage_turn(&other, "m3"), (TurnStatus::Completed, 1));
    assert!(
        other
            .store
            .side_effect_payload("decisions:turn:imessage:imessage:m2")
            .unwrap()
            .is_none()
    );
    assert_eq!(tool.runs.load(Ordering::SeqCst), 0);

    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let runner = DiskCoreRunner::new(
        store,
        sessions,
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let recovered = imessage_host_on(dir.path(), &clock, runner.clone());
    recovered
        .host
        .set_copies(Arc::new(OtherCopy(other.store.clone())));
    let (client, rec) = connected_imessage(&recovered);
    client
        .send_inbound(&imessage_dm("m3", "ordinary message"))
        .unwrap();
    wait_for("recovered approval", || {
        imessage_turn(&recovered, "m2").0 == TurnStatus::Completed
    });
    wait_for("recovered copy's ordinary duplicate", || {
        imessage_turn(&recovered, "m3").0 == TurnStatus::Completed
    });
    assert!(recovered.host.wait_idle(T), "{}", idle_report(&recovered));

    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(runner.resumes(), 1);
    assert_eq!(rec.texts(), ["Shipped: deployed v7, run 1"]);
    assert_eq!(imessage_turn(&recovered, "m2"), (TurnStatus::Completed, 2));
    assert_eq!(imessage_turn(&recovered, "m3"), (TurnStatus::Completed, 0));
    client.send_inbound(&imessage_dm("m2", "1")).unwrap();
    assert!(recovered.host.wait_idle(T), "{}", idle_report(&recovered));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(rec.texts(), ["Shipped: deployed v7, run 1"]);
    stop(recovered, client);
    stop(other, other_client);
}

#[test]
fn an_ordinary_duplicate_is_answered_by_one_copy_only() {
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let first = imessage_host_on(first_dir.path(), &clock, echo_runner());
    let second = imessage_host_on(second_dir.path(), &clock, echo_runner());
    first
        .host
        .set_copies(Arc::new(OtherCopy(second.store.clone())));
    second
        .host
        .set_copies(Arc::new(OtherCopy(first.store.clone())));
    let (client, rec) = connected_imessage(&first);
    let (other_client, other_rec) = connected_imessage(&second);
    client.send_inbound(&imessage_dm("m1", "hello")).unwrap();
    wait_for("first copy's ordinary reply", || {
        imessage_turn(&first, "m1").0 == TurnStatus::Completed
    });
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    other_client
        .send_inbound(&imessage_dm("m1", "hello"))
        .unwrap();
    wait_for("ordinary duplicate settled", || {
        imessage_turn(&second, "m1").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(rec.texts(), ["echo: hello"]);
    assert!(other_rec.texts().is_empty());
    assert_eq!(imessage_turn(&first, "m1"), (TurnStatus::Completed, 1));
    assert_eq!(imessage_turn(&second, "m1"), (TurnStatus::Completed, 0));
    stop(first, client);
    stop(second, other_client);
}

#[test]
fn an_unreadable_decision_keeps_a_copy_pending_without_execution() {
    let dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let other = imessage_host_on(other_dir.path(), &clock, echo_runner());
    let (other_client, other_rec) = connected_imessage(&other);
    other_client.send_inbound(&imessage_dm("m1", "1")).unwrap();
    assert!(other.host.wait_idle(T), "{}", idle_report(&other));
    assert_eq!(imessage_turn(&other, "m1"), (TurnStatus::Completed, 1));
    assert_eq!(other_rec.texts(), ["echo: 1"]);

    let store = ArcStore::open_bundle(dir.path()).unwrap();
    store
        .save_side_effect_payload(
            "decisions:turn:imessage:imessage:m1",
            &json!({"kind": "approval"}),
        )
        .unwrap();
    let tool = Arc::new(DeployTool::default());
    let runner = DiskCoreRunner::new(
        store,
        dir.path().join("sessions"),
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let rig = imessage_host_on(dir.path(), &clock, runner.clone());
    rig.host
        .set_copies(Arc::new(OtherCopy(other.store.clone())));
    let (client, rec) = connected_imessage(&rig);
    client.send_inbound(&imessage_dm("m1", "1")).unwrap();
    wait_for("uncertain copy decision reported", || {
        host_events(&rig, "decision_store_failed")
            .iter()
            .any(|e| attr(e, "step") == "copy_replay")
    });
    assert_eq!(imessage_turn(&rig, "m1"), (TurnStatus::Pending, 0));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 0);
    assert_eq!(runner.resumes(), 0);
    assert!(rec.texts().is_empty());
    assert!(host_events(&rig, "answered_by_another_copy").is_empty());
    stop(rig, client);
    stop(other, other_client);
}

struct UnreadableAfterAdmission {
    store: ArcStore,
    checks: AtomicUsize,
    after: usize,
}

impl Copies for UnreadableAfterAdmission {
    fn alone(&self) -> bool {
        false
    }

    fn done(&self, key: &str) -> bool {
        if self.checks.fetch_add(1, Ordering::SeqCst) < self.after {
            return false;
        }
        self.store
            .save_side_effect_payload(
                &format!("decisions:turn:{key}"),
                &json!({"kind": "approval"}),
            )
            .unwrap();
        true
    }

    fn given(&self, _: &str) -> Say {
        Say::Act
    }

    fn say(&self, _: &str, _: &str, _: &str, _: Option<&str>) -> Say {
        Say::Act
    }

    fn nobody_on(&self, _: &str, _: u64) -> bool {
        true
    }
}

#[test]
fn an_unreadable_decision_during_refusal_or_approval_delivery_stays_pending() {
    for (approval, text, after) in [
        (false, "ship v7", 0),
        (true, "ship v7", 1),
        (false, "/pause", 0),
        (false, "/pause", 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let call = ToolCall {
            id: "call-race".into(),
            name: "deploy".into(),
            input: json!({"release": "v7".repeat(2_000)}),
        };
        let cp = ApprovalCheckpoint::new(
            &SeqRng::default(),
            "testagent",
            "imessage:c1",
            &call,
            START_MS,
            15 * 60 * 1000,
            0,
            Vec::new(),
        );
        store.put(&cp).unwrap();
        let prompt = ApprovalPrompt {
            checkpoint_id: cp.id.clone(),
            digest: cp.digest.clone(),
            ..deploy_prompt()
        };
        let runner = FnRunner::new(move |_, _| {
            if approval {
                TurnReply::NeedsApproval(prompt.clone())
            } else {
                TurnReply::Refused {
                    reason: "model refused the request".into(),
                    already_sent: false,
                }
            }
        });
        let rig = imessage_host_on(dir.path(), &clock, runner);
        rig.host.set_copies(Arc::new(UnreadableAfterAdmission {
            store,
            checks: AtomicUsize::new(0),
            after,
        }));
        let (client, rec) = connected_imessage(&rig);
        client.send_inbound(&imessage_dm("m1", text)).unwrap();
        wait_for("decision became unreadable during reply", || {
            host_events(&rig, "decision_store_failed")
                .iter()
                .any(|e| attr(e, "step") == "copy_replay")
        });
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        assert_eq!(imessage_turn(&rig, "m1").0, TurnStatus::Pending);
        assert!(!rig.store.turn_refused("imessage:imessage:m1").unwrap());
        assert!(rec.texts().is_empty(), "{:?}", rec.texts());
        assert!(
            host_events(&rig, "decision_store_failed")
                .iter()
                .any(|e| attr(e, "step") == "copy_replay")
        );
        assert!(
            rig.store
                .get_side_effect("out:imessage:imessage:m1:1")
                .unwrap()
                .is_none()
        );
        stop(rig, client);
    }
}

fn host_on_with_attempts(
    dir: &Path,
    clock: &Arc<ManualClock>,
    runner: Arc<dyn TurnRunner>,
    max_turn_attempts: u32,
) -> Rig {
    std::fs::create_dir_all(dir.join("staging")).unwrap();
    let store = ArcStore::open_bundle(dir).unwrap();
    let mut cfg = config(dir);
    cfg.outage_replay.tick = None;
    cfg.max_turn_attempts = max_turn_attempts;
    let sink = Arc::new(MemorySink::default());
    let probe = Arc::new(Probe::new());
    let host = Host::new(HostParts {
        config: cfg,
        store: store.clone(),
        friends: Arc::new(StaticFriends(vec![owner_friend(
            "alice",
            Trust::Family,
            "chat-dm",
            "alice-ext",
        )])),
        runner: probed(runner, &probe),
        clock: clock.clone(),
        telemetry: sink.clone(),
    });
    watch(&sink, probe);
    Rig {
        dir: tempfile::tempdir().unwrap(),
        host,
        store,
        sink,
    }
}

// ---- Defect 2: ingress-time (checkpoint_id, digest) binding for queued typed replies -------

struct ChainModel {
    hold_on: Mutex<Option<String>>,
    entered: (Mutex<bool>, std::sync::Condvar),
    release: (Mutex<bool>, std::sync::Condvar),
}

impl ChainModel {
    fn new(hold_on: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            hold_on: Mutex::new(hold_on.map(str::to_string)),
            entered: (Mutex::new(false), std::sync::Condvar::new()),
            release: (Mutex::new(false), std::sync::Condvar::new()),
        })
    }

    fn signal_and_wait_hold(&self) {
        {
            let (m, cv) = &self.entered;
            *m.lock().unwrap() = true;
            cv.notify_all();
        }
        let (m, cv) = &self.release;
        let mut g = m.lock().unwrap();
        while !*g {
            g = cv.wait(g).unwrap();
        }
    }

    fn wait_entered(&self) {
        let (m, cv) = &self.entered;
        let mut g = m.lock().unwrap();
        while !*g {
            g = cv.wait(g).unwrap();
        }
    }

    fn release(&self) {
        let (m, cv) = &self.release;
        *m.lock().unwrap() = true;
        cv.notify_all();
    }
}

impl ModelExecutor for ChainModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let newest = request
            .messages
            .last()
            .map(Message::text)
            .unwrap_or_default();
        let should_hold = self
            .hold_on
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|prefix| newest.starts_with(prefix));
        if should_hold {
            self.signal_and_wait_hold();
        }
        let has_a = request.messages.iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, Block::ToolResult { tool_use_id, .. } if tool_use_id == "call-a"),
            )
        });
        let has_b = request.messages.iter().any(|m| {
            m.content.iter().any(
                |b| matches!(b, Block::ToolResult { tool_use_id, .. } if tool_use_id == "call-b"),
            )
        });
        let events = if has_b {
            vec![
                Ok(ModelEvent::TextDelta(
                    "chain complete: A and B deployed".into(),
                )),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        } else if has_a {
            vec![
                Ok(ModelEvent::Block(Block::tool_use(
                    "call-b",
                    "deploy_b",
                    json!({"step": "b"}),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        } else if newest.starts_with("ship") {
            vec![
                Ok(ModelEvent::Block(Block::tool_use(
                    "call-a",
                    "deploy_a",
                    json!({"step": "a"}),
                ))),
                Ok(ModelEvent::Stop(StopReason::ToolUse)),
            ]
        } else {
            vec![
                Ok(ModelEvent::TextDelta(format!("unexpected: {newest}"))),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ]
        };
        Ok(Box::new(events.into_iter()))
    }
}

#[derive(Default)]
struct ChainTools {
    a_runs: AtomicUsize,
    b_runs: AtomicUsize,
}

impl ToolExecutor for ChainTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("deploy_a", "Deploy step A", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true),
            ToolDescriptor::new("deploy_b", "Deploy step B", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if !ctx.approved {
            return ToolOutcome::error("refused: not approved");
        }
        match call.name.as_str() {
            "deploy_a" => {
                let n = self.a_runs.fetch_add(1, Ordering::SeqCst) + 1;
                ToolOutcome::ok(format!("a-run-{n}"))
            }
            "deploy_b" => {
                let n = self.b_runs.fetch_add(1, Ordering::SeqCst) + 1;
                ToolOutcome::ok(format!("b-run-{n}"))
            }
            other => ToolOutcome::error(format!("unknown tool {other}")),
        }
    }
}

struct ChainDiskRunner {
    store: ArcStore,
    sessions_dir: PathBuf,
    model: Arc<ChainModel>,
    tools: Arc<ChainTools>,
    clock: Arc<ManualClock>,
    rng: SeqRng,
    crash_after_successor_missing_m2: AtomicBool,
    crash_dual_checkpoint_missing_m2: AtomicBool,
}

impl ChainDiskRunner {
    fn new(
        store: ArcStore,
        sessions_dir: PathBuf,
        model: Arc<ChainModel>,
        tools: Arc<ChainTools>,
        clock: Arc<ManualClock>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            sessions_dir,
            model,
            tools,
            clock,
            rng: SeqRng::default(),
            crash_after_successor_missing_m2: AtomicBool::new(false),
            crash_dual_checkpoint_missing_m2: AtomicBool::new(false),
        })
    }

    fn history_path(&self, session: &str) -> PathBuf {
        let safe: String = session
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.sessions_dir.join(format!("{safe}.json"))
    }

    fn load(&self, session: &str) -> Vec<Message> {
        std::fs::read_to_string(self.history_path(session))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn save(&self, session: &str, history: &[Message]) {
        std::fs::create_dir_all(&self.sessions_dir).unwrap();
        let body = serde_json::to_string(history).unwrap();
        std::fs::write(self.history_path(session), body).unwrap();
    }
}

impl TurnRunner for ChainDiskRunner {
    fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        if req.text == "hold" {
            // Hold the conversation worker without mutating session history so queued replies
            // arrive deterministically while the pending approval card remains open.
            self.model.signal_and_wait_hold();
            return TurnReply::Silent;
        }
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let redactor = SecretRedactor::new();
        let deps = TurnDeps {
            model: self.model.as_ref(),
            tools: self.tools.as_ref(),
            hooks: &hooks,
            policy: &policy,
            approvals: &self.store,
            telemetry: &NullSink,
            redactor: &redactor,
            clock: self.clock.as_ref(),
            rng: &self.rng,
            cancel: &req.cancel,
        };
        let mut cfg = TurnConfig::new("testagent", &req.session_id, "outward", "test-model");
        cfg.trust = req.sender.effective;
        let mut history = self.load(&req.session_id);
        let mut checkpoint = |h: &[Message]| self.save(&req.session_id, h);
        let observer = TurnObserver {
            on_step_complete: Some(&mut checkpoint),
            ..TurnObserver::default()
        };
        match run_turn_observed(
            &deps,
            &cfg,
            &mut history,
            Message::user_text(req.text.clone()),
            observer,
        ) {
            Ok(outcome) => {
                self.save(&req.session_id, &history);
                match outcome {
                    TurnOutcome::Completed { text, .. } => TurnReply::Text(text),
                    TurnOutcome::AwaitingApproval(cp) => TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: cp.id,
                        digest: cp.digest,
                        summary: format!("Run `{}`", cp.tool_call.name),
                        min_trust: cp.min_approver_trust,
                        expires_at_ms: cp.expires_at_ms,
                    }),
                    other => TurnReply::Failed {
                        retryable: false,
                        outage: false,
                        detail: format!("{other:?}"),
                    },
                }
            }
            Err(TurnError::Model(e)) => TurnReply::Failed {
                retryable: e.is_outage(),
                outage: e.is_outage(),
                detail: e.to_string(),
            },
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        }
    }

    fn resume(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> TurnReply {
        self.resume_with_disposition(session_id, decision, cancel)
            .reply
    }

    fn resume_with_disposition(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> ResumeReply {
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let redactor = SecretRedactor::new();
        let deps = TurnDeps {
            model: self.model.as_ref(),
            tools: self.tools.as_ref(),
            hooks: &hooks,
            policy: &policy,
            approvals: &self.store,
            telemetry: &NullSink,
            redactor: &redactor,
            clock: self.clock.as_ref(),
            rng: &self.rng,
            cancel,
        };
        let mut cfg = TurnConfig::new("testagent", session_id, "outward", "test-model");
        cfg.trust = decision.actor_trust;
        let answer = ApprovalAnswer {
            checkpoint_id: decision.checkpoint_id.clone(),
            digest: decision.digest.clone(),
            approved: decision.approved,
            actor_trust: decision.actor_trust,
        };
        let pred_snapshot = ApprovalStore::get(&self.store, &decision.checkpoint_id).unwrap();
        let mut history = self.load(session_id);
        let mut commit = |h: &[Message],
                          _fence: Option<&HistoryOwnershipFence>|
         -> Result<(), HistoryCommitError> {
            self.save(session_id, h);
            Ok(())
        };
        let report = resume_turn_durable(
            &deps,
            &cfg,
            &mut history,
            &answer,
            TurnObserver::default(),
            Some(&mut commit),
        );
        if matches!(report.result, Ok(TurnOutcome::AwaitingApproval(_))) {
            if self
                .crash_dual_checkpoint_missing_m2
                .swap(false, Ordering::SeqCst)
            {
                if let Some(mut pred) = pred_snapshot {
                    let results_a = history[history.len() - 2].content.clone();
                    pred.stage = ApprovalStage::executed_unowned(
                        true,
                        results_a,
                        false,
                        Some(ApprovalDisposition::Executed),
                    );
                    self.store.put(&pred).unwrap();
                }
                self.save(session_id, &history[..history.len() - 1]);
                panic!("simulated dual-checkpoint crash before retiring predecessor and saving M2");
            }
            if self
                .crash_after_successor_missing_m2
                .swap(false, Ordering::SeqCst)
            {
                self.save(session_id, &history[..history.len() - 1]);
                panic!("simulated crash after retiring predecessor A and before daemon saved M2");
            }
        }
        let checkpoint_unknown = matches!(
            report.result,
            Err(TurnError::Approval(ApprovalError::Unknown(_)))
        );
        let checkpoint_already_claimed = matches!(
            report.result,
            Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
        );
        let reply = match report.result {
            Ok(outcome) => {
                self.save(session_id, &history);
                match outcome {
                    TurnOutcome::Completed { text, .. } => TurnReply::Text(text),
                    TurnOutcome::AwaitingApproval(cp) => TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: cp.id,
                        digest: cp.digest,
                        summary: format!("Run `{}`", cp.tool_call.name),
                        min_trust: cp.min_approver_trust,
                        expires_at_ms: cp.expires_at_ms,
                    }),
                    other => TurnReply::Failed {
                        retryable: false,
                        outage: false,
                        detail: format!("{other:?}"),
                    },
                }
            }
            Err(TurnError::Model(e)) => TurnReply::Failed {
                retryable: e.is_outage(),
                outage: e.is_outage(),
                detail: e.to_string(),
            },
            Err(TurnError::HistoryPersist(detail)) => TurnReply::Failed {
                retryable: true,
                outage: false,
                detail,
            },
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        };
        ResumeReply {
            reply,
            disposition: report.disposition,
            checkpoint_retired: report.checkpoint_retired,
            checkpoint_unknown,
            checkpoint_already_claimed,
        }
    }
}

#[test]
fn queued_duplicate_typed_approval_replies_never_approve_successor_card() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let model = ChainModel::new(None);
    let tools = Arc::new(ChainTools::default());
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let runner = ChainDiskRunner::new(store, sessions, model.clone(), tools.clone(), clock.clone());
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);

    client.send_inbound(&dm("m1", "ship chain")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts().len(), 1);
    assert!(
        rec.texts()[0].contains("Run `deploy_a`"),
        "{:?}",
        rec.texts()
    );
    let cp_a_id = rig.store.list_approvals(None).unwrap()[0].id.clone();

    // Hold the worker without mutating history while Card A stays open, then queue TWO `"1"` replies.
    client.send_inbound(&dm("m-hold", "hold")).unwrap();
    model.wait_entered();
    client.send_inbound(&dm("m2", "1")).unwrap();
    client.send_inbound(&dm("m3", "1")).unwrap();
    model.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

    assert_eq!(
        tools.a_runs.load(Ordering::SeqCst),
        1,
        "approval A must execute once"
    );
    assert_eq!(
        tools.b_runs.load(Ordering::SeqCst),
        0,
        "stale queued \"1\" sent while A was open must NEVER approve successor B"
    );
    let remaining = rig.store.list_approvals(None).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_ne!(remaining[0].id, cp_a_id);
    assert_eq!(remaining[0].tool_call.name, "deploy_b");
    assert!(remaining[0].stage.is_pending());
    let texts = rec.texts();
    assert!(
        texts.iter().any(|t| t.contains("Run `deploy_b`")),
        "successor Card B was delivered: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("newer approval card appeared after your message was sent")),
        "stale second \"1\" received a clear refusal notice: {texts:?}"
    );
    assert_eq!(host_events(&rig, "approval_binding_mismatch").len(), 1);

    // A fresh `"1"` sent AFTER Card B is open approves B cleanly.
    client.send_inbound(&dm("m4", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(tools.a_runs.load(Ordering::SeqCst), 1);
    assert_eq!(tools.b_runs.load(Ordering::SeqCst), 1);
    assert!(rig.store.list_approvals(None).unwrap().is_empty());
    assert_eq!(
        rec.texts().last().unwrap(),
        "chain complete: A and B deployed"
    );
    stop(rig, client);
}

#[test]
fn typed_reply_sent_before_any_approval_card_existed_never_approves_later_card() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let model = ChainModel::new(Some("ship"));
    let tools = Arc::new(ChainTools::default());
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let runner = ChainDiskRunner::new(store, sessions, model.clone(), tools.clone(), clock.clone());
    let rig = host_on(dir.path(), &clock, runner);
    let (client, rec) = connected(&rig);

    client.send_inbound(&dm("m1", "ship chain")).unwrap();
    model.wait_entered();
    // Marked to queue, the "1" waits behind the turn that goes on to open Card A.
    let mut one = dm("m2", "1");
    one.transport_meta = json!({"mode": QUEUE_MODE});
    client.send_inbound(&one).unwrap();
    model.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

    assert_eq!(
        tools.a_runs.load(Ordering::SeqCst),
        0,
        "a \"1\" sent before Card A existed must never approve Card A"
    );
    let remaining = rig.store.list_approvals(None).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].tool_call.name, "deploy_a");
    assert!(remaining[0].stage.is_pending());
    assert!(
        rec.texts()
            .iter()
            .any(|t| t.contains("newer approval card appeared after your message was sent")),
        "{:?}",
        rec.texts()
    );
    stop(rig, client);
}

#[test]
fn typed_reply_that_steers_before_any_card_existed_approves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let model = ChainModel::new(Some("ship"));
    let tools = Arc::new(ChainTools::default());
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let runner = ChainDiskRunner::new(store, sessions, model.clone(), tools.clone(), clock.clone());
    let rig = host_on(dir.path(), &clock, runner);
    let (client, _rec) = connected(&rig);

    client.send_inbound(&dm("m1", "ship chain")).unwrap();
    model.wait_entered();
    // With no mode, the "1" reaches the running turn as the person's words, before its
    // consequential step. That turn asks for approval, so the "1" then gets an answer of its
    // own: it can't approve a card opened after it.
    client.send_inbound(&dm("m2", "1")).unwrap();
    assert_eq!(host_events(&rig, "turn_steered").len(), 1);
    model.release();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

    assert_eq!(tools.a_runs.load(Ordering::SeqCst), 0);
    assert_eq!(tools.b_runs.load(Ordering::SeqCst), 0);
    let remaining = rig.store.list_approvals(None).unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].stage.is_pending());
    assert_eq!(host_events(&rig, "approval_binding_mismatch").len(), 1);
    stop(rig, client);
}

// ---- Defect 3: successor history durability & dual-checkpoint crash recovery ---------------

fn run_successor_crash_recovery(dual_checkpoint: bool) {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let model = ChainModel::new(None);
    let tools = Arc::new(ChainTools::default());

    let store1 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner1 = ChainDiskRunner::new(
        store1,
        sessions.clone(),
        model.clone(),
        tools.clone(),
        clock.clone(),
    );
    if dual_checkpoint {
        runner1
            .crash_dual_checkpoint_missing_m2
            .store(true, Ordering::SeqCst);
    } else {
        runner1
            .crash_after_successor_missing_m2
            .store(true, Ordering::SeqCst);
    }
    let first = host_on(dir.path(), &clock, runner1.clone());
    let (client, _rec) = connected(&first);

    client.send_inbound(&dm("m1", "ship chain")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    let cp_a_id = first.store.list_approvals(None).unwrap()[0].id.clone();

    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(tools.a_runs.load(Ordering::SeqCst), 1);
    assert_eq!(tools.b_runs.load(Ordering::SeqCst), 0);
    let stored_after_crash = first.store.list_approvals(None).unwrap();
    if dual_checkpoint {
        assert_eq!(
            stored_after_crash.len(),
            2,
            "both predecessor A and successor B exist on disk after dual-checkpoint crash"
        );
    } else {
        assert_eq!(stored_after_crash.len(), 1);
        assert_ne!(stored_after_crash[0].id, cp_a_id);
    }
    let pre_restart_history = runner1.load("chat-dm:c1");
    assert!(
        !pre_restart_history.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, Block::ToolUse { id, .. } if id == "call-b"))
        }),
        "simulated crash must leave on-disk history without M2"
    );

    stop(first, client);
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = ChainDiskRunner::new(store2, sessions, model, tools.clone(), clock.clone());
    let second = host_on(dir.path(), &clock, runner2.clone());
    let (client, rec) = connected(&second);
    wait_for("recovered successor card", || {
        turn(&second, "m2").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));

    assert_eq!(tools.a_runs.load(Ordering::SeqCst), 1, "A never re-runs");
    assert!(
        ApprovalStore::get(&second.store, &cp_a_id)
            .unwrap()
            .is_none(),
        "predecessor A is retired on recovery"
    );
    assert!(
        rec.texts().iter().any(|t| t.contains("Run `deploy_b`")),
        "successor Card B was delivered after restart: {:?}",
        rec.texts()
    );

    client.send_inbound(&dm("m3", "1")).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(tools.a_runs.load(Ordering::SeqCst), 1);
    assert_eq!(tools.b_runs.load(Ordering::SeqCst), 1);
    assert!(second.store.list_approvals(None).unwrap().is_empty());
    assert_eq!(
        rec.texts().last().unwrap(),
        "chain complete: A and B deployed"
    );
    assert_nothing_dropped(&rec);

    let final_history = runner2.load("chat-dm:c1");
    let m2_count = final_history
        .iter()
        .filter(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, Block::ToolUse { id, .. } if id == "call-b"))
        })
        .count();
    assert_eq!(
        m2_count, 1,
        "M2 must be restored cleanly without duplication"
    );
    stop(second, client);
}

#[test]
fn successor_approval_survives_crash_before_daemon_history_save() {
    run_successor_crash_recovery(false);
}

#[test]
fn successor_approval_survives_dual_checkpoint_crash_before_predecessor_retirement() {
    run_successor_crash_recovery(true);
}

// ---- Defect 4: truthful InterruptedUnknown on outage replay & history-save retention -------

struct CrashInToolDeploy {
    runs: AtomicUsize,
    crash_first: AtomicBool,
}

impl ToolExecutor for CrashInToolDeploy {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("deploy", "Deploy a release", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if !ctx.approved {
            return ToolOutcome::error("refused: not approved");
        }
        let n = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        if self.crash_first.swap(false, Ordering::SeqCst) {
            panic!("simulated crash mid-tool while Executing");
        }
        let release = call.input["release"].as_str().unwrap_or("unknown");
        ToolOutcome::ok(format!("deployed {release}, run {n}"))
    }
}

struct TruthfulDiskRunner {
    store: ArcStore,
    sessions_dir: PathBuf,
    model: Arc<ShipModel>,
    tool: Arc<CrashInToolDeploy>,
    clock: Arc<ManualClock>,
    rng: SeqRng,
    fail_history_save: AtomicBool,
}

impl TruthfulDiskRunner {
    fn history_path(&self, session: &str) -> PathBuf {
        let safe: String = session
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.sessions_dir.join(format!("{safe}.json"))
    }

    fn load(&self, session: &str) -> Vec<Message> {
        std::fs::read_to_string(self.history_path(session))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn save(&self, session: &str, history: &[Message]) -> Result<(), String> {
        if self.fail_history_save.load(Ordering::SeqCst) {
            return Err("simulated disk write failure".into());
        }
        std::fs::create_dir_all(&self.sessions_dir).map_err(|e| e.to_string())?;
        let body = serde_json::to_string(history).map_err(|e| e.to_string())?;
        std::fs::write(self.history_path(session), body).map_err(|e| e.to_string())
    }
}

impl TurnRunner for TruthfulDiskRunner {
    fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let redactor = SecretRedactor::new();
        let deps = TurnDeps {
            model: self.model.as_ref(),
            tools: self.tool.as_ref(),
            hooks: &hooks,
            policy: &policy,
            approvals: &self.store,
            telemetry: &NullSink,
            redactor: &redactor,
            clock: self.clock.as_ref(),
            rng: &self.rng,
            cancel: &req.cancel,
        };
        let mut cfg = TurnConfig::new("testagent", &req.session_id, "outward", "test-model");
        cfg.trust = req.sender.effective;
        let mut history = self.load(&req.session_id);
        match run_turn_observed(
            &deps,
            &cfg,
            &mut history,
            Message::user_text(req.text.clone()),
            TurnObserver::default(),
        ) {
            Ok(outcome) => {
                if let Err(detail) = self.save(&req.session_id, &history) {
                    return TurnReply::Failed {
                        retryable: true,
                        outage: false,
                        detail,
                    };
                }
                match outcome {
                    TurnOutcome::Completed { text, .. } => TurnReply::Text(text),
                    TurnOutcome::AwaitingApproval(cp) => TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: cp.id,
                        digest: cp.digest,
                        summary: format!("Run `{}`", cp.tool_call.name),
                        min_trust: cp.min_approver_trust,
                        expires_at_ms: cp.expires_at_ms,
                    }),
                    other => TurnReply::Failed {
                        retryable: false,
                        outage: false,
                        detail: format!("{other:?}"),
                    },
                }
            }
            Err(TurnError::Model(e)) => TurnReply::Failed {
                retryable: e.is_outage(),
                outage: e.is_outage(),
                detail: e.to_string(),
            },
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        }
    }

    fn resume(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> TurnReply {
        self.resume_with_disposition(session_id, decision, cancel)
            .reply
    }

    fn resume_with_disposition(
        &self,
        session_id: &str,
        decision: &ApprovalDecision,
        cancel: &CancelToken,
    ) -> ResumeReply {
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let redactor = SecretRedactor::new();
        let deps = TurnDeps {
            model: self.model.as_ref(),
            tools: self.tool.as_ref(),
            hooks: &hooks,
            policy: &policy,
            approvals: &self.store,
            telemetry: &NullSink,
            redactor: &redactor,
            clock: self.clock.as_ref(),
            rng: &self.rng,
            cancel,
        };
        let mut cfg = TurnConfig::new("testagent", session_id, "outward", "test-model");
        cfg.trust = decision.actor_trust;
        let answer = ApprovalAnswer {
            checkpoint_id: decision.checkpoint_id.clone(),
            digest: decision.digest.clone(),
            approved: decision.approved,
            actor_trust: decision.actor_trust,
        };
        let mut history = self.load(session_id);
        let mut commit = |h: &[Message],
                          _fence: Option<&HistoryOwnershipFence>|
         -> Result<(), HistoryCommitError> {
            self.save(session_id, h).map_err(HistoryCommitError::Io)
        };
        let report = resume_turn_durable(
            &deps,
            &cfg,
            &mut history,
            &answer,
            TurnObserver::default(),
            Some(&mut commit),
        );
        let checkpoint_unknown = matches!(
            report.result,
            Err(TurnError::Approval(ApprovalError::Unknown(_)))
        );
        let checkpoint_already_claimed = matches!(
            report.result,
            Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
        );
        let reply = match report.result {
            Ok(outcome) => match outcome {
                TurnOutcome::Completed { text, .. } => TurnReply::Text(text),
                TurnOutcome::AwaitingApproval(cp) => TurnReply::NeedsApproval(ApprovalPrompt {
                    checkpoint_id: cp.id,
                    digest: cp.digest,
                    summary: format!("Run `{}`", cp.tool_call.name),
                    min_trust: cp.min_approver_trust,
                    expires_at_ms: cp.expires_at_ms,
                }),
                other => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: format!("{other:?}"),
                },
            },
            Err(TurnError::Model(e)) => TurnReply::Failed {
                retryable: e.is_outage(),
                outage: e.is_outage(),
                detail: e.to_string(),
            },
            Err(TurnError::HistoryPersist(detail)) => TurnReply::Failed {
                retryable: true,
                outage: false,
                detail,
            },
            Err(e) => TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: e.to_string(),
            },
        };
        ResumeReply {
            reply,
            disposition: report.disposition,
            checkpoint_retired: report.checkpoint_retired,
            checkpoint_unknown,
            checkpoint_already_claimed,
        }
    }
}

#[test]
fn executing_crash_and_outage_replays_interrupted_unknown_and_retains_on_history_failure() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let model = Arc::new(ShipModel::default());
    let tool = Arc::new(CrashInToolDeploy {
        runs: AtomicUsize::new(0),
        crash_first: AtomicBool::new(true),
    });

    // 1. Start turn -> suspends on `deploy`, approve -> crashes mid-tool in Executing stage.
    let store1 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner1 = Arc::new(TruthfulDiskRunner {
        store: store1,
        sessions_dir: sessions.clone(),
        model: model.clone(),
        tool: tool.clone(),
        clock: clock.clone(),
        rng: SeqRng::default(),
        fail_history_save: AtomicBool::new(false),
    });
    let first = host_on_with_attempts(dir.path(), &clock, runner1, 5);
    let (client, _rec) = connected(&first);

    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    let cp_id = first.store.list_approvals(None).unwrap()[0].id.clone();

    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    let after_crash = ApprovalStore::get(&first.store, &cp_id).unwrap().unwrap();
    assert!(matches!(
        after_crash.stage,
        ApprovalStage::Executing { approved: true, .. }
    ));
    assert_eq!(turn(&first, "m2"), (TurnStatus::Pending, 1));
    stop(first, client);

    // 2. Restart #1 with simulated history-save failure: recovery MUST retain the checkpoint
    // (with Executed + interrupted: true) and MUST NOT record `decisions:resumed`.
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = Arc::new(TruthfulDiskRunner {
        store: store2,
        sessions_dir: sessions,
        model: model.clone(),
        tool: tool.clone(),
        clock: clock.clone(),
        rng: SeqRng::default(),
        fail_history_save: AtomicBool::new(true),
    });
    let second = host_on_with_attempts(dir.path(), &clock, runner2.clone(), 5);
    let (client, _rec) = connected(&second);
    wait_for("history-fail recovery attempt", || {
        turn(&second, "m2").1 == 2
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));

    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        1,
        "interrupted tool must never re-run"
    );
    let retained = ApprovalStore::get(&second.store, &cp_id)
        .unwrap()
        .expect("checkpoint must be retained when history persistence fails");
    assert!(matches!(
        retained.stage,
        ApprovalStage::Executed {
            approved: true,
            interrupted: true,
            ..
        }
    ));
    assert!(
        second
            .store
            .side_effect_payload(&format!("decisions:resumed:{}", turn_key("m2")))
            .unwrap()
            .is_none(),
        "host must not mark approval resumed when checkpoint was not retired"
    );

    // 3. History persistence recovers, but the post-recovery model call hits an outage:
    // interrupted ToolResult is persisted to disk, checkpoint is retired, and `decisions:resumed`
    // records `interrupted_unknown`.
    runner2.fail_history_save.store(false, Ordering::SeqCst);
    model.set_down(true);
    clock.advance(60_000);
    assert_eq!(second.host.poll_outage_replays(), 1);
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));

    assert!(ApprovalStore::get(&second.store, &cp_id).unwrap().is_none());
    let resumed_payload = second
        .store
        .side_effect_payload(&format!("decisions:resumed:{}", turn_key("m2")))
        .unwrap()
        .expect("decisions:resumed recorded once checkpoint retired");
    assert_eq!(resumed_payload["disposition"], json!("interrupted_unknown"));
    assert_eq!(turn(&second, "m2"), (TurnStatus::Pending, 3));

    // 4. Model comes back up -> outage replay MUST NOT claim "It ran, as above", and MUST
    // explicitly communicate interrupted/unknown execution status.
    model.set_down(false);
    clock.advance(240_000);
    assert_eq!(second.host.poll_outage_replays(), 1);
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));

    assert_eq!(turn(&second, "m2"), (TurnStatus::Completed, 4));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    let asked = model.asked.lock().unwrap().clone();
    let replay_prompt = asked.last().expect("outage replay reached the model");
    assert!(
        !replay_prompt.contains("It ran, as above"),
        "outage replay must NEVER misrepresent an interrupted tool as executed: {replay_prompt}"
    );
    assert!(
        replay_prompt.contains("interrupted mid-flight")
            && replay_prompt.contains("outcome is unknown"),
        "outage replay must explicitly state unknown/interrupted status: {replay_prompt}"
    );
    stop(second, client);
}

// ---- Final 4 audit regressions -------------------------------------------------------------

fn connect_custom<H: SenseHandler + 'static>(
    host: &Host,
    sense: &str,
    token: &str,
    caps: Capabilities,
    handler: Arc<H>,
) -> SenseClient {
    let h = host.clone();
    let connector = move || -> std::io::Result<ouro_sense_sdk::transport::Connection> {
        let (plugin_end, host_end) = ouro_sense_sdk::transport::duplex();
        let h = h.clone();
        std::thread::spawn(move || h.serve_connection(host_end));
        Ok(plugin_end)
    };
    let mut cfg = ClientConfig::new(sense, token, caps);
    cfg.reconnect = ReconnectPolicy {
        base: std::time::Duration::from_millis(10),
        max: std::time::Duration::from_millis(40),
    };
    let client = SenseClient::start(
        cfg,
        Arc::new(connector),
        handler,
        Arc::new(MemorySink::default()),
    );
    assert!(client.wait_connected(T));
    client
}

#[test]
fn legacy_unbound_journal_typed_reply_fails_closed_while_digest_button_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let tool = Arc::new(DeployTool::default());
    let caps = Capabilities {
        composed_ui: true,
        ..Capabilities::default()
    };

    let store1 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner1 = DiskCoreRunner::new(
        store1,
        sessions.clone(),
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let first = host_on(dir.path(), &clock, runner1);
    let (client, rec) = connected_with(&first, caps.clone());

    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    let card = rec.outbound.lock().unwrap()[0].composed_ui.clone().unwrap();
    let cp_id = first.store.list_approvals(None).unwrap()[0].id.clone();
    assert_eq!(tool.runs.load(Ordering::SeqCst), 0);
    stop(first, client);

    // Inject a legacy inbound journal entry WITHOUT a `bound_approval` field containing `"1"`.
    let raw_store = ArcStore::open_bundle(dir.path()).unwrap();
    let legacy_key = turn_key("m-legacy");
    let legacy_params = dm("m-legacy", "1");
    let legacy_payload = json!({
        "sense_id": "chat",
        "key": legacy_key,
        "params": legacy_params,
    });
    raw_store
        .record_inbound(
            &InboundEvent {
                transport: "chat-dm",
                idempotency_key: &legacy_key,
                payload: &legacy_payload,
            },
            START_MS + 100,
        )
        .unwrap();
    drop(raw_store);

    // Restart: recovery replays the legacy unbound `"1"` -> MUST fail closed and leave Card A Pending.
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = DiskCoreRunner::new(
        store2,
        sessions,
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let second = host_on(dir.path(), &clock, runner2);
    let (client, rec) = connected_with(&second, caps);
    wait_for("legacy unbound reply settled", || {
        turn(&second, "m-legacy").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));

    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        0,
        "legacy unbound typed \"1\" must NEVER approve an active card"
    );
    let still_pending = ApprovalStore::get(&second.store, &cp_id)
        .unwrap()
        .expect("active approval card must remain Pending after legacy unbound reply");
    assert!(still_pending.stage.is_pending());
    let mismatches = host_events(&second, "approval_binding_mismatch");
    assert_eq!(mismatches.len(), 1);
    assert_eq!(attr(&mismatches[0], "bound_checkpoint_id"), "unrecorded");

    // Explicit digest-bound button press on the exact same card STILL succeeds cleanly.
    let mut press = dm("m-btn", "");
    press.content_blocks = vec![ContentBlock::ApprovalAnswer {
        request_id: card.actions[0].id.clone(),
        digest: card.actions[0].approval_digest.clone().unwrap(),
        decision: Decision::Granted,
    }];
    client.send_inbound(&press).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert!(ApprovalStore::get(&second.store, &cp_id).unwrap().is_none());
    assert_eq!(rec.texts().last().unwrap(), "Shipped: deployed v7, run 1");
    stop(second, client);
}

struct FlakyApprovalCardSense {
    fail_cards: AtomicBool,
    outbound: Mutex<Vec<OutboundParams>>,
}

impl FlakyApprovalCardSense {
    fn new(fail_cards: bool) -> Arc<Self> {
        Arc::new(Self {
            fail_cards: AtomicBool::new(fail_cards),
            outbound: Mutex::new(Vec::new()),
        })
    }

    fn texts(&self) -> Vec<String> {
        self.outbound
            .lock()
            .unwrap()
            .iter()
            .map(|o| o.text.clone())
            .collect()
    }
}

impl SenseHandler for FlakyApprovalCardSense {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if self.fail_cards.load(Ordering::SeqCst) && p.text.contains(" to Approve") {
            return Err(RpcError::new(
                -1,
                "simulated outbound card delivery failure",
            ));
        }
        self.outbound.lock().unwrap().push(p);
        Ok(DeliveryReceipt {
            external_message_id: "ext-flaky".into(),
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
    fn typing(&self, _p: TypingParams) {}
    fn pause(&self, _paused: bool) {}
    fn execute_action(&self, r: &ActionRequest) -> ActionResult {
        ActionResult::ok(&r.request_id, json!({"done": true}))
    }
    fn cancel_action(&self, _id: &str) {}
}

#[test]
fn a_word_never_answers_the_older_card_while_a_newer_ones_delivery_is_unconfirmed() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_on(dir.path(), &clock, asking_runner(&clock));
    let sense = FlakyApprovalCardSense::new(false);
    let client = connect_custom(&rig.host, "chat", "tok-chat", text_caps(), sense.clone());
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        sense.texts().last().unwrap().clone()
    };
    said("m1", "/ask deploy");
    sense.fail_cards.store(true, Ordering::SeqCst);
    said("m2", "/ask publish");
    // The person may have seen the second card, so the word could mean either.
    let which = said("m3", "approve");
    assert!(
        which.ends_with(
            "- Run `deploy`: reply 1 to approve or 2 to deny\n\
             - Run `publish`: I can't tell yet whether its card reached you"
        ),
        "{which}"
    );
    let early = said("m4", "3");
    assert!(early.contains("can't confirm yet"), "{early}");
    assert_eq!(said("m5", "1"), "cp-deploy approved=true");
    stop(rig, client);
}

#[test]
fn undelivered_approval_card_rejects_typed_reply_until_delivery_confirms() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let tool = Arc::new(DeployTool::default());

    let store1 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner1 = DiskCoreRunner::new(
        store1,
        sessions.clone(),
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let first = host_on(dir.path(), &clock, runner1);
    let sense = FlakyApprovalCardSense::new(true);
    let client = connect_custom(&first.host, "chat", "tok-chat", text_caps(), sense.clone());

    // 1. Outbound delivery of approval card A fails, leaving m1 unsettled (`Running`) for recovery.
    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    let cp = first.store.list_approvals(None).unwrap()[0].clone();
    let cp_id = cp.id.clone();
    let cp_digest = cp.digest.clone();
    assert_eq!(turn(&first, "m1"), (TurnStatus::Running, 1));
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:delivered:{cp_id}"))
            .unwrap()
            .is_none(),
        "failed outbound delivery must not mark the card delivered"
    );
    assert!(sense.texts().is_empty(), "{:?}", sense.texts());

    // 2. Subsequent inbound `"1"` MUST NOT bind to or approve the undelivered card.
    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        0,
        "typed \"1\" must NEVER approve an undelivered card"
    );
    assert!(
        ApprovalStore::get(&first.store, &cp_id)
            .unwrap()
            .is_some_and(|cp| cp.stage.is_pending()),
        "checkpoint A must remain Pending while card A is undelivered"
    );
    let mismatches = host_events(&first, "approval_binding_mismatch");
    assert_eq!(mismatches.len(), 1);
    assert_eq!(attr(&mismatches[0], "delivered"), &json!(false));
    assert_eq!(attr(&mismatches[0], "bound_checkpoint_id"), &Value::Null);
    assert!(
        sense
            .texts()
            .iter()
            .any(|t| t.contains("can't confirm yet")),
        "{:?}",
        sense.texts()
    );

    // 3. Also verify restore keeps an undelivered card ineligible for typed approval: seed a
    // fresh undelivered card on a separate bundle and confirm a post-restart `"1"` fails closed.
    let undelivered_dir = tempfile::tempdir().unwrap();
    let undelivered_store = ArcStore::open_bundle(undelivered_dir.path()).unwrap();
    undelivered_store
        .incr_counter("decisions:opened", 1)
        .unwrap();
    seed_card(
        &undelivered_store,
        1,
        seeded_approval("chat-dm:c1", "cp-undeliv", START_MS + 60_000),
    );
    drop(undelivered_store);
    let restored_rig = host_on(undelivered_dir.path(), &clock, echo_and_resume());
    let (rc, rrec) = connected(&restored_rig);
    rc.send_inbound(&dm("u1", "1")).unwrap();
    assert!(
        restored_rig.host.wait_idle(T),
        "{}",
        idle_report(&restored_rig)
    );
    assert!(
        rrec.texts().iter().any(|t| t.contains("can't confirm yet")),
        "restored card without durable delivery must reject typed approval: {:?}",
        rrec.texts()
    );
    stop(restored_rig, rc);

    // 4. Now allow outbound delivery to succeed and restart/reconnect so recovery delivers Card A
    // via same-key retry -> Card A becomes delivered -> a fresh `"1"` approves it cleanly.
    stop(first, client);
    sense.fail_cards.store(false, Ordering::SeqCst);
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = DiskCoreRunner::new(
        store2,
        sessions,
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let second = host_on(dir.path(), &clock, runner2);
    let client = connect_custom(&second.host, "chat", "tok-chat", text_caps(), sense.clone());
    wait_for("card A delivered on recovery", || {
        turn(&second, "m1").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    let delivered_record = second
        .store
        .side_effect_payload(&format!("decisions:delivered:{cp_id}"))
        .unwrap()
        .expect("confirmed recovery delivery must persist decisions:delivered:<checkpoint_id>");
    assert_eq!(delivered_record["delivered"], json!(true));
    assert_eq!(delivered_record["checkpoint_id"], json!(cp_id));
    assert_eq!(delivered_record["digest"], json!(cp_digest));

    client.send_inbound(&dm("m3", "1")).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert!(ApprovalStore::get(&second.store, &cp_id).unwrap().is_none());
    assert_eq!(sense.texts().last().unwrap(), "Shipped: deployed v7, run 1");
    stop(second, client);
}

#[test]
fn cross_process_cli_interrupted_recovery_persists_shared_disposition_for_sense_host_replay() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let model = Arc::new(ShipModel::default());
    let tool = Arc::new(CrashInToolDeploy {
        runs: AtomicUsize::new(0),
        crash_first: AtomicBool::new(true),
    });

    // 1. Sense-host approves deploy (records `decisions:resuming`), crashes mid-Executing.
    let store1 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner1 = Arc::new(TruthfulDiskRunner {
        store: store1,
        sessions_dir: sessions.clone(),
        model: model.clone(),
        tool: tool.clone(),
        clock: clock.clone(),
        rng: SeqRng::default(),
        fail_history_save: AtomicBool::new(false),
    });
    let first = host_on_with_attempts(dir.path(), &clock, runner1.clone(), 5);
    let (client, _rec) = connected(&first);

    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    let cp = first.store.list_approvals(None).unwrap()[0].clone();
    let cp_id = cp.id.clone();

    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:interrupted:{}", turn_key("m2")))
            .unwrap()
            .is_none(),
        "sense-host local interrupted marker was never written"
    );
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:resumed:{}", turn_key("m2")))
            .unwrap()
            .is_none()
    );
    stop(first, client);

    // 2. Simulate an independent standalone CLI fallback process recovering the Executing
    // checkpoint directly through `ouro_core::turn::resume_turn_durable` + `ArcStore` while the
    // model is in outage — bypassing sense-host's local `decisions:interrupted` marker entirely!
    model.set_down(true);
    let cli_store = ArcStore::open_bundle(dir.path()).unwrap();
    let hooks = Hooks::empty();
    let policy = PolicyEngine::default();
    let redactor = SecretRedactor::new();
    let rng = SeqRng::default();
    let cancel = CancelToken::new();
    let cli_deps = TurnDeps {
        model: model.as_ref(),
        tools: tool.as_ref(),
        hooks: &hooks,
        policy: &policy,
        approvals: &cli_store,
        telemetry: &NullSink,
        redactor: &redactor,
        clock: clock.as_ref(),
        rng: &rng,
        cancel: &cancel,
    };
    let mut cli_cfg = TurnConfig::new("testagent", "chat-dm:c1", "outward", "test-model");
    cli_cfg.trust = Trust::Family;
    let cli_answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let mut cli_history = runner1.load("chat-dm:c1");
    let mut cli_commit =
        |h: &[Message], _fence: Option<&HistoryOwnershipFence>| -> Result<(), HistoryCommitError> {
            runner1
                .save("chat-dm:c1", h)
                .map_err(HistoryCommitError::Io)
        };
    let cli_report = resume_turn_durable(
        &cli_deps,
        &cli_cfg,
        &mut cli_history,
        &cli_answer,
        TurnObserver::default(),
        Some(&mut cli_commit),
    );
    assert!(matches!(
        cli_report.result,
        Err(TurnError::Model(ModelError::Unavailable(_)))
    ));
    assert_eq!(
        cli_report.disposition,
        Some(ApprovalDisposition::InterruptedUnknown)
    );
    assert!(cli_report.checkpoint_retired);
    assert!(ApprovalStore::get(&cli_store, &cp_id).unwrap().is_none());
    assert_eq!(
        cli_store.approval_disposition(&cp_id).unwrap(),
        Some(ApprovalDisposition::InterruptedUnknown),
        "independent CLI recovery must persist shared ArcStore disposition keyed by checkpoint_id"
    );
    drop(cli_store);

    // 3. Model comes back; sense-host restarts without any local `decisions:interrupted` marker
    // and replays `m2` -> MUST read InterruptedUnknown from shared ArcStore and NEVER emit
    // `"It ran, as above."`!
    model.set_down(false);
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = Arc::new(TruthfulDiskRunner {
        store: store2,
        sessions_dir: sessions,
        model: model.clone(),
        tool: tool.clone(),
        clock: clock.clone(),
        rng: SeqRng::default(),
        fail_history_save: AtomicBool::new(false),
    });
    let second = host_on_with_attempts(dir.path(), &clock, runner2, 5);
    let (client, _rec) = connected(&second);
    wait_for("sense-host replay after CLI recovery", || {
        turn(&second, "m2").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));

    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    let resumed_payload = second
        .store
        .side_effect_payload(&format!("decisions:resumed:{}", turn_key("m2")))
        .unwrap()
        .expect("sense-host persisted shared disposition into decisions:resumed");
    assert_eq!(resumed_payload["disposition"], json!("interrupted_unknown"));
    let asked = model.asked.lock().unwrap().clone();
    let replay_prompt = asked.last().expect("replay prompt reached model");
    assert!(
        !replay_prompt.contains("It ran, as above"),
        "cross-process interrupted recovery must NEVER emit \"It ran, as above\": {replay_prompt}"
    );
    assert!(
        replay_prompt.contains("interrupted mid-flight")
            && replay_prompt.contains("outcome is unknown"),
        "{replay_prompt}"
    );
    stop(second, client);
}

#[test]
fn legacy_empty_resumed_record_fails_safe_and_never_emits_it_ran_as_above() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(Provider::default());
    let store = ArcStore::open_bundle(dir.path()).unwrap();

    // Seed an incomplete turn (attempt 1 failed) with an approved decision and a legacy empty
    // `decisions:resumed` `{}` row (and no shared `approval_disposition:<cp_id>`).
    let key = turn_key("m-legacy-resumed");
    let params = dm("m-legacy-resumed", "1");
    store
        .record_inbound(
            &InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &json!({
                    "sense_id": "chat",
                    "key": key,
                    "params": params,
                    "bound_approval": null,
                }),
            },
            START_MS,
        )
        .unwrap();
    store.begin_turn(&key, 5, START_MS).unwrap();
    store.fail_turn(&key, "provider unreachable", 5).unwrap();
    store
        .save_side_effect_payload(
            &format!("decisions:turn:{key}"),
            &json!({
                "kind": "approval",
                "session_id": "chat-dm:c1",
                "checkpoint_id": "cp-legacy-empty",
                "digest": "dig-legacy-empty",
                "approved": true,
                "actor_trust": "family",
                "summary": "Run `deploy`",
            }),
        )
        .unwrap();
    store
        .save_side_effect_payload(&format!("decisions:resumed:{key}"), &json!({}))
        .unwrap();
    drop(store);

    let rig = host_on(dir.path(), &clock, provider.runner());
    let (client, _rec) = connected(&rig);
    wait_for("legacy empty resumed replay", || {
        turn(&rig, "m-legacy-resumed").0 == TurnStatus::Completed
    });
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

    let heard = provider.heard();
    let prompt = heard.last().expect("replay reached model");
    assert!(
        !prompt.contains("It ran, as above"),
        "legacy empty resumed record must NEVER infer Executed: {prompt}"
    );
    assert!(
        prompt.contains("outcome is unknown"),
        "legacy empty resumed record must fail safe to unknown outcome: {prompt}"
    );
    stop(rig, client);
}

// ---- Final 5 audit regressions -------------------------------------------------------------

#[test]
fn stale_approval_card_delivery_receipt_never_marks_replacement_checkpoint_delivered() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let tool = Arc::new(DeployTool::default());

    // 1. Card A fails outbound delivery under out_key K = `out:<turn_key("m1")>:1`.
    let store1 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner1 = DiskCoreRunner::new(
        store1,
        sessions.clone(),
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let first = host_on(dir.path(), &clock, runner1);
    let sense = FlakyApprovalCardSense::new(true);
    let client = connect_custom(&first.host, "chat", "tok-chat", text_caps(), sense.clone());

    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    let cp_a = first.store.list_approvals(None).unwrap()[0].clone();
    let shared_out_key = format!("out:{}:1", turn_key("m1"));
    assert!(
        first
            .store
            .side_effect_payload(&shared_out_key)
            .unwrap()
            .is_some(),
        "Card A's payload is preserved under outbound key K"
    );
    stop(first, client);

    // 2. Replacement checkpoint B overwrites Card A under the EXACT SAME outbound key K
    //    while Card A's payload remains queued in the side-effect journal under K.
    let raw_store = ArcStore::open_bundle(dir.path()).unwrap();
    let mut cp_b = cp_a.clone();
    cp_b.id = "appr-replacement-b".into();
    cp_b.nonce = "b-nonce-0123456789abcdef01234567".into();
    cp_b.digest = cp_b.recompute_digest();
    assert_ne!(cp_b.id, cp_a.id);
    assert_ne!(cp_b.digest, cp_a.digest);
    raw_store.put(&cp_b).unwrap();
    let ui_b = ComposedUi {
        title: "Approval needed".into(),
        body: "Run `deploy`".into(),
        facts: vec![UiFact {
            label: "Needs".into(),
            value: "Friend trust or higher".into(),
        }],
        actions: vec![
            UiAction {
                id: "approve".into(),
                label: "Approve".into(),
                style: UiStyle::Primary,
                approval_digest: Some(cp_b.digest.clone()),
            },
            UiAction {
                id: "deny".into(),
                label: "Deny".into(),
                style: UiStyle::Destructive,
                approval_digest: Some(cp_b.digest.clone()),
            },
        ],
    };
    raw_store
        .save_side_effect_payload("decisions:closed:1", &json!({"reason": "replaced"}))
        .unwrap();
    let card_b_id = raw_store.incr_counter("decisions:opened", 1).unwrap();
    assert_eq!(card_b_id, 2);
    seed_card(
        &raw_store,
        card_b_id,
        json!({
            "kind": "approval",
            "conversation": "chat-dm:c1",
            "session_id": "chat-dm:c1",
            "out_key": shared_out_key,
            "checkpoint_id": cp_b.id,
            "digest": cp_b.digest,
            "summary": "Run `deploy`",
            "min_trust": "friend",
            "expires_at_ms": cp_b.expires_at_ms,
            "ui": ui_b,
        }),
    );
    drop(raw_store);

    // 3. Outbound delivery recovers and delivers Card A's original payload under key K.
    //    Card A's receipt MUST NOT mark replacement checkpoint B delivered in memory!
    sense.fail_cards.store(false, Ordering::SeqCst);
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = DiskCoreRunner::new(
        store2,
        sessions.clone(),
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let second = host_on(dir.path(), &clock, runner2);
    let client = connect_custom(&second.host, "chat", "tok-chat", text_caps(), sense.clone());
    wait_for("stale Card A outbound retry delivered", || {
        turn(&second, "m1").0 == TurnStatus::Completed
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert!(
        second
            .store
            .get_side_effect(&shared_out_key)
            .unwrap()
            .is_some_and(|r| r.receipt.is_some()),
        "receipt recorded on shared outbound key K for Card A's payload"
    );
    assert!(
        second
            .store
            .side_effect_payload(&format!("decisions:delivered:{}", cp_a.id))
            .unwrap()
            .is_some(),
        "delivery confirmation is bound strictly to Card A's checkpoint_id"
    );
    assert!(
        second
            .store
            .side_effect_payload(&format!("decisions:delivered:{}", cp_b.id))
            .unwrap()
            .is_none(),
        "replacement Card B must NOT have a durable delivery record"
    );

    // Typed "1" in memory MUST NOT approve unseen Card B.
    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        0,
        "stale Card A delivery receipt must NEVER allow typed \"1\" to approve Card B in memory"
    );
    assert!(
        ApprovalStore::get(&second.store, &cp_b.id)
            .unwrap()
            .is_some_and(|cp| cp.stage.is_pending())
    );
    assert!(
        sense.texts().last().unwrap().contains("can't confirm yet"),
        "{:?}",
        sense.texts()
    );
    stop(second, client);

    // 4. Restart host: decisions::restore MUST verify exact (checkpoint_id, digest) match on
    //    both durable delivery records and outbound receipts, so Card B STILL stays undelivered!
    let store3 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner3 = DiskCoreRunner::new(
        store3,
        sessions,
        tool.clone(),
        clock.clone(),
        ResumeCrash::None,
    );
    let third = host_on(dir.path(), &clock, runner3);
    let client = connect_custom(&third.host, "chat", "tok-chat", text_caps(), sense.clone());

    client.send_inbound(&dm("m3", "1")).unwrap();
    assert!(third.host.wait_idle(T), "{}", idle_report(&third));
    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        0,
        "after restart, Card B must STILL remain undelivered and reject typed \"1\""
    );
    assert!(
        ApprovalStore::get(&third.store, &cp_b.id)
            .unwrap()
            .is_some_and(|cp| cp.stage.is_pending())
    );
    assert!(
        sense.texts().last().unwrap().contains("can't confirm yet"),
        "{:?}",
        sense.texts()
    );
    stop(third, client);
}

#[test]
fn turn_replay_does_not_regenerate_approval_while_outbound_delivery_unresolved() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let model = Arc::new(ShipModel::default());
    let tool = Arc::new(CrashInToolDeploy {
        runs: AtomicUsize::new(0),
        crash_first: AtomicBool::new(false),
    });
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let runner = Arc::new(TruthfulDiskRunner {
        store,
        sessions_dir: sessions,
        model: model.clone(),
        tool: tool.clone(),
        clock: clock.clone(),
        rng: SeqRng::default(),
        fail_history_save: AtomicBool::new(false),
    });
    let rig = host_on_with_attempts(dir.path(), &clock, runner, 5);
    let sense = FlakyApprovalCardSense::new(true);
    let client = connect_custom(&rig.host, "chat", "tok-chat", text_caps(), sense.clone());

    // 1. Initial turn produces approval Card A, whose outbound delivery fails.
    client.send_inbound(&dm("m1", "ship v7")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(model.asked.lock().unwrap().len(), 1);
    let approvals_before = rig.store.list_approvals(None).unwrap();
    assert_eq!(approvals_before.len(), 1);
    let cp_a_id = approvals_before[0].id.clone();

    // 2. Sense reconnects while Card A's outbound delivery is STILL failing: recovery retries
    //    Card A's outbound key (still failing) and MUST defer turn replay instead of re-running
    //    the model to mint a replacement approval checkpoint B!
    client.shutdown();
    wait_for("sense disconnected", || !rig.host.is_connected("chat"));
    let client = connect_custom(&rig.host, "chat", "tok-chat", text_caps(), sense.clone());
    wait_for(
        "turn replay deferred while approval outbound unresolved",
        || !host_events(&rig, "turn_replay_deferred_approval_outbound").is_empty(),
    );
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

    assert_eq!(
        model.asked.lock().unwrap().len(),
        1,
        "model must NOT be re-invoked while Card A's outbound delivery is unresolved"
    );
    let approvals_after_retry = rig.store.list_approvals(None).unwrap();
    assert_eq!(approvals_after_retry.len(), 1);
    assert_eq!(approvals_after_retry[0].id, cp_a_id);
    assert_eq!(turn(&rig, "m1"), (TurnStatus::Pending, 1));

    // Typed "1" is still refused while Card A has not been delivered.
    client.send_inbound(&dm("m2", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 0);

    // 3. Outbound delivery recovers on next reconnect -> Card A delivers, turn completes without
    //    re-invoking the model, and a fresh "1" approves Card A cleanly.
    sense.fail_cards.store(false, Ordering::SeqCst);
    client.shutdown();
    wait_for("sense disconnected again", || {
        !rig.host.is_connected("chat")
    });
    let client = connect_custom(&rig.host, "chat", "tok-chat", text_caps(), sense.clone());
    wait_for("Card A delivered cleanly", || {
        turn(&rig, "m1").0 == TurnStatus::Completed
    });
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(model.asked.lock().unwrap().len(), 1);

    client.send_inbound(&dm("m3", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(sense.texts().last().unwrap(), "Shipped: deployed v7, run 1");
    stop(rig, client);
}

#[test]
fn shared_arc_disposition_overrides_stale_local_executed_on_replay() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(Provider::default());
    let store = ArcStore::open_bundle(dir.path()).unwrap();

    let key = turn_key("m-stale-local");
    let params = dm("m-stale-local", "1");
    store
        .record_inbound(
            &InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &json!({
                    "sense_id": "chat",
                    "key": key,
                    "params": params,
                    "bound_approval": null,
                }),
            },
            START_MS,
        )
        .unwrap();
    store.begin_turn(&key, 5, START_MS).unwrap();
    store.fail_turn(&key, "provider unreachable", 5).unwrap();
    store
        .save_side_effect_payload(
            &format!("decisions:turn:{key}"),
            &json!({
                "kind": "approval",
                "session_id": "chat-dm:c1",
                "checkpoint_id": "cp-stale-local",
                "digest": "dig-stale-local",
                "approved": true,
                "actor_trust": "family",
                "summary": "Run `deploy`",
            }),
        )
        .unwrap();
    // Stale local `decisions:resumed` claims Executed, while authoritative shared ArcStore
    // records InterruptedUnknown.
    store
        .save_side_effect_payload(
            &format!("decisions:resumed:{key}"),
            &json!({ "disposition": "executed" }),
        )
        .unwrap();
    store
        .record_approval_disposition("cp-stale-local", ApprovalDisposition::InterruptedUnknown)
        .unwrap();
    drop(store);

    let rig = host_on(dir.path(), &clock, provider.runner());
    let (client, _rec) = connected(&rig);
    wait_for("stale local disposition overridden", || {
        turn(&rig, "m-stale-local").0 == TurnStatus::Completed
    });
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

    let heard = provider.heard();
    let prompt = heard.last().expect("replay reached model");
    assert!(
        !prompt.contains("It ran, as above"),
        "shared InterruptedUnknown MUST override stale local Executed: {prompt}"
    );
    assert!(
        prompt.contains("interrupted mid-flight") && prompt.contains("outcome is unknown"),
        "{prompt}"
    );
    stop(rig, client);
}

#[test]
fn shared_arc_disposition_alone_establishes_retirement_without_local_resume_markers() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let store = ArcStore::open_bundle(dir.path()).unwrap();

    let key = turn_key("m-shared-only");
    let params = dm("m-shared-only", "1");
    store
        .record_inbound(
            &InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &json!({
                    "sense_id": "chat",
                    "key": key,
                    "params": params,
                    "bound_approval": null,
                }),
            },
            START_MS,
        )
        .unwrap();
    store.begin_turn(&key, 5, START_MS).unwrap();
    store.fail_turn(&key, "provider unreachable", 5).unwrap();
    store
        .save_side_effect_payload(
            &format!("decisions:turn:{key}"),
            &json!({
                "kind": "approval",
                "session_id": "chat-dm:c1",
                "checkpoint_id": "cp-shared-only",
                "digest": "dig-shared-only",
                "approved": true,
                "actor_trust": "family",
                "summary": "Run `deploy`",
            }),
        )
        .unwrap();
    // Neither `decisions:resuming` nor `decisions:resumed` exists locally; ONLY the shared
    // ArcStore disposition exists.
    store
        .record_approval_disposition("cp-shared-only", ApprovalDisposition::InterruptedUnknown)
        .unwrap();
    drop(store);

    let heard = Arc::new(Mutex::new(Vec::<String>::new()));
    let heard_clone = Arc::clone(&heard);
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_clone = Arc::clone(&resumes);
    let mut runner = FnRunner::new(move |req, _| {
        heard_clone.lock().unwrap().push(req.text.clone());
        TurnReply::Text("carried on".into())
    });
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |_| {
        resumes_clone.fetch_add(1, Ordering::SeqCst);
        TurnReply::Text("must not resume".into())
    });

    let rig = host_on(dir.path(), &clock, runner);
    let (client, _rec) = connected(&rig);
    wait_for("shared-only retirement replay", || {
        turn(&rig, "m-shared-only").0 == TurnStatus::Completed
    });
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

    assert_eq!(
        resumes.load(Ordering::SeqCst),
        0,
        "shared ArcStore disposition alone must establish retirement without re-invoking resume"
    );
    let local_resumed = rig
        .store
        .side_effect_payload(&format!("decisions:resumed:{key}"))
        .unwrap()
        .expect("replay backfills local decisions:resumed from shared ArcStore");
    assert_eq!(local_resumed["disposition"], json!("interrupted_unknown"));
    let prompts = heard.lock().unwrap().clone();
    let prompt = prompts.last().expect("carry-on prompt reached model");
    assert!(
        !prompt.contains("It ran, as above"),
        "shared InterruptedUnknown must NEVER emit \"It ran, as above\": {prompt}"
    );
    assert!(
        prompt.contains("interrupted mid-flight") && prompt.contains("outcome is unknown"),
        "{prompt}"
    );
    stop(rig, client);
}

#[test]
fn outage_replay_truthfully_reports_cancelled_and_failed_approval_dispositions() {
    // Part A: Cancelled approved action NEVER emits "It ran, as above."
    let dir_cancel = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let provider = Arc::new(Provider::default());
    let store = ArcStore::open_bundle(dir_cancel.path()).unwrap();
    let key = turn_key("m-cancelled");
    let params = dm("m-cancelled", "1");
    store
        .record_inbound(
            &InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &json!({
                    "sense_id": "chat",
                    "key": key,
                    "params": params,
                    "bound_approval": null,
                }),
            },
            START_MS,
        )
        .unwrap();
    store.begin_turn(&key, 5, START_MS).unwrap();
    store.fail_turn(&key, "provider unreachable", 5).unwrap();
    store
        .save_side_effect_payload(
            &format!("decisions:turn:{key}"),
            &json!({
                "kind": "approval",
                "session_id": "chat-dm:c1",
                "checkpoint_id": "cp-cancelled",
                "digest": "dig-cancelled",
                "approved": true,
                "actor_trust": "family",
                "summary": "Run `deploy`",
            }),
        )
        .unwrap();
    store
        .record_approval_disposition("cp-cancelled", ApprovalDisposition::Cancelled)
        .unwrap();
    drop(store);

    let rig_cancel = host_on(dir_cancel.path(), &clock, provider.runner());
    let (client, _rec) = connected(&rig_cancel);
    wait_for("cancelled disposition replay", || {
        turn(&rig_cancel, "m-cancelled").0 == TurnStatus::Completed
    });
    assert!(rig_cancel.host.wait_idle(T), "{}", idle_report(&rig_cancel));
    let cancel_prompt = provider.heard().last().cloned().unwrap();
    assert!(
        !cancel_prompt.contains("It ran, as above"),
        "cancelled approval must NEVER claim \"It ran, as above\": {cancel_prompt}"
    );
    assert!(
        cancel_prompt.contains("cancelled before running")
            && cancel_prompt.contains("did not execute"),
        "{cancel_prompt}"
    );
    stop(rig_cancel, client);

    // Part B: End-to-end approved tool returning `is_error: true` records `Failed` in shared
    // ArcStore and truthfully reports failure on outage replay (NEVER "It ran, as above.").
    struct ErrorDeployTool {
        runs: AtomicUsize,
    }
    impl ToolExecutor for ErrorDeployTool {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("deploy", "Deploy a release", json!({"type": "object"}))
                    .with_effect(Effect::Consequential, true),
            ]
        }
        fn execute(&self, _call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
            if !ctx.approved {
                return ToolOutcome::error("refused: not approved");
            }
            self.runs.fetch_add(1, Ordering::SeqCst);
            ToolOutcome::error("remote deployment target rejected release")
        }
    }

    struct FailingToolRunner {
        store: ArcStore,
        model: Arc<ShipModel>,
        tool: Arc<ErrorDeployTool>,
        clock: Arc<ManualClock>,
        rng: SeqRng,
        histories: Mutex<HashMap<String, Vec<Message>>>,
    }

    impl TurnRunner for FailingToolRunner {
        fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
            let hooks = Hooks::empty();
            let policy = PolicyEngine::default();
            let redactor = SecretRedactor::new();
            let deps = TurnDeps {
                model: self.model.as_ref(),
                tools: self.tool.as_ref(),
                hooks: &hooks,
                policy: &policy,
                approvals: &self.store,
                telemetry: &NullSink,
                redactor: &redactor,
                clock: self.clock.as_ref(),
                rng: &self.rng,
                cancel: &req.cancel,
            };
            let mut cfg = TurnConfig::new("testagent", &req.session_id, "outward", "test-model");
            cfg.trust = req.sender.effective;
            let mut history = self
                .histories
                .lock()
                .unwrap()
                .get(&req.session_id)
                .cloned()
                .unwrap_or_default();
            match run_turn_observed(
                &deps,
                &cfg,
                &mut history,
                Message::user_text(req.text.clone()),
                TurnObserver::default(),
            ) {
                Ok(TurnOutcome::Completed { text, .. }) => {
                    self.histories
                        .lock()
                        .unwrap()
                        .insert(req.session_id.clone(), history);
                    TurnReply::Text(text)
                }
                Ok(TurnOutcome::AwaitingApproval(cp)) => {
                    self.histories
                        .lock()
                        .unwrap()
                        .insert(req.session_id.clone(), history);
                    TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: cp.id,
                        digest: cp.digest,
                        summary: format!("Run `{}`", cp.tool_call.name),
                        min_trust: cp.min_approver_trust,
                        expires_at_ms: cp.expires_at_ms,
                    })
                }
                Ok(other) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: format!("{other:?}"),
                },
                Err(TurnError::Model(e)) => TurnReply::Failed {
                    retryable: e.is_outage(),
                    outage: e.is_outage(),
                    detail: e.to_string(),
                },
                Err(e) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: e.to_string(),
                },
            }
        }

        fn resume(
            &self,
            session_id: &str,
            decision: &ApprovalDecision,
            cancel: &CancelToken,
        ) -> TurnReply {
            self.resume_with_disposition(session_id, decision, cancel)
                .reply
        }

        fn resume_with_disposition(
            &self,
            session_id: &str,
            decision: &ApprovalDecision,
            cancel: &CancelToken,
        ) -> ResumeReply {
            let hooks = Hooks::empty();
            let policy = PolicyEngine::default();
            let redactor = SecretRedactor::new();
            let deps = TurnDeps {
                model: self.model.as_ref(),
                tools: self.tool.as_ref(),
                hooks: &hooks,
                policy: &policy,
                approvals: &self.store,
                telemetry: &NullSink,
                redactor: &redactor,
                clock: self.clock.as_ref(),
                rng: &self.rng,
                cancel,
            };
            let mut cfg = TurnConfig::new("testagent", session_id, "outward", "test-model");
            cfg.trust = decision.actor_trust;
            let answer = ApprovalAnswer {
                checkpoint_id: decision.checkpoint_id.clone(),
                digest: decision.digest.clone(),
                approved: decision.approved,
                actor_trust: decision.actor_trust,
            };
            let mut history = self
                .histories
                .lock()
                .unwrap()
                .get(session_id)
                .cloned()
                .unwrap_or_default();
            let mut commit = |h: &[Message],
                              _fence: Option<&HistoryOwnershipFence>|
             -> Result<(), HistoryCommitError> {
                self.histories
                    .lock()
                    .unwrap()
                    .insert(session_id.to_string(), h.to_vec());
                Ok(())
            };
            let report = resume_turn_durable(
                &deps,
                &cfg,
                &mut history,
                &answer,
                TurnObserver::default(),
                Some(&mut commit),
            );
            let checkpoint_unknown = matches!(
                report.result,
                Err(TurnError::Approval(ApprovalError::Unknown(_)))
            );
            let checkpoint_already_claimed = matches!(
                report.result,
                Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
            );
            let reply = match report.result {
                Ok(TurnOutcome::Completed { text, .. }) => TurnReply::Text(text),
                Ok(other) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: format!("{other:?}"),
                },
                Err(TurnError::Model(e)) => TurnReply::Failed {
                    retryable: e.is_outage(),
                    outage: e.is_outage(),
                    detail: e.to_string(),
                },
                Err(e) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: e.to_string(),
                },
            };
            ResumeReply {
                reply,
                disposition: report.disposition,
                checkpoint_retired: report.checkpoint_retired,
                checkpoint_unknown,
                checkpoint_already_claimed,
            }
        }
    }

    let dir_fail = tempfile::tempdir().unwrap();
    let fail_store = ArcStore::open_bundle(dir_fail.path()).unwrap();
    let fail_model = Arc::new(ShipModel::default());
    let fail_tool = Arc::new(ErrorDeployTool {
        runs: AtomicUsize::new(0),
    });
    let fail_runner = Arc::new(FailingToolRunner {
        store: fail_store,
        model: fail_model.clone(),
        tool: fail_tool.clone(),
        clock: clock.clone(),
        rng: SeqRng::default(),
        histories: Mutex::new(HashMap::new()),
    });
    let rig_fail = host_on(dir_fail.path(), &clock, fail_runner);
    let (client, _rec) = connected(&rig_fail);

    client.send_inbound(&dm("f1", "ship v7")).unwrap();
    assert!(rig_fail.host.wait_idle(T), "{}", idle_report(&rig_fail));
    let cp_id = rig_fail.store.list_approvals(None).unwrap()[0].id.clone();

    fail_model.set_down(true);
    client.send_inbound(&dm("f2", "1")).unwrap();
    assert!(rig_fail.host.wait_idle(T), "{}", idle_report(&rig_fail));
    assert_eq!(fail_tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        rig_fail.store.approval_disposition(&cp_id).unwrap(),
        Some(ApprovalDisposition::Failed),
        "failed tool execution must persist ApprovalDisposition::Failed in shared ArcStore"
    );
    let resumed_payload = rig_fail
        .store
        .side_effect_payload(&format!("decisions:resumed:{}", turn_key("f2")))
        .unwrap()
        .expect("decisions:resumed recorded");
    assert_eq!(resumed_payload["disposition"], json!("failed"));
    assert_eq!(turn(&rig_fail, "f2"), (TurnStatus::Pending, 1));

    // Model recovers: outage replay truthfully reports failure, NEVER "It ran, as above."
    fail_model.set_down(false);
    clock.advance(15_000);
    assert_eq!(rig_fail.host.poll_outage_replays(), 1);
    assert!(rig_fail.host.wait_idle(T), "{}", idle_report(&rig_fail));
    assert_eq!(fail_tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(turn(&rig_fail, "f2"), (TurnStatus::Completed, 2));
    let asked = fail_model.asked.lock().unwrap().clone();
    let fail_prompt = asked.last().expect("outage replay reached model");
    assert!(
        !fail_prompt.contains("It ran, as above"),
        "failed tool approval must NEVER emit \"It ran, as above\": {fail_prompt}"
    );
    assert!(
        fail_prompt.contains("ran and failed"),
        "failed tool outage replay must truthfully report failure: {fail_prompt}"
    );
    stop(rig_fail, client);
}

// ---- Final 4 audit regressions (round 4) ---------------------------------------------------

#[test]
fn legacy_unresolved_text_only_outbound_defers_replay_and_never_binds_replacement_card() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let clock = Arc::new(ManualClock::new(START_MS));
    let model = Arc::new(ShipModel::default());
    let tool = Arc::new(CrashInToolDeploy {
        runs: AtomicUsize::new(0),
        crash_first: AtomicBool::new(false),
    });

    // Seed a legacy pre-upgrade unresolved text-only outbound entry for Card A under key K:
    // NO atomic approval identity (NULL columns) and NO digest in payload (`composed_ui: None`).
    let seed_store = ArcStore::open_bundle(dir.path()).unwrap();
    let key = turn_key("m-legacy-a");
    let out_key = format!("out:{key}:1");
    let inbound_params = dm("m-legacy-a", "ship v7");
    seed_store
        .record_inbound(
            &InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &json!({
                    "sense_id": "chat",
                    "key": key,
                    "params": inbound_params,
                    "bound_approval": null,
                }),
            },
            START_MS,
        )
        .unwrap();
    seed_store.begin_turn(&key, 5, START_MS).unwrap();

    let call_a = ToolCall {
        id: "call-legacy-a".into(),
        name: "deploy".into(),
        input: json!({"release": "v7"}),
    };
    let cp_a = ApprovalCheckpoint::new(
        &SeqRng::default(),
        "testagent",
        "chat-dm:c1",
        &call_a,
        START_MS,
        15 * 60 * 1000,
        0,
        Vec::new(),
    );
    seed_store.put(&cp_a).unwrap();
    let card_a_id = seed_store.incr_counter("decisions:opened", 1).unwrap();
    seed_card(
        &seed_store,
        card_a_id,
        json!({
            "kind": "approval",
            "conversation": "chat-dm:c1",
            "session_id": "chat-dm:c1",
            "out_key": out_key,
            "checkpoint_id": cp_a.id,
            "digest": cp_a.digest,
            "summary": "Run `deploy`",
            "min_trust": "friend",
            "expires_at_ms": cp_a.expires_at_ms,
            "ui": approval_ui(),
        }),
    );
    let legacy_text_only_params = OutboundParams {
        in_reply_to: None,
        meta: HostMeta {
            nonce: String::new(),
            seq: 0,
        },
        idempotency_key: out_key.clone(),
        transport: "chat-dm".into(),
        conversation_id: "c1".into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Approval needed\nRun `deploy`\nReply 1 to Approve or 2 to Deny.".into(),
        composed_ui: None,
        attachments: Vec::new(),
    };
    let legacy_payload = serde_json::to_value(&legacy_text_only_params).unwrap();
    let legacy_digest: String = {
        use sha2::{Digest, Sha256};
        Sha256::digest(ouro_sense_sdk::canonical_json(&legacy_payload).as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    seed_store
        .save_side_effect_payload(&out_key, &legacy_payload)
        .unwrap();
    seed_store
        .begin_side_effect(
            &SideEffectAttempt {
                idempotency_key: &out_key,
                action: method::OUTBOUND,
                digest: &legacy_digest,
                supports_idempotency: true,
                can_reconcile: false,
            },
            START_MS,
        )
        .unwrap();
    drop(seed_store);

    // 1. Reconnect while Card A's legacy text-only outbound delivery is STILL failing:
    //    turn replay MUST be deferred (never re-invoke the model or regenerate Card B).
    let runner_store = ArcStore::open_bundle(dir.path()).unwrap();
    let runner = Arc::new(TruthfulDiskRunner {
        store: runner_store,
        sessions_dir: sessions.clone(),
        model: model.clone(),
        tool: tool.clone(),
        clock: clock.clone(),
        rng: SeqRng::default(),
        fail_history_save: AtomicBool::new(false),
    });
    let first = host_on_with_attempts(dir.path(), &clock, runner, 5);
    let sense = FlakyApprovalCardSense::new(true);
    let client = connect_custom(&first.host, "chat", "tok-chat", text_caps(), sense.clone());
    wait_for("legacy unresolved outbound defers turn replay", || {
        !host_events(&first, "turn_replay_deferred_approval_outbound").is_empty()
    });
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert!(
        model.asked.lock().unwrap().is_empty(),
        "model must NOT be re-invoked while legacy unresolved outbound delivery exists"
    );
    let approvals_after_defer = first.store.list_approvals(None).unwrap();
    assert_eq!(approvals_after_defer.len(), 1);
    assert_eq!(approvals_after_defer[0].id, cp_a.id);
    stop(first, client);

    // 2. Even if another code path creates replacement Card B and attempts to save B's
    //    payload + approval identity under the EXACT SAME key K, the write-once row MUST
    //    preserve Card A's payload AND refuse to attach B's identity.
    let raw_store = ArcStore::open_bundle(dir.path()).unwrap();
    let mut cp_b = cp_a.clone();
    cp_b.id = "appr-legacy-replacement-b".into();
    cp_b.nonce = "b-nonce-fedcba9876543210fedcba98".into();
    cp_b.digest = cp_b.recompute_digest();
    assert_ne!(cp_b.id, cp_a.id);
    assert_ne!(cp_b.digest, cp_a.digest);
    raw_store.put(&cp_b).unwrap();
    raw_store
        .save_side_effect_payload("decisions:closed:1", &json!({"reason": "replaced"}))
        .unwrap();
    let card_b_id = raw_store.incr_counter("decisions:opened", 1).unwrap();
    seed_card(
        &raw_store,
        card_b_id,
        json!({
            "kind": "approval",
            "conversation": "chat-dm:c1",
            "session_id": "chat-dm:c1",
            "out_key": out_key,
            "checkpoint_id": cp_b.id,
            "digest": cp_b.digest,
            "summary": "Run `deploy`",
            "min_trust": "friend",
            "expires_at_ms": cp_b.expires_at_ms,
            "ui": approval_ui(),
        }),
    );
    let inserted_b = raw_store
        .save_side_effect_payload_with_approval(
            &out_key,
            &json!({"text": "replacement card B payload"}),
            Some((&cp_b.id, &cp_b.digest)),
        )
        .unwrap();
    assert!(
        !inserted_b,
        "write-once backoff row must reject attaching B's identity to existing legacy row"
    );
    let stored = raw_store
        .side_effect_payload_with_approval(&out_key)
        .unwrap()
        .unwrap();
    assert_eq!(stored.payload, legacy_payload);
    assert_eq!(stored.kind, ouro_arc::SideEffectPayloadKind::LegacyUnknown);
    assert_eq!(stored.approval(), None);
    drop(raw_store);

    // 3. Outbound delivery recovers and delivers Card A's legacy payload under key K.
    //    Because the delivered row has NO atomically paired identity, unseen Card B MUST NOT
    //    be marked delivered in memory or durably, and typed "1" MUST NOT approve Card B.
    sense.fail_cards.store(false, Ordering::SeqCst);
    let store2 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner2 = Arc::new(TruthfulDiskRunner {
        store: store2,
        sessions_dir: sessions.clone(),
        model: model.clone(),
        tool: tool.clone(),
        clock: clock.clone(),
        rng: SeqRng::default(),
        fail_history_save: AtomicBool::new(false),
    });
    let second = host_on_with_attempts(dir.path(), &clock, runner2, 5);
    let client = connect_custom(&second.host, "chat", "tok-chat", text_caps(), sense.clone());
    wait_for("legacy Card A payload delivered", || {
        second
            .store
            .get_side_effect(&out_key)
            .unwrap()
            .is_some_and(|r| r.receipt.is_some())
    });
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert!(
        second
            .store
            .side_effect_payload(&format!("decisions:delivered:{}", cp_b.id))
            .unwrap()
            .is_none(),
        "delivering legacy Card A payload must NEVER write decisions:delivered for Card B"
    );

    client.send_inbound(&dm("m-approve-b-1", "1")).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        0,
        "typed \"1\" must NEVER approve unseen Card B after legacy Card A delivery"
    );
    assert!(
        ApprovalStore::get(&second.store, &cp_b.id)
            .unwrap()
            .is_some_and(|cp| cp.stage.is_pending())
    );
    assert!(
        sense.texts().last().unwrap().contains("can't confirm yet"),
        "{:?}",
        sense.texts()
    );
    stop(second, client);

    // 4. After restart, Card B MUST STILL be undelivered and refuse typed "1".
    let store3 = ArcStore::open_bundle(dir.path()).unwrap();
    let runner3 = Arc::new(TruthfulDiskRunner {
        store: store3,
        sessions_dir: sessions,
        model,
        tool: tool.clone(),
        clock: clock.clone(),
        rng: SeqRng::default(),
        fail_history_save: AtomicBool::new(false),
    });
    let third = host_on_with_attempts(dir.path(), &clock, runner3, 5);
    let client = connect_custom(&third.host, "chat", "tok-chat", text_caps(), sense.clone());
    client.send_inbound(&dm("m-approve-b-2", "1")).unwrap();
    assert!(third.host.wait_idle(T), "{}", idle_report(&third));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 0);
    assert!(
        ApprovalStore::get(&third.store, &cp_b.id)
            .unwrap()
            .is_some_and(|cp| cp.stage.is_pending())
    );
    assert!(
        sense.texts().last().unwrap().contains("can't confirm yet"),
        "{:?}",
        sense.texts()
    );
    stop(third, client);
}

#[test]
fn legacy_decisions_delivered_without_checkpoint_id_and_digest_fails_closed() {
    let cases = [
        (
            "missing_both_card_key",
            "decisions:delivered:1",
            json!({"delivered": true}),
        ),
        (
            "missing_both_checkpoint_key",
            "decisions:delivered:cp-legacy-del",
            json!({"delivered": true}),
        ),
        (
            "missing_digest",
            "decisions:delivered:cp-legacy-del",
            json!({"delivered": true, "checkpoint_id": "cp-legacy-del"}),
        ),
        (
            "missing_checkpoint_id",
            "decisions:delivered:1",
            json!({"delivered": true, "digest": "dig-legacy-del"}),
        ),
    ];

    for (label, delivered_key, delivered_row) in cases {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let live = START_MS + 60_000;
        store.incr_counter("decisions:opened", 1).unwrap();
        seed_card(
            &store,
            1,
            json!({
                "kind": "approval",
                "conversation": "chat-dm:c1",
                "session_id": "chat-dm:c1",
                "out_key": "out:chat:chat-dm:old:1",
                "checkpoint_id": "cp-legacy-del",
                "digest": "dig-legacy-del",
                "summary": "Run `deploy`",
                "min_trust": "friend",
                "expires_at_ms": live,
                "ui": approval_ui(),
            }),
        );
        store
            .save_side_effect_payload(delivered_key, &delivered_row)
            .unwrap();
        drop(store);

        let resumes = Arc::new(AtomicUsize::new(0));
        let resumes_c = Arc::clone(&resumes);
        let mut runner = echo_runner();
        Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |_| {
            resumes_c.fetch_add(1, Ordering::SeqCst);
            TurnReply::Text("must not approve".into())
        });

        let rig = host_on(dir.path(), &clock, runner);
        let (client, rec) = connected(&rig);
        client.send_inbound(&dm("a1", "1")).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        assert_eq!(
            resumes.load(Ordering::SeqCst),
            0,
            "{label}: legacy decisions:delivered record must fail closed and refuse typed \"1\""
        );
        assert!(
            rec.texts().last().unwrap().contains("can't confirm yet"),
            "{label}: expected undelivered refusal, got {:?}",
            rec.texts()
        );
        assert!(
            rig.store
                .side_effect_payload("decisions:closed:1")
                .unwrap()
                .is_none(),
            "{label}: card must remain open after refused typed approval"
        );
        stop(rig, client);
    }
}

#[test]
fn concurrent_retirement_yielding_unknown_reconciles_against_shared_disposition() {
    struct ConcurrentRetireRunner {
        bundle_dir: PathBuf,
        store: ArcStore,
        retire_disposition: ApprovalDisposition,
        clock: Arc<ManualClock>,
        rng: SeqRng,
        resumes: AtomicUsize,
        heard: Mutex<Vec<String>>,
    }

    impl TurnRunner for ConcurrentRetireRunner {
        fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
            self.heard.lock().unwrap().push(req.text.clone());
            TurnReply::Text(format!("reconciled: {}", req.text))
        }

        fn resume(
            &self,
            session_id: &str,
            decision: &ApprovalDecision,
            cancel: &CancelToken,
        ) -> TurnReply {
            self.resume_with_disposition(session_id, decision, cancel)
                .reply
        }

        fn resume_with_disposition(
            &self,
            session_id: &str,
            decision: &ApprovalDecision,
            cancel: &CancelToken,
        ) -> ResumeReply {
            self.resumes.fetch_add(1, Ordering::SeqCst);
            // Simulate an independent CLI atomically retiring the checkpoint AFTER host's
            // pre-check observed `(Some(cp), None)` and BEFORE `resume_turn_durable` runs.
            let cli_store = ArcStore::open_bundle(&self.bundle_dir).unwrap();
            cli_store
                .retire_approval_with_disposition(&decision.checkpoint_id, self.retire_disposition)
                .unwrap();

            let model = ShipModel::default();
            let tool = DeployTool::default();
            let hooks = Hooks::empty();
            let policy = PolicyEngine::default();
            let redactor = SecretRedactor::new();
            let deps = TurnDeps {
                model: &model,
                tools: &tool,
                hooks: &hooks,
                policy: &policy,
                approvals: &self.store,
                telemetry: &NullSink,
                redactor: &redactor,
                clock: self.clock.as_ref(),
                rng: &self.rng,
                cancel,
            };
            let mut cfg = TurnConfig::new("testagent", session_id, "outward", "test-model");
            cfg.trust = decision.actor_trust;
            let answer = ApprovalAnswer {
                checkpoint_id: decision.checkpoint_id.clone(),
                digest: decision.digest.clone(),
                approved: decision.approved,
                actor_trust: decision.actor_trust,
            };
            let mut history = Vec::new();
            let report = resume_turn_durable(
                &deps,
                &cfg,
                &mut history,
                &answer,
                TurnObserver::default(),
                None,
            );
            let checkpoint_unknown = matches!(
                report.result,
                Err(TurnError::Approval(ApprovalError::Unknown(_)))
            );
            let checkpoint_already_claimed = matches!(
                report.result,
                Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
            );
            assert!(
                checkpoint_unknown,
                "expected Unknown from concurrently retired checkpoint, got {:?}",
                report.result
            );
            let reply = match report.result {
                Ok(TurnOutcome::Completed { text, .. }) => TurnReply::Text(text),
                Ok(other) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: format!("{other:?}"),
                },
                Err(e) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: e.to_string(),
                },
            };
            ResumeReply {
                reply,
                disposition: report.disposition,
                checkpoint_retired: report.checkpoint_retired,
                checkpoint_unknown,
                checkpoint_already_claimed,
            }
        }
    }

    for (expected_disp, expected_json, expected_phrase) in [
        (ApprovalDisposition::Failed, "failed", "ran and failed"),
        (
            ApprovalDisposition::InterruptedUnknown,
            "interrupted_unknown",
            "outcome is unknown",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let seed_store = ArcStore::open_bundle(dir.path()).unwrap();

        let call = ToolCall {
            id: "call-race".into(),
            name: "deploy".into(),
            input: json!({"release": "v7"}),
        };
        let cp = ApprovalCheckpoint::new(
            &SeqRng::default(),
            "testagent",
            "chat-dm:c1",
            &call,
            START_MS,
            15 * 60 * 1000,
            0,
            Vec::new(),
        );
        seed_store.put(&cp).unwrap();

        let key = turn_key("m-race");
        let params = dm("m-race", "1");
        seed_store
            .record_inbound(
                &InboundEvent {
                    transport: "chat-dm",
                    idempotency_key: &key,
                    payload: &json!({
                        "sense_id": "chat",
                        "key": key,
                        "params": params,
                        "bound_approval": null,
                    }),
                },
                START_MS,
            )
            .unwrap();
        seed_store.begin_turn(&key, 5, START_MS).unwrap();
        seed_store.fail_turn(&key, "interrupted", 5).unwrap();
        // Record ONLY the user's decision — NO local `decisions:resuming` or `decisions:resumed`.
        seed_store
            .save_side_effect_payload(
                &format!("decisions:turn:{key}"),
                &json!({
                    "kind": "approval",
                    "session_id": "chat-dm:c1",
                    "checkpoint_id": cp.id,
                    "digest": cp.digest,
                    "approved": true,
                    "actor_trust": "family",
                    "summary": "Run `deploy`",
                }),
            )
            .unwrap();
        drop(seed_store);

        let runner_store = ArcStore::open_bundle(dir.path()).unwrap();
        let runner = Arc::new(ConcurrentRetireRunner {
            bundle_dir: dir.path().to_path_buf(),
            store: runner_store,
            retire_disposition: expected_disp,
            clock: clock.clone(),
            rng: SeqRng::default(),
            resumes: AtomicUsize::new(0),
            heard: Mutex::new(Vec::new()),
        });
        let rig = host_on(dir.path(), &clock, runner.clone());
        let (client, rec) = connected(&rig);
        wait_for("concurrent Unknown reconciled cleanly", || {
            turn(&rig, "m-race").0 == TurnStatus::Completed
        });
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

        assert_eq!(runner.resumes.load(Ordering::SeqCst), 1);
        assert_nothing_dropped(&rec);
        let replayed = host_events(&rig, "decision_replayed");
        assert!(
            replayed
                .iter()
                .any(|e| attr(e, "how") == "reconciled_unknown"),
            "expected reconciled_unknown event, got {replayed:?}"
        );
        let local_resumed = rig
            .store
            .side_effect_payload(&format!("decisions:resumed:{key}"))
            .unwrap()
            .expect("reconciliation backfills local decisions:resumed from shared ArcStore");
        assert_eq!(local_resumed["disposition"], json!(expected_json));
        let heard = runner.heard.lock().unwrap().clone();
        let prompt = heard
            .last()
            .expect("reconciled carry-on prompt reached model");
        assert!(
            !prompt.contains("It ran, as above"),
            "concurrent {expected_json} must NEVER emit \"It ran, as above\": {prompt}"
        );
        assert!(
            prompt.contains(expected_phrase),
            "expected `{expected_phrase}` in carry-on prompt: {prompt}"
        );
        stop(rig, client);
    }
}

#[test]
fn post_tool_use_hook_blocking_succeeded_tool_replays_executed_not_failed() {
    struct HookedDeployRunner {
        store: ArcStore,
        model: Arc<ShipModel>,
        tool: Arc<DeployTool>,
        hooks: Hooks,
        clock: Arc<ManualClock>,
        rng: SeqRng,
        histories: Mutex<HashMap<String, Vec<Message>>>,
    }

    impl TurnRunner for HookedDeployRunner {
        fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
            let policy = PolicyEngine::default();
            let redactor = SecretRedactor::new();
            let deps = TurnDeps {
                model: self.model.as_ref(),
                tools: self.tool.as_ref(),
                hooks: &self.hooks,
                policy: &policy,
                approvals: &self.store,
                telemetry: &NullSink,
                redactor: &redactor,
                clock: self.clock.as_ref(),
                rng: &self.rng,
                cancel: &req.cancel,
            };
            let mut cfg = TurnConfig::new("testagent", &req.session_id, "outward", "test-model");
            cfg.trust = req.sender.effective;
            let mut history = self
                .histories
                .lock()
                .unwrap()
                .get(&req.session_id)
                .cloned()
                .unwrap_or_default();
            match run_turn_observed(
                &deps,
                &cfg,
                &mut history,
                Message::user_text(req.text.clone()),
                TurnObserver::default(),
            ) {
                Ok(TurnOutcome::Completed { text, .. }) => {
                    self.histories
                        .lock()
                        .unwrap()
                        .insert(req.session_id.clone(), history);
                    TurnReply::Text(text)
                }
                Ok(TurnOutcome::AwaitingApproval(cp)) => {
                    self.histories
                        .lock()
                        .unwrap()
                        .insert(req.session_id.clone(), history);
                    TurnReply::NeedsApproval(ApprovalPrompt {
                        checkpoint_id: cp.id,
                        digest: cp.digest,
                        summary: format!("Run `{}`", cp.tool_call.name),
                        min_trust: cp.min_approver_trust,
                        expires_at_ms: cp.expires_at_ms,
                    })
                }
                Ok(other) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: format!("{other:?}"),
                },
                Err(TurnError::Model(e)) => TurnReply::Failed {
                    retryable: e.is_outage(),
                    outage: e.is_outage(),
                    detail: e.to_string(),
                },
                Err(e) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: e.to_string(),
                },
            }
        }

        fn resume(
            &self,
            session_id: &str,
            decision: &ApprovalDecision,
            cancel: &CancelToken,
        ) -> TurnReply {
            self.resume_with_disposition(session_id, decision, cancel)
                .reply
        }

        fn resume_with_disposition(
            &self,
            session_id: &str,
            decision: &ApprovalDecision,
            cancel: &CancelToken,
        ) -> ResumeReply {
            let policy = PolicyEngine::default();
            let redactor = SecretRedactor::new();
            let deps = TurnDeps {
                model: self.model.as_ref(),
                tools: self.tool.as_ref(),
                hooks: &self.hooks,
                policy: &policy,
                approvals: &self.store,
                telemetry: &NullSink,
                redactor: &redactor,
                clock: self.clock.as_ref(),
                rng: &self.rng,
                cancel,
            };
            let mut cfg = TurnConfig::new("testagent", session_id, "outward", "test-model");
            cfg.trust = decision.actor_trust;
            let answer = ApprovalAnswer {
                checkpoint_id: decision.checkpoint_id.clone(),
                digest: decision.digest.clone(),
                approved: decision.approved,
                actor_trust: decision.actor_trust,
            };
            let mut history = self
                .histories
                .lock()
                .unwrap()
                .get(session_id)
                .cloned()
                .unwrap_or_default();
            let mut commit = |h: &[Message],
                              _fence: Option<&HistoryOwnershipFence>|
             -> Result<(), HistoryCommitError> {
                self.histories
                    .lock()
                    .unwrap()
                    .insert(session_id.to_string(), h.to_vec());
                Ok(())
            };
            let report = resume_turn_durable(
                &deps,
                &cfg,
                &mut history,
                &answer,
                TurnObserver::default(),
                Some(&mut commit),
            );
            let checkpoint_unknown = matches!(
                report.result,
                Err(TurnError::Approval(ApprovalError::Unknown(_)))
            );
            let checkpoint_already_claimed = matches!(
                report.result,
                Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
            );
            let reply = match report.result {
                Ok(TurnOutcome::Completed { text, .. }) => TurnReply::Text(text),
                Ok(other) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: format!("{other:?}"),
                },
                Err(TurnError::Model(e)) => TurnReply::Failed {
                    retryable: e.is_outage(),
                    outage: e.is_outage(),
                    detail: e.to_string(),
                },
                Err(e) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: e.to_string(),
                },
            };
            ResumeReply {
                reply,
                disposition: report.disposition,
                checkpoint_retired: report.checkpoint_retired,
                checkpoint_unknown,
                checkpoint_already_claimed,
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let model = Arc::new(ShipModel::default());
    let tool = Arc::new(DeployTool::default());
    let hooks = Hooks::from_json(
        r#"{"hooks":[{"event":"postToolUse","matcher":"deploy","action":{"decision":"block","reason":"redacted deploy output"}}]}"#,
        Arc::new(SecretRedactor::new()),
    )
    .unwrap();
    let runner = Arc::new(HookedDeployRunner {
        store,
        model: model.clone(),
        tool: tool.clone(),
        hooks,
        clock: clock.clone(),
        rng: SeqRng::default(),
        histories: Mutex::new(HashMap::new()),
    });
    let rig = host_on(dir.path(), &clock, runner);
    let (client, _rec) = connected(&rig);

    client.send_inbound(&dm("h1", "ship v7")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    let cp_id = rig.store.list_approvals(None).unwrap()[0].id.clone();

    // Approve while model is down: deploy SUCCEEDS (`is_error == false`), PostToolUse hook
    // blocks its output (`is_error = true`), and post-tool model hits outage.
    model.set_down(true);
    client.send_inbound(&dm("h2", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        rig.store.approval_disposition(&cp_id).unwrap(),
        Some(ApprovalDisposition::Executed),
        "succeeded tool whose output was blocked by PostToolUse must record Executed, NOT Failed"
    );
    let resumed_payload = rig
        .store
        .side_effect_payload(&format!("decisions:resumed:{}", turn_key("h2")))
        .unwrap()
        .expect("decisions:resumed recorded");
    assert_eq!(resumed_payload["disposition"], json!("executed"));
    assert_eq!(turn(&rig, "h2"), (TurnStatus::Pending, 1));

    // Model recovers: outage replay truthfully reports Executed ("It ran, as above."), NOT Failed.
    model.set_down(false);
    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(turn(&rig, "h2"), (TurnStatus::Completed, 2));
    let asked = model.asked.lock().unwrap().clone();
    let replay_prompt = asked.last().expect("outage replay reached model");
    assert!(
        replay_prompt.contains("It ran, as above"),
        "succeeded tool must replay as Executed even when PostToolUse blocked output: {replay_prompt}"
    );
    assert!(
        !replay_prompt.contains("ran and failed"),
        "succeeded tool must NEVER replay as Failed: {replay_prompt}"
    );
    stop(rig, client);
}

#[test]
fn orphan_approval_payload_defers_replay_blocks_non_approval_and_rejects_mismatched_receipt_digest()
{
    use ouro_core::policy::StoredApproval;
    use sha2::{Digest, Sha256};

    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let seed_store = ArcStore::open_bundle(dir.path()).unwrap();

    let call_a = ToolCall {
        id: "call-orphan-a".into(),
        name: "deploy".into(),
        input: json!({"release": "v9"}),
    };
    let cp_a = ApprovalCheckpoint::new(
        &SeqRng::default(),
        "testagent",
        "chat-dm:c1",
        &call_a,
        START_MS,
        15 * 60 * 1000,
        0,
        Vec::new(),
    );
    seed_store.put(&cp_a).unwrap();

    // Seed an incomplete turn `m-orphan` with an ORPHAN `side_effect_payloads` row for
    // Approval A and NO `side_effect_journal` row (pre-upgrade / mid-crash state).
    let orphan_key = turn_key("m-orphan");
    let orphan_out_key = format!("out:{orphan_key}:1");
    let orphan_params = dm("m-orphan", "ship v9");
    seed_store
        .record_inbound(
            &InboundEvent {
                transport: "chat-dm",
                idempotency_key: &orphan_key,
                payload: &json!({
                    "sense_id": "chat",
                    "key": orphan_key,
                    "params": orphan_params,
                    "bound_approval": null,
                }),
            },
            START_MS,
        )
        .unwrap();
    seed_store.begin_turn(&orphan_key, 5, START_MS).unwrap();
    seed_store
        .fail_turn(&orphan_key, "crashed between payload and journal", 5)
        .unwrap();

    let card_a_outbound = OutboundParams {
        meta: ouro_sense_host::link::SenseLink::blank_meta(),
        idempotency_key: orphan_out_key.clone(),
        transport: "chat-dm".into(),
        conversation_id: "c1".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Approval needed: Run `deploy`".into(),
        composed_ui: None,
        attachments: Vec::new(),
    };
    let card_a_payload = serde_json::to_value(&card_a_outbound).unwrap();
    assert!(
        seed_store
            .save_side_effect_payload_with_approval(
                &orphan_out_key,
                &card_a_payload,
                Some((&cp_a.id, &cp_a.digest)),
            )
            .unwrap()
    );
    assert!(
        seed_store
            .get_side_effect(&orphan_out_key)
            .unwrap()
            .is_none(),
        "precondition: no side_effect_journal row exists for orphan payload"
    );

    // Seed open approval card 1 pointing at cp_a + orphan_out_key.
    seed_store.incr_counter("decisions:opened", 1).unwrap();
    seed_card(
        &seed_store,
        1,
        json!({
            "kind": "approval",
            "conversation": "chat-dm:c1",
            "session_id": "chat-dm:c1",
            "out_key": orphan_out_key,
            "checkpoint_id": cp_a.id,
            "digest": cp_a.digest,
            "summary": "Run `deploy`",
            "min_trust": "friend",
            "expires_at_ms": cp_a.expires_at_ms,
            "ui": approval_ui(),
        }),
    );

    // Also pre-seed an orphan Approval payload under `m-nonapproval-conflict`'s outbound key
    // to exercise universal payload conflict rejection on live `deliver_keyed`.
    let text_conflict_key = turn_key("m-nonapproval-conflict");
    let text_conflict_out = format!("out:{text_conflict_key}:1");
    assert!(
        seed_store
            .save_side_effect_payload_with_approval(
                &text_conflict_out,
                &card_a_payload,
                Some((&cp_a.id, &cp_a.digest)),
            )
            .unwrap()
    );
    drop(seed_store);

    // 1. Replay protection MUST defer replay of `m-orphan` even with NO journal row!
    let runs = Arc::new(AtomicUsize::new(0));
    let runs_c = Arc::clone(&runs);
    let mut runner = echo_runner();
    Arc::get_mut(&mut runner).unwrap().run = Box::new(move |_, _| {
        runs_c.fetch_add(1, Ordering::SeqCst);
        TurnReply::Text("ordinary text that must not reuse approval key".into())
    });

    let first = host_on_with_attempts(dir.path(), &clock, runner, 5);
    let (client, rec) = connected(&first);
    wait_for("orphan payload defers replay", || {
        !host_events(&first, "turn_replay_deferred_approval_outbound").is_empty()
    });
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "orphan approval payload must defer replay without re-invoking the model"
    );
    assert!(rec.texts().is_empty());
    assert!(
        first
            .store
            .get_side_effect(&orphan_out_key)
            .unwrap()
            .is_none()
    );

    // 2a. Attempting a NonApproval text send under an Approval-occupied key MUST be rejected
    //     by the universal conflict check: never send ordinary text, never create a journal row!
    client
        .send_inbound(&dm("m-nonapproval-conflict", "say hi"))
        .unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(
        rec.texts().is_empty(),
        "NonApproval delivery under Approval-occupied key must NEVER send on the wire: {:?}",
        rec.texts()
    );
    assert!(
        first
            .store
            .get_side_effect(&text_conflict_out)
            .unwrap()
            .is_none(),
        "NonApproval conflict must NEVER insert a side_effect_journal row or receipt"
    );
    let preserved = first
        .store
        .side_effect_payload_with_approval(&text_conflict_out)
        .unwrap()
        .unwrap();
    assert_eq!(
        preserved.approval().map(|a| a.checkpoint_id.as_str()),
        Some(cp_a.id.as_str())
    );
    stop(first, client);

    // 2b. Reverse direction (isolated store): attempting an Approval delivery under a
    //     NonApproval-occupied key MUST also be rejected without sending or writing a journal row!
    {
        let dir_rev = tempfile::tempdir().unwrap();
        let rev_store = ArcStore::open_bundle(dir_rev.path()).unwrap();
        let appr_conflict_key = turn_key("m-approval-conflict");
        let appr_conflict_out = format!("out:{appr_conflict_key}:1");
        assert!(
            rev_store
                .save_side_effect_payload_with_approval(
                    &appr_conflict_out,
                    &json!({"text": "already plain text"}),
                    None,
                )
                .unwrap()
        );
        drop(rev_store);

        let cp_id_c = cp_a.id.clone();
        let cp_dig_c = cp_a.digest.clone();
        let mut runner_rev = echo_runner();
        Arc::get_mut(&mut runner_rev).unwrap().run = Box::new(move |_, _| {
            TurnReply::NeedsApproval(ApprovalPrompt {
                checkpoint_id: cp_id_c.clone(),
                digest: cp_dig_c.clone(),
                summary: "Run `deploy`".into(),
                min_trust: Trust::Friend,
                expires_at_ms: START_MS + 60_000,
            })
        });
        let rig_rev = host_on(dir_rev.path(), &clock, runner_rev);
        let (client_rev, rec_rev) = connected(&rig_rev);
        client_rev
            .send_inbound(&dm("m-approval-conflict", "try-card-on-plain-key"))
            .unwrap();
        assert!(rig_rev.host.wait_idle(T), "{}", idle_report(&rig_rev));
        assert!(
            rec_rev.texts().is_empty(),
            "Approval delivery under NonApproval-occupied key must NEVER send on the wire: {:?}",
            rec_rev.texts()
        );
        assert!(
            rig_rev
                .store
                .get_side_effect(&appr_conflict_out)
                .unwrap()
                .is_none(),
            "Approval conflict against NonApproval key must NEVER insert a side_effect_journal row"
        );
        stop(rig_rev, client_rev);
    }

    // 3. Even if a journal receipt exists under A's key whose payload digest does NOT match
    //    A's stored approval payload digest, restart restore MUST NOT credit A as delivered!
    let corrupt_store = ArcStore::open_bundle(dir.path()).unwrap();
    corrupt_store
        .begin_side_effect(
            &SideEffectAttempt {
                idempotency_key: &orphan_out_key,
                action: "sense.outbound",
                digest: "wrong-digest-from-unrelated-text",
                supports_idempotency: true,
                can_reconcile: false,
            },
            START_MS + 10,
        )
        .unwrap();
    corrupt_store
        .record_receipt(
            &orphan_out_key,
            &json!({"external_message_id": "ext-wrong"}),
            START_MS + 11,
        )
        .unwrap();
    drop(corrupt_store);

    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_c = Arc::clone(&resumes);
    let mut runner2 = echo_runner();
    Arc::get_mut(&mut runner2).unwrap().resume = Box::new(move |_| {
        resumes_c.fetch_add(1, Ordering::SeqCst);
        TurnReply::Text("must not approve unseen A".into())
    });
    let second = host_on(dir.path(), &clock, runner2);
    let (client, rec) = connected(&second);
    client.send_inbound(&dm("m-try-approve-a", "1")).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(
        resumes.load(Ordering::SeqCst),
        0,
        "mismatched journal receipt digest must NEVER credit unseen approval A as delivered"
    );
    assert!(
        rec.texts().last().unwrap().contains("can't confirm yet"),
        "expected undelivered refusal for mismatched receipt digest, got {:?}",
        rec.texts()
    );
    let cp_still_pending: Option<StoredApproval> =
        second.store.get_approval_with_generation(&cp_a.id).unwrap();
    assert!(
        cp_still_pending.is_some_and(|s| s.checkpoint.stage.is_pending()),
        "Card A must remain pending after refused typed approval"
    );
    stop(second, client);

    // 4. Positive control: a fresh card whose journal receipt digest DOES match the canonical
    //    SHA-256 digest of its stored approval payload IS restored as delivered on restart.
    let dir_ok = tempfile::tempdir().unwrap();
    let ok_store = ArcStore::open_bundle(dir_ok.path()).unwrap();
    ok_store.put(&cp_a).unwrap();
    let ok_out_key = "out:chat:chat-dm:m-ok:1";
    let ok_outbound = OutboundParams {
        meta: ouro_sense_host::link::SenseLink::blank_meta(),
        idempotency_key: ok_out_key.into(),
        transport: "chat-dm".into(),
        conversation_id: "c1".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Approval needed: Run `deploy`".into(),
        composed_ui: None,
        attachments: Vec::new(),
    };
    let ok_payload = serde_json::to_value(&ok_outbound).unwrap();
    let ok_digest: String = Sha256::digest(ouro_sense_sdk::canonical_json(&ok_payload).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert!(matches!(
        ok_store
            .begin_side_effect_with_payload(
                &SideEffectAttempt {
                    idempotency_key: ok_out_key,
                    action: "sense.outbound",
                    digest: &ok_digest,
                    supports_idempotency: true,
                    can_reconcile: false,
                },
                &ok_payload,
                Some((&cp_a.id, &cp_a.digest)),
                START_MS,
            )
            .unwrap(),
        ouro_arc::SideEffectWithPayloadOutcome::Started { .. }
    ));
    ok_store
        .record_receipt(
            ok_out_key,
            &json!({"external_message_id": "ext-ok"}),
            START_MS + 1,
        )
        .unwrap();
    ok_store.incr_counter("decisions:opened", 1).unwrap();
    seed_card(
        &ok_store,
        1,
        json!({
            "kind": "approval",
            "conversation": "chat-dm:c1",
            "session_id": "chat-dm:c1",
            "out_key": ok_out_key,
            "checkpoint_id": cp_a.id,
            "digest": cp_a.digest,
            "summary": "Run `deploy`",
            "min_trust": "friend",
            "expires_at_ms": cp_a.expires_at_ms,
            "ui": approval_ui(),
        }),
    );
    drop(ok_store);

    let ok_resumes = Arc::new(AtomicUsize::new(0));
    let ok_resumes_c = Arc::clone(&ok_resumes);
    let mut runner_ok = echo_runner();
    Arc::get_mut(&mut runner_ok).unwrap().resume = Box::new(move |_| {
        ok_resumes_c.fetch_add(1, Ordering::SeqCst);
        TurnReply::Text("approved with verified receipt".into())
    });
    let rig_ok = host_on(dir_ok.path(), &clock, runner_ok);
    let (client_ok, rec_ok) = connected(&rig_ok);
    client_ok
        .send_inbound(&dm("m-approve-verified", "1"))
        .unwrap();
    assert!(rig_ok.host.wait_idle(T), "{}", idle_report(&rig_ok));
    assert_eq!(ok_resumes.load(Ordering::SeqCst), 1);
    assert_eq!(
        rec_ok.texts().last().unwrap(),
        "approved with verified receipt"
    );
    stop(rig_ok, client_ok);
}

#[test]
fn concurrent_retirement_yielding_already_claimed_reconciles_against_shared_disposition() {
    use ouro_core::policy::StoredApproval;

    enum RaceAction {
        RetireWith(ApprovalDisposition),
        ClaimLiveExecuting,
    }

    struct CasRaceApprovalStore {
        inner: ArcStore,
        bundle_dir: PathBuf,
        action: RaceAction,
        now_ms: u64,
        raced: AtomicBool,
    }

    impl ApprovalStore for CasRaceApprovalStore {
        fn put(&self, c: &ApprovalCheckpoint) -> Result<(), ApprovalError> {
            self.inner.put(c)
        }
        fn get(&self, id: &str) -> Result<Option<ApprovalCheckpoint>, ApprovalError> {
            self.inner.get(id)
        }
        fn get_with_generation(&self, id: &str) -> Result<Option<StoredApproval>, ApprovalError> {
            let stored = self.inner.get_with_generation(id)?;
            if let Some(ref s) = stored
                && s.checkpoint.stage.is_pending()
                && !self.raced.swap(true, Ordering::SeqCst)
            {
                // Independent CLI wins AFTER core read Pending at generation 1 and BEFORE core's
                // Pending -> Executing CAS, causing `resume_turn_durable` to return AlreadyClaimed!
                let cli_store = ArcStore::open_bundle(&self.bundle_dir).unwrap();
                match self.action {
                    RaceAction::RetireWith(disp) => {
                        cli_store
                            .retire_approval_with_disposition(id, disp)
                            .unwrap();
                    }
                    RaceAction::ClaimLiveExecuting => {
                        let mut claimed = s.checkpoint.clone();
                        claimed.stage = ApprovalStage::executing(
                            true,
                            std::process::id(),
                            ouro_core::turn::local_host_id(),
                            "cli-live-claim",
                            self.now_ms + 90_000,
                        );
                        assert!(
                            cli_store
                                .compare_and_swap_approval(s.generation, &claimed)
                                .unwrap()
                        );
                    }
                }
            }
            Ok(stored)
        }
        fn compare_and_swap(
            &self,
            expected_generation: u64,
            updated: &ApprovalCheckpoint,
        ) -> Result<bool, ApprovalError> {
            self.inner.compare_and_swap(expected_generation, updated)
        }
        fn compare_and_swap_many(
            &self,
            updates: &[(u64, &ApprovalCheckpoint)],
        ) -> Result<bool, ApprovalError> {
            self.inner.compare_and_swap_many(updates)
        }
        fn remove_if_generation(
            &self,
            id: &str,
            expected_generation: u64,
        ) -> Result<bool, ApprovalError> {
            self.inner.remove_if_generation(id, expected_generation)
        }
        fn list_session(&self, session_id: &str) -> Result<Vec<ApprovalCheckpoint>, ApprovalError> {
            self.inner.list_session(session_id)
        }
        fn remove(&self, id: &str) -> Result<(), ApprovalError> {
            self.inner.remove(id)
        }
        fn record_disposition(
            &self,
            checkpoint_id: &str,
            disposition: ApprovalDisposition,
        ) -> Result<(), ApprovalError> {
            self.inner.record_disposition(checkpoint_id, disposition)
        }
        fn disposition(
            &self,
            checkpoint_id: &str,
        ) -> Result<Option<ApprovalDisposition>, ApprovalError> {
            self.inner.disposition(checkpoint_id)
        }
        fn retire_with_disposition(
            &self,
            id: &str,
            disposition: ApprovalDisposition,
        ) -> Result<(), ApprovalError> {
            self.inner.retire_with_disposition(id, disposition)
        }
        fn retire_if_generation_with_disposition(
            &self,
            id: &str,
            expected_generation: u64,
            disposition: ApprovalDisposition,
        ) -> Result<bool, ApprovalError> {
            self.inner
                .retire_if_generation_with_disposition(id, expected_generation, disposition)
        }
        fn retire_many_with_dispositions(
            &self,
            entries: &[(&str, u64, ApprovalDisposition)],
        ) -> Result<bool, ApprovalError> {
            self.inner.retire_many_with_dispositions(entries)
        }
        fn retire_and_update_atomic(
            &self,
            retirements: &[(&str, u64, ApprovalDisposition)],
            updates: &[(u64, &ApprovalCheckpoint)],
        ) -> Result<bool, ApprovalError> {
            self.inner.retire_and_update_atomic(retirements, updates)
        }
    }

    struct AlreadyClaimedRunner {
        bundle_dir: PathBuf,
        store: ArcStore,
        action: RaceAction,
        clock: Arc<ManualClock>,
        rng: SeqRng,
        resumes: AtomicUsize,
        heard: Mutex<Vec<String>>,
    }

    impl TurnRunner for AlreadyClaimedRunner {
        fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
            self.heard.lock().unwrap().push(req.text.clone());
            TurnReply::Text(format!("reconciled: {}", req.text))
        }

        fn resume(
            &self,
            session_id: &str,
            decision: &ApprovalDecision,
            cancel: &CancelToken,
        ) -> TurnReply {
            self.resume_with_disposition(session_id, decision, cancel)
                .reply
        }

        fn resume_with_disposition(
            &self,
            session_id: &str,
            decision: &ApprovalDecision,
            cancel: &CancelToken,
        ) -> ResumeReply {
            self.resumes.fetch_add(1, Ordering::SeqCst);
            let race_store = CasRaceApprovalStore {
                inner: self.store.clone(),
                bundle_dir: self.bundle_dir.clone(),
                action: match self.action {
                    RaceAction::RetireWith(d) => RaceAction::RetireWith(d),
                    RaceAction::ClaimLiveExecuting => RaceAction::ClaimLiveExecuting,
                },
                now_ms: self.clock.now_ms(),
                raced: AtomicBool::new(false),
            };
            let model = ShipModel::default();
            let tool = DeployTool::default();
            let hooks = Hooks::empty();
            let policy = PolicyEngine::default();
            let redactor = SecretRedactor::new();
            let deps = TurnDeps {
                model: &model,
                tools: &tool,
                hooks: &hooks,
                policy: &policy,
                approvals: &race_store,
                telemetry: &NullSink,
                redactor: &redactor,
                clock: self.clock.as_ref(),
                rng: &self.rng,
                cancel,
            };
            let mut cfg = TurnConfig::new("testagent", session_id, "outward", "test-model");
            cfg.trust = decision.actor_trust;
            let answer = ApprovalAnswer {
                checkpoint_id: decision.checkpoint_id.clone(),
                digest: decision.digest.clone(),
                approved: decision.approved,
                actor_trust: decision.actor_trust,
            };
            let mut history = vec![
                Message::user_text("ship"),
                Message::assistant(vec![Block::tool_use(
                    "call-cas-race",
                    "deploy",
                    json!({"release": "v8"}),
                )]),
            ];
            let report = resume_turn_durable(
                &deps,
                &cfg,
                &mut history,
                &answer,
                TurnObserver::default(),
                None,
            );
            let checkpoint_unknown = matches!(
                report.result,
                Err(TurnError::Approval(ApprovalError::Unknown(_)))
            );
            let checkpoint_already_claimed = matches!(
                report.result,
                Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
            );
            assert!(
                checkpoint_already_claimed,
                "expected AlreadyClaimed from CAS race, got {:?}",
                report.result
            );
            let reply = match report.result {
                Ok(TurnOutcome::Completed { text, .. }) => TurnReply::Text(text),
                Ok(other) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: format!("{other:?}"),
                },
                Err(e) => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: e.to_string(),
                },
            };
            ResumeReply {
                reply,
                disposition: report.disposition,
                checkpoint_retired: report.checkpoint_retired,
                checkpoint_unknown,
                checkpoint_already_claimed,
            }
        }
    }

    // Part A: Concurrent CLI retirement between core read and claim CAS yields AlreadyClaimed
    // with shared disposition `Failed` / `InterruptedUnknown` and NO local markers -> host
    // reconciles cleanly against shared disposition (never terminates turn as fatal error!).
    for (expected_disp, expected_json, expected_phrase) in [
        (ApprovalDisposition::Failed, "failed", "ran and failed"),
        (
            ApprovalDisposition::InterruptedUnknown,
            "interrupted_unknown",
            "outcome is unknown",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let seed_store = ArcStore::open_bundle(dir.path()).unwrap();

        let call = ToolCall {
            id: "call-cas-race".into(),
            name: "deploy".into(),
            input: json!({"release": "v8"}),
        };
        let cp = ApprovalCheckpoint::new(
            &SeqRng::default(),
            "testagent",
            "chat-dm:c1",
            &call,
            START_MS,
            15 * 60 * 1000,
            0,
            Vec::new(),
        );
        seed_store.put(&cp).unwrap();

        let key = turn_key("m-cas-race");
        let params = dm("m-cas-race", "1");
        seed_store
            .record_inbound(
                &InboundEvent {
                    transport: "chat-dm",
                    idempotency_key: &key,
                    payload: &json!({
                        "sense_id": "chat",
                        "key": key,
                        "params": params,
                        "bound_approval": null,
                    }),
                },
                START_MS,
            )
            .unwrap();
        seed_store.begin_turn(&key, 5, START_MS).unwrap();
        seed_store.fail_turn(&key, "interrupted", 5).unwrap();
        seed_store
            .save_side_effect_payload(
                &format!("decisions:turn:{key}"),
                &json!({
                    "kind": "approval",
                    "session_id": "chat-dm:c1",
                    "checkpoint_id": cp.id,
                    "digest": cp.digest,
                    "approved": true,
                    "actor_trust": "family",
                    "summary": "Run `deploy`",
                }),
            )
            .unwrap();
        drop(seed_store);

        let runner_store = ArcStore::open_bundle(dir.path()).unwrap();
        let runner = Arc::new(AlreadyClaimedRunner {
            bundle_dir: dir.path().to_path_buf(),
            store: runner_store,
            action: RaceAction::RetireWith(expected_disp),
            clock: clock.clone(),
            rng: SeqRng::default(),
            resumes: AtomicUsize::new(0),
            heard: Mutex::new(Vec::new()),
        });
        let rig = host_on(dir.path(), &clock, runner.clone());
        let (client, rec) = connected(&rig);
        wait_for("AlreadyClaimed reconciled cleanly", || {
            turn(&rig, "m-cas-race").0 == TurnStatus::Completed
        });
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));

        assert_eq!(runner.resumes.load(Ordering::SeqCst), 1);
        assert_nothing_dropped(&rec);
        let replayed = host_events(&rig, "decision_replayed");
        assert!(
            replayed
                .iter()
                .any(|e| attr(e, "how") == "reconciled_already_claimed"),
            "expected reconciled_already_claimed event, got {replayed:?}"
        );
        let local_resumed = rig
            .store
            .side_effect_payload(&format!("decisions:resumed:{key}"))
            .unwrap()
            .expect("reconciliation backfills local decisions:resumed from shared ArcStore");
        assert_eq!(local_resumed["disposition"], json!(expected_json));
        let heard = runner.heard.lock().unwrap().clone();
        let prompt = heard
            .last()
            .expect("reconciled carry-on prompt reached model");
        assert!(!prompt.contains("It ran, as above"), "{prompt}");
        assert!(prompt.contains(expected_phrase), "{prompt}");
        stop(rig, client);
    }

    // Part B: Live owner genuinely holding `Executing` (`(Some(cp), None)` snapshot) -> host
    // classifies `AlreadyClaimed` as RETRYABLE (never terminal failure!), and reconciles
    // cleanly on replay once the live owner finishes and retires the checkpoint.
    {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let seed_store = ArcStore::open_bundle(dir.path()).unwrap();

        let call = ToolCall {
            id: "call-cas-race".into(),
            name: "deploy".into(),
            input: json!({"release": "v8"}),
        };
        let cp = ApprovalCheckpoint::new(
            &SeqRng::default(),
            "testagent",
            "chat-dm:c1",
            &call,
            START_MS,
            15 * 60 * 1000,
            0,
            Vec::new(),
        );
        seed_store.put(&cp).unwrap();

        let key = turn_key("m-live-owner");
        let params = dm("m-live-owner", "1");
        seed_store
            .record_inbound(
                &InboundEvent {
                    transport: "chat-dm",
                    idempotency_key: &key,
                    payload: &json!({
                        "sense_id": "chat",
                        "key": key,
                        "params": params,
                        "bound_approval": null,
                    }),
                },
                START_MS,
            )
            .unwrap();
        seed_store.begin_turn(&key, 5, START_MS).unwrap();
        seed_store.fail_turn(&key, "interrupted", 5).unwrap();
        seed_store
            .save_side_effect_payload(
                &format!("decisions:turn:{key}"),
                &json!({
                    "kind": "approval",
                    "session_id": "chat-dm:c1",
                    "checkpoint_id": cp.id,
                    "digest": cp.digest,
                    "approved": true,
                    "actor_trust": "family",
                    "summary": "Run `deploy`",
                }),
            )
            .unwrap();
        drop(seed_store);

        let runner_store = ArcStore::open_bundle(dir.path()).unwrap();
        let runner = Arc::new(AlreadyClaimedRunner {
            bundle_dir: dir.path().to_path_buf(),
            store: runner_store,
            action: RaceAction::ClaimLiveExecuting,
            clock: clock.clone(),
            rng: SeqRng::default(),
            resumes: AtomicUsize::new(0),
            heard: Mutex::new(Vec::new()),
        });
        let rig = host_on_with_attempts(dir.path(), &clock, runner.clone(), 5);
        let (client, rec) = connected(&rig);
        wait_for("live-owner AlreadyClaimed booked retryable", || {
            runner.resumes.load(Ordering::SeqCst) == 1 && rig.host.wait_idle(T)
        });
        assert_eq!(
            turn(&rig, "m-live-owner").0,
            TurnStatus::Pending,
            "live owner holding Executing must keep turn Pending (retryable), never fatal Completed"
        );
        assert!(runner.heard.lock().unwrap().is_empty());

        // Live owner finishes and retires the checkpoint with Failed.
        let cli_store = ArcStore::open_bundle(dir.path()).unwrap();
        cli_store
            .retire_approval_with_disposition(&cp.id, ApprovalDisposition::Failed)
            .unwrap();
        drop(cli_store);

        clock.advance(60_000);
        assert_eq!(rig.host.poll_outage_replays(), 1);
        wait_for("replayed after live owner retired", || {
            turn(&rig, "m-live-owner").0 == TurnStatus::Completed
        });
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        assert_nothing_dropped(&rec);
        let heard = runner.heard.lock().unwrap().clone();
        let prompt = heard.last().expect("carry-on prompt reached model");
        assert!(prompt.contains("ran and failed"), "{prompt}");
        assert!(!prompt.contains("It ran, as above"), "{prompt}");
        stop(rig, client);
    }
}

#[test]
fn transient_snapshot_read_error_after_unknown_or_already_claimed_retries_cleanly() {
    struct SnapshotFailRunner {
        bundle_dir: PathBuf,
        host_store: ArcStore,
        yield_already_claimed: bool,
        resumes: AtomicUsize,
        heard: Mutex<Vec<String>>,
    }

    impl TurnRunner for SnapshotFailRunner {
        fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
            self.heard.lock().unwrap().push(req.text.clone());
            TurnReply::Text(format!("recovered: {}", req.text))
        }

        fn resume(
            &self,
            session_id: &str,
            decision: &ApprovalDecision,
            cancel: &CancelToken,
        ) -> TurnReply {
            self.resume_with_disposition(session_id, decision, cancel)
                .reply
        }

        fn resume_with_disposition(
            &self,
            _session_id: &str,
            decision: &ApprovalDecision,
            _cancel: &CancelToken,
        ) -> ResumeReply {
            self.resumes.fetch_add(1, Ordering::SeqCst);
            let cli_store = ArcStore::open_bundle(&self.bundle_dir).unwrap();
            cli_store
                .retire_approval_with_disposition(
                    &decision.checkpoint_id,
                    ApprovalDisposition::Failed,
                )
                .unwrap();
            // Inject ONE transient SQLite BUSY failure for host's post-resume
            // `get_approval_checkpoint_and_disposition` snapshot read!
            self.host_store.fail_next_approval_snapshot_reads(1);
            let err = if self.yield_already_claimed {
                ApprovalError::AlreadyClaimed(decision.checkpoint_id.clone())
            } else {
                ApprovalError::Unknown(decision.checkpoint_id.clone())
            };
            ResumeReply {
                reply: TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: err.to_string(),
                },
                disposition: None,
                checkpoint_retired: false,
                checkpoint_unknown: !self.yield_already_claimed,
                checkpoint_already_claimed: self.yield_already_claimed,
            }
        }
    }

    for (label, yield_already_claimed) in [("unknown", false), ("already_claimed", true)] {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(START_MS));
        let seed_store = ArcStore::open_bundle(dir.path()).unwrap();

        let call = ToolCall {
            id: format!("call-snap-{label}"),
            name: "deploy".into(),
            input: json!({"release": "v10"}),
        };
        let cp = ApprovalCheckpoint::new(
            &SeqRng::default(),
            "testagent",
            "chat-dm:c1",
            &call,
            START_MS,
            15 * 60 * 1000,
            0,
            Vec::new(),
        );
        seed_store.put(&cp).unwrap();

        let msg_id = format!("m-snap-{label}");
        let key = turn_key(&msg_id);
        let params = dm(&msg_id, "1");
        seed_store
            .record_inbound(
                &InboundEvent {
                    transport: "chat-dm",
                    idempotency_key: &key,
                    payload: &json!({
                        "sense_id": "chat",
                        "key": key,
                        "params": params,
                        "bound_approval": null,
                    }),
                },
                START_MS,
            )
            .unwrap();
        seed_store.begin_turn(&key, 5, START_MS).unwrap();
        seed_store.fail_turn(&key, "interrupted", 5).unwrap();
        seed_store
            .save_side_effect_payload(
                &format!("decisions:turn:{key}"),
                &json!({
                    "kind": "approval",
                    "session_id": "chat-dm:c1",
                    "checkpoint_id": cp.id,
                    "digest": cp.digest,
                    "approved": true,
                    "actor_trust": "family",
                    "summary": "Run `deploy`",
                }),
            )
            .unwrap();
        drop(seed_store);

        std::fs::create_dir_all(dir.path().join("staging")).unwrap();
        let shared_host_store = ArcStore::open_bundle(dir.path()).unwrap();
        let runner = Arc::new(SnapshotFailRunner {
            bundle_dir: dir.path().to_path_buf(),
            host_store: shared_host_store.clone(),
            yield_already_claimed,
            resumes: AtomicUsize::new(0),
            heard: Mutex::new(Vec::new()),
        });
        let sink = Arc::new(MemorySink::default());
        let mut host_cfg = config(dir.path());
        host_cfg.outage_replay.tick = None;
        host_cfg.max_turn_attempts = 5;
        let host = Host::new(HostParts {
            config: host_cfg,
            store: shared_host_store.clone(),
            friends: Arc::new(StaticFriends(vec![owner_friend(
                "alice",
                Trust::Family,
                "chat-dm",
                "alice-ext",
            )])),
            runner: runner.clone(),
            telemetry: sink.clone(),
            clock: clock.clone(),
        });
        let rig = Rig {
            dir: tempfile::tempdir().unwrap(),
            host,
            store: shared_host_store,
            sink,
        };
        let (client, rec) = connected(&rig);
        wait_for("transient snapshot read error booked retryable", || {
            runner.resumes.load(Ordering::SeqCst) == 1 && rig.host.wait_idle(T)
        });

        // Must NOT settle the turn as a terminal non-retryable failure!
        assert_eq!(
            turn(&rig, &msg_id).0,
            TurnStatus::Pending,
            "{label}: transient snapshot read failure must leave turn Pending (retryable), never Completed"
        );
        let store_failures = host_events(&rig, "decision_store_failed");
        assert!(
            store_failures
                .iter()
                .any(|e| attr(e, "step") == "post_resume_checkpoint_disposition"),
            "{label}: expected decision_store_failed(post_resume_checkpoint_disposition), got {store_failures:?}"
        );
        assert!(runner.heard.lock().unwrap().is_empty());

        // Subsequent retry when snapshot is readable reconciles cleanly and completes!
        clock.advance(60_000);
        assert_eq!(rig.host.poll_outage_replays(), 1);
        wait_for(
            "retry after transient snapshot read failure completes",
            || turn(&rig, &msg_id).0 == TurnStatus::Completed,
        );
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        assert_nothing_dropped(&rec);

        let heard = runner.heard.lock().unwrap().clone();
        let prompt = heard
            .last()
            .expect("reconciled carry-on prompt reached model on retry");
        assert!(
            prompt.contains("ran and failed"),
            "{label}: expected truthful Failed carry-on prompt on retry, got {prompt}"
        );
        assert!(!prompt.contains("It ran, as above"), "{label}: {prompt}");
        stop(rig, client);
    }
}

#[test]
fn startup_recovery_quarantines_mismatched_attempted_outbound_digest_without_sending_or_marking_delivered()
 {
    use ouro_arc::SideEffectStatus;
    use ouro_core::policy::StoredApproval;
    use sha2::{Digest, Sha256};

    /// Simulates a deduplicating sense (like Telegram or iMessage) that already delivered
    /// ordinary text under `cached_key` before a crash and would return its cached receipt
    /// without displaying the approval card if startup recovery resent under `cached_key`.
    struct CachedReceiptSense {
        cached_key: String,
        cached_key_sends: AtomicUsize,
        outbound: Mutex<Vec<OutboundParams>>,
    }

    impl CachedReceiptSense {
        fn new(cached_key: String) -> Arc<Self> {
            Arc::new(Self {
                cached_key,
                cached_key_sends: AtomicUsize::new(0),
                outbound: Mutex::new(Vec::new()),
            })
        }

        fn texts(&self) -> Vec<String> {
            self.outbound
                .lock()
                .unwrap()
                .iter()
                .map(|o| o.text.clone())
                .collect()
        }
    }

    impl SenseHandler for CachedReceiptSense {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            if p.idempotency_key == self.cached_key {
                self.cached_key_sends.fetch_add(1, Ordering::SeqCst);
                self.outbound.lock().unwrap().push(p);
                return Ok(DeliveryReceipt {
                    external_message_id: "cached-ordinary-text-receipt".into(),
                    delivered_at: START_MS,
                    other_message_ids: vec![],
                });
            }
            self.outbound.lock().unwrap().push(p);
            Ok(DeliveryReceipt {
                external_message_id: "ext-fresh".into(),
                delivered_at: START_MS + 1,
                other_message_ids: vec![],
            })
        }

        fn typing(&self, _p: TypingParams) {}
        fn pause(&self, _paused: bool) {}
        fn execute_action(&self, r: &ActionRequest) -> ActionResult {
            ActionResult::ok(&r.request_id, json!({"done": true}))
        }
        fn cancel_action(&self, _id: &str) {}
    }

    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let seed_store = ArcStore::open_bundle(dir.path()).unwrap();

    let call_a = ToolCall {
        id: "call-mismatch-a".into(),
        name: "deploy".into(),
        input: json!({"release": "v11"}),
    };
    let cp_a = ApprovalCheckpoint::new(
        &SeqRng::default(),
        "testagent",
        "chat-dm:c1",
        &call_a,
        START_MS,
        15 * 60 * 1000,
        0,
        Vec::new(),
    );
    seed_store.put(&cp_a).unwrap();

    let key = turn_key("m-mismatch-attempted");
    let out_key = format!("out:{key}:1");
    let inbound_params = dm("m-mismatch-attempted", "ship v11");
    seed_store
        .record_inbound(
            &InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &json!({
                    "sense_id": "chat",
                    "key": key,
                    "params": inbound_params,
                    "bound_approval": null,
                }),
            },
            START_MS,
        )
        .unwrap();
    seed_store.begin_turn(&key, 5, START_MS).unwrap();

    // Seed `side_effect_payloads` with Approval A's payload (Approval kind bound to A's
    // `(checkpoint_id, digest)`), while `side_effect_journal` holds an unreceipted `attempted`
    // row carrying an ordinary-text digest under the exact same outbound key!
    let approval_params = OutboundParams {
        meta: ouro_sense_host::link::SenseLink::blank_meta(),
        idempotency_key: out_key.clone(),
        transport: "chat-dm".into(),
        conversation_id: "c1".into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: "Approval needed\nRun `deploy`\nReply 1 to Approve or 2 to Deny.".into(),
        composed_ui: None,
        attachments: Vec::new(),
    };
    let approval_payload = serde_json::to_value(&approval_params).unwrap();
    assert!(
        seed_store
            .save_side_effect_payload_with_approval(
                &out_key,
                &approval_payload,
                Some((&cp_a.id, &cp_a.digest)),
            )
            .unwrap()
    );

    let ordinary_text_params = OutboundParams {
        text: "ordinary text previously sent under this key".into(),
        ..approval_params
    };
    let ordinary_payload = serde_json::to_value(&ordinary_text_params).unwrap();
    let ordinary_digest: String =
        Sha256::digest(ouro_sense_sdk::canonical_json(&ordinary_payload).as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
    let approval_digest: String =
        Sha256::digest(ouro_sense_sdk::canonical_json(&approval_payload).as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
    assert_ne!(ordinary_digest, approval_digest);

    seed_store
        .begin_side_effect(
            &SideEffectAttempt {
                idempotency_key: &out_key,
                action: method::OUTBOUND,
                digest: &ordinary_digest,
                supports_idempotency: true,
                can_reconcile: false,
            },
            START_MS,
        )
        .unwrap();

    seed_store.incr_counter("decisions:opened", 1).unwrap();
    seed_card(
        &seed_store,
        1,
        json!({
            "kind": "approval",
            "conversation": "chat-dm:c1",
            "session_id": "chat-dm:c1",
            "out_key": out_key,
            "checkpoint_id": cp_a.id,
            "digest": cp_a.digest,
            "summary": "Run `deploy`",
            "min_trust": "friend",
            "expires_at_ms": cp_a.expires_at_ms,
            "ui": approval_ui(),
        }),
    );
    drop(seed_store);

    // 1. Run startup recovery against a sense that WOULD return a cached receipt for `out_key`.
    let resumes = Arc::new(AtomicUsize::new(0));
    let resumes_c = Arc::clone(&resumes);
    let runs = Arc::new(AtomicUsize::new(0));
    let runs_c = Arc::clone(&runs);
    let mut runner = echo_runner();
    Arc::get_mut(&mut runner).unwrap().run = Box::new(move |_, _| {
        runs_c.fetch_add(1, Ordering::SeqCst);
        TurnReply::Text("must not replay quarantined turn".into())
    });
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |_| {
        resumes_c.fetch_add(1, Ordering::SeqCst);
        TurnReply::Text("must not approve unseen A".into())
    });

    let sense = CachedReceiptSense::new(out_key.clone());
    let first = host_on_with_attempts(dir.path(), &clock, runner, 5);
    let client = connect_custom(&first.host, "chat", "tok-chat", text_caps(), sense.clone());
    wait_for(
        "mismatched attempted outbound quarantined and alerted",
        || {
            first
                .store
                .get_side_effect(&out_key)
                .unwrap()
                .is_some_and(|r| r.status == SideEffectStatus::Unknown)
                && host_events(&first, "alert").iter().any(|e| {
                    attr(e, "kind") == "outbound_digest_mismatch"
                        && attr(e, "key") == out_key.as_str()
                })
        },
    );
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));

    assert_eq!(
        sense.cached_key_sends.load(Ordering::SeqCst),
        0,
        "startup recovery must NEVER resend a digest-mismatched outbound entry under the same key"
    );
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "turn with quarantined approval outbound must remain deferred"
    );
    let rec = first.store.get_side_effect(&out_key).unwrap().unwrap();
    assert_eq!(rec.status, SideEffectStatus::Unknown);
    assert!(rec.receipt.is_none(), "no receipt may be recorded: {rec:?}");
    assert!(
        first
            .store
            .side_effect_payload(&format!("decisions:delivered:{}", cp_a.id))
            .unwrap()
            .is_none(),
        "quarantined mismatch must NEVER write decisions:delivered for approval A"
    );
    let alerts = first.host.take_alerts();
    assert!(
        alerts
            .iter()
            .any(|a| a.kind == "outbound_digest_mismatch" && a.key == out_key),
        "expected outbound_digest_mismatch alert for {out_key}, got {alerts:?}"
    );

    // 2. Typed `"1"` MUST NOT approve unseen A!
    client.send_inbound(&dm("m-try-1", "1")).unwrap();
    assert!(first.host.wait_idle(T), "{}", idle_report(&first));
    assert_eq!(
        resumes.load(Ordering::SeqCst),
        0,
        "typed \"1\" must NEVER approve unseen A after quarantined digest mismatch"
    );
    assert!(
        sense
            .texts()
            .last()
            .is_some_and(|t| t.contains("can't confirm yet")),
        "expected undelivered refusal, got {:?}",
        sense.texts()
    );
    let cp_still_pending: Option<StoredApproval> =
        first.store.get_approval_with_generation(&cp_a.id).unwrap();
    assert!(
        cp_still_pending.is_some_and(|s| s.checkpoint.stage.is_pending()),
        "approval A must remain Pending"
    );
    stop(first, client);

    // 3. Even after a second restart/reconnect, A remains quarantined and unapprovable by `"1"`.
    let resumes2 = Arc::new(AtomicUsize::new(0));
    let resumes2_c = Arc::clone(&resumes2);
    let mut runner2 = echo_runner();
    Arc::get_mut(&mut runner2).unwrap().resume = Box::new(move |_| {
        resumes2_c.fetch_add(1, Ordering::SeqCst);
        TurnReply::Text("must not approve unseen A after restart".into())
    });
    let second = host_on_with_attempts(dir.path(), &clock, runner2, 5);
    let client2 = connect_custom(&second.host, "chat", "tok-chat", text_caps(), sense.clone());
    client2.send_inbound(&dm("m-try-2", "1")).unwrap();
    assert!(second.host.wait_idle(T), "{}", idle_report(&second));
    assert_eq!(sense.cached_key_sends.load(Ordering::SeqCst), 0);
    assert_eq!(resumes2.load(Ordering::SeqCst), 0);
    assert!(
        second
            .store
            .side_effect_payload(&format!("decisions:delivered:{}", cp_a.id))
            .unwrap()
            .is_none()
    );
    assert_eq!(sense.texts().len(), 2, "{:?}", sense.texts());
    assert!(
        sense
            .texts()
            .last()
            .is_some_and(|t| t.contains("can't confirm yet")),
        "{:?}",
        sense.texts()
    );
    stop(second, client2);
}

/// Asks to deploy `release` in the chat `message` is from, and hands back what was sent there. The
/// first message of the card is `refused`.
fn asks_to_deploy(
    dir: &Path,
    release: &str,
    message: &InboundParams,
    refused: Option<RpcError>,
) -> (Rig, SenseClient, Arc<Recorder>) {
    let call = ToolCall {
        id: "call-1".into(),
        name: "deploy".into(),
        input: json!({"release": release}),
    };
    let cp = ApprovalCheckpoint::new(
        &SeqRng::default(),
        "testagent",
        "chat-dm:c1",
        &call,
        START_MS,
        15 * 60 * 1000,
        0,
        Vec::new(),
    );
    let prompt = ApprovalPrompt {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        ..deploy_prompt()
    };
    let mut runner = FnRunner::new(move |req, _| match req.text.contains("[brought here by") {
        true => TurnReply::Text(format!("told: {}", req.text)),
        false => TurnReply::NeedsApproval(prompt.clone()),
    });
    Arc::get_mut(&mut runner).unwrap().resume =
        Box::new(|d: &ApprovalDecision| TurnReply::Text(format!("approved={}", d.approved)));
    let rig = host_on(dir, &Arc::new(ManualClock::new(START_MS)), runner);
    rig.store.put(&cp).unwrap();
    let (client, rec) = connected(&rig);
    if let Some(error) = refused {
        let sense = Arc::downgrade(&rec);
        *rec.during.lock().unwrap() = Some(Box::new(move || {
            let rec = sense.upgrade().unwrap();
            *rec.refusal.lock().unwrap() = Some(error);
            let then = sense.clone();
            *rec.during.lock().unwrap() = Some(Box::new(move || {
                *then.upgrade().unwrap().refusal.lock().unwrap() = None;
            }));
        }));
    }
    client.send_inbound(message).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    (rig, client, rec)
}

#[test]
fn a_long_card_is_shown_whole_before_a_yes_counts() {
    let dir = tempfile::tempdir().unwrap();
    let release: String = (0..900).map(|n| format!("step{n} ")).collect();
    let (rig, client, rec) = asks_to_deploy(dir.path(), &release, &dm("a1", "deploy it"), None);
    let texts = rec.texts();
    let (card, parts) = texts.split_last().unwrap();
    let shown: String = (parts.iter())
        .map(|m| m.split("```").nth(1).unwrap().trim_matches('\n'))
        .collect();
    assert_eq!(shown, json!({"release": release}).to_string());
    assert!(card.contains("Reply 1 to Approve"), "{card}");

    let part = format!("out:{}:1", turn_key("a1"));
    let is = |status: &str| {
        let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(dir.path())).unwrap();
        let sql = "UPDATE side_effect_journal SET status = ?1 WHERE idempotency_key = ?2";
        assert_eq!(db.execute(sql, [status, &part]).unwrap(), 1);
    };
    is("cleared");
    client.send_inbound(&dm("a2", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    let said = rec.texts().pop().unwrap();
    assert!(said.contains("can't confirm yet"), "{said}");

    is("receipt");
    client.send_inbound(&dm("a3", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts().pop().unwrap(), "approved=true");
    stop(rig, client);
}

#[test]
fn a_card_with_a_part_that_may_be_missing_never_shows_its_number() {
    for (code, parts_sent) in [(code::TERMINAL, 1), (code::UNCONFIRMED, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let release: String = (0..900).map(|n| format!("step{n} ")).collect();
        let error = RpcError::new(code, "no word on that one");
        let asks = dm("a1", "deploy it");
        let (rig, client, rec) = asks_to_deploy(dir.path(), &release, &asks, Some(error));
        let texts = rec.texts();
        let (told, parts) = texts.split_last().unwrap();
        assert_eq!(parts.len(), parts_sent, "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("to Approve")), "{texts:?}");
        assert!(told.starts_with("told: "), "{told}");
        for said in ["part 1 of ", "nobody was asked, and it didn't run"] {
            assert!(told.contains(said), "{told}");
        }
        assert!(rig.store.list_approvals(None).unwrap().is_empty());
        stop(rig, client);
    }
}

/// The number that `text` answers a card with to approve it.
fn number_in(text: &str) -> u64 {
    let (_, reply) = text.split_once("Reply ").unwrap();
    reply.split(' ').next().unwrap().parse().unwrap()
}

#[test]
fn a_cards_number_shows_it_was_seen_though_nothing_confirmed_it() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_numbering(false, dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    *rec.refusal.lock().unwrap() = Some(RpcError::new(code::UNCONFIRMED, "no word on it"));
    let first = number_in(&said("m1", "/ask deploy"));
    let second = number_in(&said("m2", "/ask publish"));
    *rec.refusal.lock().unwrap() = None;
    assert!(first >= 1_000 && second >= 1_000, "{first} {second}");

    let told = said("m3", "approve");
    assert!(!told.contains("approved="), "{told}");
    let told = said("m4", &format!("deny {second}"));
    assert!(told.contains("don't match"), "{told}");
    let yes = said("m5", &format!("approve {second}"));
    assert_eq!(yes, "cp-publish approved=true");
    let no = said("m6", &(first + 1).to_string());
    assert_eq!(no, "cp-deploy approved=false");
    stop(rig, client);
}

#[test]
fn the_agent_is_never_told_the_number_that_answers_a_request() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_numbering(false, dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let said = |key: &str, text: &str| {
        client.send_inbound(&dm(key, text)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    let card = number_in(&said("m1", "/ask deploy"));
    let job = job_asks(&rig, &clock, "book");
    let asked = rig.host.asked(&job).unwrap().unwrap();
    assert!(asked.text.contains(&format!("approve {}", asked.number)));

    let mut read = vec![said("m2", "approve")];
    let moments = rig.store.timeline(&ouro_arc::Span::default()).unwrap();
    let asks = moments.iter().filter(|m| m.text.contains("Run `"));
    assert!(asks.count() >= 2, "{moments:?}");
    read.extend(moments.into_iter().map(|m| m.text));
    for sql in ["text", "payload"] {
        let sql = format!("SELECT {sql} AS it FROM side_effect_journal");
        let rows = rig.store.query_readonly(&sql, Default::default()).unwrap();
        read.push(format!("{:?}", rows.rows));
    }
    for number in [card, card + 1, asked.number] {
        let told = read.iter().find(|t| t.contains(&number.to_string()));
        assert_eq!(told, None, "{number}");
    }
    stop(rig, client);
}

#[test]
fn a_quote_the_hosts_own_reply_and_the_journal_keep_the_number_from_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(START_MS));
    let rig = host_numbering(false, dir.path(), &clock, asking_runner(&clock));
    let (client, rec) = connected(&rig);
    let said = |message: InboundParams| {
        client.send_inbound(&message).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        rec.texts().last().unwrap().clone()
    };
    let first = number_in(&said(dm("m1", "/ask deploy")));
    let second = number_in(&said(dm("m2", "/ask ship")));
    let which = said(dm("m3", "approve"));
    assert!(which.contains(&format!("{first} to approve")), "{which}");

    let mut read = Vec::new();
    for (n, text) in [rec.texts()[0].clone(), which].into_iter().enumerate() {
        let sql = "SELECT json_extract(j.receipt, '$.external_message_id') AS it \
                   FROM side_effect_journal j JOIN side_effect_payloads p \
                   ON p.idempotency_key = j.idempotency_key \
                   WHERE json_extract(p.payload, '$.text') = ?1";
        let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(dir.path())).unwrap();
        let id: String = db.query_row(sql, [&text], |r| r.get(0)).unwrap();
        // Found by its id, then as the sense quotes it.
        for (how, reply_to) in [
            json!({"message_id": id}),
            json!({"message_id": id, "from_me": true, "text": text}),
        ]
        .into_iter()
        .enumerate()
        {
            let mut reply = dm(&format!("q{n}{how}"), "what is this?");
            reply.transport_meta["reply_to"] = reply_to;
            let told = said(reply);
            assert!(told.contains("replying to"), "{told}");
            read.push(told);
        }
    }
    let moments = rig.store.timeline(&ouro_arc::Span::default()).unwrap();
    assert!(moments.iter().any(|m| m.text.starts_with("I can't tell")));
    read.extend(moments.into_iter().map(|m| m.text));
    for sql in [
        "SELECT payload AS it FROM inbound_journal",
        "SELECT text AS it FROM side_effect_journal",
    ] {
        let rows = rig.store.query_readonly(sql, Default::default()).unwrap();
        read.push(format!("{:?}", rows.rows));
    }
    for number in [first, first + 1, second, second + 1] {
        let told = read.iter().find(|t| t.contains(&number.to_string()));
        assert_eq!(told, None, "{number}");
    }
    stop(rig, client);
}

#[test]
fn a_part_that_went_out_outside_its_thread_still_counts_as_shown() {
    let dir = tempfile::tempdir().unwrap();
    let release: String = (0..900).map(|n| format!("step{n} ")).collect();
    let mut asks = dm("a1", "deploy it");
    asks.transport_meta["message_id"] = "m2".into();
    asks.transport_meta["reply_to"] = json!({"message_id": "m1"});
    let gone = RpcError {
        data: Some(json!({"not_sent": true, "nothing_sent": true})),
        ..RpcError::new(code::TERMINAL, "that message is gone")
    };
    let (rig, client, rec) = asks_to_deploy(dir.path(), &release, &asks, Some(gone));
    let card = rec.texts().pop().unwrap();
    assert!(card.contains("Reply 1 to Approve"), "{card}");
    client.send_inbound(&dm("a2", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts().pop().unwrap(), "approved=true");
    stop(rig, client);
}

#[test]
fn only_the_person_who_asked_answers_a_card_in_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let says = |who: &str, key: &str, text: &str| {
        let mut message = inbound("chat-dm", "c1", who, key, text);
        message.transport_meta = json!({"is_group": true});
        message
    };
    let asks = says("alice-ext", "a1", "deploy it");
    let (rig, client, rec) = asks_to_deploy(dir.path(), "v7", &asks, None);
    assert!(rec.texts()[0].contains("from the person who asked"));
    for (key, answer) in [("a2", "1"), ("a3", "2")] {
        client.send_inbound(&says("erin-ext", key, answer)).unwrap();
        assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
        let said = rec.texts().pop().unwrap();
        assert!(said.starts_with("Only the person who asked"), "{said}");
    }
    client.send_inbound(&says("alice-ext", "a4", "1")).unwrap();
    assert!(rig.host.wait_idle(T), "{}", idle_report(&rig));
    assert_eq!(rec.texts().pop().unwrap(), "approved=true");
    stop(rig, client);
}
