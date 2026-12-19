#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Wave-3 excellence and parity regression suite. The shipped crates run together through
//! [`Daemon`], driven by scripted models and probe tools: no network, no sleeps, and every wait
//! bounded, so a broken contract fails fast instead of hanging.
//!
//! Each test guards one Wave-3 capability end to end:
//! 1. read-only tool calls run at the same time, their results land in call order, and a write
//!    call waits until every read before it is done;
//! 2. the cached prompt prefix (`system`, tools, earlier turns) stays byte-identical from one turn
//!    to the next, and the turn report adds up cache reads and writes;
//! 3. guidance steered into a running turn reaches the model before its next step and stops a
//!    booking it would have made, and a cancelled turn stops cleanly with its history whole;
//! 4. a sub-agent started in one turn is waited on in the next with one `subagent_wait`;
//! 5. reflection keeps a grounded episode and an obligation from a promise, and the next turn
//!    brings both back in its turn context while `system` stays the same;
//! 6. `read_file`, `grep` and `edit_file` page, search and explain a miss the way agents used to
//!    Claude Code and Pi expect.

use ouro_arc::{KIND_EPISODES, KIND_OBLIGATIONS};
use ouro_core::telemetry::TelemetryEvent;
use ouro_core::{
    CancelToken, ContentBlock, Effect, ManualClock, Message, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, Role, StopReason, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome, Trust, Usage,
};
use ouro_daemon::tools::SUBAGENT_ARC_KIND;
use ouro_daemon::{Daemon, TurnRequest};
use ouro_eval::fixtures::{FixtureOptions, create_synthetic_bundle};
use ouro_eval::harness_evals::{HISTORY_PREFIX_REUSE_REQUIRED, prefix_reuse};
use ouro_mind::prompt::turn_context_of;
use ouro_mind::reflection::SkipReason;
use ouro_sense_host::steer::SteerError;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// 2026-12-10T09:00:00Z: every test's clock starts here.
const NOW_MS: u64 = 1_796_893_200_000;

/// The longest any wait in this suite holds before it gives up and reports what it missed.
const PATIENCE: Duration = Duration::from_secs(30);

// ---- the world each test runs in ----

/// A synthetic bundle with a daemon on a manual clock.
struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    clock: Arc<ManualClock>,
    daemon: Daemon,
}

impl World {
    fn new() -> Self {
        Self::build(None)
    }

    /// A world whose daemon also holds `tools`, next to every built-in tool.
    fn with_tools(tools: Arc<dyn ToolExecutor>) -> Self {
        Self::build(Some(tools))
    }

    fn build(extra: Option<Arc<dyn ToolExecutor>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root =
            create_synthetic_bundle(dir.path(), "wave3", &FixtureOptions::default()).unwrap();
        let clock = Arc::new(ManualClock::new(NOW_MS));
        let mut daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
        if let Some(tools) = extra {
            daemon = daemon.with_extra_tools(tools);
        }
        Self {
            _dir: dir,
            root,
            clock,
            daemon,
        }
    }

    /// The history the daemon saved for `session`.
    fn saved(&self, session: &str) -> Vec<Message> {
        let path = self
            .root
            .join("state")
            .join("sessions")
            .join(format!("{session}.history.json"));
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
    }

    /// The `component:name` telemetry events of `session`, oldest first.
    fn events(&self, component: &str, name: &str, session: &str) -> Vec<TelemetryEvent> {
        self.daemon
            .telemetry()
            .into_iter()
            .filter(|e| e.component == component && e.name == name)
            .filter(|e| e.attrs.get("session_id").and_then(Value::as_str) == Some(session))
            .collect()
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join(rel)).unwrap()
    }
}

/// A turn from the default sender, keyed so a replay is caught as a duplicate.
fn request(session: &str, message: &str, key: &str) -> TurnRequest {
    let mut req = TurnRequest::new(session, message);
    req.inbound_key = Some(key.into());
    req
}

/// A turn from Alex, the synthetic bundle's family member, over AHP.
fn from_alex(session: &str, message: &str, key: &str) -> TurnRequest {
    let mut req = request(session, message, key);
    req.trust = Trust::Family;
    req.transport = Some("ahp".into());
    req.sender_name = Some("Alex Synthetic".into());
    req.friend_id = Some("friend-alex".into());
    req
}

// ---- scripted models ----

type Script = dyn Fn(&ModelRequest, usize) -> Vec<ModelEvent> + Send + Sync;

/// A model that answers from a script given each request and its call index, and keeps every
/// request it was sent.
struct Scripted {
    script: Box<Script>,
    seen: Mutex<Vec<ModelRequest>>,
}

impl Scripted {
    fn new(
        script: impl Fn(&ModelRequest, usize) -> Vec<ModelEvent> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            script: Box::new(script),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<ModelRequest> {
        lock(&self.seen).clone()
    }
}

impl ModelExecutor for Scripted {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let index = {
            let mut seen = lock(&self.seen);
            seen.push(request.clone());
            seen.len() - 1
        };
        let events = (self.script)(request, index);
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
    }
}

/// A final reply.
fn say(text: &str) -> Vec<ModelEvent> {
    say_with(text, Usage::default())
}

fn say_with(text: &str, used: Usage) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta(text.to_string()),
        ModelEvent::Usage(used),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

/// One step's tool calls, each `(id, tool, input)`.
fn call(calls: &[(&str, &str, Value)]) -> Vec<ModelEvent> {
    call_with(calls, Usage::default())
}

fn call_with(calls: &[(&str, &str, Value)], used: Usage) -> Vec<ModelEvent> {
    let mut events: Vec<ModelEvent> = calls
        .iter()
        .map(|(id, name, input)| {
            ModelEvent::Block(ContentBlock::tool_use(*id, *name, input.clone()))
        })
        .collect();
    events.push(ModelEvent::Usage(used));
    events.push(ModelEvent::Stop(StopReason::ToolUse));
    events
}

// ---- reading what the model saw and what the daemon saved ----

/// `(tool_use_id, content, is_error)` of each tool result in `message`, in order.
fn results(message: &Message) -> Vec<(String, String, bool)> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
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

fn call_ids(message: &Message) -> Vec<String> {
    message
        .tool_uses()
        .iter()
        .map(|(id, _, _)| (*id).to_string())
        .collect()
}

/// Every tool call in `history` has exactly one result, in the very next message and in call
/// order, and every result answers a call.
fn assert_paired(history: &[Message]) {
    for (i, message) in history.iter().enumerate() {
        let asked = call_ids(message);
        if !asked.is_empty() {
            assert_eq!(message.role, Role::Assistant, "calls in message {i}");
            let next = history
                .get(i + 1)
                .unwrap_or_else(|| panic!("the calls in message {i} have no results"));
            assert_eq!(next.role, Role::User, "results of message {i}");
            let answered: Vec<String> = results(next).into_iter().map(|r| r.0).collect();
            assert_eq!(answered, asked, "message {} answers message {i}", i + 1);
        }
        if !results(message).is_empty() {
            let before = i.checked_sub(1).map(|p| call_ids(&history[p]));
            assert!(
                before.is_some_and(|ids| !ids.is_empty()),
                "message {i} holds results no call asked for"
            );
        }
    }
}

/// `messages` as JSON with every cache marker removed: what a prompt cache compares.
fn unmarked(messages: &[Message]) -> String {
    let mut copy = messages.to_vec();
    for block in copy.iter_mut().flat_map(|m| m.content.iter_mut()) {
        match block {
            ContentBlock::Text { cache_control, .. }
            | ContentBlock::ToolResult { cache_control, .. } => *cache_control = None,
            _ => {}
        }
    }
    serde_json::to_string(&copy).unwrap()
}

/// Where the cache markers sit, as `(message, block)` positions.
fn marks(messages: &[Message]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (i, message) in messages.iter().enumerate() {
        for (j, block) in message.content.iter().enumerate() {
            if matches!(
                block,
                ContentBlock::Text {
                    cache_control: Some(_),
                    ..
                } | ContentBlock::ToolResult {
                    cache_control: Some(_),
                    ..
                }
            ) {
                out.push((i, j));
            }
        }
    }
    out
}

/// The message's last text block: the sender's own words, after any turn context.
fn last_text(message: &Message) -> &str {
    message
        .content
        .iter()
        .rev()
        .find_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or("")
}

fn system_text(request: &ModelRequest) -> String {
    request
        .system
        .iter()
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The JSON a tool result carried, when the model's reply was `tool said: <json>`.
fn reported(text: &str) -> Value {
    let body = text
        .strip_prefix("tool said: ")
        .unwrap_or_else(|| panic!("not a tool report: {text}"));
    serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"))
}

// ---- threads meeting without sleeps ----

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A value shared between threads, with a condvar that wakes every waiter when it changes.
struct Monitor<T> {
    state: Mutex<T>,
    changed: Condvar,
}

impl<T> Monitor<T> {
    fn new(value: T) -> Self {
        Self {
            state: Mutex::new(value),
            changed: Condvar::new(),
        }
    }

    fn update<R>(&self, change: impl FnOnce(&mut T) -> R) -> R {
        let out = change(&mut lock(&self.state));
        self.changed.notify_all();
        out
    }

    fn read<R>(&self, look: impl FnOnce(&T) -> R) -> R {
        look(&lock(&self.state))
    }

    /// Waits until `ready` holds, at most [`PATIENCE`], and says whether it does.
    fn wait_until(&self, ready: impl Fn(&T) -> bool) -> bool {
        let guard = lock(&self.state);
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, PATIENCE, |state| !ready(state))
            .unwrap_or_else(PoisonError::into_inner);
        ready(&guard)
    }
}

/// Named moments one thread marks and another waits for.
type Flags = Monitor<Vec<&'static str>>;

impl Monitor<Vec<&'static str>> {
    fn raise(&self, flag: &'static str) {
        self.update(|flags| flags.push(flag));
    }

    fn has(&self, flag: &'static str) -> bool {
        self.read(|flags| flags.contains(&flag))
    }

    fn await_flag(&self, flag: &'static str) -> bool {
        self.wait_until(|flags| flags.contains(&flag))
    }
}

fn flags() -> Flags {
    Monitor::new(Vec::new())
}

/// A probe tool's descriptor: any input, the given effect, no confirmation.
fn probe(name: &str, effect: Effect) -> ToolDescriptor {
    ToolDescriptor::new(
        name,
        format!("Synthetic `{name}` probe for the Wave-3 suite."),
        json!({"type": "object", "properties": {}}),
    )
    .with_effect(effect, false)
}

// ---- 1. parallel read-only tools ----

/// The parallel test's calls in call order: tool, effect, wave, and the slot it finishes in.
/// The four wave-1 reads finish in reverse call order, then the write, then wave 2 in reverse.
const PROBES: [(&str, Effect, usize, usize); 7] = [
    ("probe_alpha", Effect::Read, 1, 3),
    ("probe_bravo", Effect::Read, 1, 2),
    ("probe_charlie", Effect::Read, 1, 1),
    ("probe_delta", Effect::Read, 1, 0),
    ("probe_commit", Effect::Write, 0, 4),
    ("probe_echo", Effect::Read, 2, 6),
    ("probe_foxtrot", Effect::Read, 2, 5),
];
const PROBE_IDS: [&str; 7] = ["p1", "p2", "p3", "p4", "p5", "p6", "p7"];

#[derive(Default)]
struct Overlap {
    /// Probes running now, and the most that ever ran at once.
    active: usize,
    peak: usize,
    /// Reads of each wave that have started.
    arrived: [usize; 3],
    finished: Vec<&'static str>,
    faults: Vec<String>,
}

/// Reads that only finish once their whole wave is in flight, in a set order, and a write that
/// checks nothing else is running.
struct ParallelBench(Monitor<Overlap>);

impl ParallelBench {
    /// Waits for `ready`; when it never comes, records `fault`, after which no wait holds.
    fn settle(&self, ready: impl Fn(&Overlap) -> bool, fault: impl FnOnce(&Overlap) -> String) {
        self.0.wait_until(|s| !s.faults.is_empty() || ready(s));
        self.0.update(|s| {
            if s.faults.is_empty() && !ready(s) {
                let why = fault(s);
                s.faults.push(why);
            }
        });
    }

    fn read(&self, name: &'static str, wave: usize, slot: usize) {
        let size = PROBES.iter().filter(|p| p.2 == wave).count();
        self.0.update(|s| {
            if wave == 2 && !s.finished.contains(&"probe_commit") {
                s.faults
                    .push(format!("{name} started before probe_commit finished"));
            }
            s.active += 1;
            s.peak = s.peak.max(s.active);
            s.arrived[wave] += 1;
        });
        self.settle(
            |s| s.arrived[wave] == size,
            |s| {
                format!(
                    "only {} of the {size} wave-{wave} reads were in flight together",
                    s.arrived[wave]
                )
            },
        );
        self.settle(
            |s| s.finished.len() == slot,
            |s| format!("{name} never got its turn to finish after {:?}", s.finished),
        );
        self.0.update(|s| {
            s.active -= 1;
            s.finished.push(name);
        });
    }

    fn write(&self, name: &'static str, slot: usize) {
        self.0.update(|s| {
            if s.active > 0 {
                s.faults.push(format!(
                    "{name} ran while {} reads were in flight",
                    s.active
                ));
            }
            if s.finished.len() != slot {
                s.faults.push(format!(
                    "{name} ran when only {:?} had finished",
                    s.finished
                ));
            }
            s.finished.push(name);
        });
    }
}

impl ToolExecutor for ParallelBench {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        PROBES
            .iter()
            .map(|(name, effect, _, _)| probe(name, *effect))
            .collect()
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        let Some(&(name, effect, wave, slot)) = PROBES.iter().find(|p| p.0 == call.name) else {
            return ToolOutcome::error(format!("no probe named {}", call.name));
        };
        if effect == Effect::Read {
            self.read(name, wave, slot);
        } else {
            self.write(name, slot);
        }
        ToolOutcome::ok(format!("{name} result"))
    }
}

#[test]
fn read_only_calls_overlap_land_in_call_order_and_a_write_waits_for_them() {
    let bench = Arc::new(ParallelBench(Monitor::new(Overlap::default())));
    let world = World::with_tools(bench.clone());
    let model = Scripted::new(|_, i| match i {
        0 => call(
            &PROBES
                .iter()
                .zip(PROBE_IDS)
                .map(|(p, id)| (id, p.0, json!({})))
                .collect::<Vec<_>>(),
        ),
        _ => say("All seven probes reported back."),
    });

    let report = world
        .daemon
        .run_turn(
            &request("w3-parallel", "Run every probe.", "w3-parallel-1"),
            model.as_ref(),
        )
        .unwrap();

    assert_eq!(
        (report.status.as_str(), report.steps),
        ("completed", 2),
        "{report:?}"
    );
    let (faults, peak, finished) = bench
        .0
        .read(|s| (s.faults.clone(), s.peak, s.finished.clone()));
    assert!(faults.is_empty(), "{faults:#?}");
    assert_eq!(
        peak, 4,
        "all four first-wave reads must be in flight at once"
    );
    assert_eq!(
        finished,
        [
            "probe_delta",
            "probe_charlie",
            "probe_bravo",
            "probe_alpha",
            "probe_commit",
            "probe_foxtrot",
            "probe_echo",
        ],
        "each wave finishes in reverse call order, with the write alone between the waves"
    );

    // The model reads the results in call order, not in the order the calls finished.
    let in_call_order: Vec<(String, String, bool)> = PROBES
        .iter()
        .zip(PROBE_IDS)
        .map(|(p, id)| (id.to_string(), format!("{} result", p.0), false))
        .collect();
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(results(requests[1].messages.last().unwrap()), in_call_order);
    let history = world.saved("w3-parallel");
    assert_eq!(history.len(), 4);
    assert_paired(&history);
    assert_eq!(results(&history[2]), in_call_order);

    let batches: Vec<u64> = world
        .events("engine", "tool_batch", "w3-parallel")
        .iter()
        .filter_map(|e| e.attrs.get("calls").and_then(Value::as_u64))
        .collect();
    assert_eq!(
        batches,
        [4, 2],
        "two parallel batches: four reads, then the two after the write"
    );
}

// ---- 2. prompt-cache prefix stability and cache usage ----

#[test]
fn the_cached_prefix_stays_byte_identical_across_turns_and_cache_usage_adds_up() {
    let world = World::new();
    let model = Scripted::new(|_, i| match i {
        0 => call_with(
            &[(
                "c1",
                "read_file",
                json!({"path": "desk/_record/notes/project-alpha.md"}),
            )],
            usage(1200, 30, 0, 1100),
        ),
        1 => say_with(
            "Project Alpha targets 25 ms at p95.",
            usage(1300, 40, 1100, 150),
        ),
        2 => call_with(
            &[("c2", "grep", json!({"pattern": "latency", "path": "desk"}))],
            usage(1500, 20, 1250, 90),
        ),
        _ => say_with(
            "Latency comes up only in the Project Alpha note.",
            usage(1600, 25, 1340, 60),
        ),
    });

    let first = world
        .daemon
        .run_turn(
            &from_alex("w3-cache", "What does Project Alpha target?", "w3-cache-1"),
            model.as_ref(),
        )
        .unwrap();
    let after_first = world.saved("w3-cache");
    world.clock.advance(4 * 60_000);
    let second = world
        .daemon
        .run_turn(
            &from_alex("w3-cache", "Where else is latency mentioned?", "w3-cache-2"),
            model.as_ref(),
        )
        .unwrap();

    // Each report adds up its own steps' usage, cache reads and writes included.
    for (report, (input, output, read, written)) in [
        (&first, (2500, 70, 1100, 1250)),
        (&second, (3100, 45, 2590, 150)),
    ] {
        assert_eq!(
            (report.status.as_str(), report.steps),
            ("completed", 2),
            "{report:?}"
        );
        assert_eq!(
            (
                report.input_tokens,
                report.output_tokens,
                report.cache_read_tokens,
                report.cache_write_tokens
            ),
            (input, output, read, written)
        );
        assert_eq!(
            report.to_json()["usage"],
            json!({
                "input_tokens": input,
                "output_tokens": output,
                "cache_read_tokens": read,
                "cache_write_tokens": written,
            })
        );
    }
    let logged: Vec<(u64, u64)> = world
        .events("daemon", "turn_usage", "w3-cache")
        .iter()
        .map(|e| {
            (
                e.attrs["cache_read_tokens"].as_u64().unwrap(),
                e.attrs["cache_write_tokens"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(logged, [(1100, 1250), (2590, 150)]);

    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    // One cached system block and one tool catalog, byte-identical on every call.
    let system = &requests[0].system;
    assert_eq!(system.len(), 1);
    assert!(system[0].cache_control.is_some());
    for (k, req) in requests.iter().enumerate() {
        assert_eq!(&req.system, system, "system drifted on call {k}");
        assert_eq!(req.tools, requests[0].tools, "tools drifted on call {k}");
    }
    let text = system_text(&requests[0]);
    for turn_specific in [
        "time_utc",
        "2026-12-10",
        "What does Project Alpha target?",
        "Where else is latency mentioned?",
    ] {
        assert!(
            !text.contains(turn_specific),
            "system holds `{turn_specific}`"
        );
    }

    // A turn's second step sends its first step's messages again, unchanged.
    for (step1, step2) in [(0, 1), (2, 3)] {
        let sent = &requests[step1].messages;
        assert_eq!(
            unmarked(&requests[step2].messages[..sent.len()]),
            unmarked(sent),
            "call {step2} changed what call {step1} sent"
        );
    }
    // Turn 2 opens with turn 1's whole saved history, byte for byte, then its own message.
    let opening = &requests[2].messages;
    assert_eq!(after_first.len(), 4);
    assert_eq!(opening.len(), after_first.len() + 1);
    assert_eq!(unmarked(&opening[..4]), unmarked(&after_first));
    // The cache checkpoint sits on turn 1's reply: everything before the new message is reused.
    assert_eq!(marks(opening), [(3, 0)]);
    // The clock moved between the turns, and the time went with each turn's own message.
    for (k, time) in [
        (0, "time_utc: 2026-12-10T09:00:00Z"),
        (2, "time_utc: 2026-12-10T09:04:00Z"),
    ] {
        let context = turn_context_of(requests[k].messages.last().unwrap()).unwrap();
        assert!(
            context.contains(time),
            "call {k} lacks `{time}`:\n{context}"
        );
    }

    // Read in the order a provider's prompt cache reads it (tools, system, then messages, cache
    // markers aside): all of turn 1's last request is a prefix of turn 2's first.
    let reuse = prefix_reuse(
        &serde_json::to_value(&requests[1]).unwrap(),
        &serde_json::to_value(&requests[2]).unwrap(),
    );
    if let Err(why) = reuse.check(HISTORY_PREFIX_REUSE_REQUIRED) {
        panic!("{why}: {}", reuse.summary());
    }
    assert_eq!(reuse.diverges_in, "none", "{}", reuse.summary());
    assert!(reuse.history_bytes > 0, "{}", reuse.summary());
    assert_eq!(
        reuse.history_reused_bytes,
        reuse.history_bytes,
        "{}",
        reuse.summary()
    );
}

// ---- 3. live steering and foreground cancellation ----

const GUIDANCE: &str = "Actually, hold off on booking; Friday no longer works for me.";
const SLOTS: &str = "3 open slots on Friday: 09:00, 10:00, 14:00";

/// A lookup that holds until the test lets it go, and a booking that must not run once
/// guidance is waiting.
struct SteerBench {
    flags: Flags,
}

impl ToolExecutor for SteerBench {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            probe("probe_lookup", Effect::Read),
            probe("probe_book", Effect::Consequential),
        ]
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        match call.name.as_str() {
            "probe_lookup" => {
                self.flags.raise("lookup started");
                if self.flags.await_flag("lookup released") {
                    ToolOutcome::ok(SLOTS)
                } else {
                    ToolOutcome::error("the lookup was never released")
                }
            }
            "probe_book" => {
                self.flags.raise("booked");
                ToolOutcome::ok("booked Friday 10:00")
            }
            other => ToolOutcome::error(format!("no probe named {other}")),
        }
    }
}

#[test]
fn guidance_steered_mid_turn_arrives_before_the_next_step_and_preempts_the_booking() {
    let bench = Arc::new(SteerBench { flags: flags() });
    let world = World::with_tools(bench.clone());
    let model = Scripted::new(|req, i| match i {
        0 => call(&[
            ("s1", "probe_lookup", json!({})),
            ("s2", "probe_book", json!({"slot": "friday-10"})),
        ]),
        _ => say(&format!(
            "Nothing is booked. You said: {}",
            last_text(req.messages.last().unwrap())
        )),
    });
    let req = request("w3-steer", "Find a Friday slot and book it.", "w3-steer-1");

    let (started, listed, receipt, report) = std::thread::scope(|scope| {
        let turn = scope.spawn(|| world.daemon.run_turn(&req, model.as_ref()));
        let started = bench.flags.await_flag("lookup started");
        let listed = world
            .daemon
            .active_turns(None)
            .into_iter()
            .find(|t| t.session_id == "w3-steer")
            .map(|t| (t.transport, t.steerable));
        let receipt = world.daemon.steer_turn(None, "w3-steer", GUIDANCE);
        bench.flags.raise("lookup released");
        (started, listed, receipt, turn.join().unwrap().unwrap())
    });

    assert!(started, "the lookup never started");
    assert_eq!(
        listed,
        Some(("cli".to_string(), true)),
        "a running turn is listed as steerable"
    );
    assert_eq!(receipt.map(|r| r.session_id), Ok("w3-steer".to_string()));
    assert_eq!(
        (
            report.status.as_str(),
            report.steps,
            report.undelivered_guidance
        ),
        ("completed", 2, 0),
        "{report:?}"
    );
    assert!(
        !bench.flags.has("booked"),
        "the booking ran after guidance arrived"
    );

    // Step 1 never saw the guidance; step 2 sees it after both results, the booking skipped.
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !serde_json::to_string(&requests[0].messages)
            .unwrap()
            .contains(GUIDANCE)
    );
    let last = requests[1].messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(
        results(last),
        [
            ("s1".to_string(), SLOTS.to_string(), false),
            (
                "s2".to_string(),
                "skipped: new guidance from the user arrived before this ran; re-plan with it"
                    .to_string(),
                true
            ),
        ]
    );
    assert_eq!(last.content.len(), 3);
    assert_eq!(last_text(last), GUIDANCE);
    assert_eq!(
        report.text,
        format!("Nothing is booked. You said: {GUIDANCE}")
    );

    let preempted = world.events("engine", "tool_calls_preempted", "w3-steer");
    assert_eq!(preempted.len(), 1);
    assert_eq!(preempted[0].attrs["tool"], "probe_book");
    assert_eq!(preempted[0].attrs["skipped"], 1);
    let steered = world.events("engine", "turn_steered", "w3-steer");
    assert_eq!(steered.len(), 1);
    assert_eq!(steered[0].attrs["count"], 1);

    // Once the turn ends it is no longer listed or steerable, and its history is whole.
    assert!(
        world
            .daemon
            .active_turns(None)
            .iter()
            .all(|t| t.session_id != "w3-steer")
    );
    assert_eq!(
        world
            .daemon
            .steer_turn(None, "w3-steer", "One more thing.")
            .map(|r| r.session_id),
        Err(SteerError::NotSteerable("w3-steer".into()))
    );
    let history = world.saved("w3-steer");
    assert_eq!(history.len(), 4);
    assert_paired(&history);
    assert_eq!(unmarked(&history[..3]), unmarked(&requests[1].messages));
}

/// A scan that runs until its turn is cancelled, and a write that must never run after it.
struct CancelBench {
    flags: Flags,
}

impl ToolExecutor for CancelBench {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            probe("probe_scan", Effect::Read),
            probe("probe_mark", Effect::Write),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        _ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        match call.name.as_str() {
            "probe_scan" => {
                self.flags.raise("scan started");
                if self.flags.wait_until(|_| cancel.is_cancelled()) {
                    ToolOutcome::error("stopped: the turn was cancelled at row 1200 of 5000")
                } else {
                    ToolOutcome::error("the scan was never cancelled")
                }
            }
            "probe_mark" => {
                self.flags.raise("marked");
                ToolOutcome::ok("marked row 1200")
            }
            other => ToolOutcome::error(format!("no probe named {other}")),
        }
    }
}

#[test]
fn cancelling_a_turn_mid_tool_stops_it_cleanly_and_keeps_its_history_whole() {
    let bench = Arc::new(CancelBench { flags: flags() });
    let world = World::with_tools(bench.clone());
    let model = Scripted::new(|_, i| match i {
        0 => call(&[
            ("x1", "probe_scan", json!({})),
            ("x2", "probe_mark", json!({"row": 1200})),
        ]),
        _ => say("Picking up where the cancelled scan stopped."),
    });
    let token = CancelToken::new();
    let req = TurnRequest::new("w3-cancel", "Scan the ledger and mark the first anomaly.");

    let (started, report) = std::thread::scope(|scope| {
        let turn = scope.spawn(|| {
            world
                .daemon
                .run_turn_unjournaled(&req, model.as_ref(), token.clone())
        });
        let started = bench.flags.await_flag("scan started");
        token.cancel();
        // Raising a flag takes the bench's lock and wakes the scan, so the cancel is never missed.
        bench.flags.raise("cancel sent");
        (started, turn.join().unwrap().unwrap())
    });

    assert!(started, "the scan never started");
    assert_eq!(report.status, "cancelled", "{report:?}");
    assert_eq!(
        model.requests().len(),
        1,
        "no model step runs after the cancel"
    );
    assert!(!bench.flags.has("marked"), "a call after the cancel ran");
    assert!(!world.daemon.is_session_busy("w3-cancel"));
    let history = world.saved("w3-cancel");
    assert_eq!(history.len(), 3);
    assert_paired(&history);
    assert_eq!(
        results(&history[2]),
        [
            (
                "x1".to_string(),
                "stopped: the turn was cancelled at row 1200 of 5000".to_string(),
                true
            ),
            ("x2".to_string(), "skipped: cancelled".to_string(), true),
        ]
    );

    // The next turn starts from that history, byte for byte, and keeps it.
    let next = world
        .daemon
        .run_turn_unjournaled(
            &TurnRequest::new("w3-cancel", "Try again, please."),
            model.as_ref(),
            CancelToken::new(),
        )
        .unwrap();
    assert_eq!(next.status, "completed", "{next:?}");
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(unmarked(&requests[1].messages[..3]), unmarked(&history));
    let after = world.saved("w3-cancel");
    assert_eq!(after.len(), 5);
    assert_paired(&after);
    assert_eq!(unmarked(&after[..3]), unmarked(&history));
}

// ---- 4. a sub-agent across turns ----

const CHILD_TASK: &str = "CHILD: count the open invoices in the synthetic ledger";

/// `/tool <name> <json input>`, as the routing model below reads a message.
fn slash_tool(text: &str) -> Option<(String, Value)> {
    let (name, input) = text.strip_prefix("/tool ")?.split_once(' ')?;
    Some((name.to_string(), serde_json::from_str(input).ok()?))
}

#[test]
fn a_child_spawned_in_one_turn_is_waited_on_in_the_next_with_one_subagent_wait() {
    let world = World::new();
    let flags = Arc::new(flags());
    // One model for the conversation and its child, routed by what each request ends with.
    let model = {
        let flags = Arc::clone(&flags);
        Scripted::new(move |req, i| {
            let last = req.messages.last().unwrap();
            if let Some((_, content, _)) = results(last).pop() {
                return say(&format!("tool said: {content}"));
            }
            let text = last_text(last);
            if text.starts_with("CHILD:") {
                flags.raise("child started");
                if !flags.await_flag("gate open") {
                    return say("the child gave up waiting for its gate");
                }
                return say(&format!("child report: {text}"));
            }
            let Some((name, input)) = slash_tool(text) else {
                return say("nothing to do");
            };
            if name == "subagent_wait" {
                flags.raise("wait requested");
            }
            let id = format!("t{i}");
            call(&[(id.as_str(), name.as_str(), input)])
        })
    };
    let store = world.daemon.arc_store().unwrap();
    let record = |id: &str| {
        store
            .get_record(SUBAGENT_ARC_KIND, id)
            .unwrap()
            .unwrap_or_else(|| panic!("no record for {id}"))
            .body
    };

    // Turn 1 starts the child and ends while the child is still working.
    let spawn = format!("/tool subagent_spawn {}", json!({"task": CHILD_TASK}));
    let first = world
        .daemon
        .run_turn_arc(
            &request("w3-children", &spawn, "w3-children-1"),
            model.clone(),
        )
        .unwrap();
    assert_eq!(first.status, "completed", "{first:?}");
    let spawned = reported(&first.text);
    let id = spawned["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("sub-"), "{spawned}");
    assert_eq!(
        spawned["next"],
        "call subagent_wait with this id to get the result"
    );
    let running = record(&id);
    assert_eq!(running["state"], "running", "{running}");
    assert_eq!(running["parent_session"], "w3-children");
    assert_eq!(running["task"], CHILD_TASK);

    // Turn 2 waits once. The child's gate opens only after the model asks to wait, so the child
    // is still running when the wait starts or has only just finished.
    let wait = format!(
        "/tool subagent_wait {}",
        json!({"id": id, "timeout_ms": 120_000})
    );
    let clock = Instant::now();
    let second = std::thread::scope(|scope| {
        scope.spawn(|| {
            if flags.await_flag("wait requested") {
                flags.raise("gate open");
            }
        });
        world.daemon.run_turn_arc(
            &request("w3-children", &wait, "w3-children-2"),
            model.clone(),
        )
    })
    .unwrap();
    let waited = clock.elapsed();
    assert_eq!(second.status, "completed", "{second:?}");
    assert!(
        waited < Duration::from_secs(10),
        "the 120 s wait must end when the child reports, not when it times out ({waited:?})"
    );
    let result = reported(&second.text);
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["summary"], format!("child report: {CHILD_TASK}"));

    let history = world.saved("w3-children");
    assert_paired(&history);
    let calls_to = |tool: &str| {
        history
            .iter()
            .flat_map(|m| m.tool_uses())
            .filter(|(_, name, _)| *name == tool)
            .count()
    };
    assert_eq!(
        (
            calls_to("subagent_spawn"),
            calls_to("subagent_wait"),
            calls_to("subagent_status")
        ),
        (1, 1, 0),
        "one spawn and one wait, with no polling"
    );
    let finished = record(&id);
    assert_eq!(finished["state"], "finished", "{finished}");
    assert_eq!(finished["result"]["status"], "completed");
    assert_eq!(
        finished["result"]["summary"],
        format!("child report: {CHILD_TASK}")
    );
    // The child ran on its own history, holding only its task.
    let child_calls: Vec<ModelRequest> = model
        .requests()
        .into_iter()
        .filter(|r| r.messages.iter().any(|m| last_text(m) == CHILD_TASK))
        .collect();
    assert_eq!(child_calls.len(), 1);
    assert_eq!(child_calls[0].messages.len(), 1);
    assert!(world.daemon.telemetry().iter().any(|e| {
        e.component == "subagents"
            && e.name == "subagent_finished"
            && e.attrs["subagent_id"] == id.as_str()
            && e.attrs["status"] == "completed"
    }));

    // Another conversation gets no answer for the child's id.
    let foreign = format!(
        "/tool subagent_wait {}",
        json!({"id": id, "timeout_ms": 1_000})
    );
    let other = world
        .daemon
        .run_turn_arc(&request("w3-other", &foreign, "w3-other-1"), model.clone())
        .unwrap();
    let refusal = format!("no sub-agent `{id}`; use an id that subagent_spawn returned");
    assert_eq!(other.text, format!("tool said: {refusal}"));
    let other_history = world.saved("w3-other");
    assert_eq!(
        results(&other_history[2])
            .into_iter()
            .map(|(_, content, is_error)| (content, is_error))
            .collect::<Vec<_>>(),
        [(refusal, true)]
    );

    // The result outlives the turn that waited for it.
    let status = format!("/tool subagent_status {}", json!({"id": id}));
    let third = world
        .daemon
        .run_turn_arc(
            &request("w3-children", &status, "w3-children-3"),
            model.clone(),
        )
        .unwrap();
    assert_eq!(reported(&third.text)["status"], "completed");
}

// ---- 5. grounded reflection and episodic continuity ----

const PROMISE: &str = "I'll send you the draft tomorrow morning.";

#[test]
fn reflection_grounds_an_episode_and_a_promise_that_the_next_turn_brings_back() {
    let world = World::new();
    let model = Scripted::new(|_, i| match i {
        0 => say(&format!(
            "We decided to use the March numbers because they are final. {PROMISE}"
        )),
        _ => say("On track: the draft goes out tomorrow morning."),
    });

    let first = world
        .daemon
        .run_turn(
            &from_alex(
                "w3-alex",
                "Quarterly report: which numbers should we use?",
                "w3-alex-1",
            ),
            model.as_ref(),
        )
        .unwrap();
    assert_eq!(first.status, "completed", "{first:?}");
    let after_first = world.saved("w3-alex");
    assert_eq!(after_first.len(), 2);

    let reflection = world.daemon.reflect_session("w3-alex").unwrap();
    assert_eq!(reflection.episodes_saved.len(), 1, "{reflection:#?}");
    assert_eq!(reflection.promises.len(), 1, "{reflection:#?}");
    let promise = &reflection.promises[0];
    assert_eq!(promise.quoted_snippet, PROMISE);
    assert_eq!(promise.session_id, "w3-alex");
    assert_eq!(
        promise
            .due_hint
            .as_ref()
            .and_then(|due| due.resolved.as_deref()),
        Some("2026-12-11"),
        "\"tomorrow\" said on 2026-12-10"
    );
    assert_eq!(
        reflection.obligations_opened,
        std::slice::from_ref(&promise.id)
    );

    // Grounded: the episode names its session, its turns and a fingerprint of their content.
    let store = world.daemon.arc_store().unwrap();
    let episodes = store.session_episodes("w3-alex").unwrap();
    assert_eq!(episodes.len(), 1);
    let episode = &episodes[0].body;
    assert_eq!(episode.id, reflection.episodes_saved[0]);
    let origin = episode
        .origin()
        .expect("a reflected episode records where it came from");
    assert_eq!(origin.session_id, "w3-alex");
    assert!(
        origin.overlaps(promise.turn_index, promise.turn_index),
        "{origin:?} covers turn {}",
        promise.turn_index
    );
    assert_eq!(origin.fingerprint.len(), 64);
    assert!(origin.fingerprint.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(episode.friend_ids, ["friend-alex"]);

    let obligation = store
        .get_record(KIND_OBLIGATIONS, &promise.id)
        .unwrap()
        .expect("the promise is an open obligation")
        .body;
    assert_eq!(obligation["status"], "pending", "{obligation}");
    assert_eq!(obligation["content"], PROMISE);
    assert_eq!(obligation["dueAt"], "2026-12-11");
    assert_eq!(obligation["origin"]["friendId"], "friend-alex");
    assert_eq!(
        obligation["sourceProvenance"],
        json!({
            "kind": "agent_promise",
            "source": "reflection",
            "ref": format!("w3-alex#{}", promise.turn_index),
        })
    );

    // Reflecting again keeps nothing twice.
    let again = world.daemon.reflect_session("w3-alex").unwrap();
    assert!(again.episodes_saved.is_empty(), "{again:#?}");
    assert!(again.obligations_opened.is_empty(), "{again:#?}");
    assert!(
        again
            .skipped
            .iter()
            .any(|s| matches!(s.reason, SkipReason::AlreadyReflected)),
        "{again:#?}"
    );

    // An older memory of Alex with nothing to do with the report, which the next turn leaves out.
    store
        .put_record(
            KIND_EPISODES,
            "ep-w3-harbor",
            &json!({
                "id": "ep-w3-harbor",
                "timestamp": "2026-12-09T08:00:00Z",
                "kind": "care_event",
                "summary": "Alex takes an oat flat white at the harbor cafe before the ferry.",
                "why_it_mattered": "A small kindness to remember on travel days.",
                "related_entities": ["friend-alex"],
                "salience": "low",
                "friend_ids": ["friend-alex"],
            }),
        )
        .unwrap();

    world.clock.advance(2 * 3_600_000);
    let second = world
        .daemon
        .run_turn(
            &from_alex("w3-alex", "Quarterly report: any progress?", "w3-alex-2"),
            model.as_ref(),
        )
        .unwrap();
    assert_eq!(second.status, "completed", "{second:?}");

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let before = turn_context_of(requests[0].messages.last().unwrap()).unwrap();
    assert!(
        !before.contains("open_items"),
        "nothing was owed before reflection:\n{before}"
    );
    // The open promise comes first, then the episode that matches this turn's words.
    let context = turn_context_of(requests[1].messages.last().unwrap()).unwrap();
    let in_order = [
        "friend_context: Alex Synthetic [friend:friend-alex] (trust: family)".to_string(),
        "open_items (1, soonest due first):".to_string(),
        PROMISE.to_string(),
        "(due: 2026-12-11)".to_string(),
        format!("[obligation:{} status=pending]", promise.id),
        "relevant_episodes:".to_string(),
        format!("[episode:{} ", episode.id),
    ];
    let mut from = 0;
    for needle in &in_order {
        let at = context[from..]
            .find(needle.as_str())
            .unwrap_or_else(|| panic!("`{needle}` is missing or out of order in:\n{context}"));
        from += at + needle.len();
    }
    assert!(
        !context.to_lowercase().contains("harbor"),
        "an unrelated episode reached the turn:\n{context}"
    );

    // Continuity rides on the turn: system is unchanged and turn 1 goes out again as it was.
    assert_eq!(requests[0].system, requests[1].system);
    let system = system_text(&requests[1]);
    for turn_specific in [
        PROMISE,
        "open_items",
        "friend_context:",
        "relevant_episodes",
        "time_utc",
        promise.id.as_str(),
    ] {
        assert!(
            !system.contains(turn_specific),
            "system holds `{turn_specific}`"
        );
    }
    assert_eq!(
        unmarked(&requests[1].messages[..after_first.len()]),
        unmarked(&after_first)
    );

    // The memory left out above is a real one: a turn about it brings it back.
    world.clock.advance(60_000);
    world
        .daemon
        .run_turn(
            &from_alex(
                "w3-alex",
                "Which harbor cafe do I like before the ferry?",
                "w3-alex-3",
            ),
            model.as_ref(),
        )
        .unwrap();
    let requests = model.requests();
    let about_coffee = turn_context_of(requests[2].messages.last().unwrap()).unwrap();
    assert!(
        about_coffee.contains("[episode:ep-w3-harbor "),
        "a turn about the harbor cafe recalls it:\n{about_coffee}"
    );
}

// ---- 6. tool ergonomics through the daemon ----

const MAIN_RS: &str = "fn main() {\n\tlet x = 1;\n\tprintln!(\"{x}\");\n}\n";

/// The line a `read_file` footer says to continue from.
fn continue_line(page: &str) -> Option<usize> {
    let (_, tail) = page.rsplit_once("continue with start_line ")?;
    tail.trim_end_matches(']').parse().ok()
}

/// What the model was shown for each tool call of the turn, by call id.
fn shown(request: &ModelRequest) -> impl Fn(&str) -> (String, bool) + '_ {
    |id: &str| {
        request
            .messages
            .iter()
            .flat_map(results)
            .find(|r| r.0 == id)
            .map(|(_, content, is_error)| (content, is_error))
            .unwrap_or_else(|| panic!("no result for {id}"))
    }
}

#[test]
fn read_file_grep_and_edit_file_page_search_and_explain_misses_through_the_daemon() {
    let world = World::new();
    world.write(
        "project/notes.txt",
        &(1..=10).map(|i| format!("line {i}\n")).collect::<String>(),
    );
    world.write(
        "project/wide.txt",
        &(1..=2_000)
            .map(|i| format!("{i:04} {}\n", "y".repeat(95)))
            .collect::<String>(),
    );
    world.write("project/src/a.rs", "todo\nfine\ntodo\n");
    world.write("project/src/b.rs", "todo\n");
    world.write("project/src/c.rs", "fine\n");
    world.write(
        "project/greek.txt",
        "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n",
    );
    world.write(
        "project/config.py",
        "DEBUG = False\nPORT = 8080\nHOST = \"0.0.0.0\"\nWORKERS = 4\n",
    );
    world.write("project/main.rs", MAIN_RS);
    // A shell call's full output, saved the way the sandbox writes it.
    let rows: String = (1..=5_000).map(|i| format!("row {i}\n")).collect();
    world.write(
        "state/overflow/run-w3-1.log",
        &format!(
            "--- stdout ---\n{}\n--- stderr ---\nwarning: disk almost full\n",
            rows.trim_end()
        ),
    );
    let overflow = world
        .root
        .join("state")
        .join("overflow")
        .join("run-w3-1.log")
        .to_string_lossy()
        .into_owned();

    let model = Scripted::new(move |req, i| match i {
        0 => call(&[
            (
                "r1",
                "read_file",
                json!({"path": "project/notes.txt", "start_line": 3, "end_line": 5}),
            ),
            (
                "r2",
                "read_file",
                json!({"path": "project/notes.txt", "start_line": -2}),
            ),
            ("r3", "read_file", json!({"path": "project/wide.txt"})),
            (
                "r4",
                "read_file",
                json!({"path": overflow, "start_line": -3}),
            ),
            (
                "r5",
                "grep",
                json!({"pattern": "^row 4999$", "path": overflow}),
            ),
            (
                "r6",
                "grep",
                json!({"pattern": "todo", "path": "project/src", "output_mode": "count"}),
            ),
            (
                "r7",
                "grep",
                json!({"pattern": "todo", "path": "project/src", "output_mode": "files_with_matches"}),
            ),
            (
                "r8",
                "grep",
                json!({"pattern": "gamma|theta", "path": "project/greek.txt", "context_lines": 1}),
            ),
        ]),
        1 => {
            // Follow the page footer, and try two edits whose `old` does not fit the file.
            let next = continue_line(&shown(req)("r3").0).unwrap_or(1);
            call(&[
                (
                    "p2",
                    "read_file",
                    json!({"path": "project/wide.txt", "start_line": next, "end_line": next + 1}),
                ),
                (
                    "e1",
                    "edit_file",
                    json!({
                        "path": "project/config.py",
                        "old": "PORT = 8080\nHOST = \"localhost\"\nWORKERS = 4\n",
                        "new": "PORT = 9090\n",
                    }),
                ),
                (
                    "e2",
                    "edit_file",
                    json!({
                        "path": "project/main.rs",
                        "old": "    let x = 1;\n    println!(\"{x}\");",
                        "new": "    let x = 2;\n    println!(\"{x}\");",
                    }),
                ),
            ])
        }
        // The miss showed the file's real HOST line; the corrected edit uses it.
        2 => call(&[(
            "e3",
            "edit_file",
            json!({
                "path": "project/config.py",
                "old": "PORT = 8080\nHOST = \"0.0.0.0\"\n",
                "new": "PORT = 9090\nHOST = \"0.0.0.0\"\n",
            }),
        )]),
        _ => say("Paged, searched and fixed the port."),
    });

    let report = world
        .daemon
        .run_turn(
            &request("w3-tools", "Page, search and fix the config.", "w3-tools-1"),
            model.as_ref(),
        )
        .unwrap();
    assert_eq!(
        (report.status.as_str(), report.steps),
        ("completed", 4),
        "{report:?}"
    );
    let requests = model.requests();
    let got = shown(requests.last().unwrap());
    let ok = |text: &str| (text.to_string(), false);

    // Ranged reads, counting back from the end too.
    assert_eq!(
        got("r1"),
        ok(
            "     3\tline 3\n     4\tline 4\n     5\tline 5\n[lines 3-5 of 10; continue with start_line 6]"
        )
    );
    assert_eq!(
        got("r2"),
        ok("     9\tline 9\n    10\tline 10\n[lines 9-10 of 10]")
    );

    // A page stops at 64 KiB and says where to go on; the next page starts right there.
    let (page, failed) = got("r3");
    assert!(!failed, "{page}");
    let (body, footer) = page.rsplit_once('\n').unwrap();
    assert!(body.len() <= 64 * 1024, "{} bytes", body.len());
    let last: usize = body
        .lines()
        .last()
        .unwrap()
        .trim_start()
        .split('\t')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!((500..2_000).contains(&last), "{last}");
    assert_eq!(
        footer,
        format!(
            "[lines 1-{last} of 2000; stopped at the 64 KiB output limit; continue with start_line {}]",
            last + 1
        )
    );
    let y = "y".repeat(95);
    let (a, b) = (last + 1, last + 2);
    assert_eq!(
        got("p2"),
        ok(&format!(
            "{a:>6}\t{a:04} {y}\n{b:>6}\t{b:04} {y}\n[lines {a}-{b} of 2000; continue with start_line {}]",
            b + 1
        ))
    );

    // A saved full output is sliced and searched by its absolute path.
    assert_eq!(
        got("r4"),
        ok(
            "  5001\trow 5000\n  5002\t--- stderr ---\n  5003\twarning: disk almost full\n[lines 5001-5003 of 5003]"
        )
    );
    assert_eq!(got("r5"), ok("state/overflow/run-w3-1.log:5000:row 4999"));

    // ripgrep's output modes and context lines.
    assert_eq!(
        got("r6"),
        ok("project/src/a.rs:2\nproject/src/b.rs:1\n[total: 3 matching lines in 2 files]")
    );
    assert_eq!(got("r7"), ok("project/src/a.rs\nproject/src/b.rs"));
    assert_eq!(
        got("r8"),
        ok(
            "project/greek.txt-2-beta\nproject/greek.txt:3:gamma\nproject/greek.txt-4-delta\n--\nproject/greek.txt-7-eta\nproject/greek.txt:8:theta"
        )
    );

    // A missed edit shows the closest lines and what differs, and changes nothing.
    assert_eq!(
        got("e1"),
        (
            "`old` was not found in project/config.py; nothing changed. The closest text is lines 2-4, where 2 of 3 lines match exactly. The first difference is line 3:\n  file: `HOST = \"0.0.0.0\"`\n  old:  `HOST = \"localhost\"`\n     1\tDEBUG = False\n     2\tPORT = 8080\n     3\tHOST = \"0.0.0.0\"\n     4\tWORKERS = 4\nread_file with start_line 1 and end_line 4 shows the current text.".to_string(),
            true
        )
    );
    assert_eq!(
        got("e2"),
        (
            "`old` was not found in project/main.rs; nothing changed. `old` matches lines 2-3 except for whitespace: line 2 starts with 1 tab in the file but 4 spaces in `old`. Copy the exact whitespace from the file:\n     1\tfn main() {\n     2\t\tlet x = 1;\n     3\t\tprintln!(\"{x}\");\n     4\t}\nread_file with start_line 1 and end_line 4 shows the current text.".to_string()
                + &ouro_core::turn::broken_tool_note("edit_file"),
            true
        )
    );
    assert_eq!(world.read("project/main.rs"), MAIN_RS);
    // The corrected edit lands, and says where.
    assert_eq!(
        got("e3"),
        ok("replaced 1 occurrence(s) in project/config.py at line 2")
    );
    assert_eq!(
        world.read("project/config.py"),
        "DEBUG = False\nPORT = 9090\nHOST = \"0.0.0.0\"\nWORKERS = 4\n"
    );
    assert_paired(&world.saved("w3-tools"));
}

#[cfg(unix)]
#[test]
fn a_real_shell_overflow_is_saved_and_paged_back_through_the_daemon() {
    use ouro_sandbox::{NetworkScope, SandboxSpec};

    let world = World::new();
    let spec = SandboxSpec::locked_down("workspace")
        .network(NetworkScope::Deny)
        .reads(&world.root)
        .writes(&world.root);
    if world.daemon.sandbox().select(&spec).is_err() {
        // This host cannot enforce the profile the shell runs under.
        return;
    }
    let model = Scripted::new(|req, i| match i {
        0 => call(&[("s1", "shell", json!({"command": "seq 1 20000"}))]),
        1 => {
            let (_, output, _) = results(req.messages.last().unwrap()).remove(0);
            let body: Value = serde_json::from_str(&output).unwrap_or_default();
            let full = body["full_output"].as_str().unwrap_or_default().to_string();
            let note = body["full_output_note"].as_str().unwrap_or_default();
            let rel = note.split('`').nth(1).unwrap_or_default().to_string();
            call(&[
                (
                    "s2",
                    "read_file",
                    json!({"path": full, "start_line": 20_001, "end_line": 20_001}),
                ),
                ("s3", "grep", json!({"pattern": "^19999$", "path": rel})),
            ])
        }
        _ => say("Read the saved output back."),
    });

    let report = world
        .daemon
        .run_turn(
            &request("w3-shell", "Count to 20000.", "w3-shell-1"),
            model.as_ref(),
        )
        .unwrap();
    assert_eq!(
        (report.status.as_str(), report.steps),
        ("completed", 3),
        "{report:?}"
    );
    let requests = model.requests();
    let got = shown(requests.last().unwrap());
    let (output, failed) = got("s1");
    assert!(!failed, "{output}");
    let body: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(body["output_truncated"], true, "{body}");
    let note = body["full_output_note"].as_str().unwrap();
    assert!(
        note.contains("state/overflow/run-") && note.contains("read_file") && note.contains("grep"),
        "{note}"
    );
    let rel = note.split('`').nth(1).unwrap();
    let (line, failed) = got("s2");
    assert!(!failed && line.starts_with(" 20001\t20000\n"), "{line}");
    assert_eq!(got("s3"), (format!("{rel}:20000:19999"), false));
}
