#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Nobody is left on read: a turn its host armed with the keep-in-touch rule holds work once the
//! person has waited too long for a word, and lets it go once the agent speaks, after two holds
//! in a row, or when a word can't be delivered. A turn with no rule is never held.

use ouro_core::exec::*;
use ouro_core::hooks::Hooks;
use ouro_core::keep_in_touch::{KeepInTouch, KeepInTouchTiming};
use ouro_core::message::*;
use ouro_core::policy::*;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::*;
use ouro_core::turn::*;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const TIMING: KeepInTouchTiming = KeepInTouchTiming {
    ack_after_ms: 15_000,
    update_every_ms: 300_000,
};

/// Each scripted step moves the clock to its time (ms since the turn started) before replying.
struct Steps {
    clock: Arc<ManualClock>,
    steps: Mutex<VecDeque<(u64, Vec<ModelEvent>)>>,
}

impl ModelExecutor for Steps {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let (at, events) = self.steps.lock().unwrap().pop_front().unwrap_or((
            u64::MAX,
            vec![
                ModelEvent::TextDelta("(script exhausted)".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
        ));
        if at != u64::MAX {
            let now = self.clock.now_ms();
            self.clock.advance(at.saturating_sub(now));
        }
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// `send_message` (fails when its input says `fail`) and `shell`; logs every call that ran.
#[derive(Default)]
struct Tools {
    ran: Mutex<Vec<String>>,
}

impl ToolExecutor for Tools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("send_message", "send", json!({}))
                .with_effect(Effect::Write, false),
            ToolDescriptor::new("shell", "run", json!({})).with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        self.ran.lock().unwrap().push(call.id.clone());
        if call.input["fail"] == true {
            ToolOutcome::error("sense disconnected")
        } else {
            ToolOutcome::ok("ok")
        }
    }
}

struct Rig {
    model: Steps,
    tools: Tools,
    hooks: Hooks,
    policy: PolicyEngine,
    approvals: MemoryApprovalStore,
    sink: MemorySink,
    redactor: SecretRedactor,
    clock: Arc<ManualClock>,
    rng: SeqRng,
    cancel: CancelToken,
}

impl Rig {
    /// A turn armed with the rule for conversation `c1`, started at clock 0.
    fn armed(steps: Vec<(u64, Vec<ModelEvent>)>) -> Self {
        let rig = Self::bare(steps);
        rig.cancel.keep_in_touch(rule());
        rig
    }

    fn bare(steps: Vec<(u64, Vec<ModelEvent>)>) -> Self {
        let clock = Arc::new(ManualClock::new(0));
        Self {
            model: Steps {
                clock: Arc::clone(&clock),
                steps: Mutex::new(steps.into()),
            },
            tools: Tools::default(),
            hooks: Hooks::empty(),
            policy: PolicyEngine::default(),
            approvals: MemoryApprovalStore::default(),
            sink: MemorySink::default(),
            redactor: SecretRedactor::new(),
            clock,
            rng: SeqRng::default(),
            cancel: CancelToken::new(),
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
            clock: self.clock.as_ref(),
            rng: &self.rng,
            cancel: &self.cancel,
        }
    }

    fn run(&self) -> Vec<Message> {
        let mut history = Vec::new();
        let cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
        let out = run_turn(&self.deps(), &cfg, &mut history, Message::user_text("go")).unwrap();
        assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
        history
    }

    fn run_streaming(&self) -> Vec<Message> {
        let mut history = Vec::new();
        let cfg = TurnConfig::new("bundle-1", "teams:c1", "outward", "test-model");
        let out = run_turn_streaming(
            &self.deps(),
            &cfg,
            &mut history,
            Message::user_text("go"),
            &mut |_| {},
        )
        .unwrap();
        assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");
        history
    }

    fn ran(&self) -> Vec<String> {
        self.tools.ran.lock().unwrap().clone()
    }

    fn events(&self, name: &str) -> Vec<TelemetryEvent> {
        self.sink
            .events()
            .into_iter()
            .filter(|e| e.name == name)
            .collect()
    }
}

fn rule() -> KeepInTouch {
    KeepInTouch::new("teams", TIMING, 0, "send_message", |c: &ToolCall| {
        c.name == "send_message" && c.input["conversation_id"] == "c1"
    })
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

fn word(id: &str) -> (&str, &'static str, Value) {
    (
        id,
        "send_message",
        json!({"conversation_id": "c1", "text": "on it"}),
    )
}

fn shell(id: &str) -> (&str, &'static str, Value) {
    (id, "shell", json!({"cmd": "ls"}))
}

fn done() -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta("done".into()),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

/// Every tool result in `history`, as (call id, content, is_error).
fn results(history: &[Message]) -> Vec<(String, String, bool)> {
    history
        .iter()
        .flat_map(|m| m.content.iter())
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

fn held(history: &[Message], id: &str) -> bool {
    results(history)
        .iter()
        .any(|(call, content, is_error)| call == id && *is_error && content.starts_with("held:"))
}

#[test]
fn work_is_held_once_the_person_has_waited_ack_after_with_no_word() {
    let rig = Rig::armed(vec![
        (20_000, calls(&[shell("s1")])),
        (21_000, calls(&[word("w1"), shell("s2")])),
        (22_000, done()),
    ]);
    let history = rig.run();
    assert!(held(&history, "s1"));
    let s1 = results(&history).into_iter().find(|r| r.0 == "s1").unwrap();
    assert!(s1.1.contains("nothing from you for 20s"), "{}", s1.1);
    assert!(s1.1.contains("`send_message`"));
    assert_eq!(rig.ran(), ["w1", "s2"]);
    let events = rig.events("keep_in_touch_held");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].attrs.get("owed"), Some(&json!("ack")));
    assert_eq!(events[0].attrs.get("sense"), Some(&json!("teams")));
    assert_eq!(events[0].attrs.get("quiet_ms"), Some(&json!(20_000)));
}

#[test]
fn work_before_ack_after_runs_without_a_word() {
    let rig = Rig::armed(vec![(14_000, calls(&[shell("s1")])), (14_500, done())]);
    rig.run();
    assert_eq!(rig.ran(), ["s1"]);
    assert!(rig.events("keep_in_touch_held").is_empty());
}

#[test]
fn a_word_to_the_conversation_clears_the_hold_until_update_every_passes() {
    let rig = Rig::armed(vec![
        (20_000, calls(&[word("w1"), shell("s1")])),
        (300_000, calls(&[shell("s2")])),
        (320_000, calls(&[shell("s3")])),
        (321_000, calls(&[word("w2")])),
        (322_000, calls(&[shell("s4")])),
        (323_000, done()),
    ]);
    let history = rig.run();
    assert_eq!(rig.ran(), ["w1", "s1", "s2", "w2", "s4"]);
    assert!(held(&history, "s3"));
    let s3 = results(&history).into_iter().find(|r| r.0 == "s3").unwrap();
    assert!(s3.1.contains("5 min ago"), "{}", s3.1);
    let events = rig.events("keep_in_touch_held");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].attrs.get("owed"), Some(&json!("update")));
}

#[test]
fn a_send_to_another_conversation_is_not_a_word() {
    let elsewhere = (
        "e1",
        "send_message",
        json!({"conversation_id": "c2", "text": "hi"}),
    );
    let rig = Rig::armed(vec![
        (5_000, calls(&[elsewhere])),
        (20_000, calls(&[shell("s1")])),
        (21_000, calls(&[word("w1")])),
        (22_000, done()),
    ]);
    let history = rig.run();
    assert_eq!(rig.ran(), ["e1", "w1"]);
    assert!(held(&history, "s1"));
    let events = rig.events("keep_in_touch_held");
    assert_eq!(events[0].attrs.get("owed"), Some(&json!("ack")));
}

#[test]
fn after_two_holds_in_a_row_the_work_goes_through() {
    let rig = Rig::armed(vec![
        (20_000, calls(&[shell("s1")])),
        (21_000, calls(&[shell("s2")])),
        (22_000, calls(&[shell("s3")])),
        (900_000, calls(&[shell("s4")])),
        (901_000, done()),
    ]);
    let history = rig.run();
    assert!(held(&history, "s1"));
    assert!(held(&history, "s2"));
    assert_eq!(rig.ran(), ["s3", "s4"]);
    assert_eq!(rig.events("keep_in_touch_held").len(), 2);
    let released = rig.events("keep_in_touch_released");
    assert_eq!(released.len(), 1);
    assert_eq!(
        released[0].attrs.get("reason"),
        Some(&json!("repeated_holds"))
    );
    assert_eq!(released[0].attrs.get("holds"), Some(&json!(2)));
    assert_eq!(released[0].level, Level::Warn);
}

#[test]
fn a_word_that_fails_to_send_stops_the_holds() {
    let failed = (
        "w1",
        "send_message",
        json!({"conversation_id": "c1", "text": "on it", "fail": true}),
    );
    let rig = Rig::armed(vec![
        (20_000, calls(&[failed])),
        (40_000, calls(&[shell("s1")])),
        (41_000, done()),
    ]);
    rig.run();
    assert_eq!(rig.ran(), ["w1", "s1"]);
    assert!(rig.events("keep_in_touch_held").is_empty());
    let released = rig.events("keep_in_touch_released");
    assert_eq!(released.len(), 1);
    assert_eq!(
        released[0].attrs.get("reason"),
        Some(&json!("word_not_delivered"))
    );
}

#[test]
fn a_turn_its_host_did_not_arm_is_never_held() {
    // Scheduled, CLI and sub-agent turns run on a token no sense host armed.
    let rig = Rig::bare(vec![(600_000, calls(&[shell("s1")])), (601_000, done())]);
    rig.run();
    assert_eq!(rig.ran(), ["s1"]);
    assert!(rig.events("keep_in_touch_held").is_empty());
}

#[test]
fn streamed_text_counts_as_a_word_only_where_the_chat_shows_it() {
    let text_and_work = |id: &str| {
        let mut events = vec![ModelEvent::TextDelta("checking the logs now".into())];
        events.extend(calls(&[shell(id)]));
        events
    };
    let shown = Rig::bare(vec![(20_000, text_and_work("s1")), (21_000, done())]);
    shown
        .cancel
        .keep_in_touch(rule().streamed_text_reaches_them(true));
    shown.run_streaming();
    assert_eq!(shown.ran(), ["s1"]);

    let hidden = Rig::armed(vec![
        (20_000, text_and_work("s1")),
        (21_000, calls(&[word("w1")])),
        (22_000, done()),
    ]);
    let history = hidden.run_streaming();
    assert!(held(&history, "s1"));
}
