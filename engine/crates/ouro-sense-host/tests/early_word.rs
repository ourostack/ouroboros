//! In a one-to-one chat, someone whose answer isn't coming within seconds gets one short line the
//! agent writes about their message, while the turn that has it works. Nothing extra goes out
//! when the answer comes, or when there is no line to send, and the turn is told of it without
//! being interrupted.

use crate::common::*;
use ouro_arc::EARLY_WORD;
use ouro_core::CancelToken;
use ouro_core::exec::ManualClock;
use ouro_core::turn::STEP_END;
use ouro_sense_host::runner::{TurnReply, TurnRequest};
use ouro_sense_sdk::{Capabilities, SenseClient};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const LOOKING: &str = "Checking the van times now.";

struct Chat {
    rig: Rig,
    clock: Arc<ManualClock>,
    client: SenseClient,
    rec: Arc<Recorder>,
    /// What each early word was asked for, in order.
    words: Arc<Mutex<Vec<String>>>,
    /// What each side turn was asked, in order.
    sides: Arc<Mutex<Vec<String>>>,
    /// What its side turns wait at, when they are slow too.
    side_gate: Arc<Mutex<Option<Arc<Gate>>>>,
    /// The token of the chat's running turn.
    turn: Arc<Mutex<CancelToken>>,
}

impl Chat {
    /// A chat whose own turns do `busy`, and whose early words are what `word` writes.
    fn new(
        streams: bool,
        word: impl Fn(&TurnRequest) -> Option<String> + Send + Sync + 'static,
        busy: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Self {
        let (words, sides) = (Arc::new(Mutex::default()), Arc::new(Mutex::default()));
        let turn = Arc::new(Mutex::new(CancelToken::new()));
        let (asked, running) = (Arc::clone(&sides), Arc::clone(&turn));
        let side_gate: Arc<Mutex<Option<Arc<Gate>>>> = Arc::default();
        let slow_side = Arc::clone(&side_gate);
        let runner = FnRunner::new(move |req, on_delta| {
            if req.session_id.ends_with("#side") {
                let asked: &Mutex<Vec<String>> = &asked;
                asked.lock().unwrap().push(req.text.clone());
                let gate = slow_side.lock().unwrap().clone();
                if let Some(gate) = gate {
                    gate.pass();
                }
                return TurnReply::Text("Still looking: the site is slow.".into());
            }
            *running.lock().unwrap() = req.cancel.clone();
            busy(req, on_delta)
        });
        let wanted: Arc<Mutex<Vec<String>>> = Arc::clone(&words);
        *runner.word.lock().unwrap() = Some(Arc::new(move |req: &TurnRequest| {
            wanted.lock().unwrap().push(req.text.clone());
            word(req)
        }));
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner, |c| c.settle_ms = 0);
        let caps = Capabilities {
            typing: true,
            streaming_edits: streams,
            ..text_caps()
        };
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
        assert!(client.wait_connected(T));
        Self {
            rig,
            clock,
            client,
            rec,
            words,
            sides,
            side_gate,
            turn,
        }
    }

    /// A chat whose own turns wait at `gate`, then say it is at two.
    fn slow(gate: &Arc<Gate>, word: Option<&'static str>) -> Self {
        let gate = Arc::clone(gate);
        let word = move |_: &TurnRequest| word.map(String::from);
        Self::new(false, word, move |_, _| {
            gate.pass();
            TurnReply::Text("At two.".into())
        })
    }

    fn send(&self, from: &str, key: &str, text: &str, meta: Value) {
        let mut p = inbound("chat-dm", "c1", from, key, text);
        p.transport_meta = meta;
        self.client.send_inbound(&p).unwrap();
    }

    fn nora(&self, key: &str, text: &str) {
        self.send("alice-ext", key, text, Value::Null);
    }

    fn pass(&self, secs: u64) {
        self.clock.advance(secs * 1_000);
    }

    /// How many early words were asked for, once the host has had time to look at the clock.
    fn words(&self) -> usize {
        std::thread::sleep(Duration::from_millis(1_500));
        self.words.lock().unwrap().len()
    }

    fn sides(&self) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(1_500));
        self.sides.lock().unwrap().clone()
    }

    fn got(&self, texts: &[&str]) {
        wait_for(&format!("{texts:?}"), || self.rec.texts() == texts);
    }

    /// How each early word that is over ended.
    fn ended(&self) -> Vec<String> {
        let events = self.rig.sink.events().into_iter();
        let over = events.filter(|e| e.name == "early_word");
        over.map(|e| e.attrs["ended"].as_str().unwrap().into())
            .collect()
    }

    fn end(self, gate: &Gate) {
        (0..9).for_each(|_| gate.release());
        assert!(self.rig.host.wait_idle(T));
        assert_eq!(self.rig.host.idle_counts(), (0, 0), "a slot was kept");
        self.client.shutdown();
    }
}

#[test]
fn a_slow_first_call_leaves_nobody_without_a_word() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::slow(&gate, Some(LOOKING));
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.clock.advance(7_999);
    assert_eq!(chat.words(), 0);
    chat.clock.advance(1);
    chat.got(&[LOOKING]);
    assert_eq!(*chat.words.lock().unwrap(), ["what time's the van?"]);
    // The turn is told, and nothing it was about to do is skipped for it.
    let turn = chat.turn.lock().unwrap().clone();
    wait_for("the turn to be told", || turn.early_word_at().is_some());
    assert!(!turn.has_steering());
    gate.release();
    chat.got(&[LOOKING, "At two."]);
    chat.end(&gate);
}

#[test]
fn a_quick_answer_comes_alone() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::slow(&gate, Some(LOOKING));
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(7);
    gate.release();
    chat.got(&["At two."]);
    assert!(chat.rig.host.wait_idle(T));
    chat.pass(60);
    assert_eq!(chat.words(), 0);
    chat.got(&["At two."]);
    chat.end(&gate);
}

#[test]
fn an_answer_that_overtakes_the_word_drops_it() {
    let (gate, writing) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let (busy, wait) = (gate.clone(), writing.clone());
    let word = move |_: &TurnRequest| {
        wait.pass();
        Some(LOOKING.to_string())
    };
    let chat = Chat::new(false, word, move |_, _| {
        busy.pass();
        TurnReply::Text("At two.".into())
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(8);
    writing.wait_reached(1);
    gate.release();
    chat.got(&["At two."]);
    writing.release();
    wait_for("the word to end", || chat.ended() == ["overtaken"]);
    chat.got(&["At two."]);
    chat.end(&gate);
}

/// The sense has the answer and hasn't said so yet, which is when a line would land under it.
#[test]
fn an_answer_on_its_way_drops_the_word() {
    for (beside, answer) in [
        (false, "At two."),
        (true, "Still looking: the site is slow."),
    ] {
        let (gate, writing) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (side, receipt) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
        let (busy, wait, held) = (gate.clone(), writing.clone(), receipt.clone());
        let word = move |_: &TurnRequest| {
            wait.pass();
            Some(LOOKING.to_string())
        };
        let chat = Chat::new(false, word, move |_, _| {
            busy.pass();
            match beside {
                true => TurnReply::Silent,
                false => TurnReply::Text("At two.".into()),
            }
        });
        *chat.side_gate.lock().unwrap() = Some(side.clone());
        *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(8);
        writing.wait_reached(1);
        if beside {
            chat.pass(22);
            side.wait_reached(1);
            side.release();
        } else {
            gate.release();
        }
        receipt.wait_reached(1);
        writing.release();
        wait_for("the word to end", || chat.ended() == ["overtaken"]);
        receipt.release();
        chat.got(&[answer]);
        chat.end(&gate);
    }
}

/// A slow send is no slow answer, so the model isn't asked for a line it would only drop.
#[test]
fn an_answer_on_its_way_asks_for_no_word() {
    let (gate, receipt) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let held = receipt.clone();
    let chat = Chat::slow(&gate, Some(LOOKING));
    *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(7);
    gate.release();
    receipt.wait_reached(1);
    chat.pass(13);
    assert_eq!(chat.words(), 0);
    receipt.release();
    chat.got(&["At two."]);
    chat.end(&gate);
}

#[test]
fn an_answer_being_written_needs_no_word() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(
        false,
        |_| Some(LOOKING.into()),
        move |_, on_delta| {
            on_delta("The van's at");
            busy.pass();
            TurnReply::Text("The van's at two.".into())
        },
    );
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(20);
    assert_eq!(chat.words(), 0);
    chat.end(&gate);
}

/// Nothing stands in for a line that couldn't be written, and the side turn still answers.
#[test]
fn no_line_to_send_sends_nothing() {
    for word in [None, Some("NO_REPLY")] {
        let gate = Arc::new(Gate::default());
        let chat = Chat::slow(&gate, word);
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(8);
        wait_for("the word to end", || chat.ended() == ["said nothing"]);
        chat.pass(21);
        assert_eq!(chat.words(), 1);
        assert!(chat.rec.texts().is_empty());
        chat.pass(1);
        chat.got(&["Still looking: the site is slow."]);
        assert!(chat.sides()[0].contains("they have heard nothing since they wrote"));
        chat.end(&gate);
    }
}

#[test]
fn there_is_one_word_until_something_else_is_said() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::slow(&gate, Some(LOOKING));
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(5);
    // Still writing: both go into one line.
    chat.nora("k2", "and from where?");
    wait_for("both to be in", || {
        chat.turn.lock().unwrap().steering_len() == 1
    });
    chat.pass(5);
    assert_eq!(chat.words(), 0);
    chat.pass(3);
    chat.got(&[LOOKING]);
    let asked = chat.words.lock().unwrap().clone();
    assert_eq!(asked, ["what time's the van?\nand from where?"]);
    chat.nora("k3", "hello?");
    chat.pass(15);
    assert_eq!(chat.words(), 1);
    // The turn has said something since, so a new question gets its own.
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", "From the depot.", "w1")
        .unwrap();
    chat.pass(1);
    chat.nora("k4", "is there wifi?");
    chat.pass(8);
    chat.got(&[LOOKING, "From the depot.", LOOKING]);
    assert_eq!(chat.words.lock().unwrap()[1], "is there wifi?");
    chat.end(&gate);
}

#[test]
fn a_group_and_a_stranger_get_no_word() {
    let group = json!({"is_group": true, "bot_mentioned": true});
    for (from, meta) in [("alice-ext", group), ("nobody-ext", Value::Null)] {
        let gate = Arc::new(Gate::default());
        let chat = Chat::slow(&gate, Some(LOOKING));
        chat.send(from, "k1", "testagent, what time's the van?", meta);
        chat.pass(20);
        assert_eq!(chat.words(), 0, "{from}");
        chat.end(&gate);
    }
}

#[test]
fn a_model_that_is_out_is_not_asked_for_a_word() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(
        false,
        |_| Some(LOOKING.into()),
        move |req, _| {
            let _waits = req.cancel.waiting();
            busy.pass();
            TurnReply::Silent
        },
    );
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(25);
    assert_eq!(chat.words(), 0);
    chat.end(&gate);
}

/// A busy turn that has read the message will answer it, so the side turn waits until there may
/// be news. One it hasn't read is the side turn's to do, at the time it always was.
#[test]
fn a_side_turn_knows_of_the_word() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::slow(&gate, Some(LOOKING));
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(8);
    chat.got(&[LOOKING]);
    wait_for("the word to end", || chat.ended() == ["said"]);
    chat.pass(119);
    assert!(chat.sides().is_empty());
    chat.pass(1);
    chat.got(&[LOOKING, "Still looking: the site is slow."]);
    let asked = chat.sides();
    assert!(asked[0].contains(LOOKING), "{asked:?}");
    assert!(!asked[0].contains("heard nothing"), "{asked:?}");
    chat.end(&gate);
}

#[test]
fn a_message_the_busy_turn_has_not_read_gets_its_side_turn_as_soon_as_ever() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::slow(&gate, Some(LOOKING));
    chat.nora("k1", "can you make the album?");
    gate.wait_reached(1);
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", "On the album.", "w1")
        .unwrap();
    chat.pass(1);
    chat.nora("k2", "what time's the van?");
    chat.pass(8);
    chat.got(&["On the album.", LOOKING]);
    wait_for("the word to end", || chat.ended() == ["said"]);
    chat.pass(22);
    let last = "Still looking: the site is slow.";
    chat.got(&["On the album.", LOOKING, last]);
    let asked = chat.sides();
    assert!(asked[0].contains(LOOKING), "{asked:?}");
    chat.end(&gate);
}

/// The side turn that follows up knows of the word too, whether the busy turn had read the message
/// or the side turn took it, and comes when it always did.
#[test]
fn a_follow_up_knows_of_the_word() {
    for read in [true, false] {
        let gate = Arc::new(Gate::default());
        let chat = Chat::slow(&gate, Some(LOOKING));
        if !read {
            chat.nora("k0", "make the album");
            gate.wait_reached(1);
            let host = &chat.rig.host;
            host.send_proactive("chat", "c1", "On it.", "w1").unwrap();
            chat.pass(1);
        }
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        if !read {
            wait_for("hers to be in", || {
                chat.turn.lock().unwrap().steering_len() == 1
            });
        }
        chat.pass(8);
        wait_for("the word to end", || chat.ended() == ["said"]);
        chat.pass(if read { 120 } else { 22 });
        wait_for("the side turn's end", || side_turns(&chat) == 1);
        chat.pass(599);
        assert_eq!(chat.sides().len(), 1, "read: {read}");
        chat.pass(2);
        wait_for("the follow-up's end", || side_turns(&chat) == 2);
        let asked = chat.sides()[1].clone();
        let had = format!("they have had your line \"{LOOKING}\"");
        assert!(asked.contains(&had), "read: {read}: {asked}");
        assert!(!asked.contains("all they have heard"), "{asked}");
        assert!(asked.contains("It told them \"Still looking"), "{asked}");
        chat.end(&gate);
    }
}

/// One follow-up covers all she asked, so it knows of each word she got.
#[test]
fn a_follow_up_knows_of_every_word() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let word = |req: &TurnRequest| Some(format!("Checking: {}", req.text));
    let chat = Chat::new(false, word, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(8);
    wait_for("the word to end", || chat.ended() == ["said"]);
    chat.pass(120);
    wait_for("the side turn's end", || side_turns(&chat) == 1);
    chat.pass(1);
    let turn = chat.turn.lock().unwrap().clone();
    let before = turn.steering_len();
    chat.nora("k2", "and from where?");
    wait_for("hers to be in", || turn.steering_len() > before);
    chat.pass(8);
    wait_for("the second word to end", || chat.ended() == ["said"; 2]);
    chat.pass(22);
    wait_for("the second side turn's end", || side_turns(&chat) == 2);
    chat.pass(601);
    wait_for("the follow-up's end", || side_turns(&chat) == 3);
    let asked = chat.sides()[2].clone();
    for text in ["what time's the van?", "and from where?"] {
        assert!(asked.contains(&format!("\"Checking: {text}\"")), "{asked}");
    }
    chat.end(&gate);
}

/// How many side turns are over.
fn side_turns(chat: &Chat) -> usize {
    let events = chat.rig.sink.events().into_iter();
    events.filter(|e| e.name == "side_turn").count()
}

/// The side turn's first call may be as slow as the busy one's, so a word still being written when
/// it takes the message goes out all the same.
#[test]
fn a_slow_side_turn_leaves_nobody_without_a_word() {
    let (gate, writing) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let side = Arc::new(Gate::default());
    let (busy, wait) = (gate.clone(), writing.clone());
    let word = move |_: &TurnRequest| {
        wait.pass();
        Some(LOOKING.to_string())
    };
    let chat = Chat::new(false, word, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    *chat.side_gate.lock().unwrap() = Some(side.clone());
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(8);
    writing.wait_reached(1);
    chat.pass(22);
    side.wait_reached(1);
    let asked = chat.sides();
    assert!(
        asked[0].contains("a line that says you're on it"),
        "{asked:?}"
    );
    // Not even when the busy turn ends with nothing to say.
    gate.release();
    wait_for("the busy turn to end", || {
        chat.rig.host.active_turns_snapshot().is_empty()
    });
    writing.release();
    chat.got(&[LOOKING]);
    side.release();
    chat.got(&[LOOKING, "Still looking: the site is slow."]);
    chat.end(&gate);
}

/// The word is in the journal, which is all a daemon that restarted has of it.
#[test]
fn a_restart_says_it_no_second_time() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::slow(&gate, Some(LOOKING));
    let key = format!("{EARLY_WORD}chat:chat-dm:k1");
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", LOOKING, &key).unwrap();
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(20);
    assert_eq!(chat.words(), 0);
    chat.got(&[LOOKING]);
    chat.end(&gate);
}

/// A slow send doesn't hide that word, or a side turn would follow it 90 seconds early.
#[test]
fn a_restart_knows_of_the_word_while_the_answer_is_on_its_way() {
    let (gate, receipt) = (Arc::new(Gate::default()), Arc::new(Gate::default()));
    let held = receipt.clone();
    let chat = Chat::slow(&gate, Some(LOOKING));
    let key = format!("{EARLY_WORD}chat:chat-dm:k1");
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", LOOKING, &key).unwrap();
    *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(7);
    gate.release();
    receipt.wait_reached(1);
    chat.pass(13);
    assert_eq!(chat.words(), 0);
    chat.pass(20);
    assert!(chat.sides().is_empty());
    receipt.release();
    chat.got(&[LOOKING, "At two."]);
    chat.end(&gate);
}

/// Where a turn's words show as it writes them, a short line it wrote on the way to a tool before
/// it could know of the word goes back to it. A longer one, and its answer, go out.
#[test]
fn a_line_written_unaware_of_the_word_is_not_shown() {
    let long = "The van leaves the depot at two. ".repeat(12);
    for (wrote, shown) in [("On it, looking now.", false), (long.trim(), true)] {
        let gate = Arc::new(Gate::default());
        let told = Arc::new(Mutex::new(Vec::new()));
        let (busy, read, line) = (gate.clone(), told.clone(), wrote.to_string());
        let chat = Chat::new(
            true,
            |_| Some(LOOKING.into()),
            move |req, on_delta| {
                busy.pass();
                on_delta(&line);
                on_delta(STEP_END);
                *read.lock().unwrap() = req.cancel.take_steering();
                TurnReply::Text("At two.".into())
            },
        );
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(8);
        let turn = chat.turn.lock().unwrap().clone();
        wait_for("the turn to be told", || turn.early_word_at().is_some());
        gate.release();
        wait_for("the answer", || {
            chat.rec.texts().iter().any(|text| text == "At two.")
        });
        let texts = chat.rec.texts();
        assert_eq!(texts.iter().any(|text| text == wrote), shown, "{texts:?}");
        let told = told.lock().unwrap().join("\n");
        assert!(told.contains(LOOKING), "{told}");
        assert_eq!(told.contains("Not sent"), !shown, "{told}");
        chat.end(&gate);
    }
}
