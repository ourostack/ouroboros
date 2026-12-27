//! While a chat's turn is busy or stuck, a side turn answers a person who has heard nothing for
//! 30 seconds. It stays away when they have heard something, when the turn chose to say nothing,
//! while the model is out, while they are still writing, and from group talk that isn't for the
//! agent. There is one per reply destination, and the busy turn is told what it said.

use crate::common::*;
use ouro_arc::InboundEvent;
use ouro_core::exec::{ManualClock, Trust};
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_host::runner::{TurnReply, TurnRequest};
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
            TurnReply::Text(format!("side: {nth}"))
        });
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
        assert!(client.wait_connected(T));
        Self {
            rig,
            clock,
            client,
            rec,
            side,
            beside,
        }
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
    chat.end(&gate);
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
    let chat = Chat::stuck(&gate);
    chat.in_chat("m1", Some("van"), "same van as last year?");
    gate.wait_reached(1);
    chat.pass(11);
    chat.in_chat("m2", Some("photos"), "oh that's lovely");
    chat.pass(19);
    let asked = chat.side(1);
    assert!(wrote(&asked).contains("same van"), "{asked}");
    assert!(!asked.contains("lovely"), "{asked}");
    wait_for("the van answer", || chat.rec.texts() == ["side: 1"]);
    let rec = chat.rec.clone();
    chat.end(&gate);
    let sent = rec.outbound.lock().unwrap();
    assert_eq!(sent.len(), 1);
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
    chat.nora("k2", "and turn the porch light on");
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
    chat.end(&gate);
    let read = read.lock().unwrap().join("\n");
    assert!(!read.contains("without a word"), "{read}");
    assert!(
        read.contains("\"side: 1\", which may have arrived"),
        "{read}"
    );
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

/// How each side turn that is over ended.
fn ended(rig: &Rig) -> Vec<String> {
    let events = rig.sink.events().into_iter();
    let over = events.filter(|e| e.name == "side_turn");
    over.map(|e| e.attrs["ended"].as_str().unwrap().into())
        .collect()
}
