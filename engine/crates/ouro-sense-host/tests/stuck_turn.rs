//! What another session has for a person whose chat's turn is stuck goes straight to them, once, and
//! the turn is told of it (ouroboros#5302). A chat whose turn is moving still gets it through its turn.

use crate::common::*;
use ouro_arc::InboundEvent;
use ouro_core::exec::{ManualClock, Trust};
use ouro_sense_host::host::Host;
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_host::runner::{TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::{Capabilities, InboundParams, RpcError, SenseClient, code};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const SEC: u64 = 1_000;
const FIRST: &str = "chat:chat-dm:k1";

/// A chat whose turns do what the test says.
struct Chat {
    rig: Rig,
    clock: Arc<ManualClock>,
    client: SenseClient,
    rec: Arc<Recorder>,
    runner: Arc<FnRunner>,
}

/// Only a sense whose people type counts how long they have waited.
fn typing() -> Capabilities {
    Capabilities {
        typing: true,
        ..text_caps()
    }
}

impl Chat {
    fn new(
        caps: Capabilities,
        turn: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Self {
        let runner = FnRunner::new(turn);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner.clone(), |c| c.settle_ms = 0);
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
        assert!(client.wait_connected(T));
        Self {
            rig,
            clock,
            client,
            rec,
            runner,
        }
    }

    /// A chat whose turns wait at `gate`, then say nothing.
    fn stuck(gate: &Arc<Gate>) -> Self {
        let gate = gate.clone();
        Self::new(typing(), move |_, _| {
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

    /// Lets every turn go: what a busy one never read runs as a turn of its own.
    fn end(self, gate: &Gate) {
        (0..9).for_each(|_| gate.release());
        assert!(self.rig.host.wait_idle(T));
        assert_eq!(self.rig.host.idle_counts(), (0, 0), "a slot was kept");
        self.client.shutdown();
    }
}

#[test]
fn a_less_trusted_session_cannot_bypass_a_waiting_persons_turn() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), move |req, _| {
        busy.pass();
        assert!(req.cancel.take_steering().is_empty());
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(31);
    let handed = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k1"),
        key: "answer",
        asked_by: None,
    };
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &handed, Trust::Friend),
        Ok(Relayed::Handed)
    );
    assert!(chat.rec.texts().is_empty());
    chat.end(&gate);
}

#[test]
fn the_wait_for_a_free_slot_counts_as_waiting_for_a_word() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let runner = FnRunner::new(move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, |c| {
        (c.max_queued_turns, c.settle_ms) = (1, 0);
    });
    let (client, _rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let other = inbound("chat-dm", "c0", "alice-ext", "k0", "find a table");
    client.send_inbound(&other).unwrap();
    gate.wait_reached(1);
    let hers = inbound("chat-dm", "c1", "alice-ext", "k1", "what time's the van?");
    client.send_inbound(&hers).unwrap();
    wait_for("her message waiting for the slot", || {
        rig.host.idle_counts().0 == 2
    });
    clock.advance(31 * SEC);
    gate.release();
    gate.wait_reached(2);
    let answer = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k1"),
        key: "answer",
        asked_by: None,
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &answer, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

/// Sent straight to her while her chat waits for a slot, the answer isn't given again by her turn.
#[test]
fn an_answer_sent_while_the_chat_waits_for_a_slot_is_not_repeated() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let runner = FnRunner::new(move |req, _| {
        busy.pass();
        match req.text.contains("van") {
            true => TurnReply::Text("The van comes at noon.".into()),
            false => TurnReply::Silent,
        }
    });
    let rig = rig_on(
        Arc::new(ManualClock::new(1_800_000_000_000)),
        runner.clone(),
        |c| (c.max_queued_turns, c.settle_ms) = (1, 0),
    );
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let other = inbound("chat-dm", "c0", "alice-ext", "k0", "find a table");
    client.send_inbound(&other).unwrap();
    gate.wait_reached(1);
    let mut hers = inbound("chat-dm", "c1", "alice-ext", "k1", "what time's the van?");
    hers.thread_id = Some("t1".into());
    client.send_inbound(&hers).unwrap();
    wait_for("her message waiting for the slot", || {
        rig.host.idle_counts().0 == 2
    });
    let answer = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k1"),
        key: "answer",
        asked_by: None,
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &answer, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    runner
        .send_handed(&rig.host, "chat", "c1", &answer)
        .unwrap();
    rig.host.finish_direct_answer("chat", "c1", answer.key);
    gate.release();
    gate.wait_reached(2);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let sent = rec.outbound.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].thread_id.as_deref(), Some("t1"));
    client.shutdown();
}

/// News that names no question may not be about hers, so it goes where it was sent and her turn
/// still answers her, even in the same words.
#[test]
fn news_that_names_no_question_leaves_a_waiting_chat_its_own_answer() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let runner = FnRunner::new(move |req, _| {
        busy.pass();
        match req.text.contains("van") {
            true => TurnReply::Text("The van comes at noon.".into()),
            false => TurnReply::Silent,
        }
    });
    let rig = rig_on(
        Arc::new(ManualClock::new(1_800_000_000_000)),
        runner.clone(),
        |c| (c.max_queued_turns, c.settle_ms) = (1, 0),
    );
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let other = inbound("chat-dm", "c0", "alice-ext", "k0", "find a table");
    client.send_inbound(&other).unwrap();
    gate.wait_reached(1);
    let mut hers = inbound("chat-dm", "c1", "alice-ext", "k1", "what time's the van?");
    hers.thread_id = Some("t1".into());
    client.send_inbound(&hers).unwrap();
    wait_for("her message waiting for the slot", || {
        rig.host.idle_counts().0 == 2
    });
    let news = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: None,
        key: "news",
        asked_by: None,
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &news, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    runner.send_handed(&rig.host, "chat", "c1", &news).unwrap();
    rig.host.finish_direct_answer("chat", "c1", news.key);
    gate.release();
    gate.wait_reached(2);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let sent = rec.outbound.lock().unwrap().clone();
    let threads: Vec<_> = sent.iter().map(|s| s.thread_id.as_deref()).collect();
    assert_eq!(threads, [None, Some("t1")], "{sent:?}");
    client.shutdown();
}

/// The same for a question a stuck turn never got to, which opens the next turn.
#[test]
fn an_answer_to_a_question_the_stuck_turn_never_read_is_not_repeated() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), move |req, _| {
        busy.pass();
        match req.text.contains("van") {
            true => TurnReply::Text("The van comes at noon.".into()),
            false => TurnReply::Silent,
        }
    });
    chat.nora("k1", "find a table");
    gate.wait_reached(1);
    chat.nora("k2", "what time's the van?");
    wait_for("the second question", || chat.rig.host.idle_counts().0 == 2);
    chat.pass(31);
    let answer = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k2"),
        key: "answer",
        asked_by: None,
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
    gate.wait_reached(2);
    gate.release();
    assert!(chat.rig.host.wait_idle(T));
    assert_eq!(chat.rec.texts(), [answer.text]);
    chat.end(&gate);
}

#[test]
fn an_explicit_numeric_platform_id_selects_the_waiting_question() {
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let chat = Chat::new(typing(), move |_, _| {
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
    let answer = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("41"),
        key: "numeric-answer",
        asked_by: None,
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
        asked_by: None,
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
    let chat = Chat::new(typing(), move |_, _| {
        busy.pass();
        TurnReply::Silent
    });
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(31);
    let first = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k1"),
        key: "first",
        asked_by: None,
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
        asked_by: None,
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
    let chat = Chat::new(typing(), move |_, _| {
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
    let handed = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("k1"),
        key: "answer",
        asked_by: None,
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
    chat.end(&gate);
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
        let chat = Chat::new(typing(), move |req, _| {
            busy.pass();
            let host = tools.get().unwrap().upgrade().unwrap();
            let _read = req.cancel.take_steering();
            let answer = Handed {
                from: &req.session_id,
                text: "The van comes at noon.\n",
                in_reply_to: None,
                key: "original-tool",
                asked_by: None,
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
            asked_by: None,
        };
        assert_eq!(
            chat.rig.host.relay("chat", "c1", &answer, Trust::Family),
            Ok(Relayed::NoRunningTurn)
        );
        if retired {
            sending.release();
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
        let chat = Chat::new(typing(), move |_, _| {
            busy.pass();
            TurnReply::Text("The van comes at noon.".into())
        });
        *chat.rec.display.lock().unwrap() = Some(Display::default());
        chat.nora("k1", "what time's the van?");
        gate.wait_reached(1);
        chat.pass(31);
        let answer = Handed {
            from: "cli:dispatch",
            text: "The van comes at noon.",
            in_reply_to: None,
            key: "dispatch",
            asked_by: None,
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
        asked_by: None,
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
        asked_by: None,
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
        let answer = Handed {
            from: "cli:dispatch",
            text: "The van comes at noon.",
            in_reply_to: None,
            key: "dispatch",
            asked_by: None,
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
                                asked_by: None,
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
                    asked_by: None,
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
                        asked_by: None,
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
                            let error = result.unwrap_err();
                            assert!(error.contains("delivery unconfirmed"), "{error}");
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
                let chat = Chat::new(typing(), move |req, _| {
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
                    asked_by: None,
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

const VAN: Handed<'static> = Handed {
    from: "cli:dispatch",
    text: "The van comes at noon.",
    in_reply_to: None,
    key: "answer",
    asked_by: None,
};

#[test]
fn a_waiting_thread_gets_an_answer_while_its_turn_is_moving() {
    let (arrived, running) = std::sync::mpsc::channel();
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let runner = FnRunner::new(move |req, _| {
        assert_eq!(req.session_id, "teams:c1#B");
        arrived.send(req.cancel.clone()).unwrap();
        busy.pass();
        TurnReply::Silent
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_in(
        tempfile::tempdir().unwrap(),
        runner.clone(),
        |c| {
            c.settle_ms = 0;
            c.senses[0].transports[0].transport = "teams".into();
        },
        vec![owner_friend("alice", Trust::Family, "teams", "alice-ext")],
        clock.clone(),
    );
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let mut question = inbound("teams", "c1", "alice-ext", "k1", "what time's the van?");
    question.thread_id = Some("B".into());
    client.send_inbound(&question).unwrap();
    let token = running.recv_timeout(T).unwrap();
    clock.advance(31 * SEC);
    assert!(token.still() < Duration::from_secs(30));
    let answer = Handed {
        in_reply_to: Some("k1"),
        ..VAN
    };
    assert_eq!(
        rig.host.relay("chat", "c1", &answer, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    runner
        .send_handed(&rig.host, "chat", "c1", &answer)
        .unwrap();
    rig.host.finish_direct_answer("chat", "c1", answer.key);
    let sends = rec.outbound.lock().unwrap().clone();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].text, answer.text);
    assert_eq!(sends[0].thread_id.as_deref(), Some("B"));
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
}

#[test]
fn an_unconfirmed_stream_with_a_message_id_leaves_the_person_waiting() {
    for confirmed in [false, true] {
        let (arrived, running) = std::sync::mpsc::channel();
        let gate = Arc::new(Gate::default());
        let busy = gate.clone();
        let chat = Chat::new(
            Capabilities {
                streaming_edits: true,
                ..typing()
            },
            move |req, on_delta| {
                on_delta("I'm checking.");
                arrived.send(req.cancel.clone()).unwrap();
                busy.pass();
                TurnReply::Silent
            },
        );
        chat.rec.unconfirmed.store(!confirmed, Ordering::SeqCst);
        chat.nora("k1", "what time's the van?");
        let token = running.recv_timeout(T).unwrap();
        assert_eq!(chat.rec.texts(), ["I'm checking."]);
        chat.pass(31);
        assert!(token.still() < Duration::from_secs(30));
        assert_eq!(
            chat.rig.host.relay("chat", "c1", &VAN, Trust::Family),
            Ok(if confirmed {
                Relayed::Handed
            } else {
                Relayed::NoRunningTurn
            })
        );
        chat.rec.unconfirmed.store(false, Ordering::SeqCst);
        chat.end(&gate);
    }
}

#[test]
fn in_a_group_the_last_writers_question_is_the_one_that_waits() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "find a table");
    gate.wait_reached(1);
    chat.pass(31);
    chat.send("bob-ext", "k2", "what time's the van?", Value::Null);
    let host = &chat.rig.host;
    let early = Handed {
        key: "early",
        ..VAN
    };
    // Bob has only just asked, however long the other question has waited.
    assert_eq!(
        host.relay("chat", "c1", &early, Trust::Family),
        Ok(Relayed::Handed)
    );
    chat.pass(31);
    assert_eq!(
        host.relay("chat", "c1", &VAN, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    chat.runner.send_handed(host, "chat", "c1", &VAN).unwrap();
    host.finish_direct_answer("chat", "c1", VAN.key);
    let settled = |key: &str| chat.rig.store.owed_settled(key).unwrap();
    assert!(settled("chat:chat-dm:k2"));
    assert!(!settled(FIRST), "nobody has answered the first question");
    chat.end(&gate);
}

#[test]
fn a_group_turn_still_gets_a_hand_off_after_someone_else_was_answered() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "find a table");
    gate.wait_reached(1);
    let key = "chat:chat-dm:k0";
    let params = inbound("chat-dm", "c1", "bob-ext", "k0", "what time's the van?");
    let payload = json!({"sense_id": "chat", "key": key, "params": params});
    let event = InboundEvent {
        transport: "chat-dm",
        idempotency_key: key,
        payload: &payload,
    };
    let store = &chat.rig.store;
    store.record_inbound(&event, 1_800_000_000_000).unwrap();
    store.begin_turn(key, 3, 1_800_000_000_000).unwrap();
    store.complete_turn(key).unwrap();
    assert_eq!(
        chat.rig.host.relay("chat", "c1", &VAN, Trust::Family),
        Ok(Relayed::Handed)
    );
    chat.end(&gate);
}

#[test]
fn a_text_that_may_not_have_arrived_leaves_the_person_waiting() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(31);
    let host = &chat.rig.host;
    let send = |answer: &Handed<'_>| {
        assert_eq!(
            host.relay("chat", "c1", answer, Trust::Family),
            Ok(Relayed::NoRunningTurn)
        );
        host.send_proactive_with_receipt("chat", "c1", None, answer.text, &[], answer.key)
            .unwrap();
        host.finish_direct_answer("chat", "c1", answer.key);
        chat.rig.store.owed_settled(FIRST).unwrap()
    };
    chat.rec.unconfirmed.store(true, Ordering::SeqCst);
    assert!(!send(&VAN));
    chat.rec.unconfirmed.store(false, Ordering::SeqCst);
    let again = Handed {
        text: "It's at the north door.",
        key: "again",
        ..VAN
    };
    assert!(send(&again));
    chat.end(&gate);
}

#[test]
fn a_store_that_fails_after_a_send_does_not_make_it_a_failed_send() {
    let gate = Arc::new(Gate::default());
    let chat = Chat::stuck(&gate);
    chat.nora("k1", "what time's the van?");
    gate.wait_reached(1);
    chat.pass(31);
    let host = &chat.rig.host;
    assert_eq!(
        host.relay("chat", "c1", &VAN, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    let db = rusqlite::Connection::open(chat.rig.store.path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_settle BEFORE INSERT ON control_flags
         BEGIN SELECT RAISE(ABORT, 'flags unavailable'); END;",
    )
    .unwrap();
    let sent = host.send_proactive_with_receipt("chat", "c1", None, VAN.text, &[], VAN.key);
    db.execute_batch("DROP TRIGGER fail_settle").unwrap();
    assert!(sent.is_ok(), "{sent:?}");
    assert!(!chat.rig.store.owed_settled(FIRST).unwrap());
    host.finish_direct_answer("chat", "c1", VAN.key);
    chat.end(&gate);
}

/// Another agent's own stuck ask is what news for it answers, not the later one it passes on for
/// Kit, whose turn still says the same words to Kit.
#[test]
fn news_for_a_peer_is_not_taken_for_the_answer_to_the_person_it_asks_for() {
    let (arrived, running) = std::sync::mpsc::channel();
    let gate = Arc::new(Gate::default());
    let busy = gate.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.text.contains("Kit") {
            return TurnReply::Text(VAN.text.into());
        }
        arrived.send(req.cancel.clone()).unwrap();
        busy.pass();
        TurnReply::Silent
    });
    let rig = rig_in(
        tempfile::tempdir().unwrap(),
        runner.clone(),
        |c| {
            c.settle_ms = 0;
            c.senses[0].transports[0].transport = "a2a".into();
        },
        vec![owner_friend("butler", Trust::Family, "a2a", "butler")],
        Arc::new(ManualClock::new(1_800_000_000_000)),
    );
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", typing());
    assert!(client.wait_connected(T));
    let ask = |key: &str, text: &str, asked: Value| {
        let mut p = inbound("a2a", "butler", "butler", key, text);
        p.transport_meta = json!({"peer": true, "asked_by": asked});
        client.send_inbound(&p).unwrap();
    };
    ask("own", "find a table", Value::Null);
    let token = running.recv_timeout(T).unwrap();
    let kit = json!({"name": "Kit", "trust": "friend"});
    ask("kit", "what time's the van?", kit);
    std::thread::sleep(Duration::from_secs(31));
    assert!(token.still() >= Duration::from_secs(30));
    assert_eq!(
        rig.host.relay("chat", "butler", &VAN, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    runner
        .send_handed(&rig.host, "chat", "butler", &VAN)
        .unwrap();
    rig.host.finish_direct_answer("chat", "butler", VAN.key);
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), [VAN.text, VAN.text]);
    client.shutdown();
}
