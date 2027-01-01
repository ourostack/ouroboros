//! The agent loop's contracts for concurrent reads, live steering, step checkpoints, cut-off
//! replies and sub-agents that always reach a terminal state.

use crate::patience::{PATIENCE, eventually, until};
use ouro_core::breaker::*;
use ouro_core::exec::*;
use ouro_core::hooks::Hooks;
use ouro_core::message::*;
use ouro_core::policy::*;
use ouro_core::redact::SecretRedactor;
use ouro_core::subagent::*;
use ouro_core::telemetry::*;
use ouro_core::turn::*;
use ouro_core::waiting::Waiting;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

type Reply = Result<Vec<ModelEvent>, ModelError>;
type RequestHook = Box<dyn Fn(usize, &CancelToken) + Send + Sync>;

/// Plays scripted replies in order, records each request, and can act on the turn's token
/// while a request is in flight.
struct Scripted {
    replies: Mutex<VecDeque<Reply>>,
    seen: Mutex<Vec<ModelRequest>>,
    on_request: Option<RequestHook>,
}

impl Scripted {
    fn new(replies: Vec<Vec<ModelEvent>>) -> Self {
        Self::with_replies(replies.into_iter().map(Ok).collect())
    }

    fn with_replies(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::default(),
            on_request: None,
        }
    }

    fn on_request(mut self, hook: impl Fn(usize, &CancelToken) + Send + Sync + 'static) -> Self {
        self.on_request = Some(Box::new(hook));
        self
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.seen.lock().unwrap().clone()
    }
}

impl ModelExecutor for Scripted {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let n = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(req.clone());
            seen.len()
        };
        if let Some(hook) = &self.on_request {
            hook(n, cancel);
        }
        let next = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(say("(script exhausted)")));
        Ok(Box::new(next?.into_iter().map(Ok)))
    }
}

fn say(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta(text.into()),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

fn cut(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta(text.into()),
        ModelEvent::Stop(StopReason::MaxTokens),
    ]
}

fn calls(list: &[(&str, &str, Value)]) -> Vec<ModelEvent> {
    let mut events: Vec<ModelEvent> = list
        .iter()
        .map(|(id, name, input)| {
            ModelEvent::Block(ContentBlock::tool_use(*id, *name, input.clone()))
        })
        .collect();
    events.push(ModelEvent::Stop(StopReason::ToolUse));
    events
}

/// Lets callers wait for each other, keyed by name; `meet` is false if the others never came.
#[derive(Default)]
struct Rendezvous {
    arrived: Mutex<HashMap<String, usize>>,
    changed: Condvar,
}

impl Rendezvous {
    fn meet(&self, key: &str, of: usize) -> bool {
        let mut arrived = self.arrived.lock().unwrap();
        *arrived.entry(key.to_string()).or_default() += 1;
        self.changed.notify_all();
        let deadline = Instant::now() + PATIENCE;
        while arrived[key] < of {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            arrived = self.changed.wait_timeout(arrived, left).unwrap().0;
        }
        true
    }
}

/// Tools that log when each call starts and ends, so tests can see what overlapped.
struct Lab {
    log: Mutex<Vec<String>>,
    log_changed: Condvar,
    approved: Mutex<Vec<(String, bool)>>,
    active: AtomicUsize,
    peak: AtomicUsize,
    /// The turn each call was of.
    turns: Mutex<Vec<Option<i64>>>,
    rendezvous: Rendezvous,
    /// The running turn's token, for tools that steer or cancel it.
    turn: CancelToken,
}

impl Lab {
    fn new(turn: CancelToken) -> Self {
        Self {
            log: Mutex::default(),
            log_changed: Condvar::new(),
            approved: Mutex::default(),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            turns: Mutex::default(),
            rendezvous: Rendezvous::default(),
            turn,
        }
    }

    fn record(&self, entry: String) {
        self.log.lock().unwrap().push(entry);
        self.log_changed.notify_all();
    }

    fn wait_for_log(&self, entry: &str) -> bool {
        let deadline = Instant::now() + PATIENCE;
        let mut log = self.log.lock().unwrap();
        while !log.iter().any(|e| e == entry) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            log = self.log_changed.wait_timeout(log, left).unwrap().0;
        }
        true
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn started(&self, id: &str) -> bool {
        self.log().iter().any(|e| *e == format!("start:{id}"))
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    fn approved(&self, id: &str) -> bool {
        self.approved
            .lock()
            .unwrap()
            .iter()
            .any(|(call, approved)| call == id && *approved)
    }
}

impl ToolExecutor for Lab {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("read", "read", json!({})),
            ToolDescriptor::new("poll_status", "poll", json!({})),
            ToolDescriptor::new("rest", "end the turn", json!({})),
            ToolDescriptor::new("web_search", "search", json!({})),
            ToolDescriptor::new("steer", "steer the turn", json!({})),
            ToolDescriptor::new("tap", "a note from another session", json!({})),
            ToolDescriptor::new("warn", "the work may already be done", json!({})),
            ToolDescriptor::new("wait_for_cancel", "wait for cancel", json!({})),
            ToolDescriptor::new("stop", "cancel the turn", json!({}))
                .with_effect(Effect::Write, false),
            ToolDescriptor::new("write_note", "note", json!({})).with_effect(Effect::Write, false),
            ToolDescriptor::new("deploy", "deploy", json!({}))
                .with_effect(Effect::Consequential, false),
            ToolDescriptor::new("run", "run a command", json!({}))
                .with_effect(Effect::Consequential, false)
                .with_repeatable(),
            ToolDescriptor::new("send_money", "pay", json!({}))
                .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        self.record(format!("start:{}", call.id));
        let turn = ouro_core::telemetry::Turn::current().map(|turn| turn.id);
        self.turns.lock().unwrap().push(turn);
        self.approved
            .lock()
            .unwrap()
            .push((call.id.clone(), ctx.approved));
        let input = &call.input;
        let out = match call.name.as_str() {
            "read" => {
                let met = match input.get("meet").and_then(Value::as_str) {
                    Some(key)
                        if self
                            .rendezvous
                            .meet(key, input["of"].as_u64().unwrap() as usize) =>
                    {
                        "together"
                    }
                    _ => "alone",
                };
                if let Some(ms) = input.get("sleep_ms").and_then(Value::as_u64) {
                    std::thread::sleep(Duration::from_millis(ms));
                }
                match input.get("after").and_then(Value::as_str) {
                    Some(entry) if !self.wait_for_log(entry) => {
                        ToolOutcome::error(format!("timed out waiting for `{entry}`"))
                    }
                    _ => ToolOutcome::ok(format!("{}:{met}", input["tag"].as_str().unwrap())),
                }
            }
            "poll_status" => ToolOutcome::ok("pending"),
            "rest" => ToolOutcome::ok("rested"),
            "web_search" => ToolOutcome::error("search backend down"),
            "steer" => {
                self.turn.steer(input["text"].as_str().unwrap());
                ToolOutcome::ok("noted")
            }
            "tap" => {
                let urgent = input["urgent"] == true;
                let text = input["text"].as_str().unwrap();
                self.turn.steer_note(text, Some(&call.id), urgent);
                ToolOutcome::ok("noted")
            }
            "warn" => {
                let text = input["text"].as_str().unwrap();
                self.turn.steer_warning(text, &call.id);
                ToolOutcome::ok("noted")
            }
            "stop" => {
                self.turn.cancel();
                ToolOutcome::ok("stopping")
            }
            "wait_for_cancel" => {
                let end = Instant::now() + PATIENCE;
                while !cancel.is_cancelled() && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(5));
                }
                ToolOutcome::ok(if cancel.is_cancelled() {
                    "saw cancel"
                } else {
                    "no cancel"
                })
            }
            "write_note" => ToolOutcome::ok("written"),
            "deploy" => ToolOutcome::ok("deployed"),
            "send_money" => ToolOutcome::ok("sent"),
            other => ToolOutcome::error(format!("no tool `{other}`")),
        };
        self.record(format!("end:{}", call.id));
        self.active.fetch_sub(1, Ordering::SeqCst);
        out
    }
}

struct Rig {
    model: Scripted,
    tools: Lab,
    hooks: Hooks,
    policy: PolicyEngine,
    approvals: MemoryApprovalStore,
    sink: MemorySink,
    redactor: Arc<SecretRedactor>,
    clock: ManualClock,
    rng: SeqRng,
    cancel: CancelToken,
}

impl Rig {
    fn new(model: Scripted) -> Self {
        let cancel = CancelToken::new();
        Self {
            model,
            tools: Lab::new(cancel.clone()),
            hooks: Hooks::empty(),
            policy: PolicyEngine::default(),
            approvals: MemoryApprovalStore::default(),
            sink: MemorySink::default(),
            redactor: Arc::new(SecretRedactor::new()),
            clock: ManualClock::new(1_000),
            rng: SeqRng::default(),
            cancel,
        }
    }

    fn deps(&self) -> TurnDeps<'_> {
        TurnDeps {
            model: &self.model,
            tools: &self.tools,
            hooks: &self.hooks,
            policy: &self.policy,
            approvals: &self.approvals,
            telemetry: &self.sink,
            redactor: &self.redactor,
            clock: &self.clock,
            rng: &self.rng,
            cancel: &self.cancel,
        }
    }

    fn run(&self, cfg: &TurnConfig, history: &mut Vec<Message>) -> TurnOutcome {
        run_turn(&self.deps(), cfg, history, Message::user_text("go")).unwrap()
    }

    fn events(&self, name: &str) -> Vec<TelemetryEvent> {
        self.sink
            .events()
            .into_iter()
            .filter(|e| e.name == name)
            .collect()
    }
}

fn cfg() -> TurnConfig {
    TurnConfig::new("bundle-1", "session-1", "outward", "test-model")
}

fn tool_results(m: &Message) -> Vec<(String, String, bool)> {
    m.content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => Some((tool_use_id.clone(), content.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

fn texts(m: &Message) -> Vec<String> {
    m.content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn result(id: &str, content: &str, is_error: bool) -> (String, String, bool) {
    (id.into(), content.into(), is_error)
}

// ---- Concurrent reads ----

#[test]
fn consecutive_reads_run_together_and_land_in_call_order() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            (
                "r1",
                "read",
                json!({"tag": "one", "meet": "all", "of": 3, "after": "end:r2"}),
            ),
            (
                "r2",
                "read",
                json!({"tag": "two", "meet": "all", "of": 3, "after": "end:r3"}),
            ),
            (
                "r3",
                "read",
                json!({"tag": "three", "meet": "all", "of": 3}),
            ),
        ]),
        say("done"),
    ]));
    let mut history = Vec::new();
    let out = rig.run(&cfg(), &mut history);
    assert!(matches!(out, TurnOutcome::Completed { ref text, .. } if text == "done"));
    assert_eq!(
        tool_results(&history[2]),
        [
            result("r1", "one:together", false),
            result("r2", "two:together", false),
            result("r3", "three:together", false),
        ]
    );
    // They finished last-first, yet the results keep the order the model asked in.
    let ends: Vec<String> = rig
        .tools
        .log()
        .into_iter()
        .filter(|e| e.starts_with("end:"))
        .collect();
    assert_eq!(ends, ["end:r3", "end:r2", "end:r1"]);
    assert_eq!(rig.tools.peak(), 3);
    let batches = rig.events("tool_batch");
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].attrs.get("calls"), Some(&json!(3)));
}

#[test]
fn writes_and_consequential_calls_run_alone_in_call_order() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            ("r1", "read", json!({"tag": "a"})),
            ("w1", "write_note", json!({})),
            ("r2", "read", json!({"tag": "b", "meet": "pair", "of": 2})),
            ("r3", "read", json!({"tag": "c", "meet": "pair", "of": 2})),
            ("d1", "deploy", json!({})),
            ("r4", "read", json!({"tag": "d"})),
        ]),
        say("done"),
    ]));
    let mut history = Vec::new();
    rig.run(&cfg(), &mut history);
    let log = rig.tools.log();
    let at = |e: &str| log.iter().position(|x| x == e).unwrap();
    assert!(at("end:r1") < at("start:w1"));
    assert!(at("end:w1") < at("start:r2") && at("end:w1") < at("start:r3"));
    assert!(at("end:r2") < at("start:d1") && at("end:r3") < at("start:d1"));
    assert!(at("end:d1") < at("start:r4"));
    assert_eq!(
        tool_results(&history[2]),
        [
            result("r1", "a:alone", false),
            result("w1", "written", false),
            result("r2", "b:together", false),
            result("r3", "c:together", false),
            result("d1", "deployed", false),
            result("r4", "d:alone", false),
        ]
    );
}

#[test]
pub(crate) fn a_tool_that_panics_fails_its_call_and_the_one_beside_it_still_answers() {
    let rig = Rig::new(Scripted::new(vec![
        // Without a tag, `read` panics.
        calls(&[
            ("r1", "read", json!({})),
            ("r2", "read", json!({"tag": "two"})),
        ]),
        say("done"),
    ]));
    let mut history = Vec::new();
    let out = rig.run(&cfg(), &mut history);
    assert!(matches!(out, TurnOutcome::Completed { ref text, .. } if text == "done"));
    let said = format!("{:?}", tool_results(&history[2]));
    assert!(said.contains("the tool hit a bug"), "{said}");
    assert!(said.contains("Option::unwrap()"), "{said}");
    assert!(said.contains("two:alone"), "{said}");
}

#[test]
fn max_parallel_reads_caps_each_batch() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            (
                "r1",
                "read",
                json!({"tag": "1", "meet": "first", "of": 2, "sleep_ms": 30}),
            ),
            (
                "r2",
                "read",
                json!({"tag": "2", "meet": "first", "of": 2, "sleep_ms": 30}),
            ),
            (
                "r3",
                "read",
                json!({"tag": "3", "meet": "second", "of": 2, "sleep_ms": 30}),
            ),
            (
                "r4",
                "read",
                json!({"tag": "4", "meet": "second", "of": 2, "sleep_ms": 30}),
            ),
        ]),
        say("done"),
    ]));
    let mut capped = cfg();
    capped.max_parallel_reads = 2;
    let mut history = Vec::new();
    rig.run(&capped, &mut history);
    assert!(
        tool_results(&history[2])
            .iter()
            .all(|(_, content, _)| content.ends_with(":together"))
    );
    assert_eq!(rig.tools.peak(), 2);
    let turn = rig.events("turn_start")[0].attrs["turn_id"].as_i64();
    assert_eq!(*rig.tools.turns.lock().unwrap(), [turn; 4]);

    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            ("r1", "read", json!({"tag": "1", "sleep_ms": 10})),
            ("r2", "read", json!({"tag": "2", "sleep_ms": 10})),
        ]),
        say("done"),
    ]));
    let mut one_by_one = cfg();
    one_by_one.max_parallel_reads = 1;
    rig.run(&one_by_one, &mut Vec::new());
    assert_eq!(rig.tools.peak(), 1);
    assert!(rig.events("tool_batch").is_empty());
}

#[test]
fn an_approval_after_a_read_batch_suspends_with_its_results_then_resumes_in_order() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            ("r1", "read", json!({"tag": "a", "meet": "pair", "of": 2})),
            ("r2", "read", json!({"tag": "b", "meet": "pair", "of": 2})),
            ("s1", "send_money", json!({"amount": 5})),
            ("r3", "read", json!({"tag": "c"})),
        ]),
        say("paid"),
    ]));
    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) = rig.run(&cfg(), &mut history) else {
        panic!("expected an approval checkpoint");
    };
    assert_eq!(cp.call_index, 2);
    assert_eq!(
        tool_results(&Message::user(cp.completed.clone())),
        [
            result("r1", "a:together", false),
            result("r2", "b:together", false),
        ]
    );
    assert!(!rig.tools.started("s1") && !rig.tools.started("r3"));

    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Friend,
    };
    let mut checkpoints = Vec::new();
    let mut on_step = |h: &[Message]| checkpoints.push(h.len());
    let observer = TurnObserver {
        on_step_complete: Some(&mut on_step),
        news: None,
        ..TurnObserver::default()
    };
    let out = resume_turn_observed(&rig.deps(), &cfg(), &mut history, &answer, observer).unwrap();
    assert!(matches!(out, TurnOutcome::Completed { ref text, .. } if text == "paid"));
    assert_eq!(checkpoints, [3, 4]);
    let ids: Vec<String> = tool_results(&history[2]).into_iter().map(|r| r.0).collect();
    assert_eq!(ids, ["r1", "r2", "s1", "r3"]);
    assert!(rig.tools.approved("s1"));
}

#[derive(Debug)]
struct BringsNothing;

impl Brings for BringsNothing {
    fn with(&self, _: &str, _: &CancelToken) -> Option<String> {
        None
    }
}

#[test]
fn a_call_that_ended_is_told_before_the_next_one_starts() {
    let batch = [
        ("w1", "write_note", json!({})),
        ("w2", "write_note", json!({})),
        ("w3", "write_note", json!({})),
    ];
    for waits in [false, true] {
        let rig = Rig::new(Scripted::new(vec![calls(&batch), say("ok")]));
        let mut cfg = cfg();
        cfg.brings = waits.then(|| Arc::new(BringsNothing) as Arc<dyn Brings>);
        let mut ended = Vec::new();
        let mut on_call_end = |result: &ContentBlock| {
            let id = tool_results(&Message::user(vec![result.clone()]))[0]
                .0
                .clone();
            let started: Vec<_> = ["w1", "w2", "w3"].map(|c| rig.tools.started(c)).into();
            ended.push((id, started));
        };
        let observer = TurnObserver {
            on_call_end: Some(&mut on_call_end),
            ..TurnObserver::default()
        };
        let mut history = Vec::new();
        let go = Message::user_text("go");
        run_turn_observed(&rig.deps(), &cfg, &mut history, go, observer).unwrap();
        // The last one's result is saved with the whole step, unless that may have to wait.
        let mut told = vec![
            ("w1".to_string(), vec![true, false, false]),
            ("w2".to_string(), vec![true, true, false]),
        ];
        if waits {
            told.push(("w3".to_string(), vec![true, true, true]));
        }
        assert_eq!(ended, told);
    }
}

#[test]
fn a_loop_break_inside_a_batch_keeps_results_that_ran_and_skips_the_rest() {
    let ids: Vec<String> = (0..51).map(|i| format!("p{i}")).collect();
    let mut batch: Vec<_> = ids
        .iter()
        .map(|id| (id.as_str(), "poll_status", json!({})))
        .collect();
    batch.push(("w1", "write_note", json!({})));
    let rig = Rig::new(Scripted::new(vec![calls(&batch)]));
    let mut history = Vec::new();
    let out = rig.run(&cfg(), &mut history);
    assert!(
        matches!(
            out,
            TurnOutcome::LoopBroken {
                reason: BreakReason::NoProgress,
                ..
            }
        ),
        "{out:?}"
    );
    let results = tool_results(&history[2]);
    assert_eq!(results.len(), 52);
    assert_eq!(results[1], result("p1", "pending", false));
    assert_eq!(results[51], result("w1", "skipped: tool loop broken", true));
    assert!(!rig.tools.started("w1"));
}

// ---- Cancellation ----

#[test]
fn cancelling_mid_message_skips_calls_that_have_not_started() {
    let rig = Rig::new(Scripted::new(vec![calls(&[
        ("w1", "stop", json!({})),
        ("r1", "read", json!({"tag": "a"})),
        ("r2", "read", json!({"tag": "b"})),
    ])]));
    let mut history = Vec::new();
    assert_eq!(rig.run(&cfg(), &mut history), TurnOutcome::Cancelled);
    assert_eq!(
        tool_results(&history[2]),
        [
            result("w1", "stopping", false),
            result("r1", "skipped: cancelled", true),
            result("r2", "skipped: cancelled", true),
        ]
    );
    assert!(!rig.tools.started("r1") && !rig.tools.started("r2"));
}

#[test]
fn tools_receive_the_turns_cancel_token() {
    let rig = Rig::new(Scripted::new(vec![calls(&[(
        "c1",
        "wait_for_cancel",
        json!({}),
    )])]));
    let token = rig.cancel.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        token.cancel();
    });
    let mut history = Vec::new();
    let out = rig.run(&cfg(), &mut history);
    canceller.join().unwrap();
    assert_eq!(out, TurnOutcome::Cancelled);
    assert_eq!(
        tool_results(&history[2]),
        [result("c1", "saw cancel", false)]
    );
}

// ---- Steering ----

#[test]
fn steering_is_shared_by_clones_and_drained_in_order() {
    let token = CancelToken::new();
    let host = token.clone();
    host.steer("first");
    host.steer("  ");
    host.steer("second");
    assert!(token.has_steering());
    assert_eq!(token.take_steering(), ["first", "second"]);
    assert!(!host.has_steering() && host.take_steering().is_empty());
    assert!(!token.is_cancelled());
    host.cancel();
    assert!(token.is_cancelled());
}

#[test]
fn only_the_person_this_turn_answers_has_a_waiting_message() {
    let token = CancelToken::new();
    token.steer("urgent guidance");
    token.steer_news("another session's news", vec![]);
    token.steer_note("an urgent note", Some("note"), true);
    token.steer_warning("hold changes", "warning");
    token.steer_overheard("someone in another thread");
    assert!(token.has_steering());
    assert!(!token.has_waiting_message());
    let child = token.child();
    child.steer_said("what time is the van?", vec![], 0);
    assert!(token.has_waiting_message());
    token.take_steering();
    assert!(!child.has_waiting_message());
}

#[test]
fn guidance_queued_before_the_turn_reaches_the_first_request() {
    let rig = Rig::new(Scripted::new(vec![say("ok")]));
    rig.cancel.steer("use metric units");
    let mut history = Vec::new();
    rig.run(&cfg(), &mut history);
    let first = &rig.model.requests()[0];
    let last = first.messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(texts(last), ["go", "use metric units"]);
    let steered = rig.events("turn_steered");
    assert_eq!(steered.len(), 1);
    assert_eq!(steered[0].attrs.get("count"), Some(&json!(1)));
    assert!(!rig.cancel.has_steering());
}

#[derive(Debug)]
struct AskFirst;

impl Remind for AskFirst {
    fn before(&self, _: &ToolCall, seen: &[&ContentBlock]) -> Option<String> {
        seen.is_empty().then(|| "Ask Oli first.".into())
    }
}

#[test]
fn a_call_made_again_waits_for_what_holds_any_other() {
    let call = ToolCall {
        id: "w1".into(),
        name: "write_note".into(),
        input: json!({}),
    };
    let again = |rig: &Rig, cfg: &TurnConfig, safe: bool| {
        let made = make_again(&rig.deps(), cfg, &[], &call, |_| safe);
        let ran = rig
            .tools
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l == "start:w1");
        let said = made.map(|b| match b {
            ContentBlock::ToolResult { content, .. } => content,
            other => panic!("{other:?}"),
        });
        (ran, said)
    };
    let rig = || Rig::new(Scripted::new(Vec::new()));
    let (ran, said) = again(&rig(), &cfg(), true);
    assert_eq!((ran, said.as_deref()), (true, Some("written")));

    let warned = rig();
    warned.cancel.steer_warning("Oli knows already.", "warning");
    let (ran, said) = again(&warned, &cfg(), true);
    assert!(!ran && said.unwrap().starts_with("skipped"));

    let mut reminded = cfg();
    reminded.remind = Some(Arc::new(AskFirst));
    let (ran, said) = again(&rig(), &reminded, true);
    assert!(!ran && said.unwrap().contains("Ask Oli first."));

    assert_eq!(again(&rig(), &cfg(), false), (false, None));
}

#[test]
fn news_is_asked_for_with_the_guidance_that_just_came() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[("t1", "steer", json!({"text": "also check the logs"}))]),
        say(""),
        say("ok"),
    ]));
    let mut heard = Vec::new();
    let mut news = |history: &[Message], step: &mut NewsStep| {
        heard.push((
            texts(history.last().unwrap()).join(" "),
            step.guided,
            step.tool_result,
        ));
        Ok(vec![format!("news {}", heard.len())])
    };
    let observer = TurnObserver {
        news: Some(&mut news),
        ..TurnObserver::default()
    };
    let mut history = Vec::new();
    let mut chat = cfg();
    chat.rest_enabled = true;
    chat.chat = Some(json!({"sense": "teams", "conversation_id": "chat-1"}));
    run_turn_observed(
        &rig.deps(),
        &chat,
        &mut history,
        Message::user_text("go"),
        observer,
    )
    .unwrap();
    assert_eq!(
        heard,
        [
            ("go".to_string(), false, false),
            ("also check the logs".to_string(), true, true),
            ("also check the logs news 2".to_string(), false, false),
        ]
    );
    let second = &rig.model.requests()[1];
    let last = second.messages.last().unwrap();
    assert_eq!(texts(last), ["also check the logs", "news 2"]);
}

#[test]
fn a_saved_step_leaves_only_later_guidance_in_the_mailbox() {
    let rig = Rig::new(Scripted::new(vec![say("ok")]));
    rig.cancel.steer_note("first", Some("note:helper:1"), true);
    let mut news = |_: &[Message], _: &mut NewsStep| {
        rig.cancel.steer_note("later", Some("note:helper:2"), true);
        Ok(Vec::new())
    };
    let mut saved = Vec::new();
    let mut checkpoint = |history: &[Message]| {
        if rig.model.requests().is_empty() {
            saved.push((texts(&history[0]), rig.cancel.steer_notes()));
        }
    };
    run_turn_observed(
        &rig.deps(),
        &cfg(),
        &mut Vec::new(),
        Message::user_text("go"),
        TurnObserver {
            news: Some(&mut news),
            on_step_complete: Some(&mut checkpoint),
            ..TurnObserver::default()
        },
    )
    .unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].0, ["go", "first"]);
    assert_eq!(saved[0].1.read, ["note:helper:1"]);
    assert_eq!(saved[0].1.unread, ["note:helper:2"]);
    assert_eq!(rig.cancel.take_steering(), ["later"]);
}

#[test]
fn unreadable_waiting_notes_stop_the_step_before_the_model_is_called() {
    let rig = Rig::new(Scripted::new(vec![say("ok")]));
    let picture = ContentBlock::media("test:menu", "image/png", Some("menu".into()));
    rig.cancel.steer_with("first", vec![picture.clone()]);
    rig.cancel.steer_note("second", Some("note:helper:2"), true);
    let mut saved = Vec::new();
    let mut checkpoint = |history: &[Message]| saved = history.to_vec();
    let mut news = |history: &[Message], _: &mut NewsStep| {
        assert_eq!(
            texts(history.last().unwrap()),
            ["continue", "first", "second"]
        );
        rig.cancel.steer("third");
        Err("cannot read waiting notes".to_string())
    };
    let observer = TurnObserver {
        news: Some(&mut news),
        on_step_complete: Some(&mut checkpoint),
        ..TurnObserver::default()
    };
    let mut history = Vec::new();
    let error = run_turn_observed(
        &rig.deps(),
        &cfg(),
        &mut history,
        Message::user_text("continue"),
        observer,
    )
    .unwrap_err();
    assert!(
        matches!(error, TurnError::HistoryPersist(detail) if detail == "cannot read waiting notes")
    );
    assert!(rig.model.requests().is_empty());
    assert!(saved.is_empty(), "no checkpoint for a failed read");
    assert_eq!(history, [Message::user_text("continue")]);
    assert!(rig.cancel.steer_notes().read.is_empty());
    assert_eq!(rig.cancel.steer_notes().unread, ["note:helper:2"]);
    assert!(rig.events("turn_steered").is_empty());

    // Retry from the actual checkpoint, not the failed attempt's working history.
    let mut checkpoints = Vec::new();
    let mut save = |h: &[Message]| checkpoints.push(h.to_vec());
    let observer = TurnObserver {
        on_step_complete: Some(&mut save),
        ..TurnObserver::default()
    };
    run_turn_observed(
        &rig.deps(),
        &cfg(),
        &mut saved,
        Message::user_text("continue"),
        observer,
    )
    .unwrap();
    let expected = vec![
        ContentBlock::text("continue"),
        ContentBlock::text("first"),
        picture,
        ContentBlock::text("second"),
        ContentBlock::text("third"),
    ];
    assert_eq!(rig.model.requests().len(), 1);
    assert_eq!(rig.model.requests()[0].messages[0].content, expected);
    assert_eq!(checkpoints[0][0].content, expected);
    assert_eq!(checkpoints[0][0].read_notes, ["note:helper:2"]);
    assert!(rig.cancel.take_guidance().is_empty());
    assert_eq!(rig.cancel.steer_notes().read, ["note:helper:2"]);
}

#[test]
fn failed_news_after_approval_retries_from_the_tool_checkpoint_with_guidance_once() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[("s1", "send_money", json!({"amount": 5}))]),
        say("finished"),
    ]));
    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) = rig.run(&cfg(), &mut history) else {
        panic!("expected approval");
    };
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Friend,
    };
    let picture = ContentBlock::media("test:receipt", "image/png", None);
    let mut persisted = Vec::new();
    let mut commit = |messages: &[Message], _: Option<&HistoryOwnershipFence>| {
        persisted = messages.to_vec();
        if messages.last().is_some_and(|m| !tool_results(m).is_empty()) {
            rig.cancel.steer_with("receipt", vec![picture.clone()]);
            rig.cancel
                .steer_note("keep this", Some("note:helper:1"), true);
        }
        Ok(())
    };
    let mut news = |_: &[Message], _: &mut NewsStep| Err("cannot read waiting notes".to_string());
    let failed = resume_turn_durable(
        &rig.deps(),
        &cfg(),
        &mut history,
        &answer,
        TurnObserver {
            news: Some(&mut news),
            ..TurnObserver::default()
        },
        Some(&mut commit),
    );
    assert!(matches!(failed.result, Err(TurnError::HistoryPersist(_))));
    assert!(!failed.checkpoint_retired);
    assert_eq!(failed.disposition, Some(ApprovalDisposition::Executed));
    assert_eq!(history, persisted);
    assert_eq!(
        tool_results(persisted.last().unwrap()),
        [result("s1", "sent", false)]
    );
    assert!(rig.cancel.steer_notes().read.is_empty());
    assert_eq!(rig.model.requests().len(), 1);
    let mut retry = persisted.clone();
    let mut pending = |_: &[Message], step: &mut NewsStep| {
        assert!(rig.cancel.claim_pending_note("note:helper:2"));
        step.clock = Some(TurnClock {
            shown_ms: 42,
            friend_id: None,
            approval_id: None,
        });
        Ok(vec!["waiting on disk".into()])
    };
    let mut reject = |messages: &[Message], _: Option<&HistoryOwnershipFence>| {
        assert_eq!(messages[0].read_notes, ["note:helper:2", "note:helper:1"]);
        assert_eq!(
            messages
                .last()
                .unwrap()
                .turn_clock
                .as_ref()
                .unwrap()
                .shown_ms,
            42
        );
        assert!(
            !rig.cancel
                .steer_note("waiting on disk", Some("note:helper:2"), true)
        );
        Err(HistoryCommitError::Io("cannot save this step".into()))
    };
    let unsaved = resume_turn_durable(
        &rig.deps(),
        &cfg(),
        &mut retry,
        &answer,
        TurnObserver {
            news: Some(&mut pending),
            on_step_complete: Some(&mut |_| panic!("rejected history was reported as saved")),
            ..TurnObserver::default()
        },
        Some(&mut reject),
    );
    assert!(matches!(unsaved.result, Err(TurnError::HistoryPersist(_))));
    assert_eq!(retry, persisted);
    assert!(rig.cancel.steer_notes().read.is_empty());
    assert_eq!(rig.cancel.steer_notes().unread, ["note:helper:1"]);
    let resumed = resume_turn_durable(
        &rig.deps(),
        &cfg(),
        &mut persisted,
        &answer,
        TurnObserver {
            news: Some(&mut pending),
            ..TurnObserver::default()
        },
        None,
    );
    assert!(resumed.checkpoint_retired, "{resumed:?}");
    assert!(matches!(resumed.result, Ok(TurnOutcome::Completed { .. })));
    let requests = rig.model.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].messages.iter().all(|m| m.turn_clock.is_none()));
    let last = requests[1].messages.last().unwrap();
    assert_eq!(texts(last), ["receipt", "keep this", "waiting on disk"]);
    assert_eq!(last.content[2], picture);
    assert_eq!(rig.tools.log(), ["start:s1", "end:s1"]);
    assert_eq!(
        rig.cancel.steer_notes().read,
        ["note:helper:2", "note:helper:1"]
    );
    assert!(rig.cancel.take_guidance().is_empty());
}

#[test]
fn mid_turn_clock_survives_two_approvals_and_a_rejected_final_save() {
    check_clock_retry(false, 3_600_001);
    check_clock_retry(false, 60_000);
}

#[test]
fn mid_turn_clock_is_not_repeated_when_overflow_removed_the_approved_call() {
    check_clock_retry(true, 3_600_001);
}

fn check_clock_retry(trim: bool, elapsed: u64) {
    let mut replies = vec![
        calls(&[
            ("a", "send_money", json!({"amount": 5})),
            ("b", "send_money", json!({"amount": 7})),
        ]),
        say("finished"),
        say("finished"),
    ];
    if trim {
        replies.insert(1, cut("checking "));
    }
    let rig = Rig::new(Scripted::new(replies));
    let mut history = Vec::new();
    let mut user = Message::user_text("go");
    user.turn_clock = Some(TurnClock {
        shown_ms: 1_000,
        friend_id: Some("sam".into()),
        approval_id: None,
    });
    let answer = |outcome| {
        let TurnOutcome::AwaitingApproval(cp) = outcome else {
            panic!("expected approval")
        };
        ApprovalAnswer {
            checkpoint_id: cp.id,
            digest: cp.digest,
            approved: true,
            actor_trust: Trust::Friend,
        }
    };
    rig.clock.advance(elapsed);
    let first = answer(run_turn(&rig.deps(), &cfg(), &mut history, user).unwrap());
    let second = answer(resume_turn(&rig.deps(), &cfg(), &mut history, &first).unwrap());
    let mut saved = Vec::new();
    let mut commit = |messages: &[Message], _: Option<&HistoryOwnershipFence>| {
        if messages.last().unwrap().role == Role::Assistant {
            return Err(HistoryCommitError::Io("reject the reply".into()));
        }
        // The daemon can cut everything before the resumed result after an
        // overflow. Its next successful save is the continuation request.
        saved = messages[if trim && messages.len() > 3 { 2 } else { 0 }..].to_vec();
        Ok(())
    };
    let mut news = |_: &[Message], step: &mut NewsStep| {
        let clock = step.clock.as_mut().unwrap();
        assert_eq!(clock.friend_id.as_deref(), Some("sam"));
        let now = rig.clock.now_ms();
        if step.tool_result && now.saturating_sub(clock.shown_ms) > 3_600_000 {
            clock.shown_ms = now;
            Ok(vec!["fresh clock".into()])
        } else {
            Ok(Vec::new())
        }
    };
    let failed = resume_turn_durable(
        &rig.deps(),
        &cfg(),
        &mut history,
        &second,
        TurnObserver {
            news: Some(&mut news),
            ..TurnObserver::default()
        },
        Some(&mut commit),
    );
    assert!(matches!(failed.result, Err(TurnError::HistoryPersist(_))));
    if !trim {
        rig.clock.advance(3_600_001);
    }
    let retried = resume_turn_observed(
        &rig.deps(),
        &cfg(),
        &mut saved,
        &second,
        TurnObserver {
            news: Some(&mut news),
            ..TurnObserver::default()
        },
    )
    .unwrap();
    assert!(matches!(retried, TurnOutcome::Completed { .. }));
    let requests = rig.model.requests();
    assert_eq!(requests.len(), if trim { 4 } else { 3 });
    for (n, request) in requests.iter().enumerate().skip(1) {
        let readings = request
            .messages
            .iter()
            .flat_map(texts)
            .filter(|t| t == "fresh clock")
            .count();
        assert_eq!(
            readings,
            // A retry more than an hour after the last reading brings the time again.
            usize::from(elapsed > 3_600_000) + usize::from(!trim && n + 1 == requests.len()),
            "{:?}",
            request.messages
        );
    }
    assert_eq!(rig.tools.log(), ["start:a", "end:a", "start:b", "end:b"]);
}

#[test]
fn guidance_sent_while_tools_run_is_delivered_before_the_next_model_step() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[("t1", "steer", json!({"text": "also check the logs"}))]),
        say("ok"),
    ]));
    let mut history = Vec::new();
    rig.run(&cfg(), &mut history);
    let second = &rig.model.requests()[1];
    let last = second.messages.last().unwrap();
    assert_eq!(tool_results(last), [result("t1", "noted", false)]);
    assert_eq!(texts(last), ["also check the logs"]);
    // History keeps the guidance where it arrived, so later turns see it too.
    assert_eq!(texts(&history[2]), ["also check the logs"]);
}

/// A stored turn, then one whose every step thinks: each request keeps all the running turn's
/// thinking and none of the stored turn's, whatever the harness adds beside the tool results.
#[test]
fn a_running_turn_keeps_its_thinking_when_the_harness_adds_text() {
    let thinking = |n: &str| ContentBlock::Thinking {
        provider: "anthropic".into(),
        thinking: n.into(),
        signature: Some("sig".into()),
    };
    let thought = |request: &ModelRequest| -> Vec<String> {
        (request.sendable().messages.iter().flat_map(|m| &m.content))
            .filter_map(|b| match b {
                ContentBlock::Thinking { thinking, .. } => Some(thinking.clone()),
                _ => None,
            })
            .collect()
    };
    for added in ["has waited", "news", "guidance", "approval"] {
        let step = |n: &str, id: &str| {
            let (name, input) = match added {
                "guidance" => ("steer", json!({"text": "guidance"})),
                "approval" if n == "2" => ("send_money", json!({"amount": 5})),
                _ => ("read", json!({"tag": n})),
            };
            let mut events = calls(&[(id, name, input)]);
            events.insert(0, ModelEvent::Block(thinking(n)));
            events
        };
        let rig = Rig::new(Scripted::new(vec![
            step("1", "t1"),
            step("2", "t2"),
            say("done"),
        ]));
        let mut cfg = cfg();
        if ["has waited", "approval"].contains(&added) {
            cfg.waiting = Some(Waiting {
                who: Some("Sam".into()),
                wait: ouro_core::waiting::Wait::since(0),
                no_word_yet: None,
                sense: "teams".into(),
                conversation_id: "chat-1".into(),
                thread: None,
                streams: false,
                wrote: false,
                word_within: None,
                word_late: None,
                lets_go_after: None,
                stuck_after: None,
            });
        }
        let mut news = |_: &[Message], _: &mut NewsStep| match added {
            "news" => Ok(vec!["news".to_string()]),
            _ => Ok(Vec::new()),
        };
        let observer = TurnObserver {
            news: Some(&mut news),
            ..TurnObserver::default()
        };
        let mut history = vec![
            Message::user_text("hi"),
            Message::assistant(vec![thinking("0"), ContentBlock::text("hello")]),
        ];
        let user = Message::user_text("go");
        let out = run_turn_observed(&rig.deps(), &cfg, &mut history, user, observer).unwrap();
        if let TurnOutcome::AwaitingApproval(cp) = out {
            let answer = ApprovalAnswer {
                checkpoint_id: cp.id.clone(),
                digest: cp.digest.clone(),
                approved: true,
                actor_trust: Trust::Friend,
            };
            resume_turn(&rig.deps(), &cfg, &mut history, &answer).unwrap();
        }
        let sent = rig.model.requests();
        let beside_results = texts(&sent[1].messages[4]).join(" ");
        assert!(
            added == "approval" || beside_results.contains(added),
            "{added}: {beside_results}"
        );
        assert_eq!(
            sent.iter().map(thought).collect::<Vec<_>>(),
            [vec![], vec!["1"], vec!["1", "2"]],
            "{added}"
        );
        assert!(history[1].content[0].is_thinking(), "history keeps it all");
    }
}

#[test]
fn guidance_pending_before_a_consequential_call_skips_it_and_the_calls_after_it() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            ("t1", "steer", json!({"text": "stop, wrong account"})),
            ("w1", "write_note", json!({})),
            ("d1", "deploy", json!({})),
            ("r1", "read", json!({"tag": "after"})),
        ]),
        say("understood"),
    ]));
    let mut history = Vec::new();
    let out = rig.run(&cfg(), &mut history);
    assert!(matches!(out, TurnOutcome::Completed { ref text, .. } if text == "understood"));
    let results = tool_results(&history[2]);
    assert_eq!(
        results[..2],
        [result("t1", "noted", false), result("w1", "written", false)]
    );
    for (id, (call, content, is_error)) in ["d1", "r1"].iter().zip(&results[2..]) {
        assert_eq!(call, id);
        assert!(
            *is_error && content.starts_with("skipped: new guidance"),
            "{content}"
        );
    }
    assert!(!rig.tools.started("d1") && !rig.tools.started("r1"));
    assert_eq!(texts(&history[2]), ["stop, wrong account"]);
    let preempted = rig.events("tool_calls_preempted");
    assert_eq!(preempted.len(), 1);
    assert_eq!(preempted[0].attrs.get("tool"), Some(&json!("deploy")));
    assert_eq!(preempted[0].attrs.get("skipped"), Some(&json!(2)));
    assert_eq!(rig.events("turn_steered").len(), 1);
}

/// What ran, and what the next step read, when `came` arrived before a call to deploy.
fn deploying_when(came: (&str, &str, Value)) -> (Vec<String>, Vec<String>) {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            came,
            ("d1", "deploy", json!({})),
            ("d2", "deploy", json!({})),
        ]),
        say("done"),
    ]));
    let mut history = Vec::new();
    rig.run(&cfg(), &mut history);
    let ran = ["d1", "d2"].into_iter().filter(|id| rig.tools.started(id));
    let read = rig.model.requests()[1].messages.last().map(texts);
    (ran.map(str::to_owned).collect(), read.unwrap())
}

#[test]
fn a_note_from_my_own_session_skips_no_calls() {
    let note = json!({"text": "the build finished"});
    let (ran, _) = deploying_when(("t1", "tap", note));
    assert_eq!(ran, ["d1", "d2"]);
}

#[test]
fn the_note_is_read_with_the_next_step() {
    let note = json!({"text": "the build finished"});
    let (_, read) = deploying_when(("t1", "tap", note));
    assert_eq!(read, ["the build finished"]);
}

#[test]
fn a_persons_message_still_skips_them() {
    let words = json!({"text": "not that folder"});
    let (ran, read) = deploying_when(("t1", "steer", words));
    assert!(ran.is_empty(), "{ran:?}");
    assert_eq!(read, ["not that folder"]);
}

#[test]
fn an_urgent_note_skips_them_too() {
    let note = json!({"text": "wrong account", "urgent": true});
    let (ran, read) = deploying_when(("t1", "tap", note));
    assert!(ran.is_empty(), "{ran:?}");
    assert_eq!(read, ["wrong account"]);
}

#[test]
fn a_warning_that_the_work_may_be_done_skips_messages_and_other_writes_too() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            ("t1", "warn", json!({"text": "the other machine is back"})),
            ("k1", "run", json!({"repeatable": true})),
            ("r1", "read", json!({"tag": "log"})),
            ("w1", "write_note", json!({})),
        ]),
        calls(&[("w2", "write_note", json!({}))]),
        say("done"),
    ]));
    let mut history = Vec::new();
    rig.run(&cfg(), &mut history);
    assert!(rig.tools.started("k1") && rig.tools.started("r1"));
    assert!(
        !rig.tools.started("w1"),
        "it ran before the warning was read"
    );
    assert!(
        rig.tools.started("w2"),
        "once read, the warning holds nothing"
    );
    let second = &rig.model.requests()[1];
    let read = second.messages.last().map(texts).unwrap();
    assert_eq!(read, ["the other machine is back"]);
}

#[test]
fn a_call_safe_to_run_twice_is_finished_before_new_guidance_is_read() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            ("t1", "steer", json!({"text": "shift left"})),
            ("k1", "run", json!({"repeatable": true})),
            ("w1", "write_note", json!({})),
            // An argument of the same name on a tool that doesn't take it says nothing.
            ("d1", "deploy", json!({"repeatable": true})),
        ]),
        calls(&[
            ("t2", "steer", json!({"text": "and the logs"})),
            ("u1", "run", json!({})),
        ]),
        say("done"),
    ]));
    let mut history = Vec::new();
    rig.run(&cfg(), &mut history);
    assert!(rig.tools.started("k1") && rig.tools.started("w1"));
    assert!(!rig.tools.started("d1") && !rig.tools.started("u1"));
    assert_eq!(texts(&history[2]), ["shift left"]);
    let plain = &tool_results(&history[2])[3].1;
    assert!(!plain.contains("repeatable"), "{plain}");
    let taught = &tool_results(&history[4])[1].1;
    assert!(taught.contains("`repeatable: true`"), "{taught}");
}

#[test]
fn pending_guidance_preempts_an_approval_prompt() {
    let model = Scripted::new(vec![
        calls(&[("s1", "send_money", json!({"amount": 5}))]),
        say("ok, holding off"),
    ])
    .on_request(|n, turn| {
        if n == 1 {
            turn.steer("don't pay yet");
        }
    });
    let rig = Rig::new(model);
    let mut history = Vec::new();
    let out = rig.run(&cfg(), &mut history);
    assert!(matches!(out, TurnOutcome::Completed { ref text, .. } if text == "ok, holding off"));
    let results = tool_results(&history[2]);
    assert!(results[0].2 && results[0].1.starts_with("skipped: new guidance"));
    assert_eq!(texts(&history[2]), ["don't pay yet"]);
    assert!(rig.events("approval_suspended").is_empty());
}

#[test]
fn guidance_that_arrives_with_the_final_reply_stays_queued_for_the_host() {
    let model = Scripted::new(vec![say("final answer")]).on_request(|n, turn| {
        if n == 1 {
            turn.steer("one more thing");
        }
    });
    let rig = Rig::new(model);
    let mut history = Vec::new();
    let out = rig.run(&cfg(), &mut history);
    assert!(matches!(out, TurnOutcome::Completed { ref text, .. } if text == "final answer"));
    assert_eq!(rig.model.requests().len(), 1);
    assert_eq!(rig.cancel.take_steering(), ["one more thing"]);
    assert!(
        history
            .iter()
            .all(|m| !texts(m).contains(&"one more thing".to_string()))
    );
}

// ---- Step checkpoints ----

#[test]
fn each_completed_step_is_reported_before_the_next_request() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[("r1", "read", json!({"tag": "a"}))]),
        calls(&[("r2", "read", json!({"tag": "b"}))]),
        say("done"),
    ]));
    let mut seen: Vec<(usize, usize)> = Vec::new();
    let mut on_step = |h: &[Message]| seen.push((h.len(), rig.model.requests().len()));
    let observer = TurnObserver {
        on_step_complete: Some(&mut on_step),
        news: None,
        ..TurnObserver::default()
    };
    let mut history = Vec::new();
    let out = run_turn_observed(
        &rig.deps(),
        &cfg(),
        &mut history,
        Message::user_text("go"),
        observer,
    )
    .unwrap();
    assert!(matches!(out, TurnOutcome::Completed { .. }));
    // (history length, requests made so far) at each checkpoint: the calls before they run, then
    // their results.
    assert_eq!(seen, [(2, 1), (3, 1), (4, 2), (5, 2), (6, 3)]);
}

#[test]
fn a_provider_failure_after_tools_leaves_a_checkpoint_with_their_results() {
    let rig = Rig::new(Scripted::with_replies(vec![
        Ok(calls(&[("w1", "write_note", json!({}))])),
        Err(ModelError::Unavailable("provider down".into())),
    ]));
    let mut saved: Option<Vec<Message>> = None;
    let mut on_step = |h: &[Message]| saved = Some(h.to_vec());
    let observer = TurnObserver {
        on_step_complete: Some(&mut on_step),
        news: None,
        ..TurnObserver::default()
    };
    let err = run_turn_observed(
        &rig.deps(),
        &cfg(),
        &mut Vec::new(),
        Message::user_text("go"),
        observer,
    )
    .unwrap_err();
    assert!(matches!(err, TurnError::Model(ModelError::Unavailable(_))));
    let saved = saved.expect("a checkpoint before the failed request");
    assert_eq!(saved.len(), 3);
    assert_eq!(tool_results(&saved[2]), [result("w1", "written", false)]);
}

#[test]
fn a_saved_turn_says_the_reply_it_ended_with() {
    let user = |text: &str| Message::user_text(text);
    let said = |text: &str| Message::assistant_text(text);
    let call = |name: &str| Message::assistant(vec![ContentBlock::tool_use("c", name, json!({}))]);
    let done = |error| Message::user(vec![ContentBlock::tool_result("c", "ok", error)]);
    let reply = |turn: &[Message]| ouro_core::turn::finished_reply(turn);

    let more = "[harness: cut off] Your reply was cut off at the output token limit. Continue exactly where it stopped, without repeating anything.";
    assert_eq!(
        reply(&[done(false), said("One, "), user(more), said("two.")]).as_deref(),
        Some("One, two.")
    );
    assert_eq!(
        reply(&[call("rest"), done(false)]).as_deref(),
        Some(ouro_core::SILENT_REPLY)
    );
    let both = Message::assistant(vec![
        ContentBlock::tool_use("n", "note", json!({})),
        ContentBlock::tool_use("c", "rest", json!({})),
    ]);
    assert_eq!(
        reply(&[both.clone(), done(false)]).as_deref(),
        Some(ouro_core::SILENT_REPLY)
    );
    assert_eq!(reply(&[both, done(true)]), None);
    for unfinished in [
        vec![],
        vec![done(false)],
        vec![call("note")],
        vec![call("note"), done(false)],
        vec![call("rest"), done(true)],
        vec![said("One, "), user(more)],
    ] {
        assert_eq!(reply(&unfinished), None, "{unfinished:?}");
    }
}

// ---- Cut-off replies ----

#[test]
fn a_refusal_ends_a_continuation_even_with_another_step_available() {
    let rig = Rig::new(Scripted::new(vec![
        cut("The answer is "),
        vec![ModelEvent::Stop(StopReason::Other("refusal".into()))],
        say("must not run"),
    ]));
    let error = run_turn(
        &rig.deps(),
        &cfg(),
        &mut Vec::new(),
        Message::user_text("go"),
    )
    .unwrap_err();
    assert!(matches!(error, TurnError::Model(ModelError::Refused(_))));
    assert_eq!(rig.model.requests().len(), 2);
    assert_eq!(rig.events("max_tokens_continuation").len(), 1);
    assert!(rig.events("empty_end_turn_retry").is_empty());
}

// ---- Another model takes over a blocked turn ----

const MODELS: [&str; 4] = [
    "claude-opus-5.6",
    "claude-opus-5",
    "gpt-6.3-astra",
    "grok-4.7",
];

/// Why the second model refused, in its own words.
const REASON: &str = "I can't tell whose sign-in this is.";

/// What the first one's provider sends with its block, which that model never said.
const NOTICE: &str = "This request was declined. See https://provider.example/safety.";

/// The `n`th model's block, which names the one after it.
fn blocked_at(n: usize) -> Reply {
    let tried = |model: &&str| ouro_core::TriedModel {
        model: (*model).into(),
        outcome: "cyber".into(),
        said: Some(match *model == MODELS[1] {
            true => ouro_core::Said::Model(REASON.into()),
            false => ouro_core::Said::Provider(NOTICE.into()),
        }),
    };
    Err(ModelError::RefusedForNow {
        category: "cyber".into(),
        fallback: Box::new(ouro_core::ModelFallback {
            from: MODELS[0].into(),
            to: MODELS[n].into(),
            answered: false,
            tried: MODELS[..n].iter().map(tried).collect(),
            then: MODELS[n + 1..].iter().map(|m| (*m).into()).collect(),
        }),
    })
}

const LABEL: &str = "[Answered by Claude Opus 5, because a safety check stopped Claude Opus 5.6.]";

fn blocked() -> Reply {
    blocked_at(1)
}

fn told(request: &ModelRequest) -> String {
    let all: Vec<_> = request.system.iter().map(|s| s.text.as_str()).collect();
    all.join("\n")
}

/// A person is shown what a model said, never the notice its provider sent; the next model gets both.
#[test]
fn a_persons_line_has_only_a_models_own_reason() {
    let line = |said: &[Option<ouro_core::Said>]| {
        let fallback = ouro_core::ModelFallback {
            from: MODELS[0].into(),
            to: MODELS[said.len()].into(),
            answered: true,
            tried: (MODELS.iter().zip(said))
                .map(|(model, said)| ouro_core::TriedModel {
                    model: (*model).into(),
                    outcome: "cyber".into(),
                    said: said.clone(),
                })
                .collect(),
            then: Vec::new(),
        };
        (fallback.label(), fallback.note(""))
    };
    let notice = || Some(ouro_core::Said::Provider(NOTICE.into()));
    let own = || Some(ouro_core::Said::Model(REASON.into()));

    assert_eq!(line(&[notice()]).0, LABEL);
    let short = LABEL.replacen("Claude Opus 5,", "Gpt 6.3 Astra,", 1);
    let (label, note) = line(&[notice(), notice()]);
    assert_eq!(label, short);
    assert_eq!(note.matches(NOTICE).count(), 2, "{note}");

    let (label, note) = line(&[own()]);
    let reason = format!(" It said, in its own words: “{REASON}”.]");
    assert_eq!(label, LABEL.replace(']', &reason));
    assert!(
        note.contains(&format!("in its own words: “{REASON}”")),
        "{note}"
    );
    let (label, _) = line(&[own(), notice()]);
    assert!(
        label.ends_with(" Also asked: Claude Opus 5: blocked, category cyber.]"),
        "{label}"
    );
}

#[test]
fn a_blocked_turn_goes_whole_to_the_next_model_which_is_told_what_happened() {
    let rig = Rig::new(Scripted::with_replies(vec![
        Ok(calls(&[("t1", "read", json!({"tag": "a"}))])),
        blocked(),
        blocked_at(2),
        Ok(calls(&[("t2", "read", json!({"tag": "b"}))])),
        Ok(say("Both read.")),
        Ok(say("Next one.")),
    ]));
    let mut streamed = String::new();
    let mut on_delta = |d: &str| streamed.push_str(d);
    let observer = TurnObserver {
        on_delta: Some(&mut on_delta),
        ..TurnObserver::default()
    };
    let mut history = Vec::new();
    let user = Message::user_text("go");
    let out = run_turn_observed(&rig.deps(), &cfg(), &mut history, user, observer).unwrap();
    let whole = "Both read.\n\n[Answered by Gpt 6.3 Astra, because a safety check stopped Claude Opus 5.6. \
        Also asked: Claude Opus 5: blocked, category cyber, in its own words: “I can't tell whose sign-in this is.”.]";
    assert!(
        matches!(&out, TurnOutcome::Completed { text, .. } if text == whole),
        "{out:?}"
    );
    assert_eq!(streamed, whole);
    assert_eq!(history.last().unwrap().text(), whole);

    let seen = rig.model.requests();
    let asked: Vec<_> = (seen.iter())
        .map(|r| r.fallback.as_ref().map_or("", |f| f.to.as_str()))
        .collect();
    assert_eq!(
        asked,
        ["", "", MODELS[1], MODELS[2], MODELS[2]],
        "it finishes the turn"
    );
    let handed: Vec<_> = seen.iter().map(ModelRequest::is_handed_over).collect();
    assert_eq!(handed, [false, false, true, true, false]);
    for again in &seen[2..4] {
        assert_eq!(
            again.messages, seen[1].messages,
            "nothing reworded, added or left out"
        );
        assert_eq!(
            (&again.tools, again.effort),
            (&seen[1].tools, seen[1].effort)
        );
    }
    // Each hears only of those before it, once.
    let (second, third) = (told(&seen[2]), told(&seen[3]));
    assert!(
        second.contains("You are Claude Opus 5, standing in for Claude Opus 5.6"),
        "{second}"
    );
    assert!(
        second.contains(&format!(
            "Tried so far: Claude Opus 5.6: blocked, category cyber, with this notice from its \
             provider, which isn't the model's own words: “{NOTICE}”."
        )),
        "{second}"
    );
    assert!(
        third.contains("You are Gpt 6.3 Astra") && !third.contains("You are Claude"),
        "{third}"
    );
    assert!(
        third.contains(&format!(
            "Claude Opus 5: blocked, category cyber, in its own words: “{REASON}”"
        )),
        "{third}"
    );
    assert!(told(&seen[4]).contains("You are Gpt 6.3 Astra"));
    assert!(!told(&seen[1]).contains("standing in"));
    assert!(
        !format!("{history:?}").contains("standing in"),
        "the note is for that turn only"
    );
    assert_eq!(rig.events("refusal_fallback").len(), 2);
    let kept = rig.events("model_blocked");
    assert_eq!(kept.len(), 1, "one for the whole turn");
    assert_eq!(kept[0].attrs["category"], "cyber");
    assert_eq!(kept[0].attrs["answered_by"], MODELS[2]);
    assert_eq!(
        kept[0].attrs["tried"],
        json!([
            {"model": MODELS[0], "outcome": "cyber"},
            {"model": MODELS[1], "outcome": "cyber"},
        ])
    );

    // The next message goes to the agent's own model again.
    let user = Message::user_text("and?");
    let next = run_turn(&rig.deps(), &cfg(), &mut history, user).unwrap();
    assert!(matches!(next, TurnOutcome::Completed { text, .. } if text == "Next one."));
    let last = &rig.model.requests()[5];
    assert!(last.fallback.is_none() && !told(last).contains("standing in"));
}

#[test]
fn an_older_model_whose_first_word_was_the_answer_still_says_so() {
    let rig = Rig::new(Scripted::with_replies(vec![
        blocked(),
        Ok(say("At 4.")),
        Ok(calls(&[("r", "rest", json!({"reason": "answered"}))])),
    ]));
    let mut cfg = cfg();
    cfg.rest_enabled = true;
    cfg.waiting = Some(Waiting {
        who: Some("Sam".into()),
        streams: true,
        word_within: Some(std::time::Duration::ZERO),
        word_late: None,
        ..Waiting::default()
    });
    let mut streamed = String::new();
    let mut on_delta = |d: &str| streamed.push_str(d);
    let observer = TurnObserver {
        on_delta: Some(&mut on_delta),
        ..TurnObserver::default()
    };
    let user = Message::user_text("When is my train?");
    run_turn_observed(&rig.deps(), &cfg, &mut Vec::new(), user, observer).unwrap();
    assert_eq!(streamed, format!("At 4.\n\n{LABEL}{STEP_END}"));
}

#[test]
fn a_turn_nobody_takes_ends_as_blocked_and_no_model_is_asked_twice() {
    let last = || Err(ModelError::Refused("cyber".into()));
    for (replies, asked) in [
        (vec![blocked(), last()], 2),
        (vec![blocked(), blocked_at(2), blocked_at(3), last()], 4),
        // Somebody named again isn't asked again.
        (vec![blocked(), blocked()], 2),
    ] {
        let mut replies = replies;
        replies.push(Ok(say("must not run")));
        let rig = Rig::new(Scripted::with_replies(replies));
        let user = Message::user_text("go");
        // Also on the last step it may take.
        let mut cfg = cfg();
        cfg.step_budget = Some(1);
        let error = run_turn(&rig.deps(), &cfg, &mut Vec::new(), user).unwrap_err();
        let refused = matches!(&error, TurnError::Model(ModelError::Refused(c)) if c == "cyber");
        assert!(refused, "{error:?}");
        assert_eq!(rig.model.requests().len(), asked);
        let kept = rig.events("model_blocked");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].attrs["answered_by"], json!(null));
    }
}

/// A memory search shares the turn's token, and may have been blocked before the turn asks.
#[test]
fn a_blocked_turn_is_recorded_without_what_an_earlier_request_was_told() {
    let rig = Rig::new(Scripted::with_replies(vec![Err(ModelError::Refused(
        "bio".into(),
    ))]));
    rig.cancel.set_models_tried(vec![ouro_core::TriedModel {
        model: "other-model".into(),
        outcome: "cyber".into(),
        said: None,
    }]);
    run_turn(
        &rig.deps(),
        &cfg(),
        &mut Vec::new(),
        Message::user_text("go"),
    )
    .unwrap_err();
    let kept = rig.events("model_blocked");
    assert_eq!(kept.len(), 1);
    assert_eq!(
        kept[0].attrs["tried"],
        json!([{"model": "test-model", "outcome": "bio"}])
    );
}

/// The chat of somebody who waits, which shows text as it is written.
fn kiln_chat() -> Option<Waiting> {
    Some(Waiting {
        who: Some("Sam".into()),
        sense: "teams".into(),
        conversation_id: "c1".into(),
        streams: true,
        ..Waiting::default()
    })
}

/// It can't keep to, or openly change, what it was never told was said (#6575).
#[test]
fn whoever_goes_on_after_a_block_is_told_what_was_sent_and_started() {
    let mut first = calls(&[
        ("n1", "write_note", json!({"text": "kiln"})),
        ("r1", "read", json!({"tag": "a"})),
    ]);
    first.insert(
        0,
        ModelEvent::TextDelta("Looking at the kiln's log.".into()),
    );
    let rig = Rig::new(Scripted::with_replies(vec![
        Ok(first),
        blocked(),
        Ok(calls(&[("n2", "write_note", json!({"text": "again"}))])),
        Ok(say("It is off.")),
    ]));
    let mut cfg = cfg();
    cfg.waiting = kiln_chat();
    let user = Message::user_text("Is the kiln off?");
    let mut nobody = |_: &str| {};
    run_turn_streaming(&rig.deps(), &cfg, &mut Vec::new(), user, &mut nobody).unwrap();
    let seen = rig.model.requests();
    let note = told(&seen[2]);
    assert!(note.contains("“Looking at the kiln's log.”"), "{note}");
    assert!(
        note.contains("write_note") && !note.contains("read,"),
        "{note}"
    );
    assert!(note.contains("say plainly what changes"), "{note}");
    assert!(!note.contains("start of an answer"), "{note}");
    assert_eq!(note, told(&seen[3]), "the same for the rest of the turn");
}

/// Told that a call was made which never ran, it would say that its work is done (#6575).
#[test]
fn a_call_that_never_ran_is_not_told_as_made() {
    let mut rig = Rig::new(Scripted::with_replies(vec![
        Ok(calls(&[
            ("d1", "deploy", json!({})),
            ("w1", "write_note", json!({"text": "kiln"})),
            ("s1", "send_money", json!({"amount": 5})),
        ])),
        blocked(),
        Ok(say("Not paid.")),
    ]));
    // The note is written by the time its hook hides what came of it.
    let blocks = [("PreToolUse", "deploy"), ("PostToolUse", "write_note")];
    let hooks = blocks.map(|(event, matcher)| {
        let action = json!({"decision": "block", "reason": "not now"});
        let hook = json!({"event": event, "matcher": matcher, "action": action});
        serde_json::from_value(hook).unwrap()
    });
    rig.hooks = Hooks::new(hooks.into(), Arc::clone(&rig.redactor));
    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) = rig.run(&cfg(), &mut history) else {
        panic!("expected an approval checkpoint");
    };
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id,
        digest: cp.digest,
        approved: false,
        actor_trust: Trust::Friend,
    };
    resume_turn(&rig.deps(), &cfg(), &mut history, &answer).unwrap();
    let note = told(rig.model.requests().last().unwrap());
    assert!(
        note.contains("with their results above: write_note."),
        "{note}"
    );
}

#[test]
fn a_stand_in_keeps_the_turn_through_an_approval() {
    let rig = Rig::new(Scripted::with_replies(vec![
        blocked(),
        Ok(calls(&[("s1", "send_money", json!({"amount": 5}))])),
        Ok(say("Paid.")),
    ]));
    let mut cfg = cfg();
    cfg.model = MODELS[0].into();
    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) = rig.run(&cfg, &mut history) else {
        panic!("expected an approval checkpoint");
    };
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id,
        digest: cp.digest,
        approved: true,
        actor_trust: Trust::Friend,
    };
    resume_turn(&rig.deps(), &cfg, &mut history, &answer).unwrap();
    let seen = rig.model.requests();
    let last = seen.last().unwrap();
    assert_eq!(last.fallback.as_ref().unwrap().to, MODELS[1]);
    assert!(!last.is_handed_over());
    assert!(told(last).contains("standing in"));
    assert!(last.messages.iter().all(|m| m.stand_in.is_none()));
    assert_eq!(rig.events("model_blocked").len(), 1, "one block, told once");
}

/// The model that asked for the approval was blocked only after it (#6575).
#[test]
fn a_stand_in_from_after_an_approval_keeps_the_turn_when_it_is_tried_again() {
    let rig = Rig::new(Scripted::with_replies(vec![
        Ok(calls(&[("s1", "send_money", json!({"amount": 5}))])),
        blocked(),
        Ok(calls(&[("r1", "read", json!({"tag": "a"}))])),
        Ok(say("Paid.")),
    ]));
    let mut cfg = cfg();
    cfg.model = MODELS[0].into();
    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) = rig.run(&cfg, &mut history) else {
        panic!("expected an approval checkpoint");
    };
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id,
        digest: cp.digest,
        approved: true,
        actor_trust: Trust::Friend,
    };
    let mut saved = Vec::new();
    let mut until_the_answer = |messages: &[Message], _: Option<&HistoryOwnershipFence>| {
        if messages.last().unwrap().text().starts_with("Paid.") {
            return Err(HistoryCommitError::Io("the disk is full".into()));
        }
        saved = messages.to_vec();
        Ok(())
    };
    let observer = TurnObserver::default();
    let commit = Some(&mut until_the_answer as _);
    let failed = resume_turn_durable(&rig.deps(), &cfg, &mut history, &answer, observer, commit);
    assert!(!failed.checkpoint_retired, "{failed:?}");

    let rig = Rig {
        model: Scripted::new(vec![say("Paid.")]),
        ..rig
    };
    let observer = TurnObserver::default();
    let done = resume_turn_durable(&rig.deps(), &cfg, &mut saved, &answer, observer, None);
    assert!(done.result.is_ok(), "{done:?}");
    assert_eq!(rig.model.requests()[0].asked_model(), MODELS[1]);
    assert_eq!(rig.events("model_blocked").len(), 1, "one block, told once");
}

/// What is saved of turn `k`, whose last step `stand_in` answered, and what has it go on.
fn cut_off(stand_in: Option<Box<ouro_core::ModelFallback>>) -> (Vec<Message>, Message) {
    let opens = |text: &str, key: &str| Message {
        id: Some(format!("{}{key}", ouro_core::effort::TURN_MARK)),
        ..Message::user_text(text)
    };
    let step = Message {
        stand_in,
        ..Message::assistant(vec![ContentBlock::tool_use(
            "t1",
            "read",
            json!({"tag": "a"}),
        )])
    };
    let read = Message::user(vec![ContentBlock::tool_result("t1", "a:alone", false)]);
    let history = vec![opens("Is the kiln off?", "k"), step, read];
    (history, opens("go on", "answer"))
}

#[test]
fn a_stand_in_keeps_the_turn_through_a_restart_unless_it_may_not_or_cannot() {
    let from = cfg().model;
    let to = |from: &str| {
        Some(Box::new(ouro_core::ModelFallback {
            from: from.into(),
            to: MODELS[1].into(),
            answered: true,
            tried: vec![ouro_core::TriedModel {
                model: from.into(),
                outcome: "cyber".into(),
                said: None,
            }],
            then: Vec::new(),
        }))
    };
    let asked = |stand_in, never: &[&str], replies| {
        let rig = Rig::new(Scripted::with_replies(replies));
        let mut cfg = cfg();
        cfg.never_stand_in = never.iter().map(|m| (*m).into()).collect();
        let (mut history, go_on) = cut_off(stand_in);
        // It asked for an approval, and is tried again under the key of the answer.
        cfg.goes_on = Some(ouro_core::effort::GoesOn {
            keys: vec!["k".into()],
            from: history.len(),
        });
        run_turn(&rig.deps(), &cfg, &mut history, go_on).unwrap();
        assert!(rig.events("model_blocked").is_empty());
        let seen = rig.model.requests();
        let asked = seen.iter().map(|r| r.asked_model().to_string());
        asked.collect::<Vec<_>>()
    };
    let done = || vec![Ok(say("Done."))];
    assert_eq!(asked(to(&from), &[], done()), [MODELS[1]]);
    assert_eq!(
        asked(to(&from), &["claude-opus-5"], done()),
        [from.as_str()]
    );
    let mut kimi = to(&from);
    kimi.as_mut().unwrap().to = "kimi-k3.1-pro".into();
    assert_eq!(asked(kimi, &["Kimi-K3-1-Pro"], done()), [from.as_str()]);
    // The agent has another model now.
    assert_eq!(asked(to("model-before"), &[], done()), [from.as_str()]);
    // Out of reach now, it would otherwise end every try of this turn.
    let gone = vec![
        Err(ModelError::Unavailable("gone".into())),
        Ok(say("Done.")),
    ];
    assert_eq!(asked(to(&from), &[], gone), [MODELS[1], from.as_str()]);
}

#[test]
fn who_is_asked_after_a_stand_in_depends_on_why_it_gave_no_answer() {
    let at = |n| match blocked_at(n) {
        Err(ModelError::RefusedForNow { fallback, .. }) => *fallback,
        _ => unreachable!(),
    };
    let refused_for_now = |n| ModelError::RefusedForNow {
        category: "cyber".into(),
        fallback: Box::new(at(n)),
    };
    let missing = ModelError::SignInMissing {
        provider: "acme".into(),
        why: "none".into(),
    };
    let refused = ModelError::SignInRefused {
        provider: None,
        why: "401".into(),
    };
    for error in [
        ModelError::Refused("cyber".into()),
        ModelError::Cancelled,
        missing,
        refused,
        // It names the one that was just asked, and one before it.
        refused_for_now(2),
        refused_for_now(1),
    ] {
        let why = format!("{error:?}");
        assert_eq!(at(2).after(error), None, "{why}");
    }
    assert_eq!(at(1).after(refused_for_now(2)), Some(at(2)));
    let gone = || ModelError::Unavailable("gone".into());
    let next = at(1).after(gone()).unwrap();
    assert_eq!((next.to.as_str(), next.tried.len()), (MODELS[2], 2));
    assert_eq!(at(MODELS.len() - 1).after(gone()), None, "nobody is left");
}

/// Its first words may be on their screen, and the agent's own model would write on from there.
#[test]
fn a_stand_in_cut_off_mid_answer_after_a_restart_is_not_written_on_by_another_model() {
    struct Dies(Scripted);
    impl ModelExecutor for Dies {
        fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
            let stream = self.0.complete(r, c)?;
            let dropped = ModelError::Unavailable("the connection dropped".into());
            Ok(Box::new(stream.take(1).chain([Err(dropped)])))
        }
    }
    let to = ouro_core::ModelFallback {
        from: cfg().model,
        to: MODELS[1].into(),
        answered: true,
        tried: vec![ouro_core::TriedModel {
            model: cfg().model,
            outcome: "cyber".into(),
            said: None,
        }],
        then: Vec::new(),
    };
    let rig = Rig::new(Scripted::new(Vec::new()));
    let model = Dies(Scripted::new(vec![say("It is "), say("It is on.")]));
    let deps = TurnDeps {
        model: &model,
        ..rig.deps()
    };
    let (mut history, go_on) = cut_off(Some(Box::new(to)));
    let mut cfg = cfg();
    cfg.goes_on = Some(ouro_core::effort::GoesOn {
        keys: vec!["k".into()],
        from: history.len(),
    });
    let mut shown = String::new();
    let mut show = |text: &str| shown.push_str(text);
    let out = run_turn_streaming(&deps, &cfg, &mut history, go_on, &mut show);
    assert!(out.is_err(), "{out:?}");
    let seen = model.0.requests();
    let asked: Vec<_> = seen.iter().map(ModelRequest::asked_model).collect();
    assert_eq!(asked, [MODELS[1]]);
    assert_eq!(shown, "It is ");
}

/// One out of reach doesn't hold up the others, or send the turn back to who blocked it.
#[test]
fn a_stand_in_out_of_reach_is_passed_over() {
    let busy = || Err(ModelError::Unavailable("busy".into()));
    let user = || Message::user_text("go");
    let rig = Rig::new(Scripted::with_replies(vec![
        blocked(),
        busy(),
        Ok(say("Hi.")),
    ]));
    run_turn(&rig.deps(), &cfg(), &mut Vec::new(), user()).unwrap();
    let last = &rig.model.requests()[2];
    assert_eq!(last.fallback.as_ref().unwrap().to, MODELS[2]);
    assert!(told(last).contains("Claude Opus 5: couldn't take the request"));

    // With nobody left the block stands, and whoever tells the person knows who was asked.
    let rig = Rig::new(Scripted::with_replies(vec![
        blocked(),
        busy(),
        busy(),
        busy(),
    ]));
    let error = run_turn(&rig.deps(), &cfg(), &mut Vec::new(), user()).unwrap_err();
    assert!(matches!(error, TurnError::Model(ModelError::Refused(c)) if c == "cyber"));
    assert_eq!(rig.model.requests().len(), 4);
    let asked: Vec<_> = (rig.deps().cancel.models_tried().into_iter())
        .map(|t| t.model)
        .collect();
    assert_eq!(asked, MODELS);

    // One that isn't allowed is no different: what stands is the block, not a broken turn.
    let no = || Err(ModelError::Invalid("authorization rejected".into()));
    let rig = Rig::new(Scripted::with_replies(vec![blocked(), no(), no(), no()]));
    let error = run_turn(&rig.deps(), &cfg(), &mut Vec::new(), user()).unwrap_err();
    assert!(matches!(error, TurnError::Model(ModelError::Refused(c)) if c == "cyber"));
    // A sign-in is waited for as ever.
    let out = Err(ModelError::SignInRefused {
        provider: None,
        why: "401".into(),
    });
    let rig = Rig::new(Scripted::with_replies(vec![blocked(), out]));
    let error = run_turn(&rig.deps(), &cfg(), &mut Vec::new(), user()).unwrap_err();
    assert!(matches!(
        error,
        TurnError::Model(ModelError::SignInRefused { .. })
    ));

    // Once it has answered, an outage is only that.
    let read = Ok(calls(&[("t1", "read", json!({"tag": "a"}))]));
    let rig = Rig::new(Scripted::with_replies(vec![blocked(), read, busy()]));
    let error = run_turn(&rig.deps(), &cfg(), &mut Vec::new(), user()).unwrap_err();
    assert!(matches!(
        error,
        TurnError::Model(ModelError::Unavailable(_))
    ));
}

/// Blocked partway through its first words, which the reader may have on screen already.
struct BlockedMidway(Scripted);

impl ModelExecutor for BlockedMidway {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if self.0.requests().is_empty() && req.fallback.is_none() {
            let said = Ok(ModelEvent::TextDelta("I'll look".into()));
            return Ok(Box::new(
                [said, blocked().map(|_| unreachable!())].into_iter(),
            ));
        }
        self.0.complete(req, cancel)
    }
}

#[test]
fn words_from_before_a_block_stand_apart_and_are_not_kept() {
    let rig = Rig::new(Scripted::new(Vec::new()));
    let model = BlockedMidway(Scripted::new(vec![
        calls(&[("t1", "read", json!({"tag": "a"}))]),
        say("Done."),
    ]));
    let deps = TurnDeps {
        model: &model,
        ..rig.deps()
    };
    let mut streamed = String::new();
    let mut on_delta = |d: &str| streamed.push_str(d);
    let observer = TurnObserver {
        on_delta: Some(&mut on_delta),
        ..TurnObserver::default()
    };
    let mut history = Vec::new();
    let user = Message::user_text("go");
    run_turn_observed(&deps, &cfg(), &mut history, user, observer).unwrap();
    assert_eq!(streamed, format!("I'll look\n\nDone.\n\n{LABEL}"));
    assert!(!format!("{history:?}").contains("I'll look"));
    let next = told(&model.0.requests()[0]);
    assert!(next.contains("start of an answer"), "{next}");
}

#[test]
fn a_repaired_request_that_is_then_blocked_is_the_one_handed_over() {
    let rig = Rig::new(Scripted::with_replies(vec![
        Err(ModelError::InvalidRequest("a block it can't take".into())),
        blocked(),
        Ok(say("Fine.")),
    ]));
    let mut cfg = cfg();
    cfg.thinking = Some(ouro_core::ThinkingConfig {
        adaptive: true,
        budget_tokens: None,
    });
    run_turn(&rig.deps(), &cfg, &mut Vec::new(), Message::user_text("go")).unwrap();
    let seen = rig.model.requests();
    assert!(seen[0].thinking.is_some() && seen[1].thinking.is_none());
    assert_eq!(seen[2].messages, seen[1].messages);
    assert!(seen[2].thinking.is_none());
}

/// A picture left out before the block stays out for the older model, in later steps too.
#[test]
fn a_picture_left_out_before_a_block_stays_out_for_the_older_model() {
    let rig = Rig::new(Scripted::with_replies(vec![
        Err(ModelError::InvalidRequest("a picture it can't read".into())),
        blocked(),
        Ok(calls(&[("t1", "read", json!({"tag": "a"}))])),
        Ok(say("Fine.")),
    ]));
    let picture = |name: &str| ContentBlock::Media {
        handle: format!("session-media:{name}"),
        mime_type: "image/png".into(),
        alt_text: None,
    };
    let mut user = Message::user_text("Compare these.");
    user.content.extend([picture("damaged"), picture("good")]);
    run_turn(&rig.deps(), &cfg(), &mut Vec::new(), user).unwrap();
    let seen = rig.model.requests();
    let has = |i: usize, name: &str| format!("{:?}", seen[i].messages).contains(name);
    assert!(has(0, "session-media:damaged"));
    for i in 1..4 {
        assert!(has(i, "session-media:good"), "request {i}");
        assert!(!has(i, "session-media:damaged"), "request {i}");
    }
    let mut over = seen[2].clone();
    assert!(over.fallback.take().is_some());
    assert_eq!(over.messages, seen[1].messages);
    assert_eq!(over.thinking, seen[1].thinking);
    assert_eq!(over.tools, seen[1].tools);
    assert!(
        over.system
            .last()
            .unwrap()
            .text
            .contains("who is answering")
    );
}

/// Some chats show words before a tool call as a message of their own, and others drop them, so both
/// those and the last words say who wrote them.
#[test]
fn words_before_a_tool_call_and_an_empty_ending_are_labelled_too() {
    let mut step = calls(&[("t1", "read", json!({"tag": "a"}))]);
    step.insert(0, ModelEvent::TextDelta("Looking.".into()));
    let rig = Rig::new(Scripted::with_replies(vec![
        blocked(),
        Ok(step),
        Ok(cut("Half an answer")),
        Ok(vec![ModelEvent::Stop(StopReason::EndTurn)]),
    ]));
    let mut streamed = String::new();
    let mut on_delta = |d: &str| streamed.push_str(d);
    let observer = TurnObserver {
        on_delta: Some(&mut on_delta),
        ..TurnObserver::default()
    };
    let mut history = Vec::new();
    let user = Message::user_text("go");
    let out = run_turn_observed(&rig.deps(), &cfg(), &mut history, user, observer).unwrap();
    let whole = format!("Half an answer\n\n{LABEL}");
    assert!(
        matches!(&out, TurnOutcome::Completed { text, .. } if *text == whole),
        "{out:?}"
    );
    let first = format!("Looking.\n\n{LABEL}");
    assert!(streamed.starts_with(&first), "{streamed}");
    assert!(streamed.ends_with(&whole), "{streamed}");
    let saved = ouro_core::turn::finished_reply(&history);
    assert_eq!(saved.as_deref(), Some(whole.as_str()));
}

#[test]
fn a_file_the_older_model_sends_is_labelled_and_a_call_with_nothing_to_send_is_left_alone() {
    let send = |id: &str, chat: &str, rest: Value| {
        let mut to = json!({"sense": "teams", "conversation_id": chat});
        to.as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        Ok(calls(&[(id, "send_message", to)]))
    };
    let file = json!([{"path": "/tmp/a.png"}]);
    let rig = Rig::new(Scripted::with_replies(vec![
        blocked(),
        send("s1", "chat-1", json!({"text": "", "attachments": file})),
        send("s2", "chat-2", json!({"attachments": file})),
        send("s3", "chat-3", json!({"text": "", "attachments": []})),
        send("s4", "chat-4", json!({"text": 7, "attachments": file})),
        Ok(say("Sent.")),
    ]));
    let mut history = Vec::new();
    run_turn(&rig.deps(), &cfg(), &mut history, Message::user_text("go")).unwrap();
    let sent: Vec<_> = (history.iter())
        .flat_map(Message::tool_uses)
        .map(|(_, _, input)| input["text"].clone())
        .collect();
    assert_eq!(sent, [json!(LABEL), json!(LABEL), json!(""), json!(7)]);
}

/// Sends messages, except those that say "fail".
struct Post;

impl ToolExecutor for Post {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("send_message", "send", json!({}))
                .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        match call.input["text"].as_str().unwrap().starts_with("Fail") {
            true => ToolOutcome::error("not sent"),
            false => ToolOutcome::ok("sent"),
        }
    }
}

#[test]
fn a_message_the_older_model_sends_is_labelled_and_silence_stays_silent() {
    let send = |id: &str, chat: &str, text: &str| {
        let to = json!({"sense": "teams", "conversation_id": chat, "text": text});
        Ok(calls(&[(id, "send_message", to)]))
    };
    let rig = Rig::new(Scripted::with_replies(vec![
        blocked(),
        send("s0", "chat-1", "Fail."),
        send("s1", "chat-1", "One."),
        send("s2", "teams:chat-1", "Two."),
        send("s4", "chat-3", " "),
        send("s3", "chat-2", "Three."),
        Ok(say(ouro_core::SILENT_REPLY)),
    ]));
    let deps = TurnDeps {
        tools: &Post,
        ..rig.deps()
    };
    let mut history = Vec::new();
    let out = run_turn(&deps, &cfg(), &mut history, Message::user_text("go")).unwrap();
    assert!(
        !format!("{:?}", history.last()).contains("Answered by"),
        "{out:?}"
    );
    let sent: Vec<_> = (history.iter())
        .flat_map(Message::tool_uses)
        .filter(|(_, name, _)| *name == "send_message")
        .map(|(_, _, input)| input["text"].as_str().unwrap().to_string())
        .collect();
    let labelled = |text: &str| format!("{text}\n\n{LABEL}");
    // Each is read by itself, so the second to one chat has it too.
    let expect = [
        labelled("Fail."),
        labelled("One."),
        labelled("Two."),
        " ".into(),
        labelled("Three."),
    ];
    assert_eq!(sent, expect);
}

/// A model that stands in copies the line from earlier answers in the chat, whoever they name.
#[test]
fn a_line_the_older_model_copied_is_not_there_twice() {
    let old = LABEL.replacen("Claude Opus 5,", "Gpt 6.3 Astra,", 1);
    let why = LABEL.replace(']', &format!(" It said, in its own words: “{REASON}”.]"));
    let mention = format!("It ended with {LABEL}");
    let quoted = format!("You got this:\n{LABEL}\nTwice.");
    let send = |id: &str, chat: &str, text: &str| {
        let to = json!({"sense": "teams", "conversation_id": chat, "text": text});
        Ok(calls(&[(id, "send_message", to)]))
    };
    let rig = Rig::new(Scripted::with_replies(vec![
        blocked(),
        send("s1", "chat-1", &format!("One.\n\n{LABEL}")),
        send("s2", "chat-1", &format!("Two.\n\n{LABEL}\n")),
        send(
            "s3",
            "chat-2",
            &format!("Three.\n\n{old}\n\n{why}\n\n{LABEL}"),
        ),
        send("s4", "chat-3", &mention),
        send("s5", "chat-4", &quoted),
        send("s6", "chat-4", &format!("Run this:\n\n{LABEL}")),
        send("s7", "chat-5", LABEL),
        Ok(say(ouro_core::SILENT_REPLY)),
    ]));
    let deps = TurnDeps {
        tools: &Post,
        ..rig.deps()
    };
    let mut history = Vec::new();
    run_turn(&deps, &cfg(), &mut history, Message::user_text("go")).unwrap();
    let sent: Vec<_> = (history.iter())
        .flat_map(Message::tool_uses)
        .filter(|(_, name, _)| *name == "send_message")
        .map(|(_, _, input)| input["text"].as_str().unwrap().to_string())
        .collect();
    let labelled = |text: &str| format!("{text}\n\n{LABEL}");
    let expect = [
        labelled("One."),
        labelled("Two."),
        labelled("Three."),
        labelled(&mention),
        labelled(&quoted),
        labelled("Run this:"),
        // It says nothing of its own, so it is turned away like any empty one.
        String::new(),
    ];
    assert_eq!(sent, expect);

    // Words before a tool call are a message of their own in some chats.
    let mut step = calls(&[("t1", "read", json!({"tag": "a"}))]);
    step.insert(0, ModelEvent::TextDelta(format!("Looking.\n\n{old}")));
    let rig = Rig::new(Scripted::with_replies(vec![
        blocked(),
        Ok(step),
        // One that says nothing of its own is a blank reply, and is asked again.
        Ok(say(LABEL)),
        Ok(say(&format!("Fine.\n\n{old}\n\n{LABEL}"))),
    ]));
    let mut streamed = String::new();
    let mut on_delta = |d: &str| streamed.push_str(d);
    let observer = TurnObserver {
        on_delta: Some(&mut on_delta),
        ..TurnObserver::default()
    };
    let mut cfg = cfg();
    cfg.rest_enabled = true;
    cfg.chat = Some(json!({"sense": "teams", "conversation_id": "chat-1"}));
    let mut history = Vec::new();
    let user = Message::user_text("go");
    let out = run_turn_observed(&rig.deps(), &cfg, &mut history, user, observer).unwrap();
    let whole = labelled("Fine.");
    assert!(
        matches!(&out, TurnOutcome::Completed { text, .. } if *text == whole),
        "{out:?}"
    );
    assert_eq!(history.last().unwrap().text(), whole);
    assert_eq!(
        streamed.replace(STEP_END, ""),
        format!("{}\n\n{whole}", labelled("Looking."))
    );
}

/// Where each step is a message of its own, each says who wrote it. A reply shown as one says so at
/// its first step and its end, and the usual model's own words never do.
#[test]
fn each_message_a_stand_in_shows_has_the_line_and_one_reply_is_not_full_of_it() {
    let step = |id: &str, text: &str| {
        let mut step = calls(&[(id, "read", json!({"tag": id}))]);
        step.insert(0, ModelEvent::TextDelta(text.into()));
        Ok(step)
    };
    for (steps_are_messages, lines) in [(true, 4), (false, 2)] {
        let rig = Rig::new(Scripted::with_replies(vec![
            step("t0", &format!("First.\n\n{LABEL}")),
            blocked(),
            step("t1", "One."),
            step("t2", "Two."),
            step("t3", "Three."),
            Ok(say("Done.")),
        ]));
        let mut cfg = cfg();
        cfg.steps_are_messages = steps_are_messages;
        let mut streamed = String::new();
        let mut on_delta = |d: &str| streamed.push_str(d);
        let observer = TurnObserver {
            on_delta: Some(&mut on_delta),
            ..TurnObserver::default()
        };
        let user = Message::user_text("go");
        run_turn_observed(&rig.deps(), &cfg, &mut Vec::new(), user, observer).unwrap();
        assert!(
            streamed.starts_with(&format!("First.{STEP_END}")),
            "{streamed}"
        );
        assert_eq!(streamed.matches(LABEL).count(), lines, "{streamed}");
    }
}

#[test]
fn a_cut_off_reply_goes_on_until_it_is_whole_and_reaches_its_reader_once() {
    let rig = Rig::new(Scripted::new(vec![
        cut("One, "),
        cut("two, "),
        cut(""),
        cut("three, "),
        say("four."),
    ]));
    let mut streamed = String::new();
    let mut on_delta = |d: &str| streamed.push_str(d);
    let observer = TurnObserver {
        on_delta: Some(&mut on_delta),
        ..TurnObserver::default()
    };
    let mut history = Vec::new();
    let out = run_turn_observed(
        &rig.deps(),
        &cfg(),
        &mut history,
        Message::user_text("go"),
        observer,
    )
    .unwrap();
    assert_eq!(
        out,
        TurnOutcome::Completed {
            text: "One, two, three, four.".into(),
            steps: 5,
            usage: Usage::default(),
        }
    );
    assert_eq!(streamed, "One, two, three, four.");
    assert_eq!(
        finished_reply(&history[1..]).as_deref(),
        Some("One, two, three, four.")
    );
    let told: Vec<String> = (rig.model.requests()[1..].iter())
        .map(|r| texts(r.messages.last().unwrap()).concat())
        .collect();
    for (i, told) in told.iter().enumerate() {
        assert_eq!(told.contains("on thinking"), i == 2, "{told}");
        assert_eq!(told.contains("exactly where it stopped"), i != 2, "{told}");
        assert_eq!(
            told.contains("last words are \"One, two, \"."),
            i == 1 || i == 2,
            "{told}"
        );
    }
}

#[test]
fn a_line_started_again_after_the_cut_reaches_the_reader_once() {
    let pieces = |list: &[&str], stop| {
        let text = list.iter().map(|t| ModelEvent::TextDelta((*t).into()));
        text.chain([ModelEvent::Stop(stop)]).collect::<Vec<_>>()
    };
    for (first, again, whole) in [
        // The line again, and the sentence again.
        (
            "1. Bake.\n2. Sear: Brown",
            ["2. Sear: ", "Brown it."],
            "1. Bake.\n2. Sear: Brown it.",
        ),
        (
            "Bake it. Then sear",
            ["Then sear", " it."],
            "Bake it. Then sear it.",
        ),
        // Only the start is the same, a single word, and a whole step that says no more.
        (
            "2. Sear: Brown",
            ["2. Sear: ", "Cook."],
            "2. Sear: Brown2. Sear: Cook.",
        ),
        ("10", ["10", "0"], "10100"),
        ("2. Sear: Brown", ["2. Sear: ", "Brown"], "2. Sear: Brown"),
    ] {
        let rig = Rig::new(Scripted::new(vec![
            cut(first),
            pieces(&again, StopReason::EndTurn),
        ]));
        let mut streamed = String::new();
        let mut on_delta = |d: &str| streamed.push_str(d);
        let observer = TurnObserver {
            on_delta: Some(&mut on_delta),
            ..TurnObserver::default()
        };
        let mut history = Vec::new();
        let ask = Message::user_text("go");
        let out = run_turn_observed(&rig.deps(), &cfg(), &mut history, ask, observer).unwrap();
        assert!(
            matches!(&out, TurnOutcome::Completed { text, .. } if text == whole),
            "{out:?}"
        );
        assert_eq!(streamed, whole);
        assert_eq!(finished_reply(&history[1..]).as_deref(), Some(whole));
    }
}

#[test]
fn a_cut_off_reply_is_whole_after_a_restart_and_with_guidance_in_it() {
    let mut steered = Message::user_text(CONTINUE_PROMPT);
    steered
        .content
        .push(ContentBlock::text("In capitals, please."));
    let mut history = vec![
        Message::user_text("go"),
        Message::assistant_text("One, "),
        steered,
        Message::assistant_text("two, "),
        Message::user_text(CONTINUE_PROMPT),
    ];
    let rig = Rig::new(Scripted::new(vec![cut(""), say("three.")]));
    let mut streamed = String::new();
    let mut on_delta = |d: &str| streamed.push_str(d);
    let observer = TurnObserver {
        on_delta: Some(&mut on_delta),
        ..TurnObserver::default()
    };
    let ask = Message::user_text(format!("{GO_ON}\n\nThe message you were answering:\ngo"));
    let out = run_turn_observed(&rig.deps(), &cfg(), &mut history, ask, observer).unwrap();
    assert!(
        matches!(&out, TurnOutcome::Completed { text, .. } if text == "One, two, three."),
        "{out:?}"
    );
    assert_eq!(streamed, "One, two, three.");
    assert_eq!(
        finished_reply(&history[1..]).as_deref(),
        Some("One, two, three.")
    );
}

/// What had arrived of a cut call's arguments.
fn got() -> Value {
    json!(r#"{"text": "1. Baste"#)
}

/// A step the output limit ended, whose last call was cut.
fn cut_calls(text: &str, list: &[(&str, &str, Value)]) -> Vec<ModelEvent> {
    let mut events = calls(list);
    events.insert(0, ModelEvent::TextDelta(text.into()));
    *events.last_mut().unwrap() = ModelEvent::Stop(StopReason::MaxTokens);
    events
}

/// What the call `id` was answered with, and whether as an error.
fn answer(history: &[Message], id: &str) -> (String, bool) {
    let blocks = history.iter().flat_map(|m| &m.content);
    let mut found = blocks.filter_map(|b| match b {
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } if tool_use_id == id => Some((content.clone(), *is_error)),
        _ => None,
    });
    let first = found.next().unwrap();
    assert_eq!(found.next(), None, "{id} was answered twice");
    first
}

#[test]
fn rest_ends_the_turn_after_the_calls_beside_it() {
    let rig = Rig::new(Scripted::new(vec![calls(&[
        ("r", "rest", json!({})),
        ("a", "read", json!({"tag": "a"})),
        ("n", "write_note", json!({})),
        ("again", "rest", json!({})),
    ])]));
    let mut config = cfg();
    config.rest_enabled = true;
    let mut history = Vec::new();
    let out = rig.run(&config, &mut history);
    assert!(
        matches!(&out, TurnOutcome::Completed { text, steps: 1, .. } if text == ouro_core::SILENT_REPLY),
        "{out:?}"
    );
    let ran = ["a", "n", "r"].map(|id| [format!("start:{id}"), format!("end:{id}")]);
    assert_eq!(rig.tools.log(), ran.concat());
    assert_eq!(answer(&history, "n"), ("written".into(), false));
    assert!(answer(&history, "again").0.contains("already rested"));
    assert_eq!(
        ouro_core::turn::finished_reply(&history[1..]).as_deref(),
        Some(ouro_core::SILENT_REPLY)
    );
}

#[test]
fn rest_waits_for_the_agent_to_read_a_call_beside_it_that_failed() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            ("r", "rest", json!({})),
            ("f", "web_search", json!({})),
            ("n", "write_note", json!({})),
        ]),
        calls(&[("done", "rest", json!({}))]),
    ]));
    let mut config = cfg();
    config.rest_enabled = true;
    let mut history = Vec::new();
    let out = rig.run(&config, &mut history);
    assert!(
        matches!(&out, TurnOutcome::Completed { text, steps: 2, .. } if text == ouro_core::SILENT_REPLY),
        "{out:?}"
    );
    assert!(!rig.tools.started("r") && rig.tools.started("n"));
    let (why, is_error) = answer(&history, "r");
    assert!(is_error && why.contains("Call rest again"), "{why}");
}

#[test]
fn rest_waits_for_the_agent_to_read_a_message_that_came_while_the_calls_ran() {
    for from in ["steer", "tap"] {
        let rig = Rig::new(Scripted::new(vec![
            calls(&[
                ("s", from, json!({"text": "One more thing."})),
                ("r", "rest", json!({})),
            ]),
            calls(&[("done", "rest", json!({}))]),
        ]));
        let mut config = cfg();
        config.rest_enabled = true;
        let mut history = Vec::new();
        rig.run(&config, &mut history);
        assert!(!rig.tools.started("r") && rig.tools.started("done"));
        let requests = rig.model.requests();
        let last = requests[1].messages.last().unwrap();
        assert_eq!(texts(last), ["One more thing."], "{from}");
    }
}

#[test]
fn rest_beside_a_call_that_waited_for_approval_lets_the_agent_read_what_came_of_it() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            ("r", "rest", json!({})),
            ("s", "send_money", json!({"amount": 1})),
        ]),
        calls(&[("done", "rest", json!({}))]),
    ]));
    let mut config = cfg();
    config.rest_enabled = true;
    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) = rig.run(&config, &mut history) else {
        panic!("expected approval");
    };
    let yes = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Friend,
    };
    let observer = TurnObserver::default();
    let out = resume_turn_observed(&rig.deps(), &config, &mut history, &yes, observer).unwrap();
    assert!(
        matches!(&out, TurnOutcome::Completed { text, .. } if text == ouro_core::SILENT_REPLY),
        "{out:?}"
    );
    assert_eq!(answer(&history, "s"), ("sent".into(), false));
    assert!(!rig.tools.started("r") && rig.tools.started("done"));
    assert!(answer(&history, "r").0.contains("waited for an approval"));
}

/// The approval may be answered much later, with nothing left of what the chat was shown live.
#[test]
fn words_beside_a_rest_that_waited_for_an_approval_are_handed_back() {
    for shown in [false, true] {
        let mut step = calls(&[
            ("s", "send_money", json!({"amount": 1})),
            ("r", "rest", json!({})),
        ]);
        step.insert(0, ModelEvent::TextDelta("It costs 1.".into()));
        let rig = Rig::new(Scripted::new(vec![
            step,
            calls(&[("done", "rest", json!({}))]),
        ]));
        let mut config = cfg();
        config.rest_enabled = true;
        config.waiting = Some(ouro_core::waiting::Waiting {
            who: None,
            wait: ouro_core::waiting::Wait::since(0),
            no_word_yet: None,
            sense: "teams".into(),
            conversation_id: "c1".into(),
            thread: None,
            streams: true,
            wrote: false,
            word_within: None,
            word_late: None,
            lets_go_after: None,
            stuck_after: None,
        });
        let mut history = Vec::new();
        let mut on_delta = |_: &str| {};
        let observer = TurnObserver {
            on_delta: shown.then_some(&mut on_delta as _),
            ..TurnObserver::default()
        };
        let user = Message::user_text("go");
        let out = run_turn_observed(&rig.deps(), &config, &mut history, user, observer).unwrap();
        let TurnOutcome::AwaitingApproval(cp) = out else {
            panic!("expected approval");
        };
        let yes = ApprovalAnswer {
            checkpoint_id: cp.id.clone(),
            digest: cp.digest.clone(),
            approved: true,
            actor_trust: Trust::Friend,
        };
        let observer = TurnObserver::default();
        resume_turn_observed(&rig.deps(), &config, &mut history, &yes, observer).unwrap();
        let (why, _) = answer(&history, "r");
        assert_eq!(why.contains("reached nobody"), !shown, "{why}");
        assert!(rig.tools.started("done"));
    }
}

#[test]
fn a_cut_call_never_runs_and_the_agent_is_told_why_and_goes_on() {
    // On its own, after a whole call, beside `rest`, and for a tool that needs approval.
    for (list, ran) in [
        (vec![("c", "write_note", got())], vec![]),
        (
            vec![
                ("a", "read", json!({"tag": "a"})),
                ("c", "write_note", got()),
            ],
            vec!["a"],
        ),
        (
            vec![
                ("r", "rest", json!({"reason": "done"})),
                ("c", "write_note", got()),
            ],
            vec![],
        ),
        (vec![("c", "send_money", got())], vec![]),
    ] {
        let rig = Rig::new(Scripted::new(vec![
            cut_calls("Now the main file.", &list),
            calls(&[("d", "write_note", json!({"part": 1}))]),
            say("Written."),
        ]));
        let mut config = cfg();
        config.rest_enabled = true;
        let mut history = Vec::new();
        let out = rig.run(&config, &mut history);
        assert!(
            matches!(&out, TurnOutcome::Completed { text, steps: 3, .. } if text == "Written."),
            "{out:?}"
        );
        for id in ["a", "c", "d", "r"] {
            assert_eq!(
                rig.tools.started(id),
                id == "d" || ran.contains(&id),
                "{id}"
            );
        }
        let (why, is_error) = answer(&history, "c");
        assert!(is_error && why.contains("output token limit"), "{why}");
        let told = history
            .iter()
            .filter(|m| m.text().contains(CUT_CALL_PROMPT));
        assert_eq!(told.count(), 1);
        assert!(why.contains("in parts of half that size"), "{why}");
        assert!(
            why.contains("at 18 characters, ending `{\"text\": \"1. Baste`"),
            "{why}"
        );
        assert_eq!(finished_reply(&history[1..]).as_deref(), Some("Written."));
    }
}

#[test]
fn a_call_cut_beside_one_that_waits_for_approval_never_runs_after_it() {
    let list = [
        ("pay", "send_money", json!({"to": "a"})),
        ("c", "write_note", got()),
    ];
    let rig = Rig::new(Scripted::new(vec![cut_calls("", &list), say("Paid.")]));
    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) = rig.run(&cfg(), &mut history) else {
        panic!("expected an approval");
    };
    let answered = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    resume_turn(&rig.deps(), &cfg(), &mut history, &answered).unwrap();
    assert!(rig.tools.started("pay") && !rig.tools.started("c"));
    assert!(answer(&history, "c").0.contains("output token limit"));
}

#[test]
fn being_cut_the_same_way_again_and_again_is_the_loop_breakers() {
    let thought = || cut("");
    let same_call = || cut_calls("", &[("c", "write_note", got())]);
    for step in [&thought as &dyn Fn() -> _, &same_call] {
        let rig = Rig::new(Scripted::new((0..9).map(|_| step()).collect()));
        let out = rig.run(&cfg(), &mut Vec::new());
        assert!(
            matches!(
                out,
                TurnOutcome::LoopBroken {
                    reason: BreakReason::CutOff,
                    ..
                }
            ),
            "{out:?}"
        );
    }
}

#[test]
fn a_child_stopped_mid_reply_by_its_own_bounds_hands_back_what_it_had_said() {
    let model = Arc::new(Scripted::new(vec![cut("One, "), cut("two, ")]));
    let tools = Arc::new(Lab::new(CancelToken::new()));
    let spawner = LoopSubagentSpawner::new(runtime(model, tools));
    let mut bounded = spec("count");
    bounded.max_steps = Some(2);
    let child = spawner.spawn(bounded, &parent()).unwrap();
    let result = spawner.wait(&child).unwrap();
    assert_eq!(result.status, SubagentStatus::BudgetExceeded);
    assert!(result.summary.ends_with("One, two, "), "{}", result.summary);
}

// ---- Sub-agents ----

fn runtime(model: Arc<dyn ModelExecutor>, tools: Arc<dyn ToolExecutor>) -> SubagentRuntime {
    SubagentRuntime {
        model,
        tools,
        policy: PolicyEngine::default(),
        hooks: Arc::new(Hooks::empty()),
        redactor: Arc::new(SecretRedactor::new()),
        clock: Arc::new(ManualClock::new(0)),
        rng: Arc::new(SeqRng::default()),
        telemetry: Arc::new(NullSink),
        base: cfg(),
        max_depth: 1,
    }
}

fn parent() -> ToolContext {
    ToolContext {
        bundle_id: "bundle-1".into(),
        session_id: "session-1".into(),
        trust: Trust::Friend,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    }
}

fn spec(task: &str) -> SubagentSpec {
    SubagentSpec {
        task: task.into(),
        context_slice: Vec::new(),
        allowed_tools: Vec::new(),
        max_steps: Some(5),
        max_tokens: Some(10_000),
        timeout_ms: Some(60_000),
        sandbox_profile: "inherit".into(),
    }
}

fn tool(tools: &dyn ToolExecutor, name: &str, input: Value) -> ToolOutcome {
    tools.execute(
        &ToolCall {
            id: "p1".into(),
            name: name.into(),
            input,
        },
        &parent(),
    )
}

fn json_of(out: &ToolOutcome) -> Value {
    serde_json::from_str(&out.content).unwrap()
}

/// A model that holds its reply until released, or until its turn is cancelled.
#[derive(Default)]
struct Held {
    open: Mutex<bool>,
    opened: Condvar,
    entered: AtomicBool,
    saw_cancel: AtomicBool,
}

impl Held {
    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }
}

impl ModelExecutor for Held {
    fn complete(&self, _: &ModelRequest, cancel: &CancelToken) -> Result<ModelStream, ModelError> {
        self.entered.store(true, Ordering::SeqCst);
        // Longer than the tests wait, so only a cancel or `release` ends it in time.
        let end = Instant::now() + Duration::from_secs(300);
        let mut open = self.open.lock().unwrap();
        while !*open && !cancel.is_cancelled() && Instant::now() < end {
            open = self
                .opened
                .wait_timeout(open, Duration::from_millis(5))
                .unwrap()
                .0;
        }
        if cancel.is_cancelled() {
            self.saw_cancel.store(true, Ordering::SeqCst);
            return Err(ModelError::Cancelled);
        }
        Ok(Box::new(say("held reply").into_iter().map(Ok)))
    }
}

struct Exploding;

impl ModelExecutor for Exploding {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        panic!("the model blew up");
    }
}

#[test]
fn a_spawn_without_allowed_tools_grants_the_parents_read_only_tools() {
    let lab = Arc::new(Lab::new(CancelToken::new()));
    let model = Arc::new(Scripted::new(vec![
        calls(&[
            ("c1", "read", json!({"tag": "x"})),
            ("c2", "write_note", json!({})),
        ]),
        say("child done"),
    ]));
    let spawner = Arc::new(LoopSubagentSpawner::new(runtime(
        model.clone(),
        lab.clone(),
    )));
    let tools = SubagentTools::new(lab.clone(), spawner.clone());

    let out = tool(&tools, "subagent_spawn", json!({"task": "look around"}));
    assert!(!out.is_error, "{}", out.content);
    let reply = json_of(&out);
    let read_only = json!([
        "poll_status",
        "read",
        "rest",
        "steer",
        "tap",
        "wait_for_cancel",
        "warn",
        "web_search"
    ]);
    assert_eq!(reply["tools"], read_only);
    assert!(reply["next"].as_str().unwrap().contains("subagent_wait"));
    let handle = SubagentHandle {
        id: reply["id"].as_str().unwrap().into(),
    };
    let done = spawner.wait(&handle).unwrap();
    assert_eq!(done.status, SubagentStatus::Completed);
    assert_eq!(done.summary, "child done");
    // The read ran; the write was never offered and was refused.
    assert_eq!(done.evidence_refs, ["c1"]);
    assert!(lab.started("c1") && !lab.started("c2"));
    let offered: Vec<String> = model.requests()[0]
        .tools
        .iter()
        .map(|t| t.name.clone())
        .collect();
    assert_eq!(json!(offered), read_only);

    // An explicit list is used as given, and must be a list of names.
    let none = tool(
        &tools,
        "subagent_spawn",
        json!({"task": "t", "allowed_tools": []}),
    );
    assert_eq!(json_of(&none)["tools"], json!([]));
    let note = json_of(&none)["note"].to_string();
    assert!(note.contains("this child has no tools"), "{note}");
    assert!(reply.get("note").is_none(), "{reply}");
    for bad in [json!("read"), json!([1])] {
        let out = tool(
            &tools,
            "subagent_spawn",
            json!({"task": "t", "allowed_tools": bad}),
        );
        assert!(
            out.is_error && out.content.contains("array of tool names"),
            "{}",
            out.content
        );
    }
}

/// A read, a note and the two web lookups.
struct WebLab;

impl ToolExecutor for WebLab {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("read", "read", json!({})),
            ToolDescriptor::new("write_note", "note", json!({})).with_effect(Effect::Write, false),
            ToolDescriptor::new("web_search", "search", json!({})).for_web_lookup(),
            ToolDescriptor::new("fetch_url", "open", json!({})).for_web_lookup(),
        ]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::ok("found")
    }
}

#[test]
fn a_child_can_use_the_web_unless_its_trust_or_its_parent_says_otherwise() {
    let model = Arc::new(Scripted::new(vec![
        calls(&[("c1", "fetch_url", json!({"url": "https://example.com"}))]),
        say("read it"),
    ]));
    let lab: Arc<dyn ToolExecutor> = Arc::new(WebLab);
    let spawner = Arc::new(LoopSubagentSpawner::new(runtime(model, lab.clone())));
    let tools = SubagentTools::new(lab, spawner.clone());

    let given = json_of(&tool(&tools, "subagent_spawn", json!({"task": "look"})));
    assert_eq!(given["tools"], json!(["fetch_url", "read", "web_search"]));
    assert_eq!(given["note"], Value::Null);
    let id = given["id"].as_str().unwrap().to_string();
    let done = spawner.wait(&SubagentHandle { id }).unwrap();
    assert_eq!(done.summary, "read it");
    assert_eq!(done.evidence_refs, ["c1"], "the page was opened");

    // Named tools are all it gets, and the reply says so before it has run.
    let named = json!({"task": "look", "allowed_tools": ["read", "web_search"]});
    let named = json_of(&tool(&tools, "subagent_spawn", named));
    let note = named["note"].as_str().unwrap();
    assert!(note.contains("does not have fetch_url."), "{note}");

    // The web needs Friend trust in any turn, so a stranger's child isn't offered it.
    let ctx = ToolContext {
        trust: Trust::Acquaintance,
        ..parent()
    };
    let spawn = ToolCall {
        id: "p1".into(),
        name: "subagent_spawn".into(),
        input: json!({"task": "look"}),
    };
    let stranger = json_of(&tools.execute(&spawn, &ctx));
    assert_eq!(stranger["tools"], json!(["read"]));
    let note = stranger["note"].as_str().unwrap();
    assert!(note.contains("needs Friend trust"), "{note}");

    let all = tools.descriptors();
    let spawn = all.iter().find(|d| d.name == "subagent_spawn").unwrap();
    let omit = spawn.input_schema["properties"]["allowed_tools"]["description"].as_str();
    for says in [Some(spawn.description.as_str()), omit] {
        assert!(
            says.unwrap().contains("web_search and fetch_url"),
            "{says:?}"
        );
    }
}

fn child_of(replies: Vec<Reply>) -> (SubagentResult, usize) {
    let model = Arc::new(Scripted::with_replies(replies));
    let lab = Arc::new(Lab::new(CancelToken::new()));
    let spawner = LoopSubagentSpawner::new(runtime(model.clone(), lab));
    let mut asked = spec("look");
    asked.allowed_tools = vec!["read".into()];
    let child = spawner.spawn(asked, &parent()).unwrap();
    (spawner.wait(&child).unwrap(), model.requests().len())
}

#[test]
fn web_defaults_do_not_bypass_a_childs_trust_or_explicit_tool_list() {
    for (trust, allowed) in [
        (Trust::Acquaintance, None),
        (Trust::Friend, Some(json!(["read", "web_search"]))),
    ] {
        let model = Arc::new(Scripted::new(vec![
            calls(&[("page", "fetch_url", json!({"url": "https://example.com"}))]),
            say("No page opened."),
        ]));
        let lab: Arc<dyn ToolExecutor> = Arc::new(WebLab);
        let spawner = Arc::new(LoopSubagentSpawner::new(runtime(
            model.clone(),
            lab.clone(),
        )));
        let tools = SubagentTools::new(lab, spawner.clone());
        let mut input = json!({"task": "look"});
        if let Some(allowed) = allowed {
            input["allowed_tools"] = allowed;
        }
        let reply = json_of(&tools.execute(
            &ToolCall {
                id: "spawn".into(),
                name: "subagent_spawn".into(),
                input,
            },
            &ToolContext { trust, ..parent() },
        ));
        assert!(reply["note"].is_string(), "{reply}");
        let id = reply["id"].as_str().unwrap().to_string();
        let done = spawner.wait(&SubagentHandle { id }).unwrap();
        assert!(done.evidence_refs.is_empty(), "{done:?}");
        let requests = model.requests();
        assert!(requests[0].tools.iter().all(|t| t.name != "fetch_url"));
        let refused = requests[1].messages.iter().flat_map(|m| &m.content);
        assert!(refused.into_iter().any(|b| matches!(
            b,
            ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "page"
        )));
    }
}

#[test]
fn a_child_that_says_nothing_fails_with_why_it_stopped() {
    let paused = || vec![ModelEvent::Stop(StopReason::Other("pause_turn".into()))];
    let (blank, asked) = child_of(vec![Ok(say("")), Ok(paused())]);
    assert_eq!((blank.status, asked), (SubagentStatus::Failed, 2));
    assert!(blank.summary.contains("pause_turn"), "{}", blank.summary);
    assert!(!blank.summary.contains("after using"), "{}", blank.summary);
}

#[test]
fn cancelling_a_child_during_its_blank_retry_stays_cancelled_and_keeps_usage() {
    let mut blank = vec![ModelEvent::Usage(Usage {
        input_tokens: 7,
        output_tokens: 2,
        ..Usage::default()
    })];
    blank.extend(say(""));
    let model = Arc::new(
        Scripted::with_replies(vec![Ok(blank), Err(ModelError::Cancelled)]).on_request(
            |n, cancel| {
                if n == 2 {
                    cancel.cancel();
                }
            },
        ),
    );
    let lab = Arc::new(Lab::new(CancelToken::new()));
    let spawner = LoopSubagentSpawner::new(runtime(model.clone(), lab));
    let child = spawner.spawn(spec("look"), &parent()).unwrap();
    let result = spawner.wait(&child).unwrap();
    assert_eq!(result.status, SubagentStatus::Cancelled);
    assert_eq!(result.summary, "cancelled");
    assert_eq!(
        (result.usage.input_tokens, result.usage.output_tokens),
        (7, 2)
    );
    assert_eq!(model.requests().len(), 2);
}

#[test]
fn a_child_that_goes_blank_after_working_says_what_it_had_done() {
    let read = |id| ("read", json!({"tag": id}), id);
    let step = |said: &str, ids: &[&'static str]| {
        let list: Vec<_> = ids.iter().map(|id| read(*id)).collect();
        let list: Vec<_> = list.iter().map(|(n, i, id)| (*id, *n, i.clone())).collect();
        let mut events = calls(&list);
        events.insert(0, ModelEvent::TextDelta(said.into()));
        Ok(events)
    };
    let worked = || step("Two pages read.", &["a", "b"]);
    let (blank, asked) = child_of(vec![worked(), Ok(say("")), Ok(say(""))]);
    assert_eq!((blank.status, asked), (SubagentStatus::Failed, 3));
    assert_eq!(blank.evidence_refs, ["a", "b"]);
    for says in ["EndTurn", "after using read (2 times)", "Two pages read."] {
        assert!(blank.summary.contains(says), "{}", blank.summary);
    }

    // Out of tokens it isn't asked again, and still says why, and what it spent.
    let model = Arc::new(Scripted::new(vec![vec![
        ModelEvent::Usage(Usage {
            input_tokens: 20_000,
            ..Usage::default()
        }),
        ModelEvent::Stop(StopReason::EndTurn),
    ]]));
    let lab = Arc::new(Lab::new(CancelToken::new()));
    let spawner = LoopSubagentSpawner::new(runtime(model.clone(), lab));
    let child = spawner.spawn(spec("look"), &parent()).unwrap();
    let spent = spawner.wait(&child).unwrap();
    assert_eq!(spent.status, SubagentStatus::Failed);
    assert!(spent.summary.contains("EndTurn"), "{}", spent.summary);
    assert_eq!(spent.usage.input_tokens, 20_000);
    assert_eq!(model.requests().len(), 1);

    // Asked again, it may still answer.
    let (answered, _) = child_of(vec![worked(), Ok(say("")), Ok(say("Both agree."))]);
    assert_eq!(answered.status, SubagentStatus::Completed);
    assert_eq!(answered.summary, "Both agree.");
}

#[test]
fn a_failed_child_counts_only_successful_calls_when_steps_reuse_ids() {
    let mut history = Vec::new();
    for (tool, failed) in [
        ("web_search", false),
        ("fetch_url", true),
        ("web_search", true),
        ("web_search", false),
    ] {
        history.push(Message::assistant(vec![ContentBlock::tool_use(
            "call_0",
            tool,
            json!({}),
        )]));
        history.push(Message::user(vec![ContentBlock::tool_result(
            "call_0", "result", failed,
        )]));
    }
    let result = child_result(
        Err(TurnError::NoResult(StopReason::EndTurn)),
        &history,
        None,
        Usage::default(),
        false,
    );
    assert_eq!(result.status, SubagentStatus::Failed);
    assert_eq!(
        result.summary,
        "the model gave no result (it stopped with EndTurn), after using web_search (2 times)"
    );
}

#[test]
fn a_failed_child_says_which_model_wrote_the_words_it_quotes() {
    let looks = |said: &str, tag: &str| {
        let mut events = vec![ModelEvent::TextDelta(said.into())];
        events.extend(calls(&[(tag, "read", json!({"tag": tag}))]));
        Ok(events)
    };
    let gone = || Err(ModelError::Invalid("gone".into()));
    let (older, _) = child_of(vec![blocked(), looks("Reading a.", "a"), gone()]);
    assert_eq!(older.status, SubagentStatus::Failed);
    let quoted = format!("The last thing it said:\n\nReading a.\n\n{LABEL}");
    assert!(older.summary.ends_with(&quoted), "{}", older.summary);

    // Its own model said this, before the older one took over and said nothing.
    let silent = Ok(calls(&[("b", "read", json!({"tag": "b"}))]));
    let (own, _) = child_of(vec![looks("Reading a.", "a"), blocked(), silent, gone()]);
    assert!(own.summary.ends_with("Reading a."), "{}", own.summary);

    let (blank, asked) = child_of(vec![
        blocked(),
        looks("Reading a.", "a"),
        Ok(say("")),
        Ok(say("")),
    ]);
    assert_eq!((blank.status, asked), (SubagentStatus::Failed, 4));
    assert!(blank.summary.ends_with(&quoted), "{}", blank.summary);
}

#[test]
fn a_prompt_too_long_for_the_older_model_is_explained_in_the_log() {
    let replies = std::iter::once(blocked()).chain(
        MODELS[1..]
            .iter()
            .map(|_| Err(ModelError::ContextOverflow("too long".into()))),
    );
    let rig = Rig::new(Scripted::with_replies(replies.collect()));
    let user = Message::user_text("How long is this?");
    let error = run_turn(&rig.deps(), &cfg(), &mut Vec::new(), user).unwrap_err();
    assert!(matches!(error, TurnError::Model(ModelError::Refused(_))));
    assert_eq!(rig.events("context_overflow").len(), MODELS.len() - 1);
    let logged = format!("{:?}", rig.events("context_overflow"));
    assert!(logged.contains("messages ~5 tokens"), "{logged}");
}

#[test]
fn a_prompt_that_was_too_long_names_its_largest_parts_and_none_of_their_words() {
    let too_long = || {
        Err(ModelError::ContextOverflow(
            "1000606 tokens > 1000000".into(),
        ))
    };
    let secret = "orchard ".repeat(10_000);
    let (failed, _) = child_of(vec![
        Ok(calls(&[("a", "read", json!({"tag": secret}))])),
        too_long(),
    ]);
    assert_eq!(failed.status, SubagentStatus::Failed);
    let why = &failed.summary;
    assert!(why.contains("context window exceeded: largest: "), "{why}");
    assert!(why.contains("read results ~20k tokens"), "{why}");
    assert!(why.contains("read calls ~20k tokens"), "{why}");
    assert!(why.contains("; 1000606 tokens > 1000000"), "{why}");
    assert!(!why.contains("orchard"), "{why}");

    // The turn's own log has it too, also when the stream says so.
    let rig = Rig::new(Scripted::with_replies(vec![too_long()]));
    let user = Message::user_text("How long is this?");
    run_turn(&rig.deps(), &cfg(), &mut Vec::new(), user).unwrap_err();
    let logged = format!("{:?}", rig.sink.events());
    assert!(logged.contains("context_overflow"), "{logged}");
    assert!(logged.contains("messages ~5 tokens"), "{logged}");
}

#[test]
fn an_overflow_names_the_right_tool_when_steps_reuse_ids() {
    let sent = [
        Message::assistant(vec![ContentBlock::tool_use("call_0", "read", json!({}))]),
        Message::user(vec![ContentBlock::tool_result(
            "call_0",
            "x".repeat(80_000),
            false,
        )]),
        Message::assistant(vec![ContentBlock::tool_use(
            "call_0",
            "fetch_url",
            json!({}),
        )]),
        Message::user(vec![ContentBlock::tool_result("call_0", "small", false)]),
    ];
    let request = ModelRequest::new("outward", "m", Vec::new());
    let why = request
        .explain_overflow(&sent, ModelError::ContextOverflow("too long".into()))
        .to_string();
    assert!(why.contains("read results ~20k tokens"), "{why}");
    assert!(!why.contains("fetch_url results ~20k"), "{why}");
}

#[test]
fn an_overflow_is_explained_once_and_counts_images_by_their_tool() {
    let picture = ContentBlock::Media {
        handle: "media/shot.png".into(),
        mime_type: "image/png".into(),
        alt_text: None,
    };
    let sent = [
        Message {
            role: Role::Assistant,
            ..Message::user(vec![ContentBlock::tool_use("s", "screenshot", json!({}))])
        },
        Message::user(vec![
            ContentBlock::ToolResult {
                tool_use_id: "s".into(),
                content: String::new(),
                is_error: false,
                cache_control: None,
                media: vec![picture.clone(), picture.clone()],
                tool_search: false,
                not_run: false,
            },
            picture,
            ContentBlock::Thinking {
                provider: "p".into(),
                thinking: "hm".into(),
                signature: None,
            },
        ]),
        // Never sent, so never counted.
        Message {
            removed: Some("too big".into()),
            ..Message::user_text("x".repeat(90_000))
        },
    ];
    let mut request = ModelRequest::new("outward", "m", Vec::new());
    request.tools = vec![ToolDescriptor::new("screenshot", "look", json!({}))];
    let explain = |error| request.explain_overflow(&sent, error).to_string();
    let once = request.explain_overflow(&sent, ModelError::ContextOverflow("too long".into()));
    assert_eq!(
        once.to_string(),
        "context window exceeded: largest: screenshot images and files ~3k tokens, images and files ~1k tokens, tool definitions ~4 tokens, 2 smaller parts not shown; too long"
    );
    assert_eq!(explain(once.clone()), once.to_string());
    assert_eq!(explain(ModelError::Cancelled), "cancelled");
}

#[test]
pub(crate) fn a_child_that_dies_reports_interrupted_instead_of_running_forever() {
    let spawner = LoopSubagentSpawner::new(runtime(
        Arc::new(Exploding),
        Arc::new(Lab::new(CancelToken::new())),
    ));
    let handle = spawner.spawn(spec("boom"), &parent()).unwrap();
    let done = spawner.wait(&handle).unwrap();
    assert_eq!(done.status, SubagentStatus::Interrupted);
    assert!(
        done.summary.contains("the model blew up"),
        "{}",
        done.summary
    );
    assert_eq!(spawner.state(&handle), SubagentState::Finished(done));
}

#[test]
fn state_and_wait_timeout_tell_running_finished_and_unknown_apart() {
    let held = Arc::new(Held::default());
    let spawner = LoopSubagentSpawner::new(runtime(
        held.clone(),
        Arc::new(Lab::new(CancelToken::new())),
    ));
    let handle = spawner.spawn(spec("hold"), &parent()).unwrap();
    assert_eq!(spawner.state(&handle), SubagentState::Running);
    assert_eq!(spawner.status(&handle), None);
    let started = Instant::now();
    assert_eq!(
        spawner.wait_timeout(&handle, Duration::from_millis(50)),
        SubagentState::Running
    );
    assert!(started.elapsed() >= Duration::from_millis(50));

    held.release();
    let SubagentState::Finished(done) = spawner.wait_timeout(&handle, PATIENCE) else {
        panic!("the child should finish once released");
    };
    assert_eq!(
        (done.status, done.summary.as_str()),
        (SubagentStatus::Completed, "held reply")
    );

    let nobody = SubagentHandle {
        id: "sub-404".into(),
    };
    let started = Instant::now();
    assert_eq!(
        spawner.wait_timeout(&nobody, 10 * PATIENCE),
        SubagentState::Unknown
    );
    assert!(started.elapsed() < PATIENCE);
    assert_eq!(spawner.wait(&nobody), None);
    assert!(!spawner.cancel(&nobody));
}

#[test]
fn subagent_wait_blocks_until_the_child_reports() {
    let held = Arc::new(Held::default());
    let lab = Arc::new(Lab::new(CancelToken::new()));
    let spawner = Arc::new(LoopSubagentSpawner::new(runtime(held.clone(), lab.clone())));
    let tools = SubagentTools::new(lab, spawner);
    let names: Vec<String> = tools.descriptors().into_iter().map(|d| d.name).collect();
    assert!(names.contains(&"subagent_wait".to_string()), "{names:?}");

    let id = json_of(&tool(&tools, "subagent_spawn", json!({"task": "hold"})))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let timed_out = tool(&tools, "subagent_wait", json!({"id": id, "timeout_ms": 50}));
    assert!(!timed_out.is_error, "{}", timed_out.content);
    assert_eq!(json_of(&timed_out)["status"], "running");

    let releaser = {
        let held = held.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            held.release();
        })
    };
    let done = tool(&tools, "subagent_wait", json!({ "id": id }));
    releaser.join().unwrap();
    assert!(!done.is_error, "{}", done.content);
    let done = json_of(&done);
    assert_eq!(done["status"], "completed");
    assert_eq!(done["summary"], "held reply");

    let unknown = tool(&tools, "subagent_wait", json!({"id": "sub-404"}));
    assert!(
        unknown.is_error && unknown.content.contains("no sub-agent `sub-404`"),
        "{}",
        unknown.content
    );
    let missing = tool(&tools, "subagent_wait", json!({}));
    assert!(missing.is_error && missing.content.contains("`id`"));
}

#[test]
fn a_wait_names_its_limit_once_and_grows_with_the_childs_steps() {
    let held = Arc::new(Held::default());
    let lab = Arc::new(Lab::new(CancelToken::new()));
    let spawner = Arc::new(LoopSubagentSpawner::new(runtime(held.clone(), lab.clone())));
    let tools = SubagentTools::new(lab, spawner.clone());
    let id = json_of(&tool(&tools, "subagent_spawn", json!({"task": "hold"})))["id"].clone();
    let turn = CancelToken::new();
    std::thread::scope(|s| {
        let wait = ToolCall {
            id: "w".into(),
            name: "subagent_wait".into(),
            input: json!({"id": id, "timeout_ms": 400_000}),
        };
        let (tools, inner) = (&tools, turn.child());
        s.spawn(move || tools.execute_cancellable(&wait, &parent(), &inner));
        until("the wait names its limit", || turn.progress().call != 0);
        let waiting = turn.progress();
        assert_eq!(waiting.limit, Duration::from_secs(400));
        // A longer call beside it counts while it lasts.
        let longer = turn.within(Duration::from_secs(500), Alive::Command);
        assert_ne!(turn.progress().call, waiting.call);
        drop(longer);
        assert_eq!(turn.progress().call, waiting.call);
        let before = turn.beats();
        let handle = SubagentHandle {
            id: id.as_str().unwrap().into(),
        };
        let steps = spawner.beats(&handle);
        held.release();
        spawner.wait(&handle).unwrap();
        assert!(spawner.beats(&handle) >= steps && turn.beats() >= before);
    });
    assert_eq!(turn.progress().call, 0, "the wait is over");
}

#[test]
fn subagent_wait_returns_early_when_the_parent_turn_is_steered_or_cancelled() {
    let held = Arc::new(Held::default());
    let lab = Arc::new(Lab::new(CancelToken::new()));
    let spawner = Arc::new(LoopSubagentSpawner::new(runtime(held.clone(), lab.clone())));
    let tools = SubagentTools::new(lab, spawner.clone());
    let id = json_of(&tool(&tools, "subagent_spawn", json!({"task": "hold"})))["id"]
        .as_str()
        .unwrap()
        .to_string();

    for (by, note) in [
        ("steer", "new guidance"),
        ("note", "new guidance"),
        ("cancel", "cancelled"),
    ] {
        let turn = CancelToken::new();
        let signal = turn.clone();
        let signaller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            match by {
                "steer" => signal.steer("change of plan"),
                "note" => {
                    signal.steer_note("the build finished", Some("n1"), false);
                }
                _ => signal.cancel(),
            }
        });
        let started = Instant::now();
        let out = tools.execute_cancellable(
            &ToolCall {
                id: "w".into(),
                name: "subagent_wait".into(),
                input: json!({ "id": id }),
            },
            &parent(),
            &turn,
        );
        signaller.join().unwrap();
        assert!(started.elapsed() < PATIENCE);
        let out = json_of(&out);
        assert_eq!(out["status"], "running");
        assert!(out["note"].as_str().unwrap().contains(note), "{out}");
    }

    // Cancelling the child ends it with an explicit cancelled result.
    let cancelled = tool(&tools, "subagent_cancel", json!({ "id": id }));
    assert_eq!(json_of(&cancelled)["cancelled"], true);
    let done = spawner.wait(&SubagentHandle { id: id.clone() }).unwrap();
    assert_eq!(done.status, SubagentStatus::Cancelled);
}

#[test]
fn the_default_wait_timeout_polls_until_finished_or_the_deadline() {
    struct Flagged(AtomicBool);
    impl SubagentSpawner for Flagged {
        fn spawn(&self, _: SubagentSpec, _: &ToolContext) -> Result<SubagentHandle, SpawnError> {
            Ok(SubagentHandle { id: "only".into() })
        }
        fn status(&self, _: &SubagentHandle) -> Option<SubagentResult> {
            self.0.load(Ordering::SeqCst).then(|| SubagentResult {
                status: SubagentStatus::Completed,
                summary: "done".into(),
                artifacts: Vec::new(),
                evidence_refs: Vec::new(),
                usage: Usage::default(),
            })
        }
        fn cancel(&self, _: &SubagentHandle) -> bool {
            false
        }
    }

    let spawner = Arc::new(Flagged(AtomicBool::new(false)));
    let handle = spawner.spawn(spec("t"), &parent()).unwrap();
    assert_eq!(spawner.state(&handle), SubagentState::Running);
    let started = Instant::now();
    assert_eq!(
        spawner.wait_timeout(&handle, Duration::from_millis(40)),
        SubagentState::Running
    );
    assert!(started.elapsed() >= Duration::from_millis(40));
    let setter = {
        let spawner = spawner.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            spawner.0.store(true, Ordering::SeqCst);
        })
    };
    let state = spawner.wait_timeout(&handle, PATIENCE);
    setter.join().unwrap();
    assert!(
        matches!(state, SubagentState::Finished(ref r) if r.summary == "done"),
        "{state:?}"
    );
}

#[test]
fn dropping_the_spawner_cancels_children_still_running() {
    let held = Arc::new(Held::default());
    let spawner = LoopSubagentSpawner::new(runtime(
        held.clone(),
        Arc::new(Lab::new(CancelToken::new())),
    ));
    spawner.spawn(spec("hold"), &parent()).unwrap();
    assert!(eventually(|| held.entered.load(Ordering::SeqCst)));
    drop(spawner);
    assert!(eventually(|| held.saw_cancel.load(Ordering::SeqCst)));
}

// ---- Broken tools ----

#[test]
fn a_failing_tool_returns_its_own_error_and_nothing_else() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[("f1", "web_search", json!({"q": "a"}))]),
        calls(&[("f2", "web_search", json!({"q": "b"}))]),
        say("done"),
    ]));
    let mut history = Vec::new();
    rig.run(&cfg(), &mut history);
    assert_eq!(
        tool_results(&history[2]),
        [result("f1", "search backend down", true)]
    );
    assert_eq!(
        tool_results(&history[4]),
        [result("f2", "search backend down", true)]
    );
}

// ---- Keys that tell a repeated call ----

/// Notes the key each call came with.
#[derive(Default)]
struct Keys(Mutex<Vec<Option<String>>>);

impl ToolExecutor for Keys {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        ["write_note", "send_message"]
            .map(|name| {
                ToolDescriptor::new(name, "note", json!({})).with_effect(Effect::Write, false)
            })
            .into()
    }

    fn execute(&self, _: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.0.lock().unwrap().push(ctx.action_key.clone());
        ToolOutcome::ok("noted")
    }
}

/// Notes which model reply each call came from.
#[derive(Default)]
struct Replies(Mutex<Vec<Option<u64>>>);

impl ToolExecutor for Replies {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        Keys::default().descriptors()
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        ToolOutcome::error("not told which reply")
    }

    fn execute_cancellable(
        &self,
        _: &ToolCall,
        _: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        self.0.lock().unwrap().push(cancel.reply());
        ToolOutcome::ok("noted")
    }
}

#[test]
fn a_tool_can_tell_calls_of_one_reply_from_calls_of_the_next() {
    let tools = Replies::default();
    for _ in 0..2 {
        let note = |id| (id, "write_note", json!({"text": id}));
        let rig = Rig::new(Scripted::new(vec![
            calls(&[note("a"), note("b")]),
            calls(&[note("c")]),
            say("done"),
        ]));
        let deps = TurnDeps {
            tools: &tools,
            ..rig.deps()
        };
        run_turn(&deps, &cfg(), &mut Vec::new(), Message::user_text("go")).unwrap();
    }
    let from = tools.0.into_inner().unwrap();
    assert!(from[0].is_some() && from[0] == from[1]);
    assert_eq!(from[3], from[4]);
    let replies: std::collections::HashSet<_> = from.iter().collect();
    assert_eq!(replies.len(), 4);
}

#[test]
fn a_call_has_the_same_key_whenever_the_same_message_is_worked_on() {
    let keys = |cause: Option<&str>, ids: [&str; 3]| {
        let note = |id, text| calls(&[(id, "write_note", json!({"text": text}))]);
        let rig = Rig::new(Scripted::new(vec![
            note(ids[0], "book a table"),
            note(ids[1], "book a table"),
            note(ids[2], "tell Ana"),
            say("done"),
        ]));
        let tools = Keys::default();
        let deps = TurnDeps {
            tools: &tools,
            ..rig.deps()
        };
        let mut cfg = cfg();
        cfg.cause = cause.map(Cause::new);
        run_turn(&deps, &cfg, &mut Vec::new(), Message::user_text("go")).unwrap();
        tools.0.into_inner().unwrap()
    };
    let first = keys(Some("imessage:m1"), ["a1", "a2", "a3"]);
    // Another copy's model names its calls as it likes.
    assert_eq!(first, keys(Some("imessage:m1"), ["b1", "b2", "b3"]));
    // Asked for twice in one turn, it is meant twice.
    assert_ne!(first[0], first[1]);
    assert_ne!(first[0], first[2]);
    assert_ne!(first, keys(Some("imessage:m2"), ["a1", "a2", "a3"]));
    assert_eq!(keys(None, ["a1", "a2", "a3"]), [None, None, None]);
}

#[test]
fn a_message_has_the_same_key_however_its_lines_are_worded() {
    let key = |tool: &str, line: &str| {
        let menu = json!({"as_seen": line, "path": "/menu.png"});
        let input = json!({"as_said": line, "attachments": [menu], "text": "Dinner is at 7."});
        let rig = Rig::new(Scripted::new(vec![
            calls(&[("a", tool, input)]),
            say("done"),
        ]));
        let tools = Keys::default();
        let deps = TurnDeps {
            tools: &tools,
            ..rig.deps()
        };
        let mut cfg = cfg();
        cfg.cause = Some(Cause::new("imessage:m1"));
        run_turn(&deps, &cfg, &mut Vec::new(), Message::user_text("go")).unwrap();
        tools.0.into_inner().unwrap()
    };
    let [first, again] = ["Kit asked when.", "Kit wants the time."].map(|l| key("send_message", l));
    assert_eq!(first, again);
    // Neither word means anything special to any other tool.
    assert_ne!(key("write_note", "one"), key("write_note", "two"));
}

/// Says the same of each tool until it can be seen.
#[derive(Debug)]
struct SaidOnce;

impl ouro_core::turn::Remind for SaidOnce {
    fn before(&self, call: &ToolCall, seen: &[&ContentBlock]) -> Option<String> {
        let words = format!("about {}", call.name);
        let there = |b: &&ContentBlock| match b {
            ContentBlock::ToolResult { content, .. } => content.contains(&words),
            _ => false,
        };
        (!seen.iter().any(there)).then_some(words)
    }
}

#[test]
fn what_was_said_about_a_tool_comes_with_a_read_and_before_a_change() {
    let rig = Rig::new(Scripted::new(vec![
        calls(&[
            ("r1", "read", json!({"tag": "a"})),
            ("r2", "read", json!({"tag": "b"})),
            ("w1", "write_note", json!({})),
            ("w2", "deploy", json!({})),
        ]),
        calls(&[("w3", "write_note", json!({}))]),
        calls(&[("p1", "send_money", json!({}))]),
        calls(&[("p2", "send_money", json!({}))]),
    ]));
    let mut cfg = cfg();
    cfg.remind = Some(Arc::new(SaidOnce));
    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(asked) = rig.run(&cfg, &mut history) else {
        panic!("paying asks first");
    };
    // The question to a person is about the call as it is once the words were read.
    assert_eq!(asked.tool_call.id, "p2");
    let first = tool_results(&history[2]);
    assert!(first[0].1.contains("alone") && first[0].1.contains("about read"));
    assert!(!first[1].1.contains("about read"));
    assert!(first[2].1.contains("did not run yet") && first[2].1.contains("about write_note"));
    assert!(first[3].1.contains("held for you to read"));
    for id in ["w1", "w2", "p1", "p2"] {
        assert!(!rig.tools.started(id), "{id}");
    }
    assert!(rig.tools.started("w3"));
}

#[test]
fn only_the_two_lines_are_left_out_of_what_a_message_does() {
    let deed = |tool: &str, input: serde_json::Value| ouro_core::deed(tool, &input).into_owned();
    let seen = json!({"as_seen": "none", "path": "/menu.png"});
    assert_eq!(
        deed(
            "send_message",
            json!({"as_said": "Kit asked.", "attachments": [seen, "/map.png"]})
        ),
        json!({"attachments": [{"path": "/menu.png"}, "/map.png"]})
    );
    // An older caller's input, a wrong one and another tool's stay as they were.
    for (tool, input) in [
        (
            "send_message",
            json!({"attachments": [{"path": "/menu.png"}], "text": "hi"}),
        ),
        ("send_message", json!({"attachments": {"as_seen": "none"}})),
        ("send_message", json!("hi")),
        (
            "write_note",
            json!({"as_said": "Kit asked.", "attachments": [seen]}),
        ),
    ] {
        assert_eq!(deed(tool, input.clone()), input);
    }
}
