//! While a chat's turn is busy or stuck, a side turn answers a person who has heard nothing for
//! 30 seconds. It stays away when they have heard something, when the turn chose to say nothing,
//! while the model is out, while they are still writing, and from group talk that isn't for the
//! agent. There is one per chat, and the busy turn is told what it said.

use crate::common::*;
use ouro_arc::InboundEvent;
use ouro_core::exec::{Alive, CancelToken, ManualClock, ToolCall, Trust, UnderWay};
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::host::Said;
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_host::runner::{
    Hold, REFUSAL_REPLY, Running, RunningJob, TurnReply, TurnRequest, Wait,
};
use ouro_sense_sdk::{AttachmentRef, Capabilities, InboundParams, RpcError, SenseClient, code};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SEC: u64 = 1_000;
const SIDE: &str = "chat-dm:c1#side";

/// A chat whose own turns do what the test says, and whose side turns say "side: " and their
/// number, each once the test lets it.
struct Chat {
    rig: Rig,
    runner: Arc<FnRunner>,
    clock: Arc<ManualClock>,
    client: SenseClient,
    rec: Arc<Recorder>,
    /// What each side turn was asked, in order.
    side: Arc<Mutex<Vec<String>>>,
    /// The key of each.
    side_keys: Arc<Mutex<Vec<String>>>,
    /// Where a side turn waits, when the test holds them.
    beside: Arc<Gate>,
}

/// Only a sense whose people type is answered from the side.
fn typing() -> Capabilities {
    Capabilities {
        typing: true,
        ..text_caps()
    }
}

impl Chat {
    fn new(
        caps: Capabilities,
        held: bool,
        busy: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Self {
        Self::with(|c| c.settle_ms = 0, caps, held, busy)
    }

    fn with(
        tweak: impl FnOnce(&mut HostConfig),
        caps: Capabilities,
        held: bool,
        busy: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Self {
        let (side, beside) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Gate::default()));
        let (asked, wait) = (side.clone(), beside.clone());
        let side_keys = Arc::new(Mutex::new(Vec::new()));
        let keys = side_keys.clone();
        let runner = FnRunner::new(move |req, on_delta| {
            if req.session_id != SIDE {
                return busy(req, on_delta);
            }
            let nth = {
                let mut asked = asked.lock().unwrap();
                let key = req.inbound_key.clone().unwrap();
                keys.lock().unwrap().push(key);
                asked.push(req.text.clone());
                asked.len()
            };
            if held {
                wait.pass();
            }
            TurnReply::Text(format!("side: {nth}"))
        });
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner.clone(), tweak);
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
        assert!(client.wait_connected(T));
        Self {
            rig,
            runner,
            clock,
            client,
            rec,
            side,
            side_keys,
            beside,
        }
    }

    /// The words the host said arrived in the chat.
    fn arrived(&self) -> Vec<String> {
        let told = self.runner.arrived.lock().unwrap();
        told.iter().map(|(_, said)| said.text.clone()).collect()
    }

    /// A chat whose own turns wait at `gate`, then say nothing.
    fn stuck(gate: &Arc<Gate>) -> Self {
        let gate = gate.clone();
        Self::new(typing(), false, move |_, _| {
            gate.pass();
            TurnReply::Silent
        })
    }

    fn send(&self, from: &str, key: &str, text: &str, meta: Value) {
        let mut p: InboundParams = inbound("chat-dm", "c1", from, key, text);
        p.transport_meta = meta;
        self.client.send_inbound(&p).unwrap();
    }

    fn nora(&self, key: &str, text: &str) {
        self.send("alice-ext", key, text, Value::Null);
    }

    /// Nora's first message, whose turn is at the gate, with `jobs` that start only once the host
    /// has looked whether any ran when it came.
    fn opens(&self, gate: &Gate, text: &str, jobs: Vec<RunningJob>) {
        self.nora("k1", text);
        gate.wait_reached(1);
        let listed = || self.runner.listed.load(std::sync::atomic::Ordering::SeqCst);
        wait_for("the look at its jobs", || listed() > 0);
        *self.runner.jobs.lock().unwrap() = jobs;
    }

    /// What the model says from now on when asked whether what runs should wait.
    fn judge(&self, judge: impl Fn(&Running) -> Wait + Send + Sync + 'static) {
        *self.runner.judge.lock().unwrap() = Arc::new(judge);
    }

    /// Waits until the model was asked that `n` times, and answers the last.
    fn judged(&self, n: usize) -> Running {
        let judged = || self.runner.judged.lock().unwrap().clone();
        wait_for("the question", || judged().len() >= n);
        assert_eq!(judged().len(), n, "{:?}", judged());
        judged().pop().unwrap()
    }

    /// `words` reach the chat, so nothing written before them waits for an answer.
    fn heard(&self, words: &str) {
        self.pass(1);
        let host = &self.rig.host;
        host.send_proactive("chat", "c1", words, words).unwrap();
        self.pass(46);
        assert!(self.asked().is_empty());
    }

    fn held(&self) -> Vec<Hold> {
        self.runner.held.lock().unwrap().clone()
    }

    fn pass(&self, secs: u64) {
        self.clock.advance(secs * SEC);
    }

    /// What the side turns were asked by now, once the host has had time to look at the clock.
    fn asked(&self) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(1_500));
        self.side.lock().unwrap().clone()
    }

    /// Waits for the `nth` side turn to have been asked something, which is returned.
    fn side(&self, nth: usize) -> String {
        wait_for("a side turn", || self.side.lock().unwrap().len() >= nth);
        let asked = self.side.lock().unwrap();
        assert_eq!(asked.len(), nth, "{asked:?}");
        asked[nth - 1].clone()
    }

    /// Lets every turn go: what a busy one never read runs as a turn of its own.
    fn end(self, gate: &Gate) {
        (0..9).for_each(|_| gate.release());
        assert!(self.rig.host.wait_idle(T));
        assert_eq!(self.rig.host.idle_counts(), (0, 0), "a slot was kept");
        self.client.shutdown();
    }
}

#[test]
fn a_side_strand_answers_after_30_seconds_of_silence() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.clock.advance(29_999);
    assert!(chat.asked().is_empty());
    chat.clock.advance(1);
    assert!(chat.side(1).contains("what time's the van?"));
    // The first turn is still held.
    wait_for("the side's words", || chat.rec.texts() == ["side: 1"]);
    wait_for("the side turn's end", || ended(&chat.rig) == ["said"]);
    let said = Said {
        message_id: Some("ext-1".into()),
        text: "side: 1".into(),
        at_ms: Some(1),
    };
    let told = chat.runner.arrived.lock().unwrap().clone();
    assert_eq!(told, [("c1".to_string(), said)]);
    chat.end(&gate);
}

/// The host's own words answer nothing the agent was asked.
#[test]
fn only_the_agents_words_are_told_as_arrived() {
    let chat = Chat::new(typing(), false, |req, _| match req.text.contains("van") {
        true => TurnReply::Text("At two.".into()),
        false => TurnReply::Refused {
            reason: "safety".into(),
            already_sent: false,
        },
    });
    for (key, text) in [("k1", "hello"), ("k2", "what time's the van?")] {
        chat.nora(key, text);
        assert!(chat.rig.host.wait_idle(T));
    }
    assert_eq!(chat.rec.texts(), [REFUSAL_REPLY, "At two."]);
    assert_eq!(chat.arrived(), ["At two."]);
    chat.end(&Gate::default());
}

#[test]
fn a_word_from_the_busy_turn_stops_the_clock() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "can you make the album?");
    gate.wait_reached(1);
    chat.pass(20);
    let said = "On it, about ten minutes.";
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", said, "w1").unwrap();
    chat.pass(60);
    assert!(chat.asked().is_empty());
    // What she sends after it starts the clock again.
    chat.nora("k2", "what time's the van?");
    chat.pass(30);
    let asked = chat.side(1);
    assert!(asked.contains("what time's the van?"), "{asked}");
    wait_for("the side's words", || chat.rec.texts() == [said, "side: 1"]);
    chat.end(&gate);
}

#[test]
fn a_rest_stops_the_clock() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "never mind, found it");
    gate.wait_reached(1);
    chat.pass(15);
    // Bob's waits its turn, since the running one answers Nora.
    chat.send("bob-ext", "k2", "is the van here?", Value::Null);
    chat.pass(10);
    gate.release();
    gate.wait_reached(2);
    chat.pass(19);
    assert!(chat.asked().is_empty());
    chat.pass(1);
    let asked = chat.side(1);
    assert!(asked.contains("is the van here?"), "{asked}");
    assert!(!asked.contains("never mind"), "{asked}");
    chat.end(&gate);
}

#[test]
fn a_rest_that_says_listening_keeps_the_side_strand_away() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "Bob, did you book it?");
    gate.wait_reached(1);
    chat.pass(10);
    chat.send("bob-ext", "k2", "yes, for four", Value::Null);
    chat.pass(10);
    let rested = json!({"reason": "Listening: they're sorting it out between them."});
    let (store, now) = (&chat.rig.store, 1_800_000_020_000);
    store.record_rest("chat:chat-dm:k1", &rested, now).unwrap();
    gate.release();
    gate.wait_reached(2);
    chat.pass(90);
    assert!(chat.asked().is_empty());
    chat.send("bob-ext", "k3", "testagent, can you add it?", Value::Null);
    chat.pass(30);
    let asked = chat.side(1);
    assert!(asked.contains("can you add it?"), "{asked}");
    assert!(!wrote(&asked).contains("for four"), "{asked}");
    chat.end(&gate);
}

#[test]
fn there_is_one_side_strand_per_chat() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "is it raining there?");
    gate.wait_reached(1);
    for (key, text) in [("k2", "we land at nine"), ("k3", "should we bring coats?")] {
        chat.pass(5);
        chat.nora(key, text);
    }
    chat.pass(30);
    let asked = chat.side(1);
    for text in ["is it raining", "we land at nine", "bring coats?"] {
        assert!(asked.contains(text), "{asked}");
    }
    // Another text, and a long wait, while that one still runs.
    chat.nora("k4", "or umbrellas?");
    chat.pass(300);
    assert_eq!(chat.asked().len(), 1);
    chat.beside.release();
    // The one it never saw gets its own, 30 seconds after those words.
    wait_for("the side's words", || chat.rec.texts() == ["side: 1"]);
    assert_eq!(chat.asked().len(), 1);
    chat.pass(31);
    let asked = chat.side(2);
    assert!(asked.contains("or umbrellas?"), "{asked}");
    assert!(!wrote(&asked).contains("raining"), "{asked}");
    chat.beside.release();
    chat.end(&gate);
}

#[test]
fn no_side_strand_while_the_model_is_out() {
    let (gate, out) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (busy, wait) = (gate.clone(), out.clone());
    let chat = Chat::new(typing(), false, move |req, _| {
        let waits = req.cancel.waiting();
        wait.pass();
        drop(waits);
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    out.wait_reached(1);
    chat.pass(120);
    assert!(chat.asked().is_empty());
    // It is back, and the busy turn gets ten seconds to say something itself.
    out.release();
    gate.wait_reached(1);
    chat.pass(9);
    assert!(chat.asked().is_empty());
    chat.pass(1);
    chat.side(1);
    chat.end(&gate);
}

#[test]
fn the_busy_turn_is_told_what_the_side_strand_said() {
    let gate = Arc::new(Gate::default());
    let read = Arc::new(Mutex::new(Vec::new()));
    let (busy, reads) = (gate.clone(), read.clone());
    let chat = Chat::new(typing(), false, move |req, _| {
        busy.pass();
        *reads.lock().unwrap() = req.cancel.take_steering();
        TurnReply::Silent
    });
    chat.nora("k1", "can you make the album?");
    gate.wait_reached(1);
    chat.nora("k2", "what time's the van?");
    chat.pass(30);
    wait_for("the side's words", || chat.rec.texts() == ["side: 1"]);
    let rig = &chat.rig;
    wait_for("what it said to be passed on", || told(rig) >= 2);
    chat.end(&gate);
    let read = read.lock().unwrap().join("\n");
    let at = |what: &str| read.find(what).unwrap_or_else(|| panic!("{what}: {read}"));
    assert!(at("what time's the van?") < at("side: 1"));
}

/// The messages in what a side turn was asked.
fn wrote(asked: &str) -> &str {
    asked
        .split_once("They wrote:")
        .expect("it says who wrote")
        .1
}

/// How many pieces of guidance the busy turn was given.
fn told(rig: &Rig) -> usize {
    let events = rig.sink.events();
    events.iter().filter(|e| e.name == "turn_steered").count()
}

#[test]
fn in_a_group_only_a_message_for_me_starts_the_clock() {
    let said = json!({"message_id": "m1", "text": "Two o'clock.", "from_me": true});
    let cases = [
        ("testagent, what time's the van?", json!({"is_group": true})),
        (
            "what time's the van?",
            json!({"is_group": true, "bot_mentioned": true}),
        ),
        (
            "is that today?",
            json!({"is_group": true, "reply_to": said}),
        ),
    ];
    for (text, meta) in cases {
        let gate = Arc::new(Gate::default());
        let chat = Chat::stuck(&gate);
        let group = json!({"is_group": true});
        chat.send("alice-ext", "k1", "who's bringing cake?", group);
        gate.wait_reached(1);
        chat.pass(90);
        assert!(chat.asked().is_empty());
        chat.send("alice-ext", "k2", text, meta);
        chat.pass(30);
        let asked = chat.side(1);
        assert!(asked.contains(text), "{asked}");
        assert!(!wrote(&asked).contains("cake"), "{asked}");
        chat.end(&gate);
    }
}

#[test]
fn six_texts_in_forty_seconds_are_answered_together_once_she_is_done() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    let texts = [
        "so the van",
        "is at two",
        "and gran",
        "needs a lift",
        "from hers",
        "ok?",
    ];
    for (nth, text) in texts.iter().enumerate() {
        if nth > 0 {
            chat.pass(8);
        }
        chat.nora(&format!("k{nth}"), text);
        gate.wait_reached(1);
    }
    chat.pass(29);
    assert!(chat.asked().is_empty(), "it cut in before she was done");
    chat.pass(1);
    let asked = chat.side(1);
    assert!(texts.iter().all(|text| asked.contains(text)), "{asked}");
    chat.end(&gate);
}

#[test]
fn someone_who_never_stops_writing_is_answered_after_two_minutes() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k0", "part 0");
    gate.wait_reached(1);
    for nth in 1..6 {
        chat.pass(20);
        chat.nora(&format!("k{nth}"), &format!("part {nth}"));
    }
    chat.pass(19);
    assert!(chat.asked().is_empty());
    chat.pass(1);
    assert!(chat.side(1).contains("part 5"));
    chat.end(&gate);
}

#[test]
fn a_turn_writing_its_last_words_gets_ten_seconds_more() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), false, move |_, on_delta| {
        on_delta("The van's at");
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(39);
    assert!(chat.asked().is_empty());
    chat.pass(1);
    chat.side(1);
    chat.end(&gate);
}

#[test]
fn words_already_showing_in_the_chat_stop_the_clock() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let caps = Capabilities {
        streaming_edits: true,
        ..typing()
    };
    let chat = Chat::new(caps, false, move |_, on_delta| {
        on_delta("Let me look at the van times.");
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(90);
    assert!(chat.asked().is_empty());
    chat.nora("k2", "and where from?");
    // It is still writing, as far as anyone can tell.
    chat.pass(40);
    assert!(chat.side(1).contains("and where from?"));
    chat.end(&gate);
}

/// The model stopped sending halfway through a reply, and she has written twice.
#[test]
fn a_reply_that_stopped_halfway_does_not_keep_her_waiting() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), false, move |_, on_delta| {
        on_delta("The van comes at");
        busy.pass();
        TurnReply::Text("The van comes at two.".into())
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(20);
    chat.nora("k2", "hello?");
    chat.pass(40);
    let asked = chat.side(1);
    assert!(asked.contains("what time's the van?") && asked.contains("hello?"));
    wait_for("the side's words", || chat.rec.texts() == ["side: 1"]);
    chat.end(&gate);
}

/// Whoever reads a message first does what it asks, so the same work never starts twice.
#[test]
fn the_side_strand_takes_only_what_the_busy_turn_has_not_read() {
    takes_what_is_unread(Value::Null);
}

/// So too when the message says that its answer goes elsewhere than the busy turn's.
#[test]
fn the_side_strand_takes_a_message_written_in_a_thread() {
    takes_what_is_unread(json!({"message_id": "m2", "reply_to": {"message_id": "a1"}}));
}

fn takes_what_is_unread(second: Value) {
    let threaded = !second.is_null();
    let gate = Arc::new(Gate::default());
    let read = Arc::new(Mutex::new(Vec::new()));
    let (busy, reads) = (gate.clone(), read.clone());
    let chat = Chat::new(typing(), false, move |req, _| {
        busy.pass();
        *reads.lock().unwrap() = req.cancel.take_steering();
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.pass(30);
    let asked = chat.side(1);
    assert!(asked.contains("start nothing"), "{asked}");
    wait_for("the side's words", || chat.rec.texts() == ["side: 1"]);

    chat.pass(1);
    chat.send("alice-ext", "k2", "and turn the porch light on", second);
    chat.pass(30);
    let asked = chat.side(2);
    assert!(!asked.contains("start nothing"), "{asked}");
    assert!(asked.contains("was asked: \"make the album\""), "{asked}");
    let both = ["side: 1", "side: 2"];
    wait_for("the side's words", || chat.rec.texts() == both);
    // The busy turn reads the message only now, and that it was taken.
    gate.release();
    gate.wait_reached(2);
    let read = read.lock().unwrap().join("\n");
    let at = |what: &str| read.find(what).unwrap_or_else(|| panic!("{what}: {read}"));
    assert!(at("[Your side turn is on this one") < at("and turn the porch light on"));
    let elsewhere = "[This message's reply_to is not the one this turn opened with";
    assert_eq!(read.contains(elsewhere), threaded, "{read}");

    chat.end(&gate);
}

/// The busy turn had the message too and answered it first: a second answer would repeat it.
#[test]
fn a_side_answer_the_busy_turn_overtook_is_dropped() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(30);
    chat.side(1);
    chat.pass(2);
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", "At two.", "w1").unwrap();
    chat.beside.release();
    wait_for("the side turn's end", || ended(&chat.rig) == ["overtaken"]);
    assert_eq!(chat.rec.texts(), ["At two."]);
    assert!(chat.arrived().is_empty(), "{:?}", chat.arrived());
    chat.end(&gate);
}

/// The busy turn fails mid-sentence. Closing what it had begun says nothing, so the side answer
/// still goes out.
#[test]
fn a_side_answer_goes_out_when_the_busy_turn_broke_off_mid_stream() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let caps = Capabilities {
        streaming_edits: true,
        ..typing()
    };
    let chat = Chat::new(caps, true, move |req, on_delta| {
        if !req.clean_context {
            busy.pass();
            on_delta("At t");
        }
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "HTTP 400".into(),
        }
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(30);
    chat.side(1);
    chat.pass(2);
    gate.release();
    wait_for("the busy turn's end", || {
        chat.rig.host.active_turns_snapshot().is_empty()
    });
    chat.beside.release();
    wait_for("the side turn's end", || ended(&chat.rig) == ["said"]);
    assert_eq!(chat.rec.texts().last().unwrap(), "side: 1");
    chat.end(&gate);
}

/// What the busy turn wrote before a tool call is its own word too, not a notice of the host's.
#[test]
fn a_side_answer_is_dropped_when_the_busy_turn_spoke_before_a_tool_call() {
    let (gate, spoken) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (busy, speaks) = (gate.clone(), spoken.clone());
    let caps = Capabilities {
        streaming_edits: true,
        ..typing()
    };
    let chat = Chat::new(caps, true, move |_, on_delta| {
        speaks.pass();
        on_delta("At two, let me check.");
        on_delta(ouro_core::turn::STEP_END);
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    spoken.wait_reached(1);
    chat.pass(30);
    chat.side(1);
    chat.pass(2);
    spoken.release();
    gate.wait_reached(1);
    chat.beside.release();
    wait_for("the side turn's end", || ended(&chat.rig) == ["overtaken"]);
    chat.end(&gate);
}

/// A side turn answers messages the busy turn has read too, and none that came after it started.
#[test]
fn a_side_answer_is_told_with_every_message_it_answers_and_none_that_came_since() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    let write = |key: &str, text: &str| {
        chat.send("alice-ext", key, text, json!({ "message_id": key }));
    };
    write("m1", "what time's the van?");
    gate.wait_reached(1);
    write("m2", "and who's driving?");
    chat.pass(60);
    let asked = chat.side(1);
    assert!(asked.contains("who's driving"), "{asked}");
    write("m3", "never mind the driver");
    std::thread::sleep(Duration::from_millis(500));
    chat.beside.release();
    wait_for("the side turn's end", || ended(&chat.rig) == ["said"]);
    let read = chat.runner.arrived_read.lock().unwrap().clone();
    assert_eq!(read, [Some(vec!["m1".to_string(), "m2".to_string()])]);
    chat.beside.release();
    chat.end(&gate);
}

/// A side turn that fails hands back what it took.
#[test]
fn a_side_strand_that_fails_leaves_the_message_to_the_busy_turn() {
    let gate = Arc::new(Gate::default());
    let read = Arc::new(Mutex::new(Vec::new()));
    let (busy, reads) = (gate.clone(), read.clone());
    let runner = FnRunner::new(move |req, _| {
        assert_ne!(req.session_id, SIDE, "it breaks");
        busy.pass();
        *reads.lock().unwrap() = req.cancel.take_steering();
        TurnReply::Silent
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    for (key, text) in [("k1", "make the album"), ("k2", "what time's the van?")] {
        let said = inbound("chat-dm", "c1", "alice-ext", key, text);
        client.send_inbound(&said).unwrap();
        gate.wait_reached(1);
        clock.advance(46 * SEC);
        wait_for("a side turn", || {
            ended(&rig).len() == usize::from(key == "k2") + 1
        });
    }
    assert_eq!(ended(&rig), ["panicked", "panicked"]);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let read = read.lock().unwrap().join("\n");
    assert!(read.contains("what is left of it is yours now"), "{read}");
    assert!(rec.texts().is_empty());
    client.shutdown();
}

/// The busy turn ends while its side turn still runs, whether or not it read the message. When the
/// side turn then fails, a turn starts by itself and answers.
#[test]
fn a_message_whose_side_turn_fails_after_the_busy_one_ended_is_still_answered() {
    for reads in [true, false] {
        let (gate, beside) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (busy, held) = (gate.clone(), beside.clone());
        let runner = FnRunner::new(move |req, _| {
            if req.session_id == SIDE {
                held.pass();
                panic!("it breaks");
            }
            if req.text.contains("make the album") {
                busy.pass();
                if reads {
                    let read = req.cancel.take_steering().join("\n");
                    assert!(read.contains("what time's the van?"), "{read}");
                }
                return TurnReply::Silent;
            }
            // Its own turn leaves the message to a side turn that is on it.
            match req.text.contains("Your side turn is on this one") {
                true => TurnReply::Silent,
                false => TurnReply::Text("At two.".into()),
            }
        });
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
        assert!(client.wait_connected(T));
        let nora = |key: &str, text: &str| {
            let said = inbound("chat-dm", "c1", "alice-ext", key, text);
            client.send_inbound(&said).unwrap();
        };
        nora("k1", "make the album");
        gate.wait_reached(1);
        clock.advance(SEC);
        let host = &rig.host;
        host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
        clock.advance(SEC);
        nora("k2", "what time's the van?");
        clock.advance(46 * SEC);
        beside.wait_reached(1);
        gate.release();
        wait_for("the busy turn's end", || {
            host.active_turns_snapshot().is_empty()
        });
        beside.release();
        wait_for("an answer", || rec.texts() == ["On it.", "At two."]);
        assert!(host.wait_idle(T));
        assert_eq!(rec.texts(), ["On it.", "At two."], "read: {reads}");
        client.shutdown();
    }
}

/// The side turn leaves a booking to the busy turn and tells her it comes next, but the busy turn
/// is over. A turn starts by itself with her message and what she was told.
#[test]
fn what_a_side_turn_only_promised_gets_a_turn_by_itself() {
    const PROMISE: &str = "I'll book that next.";
    let (gate, beside) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (busy, held) = (gate.clone(), beside.clone());
    let booked = Arc::new(Mutex::new(Vec::new()));
    let books = booked.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.session_id == SIDE {
            held.pass();
            return TurnReply::Text(PROMISE.into());
        }
        if req.text.contains("make the album") {
            busy.pass();
            let read = req.cancel.take_steering().join("\n");
            assert!(read.contains("book a table for two"), "{read}");
            return TurnReply::Silent;
        }
        books.lock().unwrap().push(req.text.clone());
        TurnReply::Text("Booked, at eight.".into())
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let nora = |key: &str, text: &str| {
        let said = inbound("chat-dm", "c1", "alice-ext", key, text);
        client.send_inbound(&said).unwrap();
    };
    nora("k1", "make the album");
    gate.wait_reached(1);
    clock.advance(SEC);
    let host = &rig.host;
    host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
    clock.advance(SEC);
    nora("k2", "book a table for two");
    clock.advance(46 * SEC);
    beside.wait_reached(1);
    gate.release();
    wait_for("the busy turn's end", || {
        host.active_turns_snapshot().is_empty()
    });
    beside.release();
    let all = ["On it.", PROMISE, "Booked, at eight."];
    wait_for("the booking", || rec.texts() == all);
    assert!(host.wait_idle(T));
    assert_eq!(rec.texts(), all);
    let booked = booked.lock().unwrap().join("\n");
    assert!(booked.contains("book a table for two"), "{booked}");
    let told = format!("It told them \"{PROMISE}\"");
    assert!(booked.contains(&told), "{booked}");
    client.shutdown();
}

/// She cancels a booking while a side turn has it. The booking comes back after the cancelling, to
/// the busy turn or to one of its own, which is told that newer words win.
fn comes_back_after_a_cancelling(still_busy: bool) {
    const BOOK: &str = "book a table for two";
    const CANCEL: &str = "actually don't, we're eating in";
    let (gate, beside) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (busy, held) = (gate.clone(), beside.clone());
    let heard = Arc::new(Mutex::new(Vec::new()));
    let hears = heard.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.session_id == SIDE {
            held.pass();
            return TurnReply::Text("I'll book that next.".into());
        }
        let mut read = req.text.clone();
        if read.contains("make the album") {
            busy.pass();
            read = req.cancel.take_steering().join("\n");
        }
        hears.lock().unwrap().push(read);
        TurnReply::Silent
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
    let (client, _rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let nora = |key: &str, text: &str| {
        let said = inbound("chat-dm", "c1", "alice-ext", key, text);
        client.send_inbound(&said).unwrap();
    };
    nora("k1", "make the album");
    gate.wait_reached(1);
    clock.advance(SEC);
    let host = &rig.host;
    host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
    clock.advance(SEC);
    nora("k2", BOOK);
    clock.advance(46 * SEC);
    beside.wait_reached(1);
    if !still_busy {
        gate.release();
        wait_for("the busy turn's end", || {
            host.active_turns_snapshot().is_empty()
        });
    }
    nora("k3", CANCEL);
    if !still_busy {
        wait_for("a turn on the cancelling", || {
            heard
                .lock()
                .unwrap()
                .iter()
                .any(|read| read.contains(CANCEL))
        });
    }
    beside.release();
    wait_for("the side turn's end", || ended(&rig).len() == 1);
    gate.release();
    assert!(host.wait_idle(T));
    let read = heard.lock().unwrap().join("\n");
    let (cancelled, back) = (read.find(CANCEL).unwrap(), read.rfind(BOOK).unwrap());
    assert!(cancelled < back, "{read}");
    let newer_wins = "If anything newer changes or cancels this, go by that.";
    assert!(
        read[cancelled..].contains(newer_wins),
        "still busy: {still_busy}\n{read}"
    );
    client.shutdown();
}

#[test]
fn a_busy_turn_is_told_newer_words_win_over_what_comes_back() {
    comes_back_after_a_cancelling(true);
}

#[test]
fn a_new_turn_is_told_newer_words_win_over_what_comes_back() {
    comes_back_after_a_cancelling(false);
}

/// The busy turn has a line from another session to say. A side turn writes meanwhile, and gives
/// back what it took: neither is the busy turn's say on that line. It rests, so the line goes out
/// as written, and the agent isn't woken over it.
#[test]
fn a_side_turns_words_do_not_settle_a_line_the_busy_turn_was_handed() {
    const LINE: &str = "Your train is at 9.";
    let (gate, beside) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (busy, held) = (gate.clone(), beside.clone());
    let read = Arc::new(Mutex::new(String::new()));
    let reads = read.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.session_id == SIDE {
            held.pass();
            return TurnReply::Text("I'll book that next.".into());
        }
        busy.pass();
        *reads.lock().unwrap() = req.cancel.take_steering().join("\n");
        TurnReply::Silent
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner.clone(), |c| c.settle_ms = 0);
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let nora = |key: &str, text: &str| {
        let said = inbound("chat-dm", "c1", "alice-ext", key, text);
        client.send_inbound(&said).unwrap();
    };
    nora("k1", "make the album");
    gate.wait_reached(1);
    clock.advance(SEC);
    let host = &rig.host;
    host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
    clock.advance(SEC);
    nora("k2", "book a table for two");
    let handed = Handed {
        from: "cli",
        text: LINE,
        in_reply_to: None,
        key: "train",
    };
    let relayed = host.relay("chat", "c1", &handed, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    clock.advance(46 * SEC);
    beside.wait_reached(1);
    beside.release();
    wait_for("the side turn's end", || ended(&rig).len() == 1);
    gate.release();
    let all = ["On it.", "I'll book that next.", LINE];
    wait_for("the line", || rec.texts() == all);
    assert!(host.wait_idle(T));
    assert_eq!(rec.texts(), all);
    let read = read.lock().unwrap();
    assert!(read.contains(LINE), "{read}");
    assert!(read.contains("what is left of it is yours now"), "{read}");
    let woken = runner.left_out.lock().unwrap();
    assert!(woken.is_empty(), "{woken:?}");
    client.shutdown();
}

/// The key of Nora's first message.
const FIRST: &str = "chat:chat-dm:k1";

/// A chat whose own turns wait at `gate` and then fail, unless a message says "fine". The turn
/// that recovers is told what `briefs` keeps, and says `recovered`.
fn failing(gate: &Arc<Gate>, briefs: &Arc<Mutex<Vec<String>>>, recovered: TurnReply) -> Chat {
    let (gate, briefs) = (gate.clone(), briefs.clone());
    Chat::new(typing(), false, move |req, _| {
        if req.clean_context {
            briefs.lock().unwrap().push(req.text.clone());
            return recovered.clone();
        }
        gate.pass();
        match req.text.contains("fine") {
            true => TurnReply::Silent,
            false => broke(),
        }
    })
}

fn broke() -> TurnReply {
    TurnReply::Failed {
        retryable: false,
        outage: false,
        detail: "HTTP 400: The requested model is not supported".into(),
    }
}

/// Somebody who had an answer was then told there was none (ouroboros#5304). It may have been only
/// a promise, so they still hear how the turn ended.
#[test]
fn a_turn_that_fails_after_a_side_answer_does_not_say_nothing_was_answered() {
    let (gate, briefs) = (Arc::new(Gate::default()), Arc::default());
    let chat = failing(&gate, &briefs, broke());
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(30);
    wait_for("the side turn's end", || ended(&chat.rig) == ["said"]);
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    assert_eq!(
        chat.rec.texts(),
        [
            "side: 1",
            "My answer failed (HTTP 400 from the model) and I couldn't recover. I'd written to you \
             about it before that, so you may have your answer."
        ]
    );
    // Only a turn that reads those words can tell, so a later one still gets to.
    assert!(!chat.rig.store.owed_settled(FIRST).unwrap());
    chat.end(&gate);
}

/// The turn that recovers knows what they were told, so it can leave it at that.
#[test]
fn a_recovery_turn_reads_the_side_answer_and_may_leave_it_there() {
    let (gate, briefs) = (Arc::new(Gate::default()), Arc::default());
    let chat = failing(&gate, &briefs, TurnReply::Silent);
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(30);
    wait_for("the side turn's end", || ended(&chat.rig) == ["said"]);
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    let briefs = briefs.lock().unwrap().join("\n");
    assert!(briefs.contains("It told them \"side: 1\"."), "{briefs}");
    assert!(!briefs.contains("nothing was sent"), "{briefs}");
    assert_eq!(chat.rec.texts(), ["side: 1"]);
    chat.end(&gate);
}

#[test]
fn a_side_answer_that_may_not_have_arrived_is_not_called_an_answer() {
    let (gate, briefs) = (Arc::new(Gate::default()), Arc::default());
    let chat = failing(&gate, &briefs, broke());
    let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
    *chat.rec.refusal.lock().unwrap() = Some(lost);
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(30);
    wait_for("the side turn's end", || {
        ended(&chat.rig) == ["not delivered"]
    });
    *chat.rec.refusal.lock().unwrap() = None;
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    let told = chat.rec.texts().pop().unwrap();
    assert!(told.contains("can't tell if it arrived"), "{told}");
    assert!(!chat.rig.store.owed_settled(FIRST).unwrap());
    chat.end(&gate);
}

#[test]
fn a_side_answer_to_an_earlier_message_says_nothing_of_a_newer_one() {
    let (gate, briefs) = (Arc::new(Gate::default()), Arc::default());
    let chat = failing(&gate, &briefs, broke());
    chat.nora("k1", "is the van fine?");
    gate.wait_reached(1);
    chat.pass(30);
    wait_for("the side turn's end", || ended(&chat.rig) == ["said"]);
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    chat.nora("k2", "what time's the van?");
    gate.wait_reached(2);
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    assert_eq!(
        chat.rec.texts(),
        [
            "side: 1",
            "My answer failed (HTTP 400 from the model) and I couldn't recover, so I haven't answered yet. I'll keep trying."
        ]
    );
    assert!(!chat.rig.store.owed_settled("chat:chat-dm:k2").unwrap());
    chat.end(&gate);
}

/// Nobody knows whether the side turn's words arrived, so the busy turn hears what they were, and
/// not that nothing was said.
#[test]
fn a_side_answer_that_may_have_arrived_is_not_called_unsaid() {
    let gate = Arc::new(Gate::default());
    let read = Arc::new(Mutex::new(Vec::new()));
    let (busy, reads) = (gate.clone(), read.clone());
    let chat = Chat::new(typing(), false, move |req, _| {
        busy.pass();
        *reads.lock().unwrap() = req.cancel.take_steering();
        TurnReply::Silent
    });
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.pass(1);
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
    chat.pass(1);
    let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
    *chat.rec.refusal.lock().unwrap() = Some(lost);
    chat.nora("k2", "what time's the van?");
    chat.pass(46);
    wait_for("the side turn's end", || {
        ended(&chat.rig) == ["not delivered"]
    });
    assert!(chat.arrived().is_empty(), "{:?}", chat.arrived());
    chat.end(&gate);
    let read = read.lock().unwrap().join("\n");
    assert!(!read.contains("without a word"), "{read}");
    assert!(
        read.contains("\"side: 1\", which may have arrived"),
        "{read}"
    );
}

/// The same words aren't sent again half a minute later, as they are when nothing went out. The one
/// that follows up is told they may have arrived.
#[test]
fn a_side_answer_that_may_have_arrived_is_not_tried_again_at_once() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
    *chat.rec.refusal.lock().unwrap() = Some(lost);
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(30);
    wait_for("the side turn's end", || {
        ended(&chat.rig) == ["not delivered"]
    });
    chat.pass(599);
    assert_eq!(chat.asked().len(), 1);
    chat.pass(2);
    let asked = chat.side(2);
    let told = "\"side: 1\", which may have arrived";
    assert!(asked.contains(told), "{asked}");
    chat.end(&gate);
}

/// The daemon stops while a side turn is on a message: the next start answers it once, and that
/// turn knows it can't tell what the side turn did.
#[test]
fn a_restart_answers_what_a_side_turn_had_taken_once() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let heard = asked.clone();
    let runner = FnRunner::new(move |req, _| {
        heard.lock().unwrap().push(req.text.clone());
        TurnReply::Text("At two.".into())
    });
    let rig = rig_with(runner, |_| {});
    let said = inbound("chat-dm", "c1", "alice-ext", "k2", "what time's the van?");
    let own = "chat:chat-dm:k2";
    for (key, side_turn) in [
        (own.to_string(), Value::Null),
        (format!("back:{own}"), json!(format!("side:{own}"))),
    ] {
        let payload = json!({
            "sense_id": "chat", "key": key, "params": said, "bound_approval": null,
            "side_turn": side_turn,
        });
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &payload,
        };
        rig.store.record_inbound(&event, 1).unwrap();
    }
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    wait_for("an answer", || !rec.texts().is_empty());
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["At two."]);
    let asked = asked.lock().unwrap().join("\n");
    assert!(asked.contains("What it did can't be known"), "{asked}");
    assert_eq!(asked.matches("what time's the van?").count(), 1, "{asked}");
    client.shutdown();
}

/// She is told "I'll book that next" and the busy turn never gets to it. She hears how it stands
/// after ten minutes, then twenty more, and so on, without writing again.
#[test]
fn a_promise_the_busy_turn_never_gets_to_is_followed_up() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.pass(1);
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
    chat.pass(1);
    chat.nora("k2", "book a table for two");
    chat.pass(30);
    chat.side(1);
    wait_for("the side turn's end", || ended(&chat.rig).len() == 1);
    for (nth, wait) in [(2, 600), (3, 1_200), (4, 2_400)] {
        chat.pass(wait - 1);
        assert_eq!(chat.asked().len(), nth - 1);
        chat.pass(2);
        let asked = chat.side(nth);
        assert!(asked.contains("book a table for two"), "{asked}");
        assert!(asked.contains("start nothing"), "{asked}");
        // It knows what each one before it said, so it doesn't say that again.
        for before in 1..nth {
            let told = format!("It told them \"side: {before}\".");
            assert!(asked.contains(&told), "{asked}");
        }
        // What came back tells the busy turn to do it. That isn't for a side turn.
        assert!(!asked.contains("is yours now"), "{asked}");
        wait_for("the side turn's end", || ended(&chat.rig).len() == nth);
    }
    let all = ["On it.", "side: 1", "side: 2", "side: 3", "side: 4"];
    assert_eq!(chat.rec.texts(), all);
    chat.end(&gate);
}

/// Bob's message waits unread when a side turn answers hers, whether he wrote before her or after.
/// What she is told settles only hers, the first time and when it follows up.
#[test]
fn a_side_answer_does_not_settle_what_someone_else_wrote() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    let write = |from: &str, key: &str, text: &str| {
        chat.send(from, key, text, json!({ "message_id": key }));
    };
    write("alice-ext", "m1", "make the album");
    gate.wait_reached(1);
    write("bob-ext", "m2", "is the van here?");
    chat.pass(1);
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
    // The host has seen that go out, so he isn't waiting for a word any more.
    chat.pass(30);
    assert!(chat.asked().is_empty());
    write("alice-ext", "m3", "book a table for two");
    chat.pass(10);
    write("alice-ext", "m4", "for eight o'clock");
    write("bob-ext", "m5", "never mind");
    chat.pass(30);
    let read = |nth: usize| {
        wait_for("the side turn's end", || ended(&chat.rig).len() == nth);
        chat.runner.arrived_read.lock().unwrap()[nth - 1].clone()
    };
    let hers = Some(vec!["m3".to_string(), "m4".to_string()]);
    assert!(chat.side(1).contains("book a table for two"));
    assert_eq!(read(1), hers);
    chat.pass(31);
    assert!(wrote(&chat.side(2)).contains("never mind"));
    assert_eq!(read(2), Some(vec!["m5".to_string()]));
    chat.pass(601);
    assert!(wrote(&chat.side(3)).contains("book a table for two"));
    assert_eq!(read(3), hers);
    chat.end(&gate);
}

/// The busy turn had read hers, so nothing comes back. She hears how it stands all the same.
#[test]
fn a_message_the_busy_turn_read_is_followed_up_too() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.pass(30);
    chat.side(1);
    wait_for("the side turn's end", || ended(&chat.rig).len() == 1);
    // Something else reaches the chat, which starts the ten minutes again.
    chat.pass(300);
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", "The post came.", "w1")
        .unwrap();
    chat.pass(599);
    assert_eq!(chat.asked().len(), 1);
    chat.pass(2);
    assert!(chat.side(2).contains("make the album"));
    chat.end(&gate);
}

/// A turn that is over leaves nothing to follow up.
#[test]
fn a_promise_is_not_followed_up_once_its_turn_is_over() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.pass(30);
    chat.side(1);
    wait_for("the side turn's end", || ended(&chat.rig).len() == 1);
    // After what the side turn said, so that can't have been for him.
    chat.pass(1);
    chat.send("bob-ext", "k2", "is the van here?", Value::Null);
    gate.release();
    gate.wait_reached(2);
    chat.pass(30);
    assert!(chat.side(2).contains("is the van here?"));
    wait_for("the side turn's end", || ended(&chat.rig).len() == 2);
    chat.pass(601);
    let asked = chat.side(3);
    assert!(!wrote(&asked).contains("the album"), "{asked}");
    chat.end(&gate);
}

/// A chat where she had the first side turn's words, and the one that follows up is held.
fn following_up(gate: &Arc<Gate>) -> Chat {
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.pass(30);
    chat.beside.release();
    wait_for("the side turn's end", || ended(&chat.rig).len() == 1);
    chat.pass(601);
    chat.side(2);
    chat.beside.wait_reached(2);
    chat
}

/// She writes while a side turn is only following up. It gives way with nothing sent, and she waits
/// no longer for hers than if it had never run.
#[test]
fn a_follow_up_gives_way_to_whoever_writes() {
    let gate = Arc::new(Gate::default());
    let chat = following_up(&gate);
    chat.nora("k2", "what time's the van?");
    // The host has taken hers in, and one side turn runs at a time.
    assert_eq!(chat.asked().len(), 2);
    chat.pass(16);
    chat.beside.release();
    wait_for("the side turn's end", || {
        ended(&chat.rig) == ["said", "gave way"]
    });
    chat.pass(14);
    let asked = chat.side(3);
    assert!(wrote(&asked).contains("what time's the van?"), "{asked}");
    chat.beside.release();
    wait_for("the side's words", || {
        chat.rec.texts() == ["side: 1", "side: 3"]
    });
    chat.end(&gate);
}

/// The busy turn ends, choosing to say nothing, while a side turn is following up. "Still on it"
/// would be untrue by then.
#[test]
fn a_follow_up_says_nothing_once_the_turn_is_over() {
    let gate = Arc::new(Gate::default());
    let chat = following_up(&gate);
    gate.release();
    let host = &chat.rig.host;
    wait_for("the busy turn's end", || {
        host.active_turns_snapshot().is_empty()
    });
    chat.beside.release();
    wait_for("the side turn's end", || ended(&chat.rig).len() == 2);
    assert_eq!(ended(&chat.rig), ["said", "gave way"]);
    assert_eq!(chat.rec.texts(), ["side: 1"]);
    chat.end(&gate);
}

/// Side turns that keep failing try less and less often, one at a time, however long the busy
/// turn stays stuck, and she hears as soon as one works.
#[test]
fn side_turns_that_keep_failing_grow_rare() {
    let (gate, works) = (Arc::new(Gate::default()), Arc::new(Mutex::new(false)));
    let (busy, answers) = (gate.clone(), works.clone());
    let runner = FnRunner::new(move |req, _| {
        if req.session_id == SIDE {
            assert!(*answers.lock().unwrap(), "it breaks");
            return TurnReply::Text("Still on the album.".into());
        }
        busy.pass();
        TurnReply::Silent
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let said = inbound("chat-dm", "c1", "alice-ext", "k1", "make the album");
    client.send_inbound(&said).unwrap();
    gate.wait_reached(1);
    let mut waited = Vec::new();
    for nth in 1..=7 {
        let mut secs = 0;
        // Nothing is due before `30 * 2^(nth - 2)` seconds, so one look there is enough.
        let wait = if nth < 3 { 30 } else { 30 << (nth - 2) };
        clock.advance((wait - 1) * SEC);
        secs += wait - 1;
        std::thread::sleep(Duration::from_millis(1_200));
        assert_eq!(ended(&rig).len(), nth - 1, "too soon after {secs} s");
        if nth == 7 {
            *works.lock().unwrap() = true;
        }
        clock.advance(2 * SEC);
        wait_for("a side turn", || ended(&rig).len() == nth);
        waited.push(secs + 2);
    }
    assert!(waited.iter().sum::<u64>() > 1_900, "{waited:?}");
    assert_eq!(rec.texts(), ["Still on the album."]);
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// The daemon stops while a side turn is running. The next start gives her message one turn, which
/// is told that what the side turn did can't be known.
#[test]
fn a_daemon_that_stops_during_a_side_turn_answers_her_once() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.pass(1);
    let host = chat.rig.host.clone();
    host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
    chat.pass(1);
    chat.nora("k2", "book a table for two");
    chat.pass(30);
    chat.side(1);
    chat.client.shutdown();
    host.shutdown();

    let asked = Arc::new(Mutex::new(Vec::new()));
    let heard = asked.clone();
    let runner = FnRunner::new(move |req, _| {
        heard.lock().unwrap().push(req.text.clone());
        TurnReply::Text("Booked.".into())
    });
    let Chat {
        rig, clock, beside, ..
    } = chat;
    let rig = reopen_on(clock, rig, runner);
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    wait_for("an answer", || !rec.texts().is_empty());
    assert!(rig.host.wait_idle(T));
    let asked = asked.lock().unwrap();
    let hers: Vec<_> = (asked.iter())
        .filter(|asked| asked.contains("book a table for two"))
        .collect();
    assert_eq!(hers.len(), 1, "{asked:?}");
    assert!(hers[0].contains("What it did can't be known"), "{hers:?}");
    client.shutdown();
    // The old daemon's threads end with the test.
    beside.release();
    gate.release();
}

/// She was told "I'll do that next", then the daemon stops and comes back to a busy turn. She isn't
/// told how it stands again half a minute later, and whoever tells her knows what she was told.
#[test]
fn a_restart_does_not_hurry_the_follow_up() {
    const TABLE: &str = "book a table for two";
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "make the album");
    gate.wait_reached(1);
    chat.pass(1);
    let host = chat.rig.host.clone();
    host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
    chat.pass(1);
    chat.nora("k2", TABLE);
    chat.pass(30);
    chat.side(1);
    wait_for("the side turn's end", || ended(&chat.rig).len() == 1);
    chat.client.shutdown();
    host.shutdown();

    let (busy, asked) = (Arc::new(Gate::default()), Arc::new(Mutex::new(Vec::new())));
    let (stuck, asks) = (busy.clone(), asked.clone());
    let runner = FnRunner::new(move |req, _| {
        if req.session_id == SIDE {
            asks.lock().unwrap().push(req.text.clone());
            return TurnReply::Text("Still on the album.".into());
        }
        stuck.pass();
        TurnReply::Silent
    });
    let Chat { rig, clock, .. } = chat;
    let rig = reopen_on(clock.clone(), rig, runner);
    let (client, _rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    busy.wait_reached(1);
    let about_the_table = || {
        let asked = asked.lock().unwrap();
        asked.iter().find(|a| wrote(a).contains(TABLE)).cloned()
    };
    clock.advance(60 * SEC);
    std::thread::sleep(Duration::from_millis(2_500));
    assert_eq!(about_the_table(), None);
    wait_for("a follow-up", || {
        clock.advance(60 * SEC);
        about_the_table().is_some()
    });
    let asked = about_the_table().unwrap();
    assert!(asked.contains("It told them \"side: 1\"."), "{asked}");
    (0..9).for_each(|_| busy.release());
    assert!(rig.host.wait_idle(T));
    client.shutdown();
    // The old daemon's thread ends with the test.
    gate.release();
}

/// How each side turn that is over ended.
fn ended(rig: &Rig) -> Vec<String> {
    let events = rig.sink.events().into_iter();
    let over = events.filter(|e| e.name == "side_turn");
    over.map(|e| e.attrs["ended"].as_str().unwrap().into())
        .collect()
}

/// The chat's own turn is given up while a side turn still works on its answer. No other try
/// starts beside it. Its answer goes out, though the owner was told of the failure meanwhile, and
/// the next try reads it and leaves it there. Refused with nothing sent, it is for that try to give.
#[test]
fn a_message_given_up_waits_for_the_side_turn_that_is_on_it_and_is_answered_once() {
    for refused in [false, true] {
        let (gate, beside) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (busy, held) = (gate.clone(), beside.clone());
        let tries = Arc::new(Mutex::new(Vec::new()));
        let tried = tries.clone();
        let runner = FnRunner::new(move |req, _| {
            if req.session_id == SIDE {
                held.pass();
                return TurnReply::Text("At two.".into());
            }
            if req.text.contains("[harness: owed]") {
                tried.lock().unwrap().push(req.text.clone());
                return match req.text.contains("about it: \"At two.\"\n") {
                    true => TurnReply::Silent,
                    false => TurnReply::Text("Two o'clock.".into()),
                };
            }
            if !req.clean_context {
                busy.pass();
            }
            TurnReply::Failed {
                retryable: true,
                outage: false,
                detail: "the turn stood still for 180 seconds".into(),
            }
        });
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner, |c| {
            c.settle_ms = 0;
            c.max_turn_attempts = 1;
            c.outage_replay.tick = None;
        });
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
        assert!(client.wait_connected(T));
        let said = inbound("chat-dm", "c1", "alice-ext", "k1", "what time's the van?");
        client.send_inbound(&said).unwrap();
        gate.wait_reached(1);
        clock.advance(46 * SEC);
        beside.wait_reached(1);
        gate.release();
        wait_for("the busy turn's end", || {
            rig.host.active_turns_snapshot().is_empty()
        });
        assert!(rec.texts()[0].contains("I'll keep trying."), "{refused}");
        for _ in 0..10 {
            clock.advance(60 * SEC);
            assert_eq!(rig.host.poll_outage_replays(), 0, "the side turn is on it");
        }

        if refused {
            let error = RpcError::new(code::TERMINAL, "nothing was sent");
            *rec.refusal.lock().unwrap() = Some(error);
        }
        beside.release();
        assert!(rig.host.wait_idle(T));
        *rec.refusal.lock().unwrap() = None;
        for _ in 0..60 {
            clock.advance(60 * SEC);
            rig.host.poll_outage_replays();
            assert!(rig.host.wait_idle(T));
        }
        assert_eq!(tries.lock().unwrap().len(), 1, "refused: {refused}");
        // The recorder keeps the one it refused too.
        let answers: &[&str] = match refused {
            true => &["At two.", "Two o'clock."],
            false => &["At two."],
        };
        assert_eq!(rec.texts()[1..], *answers, "refused: {refused}");
        client.shutdown();
    }
}

/// A chat whose own turns are at a tool until `gate` lets them go, with their handles.
fn at_a_tool(gate: &Arc<Gate>) -> (Chat, Arc<Mutex<Vec<CancelToken>>>) {
    at_a_tool_with(gate, true)
}

/// The same, at a tool whose work may be there for good, or not.
fn at_a_tool_with(gate: &Arc<Gate>, cannot_undo: bool) -> (Chat, Arc<Mutex<Vec<CancelToken>>>) {
    let turns = Arc::new(Mutex::new(Vec::new()));
    let (gate, held) = (gate.clone(), turns.clone());
    let chat = Chat::new(typing(), false, move |req, _| {
        held.lock().unwrap().push(req.cancel.clone());
        let copy = ToolCall {
            id: "t1".into(),
            name: "copy".into(),
            input: json!({"to": "Album"}),
        };
        let _call = req.cancel.in_tool(&copy, cannot_undo);
        gate.pass();
        TurnReply::Silent
    });
    (chat, turns)
}

#[test]
fn a_bare_stop_pauses_the_chats_turn_at_once() {
    let gate = Arc::new(Gate::default());
    let (chat, turns) = at_a_tool(&gate);
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    chat.nora("k2", "STOP!");
    // No time passes on the host's clock, and no model has been asked anything yet.
    wait_for("the pause", || turns.lock().unwrap()[0].is_paused());
    let asked = chat.side(1);
    assert!(asked.contains("They told you to wait"), "{asked}");
    assert!(wrote(&asked).contains("STOP!"), "{asked}");
    wait_for("the side's words", || chat.rec.texts() == ["side: 1"]);
    // Everything else she says while it is paused is answered as fast.
    chat.nora("k3", "which photos are left?");
    assert!(chat.side(2).contains("which photos are left?"));
    let turn = turns.lock().unwrap()[0].clone();
    assert!(turn.is_paused() && !turn.is_cancelled());
    chat.end(&gate);
}

#[test]
fn a_stop_while_it_only_thinks_pauses_it_too() {
    let gate = Arc::new(Gate::default());
    let turns = Arc::new(Mutex::new(Vec::new()));
    let (busy, held) = (gate.clone(), turns.clone());
    let chat = Chat::new(typing(), false, move |req, _| {
        held.lock().unwrap().push(req.cancel.clone());
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    chat.nora("k2", "stop");
    wait_for("the pause", || turns.lock().unwrap()[0].is_paused());
    assert!(chat.side(1).contains("They told you to wait"));
    chat.end(&gate);
}

/// Nothing else would answer her while the turn is paused.
#[test]
fn a_paused_chat_whose_side_turn_fails_gets_another() {
    let gate = Arc::new(Gate::default());
    let sides = Arc::new(Mutex::new(Vec::new()));
    let (busy, asked) = (gate.clone(), sides.clone());
    let runner = FnRunner::new(move |req, _| {
        if req.session_id != SIDE {
            busy.pass();
            return TurnReply::Silent;
        }
        let mut asked = asked.lock().unwrap();
        asked.push((req.inbound_key.clone(), req.text.clone()));
        match asked.len() {
            1 | 2 => TurnReply::Failed {
                retryable: true,
                outage: true,
                detail: "the model is out".into(),
            },
            _ => TurnReply::Text("On hold.".into()),
        }
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    for (key, text) in [("k1", "copy the photos over"), ("k2", "stop")] {
        let said = inbound("chat-dm", "c1", "alice-ext", key, text);
        client.send_inbound(&said).unwrap();
        gate.wait_reached(1);
    }
    wait_for("the first to fail", || ended(&rig).len() == 1);
    // Not again at once, with the model out.
    std::thread::sleep(Duration::from_millis(2_500));
    assert_eq!(sides.lock().unwrap().len(), 1);
    clock.advance(31 * SEC);
    wait_for("the second to fail", || ended(&rig).len() == 2);
    // What she writes next is tried at once, with what nobody answered.
    let said = inbound("chat-dm", "c1", "alice-ext", "k3", "what's left?");
    client.send_inbound(&said).unwrap();
    wait_for("the third's words", || rec.texts() == ["On hold."]);
    let sides = sides.lock().unwrap().clone();
    let (_, last) = &sides[2];
    assert!(sides[1].1.contains("stop"), "{}", sides[1].1);
    assert!(
        last.contains("stop") && last.contains("what's left?"),
        "{last}"
    );
    // That covered her "stop" too, so she isn't told again half a minute later.
    clock.advance(120 * SEC);
    std::thread::sleep(Duration::from_millis(2_500));
    assert_eq!(ended(&rig).len(), 3);
    // A key used before may be on the record with other words.
    assert!(sides[0].0 != sides[1].0 && sides[1].0 != sides[2].0 && sides[0].0 != sides[2].0);
    (0..9).for_each(|_| gate.release());
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["On hold."]);
    client.shutdown();
}

/// The chat's turn gets her "stop" back after the side turn that answered it, and she may have said
/// to go on by then.
#[test]
fn a_stop_that_comes_back_after_carry_on_pauses_nothing() {
    let (gate, answer) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let turns = Arc::new(Mutex::new(Vec::<CancelToken>::new()));
    let (busy, side, held) = (gate.clone(), answer.clone(), turns.clone());
    let runner = FnRunner::new(move |req, _| {
        if req.session_id == SIDE {
            side.pass();
            return TurnReply::Text("On hold.".into());
        }
        held.lock().unwrap().push(req.cancel.clone());
        busy.pass();
        TurnReply::Silent
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner.clone(), |c| c.settle_ms = 0);
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let say = |key: &str, text: &str| {
        let said = inbound("chat-dm", "c1", "alice-ext", key, text);
        client.send_inbound(&said).unwrap();
    };
    say("k1", "copy the photos over");
    gate.wait_reached(1);
    let turn = turns.lock().unwrap()[0].clone();
    // Her first message has its answer, so the side turn takes only the "stop".
    clock.advance(SEC);
    (rig.host)
        .send_proactive("chat", "c1", "On it.", "w1")
        .unwrap();
    clock.advance(46 * SEC);
    std::thread::sleep(Duration::from_millis(1_500));
    say("k2", "stop");
    wait_for("the pause", || turn.is_paused());
    answer.wait_reached(1);
    say("k3", "carry on");
    wait_for("it to go on", || !turn.is_paused());
    let steers = turn.steering_len();
    (0..9).for_each(|_| answer.release());
    wait_for("her stop to come back", || turn.steering_len() > steers);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!turn.is_paused());
    assert!(runner.judged.lock().unwrap().is_empty());
    // Nor is she told that it is on hold, now that it isn't.
    assert_eq!(ended(&rig), ["gave way"]);
    assert_eq!(rec.texts(), ["On it."]);
    (0..9).for_each(|_| gate.release());
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// What it was about to say, or do with the paused work, may no longer be what she wants.
#[test]
fn a_side_turn_about_a_pause_gives_way_to_what_they_write_next() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    let write = |key: &str, text: &str| {
        chat.send("alice-ext", key, text, json!({ "message_id": key }));
    };
    write("k1", "copy the photos over");
    gate.wait_reached(1);
    write("k2", "stop");
    chat.beside.wait_reached(1);
    let next = "and tell me which are done";
    write("k3", next);
    wait_for("it to be read", || told(&chat.rig) == 2);
    (0..9).for_each(|_| chat.beside.release());
    let asked = chat.side(2);
    assert!(wrote(&asked).contains(next), "{asked}");
    assert!(asked.contains("Earlier they wrote: \"stop\""), "{asked}");
    wait_for("the side's words", || chat.rec.texts() == ["side: 2"]);
    wait_for("both ends", || ended(&chat.rig) == ["gave way", "said"]);
    let first = "Earlier they wrote: \"copy the photos over\"";
    assert!(asked.contains(first), "{asked}");
    // It was given all she wrote, so what it says answers all of it.
    let read = chat.runner.arrived_read.lock().unwrap().clone();
    assert_eq!(read, [None]);
    chat.end(&gate);
}

/// Her "carry on" is answered, but so is the question it cut short.
#[test]
fn a_question_that_carry_on_cut_short_is_still_answered() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    chat.nora("k2", "stop");
    chat.beside.release();
    wait_for("its end", || ended(&chat.rig) == ["said"]);
    chat.pass(1);
    chat.nora("k3", "which photos are left?");
    chat.beside.wait_reached(2);
    chat.nora("k4", "carry on");
    wait_for("it to be read", || told(&chat.rig) >= 4);
    (0..9).for_each(|_| chat.beside.release());
    wait_for("it to give way", || {
        ended(&chat.rig) == ["said", "gave way"]
    });
    chat.pass(31);
    let asked = chat.side(3);
    assert!(wrote(&asked).contains("carry on"), "{asked}");
    let question = "Earlier they wrote: \"which photos are left?\"";
    assert!(asked.contains(question), "{asked}");
    chat.end(&gate);
}

/// What Bob writes stops her side turn too, and his answer tells her nothing.
#[test]
fn whoever_paused_it_is_told_soon_though_someone_else_wrote() {
    let gate = Arc::new(Gate::default());
    let sides = Arc::new(Mutex::new(Vec::<String>::new()));
    let (busy, asked) = (gate.clone(), sides.clone());
    let runner = FnRunner::new(move |req, _| {
        if req.session_id != SIDE {
            busy.pass();
            return TurnReply::Silent;
        }
        let nth = {
            let mut asked = asked.lock().unwrap();
            asked.push(req.text.clone());
            asked.len()
        };
        if nth == 1 {
            return TurnReply::Failed {
                retryable: true,
                outage: true,
                detail: "the model is out".into(),
            };
        }
        if nth == 2 {
            wait_for("his message to stop it", || req.cancel.is_cancelled());
        }
        TurnReply::Text(format!("side: {nth}"))
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
    let (client, _) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let say = |from: &str, key: &str, text: &str| {
        let mut said = inbound("chat-dm", "c1", from, key, text);
        said.transport_meta = json!({"is_group": true});
        client.send_inbound(&said).unwrap();
    };
    say("alice-ext", "k1", "testagent, copy the photos over");
    gate.wait_reached(1);
    say("alice-ext", "k2", "testagent, stop");
    wait_for("the first to fail", || ended(&rig) == ["failed"]);
    clock.advance(31 * SEC);
    wait_for("the second", || sides.lock().unwrap().len() == 2);
    say("bob-ext", "k3", "testagent, book the van");
    wait_for("it to give way", || ended(&rig).len() == 2);
    clock.advance(31 * SEC);
    wait_for("his answer", || ended(&rig).len() == 3);
    clock.advance(31 * SEC);
    wait_for("hers", || ended(&rig).len() == 4);
    assert_eq!(ended(&rig), ["failed", "gave way", "said", "said"]);
    let sides = sides.lock().unwrap().clone();
    assert!(wrote(&sides[2]).contains("book the van"), "{}", sides[2]);
    assert!(wrote(&sides[3]).contains("testagent, stop"), "{}", sides[3]);
    (0..9).for_each(|_| gate.release());
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// A sentence the turn was still writing doesn't say that the work waits.
#[test]
fn what_a_paused_turn_still_wrote_does_not_silence_its_side_turn() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    chat.nora("k2", "stop");
    chat.beside.release();
    wait_for("the first word", || chat.rec.texts() == ["side: 1"]);
    wait_for("its end", || ended(&chat.rig).len() == 1);
    chat.pass(601);
    // The turn has her message, so this one only says how it stands.
    chat.beside.wait_reached(2);
    let late = "Half of them are over.";
    (chat.rig.host)
        .send_proactive("chat", "c1", late, "w1")
        .unwrap();
    (0..9).for_each(|_| chat.beside.release());
    wait_for("the second word", || {
        chat.rec.texts() == ["side: 1", late, "side: 2"]
    });
    chat.end(&gate);
}

#[test]
fn someone_else_in_the_group_is_told_that_the_turn_is_paused() {
    let gate = Arc::new(Gate::default());
    let (chat, turns) = at_a_tool(&gate);
    let group = json!({"is_group": true});
    let say = |from: &str, key: &str, text: &str| chat.send(from, key, text, group.clone());
    say("alice-ext", "k1", "testagent, copy the photos over");
    gate.wait_reached(1);
    say("alice-ext", "k2", "testagent, stop");
    wait_for("the pause", || turns.lock().unwrap()[0].is_paused());
    assert!(!chat.side(1).contains("someone else in this chat"));
    wait_for("its end", || ended(&chat.rig) == ["said"]);
    // Later than the words she got, or those would count as his answer.
    chat.pass(1);
    say("bob-ext", "k3", "testagent, book the van");
    assert_eq!(chat.asked().len(), 1);
    chat.pass(31);
    let asked = chat.side(2);
    assert!(
        asked.contains("someone else in this chat told it to wait"),
        "{asked}"
    );
    chat.end(&gate);
}

#[test]
fn a_side_turn_about_a_pause_knows_which_sub_agents_still_run() {
    let gate = Arc::new(Gate::default());
    let (chat, _) = at_a_tool(&gate);
    *chat.runner.jobs.lock().unwrap() = vec![reading()];
    chat.judge(|_| Wait::Unsure);
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    chat.nora("k2", "the lake ones too?");
    let asked = chat.side(1);
    assert!(
        asked.contains("still run") && asked.contains("read the lake album"),
        "{asked}"
    );
    chat.end(&gate);
}

#[test]
fn a_word_to_a_paused_chat_that_may_have_arrived_is_not_sent_again() {
    let gate = Arc::new(Gate::default());
    let (chat, _) = at_a_tool(&gate);
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
    *chat.rec.refusal.lock().unwrap() = Some(lost);
    chat.nora("k2", "stop");
    wait_for("the side turn's end", || {
        ended(&chat.rig) == ["not delivered"]
    });
    chat.pass(31);
    assert_eq!(chat.asked().len(), 1);
    chat.end(&gate);
}

#[test]
fn a_side_turn_that_wrote_to_a_paused_chat_and_then_failed_is_not_tried_again() {
    let (gate, wrote) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (busy, side) = (gate.clone(), wrote.clone());
    let runner = FnRunner::new(move |req, _| {
        if req.session_id != SIDE {
            busy.pass();
            return TurnReply::Silent;
        }
        side.pass();
        TurnReply::Failed {
            retryable: true,
            outage: true,
            detail: "the model is out".into(),
        }
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner.clone(), |c| c.settle_ms = 0);
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    for (key, text) in [("k1", "copy the photos over"), ("k2", "stop")] {
        let said = inbound("chat-dm", "c1", "alice-ext", key, text);
        client.send_inbound(&said).unwrap();
        gate.wait_reached(1);
    }
    wrote.wait_reached(1);
    // As its `send_message` would.
    rig.host
        .send_proactive("chat", "c1", "On hold.", "w1")
        .unwrap();
    *runner.did.lock().unwrap() = Some(vec![r#"send_message {"text":"On hold."}"#.into()]);
    (0..9).for_each(|_| wrote.release());
    wait_for("the side turn's end", || ended(&rig) == ["failed"]);
    clock.advance(31 * SEC);
    std::thread::sleep(Duration::from_millis(2_500));
    assert_eq!(ended(&rig), ["failed"]);
    (0..9).for_each(|_| gate.release());
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["On hold."]);
    client.shutdown();
}

#[test]
fn what_was_paused_can_carry_on() {
    let gate = Arc::new(Gate::default());
    let (chat, turns) = at_a_tool(&gate);
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    let turn = turns.lock().unwrap()[0].clone();
    for (wait, go_on) in [("hang on", "ok, carry on"), ("wait", "go ahead")] {
        chat.nora(wait, wait);
        wait_for("the pause", || turn.is_paused());
        chat.nora(go_on, go_on);
        wait_for("it to go on", || !turn.is_paused());
    }
    assert!(!turn.is_cancelled());
    chat.end(&gate);
}

/// A pause may outlast a command's limit, and the command has the rest of its time afterwards.
#[test]
fn a_paused_turn_is_not_taken_for_dead() {
    let gate = Arc::new(Gate::default());
    let turns = Arc::new(Mutex::new(Vec::new()));
    let (busy, held) = (gate.clone(), turns.clone());
    let dies_soon = |c: &mut HostConfig| (c.settle_ms, c.stall_ms) = (0, 500);
    let chat = Chat::with(dies_soon, typing(), false, move |req, _| {
        held.lock().unwrap().push(req.cancel.clone());
        let _limit = req.cancel.within(Duration::from_secs(1), Alive::Command);
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    let turn = turns.lock().unwrap()[0].clone();
    chat.nora("k2", "wait");
    wait_for("the pause", || turn.is_paused());
    std::thread::sleep(Duration::from_secs(2));
    assert!(!turn.is_abandoned(), "it died while it was paused");
    chat.nora("k3", "carry on");
    wait_for("it to go on", || !turn.is_paused());
    std::thread::sleep(Duration::from_millis(700));
    assert!(!turn.is_abandoned(), "it died once it went on");
    assert_eq!(turns.lock().unwrap().len(), 1);
    chat.end(&gate);
}

#[test]
fn it_works_in_hebrew_and_spanish() {
    for (wait, go_on) in [("רגע!", "תמשיך"), ("¡Espera!", "continúa")] {
        let gate = Arc::new(Gate::default());
        let (chat, turns) = at_a_tool(&gate);
        chat.nora("k1", "copy the photos over");
        gate.wait_reached(1);
        let turn = turns.lock().unwrap()[0].clone();
        chat.nora("k2", wait);
        wait_for(wait, || turn.is_paused());
        chat.nora("k3", go_on);
        wait_for(go_on, || !turn.is_paused());
        chat.end(&gate);
    }
}

#[test]
fn an_ordinary_question_pauses_nothing() {
    let gate = Arc::new(Gate::default());
    let (chat, turns) = at_a_tool(&gate);
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    chat.nora("k2", "where's the bus stop?");
    chat.nora("k3", "I can't wait to see them");
    // The model says so, for each.
    chat.judged(2);
    assert!(chat.asked().is_empty());
    assert!(!turns.lock().unwrap()[0].is_paused());
    chat.end(&gate);
}

#[test]
fn a_wait_that_is_not_for_me_or_not_from_who_asked_pauses_nothing() {
    let gate = Arc::new(Gate::default());
    let (chat, turns) = at_a_tool(&gate);
    chat.judge(|_| Wait::Yes);
    let group = json!({"is_group": true});
    let ask = "testagent, copy the photos over";
    chat.send("alice-ext", "k1", ask, group.clone());
    gate.wait_reached(1);
    let turn = turns.lock().unwrap()[0].clone();
    for (key, from, text) in [
        ("k2", "bob-ext", "wait"),
        ("k3", "bob-ext", "wait for me"),
        ("k3b", "bob-ext", "no, you wait for me at the van"),
        ("k4", "alice-ext", "hang on"),
        ("k5", "bob-ext", "testagent, stop"),
        ("k5b", "bob-ext", "testagent, that's the wrong folder"),
    ] {
        chat.send(from, key, text, group.clone());
    }
    assert!(chat.asked().is_empty());
    assert!(!turn.is_paused());
    assert!(chat.runner.judged.lock().unwrap().is_empty());
    // Hers to stop, when it is the agent she tells.
    chat.send("alice-ext", "k6", "testagent, stop", group);
    wait_for("the pause", || turn.is_paused());
    assert!(chat.side(1).contains("testagent, stop"));
    chat.end(&gate);
}

#[test]
fn other_chats_and_their_jobs_carry_on() {
    let gate = Arc::new(Gate::default());
    let (chat, turns) = at_a_tool(&gate);
    let other = inbound("chat-dm", "c2", "bob-ext", "o1", "book the van");
    chat.client.send_inbound(&other).unwrap();
    gate.wait_reached(1);
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(2);
    chat.nora("k2", "stop");
    wait_for("the pause", || turns.lock().unwrap()[1].is_paused());
    assert!(!turns.lock().unwrap()[0].is_paused());
    chat.end(&gate);
}

const WRONG_FOLDER: &str = "hm, that's last year's folder, I meant the one from the lake";

#[test]
fn a_long_message_that_means_stop_pauses_it() {
    let gate = Arc::new(Gate::default());
    let (chat, turns) = at_a_tool_with(&gate, false);
    chat.judge(|_| Wait::Yes);
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    chat.nora("k2", WRONG_FOLDER);
    wait_for("the pause", || turns.lock().unwrap()[0].is_paused());
    let asked = chat.judged(1);
    assert_eq!(asked.asked.as_deref(), Some("copy the photos over"));
    assert_eq!(asked.said, [WRONG_FOLDER]);
    assert_eq!(asked.calls[0].input, json!({"to": "Album"}));
    let side = chat.side(1);
    assert!(side.contains("may mean they want you to wait"), "{side}");
    assert!(wrote(&side).contains(WRONG_FOLDER), "{side}");
    assert_eq!(chat.held(), [Hold::All]);
    // Told outright, it no longer has to guess.
    chat.nora("k3", "stop");
    assert!(chat.side(2).contains("They told you to wait"));
    chat.end(&gate);
}

#[test]
fn a_message_it_cant_read_either_way_pauses_only_what_cant_be_undone() {
    let sending = RunningJob {
        id: "sending".into(),
        words: 0,
        task: "invite everyone".into(),
        calls: vec![UnderWay {
            name: "send_mail".into(),
            input: json!({}),
            cannot_undo: true,
        }],
        beside: None,
    };
    for (cannot_undo, jobs, pauses) in [
        (false, vec![], false),
        (true, vec![], true),
        (false, vec![sending], true),
    ] {
        let gate = Arc::new(Gate::default());
        let (chat, turns) = at_a_tool_with(&gate, cannot_undo);
        chat.judge(|_| Wait::Unsure);
        chat.opens(&gate, "copy the photos over", jobs);
        chat.nora("k2", "the lake ones too?");
        chat.judged(1);
        if pauses {
            wait_for("the pause", || !chat.held().is_empty());
            assert_eq!(chat.held(), [Hold::CannotUndo]);
        } else {
            assert!(chat.asked().is_empty());
        }
        assert_eq!(
            turns.lock().unwrap()[0].is_paused(),
            pauses,
            "{cannot_undo}"
        );
        chat.end(&gate);
    }
}

/// The turn read the message itself, or she said to go on: what the model made of it is old news.
#[test]
fn an_answer_about_a_message_already_dealt_with_changes_nothing() {
    for go_on in [false, true] {
        let (gate, thinking) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (chat, turns) = at_a_tool(&gate);
        let answer = thinking.clone();
        chat.judge(move |_| {
            answer.pass();
            Wait::Yes
        });
        chat.nora("k1", "copy the photos over");
        gate.wait_reached(1);
        chat.nora("k2", WRONG_FOLDER);
        thinking.wait_reached(1);
        let turn = turns.lock().unwrap()[0].clone();
        match go_on {
            true => chat.nora("k3", "carry on"),
            false => assert!(turn.take_steering().join("\n").contains(WRONG_FOLDER)),
        }
        thinking.release();
        assert!(chat.asked().is_empty());
        assert!(!turn.is_paused(), "told to go on: {go_on}");
        assert!(chat.held().is_empty());
        chat.end(&gate);
    }
}

/// What can't be undone doesn't wait for a slow model, and a clear answer still counts when it
/// comes, though a side turn has the message by then.
#[test]
fn a_model_that_takes_too_long_counts_as_unsure() {
    for cannot_undo in [true, false] {
        let (gate, thinking) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (chat, turns) = at_a_tool_with(&gate, cannot_undo);
        let answer = thinking.clone();
        chat.judge(move |_| {
            answer.pass();
            Wait::Yes
        });
        chat.nora("k1", "copy the photos over");
        gate.wait_reached(1);
        chat.heard("On it.");
        chat.nora("k2", WRONG_FOLDER);
        thinking.wait_reached(1);
        let turn = turns.lock().unwrap()[0].clone();
        if cannot_undo {
            assert!(chat.side(1).contains(WRONG_FOLDER));
            assert!(turn.is_paused());
        } else {
            std::thread::sleep(Duration::from_secs(11));
            assert!(!turn.is_paused());
        }
        thinking.release();
        wait_for("the pause", || chat.held().contains(&Hold::All));
        assert!(turn.is_paused());
        chat.end(&gate);
    }
}

/// Words that were on their way when she wrote don't answer her, so the pause isn't left silent.
#[test]
fn a_pause_is_answered_though_something_reached_the_chat_since() {
    let (gate, thinking) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (chat, turns) = at_a_tool(&gate);
    let answer = thinking.clone();
    chat.judge(move |_| {
        answer.pass();
        Wait::Yes
    });
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    chat.nora("k2", WRONG_FOLDER);
    thinking.wait_reached(1);
    chat.heard("Halfway there.");
    thinking.release();
    let side = chat.side(1);
    assert!(wrote(&side).contains(WRONG_FOLDER), "{side}");
    assert!(turns.lock().unwrap()[0].is_paused());
    chat.end(&gate);
}

/// The turn goes on at her word, so what was held for it a moment later does too.
#[test]
fn a_carry_on_between_the_two_pauses_lets_both_go() {
    let (gate, holding) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (chat, turns) = at_a_tool(&gate);
    chat.judge(|_| Wait::Yes);
    *chat.runner.holding.lock().unwrap() = Some(holding.clone());
    chat.nora("k1", "copy the photos over");
    gate.wait_reached(1);
    chat.nora("k2", WRONG_FOLDER);
    holding.wait_reached(1);
    let turn = turns.lock().unwrap()[0].clone();
    assert!(turn.is_paused());
    let let_go = || chat.runner.let_go.load(Ordering::SeqCst);
    chat.nora("k3", "carry on");
    wait_for("the word", || let_go() == 1);
    holding.release();
    wait_for("them to go on too", || let_go() == 2);
    assert_eq!(chat.held(), [Hold::All]);
    assert!(!turn.is_paused());
    chat.end(&gate);
}

/// Hears [`WRONG_FOLDER`] in any file, once the test lets it.
#[derive(Default)]
struct SlowEar(Gate);

impl std::fmt::Debug for SlowEar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SlowEar")
    }
}

impl ouro_sense_host::transcribe::Transcriber for SlowEar {
    fn transcribe(&self, _: &std::path::Path) -> Result<String, String> {
        self.0.pass();
        Ok(WRONG_FOLDER.into())
    }
}

#[test]
fn a_voice_note_that_means_stop_pauses_it_unless_they_said_to_go_on_since() {
    for go_on in [false, true] {
        let (gate, ear) = (Arc::new(Gate::default()), Arc::new(SlowEar::default()));
        let turns = Arc::new(Mutex::new(Vec::new()));
        let (busy, held) = (gate.clone(), turns.clone());
        let runner = FnRunner::new(move |req, _| {
            if req.session_id == SIDE {
                return TurnReply::Text("On hold.".into());
            }
            held.lock().unwrap().push(req.cancel.clone());
            let copy = ToolCall {
                id: "t1".into(),
                name: "copy".into(),
                input: json!({}),
            };
            let _call = req.cancel.in_tool(&copy, true);
            busy.pass();
            TurnReply::Silent
        });
        *runner.judge.lock().unwrap() = Arc::new(|_| Wait::Yes);
        let transcriber = ear.clone();
        let rig = rig_with(runner.clone(), |c| {
            c.settle_ms = 0;
            c.media.transcriber = Some(transcriber);
        });
        let (client, _rec) = connect(&rig.host, "chat", "tok-chat", typing());
        assert!(client.wait_connected(T));
        let say = |key: &str, text: &str| {
            let said = inbound("chat-dm", "c1", "alice-ext", key, text);
            client.send_inbound(&said).unwrap();
        };
        say("k1", "copy the photos over");
        gate.wait_reached(1);
        let turn = turns.lock().unwrap()[0].clone();
        let m4a = b"\x00\x00\x00\x1cftypM4A ";
        let path = rig.dir.path().join("staging").join("k2.m4a");
        std::fs::write(&path, m4a).unwrap();
        let mut note = inbound("chat-dm", "c1", "alice-ext", "k2", "");
        note.content_blocks.clear();
        note.attachments.push(AttachmentRef {
            handle: "attachment:chat-dm:k2".into(),
            mime: "audio/mp4".into(),
            bytes: m4a.len() as u64,
            name: Some("k2.m4a".into()),
            path: Some(path.to_string_lossy().into()),
        });
        client.send_inbound(&note).unwrap();
        ear.0.wait_reached(1);
        if go_on {
            say("k3", "carry on");
            wait_for("the word", || turn.went_on() == 1);
        }
        ear.0.release();
        if go_on {
            std::thread::sleep(Duration::from_millis(1_500));
            assert!(runner.judged.lock().unwrap().is_empty());
        } else {
            wait_for("the pause", || turn.is_paused());
        }
        assert_eq!(turn.is_paused(), !go_on);
        (0..9).for_each(|_| gate.release());
        assert!(rig.host.wait_idle(T));
        client.shutdown();
    }
}

/// The side answer may be in the chat though nothing confirmed it. The chat's own turn failed and
/// so did its recovery, so the next try has to hear of it, or it says the same again.
#[test]
fn a_later_try_is_told_of_a_side_answer_that_may_have_arrived() {
    let (gate, tries) = (Arc::new(Gate::default()), Arc::new(Mutex::new(Vec::new())));
    let (busy, tried) = (gate.clone(), tries.clone());
    let chat = Chat::new(typing(), false, move |req, _| {
        if req.text.contains("[harness: owed]") {
            tried.lock().unwrap().push(req.text.clone());
            return TurnReply::Silent;
        }
        if !req.clean_context {
            busy.pass();
        }
        broke()
    });
    let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
    *chat.rec.refusal.lock().unwrap() = Some(lost);
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(30);
    wait_for("the side turn's end", || {
        ended(&chat.rig) == ["not delivered"]
    });
    *chat.rec.refusal.lock().unwrap() = None;
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    for _ in 0..5 {
        chat.pass(60);
        chat.rig.host.poll_outage_replays();
        assert!(chat.rig.host.wait_idle(T));
    }
    let tries = tries.lock().unwrap().clone();
    assert_eq!(tries.len(), 1, "it chose to leave it there");
    let told = "Your side turn wrote to them about it: \"side: 1\" (it may not have arrived; \
                if it still matters and you can't tell, say it again)";
    assert!(tries[0].contains(told), "{}", tries[0]);
    chat.end(&gate);
}

/// An iMessage nobody confirmed is never said again on a guess, whoever wrote it.
#[test]
fn a_later_try_leaves_an_unconfirmed_side_imessage_alone() {
    let (gate, tries) = (Arc::new(Gate::default()), Arc::new(Mutex::new(Vec::new())));
    let (busy, tried) = (gate.clone(), tries.clone());
    let runner = FnRunner::new(move |req, _| {
        if req.session_id.ends_with("#side") {
            return TurnReply::Text("At two.".into());
        }
        if req.text.contains("[harness: owed]") {
            tried.lock().unwrap().push(req.text.clone());
            return TurnReply::Silent;
        }
        if !req.clean_context {
            busy.pass();
        }
        broke()
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, |c| {
        c.settle_ms = 0;
        c.outage_replay.tick = None;
        c.senses.push(SenseBinding::new(
            "imessage",
            "tok-imessage",
            vec![TransportBinding {
                transport: "imessage".into(),
                trust_ceiling: Trust::Family,
            }],
            true,
        ));
    });
    let (client, rec) = connect(&rig.host, "imessage", "tok-imessage", typing());
    assert!(client.wait_connected(T));
    let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
    *rec.refusal.lock().unwrap() = Some(lost);
    let said = inbound("imessage", "c1", "dana-ext", "k1", "what time's the van?");
    client.send_inbound(&said).unwrap();
    gate.wait_reached(1);
    clock.advance(30 * SEC);
    wait_for("the side turn's end", || ended(&rig) == ["not delivered"]);
    *rec.refusal.lock().unwrap() = None;
    gate.release();
    assert!(rig.host.wait_idle(T));
    for _ in 0..5 {
        clock.advance(60 * SEC);
        rig.host.poll_outage_replays();
        assert!(rig.host.wait_idle(T));
    }
    let tries = tries.lock().unwrap().clone();
    assert_eq!(tries.len(), 1);
    for told in [
        "\"At two.\" (it may not have arrived; delivery unconfirmed)",
        "If you cannot tell whether it arrived, leave it alone.",
        "Reply NO_REPLY unless you know a question still needs an answer.",
        "A promise isn't an answer",
    ] {
        assert!(tries[0].contains(told), "{told}: {}", tries[0]);
    }
    client.shutdown();
}

/// A chat whose first turn writes a little more each time `gate` lets it, beside a sub-agent that
/// only reads.
fn writing(gate: &Arc<Gate>) -> (Chat, Arc<Mutex<Vec<CancelToken>>>) {
    let turns = Arc::new(Mutex::new(Vec::new()));
    let (waits, held) = (gate.clone(), turns.clone());
    let caps = Capabilities {
        streaming_edits: true,
        ..typing()
    };
    let chat = Chat::new(caps, false, move |req, on_delta| {
        let first = {
            let mut held = held.lock().unwrap();
            held.push(req.cancel.clone());
            held.len() == 1
        };
        if !first {
            return TurnReply::Silent;
        }
        for words in ["Here is what ", "I found so far, ", "and there is more."] {
            on_delta(words);
            waits.pass();
        }
        TurnReply::Silent
    });
    chat.opens(gate, "what's in the lake album?", vec![reading()]);
    (chat, turns)
}

fn reading() -> RunningJob {
    RunningJob {
        id: "reading".into(),
        words: 0,
        task: "read the lake album".into(),
        calls: vec![],
        beside: None,
    }
}

/// The model writes on for a moment after a pause, and none of that says that the work waits.
#[test]
fn a_pause_is_answered_though_the_turn_is_still_writing() {
    for text in ["stop", WRONG_FOLDER] {
        let gate = Arc::new(Gate::default());
        let (chat, turns) = writing(&gate);
        chat.judge(|_| Wait::Yes);
        chat.nora("k2", text);
        wait_for("the pause", || turns.lock().unwrap()[0].is_paused());
        gate.release();
        gate.wait_reached(2);
        assert!(wrote(&chat.side(1)).contains(text));
        chat.end(&gate);
    }
}

/// Words that reach the chat while her file is read answer what came before, and the model is
/// still told what she wrote.
#[test]
fn the_model_is_told_the_message_though_something_reached_the_chat_since() {
    let gate = Arc::new(Gate::default());
    let (chat, _turns) = writing(&gate);
    let ear = Arc::new(Gate::default());
    let (jobs, slow) = (chat.runner.clone(), ear.clone());
    *jobs.listing.lock().unwrap() = Some(slow);
    chat.nora("k2", WRONG_FOLDER);
    ear.wait_reached(1);
    gate.release();
    gate.wait_reached(2);
    *jobs.listing.lock().unwrap() = None;
    ear.release();
    assert_eq!(chat.judged(1).said, [WRONG_FOLDER]);
    chat.end(&gate);
}

/// It couldn't tell at first, so what can be undone ran on. What she writes next says it outright.
#[test]
fn a_clear_message_after_an_unclear_one_pauses_the_rest() {
    for before in [false, true] {
        let (gate, thinking) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (chat, turns) = at_a_tool(&gate);
        *chat.runner.jobs.lock().unwrap() = vec![reading()];
        let answer = thinking.clone();
        chat.judge(move |running| {
            if !running.said.iter().any(|said| said == WRONG_FOLDER) {
                return Wait::Unsure;
            }
            answer.pass();
            Wait::Yes
        });
        chat.nora("k1", "copy the photos over");
        gate.wait_reached(1);
        let turn = turns.lock().unwrap()[0].clone();
        if before {
            // Hers is being thought about when the unclear one pauses the turn.
            chat.nora("k2", WRONG_FOLDER);
            thinking.wait_reached(1);
            chat.judge(|_| Wait::Unsure);
            chat.nora("k3", "the lake ones too?");
        } else {
            chat.nora("k2", "the lake ones too?");
        }
        wait_for("the first pause", || !chat.held().is_empty());
        assert_eq!(chat.held(), [Hold::CannotUndo]);
        chat.side(1);
        if !before {
            chat.nora("k3", WRONG_FOLDER);
            thinking.wait_reached(1);
        }
        thinking.release();
        wait_for("the rest", || chat.held().len() == 2);
        assert_eq!(chat.held(), [Hold::CannotUndo, Hold::All]);
        assert!(turn.is_paused());
        // All of it waits now, so there is nothing left to ask about.
        let asked = chat.runner.judged.lock().unwrap().len();
        chat.nora("k4", "how far did you get?");
        chat.asked();
        assert_eq!(chat.runner.judged.lock().unwrap().len(), asked);
        chat.end(&gate);
    }
}

/// What the chat's turn was told, once it was told something.
fn last_told(turns: &Mutex<Vec<CancelToken>>) -> String {
    let turn = turns.lock().unwrap()[0].clone();
    let told = Mutex::new(String::new());
    wait_for("the turn to be told", || {
        *told.lock().unwrap() += &turn.take_steering().join("\n");
        !told.lock().unwrap().is_empty()
    });
    told.into_inner().unwrap()
}

/// Only jobs run, so what she writes opens a turn of its own, which may take minutes to act on it.
#[test]
fn a_message_that_opens_a_turn_holds_the_chats_jobs_when_it_means_wait() {
    let gate = Arc::new(Gate::default());
    let (chat, turns) = at_a_tool(&gate);
    *chat.runner.jobs.lock().unwrap() = vec![reading()];
    chat.judge(|_| Wait::Yes);
    chat.nora("k1", WRONG_FOLDER);
    let asked = chat.judged(1);
    assert_eq!(asked.said, [WRONG_FOLDER]);
    assert_eq!(asked.jobs[0].task, "read the lake album");
    wait_for("the pause", || chat.held() == [Hold::All]);
    gate.wait_reached(1);
    let told = last_told(&turns);
    assert!(told.contains("`paused_work` lists"), "{told}");
    // Her own turn is the one that answers her, so it goes on.
    assert!(!turns.lock().unwrap()[0].is_paused());
    chat.end(&gate);
}

/// The turn still gathers what she writes in one go, so it has yet to begin when they are held.
#[test]
fn a_turn_that_is_still_starting_is_told_what_is_on_hold_as_it_begins() {
    let gate = Arc::new(Gate::default());
    let turns = Arc::new(Mutex::new(Vec::new()));
    let (waits, held) = (gate.clone(), turns.clone());
    let settles = |c: &mut HostConfig| c.settle_ms = 5_000;
    let chat = Chat::with(settles, typing(), false, move |req, _| {
        held.lock().unwrap().push(req.cancel.clone());
        waits.pass();
        TurnReply::Silent
    });
    *chat.runner.jobs.lock().unwrap() = vec![reading()];
    chat.judge(|_| Wait::Yes);
    chat.nora("k1", WRONG_FOLDER);
    wait_for("the pause", || chat.held() == [Hold::All]);
    assert!(turns.lock().unwrap().is_empty(), "it had begun already");
    gate.wait_reached(1);
    let told = turns.lock().unwrap()[0].take_steering().join("\n");
    assert!(told.contains("`paused_work` lists"), "{told}");
    chat.end(&gate);
}

#[test]
fn a_message_that_opens_a_turn_holds_nothing_when_it_does_not_mean_wait() {
    for (answer, jobs) in [
        (Wait::No, vec![reading()]),
        // What only reads can be undone.
        (Wait::Unsure, vec![reading()]),
        (Wait::Yes, vec![]),
    ] {
        let gate = Arc::new(Gate::default());
        let (chat, turns) = at_a_tool(&gate);
        let asks = !jobs.is_empty();
        *chat.runner.jobs.lock().unwrap() = jobs;
        chat.judge(move |_| answer);
        chat.nora("k1", "what's the weather at the lake?");
        gate.wait_reached(1);
        if asks {
            chat.judged(1);
        }
        assert!(chat.asked().is_empty());
        assert!(chat.held().is_empty(), "{answer:?}");
        assert!(turns.lock().unwrap()[0].take_steering().is_empty());
        chat.end(&gate);
    }
}

/// The turn answered her before the model did, so it has decided already.
#[test]
fn a_turn_that_is_over_holds_no_jobs() {
    let (gate, thinking) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (chat, _) = at_a_tool(&gate);
    *chat.runner.jobs.lock().unwrap() = vec![reading()];
    let answer = thinking.clone();
    chat.judge(move |_| {
        answer.pass();
        Wait::Yes
    });
    chat.nora("k1", WRONG_FOLDER);
    thinking.wait_reached(1);
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    thinking.release();
    assert!(chat.asked().is_empty());
    assert!(chat.held().is_empty());
    chat.end(&gate);
}

/// A chat whose turn is at a tool, opened before any job ran, with a model that thinks at the gate
/// it returns before it says that a message means wait.
fn at_a_tool_beside_a_job(gate: &Arc<Gate>) -> (Chat, Arc<Mutex<Vec<CancelToken>>>, Arc<Gate>) {
    let thinking = Arc::new(Gate::default());
    let (chat, turns) = at_a_tool(gate);
    chat.opens(gate, "copy the photos over", vec![reading()]);
    let answer = thinking.clone();
    chat.judge(move |_| {
        answer.pass();
        Wait::Yes
    });
    (chat, turns, thinking)
}

/// The turn ends before the model has answered, so the message opens a turn of its own.
#[test]
fn a_message_that_comes_as_the_turn_ends_still_holds_the_jobs() {
    let gate = Arc::new(Gate::default());
    let (chat, _, thinking) = at_a_tool_beside_a_job(&gate);
    chat.nora("k2", WRONG_FOLDER);
    thinking.wait_reached(1);
    gate.release();
    gate.wait_reached(2);
    thinking.release();
    wait_for("the pause", || chat.held() == [Hold::All]);
    chat.end(&gate);
}

/// The turn read it first and goes on, but its jobs would run until it acts.
#[test]
fn a_message_the_turn_has_read_already_still_holds_the_jobs() {
    let gate = Arc::new(Gate::default());
    let (chat, turns, thinking) = at_a_tool_beside_a_job(&gate);
    chat.nora("k2", WRONG_FOLDER);
    thinking.wait_reached(1);
    assert!(last_told(&turns).contains(WRONG_FOLDER));
    thinking.release();
    wait_for("the pause", || chat.held() == [Hold::All]);
    let told = last_told(&turns);
    assert!(told.contains("`paused_work` lists"), "{told}");
    assert!(!turns.lock().unwrap()[0].is_paused());
    chat.end(&gate);
}

#[test]
fn a_late_answer_holds_only_what_it_was_about_and_nothing_after_a_carry_on() {
    let mut newer = reading();
    newer.id = "newer".into();
    let mut corrected = reading();
    corrected.words = 1;
    for (jobs, go_on, held) in [
        (vec![reading(), newer], false, true),
        (vec![corrected], false, false),
        (vec![reading()], true, false),
    ] {
        let gate = Arc::new(Gate::default());
        let (chat, turns, thinking) = at_a_tool_beside_a_job(&gate);
        chat.nora("k2", WRONG_FOLDER);
        thinking.wait_reached(1);
        assert!(last_told(&turns).contains(WRONG_FOLDER));
        *chat.runner.jobs.lock().unwrap() = jobs;
        if go_on {
            chat.nora("k3", "carry on");
        }
        thinking.release();
        if held {
            wait_for("the pause", || chat.held() == [Hold::All]);
            let those = chat.runner.those.lock().unwrap().clone();
            assert_eq!(those, Some(vec!["reading".to_string()]));
        } else {
            assert!(chat.asked().is_empty());
            assert!(chat.held().is_empty());
        }
        chat.end(&gate);
    }
}

/// Somebody else's turn holds up her message, so that no turn reads it for now.
#[test]
fn a_message_that_waits_behind_another_turn_holds_the_jobs_and_has_it_told() {
    let gate = Arc::new(Gate::default());
    let (chat, _, thinking) = at_a_tool_beside_a_job(&gate);
    chat.send("bob-ext", "k2", WRONG_FOLDER, Value::Null);
    thinking.wait_reached(1);
    thinking.release();
    wait_for("the pause", || chat.held() == [Hold::All]);
    let told = || chat.runner.told_apart.lock().unwrap().clone();
    wait_for("word of it", || {
        told() == [(vec!["reading".to_string()], true)]
    });
    chat.end(&gate);
}

/// It was already writing its last words, so nothing in the chat says that they wait.
#[test]
fn a_turn_that_ends_before_it_reads_what_is_on_hold_has_it_told_apart() {
    let gate = Arc::new(Gate::default());
    let (chat, _) = at_a_tool(&gate);
    *chat.runner.jobs.lock().unwrap() = vec![reading()];
    chat.judge(|_| Wait::Yes);
    chat.nora("k1", WRONG_FOLDER);
    gate.wait_reached(1);
    wait_for("the pause", || chat.held() == [Hold::All]);
    assert!(chat.asked().is_empty());
    gate.release();
    let told = || chat.runner.told_apart.lock().unwrap().clone();
    wait_for("word of it", || {
        told() == [(vec!["reading".to_string()], false)]
    });
    chat.end(&gate);
}

/// Its turn failed, so nobody decided that what was held may go on.
#[test]
fn a_turn_that_fails_before_it_reads_what_is_on_hold_lets_nothing_go_on() {
    let gate = Arc::new(Gate::default());
    let waits = gate.clone();
    let chat = Chat::new(typing(), false, move |_, _| {
        waits.pass();
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "the model is down".into(),
        }
    });
    *chat.runner.jobs.lock().unwrap() = vec![reading()];
    chat.judge(|_| Wait::Yes);
    chat.nora("k1", WRONG_FOLDER);
    gate.wait_reached(1);
    wait_for("the pause", || chat.held() == [Hold::All]);
    assert!(chat.asked().is_empty());
    gate.release();
    let told = || chat.runner.told_apart.lock().unwrap().clone();
    wait_for("word of it", || !told().is_empty());
    assert_eq!(told()[0], (vec!["reading".to_string()], true));
    chat.end(&gate);
}

/// She corrects it while it still thinks, and only then does its step hand the job off.
#[test]
fn a_job_that_starts_before_the_turn_has_read_the_correction_is_held() {
    let gate = Arc::new(Gate::default());
    let waits = gate.clone();
    let chat = Chat::new(typing(), false, move |_, _| {
        waits.pass();
        TurnReply::Silent
    });
    chat.judge(|_| Wait::Yes);
    chat.nora("k1", "sort my photos");
    gate.wait_reached(1);
    chat.nora("k2", WRONG_FOLDER);
    assert!(chat.asked().is_empty());
    assert!(chat.held().is_empty());
    *chat.runner.jobs.lock().unwrap() = vec![reading()];
    wait_for("the pause", || chat.held() == [Hold::All]);
    chat.end(&gate);
}

/// A job that the chat's `nth` side turn started.
fn started(chat: &Chat, nth: usize) -> RunningJob {
    RunningJob {
        id: format!("started {nth}"),
        beside: Some(chat.side_keys.lock().unwrap()[nth - 1].clone()),
        ..reading()
    }
}

/// A side turn starts a job. It is the answer to a message that turn took, also once the busy turn
/// has read that, and is checked like any other against one it never saw.
#[test]
fn a_job_a_side_turn_starts_is_held_only_by_a_message_that_turn_never_had() {
    for corrected_since in [false, true] {
        let gate = Arc::new(Gate::default());
        let turns = Arc::new(Mutex::new(Vec::new()));
        let (waits, held) = (gate.clone(), turns.clone());
        let chat = Chat::new(typing(), true, move |req, _| {
            held.lock().unwrap().push(req.cancel.clone());
            waits.pass();
            TurnReply::Silent
        });
        chat.judge(|_| Wait::Yes);
        chat.opens(&gate, "sort my photos", vec![]);
        chat.heard("On it.");
        chat.nora("k2", WRONG_FOLDER);
        chat.pass(31);
        assert!(chat.side(1).contains(WRONG_FOLDER));
        if corrected_since {
            chat.nora("k3", "no, not that one either");
        }
        *chat.runner.jobs.lock().unwrap() = vec![started(&chat, 1)];
        if corrected_since {
            wait_for("the pause", || !chat.held().is_empty());
        } else {
            std::thread::sleep(Duration::from_millis(1_500));
            assert!(last_told(&turns).contains(WRONG_FOLDER));
            std::thread::sleep(Duration::from_millis(1_500));
            assert!(chat.held().is_empty());
        }
        (0..9).for_each(|_| chat.beside.release());
        chat.end(&gate);
    }
}

/// The model took so long that a side turn had answered by then.
#[test]
fn a_job_a_side_turn_starts_while_the_model_thinks_is_not_held() {
    let gate = Arc::new(Gate::default());
    let (chat, _, thinking) = at_a_tool_beside_a_job(&gate);
    chat.heard("On it.");
    chat.nora("k2", WRONG_FOLDER);
    wait_for("the first pause", || chat.held() == [Hold::CannotUndo]);
    chat.side(1);
    *chat.runner.jobs.lock().unwrap() = vec![reading(), started(&chat, 1)];
    thinking.release();
    wait_for("the rest", || chat.held().len() == 2);
    let those = chat.runner.those.lock().unwrap().clone();
    assert_eq!(those, Some(vec!["reading".to_string()]));
    chat.end(&gate);
}

/// However late the answer, a side turn's job is spared only by the messages that turn had: the
/// one before it never saw these words.
#[test]
fn a_late_answer_holds_the_job_an_earlier_side_turn_started_meanwhile() {
    let (gate, thinking) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let waits = gate.clone();
    let chat = Chat::new(typing(), true, move |req, _| {
        let copy = ToolCall {
            id: "t1".into(),
            name: "copy".into(),
            input: json!({"to": "Album"}),
        };
        let _call = req.cancel.in_tool(&copy, true);
        waits.pass();
        TurnReply::Silent
    });
    let answer = thinking.clone();
    chat.judge(move |running| {
        if !running.said.iter().any(|said| said.contains(WRONG_FOLDER)) {
            return Wait::No;
        }
        answer.pass();
        Wait::Yes
    });
    chat.opens(&gate, "copy the photos over", vec![reading()]);
    chat.heard("On it.");
    chat.nora("k2", "sort the lake ones too");
    chat.pass(31);
    assert!(chat.side(1).contains("the lake ones"));
    chat.nora("k3", WRONG_FOLDER);
    wait_for("the first pause", || chat.held() == [Hold::CannotUndo]);
    *chat.runner.jobs.lock().unwrap() = vec![reading(), started(&chat, 1)];
    chat.beside.release();
    wait_for("the first side turn's end", || ended(&chat.rig).len() == 1);
    chat.pass(31);
    assert!(chat.side(2).contains(WRONG_FOLDER));
    let second = started(&chat, 2);
    chat.runner.jobs.lock().unwrap().push(second);
    thinking.release();
    wait_for("the rest", || chat.held().len() == 2);
    let those = chat.runner.those.lock().unwrap().clone();
    assert_eq!(those, Some(vec!["reading".into(), "started 1".into()]));
    (0..9).for_each(|_| chat.beside.release());
    chat.end(&gate);
}

/// The first side turn handed the message back, and the next one answered it under the name it has
/// since. That one's job may still be what the message asked for.
#[test]
fn a_late_answer_spares_the_job_of_the_side_turn_its_message_was_handed_on_to() {
    let (gate, thinking) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let waits = gate.clone();
    let chat = Chat::new(typing(), true, move |req, _| {
        let copy = ToolCall {
            id: "t1".into(),
            name: "copy".into(),
            input: json!({"to": "Album"}),
        };
        let _call = req.cancel.in_tool(&copy, true);
        waits.pass();
        TurnReply::Silent
    });
    let answer = thinking.clone();
    chat.judge(move |running| {
        // The answer about the later message comes last.
        answer.pass();
        match running.said.iter().any(|said| said.contains(WRONG_FOLDER)) {
            true => Wait::Yes,
            false => Wait::No,
        }
    });
    chat.opens(&gate, "copy the photos over", vec![reading()]);
    chat.heard("On it.");
    chat.nora("k2", WRONG_FOLDER);
    wait_for("the first pause", || chat.held() == [Hold::CannotUndo]);
    chat.pass(31);
    assert!(chat.side(1).contains(WRONG_FOLDER));
    chat.nora("k3", "sort the lake ones too");
    chat.beside.release();
    wait_for("the first side turn's end", || ended(&chat.rig).len() == 1);
    chat.pass(31);
    let asked = chat.side(2);
    assert!(asked.contains(WRONG_FOLDER), "{asked}");
    *chat.runner.jobs.lock().unwrap() = vec![reading(), started(&chat, 2)];
    thinking.release();
    wait_for("the rest", || chat.held().len() == 2);
    let those = chat.runner.those.lock().unwrap().clone();
    assert_eq!(those, Some(vec!["reading".into()]));
    (0..9).for_each(|_| thinking.release());
    (0..9).for_each(|_| chat.beside.release());
    chat.end(&gate);
}

/// A chat with a job, whose turns and side turns wait, and whose voice notes are heard once `ear`
/// lets them.
fn hears(gate: &Arc<Gate>, ear: &Arc<SlowEar>) -> (Chat, Arc<Mutex<Vec<CancelToken>>>) {
    let turns = Arc::new(Mutex::new(Vec::new()));
    let (waits, transcriber, held) = (gate.clone(), ear.clone(), turns.clone());
    let tweak = |c: &mut HostConfig| {
        c.settle_ms = 0;
        c.media.transcriber = Some(transcriber);
    };
    let chat = Chat::with(tweak, typing(), true, move |req, _| {
        held.lock().unwrap().push(req.cancel.clone());
        waits.pass();
        TurnReply::Silent
    });
    chat.judge(
        |running| match running.said.iter().any(|said| said.contains(WRONG_FOLDER)) {
            true => Wait::Yes,
            false => Wait::No,
        },
    );
    chat.opens(gate, "sort my photos", vec![reading()]);
    chat.heard("On it.");
    (chat, turns)
}

fn voice_note(chat: &Chat, key: &str, caption: &str) {
    let m4a = b"\x00\x00\x00\x1cftypM4A ";
    let name = format!("{key}.m4a");
    let path = chat.rig.dir.path().join("staging").join(&name);
    std::fs::write(&path, m4a).unwrap();
    let mut note = inbound("chat-dm", "c1", "alice-ext", key, caption);
    note.attachments.push(AttachmentRef {
        handle: format!("attachment:chat-dm:{key}"),
        mime: "audio/mp4".into(),
        bytes: m4a.len() as u64,
        name: Some(name),
        path: Some(path.to_string_lossy().into()),
    });
    chat.client.send_inbound(&note).unwrap();
}

/// It takes longer to hear than a side turn waits, so that turn has it, and starts a job for it,
/// before the model is asked about it. A job that ran before is still checked.
#[test]
fn a_job_a_side_turn_starts_for_a_note_still_being_read_is_not_held_by_it() {
    let (gate, ear) = (Arc::new(Gate::default()), Arc::new(SlowEar::default()));
    let (chat, turns) = hears(&gate, &ear);
    voice_note(&chat, "k2", WRONG_FOLDER);
    ear.0.wait_reached(1);
    chat.pass(31);
    assert!(chat.side(1).contains(WRONG_FOLDER));
    *chat.runner.jobs.lock().unwrap() = vec![reading(), started(&chat, 1)];
    // It is heard again when the side turn hands it back.
    (0..9).for_each(|_| ear.0.release());
    assert!(last_told(&turns).contains(WRONG_FOLDER));
    wait_for("the pause", || !chat.held().is_empty());
    let those = chat.runner.those.lock().unwrap().clone();
    assert_eq!(those, Some(vec!["reading".to_string()]));
    (0..9).for_each(|_| chat.beside.release());
    chat.end(&gate);
}

/// The side turn was on an earlier message, so what it starts is no answer to this one.
#[test]
fn a_note_holds_the_job_that_an_earlier_messages_side_turn_starts_meanwhile() {
    let (gate, ear) = (Arc::new(Gate::default()), Arc::new(SlowEar::default()));
    let (chat, turns) = hears(&gate, &ear);
    chat.nora("k2", "sort the lake ones too");
    chat.pass(31);
    assert!(chat.side(1).contains("the lake ones"));
    assert!(last_told(&turns).contains("the lake ones"));
    gate.release();
    // Time for the busy turn to be over, so that the note opens one of its own.
    std::thread::sleep(Duration::from_millis(500));
    voice_note(&chat, "k3", "");
    ear.0.wait_reached(1);
    *chat.runner.jobs.lock().unwrap() = vec![reading(), started(&chat, 1)];
    (0..9).for_each(|_| ear.0.release());
    wait_for("the pause", || !chat.held().is_empty());
    let those = chat.runner.those.lock().unwrap().clone();
    let both = ["reading", "started 1"].map(String::from).to_vec();
    assert!(those.is_none_or(|those| those == both));
    (0..9).for_each(|_| chat.beside.release());
    chat.end(&gate);
}
