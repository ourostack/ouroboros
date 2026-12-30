//! While a chat's turn is busy or stuck, a side turn answers a person who has heard nothing for
//! 30 seconds. It stays away when they have heard something, when the turn chose to say nothing,
//! while the model is out, while they are still writing, and from group talk that isn't for the
//! agent. There is one per reply destination, and the busy turn is told what it said.

use crate::common::*;
use ouro_arc::InboundEvent;
use ouro_core::exec::{Clock, ManualClock, Trust};
use ouro_sense_host::host::Said;
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_host::runner::{REFUSAL_REPLY, TurnReply, TurnRequest};
use ouro_sense_sdk::{Capabilities, InboundParams, RpcError, SenseClient, code};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SEC: u64 = 1_000;
const SIDE: &str = "chat-dm:c1#side";

/// A chat whose own turns do what the test says, and whose side turns say "side: " and their
/// number, each once the test lets it.
struct Chat {
    rig: Rig,
    clock: Arc<ManualClock>,
    client: SenseClient,
    rec: Arc<Recorder>,
    /// What each side turn was asked, in order.
    side: Arc<Mutex<Vec<String>>>,
    /// Where a side turn waits, when the test holds them.
    beside: Arc<Gate>,
    runner: Arc<FnRunner>,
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
        Self::with_side(caps, held, busy, |_, nth| {
            TurnReply::Text(format!("side: {nth}"))
        })
    }

    fn with_side(
        caps: Capabilities,
        held: bool,
        busy: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
        answer: impl Fn(&TurnRequest, usize) -> TurnReply + Send + Sync + 'static,
    ) -> Self {
        let (side, beside) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Gate::default()));
        let (asked, wait) = (side.clone(), beside.clone());
        let runner = FnRunner::new(move |req, on_delta| {
            if req.session_id == "chat-dm:c1" {
                return busy(req, on_delta);
            }
            let nth = {
                let mut asked = asked.lock().unwrap();
                asked.push(req.text.clone());
                asked.len()
            };
            if held {
                wait.pass();
            }
            answer(req, nth)
        });
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner.clone(), |c| c.settle_ms = 0);
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
        assert!(client.wait_connected(T));
        Self {
            rig,
            clock,
            client,
            rec,
            side,
            beside,
            runner,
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

    fn in_chat(&self, id: &str, thread: Option<&str>, text: &str) {
        let mut meta = json!({"message_id": id});
        if let Some(root) = thread {
            meta["reply_to"] = json!({"message_id": root});
        }
        self.send("alice-ext", id, text, meta);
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
    assert!(
        asked.contains("was asked: \"can you make the album?\""),
        "{asked}"
    );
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
fn there_is_one_side_strand_per_destination() {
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
fn a_pleasantry_in_another_thread_cannot_move_the_answer() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::with_side(
        typing(),
        false,
        move |_, _| {
            busy.pass();
            TurnReply::Silent
        },
        |req, _| {
            if wrote(&req.text).contains("same van") {
                TurnReply::Text("Yes, the same one.".into())
            } else {
                TurnReply::Silent
            }
        },
    );
    chat.in_chat("m1", Some("van"), "same van as last year?");
    gate.wait_reached(1);
    chat.pass(11);
    chat.in_chat("m2", Some("photos"), "oh that's lovely");
    chat.pass(19);
    let asked = chat.side(1);
    assert!(wrote(&asked).contains("same van"), "{asked}");
    assert!(!asked.contains("lovely"), "{asked}");
    wait_for("the van answer", || ended(&chat.rig) == ["said"]);
    chat.pass(11);
    let photos = chat.side(2);
    assert!(
        wrote(&photos).contains("lovely") && !photos.contains("same van"),
        "{photos}"
    );
    wait_for("no reply to the pleasantry", || {
        ended(&chat.rig) == ["said", "said nothing"]
    });
    let rec = chat.rec.clone();
    chat.end(&gate);
    let sent = rec.outbound.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "Yes, the same one.");
    assert_eq!(sent[0].in_reply_to.as_deref(), Some("m1"));
}

#[test]
fn two_places_get_separate_answers_even_while_the_first_is_still_being_written() {
    for (first, second) in [
        (Some("van"), Some("photos")),
        (Some("van"), None),
        (None, Some("photos")),
    ] {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let chat = Chat::new(typing(), true, move |_, _| {
            busy.pass();
            TurnReply::Silent
        });
        chat.in_chat("m1", first, "when is the van?");
        gate.wait_reached(1);
        chat.pass(1);
        chat.in_chat("m2", second, "where are the photos?");
        chat.pass(29);
        chat.beside.wait_reached(1);
        let van = chat.side(1);
        assert!(
            wrote(&van).contains("van") && !van.contains("photos"),
            "{van}"
        );
        chat.pass(1);
        chat.beside.wait_reached(2);
        let photos = chat.side(2);
        assert!(
            wrote(&photos).contains("photos") && !photos.contains("van"),
            "{photos}"
        );
        chat.pass(16);
        chat.beside.release();
        wait_for("the first answer", || chat.rec.texts() == ["side: 1"]);
        chat.beside.release();
        wait_for("both answers", || chat.rec.texts().len() == 2);
        let rec = chat.rec.clone();
        chat.end(&gate);
        let sent = rec.outbound.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].in_reply_to.as_deref(), first.map(|_| "m1"));
        assert_eq!(sent[1].in_reply_to.as_deref(), second.map(|_| "m2"));
        assert_eq!(sent[0].idempotency_key, "side:chat:chat-dm:m1");
        assert_eq!(sent[1].idempotency_key, "side:chat:chat-dm:m2");
    }
}

#[test]
fn a_side_reply_does_not_restart_another_threads_clock_or_overtake_its_answer() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.in_chat("m1", Some("van"), "when is the van?");
    gate.wait_reached(1);
    chat.pass(11);
    chat.in_chat("m2", Some("photos"), "where are the photos?");
    chat.pass(19);
    chat.beside.wait_reached(1);
    chat.rig
        .host
        .send_proactive("chat", "c1", "Hello.", "w1")
        .unwrap();
    chat.beside.release();
    wait_for("the van answer", || ended(&chat.rig) == ["said"]);
    chat.pass(11);
    chat.beside.wait_reached(2);
    chat.beside.release();
    wait_for("the photos answer", || ended(&chat.rig) == ["said", "said"]);
    let rec = chat.rec.clone();
    chat.end(&gate);
    let sent = rec.outbound.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1].in_reply_to.as_deref(), Some("m1"));
    assert_eq!(sent[2].in_reply_to.as_deref(), Some("m2"));
}

#[test]
fn quoting_a_pending_message_does_not_let_its_side_reply_answer_the_quote() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.in_chat("m1", Some("van"), "when is the van?");
    gate.wait_reached(1);
    chat.pass(10);
    chat.in_chat("m2", Some("m1"), "who is driving?");
    chat.pass(20);
    wait_for("the first answer", || ended(&chat.rig) == ["said"]);
    chat.pass(10);
    let second = chat.side(2);
    assert!(wrote(&second).contains("who is driving?"), "{second}");
    wait_for("the second answer", || ended(&chat.rig).len() == 2);
    assert_eq!(
        chat.rec.outbound.lock().unwrap()[1].in_reply_to.as_deref(),
        Some("m2")
    );
    chat.end(&gate);
}

#[test]
fn a_tool_send_for_a_taken_message_does_not_clear_an_unseen_quote() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::with_side(
        typing(),
        true,
        move |_, _| {
            busy.pass();
            TurnReply::Silent
        },
        |_, nth| {
            if nth == 1 {
                TurnReply::Sent
            } else {
                TurnReply::Text("Sam.".into())
            }
        },
    );
    chat.nora("busy", "make the album");
    gate.wait_reached(1);
    chat.pass(1);
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
    chat.pass(1);
    chat.in_chat("m1", Some("van"), "when is the van?");
    chat.pass(30);
    chat.beside.wait_reached(1);
    assert!(!chat.side(1).contains("start nothing"));
    chat.in_chat("m2", Some("m1"), "who is driving?");
    let session = ouro_core::waiting::beside_session("chat-dm:c1", Some("van"));
    let tool = format!("tool:send_message:{session}:call-1:digest");
    host.send_proactive_with_attachments("chat", "c1", Some("m1"), "At two.", &[], &tool)
        .unwrap();
    chat.beside.release();
    wait_for("the tool send", || ended(&chat.rig) == ["said"]);
    chat.pass(30);
    chat.beside.wait_reached(2);
    assert!(wrote(&chat.side(2)).contains("who is driving?"));
    chat.beside.release();
    wait_for("the quote's answer", || ended(&chat.rig).len() == 2);
    assert_eq!(
        chat.rec.outbound.lock().unwrap()[2].in_reply_to.as_deref(),
        Some("m2")
    );
    chat.end(&gate);
}

#[test]
fn a_word_in_one_thread_leaves_the_other_waiting_on_its_own_clock() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.in_chat("m1", Some("van"), "when is the van?");
    gate.wait_reached(1);
    chat.in_chat("m2", Some("photos"), "where are the photos?");
    chat.pass(15);
    chat.rig
        .host
        .send_proactive_with_attachments("chat", "c1", Some("m2"), "In the album.", &[], "w1")
        .unwrap();
    chat.pass(15);
    let asked = chat.side(1);
    assert!(
        wrote(&asked).contains("van") && !asked.contains("photos"),
        "{asked}"
    );
    wait_for("the van answer", || chat.rec.texts().len() == 2);
    chat.pass(60);
    assert_eq!(chat.asked().len(), 1);
    assert_eq!(
        chat.rec.outbound.lock().unwrap()[1].in_reply_to.as_deref(),
        Some("m1")
    );
    chat.end(&gate);
}

#[test]
fn a_reply_to_an_earlier_message_in_the_thread_still_counts() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.in_chat("m1", Some("van"), "can you check the van?");
    gate.wait_reached(1);
    chat.pass(30);
    wait_for("the first side turn", || ended(&chat.rig) == ["said"]);
    chat.pass(1);
    chat.in_chat("m2", Some("van"), "what time does it come?");
    chat.pass(1);
    chat.rig
        .host
        .send_proactive_with_attachments("chat", "c1", Some("m1"), "At two.", &[], "w1")
        .unwrap();
    chat.pass(30);
    assert_eq!(chat.asked().len(), 1);
    assert_eq!(chat.rec.texts(), ["side: 1", "At two."]);
    chat.end(&gate);
}

#[test]
fn a_busy_reply_in_flight_when_the_side_starts_can_still_overtake_it() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.in_chat("m1", Some("van"), "when is the van?");
    gate.wait_reached(1);
    chat.pass(29);
    let sending = Arc::new(Gate::default());
    let held = sending.clone();
    *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    let host = chat.rig.host.clone();
    let reply = std::thread::spawn(move || {
        host.send_proactive_with_attachments("chat", "c1", Some("van"), "At two.", &[], "w1")
    });
    sending.wait_reached(1);
    chat.pass(1);
    chat.beside.wait_reached(1);
    sending.release();
    reply.join().unwrap().unwrap();
    chat.beside.release();
    wait_for("the side turn's end", || ended(&chat.rig) == ["overtaken"]);
    assert_eq!(chat.rec.texts(), ["At two."]);
    chat.end(&gate);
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
        chat.in_chat(&format!("k{nth}"), Some("van"), text);
        gate.wait_reached(1);
    }
    chat.pass(29);
    assert!(chat.asked().is_empty(), "it cut in before she was done");
    chat.pass(1);
    let asked = chat.side(1);
    assert!(texts.iter().all(|text| asked.contains(text)), "{asked}");
    wait_for("one answer in the thread", || {
        chat.rec.texts() == ["side: 1"]
    });
    let rec = chat.rec.clone();
    chat.end(&gate);
    let sent = rec.outbound.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].in_reply_to.as_deref(), Some("k5"));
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
    assert!(
        wrote(&asked).contains("and turn the porch light on"),
        "{asked}"
    );
    let both = ["side: 1", "side: 2"];
    wait_for("the side's words", || chat.rec.texts() == both);
    // The album request opened in the main chat. It belongs only in a brief for that chat.
    let in_main = chat.rec.outbound.lock().unwrap()[1].in_reply_to.is_none();
    assert_eq!(
        asked.contains("was asked: \"make the album\""),
        in_main,
        "{asked}"
    );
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
fn a_replayed_hand_back_finds_its_tool_send_in_the_thread_or_the_legacy_session() {
    for (session, told) in [
        (
            ouro_core::waiting::beside_session("chat-dm:c1", Some("van")),
            true,
        ),
        (SIDE.to_string(), true),
        (
            ouro_core::waiting::beside_session("chat-dm:c1", Some("photos")),
            false,
        ),
    ] {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let briefs = Arc::new(Mutex::new(Vec::new()));
        let read = briefs.clone();
        let runner = FnRunner::new(move |req, _| {
            if req.session_id != "chat-dm:c1" {
                return TurnReply::Silent;
            }
            if req.clean_context {
                read.lock().unwrap().push(req.text.clone());
                return TurnReply::Silent;
            }
            busy.pass();
            broke()
        });
        let side = format!("side:{FIRST}");
        *runner.sent_by.lock().unwrap() = Some((session, side.clone()));
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
        let mut said = inbound("chat-dm", "c1", "alice-ext", "k1", "what time's the van?");
        said.transport_meta = json!({"message_id": "m1", "reply_to": {"message_id": "van"}});
        // A side turn took the unread message and wrote with a tool just before restart.
        let before_restart = clock.now_ms();
        rig.store
            .answer_beside(&side, FIRST, before_restart)
            .unwrap();
        for (key, turn) in [
            (FIRST.to_string(), None),
            (format!("back:{FIRST}"), Some(&side)),
        ] {
            let payload = json!({
                "sense_id": "chat", "key": key, "params": said, "bound_approval": null,
                "side_turn": turn,
            });
            let event = InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &payload,
            };
            rig.store.record_inbound(&event, before_restart).unwrap();
        }
        let (client, _) = connect(&rig.host, "chat", "tok-chat", typing());
        assert!(client.wait_connected(T));
        gate.wait_reached(1);
        if told {
            clock.advance(31 * SEC);
            std::thread::sleep(Duration::from_millis(1_500));
            assert!(
                ended(&rig).is_empty(),
                "the tool send was followed up too soon"
            );
        }
        gate.release();
        assert!(rig.host.wait_idle(T));
        client.shutdown();
        let briefs = briefs.lock().unwrap();
        assert_eq!(briefs.len(), 1);
        assert_eq!(
            briefs[0].contains("It wrote to them with `send_message`."),
            told,
            "{briefs:?}"
        );
    }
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
            "My answer failed (HTTP 400 from the model) and I couldn't recover, so I didn't answer."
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

#[test]
fn each_thread_follows_up_its_own_promise_since_its_last_word() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.in_chat("m1", Some("van"), "book the van");
    gate.wait_reached(1);
    chat.pass(30);
    wait_for("the van answer", || ended(&chat.rig) == ["said"]);
    chat.pass(10);
    chat.in_chat("m2", Some("photos"), "print the photos");
    chat.pass(30);
    wait_for("the photos answer", || ended(&chat.rig).len() == 2);

    // Only the photos clock starts again, five minutes after the van answer.
    chat.pass(260);
    chat.rig
        .host
        .send_proactive_with_attachments("chat", "c1", Some("m2"), "Printing.", &[], "w1")
        .unwrap();
    chat.pass(301);
    let van = chat.side(3);
    assert!(
        wrote(&van).contains("book the van") && van.contains("side: 1"),
        "{van}"
    );
    assert!(!van.contains("photos") && !van.contains("side: 2"), "{van}");
    wait_for("the van follow-up", || ended(&chat.rig).len() == 3);
    chat.pass(298);
    assert_eq!(chat.asked().len(), 3);
    chat.pass(2);
    let photos = chat.side(4);
    assert!(
        wrote(&photos).contains("print the photos") && photos.contains("side: 2"),
        "{photos}"
    );
    assert!(
        !photos.contains("van") && !photos.contains("side: 1"),
        "{photos}"
    );
    wait_for("the photos follow-up", || ended(&chat.rig).len() == 4);
    let rec = chat.rec.clone();
    chat.end(&gate);
    let sent = rec.outbound.lock().unwrap();
    assert_eq!(sent[3].in_reply_to.as_deref(), Some("m1"));
    assert_eq!(sent[4].in_reply_to.as_deref(), Some("m2"));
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

#[test]
fn writing_in_a_thread_does_not_cancel_a_main_chat_follow_up() {
    let gate = Arc::new(Gate::default());
    let chat = following_up(&gate);
    chat.in_chat("m2", Some("van"), "when is the van?");
    chat.beside.release();
    wait_for("the main chat follow-up", || ended(&chat.rig).len() == 2);
    assert_eq!(ended(&chat.rig), ["said", "said"]);
    assert_eq!(chat.rec.outbound.lock().unwrap()[1].in_reply_to, None);
    chat.pass(30);
    assert!(wrote(&chat.side(3)).contains("when is the van?"));
    chat.beside.release();
    wait_for("the van answer", || ended(&chat.rig).len() == 3);
    assert_eq!(
        chat.rec.outbound.lock().unwrap()[2].in_reply_to.as_deref(),
        Some("m2")
    );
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
