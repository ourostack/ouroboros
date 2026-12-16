#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Presence: a person who writes while the turn answering them is deep in long tool calls
//! hears back within the window, written by the model from what they said and what the turn is
//! doing, or a plain fallback line when the model can't; a follow-up during a long tool call is
//! answered at once; nothing goes out twice, after the turn has answered, while paused, to a
//! stranger or for a group message that doesn't address the agent; and the typing indicator
//! stays on while the turn runs.

mod common;

use common::*;
use ouro_core::exec::{CancelToken, ManualClock, Trust};
use ouro_core::policy::MemoryApprovalStore;
use ouro_core::telemetry::{MemorySink, TelemetryEvent};
use ouro_core::{
    Effect, Message, ModelError, ModelEvent, StopReason, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome,
};
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::host::Host;
use ouro_sense_host::presence::{self, PresenceBrief};
use ouro_sense_host::runner::{
    ApprovalDecision, CoreTurnRunner, TurnReply, TurnRequest, TurnRunner,
};
use ouro_sense_host::steer::STEER_MODE;
use ouro_sense_sdk::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const START_MS: u64 = 1_700_000_000_000;
const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;

/// Parks each caller until the test lets it go, so a test can act while a tool call or a turn
/// is provably still running.
#[derive(Default)]
struct Gate {
    state: Mutex<(usize, usize)>,
    cv: Condvar,
}

impl Gate {
    fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        let me = state.0;
        self.cv.notify_all();
        let (_state, wait) = self.cv.wait_timeout_while(state, T, |s| s.1 < me).unwrap();
        assert!(!wait.timed_out(), "arrival {me} was never let go");
    }

    fn wait_reached(&self, n: usize) {
        let state = self.state.lock().unwrap();
        let (_state, wait) = self.cv.wait_timeout_while(state, T, |s| s.0 < n).unwrap();
        assert!(
            !wait.timed_out(),
            "fewer than {n} arrivals reached the gate"
        );
    }

    fn release(&self) {
        self.state.lock().unwrap().1 += 1;
        self.cv.notify_all();
    }
}

/// `shell` blocks at the gate for as long as the test likes (minutes on the manual clock).
struct SlowShell {
    gate: Arc<Gate>,
    ran: AtomicUsize,
}

impl ToolExecutor for SlowShell {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("shell", "run a command", json!({"type": "object"}))
                .with_effect(Effect::Consequential, false),
        ]
    }

    fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        self.gate.pass();
        self.ran.fetch_add(1, Ordering::SeqCst);
        ToolOutcome::ok("up 3 days")
    }
}

fn is_presence_request(req: &ouro_core::exec::ModelRequest) -> bool {
    req.tools.is_empty()
        && req
            .system
            .iter()
            .any(|b| b.text.contains("partway through"))
}

/// A turn that runs one long `shell` call and then answers; presence requests get `presence`.
fn shell_model(
    presence: impl Fn() -> Result<String, ModelError> + Send + Sync + 'static,
) -> Arc<ScriptedModel> {
    let steps = AtomicUsize::new(0);
    Arc::new(ScriptedModel::new(Box::new(move |req, _| {
        if is_presence_request(req) {
            return presence().map(|text| {
                vec![
                    ModelEvent::TextDelta(text),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]
            });
        }
        Ok(if steps.fetch_add(1, Ordering::SeqCst) == 0 {
            vec![
                ModelEvent::Block(ouro_core::ContentBlock::tool_use(
                    "t1",
                    "shell",
                    json!({"command": "ssh mini uptime"}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![
                ModelEvent::TextDelta("The mini is fine: up 3 days.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        })
    })))
}

struct ShellRig {
    rig: Rig,
    clock: Arc<ManualClock>,
    gate: Arc<Gate>,
    tools: Arc<SlowShell>,
    model: Arc<ScriptedModel>,
    client: SenseClient,
    rec: Arc<Recorder>,
}

fn shell_rig(model: Arc<ScriptedModel>) -> ShellRig {
    let clock = Arc::new(ManualClock::new(START_MS));
    let gate = Arc::new(Gate::default());
    let tools = Arc::new(SlowShell {
        gate: gate.clone(),
        ran: AtomicUsize::new(0),
    });
    let mut runner = CoreTurnRunner::new(
        "testagent",
        "outward",
        "m",
        model.clone(),
        tools.clone(),
        Arc::new(MemoryApprovalStore::default()),
        Arc::new(MemorySink::default()),
    );
    runner.clock = clock.clone();
    let rig = rig_clocked(Arc::new(runner), clock.clone(), |c| {
        c.presence.tick = None;
    });
    let caps = Capabilities {
        typing: true,
        ..Capabilities::default()
    };
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    ShellRig {
        rig,
        clock,
        gate,
        tools,
        model,
        client,
        rec,
    }
}

fn dm(key: &str, text: &str) -> InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

fn steering(mut p: InboundParams) -> InboundParams {
    p.transport_meta = json!({"mode": STEER_MODE});
    p
}

fn host_events(rig: &Rig, name: &str) -> Vec<TelemetryEvent> {
    rig.sink
        .events()
        .into_iter()
        .filter(|e| e.component == "sense_host" && e.name == name)
        .collect()
}

fn attr(events: &[TelemetryEvent], key: &str) -> Vec<Value> {
    events.iter().map(|e| e.attrs[key].clone()).collect()
}

fn outbound_keys(rec: &Recorder) -> Vec<String> {
    rec.outbound
        .lock()
        .unwrap()
        .iter()
        .map(|o| o.idempotency_key.clone())
        .collect()
}

#[test]
fn a_person_hears_back_within_the_window_while_a_tool_blocks_for_minutes() {
    let r = shell_rig(shell_model(|| {
        Ok("Heard you. I'm checking on the Mac mini now and will tell you how it looks.".into())
    }));
    r.client
        .send_inbound(&dm("k1", "how are the macs doing?"))
        .unwrap();
    r.gate.wait_reached(1);

    // Nineteen seconds of silence is still inside the window.
    r.clock.advance(19 * SECOND);
    assert_eq!(r.rig.host.poll_presence(), 0);
    assert!(r.rec.texts().is_empty());

    r.clock.advance(2 * SECOND);
    assert_eq!(r.rig.host.poll_presence(), 1);
    let presence_reply =
        "Heard you. I'm checking on the Mac mini now and will tell you how it looks.";
    assert_eq!(r.rec.texts(), vec![presence_reply]);
    assert_eq!(outbound_keys(&r.rec), vec!["presence:chat:chat-dm:k1:1:1"]);

    // The model wrote it from the person's words and the live step log, with no tools.
    let asked = r
        .model
        .requests()
        .into_iter()
        .find(is_presence_request)
        .unwrap();
    let prompt = asked.messages[0].text();
    assert!(prompt.contains("- how are the macs doing?"), "{prompt}");
    assert!(
        prompt.contains("- shell (ssh mini uptime): running for 21s"),
        "{prompt}"
    );

    // Minutes more of the same tool call: nothing new to answer, so nothing more is said.
    r.clock.advance(4 * MINUTE);
    assert_eq!(r.rig.host.poll_presence(), 0);
    assert_eq!(r.rec.texts().len(), 1);

    r.gate.release();
    assert!(r.rig.host.wait_idle(T));
    // The answer follows once, and nothing after it.
    assert_eq!(
        r.rec.texts(),
        vec![presence_reply, "The mini is fine: up 3 days."]
    );
    assert_eq!(r.rig.host.poll_presence(), 0);
    assert_eq!(
        r.rec.texts().len(),
        2,
        "no presence reply after the turn finished"
    );
    // The turn was told what was already said, so its answer need not repeat it.
    let last_turn_request = r
        .model
        .requests()
        .into_iter()
        .rfind(|q| !is_presence_request(q))
        .unwrap();
    let told = last_turn_request
        .messages
        .last()
        .map(Message::text)
        .unwrap();
    assert!(
        told.contains(&presence::note_for_turn(presence_reply)),
        "{told}"
    );

    // Counts only: one reply, written by the model, and the person's first reply took 21s.
    let sent = host_events(&r.rig, "presence_reply_sent");
    assert_eq!(attr(&sent, "fallback"), vec![json!(false)]);
    assert_eq!(attr(&sent, "reason"), vec![json!("window")]);
    let first = host_events(&r.rig, "first_reply");
    assert_eq!(attr(&first, "ms"), vec![json!(21 * SECOND)]);
    assert_eq!(attr(&first, "via"), vec![json!("presence")]);
    assert_eq!(
        r.tools.ran.load(Ordering::SeqCst),
        1,
        "the tool was never cancelled"
    );
    r.client.shutdown();
}

#[test]
fn a_follow_up_during_a_long_tool_call_is_answered_at_once_without_cancelling_it() {
    let r = shell_rig(shell_model(|| {
        Ok("Still on the Mac mini check; I'll add disk space to it.".into())
    }));
    r.client
        .send_inbound(&dm("k1", "how are the macs doing?"))
        .unwrap();
    r.gate.wait_reached(1);
    // Inside the window, but the tool call has run past the long-tool threshold.
    r.clock.advance(12 * SECOND);
    r.client
        .send_inbound(&steering(dm("k2", "also check disk space")))
        .unwrap();
    // No poll from the test: the follow-up itself brings the reply. The event comes once the
    // reply is out and the turn has its note.
    wait_for("the presence reply", || {
        !host_events(&r.rig, "presence_reply_sent").is_empty()
    });
    assert_eq!(
        r.rec.texts(),
        vec!["Still on the Mac mini check; I'll add disk space to it."]
    );
    let sent = host_events(&r.rig, "presence_reply_sent");
    assert_eq!(attr(&sent, "reason"), vec![json!("long_tool")]);
    let asked = r
        .model
        .requests()
        .into_iter()
        .find(is_presence_request)
        .unwrap();
    assert!(asked.messages[0].text().contains("- also check disk space"));

    r.gate.release();
    assert!(r.rig.host.wait_idle(T));
    assert_eq!(r.rec.texts().len(), 2);
    assert_eq!(r.tools.ran.load(Ordering::SeqCst), 1);
    r.client.shutdown();
}

#[test]
fn the_fallback_line_goes_out_when_the_model_cannot_write_one() {
    let r = shell_rig(shell_model(|| {
        Err(ModelError::Unavailable("provider down".into()))
    }));
    r.client
        .send_inbound(&dm("k1", "how are the macs doing?"))
        .unwrap();
    r.gate.wait_reached(1);
    r.clock.advance(25 * SECOND);
    assert_eq!(r.rig.host.poll_presence(), 1);
    assert_eq!(
        r.rec.texts(),
        vec![
            "Got your message. I'm still working on it (shell has been running for 25s), and \
             I'll reply properly as soon as it's done."
        ]
    );
    let sent = host_events(&r.rig, "presence_reply_sent");
    assert_eq!(attr(&sent, "fallback"), vec![json!(true)]);
    r.gate.release();
    assert!(r.rig.host.wait_idle(T));
    r.client.shutdown();
}

/// The gate a turn waits at, and its host.
type GateAndHost = (Arc<Gate>, Host);

type PresenceFn = dyn Fn(&PresenceBrief) -> Option<String> + Send + Sync;

/// A turn that blocks at the gate, optionally doing something first, with a scripted presence
/// writer.
struct Blocking {
    gate: Arc<Gate>,
    before: Box<dyn Fn(&TurnRequest) + Send + Sync>,
    presence: Box<PresenceFn>,
}

impl TurnRunner for Blocking {
    fn run(&self, req: &TurnRequest, _on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        (self.before)(req);
        self.gate.pass();
        TurnReply::Text("done".into())
    }

    fn resume(&self, _s: &str, _d: &ApprovalDecision, _c: &CancelToken) -> TurnReply {
        TurnReply::Silent
    }

    fn presence_reply(&self, brief: &PresenceBrief, _cancel: &CancelToken) -> Option<String> {
        (self.presence)(brief)
    }
}

struct BlockRig {
    rig: Rig,
    clock: Arc<ManualClock>,
    gate: Arc<Gate>,
    client: SenseClient,
    rec: Arc<Recorder>,
}

fn block_rig(
    before: impl Fn(&TurnRequest) + Send + Sync + 'static,
    presence: impl Fn(&PresenceBrief) -> Option<String> + Send + Sync + 'static,
    host_slot: Option<Arc<Mutex<Option<Host>>>>,
    tweak: impl FnOnce(&mut ouro_sense_host::config::HostConfig),
) -> BlockRig {
    let clock = Arc::new(ManualClock::new(START_MS));
    let gate = Arc::new(Gate::default());
    let runner = Arc::new(Blocking {
        gate: gate.clone(),
        before: Box::new(before),
        presence: Box::new(presence),
    });
    let rig = rig_clocked(runner, clock.clone(), |c| {
        c.presence.tick = None;
        tweak(c);
    });
    if let Some(slot) = host_slot {
        *slot.lock().unwrap() = Some(rig.host.clone());
    }
    let caps = Capabilities {
        typing: true,
        ..Capabilities::default()
    };
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    BlockRig {
        rig,
        clock,
        gate,
        client,
        rec,
    }
}

fn quiet() -> impl Fn(&TurnRequest) + Send + Sync + 'static {
    |_| {}
}

impl BlockRig {
    /// Sends `p`, waits until its turn is running, lets `wait_ms` pass and polls.
    fn wait_and_poll(&self, p: &InboundParams, wait_ms: u64) -> usize {
        self.client.send_inbound(p).unwrap();
        self.gate.wait_reached(1);
        self.clock.advance(wait_ms);
        self.rig.host.poll_presence()
    }

    fn finish(self) {
        self.gate.release();
        assert!(self.rig.host.wait_idle(T));
        self.client.shutdown();
    }
}

#[test]
fn the_fallback_line_goes_out_when_the_model_is_too_slow() {
    let r = block_rig(
        quiet(),
        |_| {
            std::thread::sleep(Duration::from_millis(400));
            Some("too late".into())
        },
        None,
        |c| c.presence.compose_timeout = Duration::from_millis(20),
    );
    assert_eq!(r.wait_and_poll(&dm("k1", "you there?"), 30 * SECOND), 1);
    assert_eq!(
        r.rec.texts(),
        vec![
            "Got your message. I'm still working on it and will reply properly as soon as I'm done."
        ]
    );
    r.finish();
}

#[test]
fn nothing_is_sent_while_outbound_is_paused() {
    let r = block_rig(quiet(), |_| Some("on it".into()), None, |_| {});
    r.rig.host.notices().set_paused(true, START_MS).unwrap();
    assert_eq!(r.wait_and_poll(&dm("k1", "you there?"), 30 * SECOND), 0);
    assert_eq!(
        attr(&host_events(&r.rig, "presence_held"), "why"),
        vec![json!("paused")]
    );
    // Held back for a window, then let through once the pause lifts.
    r.rig.host.notices().set_paused(false, START_MS).unwrap();
    assert_eq!(r.rig.host.poll_presence(), 0);
    r.clock.advance(20 * SECOND);
    assert_eq!(r.rig.host.poll_presence(), 1);
    assert_eq!(r.rec.texts(), vec!["on it"]);
    r.gate.release();
    assert!(r.rig.host.wait_idle(T));
    assert_eq!(r.rec.texts(), vec!["on it", "done"]);
    r.client.shutdown();
}

#[test]
fn strangers_and_quiet_transports_get_no_presence_reply() {
    let r = block_rig(quiet(), |_| Some("on it".into()), None, |_| {});
    let stranger = inbound("chat-dm", "c9", "zed-ext", "k1", "hello?");
    assert_eq!(r.wait_and_poll(&stranger, MINUTE), 0);
    assert!(r.rec.texts().is_empty());
    r.finish();

    let r = block_rig(
        quiet(),
        |_| Some("on it".into()),
        None,
        |c| c.presence.quiet_transports.push("chat-dm".into()),
    );
    assert_eq!(r.wait_and_poll(&dm("k1", "hello?"), MINUTE), 0);
    r.finish();
}

#[test]
fn in_a_group_only_a_message_that_addresses_the_agent_gets_a_reply() {
    let group = |key: &str, addressed: bool| {
        let mut p = inbound("chat-dm", "g1", "alice-ext", key, "anyone around?");
        p.transport_meta = json!({"is_group": true, "bot_mentioned": addressed});
        p
    };
    let r = block_rig(quiet(), |_| Some("on it".into()), None, |_| {});
    assert_eq!(r.wait_and_poll(&group("k1", false), MINUTE), 0);
    r.finish();

    let r = block_rig(quiet(), |_| Some("on it".into()), None, |_| {});
    assert_eq!(r.wait_and_poll(&group("k1", true), MINUTE), 1);
    assert_eq!(r.rec.outbound.lock().unwrap()[0].conversation_id, "g1");
    r.finish();
}

#[test]
fn a_message_the_turn_already_answered_mid_turn_gets_no_presence_reply() {
    let slot: Arc<Mutex<Option<Host>>> = Arc::default();
    let s = slot.clone();
    let r = block_rig(
        move |_| {
            // The agent's own send_message reaches the person before the long work.
            let host = s.lock().unwrap().clone().unwrap();
            host.send_proactive("chat", "c1", "On it, give me a few minutes.", "send:1")
                .unwrap();
        },
        |_| Some("should not be sent".into()),
        Some(slot.clone()),
        |_| {},
    );
    assert_eq!(r.wait_and_poll(&dm("k1", "can you check?"), 5 * MINUTE), 0);
    assert_eq!(r.rec.texts(), vec!["On it, give me a few minutes."]);
    assert_eq!(
        attr(&host_events(&r.rig, "first_reply"), "via"),
        vec![json!("send")]
    );
    r.finish();
}

#[test]
fn a_reply_written_after_the_turn_finished_is_never_sent() {
    let gate_slot: Arc<Mutex<Option<GateAndHost>>> = Arc::default();
    let g = gate_slot.clone();
    let r = block_rig(
        quiet(),
        move |_| {
            // The turn finishes while the reply is being written.
            let (gate, host) = g.lock().unwrap().clone().unwrap();
            gate.release();
            assert!(host.wait_idle(T));
            Some("still working on it".into())
        },
        None,
        |c| c.presence.compose_timeout = Duration::from_secs(5),
    );
    *gate_slot.lock().unwrap() = Some((r.gate.clone(), r.rig.host.clone()));
    assert_eq!(r.wait_and_poll(&dm("k1", "status?"), 30 * SECOND), 0);
    assert_eq!(r.rec.texts(), vec!["done"]);
    assert_eq!(host_events(&r.rig, "presence_dropped").len(), 1);
    assert!(r.rig.host.wait_idle(T));
    r.client.shutdown();
}

#[test]
fn a_new_follow_up_after_a_presence_reply_gets_its_own_up_to_the_per_turn_limit() {
    let n = Arc::new(AtomicUsize::new(0));
    let m = n.clone();
    let r = block_rig(
        quiet(),
        move |b| {
            let i = m.fetch_add(1, Ordering::SeqCst) + 1;
            assert_eq!(b.already_said.len(), i - 1);
            Some(format!("update {i}"))
        },
        None,
        |c| c.presence.max_per_turn = 2,
    );
    assert_eq!(r.wait_and_poll(&dm("k1", "status?"), 20 * SECOND), 1);
    for (key, text) in [("k2", "and now?"), ("k3", "hello??")] {
        r.client.send_inbound(&steering(dm(key, text))).unwrap();
        wait_for("the follow-up to be taken in", || {
            r.rig.host.active_turns_snapshot()[0].queued_count == 0
        });
        r.clock.advance(20 * SECOND);
        r.rig.host.poll_presence();
        // The follow-up's own poll may be the one that sends; wait for whichever did.
        wait_for("the update", || r.rec.texts().len() == 2);
    }
    assert_eq!(r.rec.texts(), vec!["update 1", "update 2"]);
    // This runner never reads guidance, so each follow-up runs next as its own turn.
    for _ in 0..3 {
        r.gate.release();
    }
    assert!(r.rig.host.wait_idle(T));
    r.client.shutdown();
}

#[test]
fn the_typing_indicator_stays_on_while_the_turn_runs() {
    let slot: Arc<Mutex<Option<Host>>> = Arc::default();
    let s = slot.clone();
    let r = block_rig(
        move |_| {
            let host = s.lock().unwrap().clone().unwrap();
            host.send_proactive("chat", "c1", "starting", "send:1")
                .unwrap();
        },
        |_| None,
        Some(slot.clone()),
        |c| c.presence.enabled = false,
    );
    r.client.send_inbound(&dm("k1", "go")).unwrap();
    r.gate.wait_reached(1);
    let typing = || r.rec.typing.lock().unwrap().clone();
    // Started with the turn, and again after the send that cleared it.
    wait_for("typing after the send", || typing().len() == 2);
    assert_eq!(typing(), vec![TypingState::Start, TypingState::Start]);
    r.clock.advance(30 * SECOND);
    r.rig.host.poll_presence();
    assert_eq!(typing().len(), 2, "not yet due for a refresh");
    r.clock.advance(31 * SECOND);
    r.rig.host.poll_presence();
    wait_for("the refresh", || typing().len() == 3);
    r.gate.release();
    assert!(r.rig.host.wait_idle(T));
    wait_for("the stop", || typing().len() == 4);
    assert_eq!(typing().last(), Some(&TypingState::Stop));
    r.client.shutdown();
}

#[test]
fn the_step_log_reaches_only_people_trusted_with_it() {
    let brief = |trust: Trust| PresenceBrief {
        agent: "testagent".into(),
        session_id: "s".into(),
        person: None,
        unanswered: vec!["hi".into()],
        steps: if trust >= Trust::Friend {
            vec![ouro_core::exec::StepNote {
                id: 1,
                tool: "shell".into(),
                gist: "ls".into(),
                started_ms: 0,
                ended_ms: None,
            }]
        } else {
            Vec::new()
        },
        turn_started_ms: 0,
        now_ms: 90 * SECOND,
        already_said: Vec::new(),
        reason: presence::PresenceReason::Window,
    };
    assert_eq!(
        presence::fallback(&brief(Trust::Acquaintance)),
        "Got your message. I'm still working on it and will reply properly as soon as I'm done."
    );
    assert_eq!(
        presence::fallback(&brief(Trust::Family)),
        "Got your message. I'm still working on it (shell has been running for 1m 30s), and \
         I'll reply properly as soon as it's done."
    );
    let (_, user) = presence::prompt(&brief(Trust::Acquaintance), &[]);
    assert!(user.contains("- still working on their request"));
    assert!(!user.contains("shell"));
}

#[test]
fn durations_and_cleaned_replies_read_naturally() {
    assert_eq!(presence::duration(45 * SECOND), "45s");
    assert_eq!(presence::duration(3 * MINUTE), "3m");
    assert_eq!(presence::duration(190 * SECOND), "3m 10s");
    assert_eq!(presence::duration(65 * MINUTE), "1h 5m");
    assert_eq!(
        presence::clean("  \"On it.\n  Back soon.\"  ").as_deref(),
        Some("On it. Back soon.")
    );
    assert_eq!(presence::clean(" \n "), None);
    let long = "word ".repeat(200);
    assert_eq!(
        presence::clean(&long).unwrap().chars().count(),
        presence::MAX_REPLY_CHARS
    );
}

#[test]
fn the_hosts_own_thread_replies_without_anyone_polling() {
    let gate = Arc::new(Gate::default());
    let runner = Arc::new(Blocking {
        gate: gate.clone(),
        before: Box::new(|_| {}),
        presence: Box::new(|_| Some("on it".into())),
    });
    let rig = rig_with(runner, |c| {
        c.presence.window_ms = 50;
        c.presence.tick = Some(Duration::from_millis(10));
    });
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", Capabilities::default());
    assert!(client.wait_connected(T));
    client.send_inbound(&dm("k1", "you there?")).unwrap();
    gate.wait_reached(1);
    wait_for("the presence reply", || rec.texts() == vec!["on it"]);
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), vec!["on it", "done"]);
    rig.host.shutdown();
    client.shutdown();
}
