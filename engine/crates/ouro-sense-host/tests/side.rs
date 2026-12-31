//! While a chat's turn is busy or stuck, a side turn answers a person who has heard nothing for
//! 30 seconds. It stays away when they have heard something, when the turn chose to say nothing,
//! while the model is out, while they are still writing, and from group talk that isn't for the
//! agent. There is one per chat, and the busy turn is told what it said.

use crate::common::*;
use ouro_arc::InboundEvent;
use ouro_core::exec::{ManualClock, Trust};
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::host::{Host, Said};
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_host::runner::{REFUSAL_REPLY, TurnReply, TurnRequest, TurnRunner};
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
        let (side, beside) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Gate::default()));
        let (asked, wait) = (side.clone(), beside.clone());
        let runner = FnRunner::new(move |req, on_delta| {
            if !req.session_id.ends_with("#side") {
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
        self.send_in_thread(from, key, text, meta, None);
    }

    fn send_in_thread(&self, from: &str, key: &str, text: &str, meta: Value, thread: Option<&str>) {
        let mut p: InboundParams = inbound("chat-dm", "c1", from, key, text);
        p.transport_meta = meta;
        p.thread_id = thread.map(str::to_string);
        self.client.send_inbound(&p).unwrap();
    }

    fn nora(&self, key: &str, text: &str) {
        self.send("alice-ext", key, text, Value::Null);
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

#[test]
fn a_less_trusted_session_cannot_bypass_a_waiting_persons_turn() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |req, _| {
        busy.pass();
        assert!(req.cancel.take_steering().is_empty());
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(31);
    chat.beside.wait_reached(1);
    let handed = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k1"),
        key: "answer",
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &handed, Trust::Friend),
        Ok(Relayed::Handed)
    );
    assert!(chat.rec.texts().is_empty());
    chat.beside.release();
    chat.end(&gate);
}

#[test]
fn an_explicit_numeric_platform_id_selects_the_waiting_question() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k0", "find a table");
    gate.wait_reached(1);
    chat.rig
        .host
        .send_proactive("chat", "c1", "On it.", "update")
        .unwrap();
    chat.pass(1);
    chat.send(
        "alice-ext",
        "k1",
        "what time's the van?",
        json!({"message_id":41}),
    );
    chat.pass(31);
    chat.beside.wait_reached(1);
    let answer = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("41"),
        key: "numeric-answer",
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    chat.runner
        .send_handed(&chat.rig.host, "chat", "c1", &answer)
        .unwrap();
    chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
    let sent = chat.rec.outbound.lock().unwrap().last().unwrap().clone();
    assert_eq!(sent.in_reply_to.as_deref(), Some("41"));
    chat.pass(1);
    chat.send("alice-ext", "k2", "and tomorrow?", json!({"message_id":42}));
    let fresh = Handed {
        key: "fresh-numeric",
        in_reply_to: Some("42"),
        ..answer
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &fresh, Trust::Family),
        Ok(Relayed::Handed)
    );
    chat.beside.release();
    chat.end(&gate);
}

#[test]
fn idless_questions_keep_distinct_side_answer_ownership() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(31);
    chat.beside.wait_reached(1);
    let answer = Handed {
        from: "cli:dispatch",
        text: "side: 2",
        in_reply_to: None,
        key: "first-answer",
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    chat.runner
        .send_handed(&chat.rig.host, "chat", "c1", &answer)
        .unwrap();
    chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
    chat.beside.release();
    wait_for("the first side's end", || ended(&chat.rig).len() == 1);
    chat.pass(1);
    chat.nora("k2", "say that again");
    chat.pass(31);
    chat.beside.wait_reached(2);
    chat.beside.release();
    wait_for("the second side's end", || ended(&chat.rig).len() == 2);
    assert_eq!(
        chat.rec
            .texts()
            .iter()
            .filter(|text| *text == answer.text)
            .count(),
        2
    );
    chat.end(&gate);
}

#[test]
fn a_receipt_after_a_new_question_preserves_healthy_handoff() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "find a table");
    gate.wait_reached(1);
    chat.pass(29);
    let sending = Arc::new(Gate::default());
    let held = sending.clone();
    *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| {
            chat.rig
                .host
                .send_proactive("chat", "c1", "I'm checking.", "update")
                .unwrap()
        });
        sending.wait_reached(1);
        chat.pass(1);
        chat.nora("k2", "what time's the van?");
        chat.pass(1);
        sending.release();
        sender.join().unwrap();
    });
    chat.pass(29);
    let answer = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k2"),
        key: "answer",
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
        Ok(Relayed::Handed)
    );
    chat.end(&gate);
}

#[test]
fn two_priority_senders_do_not_deliver_the_same_answer_twice() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(31);
    chat.beside.wait_reached(1);
    let first = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k1"),
        key: "first",
    };
    let second = Handed {
        key: "second",
        ..first
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &first, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &second, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    let sending = Arc::new(Gate::default());
    let held = sending.clone();
    *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    std::thread::scope(|scope| {
        let send = |answer: &Handed<'_>| {
            let result = chat.rig.host.send_proactive_with_receipt(
                "chat",
                "c1",
                answer.in_reply_to,
                answer.text,
                &[],
                answer.key,
            );
            chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
            result
        };
        let first = &first;
        let second = &second;
        let original = scope.spawn(move || send(first));
        sending.wait_reached(1);
        let racing = scope.spawn(move || send(second));
        wait_for("the second sender waiting on delivery", || {
            chat.rig
                .sink
                .events()
                .iter()
                .any(|event| event.name == "answer_waiting_beside")
        });
        sending.release();
        assert!(original.join().unwrap().is_ok());
        assert_eq!(racing.join().unwrap().unwrap(), ("ext-1".into(), true));
    });
    assert_eq!(chat.rec.texts(), [first.text]);
    chat.beside.release();
    chat.end(&gate);
}

#[test]
fn a_recent_delivery_keeps_a_moving_chat_on_its_handoff_path() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(29);
    chat.rig
        .host
        .send_proactive("chat", "c1", "I'm checking.", "update")
        .unwrap();
    chat.pass(2);
    let handed = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k1"),
        key: "answer",
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &handed, Trust::Family),
        Ok(Relayed::Handed)
    );
    chat.end(&gate);
}

#[test]
fn another_transport_does_not_answer_the_waiting_person() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), true, move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    let question = inbound("chat-dm", "c1", "alice-ext", "k1", "what time's the van?");
    chat.client.send_inbound(&question).unwrap();
    gate.wait_reached(1);
    let (voice, _) = connect(&chat.rig.host, "voice", "tok-voice", text_caps());
    assert!(voice.wait_connected(T));
    chat.pass(29);
    chat.rig
        .host
        .send_proactive("voice", "c1", "An unrelated update.", "elsewhere")
        .unwrap();
    chat.pass(2);
    chat.beside.wait_reached(1);
    let handed = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k1"),
        key: "answer",
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &handed, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    chat.runner
        .send_handed(&chat.rig.host, "chat", "c1", &handed)
        .unwrap();
    let sends = chat.rec.outbound.lock().unwrap().clone();
    let answer = sends.iter().find(|send| send.text == handed.text).unwrap();
    assert_eq!(answer.transport, "chat-dm");
    assert_eq!(answer.thread_id, question.thread_id);
    assert_eq!(answer.in_reply_to.as_deref(), Some("k1"));
    voice.shutdown();
    chat.beside.release();
    chat.end(&gate);
}

#[test]
fn a_side_answer_already_on_the_wire_is_not_sent_again() {
    for in_reply_to in [None, Some("k1")] {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let chat = Chat::new(typing(), true, move |_, _| {
            busy.pass();
            TurnReply::Silent
        });
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(31);
        chat.beside.wait_reached(1);
        let sending = Arc::new(Gate::default());
        let held = sending.clone();
        *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
        chat.beside.release();
        sending.wait_reached(1);
        let handed = Handed {
            from: "cli:dispatch",
            text: "side: 1\t\n",
            in_reply_to,
            key: "answer",
        };
        assert_eq!(
            chat.rig.host.relay("chat", "c1", &handed, Trust::Family),
            Ok(Relayed::NoRunningTurn)
        );
        std::thread::scope(|scope| {
            let sender = scope.spawn(|| {
                chat.runner
                    .send_handed(&chat.rig.host, "chat", "c1", &handed)
            });
            wait_for("dispatch waiting on the side's receipt", || {
                chat.rig
                    .sink
                    .events()
                    .iter()
                    .any(|event| event.name == "answer_waiting_beside")
            });
            sending.release();
            sender.join().unwrap().unwrap();
            chat.rig.host.finish_direct_answer("chat", "c1", "answer");
        });
        wait_for("the side's receipt", || chat.rec.texts() == ["side: 1"]);
        chat.end(&gate);
    }
}

#[test]
fn an_original_tool_and_dispatch_share_one_answer_owner() {
    for (original_first, retired, newer) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (false, false, true),
    ] {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let host = Arc::new(OnceLock::<std::sync::Weak<Host>>::new());
        let tools = host.clone();
        let outcome = Arc::new(Mutex::new(None));
        let result = outcome.clone();
        let chat = Chat::new(typing(), true, move |req, _| {
            busy.pass();
            let host = tools.get().unwrap().upgrade().unwrap();
            let _read = req.cancel.take_steering();
            let answer = Handed {
                from: &req.session_id,
                text: "The van comes at noon.\n",
                in_reply_to: None,
                key: "original-tool",
            };
            host.reserve_turn_answer("chat", "c1", &answer, &req.cancel)
                .unwrap();
            *result.lock().unwrap() = Some(host.send_proactive_with_receipt(
                "chat",
                "c1",
                answer.in_reply_to,
                answer.text,
                &[],
                answer.key,
            ));
            host.finish_direct_answer("chat", "c1", answer.key);
            TurnReply::Silent
        });
        let live_host = Arc::new(chat.rig.host.clone());
        assert!(host.set(Arc::downgrade(&live_host)).is_ok());
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(31);
        chat.beside.wait_reached(1);
        let sending = Arc::new(Gate::default());
        let held = sending.clone();
        *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
        if original_first {
            gate.release();
            sending.wait_reached(1);
        }
        let answer = Handed {
            from: "cli:dispatch",
            text: "The van comes at noon.",
            in_reply_to: Some("k1"),
            key: "dispatch",
        };
        assert_eq!(
            chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
            Ok(Relayed::NoRunningTurn)
        );
        if retired {
            chat.beside.release();
            sending.release();
            wait_for("the side's end", || ended(&chat.rig).len() == 1);
            wait_for("the original's silent retirement", || {
                chat.rig.host.active_turns_snapshot().is_empty()
            });
        }
        std::thread::scope(|scope| {
            let sender = scope.spawn(|| {
                let result = chat.rig.host.send_proactive_with_receipt(
                    "chat",
                    "c1",
                    answer.in_reply_to,
                    answer.text,
                    &[],
                    answer.key,
                );
                chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
                result
            });
            if !original_first {
                sending.wait_reached(1);
                if newer {
                    chat.pass(1);
                    chat.nora("k2", "say that again");
                }
                gate.release();
            }
            if !retired {
                if newer {
                    wait_for("the new question's tool send", || {
                        chat.rig
                            .store
                            .get_side_effect("original-tool")
                            .unwrap()
                            .is_some()
                    });
                } else {
                    wait_for("the other answer waiting on its owner", || {
                        chat.rig
                            .sink
                            .events()
                            .iter()
                            .any(|event| event.name == "answer_waiting_beside")
                    });
                }
                sending.release();
            }
            assert!(sender.join().unwrap().is_ok());
        });
        wait_for("the original tool's result", || {
            outcome.lock().unwrap().is_some()
        });
        assert!(outcome.lock().unwrap().as_ref().unwrap().is_ok());
        chat.beside.release();
        wait_for("the original's end", || {
            chat.rig.host.active_turns_snapshot().is_empty()
        });
        assert_eq!(
            chat.rec
                .texts()
                .iter()
                .filter(|text| text.trim() == answer.text)
                .count(),
            if newer { 2 } else { 1 }
        );
        chat.end(&gate);
    }
}

#[test]
fn a_non_imessage_direct_refusal_leaves_the_original_answer_available() {
    for outcome in ["receipt", "refused", "unknown"] {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let chat = Chat::new(typing(), true, move |_, _| {
            busy.pass();
            TurnReply::Text("The van comes at noon.".into())
        });
        *chat.rec.display.lock().unwrap() = Some(Display::default());
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(31);
        chat.beside.wait_reached(1);
        let answer = Handed {
            from: "cli:dispatch",
            text: "The van comes at noon.",
            in_reply_to: None,
            key: "dispatch",
        };
        assert_eq!(
            chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
            Ok(Relayed::NoRunningTurn)
        );
        let sending = Arc::new(Gate::default());
        let held = sending.clone();
        *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
        if outcome != "receipt" {
            let mut error = RpcError::new(code::RETRYABLE, format!("synthetic {outcome}"));
            if outcome == "refused" {
                error.data = Some(json!({"nothing_sent":true}));
            }
            *chat.rec.refusal.lock().unwrap() = Some(error);
        }
        std::thread::scope(|scope| {
            let sender = scope.spawn(|| {
                let result = chat.rig.host.send_proactive_with_receipt(
                    "chat",
                    "c1",
                    None,
                    answer.text,
                    &[],
                    answer.key,
                );
                *chat.rec.refusal.lock().unwrap() = None;
                chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
                result
            });
            sending.wait_reached(1);
            gate.release();
            wait_for("the original waiting on delivery", || {
                chat.rig
                    .sink
                    .events()
                    .iter()
                    .any(|event| event.name == "answer_waiting_beside")
            });
            sending.release();
            assert_eq!(sender.join().unwrap().is_ok(), outcome == "receipt");
        });
        wait_for("the original's end", || {
            chat.rig.host.active_turns_snapshot().is_empty()
        });
        let original = chat
            .rig
            .store
            .get_side_effect("out:chat:chat-dm:k1:1")
            .unwrap();
        assert_eq!(
            original
                .as_ref()
                .is_some_and(|record| record.receipt.is_some()),
            outcome != "unknown"
        );
        let direct = chat.rig.store.get_side_effect(answer.key).unwrap().unwrap();
        assert_eq!(direct.receipt.is_some(), outcome == "receipt");
        if outcome == "receipt" {
            assert_eq!(
                original.unwrap().receipt.unwrap()["external_message_id"],
                direct.receipt.unwrap()["external_message_id"]
            );
        }
        assert_eq!(
            chat.rec
                .display
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .messages
                .iter()
                .filter(|message| message.text.trim() == answer.text)
                .count(),
            1
        );
        chat.beside.release();
        chat.end(&gate);
    }
}

#[test]
fn a_priority_answer_to_an_owed_replay_is_not_repeated() {
    let (reached, started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    let runner = FnRunner::new(move |req, _| {
        assert!(req.inbound_key.as_deref().unwrap().starts_with("owed:"));
        reached.send(()).unwrap();
        released.lock().unwrap().recv_timeout(T + T).unwrap();
        TurnReply::Text("The van comes at noon.".into())
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner.clone(), |c| c.settle_ms = 0);
    let params = inbound("chat-dm", "c1", "alice-ext", "k1", "what time's the van?");
    rig.store
        .record_inbound(
            &InboundEvent {
                transport: "chat-dm",
                idempotency_key: FIRST,
                payload: &json!({"sense_id":"chat", "key":FIRST, "params":params}),
            },
            1_800_000_000_000,
        )
        .unwrap();
    rig.store.begin_turn(FIRST, 3, 1_800_000_000_000).unwrap();
    rig.store
        .note_turn_error(FIRST, "synthetic outage")
        .unwrap();
    rig.store.complete_turn(FIRST).unwrap();
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    started.recv_timeout(T).unwrap();
    std::thread::sleep(Duration::from_secs(31));
    let answer = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: None,
        key: "dispatch",
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &answer, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    runner
        .send_handed(&rig.host, "chat", "c1", &answer)
        .unwrap();
    rig.host.finish_direct_answer("chat", "c1", answer.key);
    release.send(()).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), [answer.text]);
    client.shutdown();
}

#[test]
fn closing_an_answered_stream_does_not_hold_up_another_transport() {
    closing_answered_stream(false);
}

#[test]
fn an_original_answer_survives_a_refusal_confirmed_while_its_stream_closes() {
    closing_answered_stream(true);
}

fn closing_answered_stream(refused_during_close: bool) {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(
        Capabilities {
            streaming_edits: true,
            ..typing()
        },
        true,
        move |req, on_delta| {
            on_delta("Checking.");
            busy.pass();
            req.cancel.take_steering();
            TurnReply::Text("The van comes at noon.".into())
        },
    );
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    wait_for("the original stream", || chat.rec.texts() == ["Checking."]);
    chat.pass(1);
    chat.nora("k2", "say that again");
    wait_for("the newer waiting question", || {
        chat.rig
            .store
            .find_payload(
                "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1",
                &["chat:chat-dm:k2"],
            )
            .unwrap()
            .is_some()
    });
    chat.pass(31);
    let answer = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: None,
        key: "dispatch",
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    if refused_during_close {
        *chat.rec.refusal.lock().unwrap() =
            Some(RpcError::new(code::UNCONFIRMED, "synthetic lost receipt"));
    }
    let delivery = chat
        .runner
        .send_handed(&chat.rig.host, "chat", "c1", &answer);
    if refused_during_close {
        assert!(delivery.is_err());
        *chat.rec.refusal.lock().unwrap() = None;
    } else {
        delivery.unwrap();
    }
    chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
    let closing = Arc::new(Gate::default());
    let held = closing.clone();
    *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
    let (voice, rec) = connect(&chat.rig.host, "voice", "tok-voice", text_caps());
    assert!(voice.wait_connected(T));
    gate.release();
    closing.wait_reached(1);
    if refused_during_close {
        chat.rig
            .store
            .refuse_unconfirmed(answer.key, 1_800_000_000_000)
            .unwrap();
    }
    std::thread::scope(|scope| {
        let (sent, received) = std::sync::mpsc::channel();
        let host = &chat.rig.host;
        scope.spawn(move || {
            sent.send(host.send_proactive_with_receipt(
                "voice",
                "another-chat",
                None,
                "A separate answer.",
                &[],
                "another-answer",
            ))
            .unwrap();
        });
        // Below the host's SEND_TIMEOUT: waiting for cleanup to time out is not prompt delivery.
        let result = received.recv_timeout(T / 4);
        closing.release();
        result.unwrap().unwrap();
    });
    assert_eq!(rec.texts(), ["A separate answer."]);
    chat.beside.release();
    voice.shutdown();
    assert!(chat.rig.host.wait_idle(T));
    assert_eq!(
        chat.rec
            .texts()
            .iter()
            .filter(|text| **text == answer.text)
            .count(),
        1 + usize::from(refused_during_close)
    );
    chat.end(&gate);
}

#[test]
fn a_resumed_stream_does_not_draw_an_answer_already_delivered() {
    for correction in [false, true] {
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let chat = Chat::new(
            Capabilities {
                streaming_edits: true,
                ..typing()
            },
            true,
            move |_, on_delta| {
                busy.pass();
                if correction {
                    on_delta("The van comes at noon.");
                    on_delta(ouro_core::turn::STEP_END);
                    on_delta("Correction: ");
                    on_delta("the van ");
                    on_delta("has been canceled.");
                    on_delta(ouro_core::turn::STEP_END);
                    TurnReply::Silent
                } else {
                    on_delta("The van comes at noon.");
                    TurnReply::Text("The van comes at noon.".into())
                }
            },
        );
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(31);
        chat.beside.wait_reached(1);
        let answer = Handed {
            from: "cli:dispatch",
            text: "The van comes at noon.",
            in_reply_to: None,
            key: "dispatch",
        };
        assert_eq!(
            chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
            Ok(Relayed::NoRunningTurn)
        );
        chat.runner
            .send_handed(&chat.rig.host, "chat", "c1", &answer)
            .unwrap();
        chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
        gate.release();
        wait_for("the original's end", || {
            chat.rig.host.active_turns_snapshot().is_empty()
        });
        let sends = chat.rec.outbound.lock().unwrap().clone();
        assert_eq!(
            sends.iter().filter(|send| send.text == answer.text).count(),
            1
        );
        assert!(
            correction
                || sends.iter().all(|send| !matches!(
                    send.kind,
                    ouro_sense_sdk::OutboundKind::StreamStart
                        | ouro_sense_sdk::OutboundKind::StreamUpdate
                ))
        );
        assert_eq!(
            sends
                .iter()
                .filter(|send| send.text == "Correction: the van has been canceled."
                    && matches!(
                        send.kind,
                        ouro_sense_sdk::OutboundKind::StreamFinal
                            | ouro_sense_sdk::OutboundKind::Message
                    ))
                .count(),
            usize::from(correction)
        );
        chat.beside.release();
        chat.end(&gate);
    }
}

#[test]
fn an_existing_stream_closes_when_an_already_still_turn_is_answered() {
    std::thread::scope(|scope| {
        for mode in [
            "final",
            "correction",
            "tool",
            "prefixed",
            "unread",
            "unread-idless",
            "refused-step",
            "refused-step-typing",
        ] {
            scope.spawn(move || {
                let correction = mode == "correction" || mode == "prefixed";
                let tool = mode == "tool";
                let refused = mode.starts_with("refused-step");
                let host = Arc::new(OnceLock::<std::sync::Weak<Host>>::new());
                let tools = host.clone();
                let (arrived, running) = std::sync::mpsc::channel();
                let (release, released) = std::sync::mpsc::channel();
                let released = Mutex::new(released);
                let chat = Chat::new(
                    Capabilities {
                        streaming_edits: true,
                        typing: mode == "refused-step-typing",
                        ..typing()
                    },
                    false,
                    move |req, on_delta| {
                        if mode == "prefixed" {
                            on_delta("Correction: the van ");
                        } else if !correction && !refused {
                            on_delta("Checking.");
                        }
                        arrived.send(req.cancel.clone()).unwrap();
                        released.lock().unwrap().recv_timeout(T + T).unwrap();
                        if mode.starts_with("unread") {
                            assert!(
                                req.cancel
                                    .take_steering()
                                    .join("\n")
                                    .contains("say that again")
                            );
                        }
                        if tool {
                            let host = tools.get().unwrap().upgrade().unwrap();
                            let own = Handed {
                                from: &req.session_id,
                                text: "The van comes at noon.",
                                in_reply_to: None,
                                key: "original-tool",
                            };
                            host.reserve_turn_answer("chat", "c1", &own, &req.cancel)
                                .unwrap();
                            let (_, replayed) = host
                                .send_proactive_with_receipt(
                                    "chat",
                                    "c1",
                                    None,
                                    own.text,
                                    &[],
                                    own.key,
                                )
                                .unwrap();
                            assert!(replayed);
                            host.finish_direct_answer("chat", "c1", own.key);
                            TurnReply::Silent
                        } else if refused {
                            on_delta("The van comes at noon.");
                            on_delta(ouro_core::turn::STEP_END);
                            TurnReply::Silent
                        } else if correction {
                            if mode != "prefixed" {
                                on_delta("The van comes at noon.");
                                on_delta(ouro_core::turn::STEP_END);
                                on_delta("Correction: ");
                                on_delta("the van ");
                            }
                            on_delta("has been canceled.");
                            on_delta(ouro_core::turn::STEP_END);
                            TurnReply::Silent
                        } else {
                            on_delta("The van comes at noon.");
                            TurnReply::Text("The van comes at noon.".into())
                        }
                    },
                );
                let live_host = Arc::new(chat.rig.host.clone());
                assert!(host.set(Arc::downgrade(&live_host)).is_ok());
                chat.nora("k1", "what time's the van?");
                let token = running.recv_timeout(T).unwrap();
                chat.send(
                    "alice-ext",
                    "k2",
                    "say that again",
                    if mode == "unread-idless" {
                        Value::Null
                    } else {
                        json!({"message_id":41})
                    },
                );
                if !mode.starts_with("unread") {
                    assert!(token.take_steering().join("\n").contains("say that again"));
                }
                std::thread::sleep(Duration::from_secs(31));
                assert!(token.still() >= Duration::from_secs(30));
                let answer = Handed {
                    from: "cli:dispatch",
                    text: "The van comes at noon.",
                    in_reply_to: if tool || mode == "unread-idless" {
                        None
                    } else {
                        Some("41")
                    },
                    key: "dispatch",
                };
                assert_eq!(
                    chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
                    Ok(Relayed::NoRunningTurn)
                );
                if tool || refused {
                    let sending = Arc::new(Gate::default());
                    let held = sending.clone();
                    *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.pass()));
                    if refused {
                        let mut error =
                            RpcError::new(code::RETRYABLE, "synthetic definitive refusal");
                        error.data = Some(json!({"nothing_sent":true}));
                        *chat.rec.refusal.lock().unwrap() = Some(error);
                    }
                    std::thread::scope(|scope| {
                        let sender = scope.spawn(|| {
                            let sent =
                                chat.runner
                                    .send_handed(&chat.rig.host, "chat", "c1", &answer);
                            if refused {
                                assert!(sent.unwrap_err().contains("refused"));
                                *chat.rec.refusal.lock().unwrap() = None;
                            } else {
                                sent.unwrap();
                            }
                            chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
                        });
                        sending.wait_reached(1);
                        release.send(()).unwrap();
                        wait_for("the mailbox tool answer waiting on its owner", || {
                            chat.rig
                                .sink
                                .events()
                                .iter()
                                .any(|event| event.name == "answer_waiting_beside")
                        });
                        sending.release();
                        sender.join().unwrap();
                    });
                } else {
                    chat.runner
                        .send_handed(&chat.rig.host, "chat", "c1", &answer)
                        .unwrap();
                    chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
                    release.send(()).unwrap();
                }
                assert!(chat.rig.host.wait_idle(T));
                let sends = chat.rec.outbound.lock().unwrap().clone();
                if refused {
                    assert!(
                        chat.rig
                            .store
                            .get_side_effect("dispatch")
                            .unwrap()
                            .unwrap()
                            .receipt
                            .is_none()
                    );
                    assert!(
                        chat.rig
                            .store
                            .get_side_effect("notice:chat:chat-dm:k1:1:1")
                            .unwrap()
                            .unwrap()
                            .receipt
                            .is_some()
                    );
                } else {
                    assert_eq!(
                        sends.iter().filter(|send| send.text == answer.text).count(),
                        1
                    );
                }
                assert_eq!(
                    sends
                        .iter()
                        .filter(|send| send.text == "Correction: the van has been canceled."
                            && matches!(send.kind, ouro_sense_sdk::OutboundKind::StreamFinal))
                        .count(),
                    usize::from(correction)
                );
                for start in sends
                    .iter()
                    .filter(|send| matches!(send.kind, ouro_sense_sdk::OutboundKind::StreamStart))
                {
                    assert!(
                        sends.iter().any(|send| matches!(
                            send.kind,
                            ouro_sense_sdk::OutboundKind::StreamFinal
                        ) && send.stream_id == start.stream_id),
                        "{sends:?}"
                    );
                }
                chat.end(&Gate::default());
            });
        }
    });
}

#[test]
fn an_already_visible_or_pending_original_answer_is_not_sent_twice() {
    std::thread::scope(|scope| {
        for mode in [
            "visible",
            "pending",
            "refused",
            "unknown",
            "unknown-final",
            "correction",
            "newer",
        ] {
            for explicit in [false, true] {
                scope.spawn(move || {
                    let pending = matches!(mode, "pending" | "refused" | "unknown");
                    let (arrived, running) = std::sync::mpsc::channel();
                    let (frame, begin_frame) = std::sync::mpsc::channel();
                    let begin_frame = Mutex::new(begin_frame);
                    let (release, released) = std::sync::mpsc::channel();
                    let released = Mutex::new(released);
                    let chat = Chat::new(
                        Capabilities {
                            streaming_edits: true,
                            typing: false,
                            ..typing()
                        },
                        false,
                        move |req, on_delta| {
                            if pending {
                                arrived.send(req.cancel.clone()).unwrap();
                                begin_frame.lock().unwrap().recv_timeout(T + T).unwrap();
                            }
                            on_delta("The van comes at noon.");
                            if !pending {
                                arrived.send(req.cancel.clone()).unwrap();
                            }
                            released.lock().unwrap().recv_timeout(T + T).unwrap();
                            req.cancel.take_steering();
                            if mode == "correction" {
                                on_delta(ouro_core::turn::STEP_END);
                                on_delta("Correction: the van has been canceled.");
                                TurnReply::Text("Correction: the van has been canceled.".into())
                            } else {
                                TurnReply::Text("The van comes at noon.".into())
                            }
                        },
                    );
                    *chat.rec.display.lock().unwrap() = Some(Display::default());
                    let (entered, entering) = std::sync::mpsc::channel();
                    let (ack, acknowledge) = std::sync::mpsc::channel();
                    if pending {
                        *chat.rec.during.lock().unwrap() = Some(Box::new(move || {
                            entered.send(()).unwrap();
                            acknowledge.recv_timeout(T + T).unwrap();
                        }));
                        if mode != "pending" {
                            let mut error =
                                RpcError::new(code::RETRYABLE, format!("synthetic {mode}"));
                            if mode == "refused" {
                                error.data = Some(json!({"nothing_sent":true}));
                            }
                            *chat.rec.next_refusal.lock().unwrap() = Some(error);
                        }
                    }
                    chat.send_in_thread(
                        "alice-ext",
                        "k1",
                        "what time's the van?",
                        Value::Null,
                        Some("B"),
                    );
                    let token = running.recv_timeout(T).unwrap();
                    if mode == "newer" {
                        chat.send_in_thread(
                            "alice-ext",
                            "k2",
                            "say that again",
                            Value::Null,
                            Some("B"),
                        );
                        wait_for("the new question", || token.steering_len() == 1);
                        token.take_steering();
                    }
                    std::thread::sleep(Duration::from_secs(31));
                    assert!(token.still() >= Duration::from_secs(30));
                    if pending {
                        frame.send(()).unwrap();
                        entering.recv_timeout(T).unwrap();
                    }
                    let question = if mode == "newer" { "k2" } else { "k1" };
                    if mode == "unknown-final" {
                        *chat.rec.next_refusal.lock().unwrap() = Some(RpcError::new(
                            code::RETRYABLE,
                            "synthetic lost final acknowledgment",
                        ));
                    }
                    let answer = Handed {
                        from: "cli:dispatch",
                        text: "The van comes at noon.",
                        in_reply_to: explicit.then_some(question),
                        key: "dispatch",
                    };
                    assert_eq!(
                        chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
                        Ok(Relayed::NoRunningTurn)
                    );
                    std::thread::scope(|scope| {
                        let sender = scope.spawn(|| {
                            chat.rig.host.send_proactive_with_receipt(
                                "chat",
                                "c1",
                                answer.in_reply_to,
                                answer.text,
                                &[],
                                answer.key,
                            )
                        });
                        if pending {
                            wait_for("dispatch waiting on the original frame", || {
                                chat.rig
                                    .sink
                                    .events()
                                    .iter()
                                    .any(|event| event.name == "answer_waiting_beside")
                            });
                            ack.send(()).unwrap();
                        }
                        let result = sender.join().unwrap();
                        if mode == "unknown-final" {
                            assert!(result.unwrap_err().contains("failed to deliver"));
                            assert!(
                                chat.rig
                                    .store
                                    .get_side_effect("dispatch")
                                    .unwrap()
                                    .unwrap()
                                    .receipt
                                    .is_none()
                            );
                        } else {
                            let (id, replayed) = result.unwrap();
                            assert_eq!(id, "ext-1");
                            assert!(!replayed);
                            assert!(
                                chat.rig
                                    .store
                                    .get_side_effect("dispatch")
                                    .unwrap()
                                    .unwrap()
                                    .receipt
                                    .is_some()
                            );
                        }
                        chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
                    });
                    release.send(()).unwrap();
                    assert!(chat.rig.host.wait_idle(T));
                    let display = chat.rec.display.lock().unwrap();
                    let messages = &display.as_ref().unwrap().messages;
                    let mut expected = vec!["The van comes at noon."];
                    if mode == "newer" {
                        expected.push("The van comes at noon.");
                    }
                    if mode == "correction" {
                        expected.push("Correction: the van has been canceled.");
                    }
                    assert_eq!(
                        messages
                            .iter()
                            .map(|message| message.text.as_str())
                            .collect::<Vec<_>>(),
                        expected,
                        "{mode}, explicit={explicit}"
                    );
                    assert!(
                        messages
                            .iter()
                            .all(|message| message.thread_id.as_deref() == Some("B"))
                    );
                    drop(display);
                    chat.end(&Gate::default());
                });
            }
        }
    });
}

#[test]
fn an_explicit_historical_target_does_not_inherit_the_stuck_threads_identity() {
    std::thread::scope(|scope| {
        for collision in [false, true] {
            scope.spawn(move || {
                let (arrived, running) = std::sync::mpsc::channel();
                let (release, released) = std::sync::mpsc::channel();
                let released = Mutex::new(released);
                let chat = Chat::new(typing(), false, move |req, _| {
                    if req.text.contains("old question") {
                        return TurnReply::Silent;
                    }
                    arrived.send(req.cancel.clone()).unwrap();
                    released.lock().unwrap().recv_timeout(T + T).unwrap();
                    TurnReply::Silent
                });
                chat.send_in_thread(
                    "alice-ext",
                    "old",
                    "old question",
                    json!({"message_id":"historical"}),
                    Some("A"),
                );
                assert!(chat.rig.host.wait_idle(T));
                chat.send_in_thread(
                    "alice-ext",
                    if collision { "historical" } else { "current" },
                    "current question",
                    json!({"message_id":"current-platform"}),
                    Some("B"),
                );
                let token = running.recv_timeout(T).unwrap();
                std::thread::sleep(Duration::from_secs(31));
                assert!(token.still() >= Duration::from_secs(30));
                let answer = Handed {
                    from: "cli:dispatch",
                    text: "An answer to the old question.",
                    in_reply_to: Some("historical"),
                    key: "historical-answer",
                };
                assert_eq!(
                    chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
                    Ok(Relayed::NoRunningTurn)
                );
                chat.rig
                    .host
                    .send_proactive_with_receipt(
                        "chat",
                        "c1",
                        answer.in_reply_to,
                        answer.text,
                        &[],
                        answer.key,
                    )
                    .unwrap();
                chat.rig.host.finish_direct_answer("chat", "c1", answer.key);
                let sent = chat.rec.outbound.lock().unwrap().clone();
                assert_eq!(sent.len(), 1);
                assert_eq!(sent[0].in_reply_to.as_deref(), Some("historical"));
                assert_eq!(
                    sent[0].thread_id, None,
                    "native routing uses the historical target, not B"
                );
                release.send(()).unwrap();
                assert!(chat.rig.host.wait_idle(T));
                chat.end(&Gate::default());
            });
        }
    });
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
