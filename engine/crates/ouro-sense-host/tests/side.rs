//! While a chat's turn is busy or stuck, a side turn answers a person who has heard nothing for
//! 30 seconds. It stays away when they have heard something, when the turn chose to say nothing,
//! while the model is out, while they are still writing, and from group talk that isn't for the
//! agent. There is one per chat, and the busy turn is told what it said.

use crate::common::*;
use ouro_arc::InboundEvent;
use ouro_core::exec::{ManualClock, Trust};
use ouro_sense_host::host::Host;
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_host::runner::{TurnReply, TurnRequest};
use ouro_sense_sdk::{Capabilities, InboundParams, RpcError, SenseClient, code};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, OnceLock};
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
        let words = |nth, _: &Host| TurnReply::Text(format!("side: {nth}"));
        Self::with(caps, held, words, busy)
    }

    /// One whose side turns end as `ends` says, given their number and the host.
    fn with(
        caps: Capabilities,
        held: bool,
        ends: impl Fn(usize, &Host) -> TurnReply + Send + Sync + 'static,
        busy: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Self {
        let host = Arc::new(OnceLock::new());
        let its = host.clone();
        let (side, beside) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Gate::default()));
        let (asked, wait) = (side.clone(), beside.clone());
        let runner = FnRunner::new(move |req, on_delta| {
            if req.session_id != SIDE {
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
            ends(nth, its.get().unwrap())
        });
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
        assert!(host.set(rig.host.clone()).is_ok());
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

    fn pass(&self, secs: u64) {
        self.clock.advance(secs * SEC);
    }

    /// Holds the next message on its way to the chat, until the gate lets it land.
    fn slow(&self) -> Arc<Gate> {
        let landing = Arc::new(Gate::default());
        let held = landing.clone();
        *self.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
        landing
    }

    /// Nora writes `text` while a message to her is held, for `secs` more. Her own is only
    /// acknowledged once that one lands.
    fn nora_during(&self, landing: &Gate, key: &str, text: &str, secs: u64) {
        let before = told(&self.rig);
        std::thread::scope(|s| {
            s.spawn(|| self.nora(key, text));
            wait_for("her message to come", || told(&self.rig) > before);
            self.pass(secs);
            landing.release();
        });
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

/// The word was on its way before she wrote again, so it can't be about what she wrote.
#[test]
fn a_word_already_on_its_way_does_not_answer_what_comes_before_it_lands() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "can you make the album?");
    gate.wait_reached(1);
    chat.pass(5);
    let landing = chat.slow();
    let said = "On it, about ten minutes.";
    let host = chat.rig.host.clone();
    let word = std::thread::spawn(move || host.send_proactive("chat", "c1", said, "w1"));
    landing.wait_reached(1);
    chat.pass(1);
    chat.nora_during(&landing, "k2", "what time's the van?", 9);
    word.join().unwrap().unwrap();
    chat.pass(20);
    assert!(chat.asked().is_empty());
    chat.nora("k3", "and where from?");
    chat.pass(30);
    // The two still waiting share one answer.
    let asked = chat.side(1);
    assert!(wrote(&asked).contains("what time's the van?"), "{asked}");
    assert!(wrote(&asked).contains("and where from?"), "{asked}");
    assert!(!wrote(&asked).contains("album"), "{asked}");
    wait_for("the side's words", || chat.rec.texts() == [said, "side: 1"]);
    chat.end(&gate);
}

#[test]
fn a_word_sent_after_the_last_message_answers_all_of_them_however_slowly_it_lands() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "can you make the album?");
    gate.wait_reached(1);
    chat.pass(5);
    chat.nora("k2", "what time's the van?");
    chat.pass(1);
    let landing = chat.slow();
    let host = chat.rig.host.clone();
    let word = std::thread::spawn(move || host.send_proactive("chat", "c1", "Two.", "w1"));
    landing.wait_reached(1);
    chat.pass(9);
    landing.release();
    word.join().unwrap().unwrap();
    chat.pass(60);
    assert!(chat.asked().is_empty());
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

/// However it goes on, a streamed message began before she wrote. One begun since answers her.
#[test]
fn words_slow_to_show_do_not_answer_what_comes_before_they_do() {
    use ouro_core::turn::STEP_END;
    let goes_on: [(&[&str], bool); 4] = [
        (&[], false),
        (&[" One moment."], false),
        (&[STEP_END], false),
        (&[STEP_END, "From the front gate."], true),
    ];
    for (more, answers) in goes_on {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let caps = Capabilities {
            streaming_edits: true,
            ..typing()
        };
        let chat = Chat::new(caps, false, move |req, on_delta| {
            busy.pass();
            if req.text.contains("what time's") {
                on_delta("Let me look at the van times.");
                more.iter().for_each(|delta| on_delta(delta));
                busy.pass();
            }
            TurnReply::Silent
        });
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(5);
        let landing = chat.slow();
        gate.release();
        landing.wait_reached(1);
        chat.pass(1);
        chat.nora_during(&landing, "k2", "and where from?", 9);
        gate.wait_reached(2);
        chat.pass(31);
        if answers {
            assert!(chat.asked().is_empty());
        } else {
            let asked = chat.side(1);
            assert!(wrote(&asked).contains("and where from?"), "{asked}");
            assert!(!wrote(&asked).contains("what time's"), "{asked}");
        }
        chat.end(&gate);
    }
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
    // Whoever writes next waits from that turn's end.
    wait_for("the side turn's end", || ended(&chat.rig) == ["said"]);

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

/// The busy turn's answer set out before the side turn did, and lands while that one runs.
#[test]
fn an_answer_already_on_its_way_overtakes_the_side_turn_when_it_lands() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(28);
    let landing = chat.slow();
    let host = chat.rig.host.clone();
    let word = std::thread::spawn(move || host.send_proactive("chat", "c1", "At two.", "w1"));
    landing.wait_reached(1);
    chat.pass(2);
    chat.side(1);
    chat.pass(3);
    landing.release();
    word.join().unwrap().unwrap();
    chat.beside.release();
    wait_for("the side turn's end", || ended(&chat.rig) == ["overtaken"]);
    assert_eq!(chat.rec.texts(), ["At two."]);
    chat.end(&gate);
}

/// She watches the busy turn write its answer, which overtakes the side turn's. Words it was already
/// writing before she wrote don't.
#[test]
fn an_answer_that_shows_overtakes_the_side_turn() {
    use ouro_core::turn::STEP_END;
    for (goes_on, went) in [
        ([STEP_END, "At two."], "overtaken"),
        ([" Nearly", " there."], "said"),
    ] {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let caps = Capabilities {
            streaming_edits: true,
            ..typing()
        };
        let chat = Chat::new(caps, true, move |req, on_delta| {
            on_delta("Making the album.");
            busy.pass();
            req.cancel.take_steering();
            busy.pass();
            goes_on.iter().for_each(|delta| on_delta(delta));
            busy.pass();
            TurnReply::Silent
        });
        chat.nora("k1", "can you make the album?");
        gate.wait_reached(1);
        chat.pass(5);
        chat.nora("k2", "what time's the van?");
        gate.release();
        gate.wait_reached(2);
        chat.pass(40);
        assert!(chat.side(1).contains("start nothing"));
        chat.pass(2);
        gate.release();
        gate.wait_reached(3);
        chat.beside.release();
        wait_for("the side turn's end", || ended(&chat.rig) == [went]);
        chat.end(&gate);
    }
}

fn failed() -> TurnReply {
    TurnReply::Failed {
        retryable: false,
        outage: false,
        detail: "no".into(),
    }
}

/// When the busy turn sends a word, beside a side turn that starts at 30 seconds. She writes again
/// at 35, and the side turn ends at 45.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Word {
    Never,
    At40,
    At40LandsAt50,
    At33LandsAt45,
}

/// Only a word the busy turn began after she wrote again answers that, whenever it lands. What the
/// side turn sends itself never does, however that turn ends.
#[test]
fn what_comes_while_a_side_turn_runs_is_answered_by_the_busy_turn_alone() {
    let words = || TurnReply::Text("side".into());
    let quiet = || TurnReply::Silent;
    let sent = || TurnReply::Sent;
    let refused = || TurnReply::Refused {
        reason: "no".into(),
        already_sent: false,
    };
    // How the side turn ends, and whether it sends a message of its own first.
    type Ends = (fn() -> TurnReply, bool);
    let cases: [(Word, Ends, bool); 9] = [
        (Word::Never, (words, false), false),
        (Word::At40, (words, false), true),
        (Word::At40LandsAt50, (quiet, false), true),
        (Word::At33LandsAt45, (words, false), false),
        (Word::Never, (sent, true), false),
        (Word::At40, (sent, true), true),
        (Word::Never, (failed, true), false),
        (Word::Never, (refused, true), false),
        (Word::At40, (failed, true), true),
    ];
    for (nth, (word, (ends, own), answered)) in cases.into_iter().enumerate() {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let side = move |nth, host: &Host| {
            if own {
                let key = format!("own{nth}");
                host.side_writes(SIDE, "chat", "c1", &key);
                host.send_proactive("chat", "c1", &format!("side: {nth}"), &key)
                    .unwrap();
            }
            ends()
        };
        let chat = Chat::with(typing(), true, side, move |_, _| {
            busy.pass();
            TurnReply::Silent
        });
        let host = chat.rig.host.clone();
        let send = move || host.send_proactive("chat", "c1", "The front gate.", "w1");
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(30);
        chat.side(1);
        chat.pass(3);
        if word == Word::At33LandsAt45 {
            let landing = chat.slow();
            let word = std::thread::spawn(send);
            landing.wait_reached(1);
            chat.pass(2);
            chat.nora_during(&landing, "k2", "and where from?", 10);
            word.join().unwrap().unwrap();
            chat.beside.release();
        } else {
            chat.pass(2);
            chat.nora("k2", "and where from?");
            chat.pass(5);
            let landing = (word == Word::At40LandsAt50).then(|| chat.slow());
            let word = (word != Word::Never).then(|| std::thread::spawn(send));
            match (landing, word) {
                (Some(landing), Some(word)) => {
                    landing.wait_reached(1);
                    chat.pass(5);
                    chat.beside.release();
                    wait_for("the side turn's end", || ended(&chat.rig).len() == 1);
                    chat.pass(5);
                    landing.release();
                    word.join().unwrap().unwrap();
                }
                (_, word) => {
                    if let Some(word) = word {
                        word.join().unwrap().unwrap();
                    }
                    chat.pass(5);
                    chat.beside.release();
                }
            }
        }
        wait_for("the side turn's end", || ended(&chat.rig).len() == 1);
        chat.pass(40);
        if answered {
            assert_eq!(chat.asked().len(), 1, "case {nth}");
        } else {
            let asked = chat.side(2);
            assert!(wrote(&asked).contains("and where from?"), "{nth}: {asked}");
            assert!(!wrote(&asked).contains("the van"), "{nth}: {asked}");
            chat.beside.release();
        }
        chat.end(&gate);
    }
}

/// The busy turn ends while its side turn still runs, and she writes again, which starts another
/// long turn. Only that turn's words answer her, never what the side turn sends then.
#[test]
fn a_side_turn_that_outlasts_its_busy_one_does_not_answer_the_next_message() {
    type Ends = (fn() -> TurnReply, bool);
    let ends: [Ends; 3] = [
        (|| TurnReply::Text("side".into()), false),
        (|| TurnReply::Sent, true),
        (failed, true),
    ];
    for (nth, (ends, own)) in ends.into_iter().enumerate() {
        for speaks in [false, true] {
            let case = format!("case {nth}, speaks: {speaks}");
            let gates = [Arc::new(Gate::default()), Arc::new(Gate::default())];
            let [first, next] = gates.clone();
            let side = move |nth, host: &Host| {
                if own {
                    let key = format!("own{nth}");
                    host.side_writes(SIDE, "chat", "c1", &key);
                    host.send_proactive("chat", "c1", &format!("side: {nth}"), &key)
                        .unwrap();
                }
                ends()
            };
            let chat = Chat::with(typing(), true, side, move |req, _| {
                if req.text.contains("make the album") {
                    first.pass();
                    req.cancel.take_steering();
                } else if req.text.contains("and where from?") {
                    next.pass();
                }
                TurnReply::Silent
            });
            let host = &chat.rig.host;
            chat.nora("k1", "make the album");
            gates[0].wait_reached(1);
            chat.pass(1);
            host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
            chat.pass(1);
            chat.nora("k2", "what time's the van?");
            chat.pass(46);
            chat.side(1);
            chat.beside.wait_reached(1);
            gates[0].release();
            wait_for("the busy turn's end", || {
                host.active_turns_snapshot().is_empty()
            });
            chat.nora("k3", "and where from?");
            gates[1].wait_reached(1);
            chat.pass(4);
            chat.beside.release();
            wait_for("the side turn's end", || ended(&chat.rig).len() == 1);
            chat.pass(1);
            if speaks {
                host.send_proactive("chat", "c1", "The front gate.", "w2")
                    .unwrap();
            }
            chat.pass(40);
            if speaks {
                assert_eq!(chat.asked().len(), 1, "{case}");
            } else {
                let asked = chat.side(2);
                assert!(wrote(&asked).contains("and where from?"), "{case}: {asked}");
                assert!(!wrote(&asked).contains("the van"), "{case}: {asked}");
                chat.beside.release();
            }
            chat.end(&gates[1]);
        }
    }
}

/// A side turn that failed with nothing said is tried again soon, unless the busy turn has
/// answered her. A send that set out before she wrote is no answer.
#[test]
fn an_older_send_does_not_keep_a_failed_side_turn_from_another_try() {
    for answers in [false, true] {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let chat = Chat::with(
            typing(),
            true,
            |_, _| failed(),
            move |_, _| {
                busy.pass();
                TurnReply::Silent
            },
        );
        chat.nora("k1", "can you make the album?");
        gate.wait_reached(1);
        let landing = chat.slow();
        let host = chat.rig.host.clone();
        let word = std::thread::spawn(move || host.send_proactive("chat", "c1", "On it.", "w1"));
        landing.wait_reached(1);
        chat.pass(1);
        chat.nora_during(&landing, "k2", "what time's the van?", 5);
        word.join().unwrap().unwrap();
        chat.pass(25);
        assert!(chat.side(1).contains("the van"));
        if answers {
            let host = &chat.rig.host;
            host.send_proactive("chat", "c1", "At two.", "w2").unwrap();
        }
        chat.beside.release();
        wait_for("the side turn's end", || ended(&chat.rig) == ["failed"]);
        chat.pass(31);
        if answers {
            assert_eq!(chat.asked().len(), 1);
        } else {
            assert!(chat.side(2).contains("the van"));
            chat.beside.release();
        }
        chat.end(&gate);
    }
}

/// A side turn failed, and then an older send landed: she has just heard something.
#[test]
fn a_late_landing_puts_the_follow_up_off() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::with(
        typing(),
        false,
        |_, _| failed(),
        move |_, _| {
            busy.pass();
            TurnReply::Silent
        },
    );
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(28);
    let landing = chat.slow();
    let host = chat.rig.host.clone();
    let word = std::thread::spawn(move || host.send_proactive("chat", "c1", "Looking.", "w1"));
    landing.wait_reached(1);
    chat.pass(2);
    wait_for("the side turn's end", || ended(&chat.rig).len() == 1);
    chat.pass(19);
    landing.release();
    word.join().unwrap().unwrap();
    // Due 30 seconds after the side turn failed, were it not for what landed.
    chat.pass(29);
    assert_eq!(chat.asked().len(), 1);
    chat.pass(40);
    chat.side(2);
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
